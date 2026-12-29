# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors

"""Check actual EL2 descriptors and 39/48-bit guest entry without external guest images."""

from collections import Counter
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[2]
TARGET = "aarch64-unknown-none-softfloat"
PAGE = 4096
DONE = "[TAICHU-EL2] System shutdown complete"
REJECTED = "unsupported Stage-2 IPA, PA or VMID width"


def qmp(proc, command, **arguments):
    proc.stdin.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
    proc.stdin.flush()
    while True:
        packet = json.loads(proc.stdout.readline())
        if "event" not in packet:
            if "error" in packet:
                raise RuntimeError(packet["error"])
            return packet["return"]


class El2MmuTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.work = Path(temp.name)
        cls.elf = cls.work / TARGET / "release/taichu-kernel"

    def build(self, *features):
        subprocess.run(
            ["cargo", "build", "--release", "--offline", "--locked",
             "--manifest-path", "vmm/crates/taichu-kernel/Cargo.toml",
             "--target-dir", str(self.work), "--target", TARGET, *features],
            cwd=ROOT, check=True, timeout=300,
        )

    def boot(self, cpu, marker, *, audit=False):
        log = self.work / "uart.log"
        log.write_bytes(b"")
        with subprocess.Popen(
            ["qemu-system-aarch64", "-machine", "virt,gic-version=3,virtualization=true",
             "-cpu", cpu, "-smp", "4", "-m", "512M", "-display", "none", "-monitor", "none",
             "-serial", f"file:{log}", "-qmp", "stdio", "-no-shutdown", "-kernel", str(self.elf)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        ) as proc:
            try:
                self.assertIn("QMP", json.loads(proc.stdout.readline()))
                qmp(proc, "qmp_capabilities")
                deadline = time.monotonic() + 20
                while True:
                    uart = log.read_text(errors="replace")
                    if marker in uart:
                        break
                    if proc.poll() is not None or time.monotonic() > deadline:
                        self.fail(f"{cpu} did not reach {marker}\n{uart}")
                    time.sleep(0.05)
                qmp(proc, "stop")
                self.assertIn("WXN=1", uart)
                self.assertIn("DMA assignment disabled", uart)
                if audit:
                    root = int(re.search(r"TTBR0=(0x[0-9a-f]+), WXN=1", uart)[1], 16)
                    dump = self.work / "stage1.tables"
                    qmp(proc, "pmemsave", val=root, size=8 * PAGE, filename=str(dump))
                    self.audit_tables(root, dump.read_bytes())
                qmp(proc, "quit")
                self.assertEqual(proc.wait(timeout=5), 0)
                return uart
            finally:
                if proc.poll() is None:
                    proc.kill()

    def audit_tables(self, root, tables):
        # Decode physical descriptors independently from Stage1PageTable.translate.
        sections = subprocess.check_output(
            ["aarch64-linux-gnu-readelf", "-SW", self.elf], text=True,
        )

        def section(name):
            row = re.search(
                r"\]\s+" + re.escape(name) + r"\s+\w+\s+([0-9a-f]+)\s+[0-9a-f]+\s+([0-9a-f]+)",
                sections,
            )
            self.assertIsNotNone(row, name)
            return int(row[1], 16), int(row[2], 16)

        text, _ = section(".text")
        rodata, _ = section(".rodata")
        config, config_size = section(".taichu_boot_config")
        data, _ = section(".data")
        bss, bss_size = section(".bss")
        self.assertEqual(text, 0x40200000)
        self.assertEqual((text | rodata | data | root) % PAGE, 0)
        self.assertTrue(rodata <= config < config + config_size <= data)
        self.assertTrue(data <= bss <= root < root + len(tables) <= bss + bss_size <= 0x42000000)
        visited = set()
        pages = Counter()

        def walk(table, level, base):
            self.assertNotIn(table, visited)
            visited.add(table)
            self.assertTrue(root <= table <= root + len(tables) - PAGE)
            span = 1 << (39 - 9 * level)
            for index, desc in enumerate(struct.unpack_from("<512Q", tables, table - root)):
                if not desc & 1:
                    continue
                va = base + index * span
                pa = desc & 0x0000_FFFF_FFFF_F000
                if level < 3 and desc & 2:
                    walk(pa, level + 1, va)
                    continue
                self.assertGreater(level, 0)
                self.assertEqual(bool(desc & 2), level == 3)
                self.assertEqual(pa, va)
                self.assertTrue(desc & (1 << 10))  # Access flag
                attributes = ((desc >> 2) & 7, bool(desc & (1 << 7)), bool(desc & (1 << 54)))
                for address in range(va, va + span, PAGE):
                    if text <= address < rodata:
                        kind, expected = "RX", (4, True, False)
                    elif rodata <= address < data:
                        kind, expected = "RO-XN", (4, True, True)
                    elif 0x40000000 <= address < 0x60000000:
                        kind, expected = "RW-XN", (4, False, True)
                    elif 0x08000000 <= address < 0x0C000000:
                        kind, expected = "Device-XN", (0, False, True)
                    else:
                        self.fail(f"unexpected EL2 mapping at {address:#x}")
                    self.assertEqual(attributes, expected, f"VA {address:#x}, descriptor {desc:#x}")
                    pages[kind] += 1

        walk(root, 0, 0)
        self.assertEqual(pages, {
            "RX": (rodata - text) // PAGE, "RO-XN": (data - rodata) // PAGE,
            "RW-XN": ((512 << 20) - (data - text)) // PAGE, "Device-XN": (64 << 20) // PAGE,
        })
        print(f"Verified {len(visited)} EL2 tables and {sum(pages.values())} pages {dict(pages)}")

    def test_default_guest_and_el2_permissions(self):
        self.build()
        uart = self.boot("cortex-a53", DONE, audit=True)
        self.assertIn("IPA=39-bit, entry=0x0000000050080000", uart)
        self.assertIn("[EL1-GUEST] Stage-2 MMIO", uart)

    def test_high_ipa_guest_and_narrow_cpu(self):
        self.build("--features", "qemu-ipa48")
        uart = self.boot("max", DONE)
        self.assertIn("IPA=48-bit, entry=0x0000008050080000", uart)
        self.assertIn("AT S12E1R verified Stage-2 split, remap and reclamation", uart)
        self.assertIn("[EL1-GUEST] Stage-2 MMIO", uart)
        uart = self.boot("cortex-a53", REJECTED)
        self.assertNotIn("launching", uart)
        self.assertNotIn("[EL1-GUEST]", uart)


if __name__ == "__main__":
    unittest.main(verbosity=2)
