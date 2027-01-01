#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TIMEOUT_SEC="${TAICHU_QEMU_DUAL_TIMEOUT:-60}"

BUILD="0"
INTERACTIVE="0"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --build)
            BUILD="1"
            shift
            ;;
        --interactive|-i)
            INTERACTIVE="1"
            shift
            ;;
        *)
            echo "[run_qemu_dual.sh] ERROR: Unknown option '$1'" >&2
            exit 1
            ;;
    esac
done

if [[ -f "${SCRIPT_DIR}/taichu-kernel" ]]; then
    KERNEL_ELF="${SCRIPT_DIR}/taichu-kernel"
    IMG_DIR="${TAICHU_GUEST_IMG_DIR:-${SCRIPT_DIR}/guest-images}"
    LOG_FILE="${TAICHU_QEMU_DUAL_LOG:-${SCRIPT_DIR}/taichu_qemu_dual.log}"
else
    TAICHU_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
    KERNEL_ELF="${TAICHU_DIR}/out/kernel-dual/aarch64-unknown-none-softfloat/release/taichu-kernel"
    IMG_DIR="${TAICHU_GUEST_IMG_DIR:-${TAICHU_DIR}/out/guest-images}"
    LOG_FILE="${TAICHU_QEMU_DUAL_LOG:-${TAICHU_DIR}/out/logs/taichu_qemu_dual.log}"
    if [[ "${BUILD}" == "1" || ! -f "${KERNEL_ELF}" ]]; then
        "${TAICHU_DIR}/scripts/build/build_kernel.sh" --dual-os
    fi
fi

if ! command -v qemu-system-aarch64 >/dev/null 2>&1; then
    echo "[run_qemu_dual.sh] ERROR: qemu-system-aarch64 not found in PATH." >&2
    exit 1
fi

if [[ "${INTERACTIVE}" == "1" ]]; then
    DTB_FILE="${IMG_DIR}/linux-guest-interactive.dtb"
else
    DTB_FILE="${IMG_DIR}/linux-guest-auto.dtb"
fi

for req in \
    "${IMG_DIR}/Image" \
    "${IMG_DIR}/initramfs.cpio.gz" \
    "${DTB_FILE}" \
    "${IMG_DIR}/freertos.bin"
do
    if [[ ! -f "${req}" ]]; then
        echo "[run_qemu_dual.sh] ERROR: Missing guest artifact: ${req}" >&2
        exit 1
    fi
done

# QEMU uses doubled commas for literal commas in -device property values.
LOADER_DIR="${IMG_DIR//,/,,}"
QEMU_ARGS=(
    -machine "virt,gic-version=3,virtualization=true"
    -cpu cortex-a53
    -smp 4
    -m 1024M
    -nographic
    -serial mon:stdio
    -kernel "${KERNEL_ELF}"
    -device "loader,file=${LOADER_DIR}/Image,addr=0x50200000,force-raw=on"
    -device "loader,file=${DTB_FILE//,/,,},addr=0x54000000,force-raw=on"
    -device "loader,file=${LOADER_DIR}/initramfs.cpio.gz,addr=0x55000000,force-raw=on"
    -device "loader,file=${LOADER_DIR}/freertos.bin,addr=0x72000000,force-raw=on"
)

if [[ "${INTERACTIVE}" == "1" ]]; then
    echo "============================================================"
    echo "  Taichu Dual-OS Interactive Mode (Linux 6.6 BusyBox + FreeRTOS)"
    echo "  VM0 (pCPU 0..1): dom0-linux (BusyBox shell)"
    echo "  VM1 (pCPU 2):    freertos-vm1 (FreeRTOS V11.1.0 RTOS)"
    echo "  Keys: Ctrl+] toggles serial input Linux <-> FreeRTOS"
    echo "        poweroff -f (in Linux) or Ctrl+A X quits QEMU"
    echo "============================================================"
    exec qemu-system-aarch64 "${QEMU_ARGS[@]}"
fi

if [[ ! "$TIMEOUT_SEC" =~ ^[1-9][0-9]*$ ]]; then
    echo "[run_qemu_dual.sh] ERROR: Timeout must be a positive number of seconds." >&2
    exit 2
fi
mkdir -p "$(dirname "${LOG_FILE}")"
echo "[run_qemu_dual.sh] Launching Dual-OS QEMU verification (timeout=${TIMEOUT_SEC}s)..."

# The UART marker is printed before PSCI SYSTEM_OFF. Require a clean QEMU
# exit as well, and bound the wait even if the emulator ignores SIGTERM.
# Keep QEMU in the launcher's process group so cancelling a job stops it too.
status=0
timeout --foreground -k 2s "${TIMEOUT_SEC}s" qemu-system-aarch64 "${QEMU_ARGS[@]}" \
    </dev/null >"${LOG_FILE}" 2>&1 || status=$?

