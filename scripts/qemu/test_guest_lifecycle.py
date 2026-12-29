# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors

"""Exercise both serial-managed guest slots with the dual OS QEMU images."""

import argparse
import os
from pathlib import Path
import select
import subprocess
import time


# AArch64 WFI / B .-4, or MOVZ / MOVK / HVC #0 with VM_SHUTDOWN in x0.
IDLE = "7f2003d5ffffff17"
SHUTDOWN = "00c0b0d2800080f2020000d4"
ERRORS = (b"Fatal EL2", b"PANIC:", b"[TAICHU-GUEST] ERR", b"Contained fault")


class Console:
    def __init__(self, proc):
        self.proc = proc
        self.buffer = b""

    def expect(self, marker, timeout=15):
        wanted = marker.encode()
        deadline = time.monotonic() + timeout
        while wanted not in self.buffer:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.proc.stdout], [], [], left)[0]:
                raise TimeoutError(f"missing {marker!r} after {self.buffer[-1024:]!r}")
            chunk = os.read(self.proc.stdout.fileno(), 16384)
            if not chunk:
                raise EOFError(self.buffer[-1024:])
            self.buffer += chunk
            if any(error in self.buffer for error in ERRORS):
                raise RuntimeError(self.buffer[-1024:])
        before, self.buffer = self.buffer.split(wanted, 1)
        return before

    def send(self, command):
        self.proc.stdin.write(command.encode() + b"\r")
        self.proc.stdin.flush()

    def check_slot(self, slot, expected):
        self.send("list")
        listing = self.expect("OK list")
        if f"slot {slot} {expected}".encode() not in listing:
            raise AssertionError(listing)

    def cycle(self, slot, index):
        name = f"guest{index}"
        image = SHUTDOWN if index % 3 == 1 else IDLE
        size = len(image) // 2
        self.send(f"prepare {slot} {name} {size}")
        self.expect(f"OK prepare {slot}")
        self.send(f"data {slot} {image}")
        self.expect(f"OK data {slot} {size}")
        if index % 3 == 2:
            # The stop may arrive before the target CPU installs VTTBR.
            self.send(f"start {slot}\runload {slot}")
        else:
            self.send(f"start {slot}")
            self.expect(f"running slot {slot} {name}")
            if image == IDLE:
                self.check_slot(slot, f"running {name}")
                self.send(f"unload {slot}")
        self.expect(f"unloaded slot {slot}")
        self.check_slot(slot, "empty")


def run(cycles):
    runner = Path(__file__).resolve().with_name("run_qemu_dual.sh")
    with subprocess.Popen(
        [str(runner), "--interactive"], stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    ) as proc:
        try:
            uart = Console(proc)
            uart.expect("BusyBox ready on Taichu VM0 (CPUs=2)", timeout=90)
            uart.send("\x1c")  # Ctrl+backslash enters the EL2 management console.
            uart.expect("OK console")
            uart.check_slot(2, "running freertos-vm1")
            for slot in (3, 2):
                if slot == 2:
                    uart.send("unload 2")
                    uart.expect("unloaded slot 2")
                for index in range(cycles):
                    uart.cycle(slot, index)
            uart.send("exit")
            uart.expect("OK exit")
            uart.send("poweroff -f")
            uart.expect("System shutdown complete")
            if proc.wait(timeout=10):
                raise RuntimeError("QEMU exited unsuccessfully")
            print(f"Linux SMP powered off cleanly after {cycles} cycles per slot")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cycles", type=int, default=6, help="cycles per slot (minimum 3)")
    args = parser.parse_args()
    if args.cycles < 3:
        parser.error("choose at least 3 cycles to cover all exit paths")
    run(args.cycles)
