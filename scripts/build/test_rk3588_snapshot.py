# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Cross-build the RK3588 kernel in isolation. No hardware or guest downloads required."""

import os
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
TARGET = "aarch64-unknown-none-softfloat"
PAYLOAD_DIR = "TAICHU_RK3588_QUAL_PAYLOAD_DIR"
# VmOsImages in the compact boot configuration stores three (PA, IPA, size) triples.
IMAGES = (
    ("Image", 0x50200000, 48 << 20),
    ("linux-guest-test.dtb", 0x54000000, 1 << 20),
    ("initramfs-test.cpio.gz", 0x55000000, 16 << 20),
)


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.images = self.root / "images"
        self.images.mkdir()
        for name, _, limit in IMAGES:
            with (self.images / name).open("wb") as f:
                f.truncate(limit)

    def build(self, feature="rk3588-qual", *, standalone=False, rejected=None):
        env = os.environ.copy()
        if standalone:
            env.pop(PAYLOAD_DIR, None)
        else:
            env[PAYLOAD_DIR] = str(self.images)
        proc = subprocess.run(
            ["cargo", "build", "--release", "--offline", "--locked",
             "--manifest-path", "vmm/crates/taichu-kernel/Cargo.toml",
             "--target-dir", str(self.root), "--target", TARGET, "--features", feature],
            cwd=ROOT, env=env, capture_output=True, text=True,
        )
        if rejected:
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn(rejected, proc.stderr)
            return
        self.assertEqual(proc.returncode, 0, proc.stderr)
        kernel = (self.root / TARGET / "release/taichu-kernel").read_bytes()
        images = IMAGES
        if feature == "rk3588-workloads":
            # The model bank is guest-only and has no EL2 recovery snapshot.
            images = (*IMAGES[:2], ("initramfs-workloads.cpio", 0x80000000, 640 << 20))
        layout = b"".join(
            struct.pack("<QQQ", addr, addr, limit) for _, addr, limit in images
        )
        self.assertEqual(kernel.count(layout), 1, "unexpected embedded Linux payload ranges")

    def test_snapshot_sizes_and_rebuilds(self):
        self.build()  # Exact capacities are valid.
        for i, (name, _, limit) in enumerate(IMAGES):
            path = self.images / name
            for length in (0, limit + 1):
                with self.subTest(image=name, length=length):
                    with path.open("wb") as f:
                        f.truncate(length)
                    self.build(rejected=f"{name} must be a non-empty file")
            path.write_bytes(b"x" * (1537 + i))
        self.build()
        # Changing only one file must invalidate the cached boot configuration.
        dtb = self.images / "linux-guest-test.dtb"
        dtb.unlink()
        self.build(rejected=str(dtb))
        dtb.mkdir()
        self.build(rejected="linux-guest-test.dtb must be a non-empty file")
        # Standalone and model builds do not consume the standard guest files.
        self.build(standalone=True)
        self.build(feature="rk3588-workloads")


if __name__ == "__main__":
    unittest.main()