echo "----------------- DUAL-OS QEMU UART OUTPUT -----------------"
cat "${LOG_FILE}"
echo "------------------------------------------------------------"

if (( status != 0 )); then
    echo "[run_qemu_dual.sh] ERROR: QEMU exited with status $status (timeout ${TIMEOUT_SEC}s)." >&2
    exit "$status"
fi
# Some QEMU versions report external termination but still exit zero.
if grep -qF 'qemu-system-aarch64: terminating on signal ' "${LOG_FILE}"; then
    echo "[run_qemu_dual.sh] ERROR: QEMU was terminated by a signal." >&2
    exit 1
fi
if grep -Eq '\[TAICHU-EL2\] (PANIC:|Fatal EL2 trap|Contained (VM )?fault|PSCI CPU_ON failed)|\[TAICHU-GUEST\] (ERR |unloaded slot 2)' "${LOG_FILE}"; then
    echo "[run_qemu_dual.sh] ERROR: Guest or EL2 failure in UART log." >&2
    exit 1
fi

for marker in \
    "CurrentEL=EL2" \
    ".h1cfg verified:" \
    "DMA assignment disabled (no EL2 IOMMU domains)" \
    "WXN=1" \
    "Dual-OS verified:" \
    "pCPU 2 launching 'freertos-vm1'" \
    "pCPU 1 launching 'dom0-linux' vCPU 1" \
    "[FreeRTOS] FreeRTOS Kernel" \
    "[TAICHU-EL2] Dual-OS shutdown requested by 'dom0-linux'" \
    "[TAICHU-EL2] System shutdown complete"
do
    if ! grep -qF "${marker}" "${LOG_FILE}"; then
        echo "[run_qemu_dual.sh] ERROR: Missing expected marker: ${marker}" >&2
        exit 1
    fi
done

# EL2 forwards Linux bytes immediately but emits background FreeRTOS lines
# atomically. A complete heartbeat (including its newline) can split even a
# Linux panic. Keep the original log intact and reassemble only those lines.
heartbeat_re='^(.*)\[FreeRTOS\] heartbeat #([1-9][0-9]*) tick=([0-9]+) queue_msgs=([0-9]+)'
heartbeat_re+='( heap_free=[0-9]+B tasks=[0-9]+ \(EL1 RTOS alive\))?$'
busybox_re='\[LINUX-BUSYBOX\] VERIFY_OK: uname=[^[:space:]]+ cpus=2 busybox=BusyBox([[:space:]]|$)'
pending=
last_beat=0 last_tick=-1 last_msgs=-1
linux_booted=0 busybox_verified=0
while IFS= read -r line || [[ -n "$line$pending" ]]; do
    line=${line%$'\r'}
    if [[ $line =~ $heartbeat_re ]]; then
        pending+=${BASH_REMATCH[1]}
        beat=$((10#${BASH_REMATCH[2]}))
        # The guest prints three beats 400 ms apart, then waits 5 s.
        if (( last_beat < 3 || beat <= 3 )); then
            tick=$((10#${BASH_REMATCH[3]}))
            msgs=$((10#${BASH_REMATCH[4]}))
            if (( beat != last_beat + 1 || tick <= last_tick || msgs <= last_msgs )); then
                echo "[run_qemu_dual.sh] ERROR: Invalid FreeRTOS heartbeat sequence or stalled worker." >&2
                exit 1
            fi
            last_beat=$beat last_tick=$tick last_msgs=$msgs
        fi
        continue
    fi
    line="$pending$line"
    pending=
    if [[ $line == *"Kernel panic"* || $line == *"[LINUX-BUSYBOX] VERIFY_FAIL"* ]]; then
        echo "[run_qemu_dual.sh] ERROR: Linux failure in UART log." >&2
        exit 1
    fi
    [[ $line == *"Booting Linux on physical CPU"* ]] && linux_booted=1
    [[ $line =~ $busybox_re ]] && busybox_verified=1
done < "$LOG_FILE"

if (( !linux_booted || !busybox_verified )); then
    echo "[run_qemu_dual.sh] ERROR: BusyBox did not verify two Linux CPUs." >&2
    exit 1
fi
if (( last_beat != 3 )); then
    echo "[run_qemu_dual.sh] ERROR: Missing first three FreeRTOS heartbeats." >&2
    exit 1
fi

echo "[run_qemu_dual.sh] SUCCESS: Linux SMP (BusyBox) + FreeRTOS ran concurrently and shut down cleanly."
