#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
if [[ "${1:-}" != --guests ]]; then
    scripts/docker-env.sh build-rk3588-guests
    exec scripts/docker-env.sh exec --offline ./scripts/build/build_kernel.sh --rk3588 --dual-os
fi

for tool in aarch64-linux-gnu-gcc aarch64-linux-gnu-ld aarch64-linux-gnu-as aarch64-linux-gnu-objcopy git; do
    command -v "$tool" >/dev/null || { echo "Guest builder is missing $tool" >&2; exit 1; }
done
scripts/build/prepare_dual_os_images.sh
scripts/build/build_threadx_guest.sh

output="$root/out/rk3588/studio"
mkdir -p "$output"
work="$(mktemp -d "$output/loader.XXXXXXXX")"
trap 'rm -rf -- "$work"' EXIT
aarch64-linux-gnu-as -o "$work/loader.o" scripts/board/rk3588_ram_loader.S
aarch64-linux-gnu-objcopy -O binary -j .text "$work/loader.o" "$work/ram-loader.bin"
mv -f -- "$work/ram-loader.bin" "$output/ram-loader.bin"
