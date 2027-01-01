# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Check vGIC delivery, timer PPIs and cross-VM IVSHMEM in the dual-OS kernel."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time

if __package__:
    from .test_el2_mmu import qmp
else:
    from test_el2_mmu import qmp


ROOT = Path(__file__).resolve().parents[2]
KERNEL = ROOT / "out/kernel-dual/aarch64-unknown-none-softfloat/release/taichu-kernel"


def qemu(linux, slot):
    return [
        "qemu-system-aarch64", "-machine", "virt,gic-version=3,virtualization=true",
        "-cpu", "cortex-a53", "-smp", "4", "-m", "1024M", "-display", "none", "-monitor", "none",
        "-kernel", KERNEL,
        "-device", f"loader,file={linux},addr=0x50200000,force-raw=on",
        "-device", "loader,file=guest.dtb,addr=0x54000000,force-raw=on",
        "-device", f"loader,file={slot},addr=0x72000000,force-raw=on",
    ]


def check_interrupts(folder, linux, slot, marker):
    result = subprocess.run(qemu(linux, slot) + ["-serial", "stdio"],
                            cwd=folder, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, timeout=30, text=True, errors="replace")
    print(result.stdout)
    result.check_returncode()
    if (marker not in result.stdout
            or "qemu-system-aarch64: terminating on signal" in result.stdout
            or "PANIC:" in result.stdout or "Fatal EL2" in result.stdout
            or "Contained fault" in result.stdout
            or "[TAICHU-EL2] System shutdown complete" not in result.stdout):
        raise SystemExit(f"Interrupt or shutdown verification failed for {linux}")


def check_slot_unload(folder):
    # Keep VM0 idle while the guest on CPU 2 exits with its PPI deferred.
    command = qemu("idle.bin", "slot.bin") + ["-serial", "file:uart.log", "-qmp", "stdio"]
    uart = Path(folder, "uart.log")
    uart.touch()
    with subprocess.Popen(command, cwd=folder, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as proc:
        try:
            if "QMP" not in json.loads(proc.stdout.readline()):
                raise RuntimeError("missing QMP greeting")
            qmp(proc, "qmp_capabilities")
            deadline = time.monotonic() + 20
            while "[TAICHU-GUEST] unloaded slot 2" not in (log := uart.read_text(errors="replace")):
                if proc.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError(f"slot 2 did not unload\n{log}")
                time.sleep(0.02)
            if "TIMER: slot exiting with deferred interrupt" not in log:
                raise RuntimeError(f"slot did not reach deferred state\n{log}")
            qmp(proc, "stop")
            # Read the physical GICR_ISENABLER0 of CPU 2 on QEMU virt.
            address = 0x080A0000 + 2 * 0x20000 + 0x10100
            qmp(proc, "pmemsave", val=address, size=4, filename="gicr")
            enabled = int.from_bytes(Path(folder, "gicr").read_bytes(), "little")
            if not enabled & (1 << 27):
                raise RuntimeError(f"PPI 27 still masked after unload, GICR_ISENABLER0={enabled:#x}")
            print(f"Slot 2 unloaded with timer PPI restored, GICR_ISENABLER0={enabled:#x}")
            qmp(proc, "quit")
            if proc.wait(timeout=5):
                raise RuntimeError("QEMU exited unsuccessfully")
        finally:
            if proc.poll() is None:
                proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", action="store_true", help="build the dual-OS kernel first")
    args = parser.parse_args()
    if args.build:
        subprocess.run([ROOT / "scripts/build/build_kernel.sh", "--dual-os"], check=True)
    with tempfile.TemporaryDirectory() as folder:
        for source, image, flags in (
            ("timer_ppi.S", "Image", []),
            ("timer_ppi.S", "slot.bin", ["--defsym", "MANAGED_SLOT=1"]),
            ("ivshmem.S", "ivshmem.bin", []),
            ("vgic.S", "vgic.bin", []),
        ):
            probe = Path(__file__).resolve().with_name(source)
            subprocess.run(["aarch64-linux-gnu-as", *flags, "-o", "probe.o", probe],
                           cwd=folder, check=True)
            subprocess.run(["aarch64-linux-gnu-objcopy", "-O", "binary", "probe.o", image],
                           cwd=folder, check=True)
        subprocess.run(["dtc", "-I", "dts", "-O", "dtb", "-o", "guest.dtb", "-"],
                       cwd=folder, check=True, input=b"/dts-v1/; / {};")
        # WFI, B .-4, padded with Linux Image magic so either VM can idle.
        idle = bytes.fromhex("7f2003d5ffffff17") + bytes(48) + b"ARMd" + bytes(4)
        Path(folder, "idle.bin").write_bytes(idle)
        check_interrupts(folder, "Image", "idle.bin", "TIMER: three deferred interrupts delivered")
        check_slot_unload(folder)
        check_interrupts(folder, "vgic.bin", "idle.bin",
                         "VGIC: SGI, timer, remote PPI, SPI handoff and CPU hotplug passed")
        check_interrupts(folder, "ivshmem.bin", "ivshmem.bin",
                         "IVSHMEM: MMIO and HVC delivered across VMs")


if __name__ == "__main__":
    main()
