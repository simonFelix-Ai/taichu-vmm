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

if [[ ! "$TIMEOUT_SEC" =~ ^[1-9][0-9]*$ ]]; then
    echo "[run_qemu.sh] ERROR: Timeout must be a positive number of seconds." >&2
    exit 2
fi
mkdir -p "$(dirname "${LOG_FILE}")"
echo "[run_qemu.sh] Launching qemu-system-aarch64 (GICv3, EL2 virtualization=true, 4x Cortex-A53, 512M RAM)..."

# The UART marker is printed before PSCI SYSTEM_OFF. Require a clean QEMU
# exit as well, and bound the wait even if the emulator ignores SIGTERM.
# Keep QEMU in the launcher's process group so cancelling a job stops it too.
status=0
timeout --foreground -k 2s "${TIMEOUT_SEC}s" qemu-system-aarch64 \
    -machine virt,gic-version=3,virtualization=true \
    -cpu cortex-a53 \
    -smp 4 \
    -m 512M \
    -nographic \
    -serial mon:stdio \
    -kernel "${KERNEL_ELF}" \
    </dev/null >"${LOG_FILE}" 2>&1 || status=$?

echo "-------------------- QEMU UART OUTPUT --------------------"
cat "${LOG_FILE}"
echo "----------------------------------------------------------"

if (( status != 0 )); then
    echo "[run_qemu.sh] ERROR: QEMU exited with status $status (timeout ${TIMEOUT_SEC}s)." >&2
    exit "$status"
fi
# Some QEMU versions report external termination but still exit zero.
if grep -qF 'qemu-system-aarch64: terminating on signal ' "${LOG_FILE}"; then
    echo "[run_qemu.sh] ERROR: QEMU was terminated by a signal." >&2
    exit 1
fi
if grep -Eq '\[TAICHU-EL2\] (PANIC:|Fatal EL2 trap|Contained (VM )?fault|PSCI CPU_ON failed)' "${LOG_FILE}"; then
    echo "[run_qemu.sh] ERROR: Guest or EL2 failure in UART log." >&2
    exit 1
fi

for marker in \
    "CurrentEL=EL2" \
    ".h1cfg verified:" \
    "DMA assignment disabled (no EL2 IOMMU domains)" \
    "Stage-1 MMU enabled" \
    "WXN=1" \
    "IPA=39-bit" \
    "GICv3 Distributor/Redistributor/ICC initialized" \
    "VBAR_EL2 installed" \
    "[EL1-GUEST] Stage-2 MMIO -> vPL011 UART OK" \
    "[EL1-GUEST] CNTVCT_EL0 + Vpci(0x1AF4:0x1110) + HVC(GET_VERSION/PUTCHAR/IVSHMEM) OK" \
    "[TAICHU-EL2] VM Shutdown Telemetry Summary" \
    "[TAICHU-EL2] System shutdown complete"
do
    if ! grep -qF "${marker}" "${LOG_FILE}"; then
        echo "[run_qemu.sh] ERROR: Missing expected marker: ${marker}" >&2
        exit 1
    fi
done

if ! grep -Eq 'EL1->EL2 Cycles: 256x HVC=[1-9][0-9]* ticks .*64x Vpci MMIO=[1-9][0-9]* ticks ' "${LOG_FILE}" ||
   ! grep -Eq 'IPC/Mem: ivshmem_doorbells=1[[:space:]]' "${LOG_FILE}"; then
    echo "[run_qemu.sh] ERROR: Invalid HVC/MMIO timings or IVSHMEM delivery count." >&2
    exit 1
fi

echo "[run_qemu.sh] SUCCESS: All EL2 boot, Stage-2 EL1 guest, vPL011 MMIO, Vpci, CNTVCT, HVC, and shutdown markers verified."
