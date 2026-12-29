#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TIMEOUT_SEC="${TAICHU_QEMU_TIMEOUT:-15}"

if [[ -f "${SCRIPT_DIR}/taichu-kernel" ]]; then
    KERNEL_ELF="${SCRIPT_DIR}/taichu-kernel"
    LOG_FILE="${TAICHU_QEMU_LOG:-${SCRIPT_DIR}/taichu_qemu_boot.log}"
else
    TAICHU_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
    KERNEL_ELF="${TAICHU_DIR}/out/cargo/aarch64-unknown-none-softfloat/release/taichu-kernel"
    LOG_FILE="${TAICHU_QEMU_LOG:-${TAICHU_DIR}/out/logs/taichu_qemu_boot.log}"
    if [[ "${1:-}" == "--build" || ! -f "${KERNEL_ELF}" ]]; then
        "${TAICHU_DIR}/scripts/build/build_kernel.sh"
    fi
fi

if ! command -v qemu-system-aarch64 >/dev/null 2>&1; then
    echo "[run_qemu.sh] ERROR: qemu-system-aarch64 not found in PATH." >&2
    echo "[run_qemu.sh] Hint: Install the QEMU package that provides qemu-system-aarch64." >&2
    exit 1
fi

mkdir -p "$(dirname "${LOG_FILE}")"
rm -f "${LOG_FILE}"
echo "[run_qemu.sh] Launching qemu-system-aarch64 (GICv3, EL2 virtualization=true, 4x Cortex-A53, 512M RAM)..."

qemu-system-aarch64 \
    -machine virt,gic-version=3,virtualization=true \
    -cpu cortex-a53 \
    -smp 4 \
    -m 512M \
    -nographic \
    -serial mon:stdio \
    -kernel "${KERNEL_ELF}" \
    >"${LOG_FILE}" 2>&1 &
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
        break
    fi
    if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
        break
    fi
    sleep 0.2
done

cleanup
trap - EXIT

echo "-------------------- QEMU UART OUTPUT --------------------"
cat "${LOG_FILE}" || true
echo "----------------------------------------------------------"

for marker in \
    "CurrentEL=EL2" \
    ".h1cfg verified:" \
    "DMA assignment disabled (no EL2 IOMMU domains)" \
    "Stage-1 MMU enabled" \
    "WXN=1" \
    "IPA=39-bit" \
    "VBAR_EL2 installed" \
    "[EL1-GUEST] Stage-2 MMIO -> vPL011 UART OK" \
    "[EL1-GUEST] CNTVCT_EL0 + Vpci(0x1AF4:0x1110) + HVC(GET_VERSION/PUTCHAR/IVSHMEM) OK" \
    "[TAICHU-EL2] VM Shutdown Telemetry Summary" \
    "EL1->EL2 Cycles:" \
    "${DONE_MARKER}"
do
    if ! grep -qF "${marker}" "${LOG_FILE}"; then
        echo "[run_qemu.sh] ERROR: Missing expected marker: ${marker}" >&2
        exit 1
    fi
done

echo "[run_qemu.sh] SUCCESS: All EL2 boot, Stage-2 EL1 guest, vPL011 MMIO, Vpci, CNTVCT, HVC, and shutdown markers verified."
