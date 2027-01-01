#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
set -euo pipefail

TAICHU_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" != "1" ]]; then
    exec "${TAICHU_DIR}/scripts/docker-env.sh" exec --offline ./scripts/build/build_kernel.sh "$@"
fi
TARGET="aarch64-unknown-none-softfloat"
TARGET_DIR="${TAICHU_DIR}/out/cargo"
BIN_NAME="taichu.bin"
FEATURE_ARGS=()
features=()
dual_os=false
rk3588=false
rk3588_qual=false
rk3588_workloads=false

for option in "$@"; do
    case "${option}" in
        --dual-os) dual_os=true ;;
        --rk3588) rk3588=true ;;
        --rk3588-qual) rk3588=true; dual_os=true; rk3588_qual=true ;;
        --rk3588-workloads) rk3588=true; dual_os=true; rk3588_workloads=true ;;
        *)
            echo "Usage: $0 [--dual-os] [--rk3588 | --rk3588-qual | --rk3588-workloads]" >&2
            exit 2
            ;;
    esac
done

if "${dual_os}"; then
    TARGET_DIR="${TAICHU_DIR}/out/kernel-dual"
    BIN_NAME="taichu-dual.bin"
    features+=(dual-os)
fi
if "${rk3588}"; then
    TARGET_DIR="${TAICHU_DIR}/out/kernel-rk3588"
    BIN_NAME="taichu-rk3588.img"
    features+=(rk3588)
    if "${dual_os}"; then
        TARGET_DIR+="-dual"
        BIN_NAME="taichu-rk3588-dual.img"
    fi
fi
if "${rk3588_qual}"; then
    TARGET_DIR="${TAICHU_DIR}/out/kernel-rk3588-qualification"
    BIN_NAME="taichu-rk3588-qual.img"
    features+=(rk3588-qual)
fi
if "${rk3588_workloads}"; then
    TARGET_DIR="${TAICHU_DIR}/out/kernel-rk3588-workloads"
    BIN_NAME="taichu-rk3588-workloads.img"
    features+=(rk3588-workloads)
fi
if [[ "${#features[@]}" -gt 0 ]]; then
    FEATURE_ARGS=(--features "${features[*]}")
fi

OBJCOPY_BIN=""
for candidate in "${OBJCOPY:-}" aarch64-linux-gnu-objcopy rust-objcopy llvm-objcopy; do
    if [[ -n "${candidate}" ]] && command -v "${candidate}" >/dev/null 2>&1; then
        OBJCOPY_BIN="${candidate}"
        break
    fi
done
if [[ -z "${OBJCOPY_BIN}" ]]; then
    echo "[build_kernel] No AArch64 objcopy found. Run inside the SDK or set OBJCOPY." >&2
    exit 1
fi

cd "${TAICHU_DIR}"
if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
    export CARGO_NET_OFFLINE=true
fi
cargo build --locked --release --manifest-path vmm/crates/taichu-kernel/Cargo.toml \
    --target "${TARGET}" --target-dir "${TARGET_DIR}" "${FEATURE_ARGS[@]}"
RELEASE_DIR="${TARGET_DIR}/${TARGET}/release"
"${OBJCOPY_BIN}" -O binary \
    --dump-section ".taichu_boot_config=${RELEASE_DIR}/boot.h1cfg" \
    "${RELEASE_DIR}/taichu-kernel" "${RELEASE_DIR}/${BIN_NAME}"
printf '[build_kernel] ELF: %s\n[build_kernel] Binary: %s\n[build_kernel] Configuration: %s\n' \
    "${RELEASE_DIR}/taichu-kernel" "${RELEASE_DIR}/${BIN_NAME}" "${RELEASE_DIR}/boot.h1cfg"
