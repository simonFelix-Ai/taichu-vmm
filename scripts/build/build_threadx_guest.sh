#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
guest_dir="$repo_dir/vmm/guests/threadx"
out_dir="$repo_dir/out/guest-images"
cache_dir="$out_dir/cache"
version=v6.4.5.202504_rel
revision=4b6e8100d932a3a67b34c6eb17f84f3bffb9e2ae
cross="${CROSS_COMPILE:-aarch64-linux-gnu-}"
mkdir -p "$cache_dir"
build_dir="$(mktemp -d "$cache_dir/build-threadx.XXXXXXXX")"
trap 'rm -rf -- "$build_dir"' EXIT

if [[ -n "${THREADX_SRC_DIR:-}" ]]; then
    source_dir="$(cd "$THREADX_SRC_DIR" && pwd)"
else
    source_dir="$cache_dir/threadx-$version"
    if [[ ! -f "$source_dir/common/inc/tx_api.h" ]]; then
        if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
            echo "Offline mode requires cached $source_dir or THREADX_SRC_DIR" >&2
            exit 1
        fi
        git clone --quiet --depth 1 --branch "$version" \
            https://github.com/eclipse-threadx/threadx.git "$build_dir/src"
        if [[ "$(git -C "$build_dir/src" rev-parse HEAD)" != "$revision" ]]; then
            echo "Unexpected revision for Eclipse ThreadX $version" >&2
            exit 1
        fi
        if ! mv -T -- "$build_dir/src" "$source_dir"; then
            test -f "$source_dir/common/inc/tx_api.h"
        fi
    fi
    if [[ "$(git -C "$source_dir" rev-parse HEAD)" != "$revision" ]]; then
        echo "Cached Eclipse ThreadX checkout must be at $revision" >&2
        exit 1
    fi
fi

port_dir="$source_dir/ports/cortex_a55/gnu"
test -f "$port_dir/inc/tx_port.h"
flags=(
    -DEL1 -DTX_INCLUDE_USER_DEFINE_FILE
    -I"$guest_dir" -I"$port_dir/inc" -I"$source_dir/common/inc"
    -O2 -ffreestanding -fno-builtin -mgeneral-regs-only
    -fno-stack-protector -fno-pic -fno-pie -ffunction-sections -fdata-sections
    -Wall -Wextra
)

sources=("$guest_dir/boot.S" "$guest_dir/main.c" "$source_dir"/common/src/*.c "$port_dir"/src/*.c "$port_dir"/src/*.S)
objects=()
commands=()
for src in "${sources[@]}"; do
    # The upstream example initializes physical hardware and is supplied by the guest.
    [[ "${src##*/}" != tx_initialize_low_level.S ]] || continue
    obj="$build_dir/$(basename "$src").o"
    objects+=("$obj")
    printf -v command '%q ' "${cross}gcc" "${flags[@]}" -c "$src" -o "$obj"
    commands+=("$command")
done
printf '%s\0' "${commands[@]}" | xargs -0 -r -P "${JOBS:-8}" -I '{}' bash -c '{}'

"${cross}ld" -nostdlib --gc-sections -T "$guest_dir/linker.ld" \
    -o "$build_dir/threadx.elf" "${objects[@]}"
"${cross}objcopy" -O binary "$build_dir/threadx.elf" "$build_dir/threadx.bin"
cp -- "$source_dir/LICENSE.txt" "$build_dir/threadx.LICENSE.txt"
mv -f -- "$build_dir/threadx.elf" "$build_dir/threadx.LICENSE.txt" "$build_dir/threadx.bin" "$out_dir/"
printf 'Built %s (%s bytes)\n' "$out_dir/threadx.bin" "$(stat -c %s "$out_dir/threadx.bin")"
