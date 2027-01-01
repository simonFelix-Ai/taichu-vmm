# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Replay UART transcripts through both standalone bundle runners, without a VM."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

if __package__:
    from .test_guest_lifecycle import Console
else:
    from test_guest_lifecycle import Console


COMMON = """CurrentEL=EL2
[TAICHU-EL2] .h1cfg verified: valid=true errors=0
[TAICHU-EL2] DMA assignment disabled (no EL2 IOMMU domains)
[TAICHU-EL2] Stage-1 MMU enabled (WXN=1)
[TAICHU-EL2] GICv3 Distributor/Redistributor/ICC initialized
[TAICHU-EL2] VBAR_EL2 installed at 0x40200800
"""
DONE = "[TAICHU-EL2] System shutdown complete\n"
SMOKE = COMMON + """[TAICHU-EL2] launching 'dom0-linux' (IPA=39-bit, entry=0x0000000050080000)
[EL1-GUEST] Stage-2 MMIO -> vPL011 UART OK
[EL1-GUEST] CNTVCT_EL0 + Vpci(0x1AF4:0x1110) + HVC(GET_VERSION/PUTCHAR/IVSHMEM) OK
[TAICHU-EL2] VM Shutdown Telemetry Summary
  EL1->EL2 Cycles: 256x HVC=456 ticks (28 ns/call) | 64x Vpci MMIO=123 ticks (30 ns/trap)
  IPC/Mem: ivshmem_doorbells=1 frames_used=4/4096
""" + DONE
BEAT1 = "[FreeRTOS] heartbeat #1 tick=0 queue_msgs=0\n"
BEAT3 = "[FreeRTOS] heartbeat #3 tick=80 queue_msgs=2 heap_free=43936B tasks=5 (EL1 RTOS alive)\n"
BEAT4 = "[FreeRTOS] heartbeat #4 tick=580 queue_msgs=3 heap_free=43936B tasks=5 (EL1 RTOS alive)\n"
DUAL = COMMON + f"""[TAICHU-EL2] Dual-OS verified: Linux Image
[TAICHU-EL2] pCPU 2 launching 'freertos-vm1' vCPU 0
[TAICHU-GUEST] running slot 2 freertos-vm1
[FreeRTOS] FreeRTOS Kernel V11.1.0
{BEAT1}[    0.000000] Booting Linux on physical CPU 0x0
[    0.001000] Kernel command line: nr_cpus=2
[TAICHU-EL2] pCPU 1 launching 'dom0-linux' vCPU 1
[FreeRTOS] heartbeat #2 tick=40 queue_msgs=1
{BEAT3}[LINUX-BUSYBOX] VERIFY_OK: uname=6.6.142-0-virt cpus=2 busybox=BusyBox v1.36.1
[TAICHU-EL2] Dual-OS shutdown requested by 'dom0-linux'
""" + DONE


class RunnerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="Taichu, bundle ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for name in ("run_qemu.sh", "run_qemu_dual.sh"):
            shutil.copy(Path(__file__).with_name(name), self.root)
        (self.root / "taichu-kernel").write_bytes(b"ELF")
        images = self.root / "guest-images"
        images.mkdir()
        for name in ("Image", "initramfs.cpio.gz", "linux-guest-auto.dtb", "freertos.bin"):
            (images / name).write_bytes(b"payload")
        qemu = self.root / "qemu-system-aarch64"
        qemu.write_text("""#!/bin/sh
printf '%s\\n' "$@" > argv
cat transcript
if [ "$EXIT" = stall ]; then exec sleep 30; fi
exit "$EXIT"
""")
        qemu.chmod(0o755)

    def replay(self, dual, log, exit_code=0, success=False, newline="\r\n"):
        name = "run_qemu_dual.sh" if dual else "run_qemu.sh"
        (self.root / "transcript").write_bytes(log.replace("\n", newline).encode())
        # Only the stall case tests the deadline. Give ordinary transcript
        # replays time to start even during a concurrent SDK build.
        deadline = "1" if exit_code == "stall" else "5"
        env = dict(PATH=f"{self.root}:{os.environ['PATH']}", EXIT=str(exit_code),
                   TAICHU_QEMU_TIMEOUT=deadline, TAICHU_QEMU_DUAL_TIMEOUT=deadline)
        result = subprocess.run([self.root / name], cwd=self.root, env=env,
                                capture_output=True, text=True, timeout=10)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode == 0, success, output)
        self.assertEqual("SUCCESS:" in output, success, output)
        self.assertIn("CurrentEL=EL2", output)

    def test_exit_and_timeout_are_part_of_the_verdict(self):
        for dual, log in ((False, SMOKE), (True, DUAL)):
            for status in (0, 17, "stall"):
                with self.subTest(dual=dual, status=status):
                    self.replay(dual, log, status, success=status == 0)

    def test_timeout_keeps_emulator_in_the_callers_job_group(self):
        # A job manager cancels a runner and its children as one process group.
        qemu = self.root / "qemu-system-aarch64"
        qemu.write_text("""#!/bin/sh
python3 -S -c 'import os; print(os.getpgrp())' > emulator-group
cat transcript
""")
        for dual, log in ((False, SMOKE), (True, DUAL)):
            with self.subTest(dual=dual):
                self.replay(dual, log, success=True)
                self.assertEqual(int((self.root / "emulator-group").read_text()), os.getpgrp())

    def test_qemu_can_exit_zero_after_external_termination(self):
        message = "qemu-system-aarch64: terminating on signal 15 from pid 123 (python3)\n"
        for dual, log in ((False, SMOKE), (True, DUAL)):
            with self.subTest(dual=dual):
                self.replay(dual, log + message)

    def test_interactive_shutdown_checks_trailing_output(self):
        tail = self.root / "tail"
        for prefix, suffix in (("", ""), ("qemu-system-aarch64: terminating ", "on signal 15"),
                               ("", "PANIC: after UART marker")):
            with self.subTest(suffix=suffix):
                tail.write_text(suffix)
                with subprocess.Popen(["cat", tail], stdout=subprocess.PIPE) as proc:
                    console = Console(proc)
                    console.buffer = (DONE + prefix).encode()
                    if suffix:
                        with self.assertRaisesRegex(RuntimeError, "shutdown failed"):
                            console.wait_shutdown()
                    else:
                        console.wait_shutdown()

    def test_interactive_reassembles_linux_messages_around_heartbeats(self):
        tail = self.root / "tail"
        beat = BEAT4.replace("\n", "\r\n")
        for split in (0, 1, 12, len(beat) - 1):
            with self.subTest(split=split):
                tail.write_bytes((beat[split:] + BEAT3 + "\r\n~ # ").encode())
                with subprocess.Popen(["cat", tail], stdout=subprocess.PIPE) as proc:
                    console = Console(proc)
                    console.buffer = ("CPUs=0-1" + beat[:split]).encode()
                    self.assertEqual(console.expect("CPUs=0-1\r\n"), b"")
                    self.assertEqual(console.buffer, b"~ # ")
        tail.write_bytes(("Kernel pa" + beat + "nic\r\n").encode())
        with subprocess.Popen(["cat", tail], stdout=subprocess.PIPE) as proc:
            with self.assertRaisesRegex(RuntimeError, "Kernel panic"):
                Console(proc).expect("CPUs=0-1\r\n")
        tail.write_bytes(("CPUs=0-1" + beat.replace("tasks=5", "tasks=x") + "\r\n").encode())
        with subprocess.Popen(["cat", tail], stdout=subprocess.PIPE) as proc:
            with self.assertRaises(EOFError):
                Console(proc).expect("CPUs=0-1\r\n")

    def test_smoke_requires_measured_guest_activity(self):
        for old, new in (("HVC=456", "HVC=0"), ("MMIO=123", "MMIO=0"),
                         ("doorbells=1", "doorbells=0"), (DONE, "")):
            with self.subTest(field=old):
                self.replay(False, SMOKE.replace(old, new))

    def test_dual_quotes_commas_in_loader_paths_only(self):
        self.replay(True, DUAL, success=True)
        args = (self.root / "argv").read_text().splitlines()
        self.assertEqual(args[args.index("-kernel") + 1], str(self.root / "taichu-kernel"))
        directory = str(self.root / "guest-images").replace(",", ",,")
        for name in ("Image", "initramfs.cpio.gz", "linux-guest-auto.dtb", "freertos.bin"):
            self.assertTrue(any(arg.startswith(f"loader,file={directory}/{name},addr=")
                                for arg in args), args)

    def test_dual_reassembles_linux_output_around_heartbeats(self):
        log = DUAL.replace(BEAT3, "")
        for newline in ("\n", "\r\n"):
            with self.subTest(newline=newline):
                self.replay(True, log.replace("busybox=", "busybox" + BEAT3 + BEAT4 + "="),
                            success=True, newline=newline)
                boot = DUAL.replace(BEAT1, "").replace("Booting Linux", "Booting" + BEAT1 + " Linux")
                self.replay(True, boot, success=True, newline=newline)
                for error in ("Kernel pa" + BEAT4 + "nic", "[LINUX-BUSYBOX] VER" + BEAT4 + "IFY_FAIL"):
                    self.replay(True, DUAL.replace(DONE, error + "\n" + DONE), newline=newline)
        self.replay(True, DUAL.replace("busybox=", "busybox\n="))
        malformed = BEAT4.replace("tasks=5", "tasks=invalid")
        self.replay(True, DUAL.replace("busybox=", "busybox" + malformed + "="))

    def test_dual_requires_two_cpus_and_three_progressing_heartbeats(self):
        for old, new in ((" cpus=2 ", " cpus=1 "), (" cpus=2 ", " cpus=20 "),
                         ("heartbeat #1 ", "heartbeat #10 "),
                         ("heartbeat #2", "heartbeat #1"), (BEAT3, ""),
                         ("tick=0 ", "tick=40 "), ("queue_msgs=0", "queue_msgs=1"),
                         ("tick=80 ", "tick=39 "), ("queue_msgs=2", "queue_msgs=1"),
                         ("heartbeat #3", "heartbeat #4"),
                         (DONE, "[TAICHU-EL2] Contained fault on guest slot 2: test\n" + DONE),
                         (DONE, "[TAICHU-GUEST] unloaded slot 2\n" + DONE),
                         (DONE, "[TAICHU-EL2] PANIC: test\n" + DONE)):
            with self.subTest(replacement=new):
                self.replay(True, DUAL.replace(old, new))


if __name__ == "__main__":
    unittest.main()
