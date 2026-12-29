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

QEMU_ARGS=(
    -machine "virt,gic-version=3,virtualization=true"
    -cpu cortex-a53
    -smp 4
    -m 1024M
    -nographic
    -serial mon:stdio
    -kernel "${KERNEL_ELF}"
    -device "loader,file=${IMG_DIR}/Image,addr=0x50200000,force-raw=on"
    -device "loader,file=${DTB_FILE},addr=0x54000000,force-raw=on"
    -device "loader,file=${IMG_DIR}/initramfs.cpio.gz,addr=0x55000000,force-raw=on"
    -device "loader,file=${IMG_DIR}/freertos.bin,addr=0x72000000,force-raw=on"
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

mkdir -p "$(dirname "${LOG_FILE}")"
rm -f "${LOG_FILE}"
echo "[run_qemu_dual.sh] Launching Dual-OS QEMU verification (timeout=${TIMEOUT_SEC}s)..."

qemu-system-aarch64 "${QEMU_ARGS[@]}" >"${LOG_FILE}" 2>&1 &
QEMU_PID=$!

cleanup() {
    if kill -0 "${QEMU_PID}" 2>/dev/null; then
        kill "${QEMU_PID}" 2>/dev/null || true
        wait "${QEMU_PID}" 2>/dev/null || true
    fi
}
trap cleanup EXIT

DEADLINE=$((SECONDS + TIMEOUT_SEC))
DONE_MARKER="[TAICHU-EL2] System shutdown complete"

while [[ ${SECONDS} -lt ${DEADLINE} ]]; do
    if [[ -f "${LOG_FILE}" ]] && grep -qF "${DONE_MARKER}" "${LOG_FILE}"; then
        # Wait briefly for QEMU PSCI SYSTEM_OFF exit
        for _ in 1 2 3 4 5; do
            if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
                break
            fi
            sleep 0.1
        done
        break
    fi
    if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
        break
    fi
    sleep 0.2
done

cleanup
trap - EXIT

echo "----------------- DUAL-OS QEMU UART OUTPUT -----------------"
cat "${LOG_FILE}" || true
echo "------------------------------------------------------------"

for marker in \
    "CurrentEL=EL2" \
    "DMA assignment disabled (no EL2 IOMMU domains)" \
    "WXN=1" \
    "Dual-OS verified:" \
    "pCPU 2 launching 'freertos-vm1'" \
    "pCPU 1 launching 'dom0-linux' vCPU 1" \
    "[FreeRTOS] FreeRTOS Kernel" \
    "[FreeRTOS] heartbeat #1" \
    "Booting Linux on physical CPU" \
    "[LINUX-BUSYBOX] VERIFY_OK:" \
    "cpus=2" \
    "${DONE_MARKER}"
do
    if ! grep -qF "${marker}" "${LOG_FILE}"; then
        echo "[run_qemu_dual.sh] ERROR: Missing expected marker: ${marker}" >&2
        exit 1
    fi
done

echo "[run_qemu_dual.sh] SUCCESS: Linux 6.6 SMP (BusyBox) + FreeRTOS V11.1.0 ran concurrently and shut down cleanly."
