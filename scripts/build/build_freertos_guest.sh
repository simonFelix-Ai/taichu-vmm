#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Compile the downloaded FreeRTOS kernel for either guest image pipeline.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
output="${1:?guest output directory}"
kernel="${2:?FreeRTOS kernel directory}"
name="${3:-freertos}"
force="${4:-0}"
guest=vmm/guests/freertos
port="$kernel/portable/GCC/ARM_AARCH64_SRE"
defines=(-DGUEST)
case "$name" in
    freertos) ;;
    freertos-test) defines+=(-DRK3588_QUALIFY) ;;
    *) echo "Unknown FreeRTOS guest: $name" >&2; exit 2 ;;
esac

sources=(
    "$guest/main.c"
    "$kernel/tasks.c" "$kernel/queue.c" "$kernel/list.c"
    "$kernel/portable/MemMang/heap_4.c" "$port/port.c"
)
inputs=(
    "${BASH_SOURCE[0]}" "${sources[@]}" "$guest"/*.h "$guest"/include/*.h
    "$guest/boot.S" "$guest/linker.ld" "$guest/../virt_mmio.h" "$guest/../rk3588_qual_ipc.h"
    "$kernel"/include/*.h "$port"/*.h "$port/portASM.S"
)
target="$output/$name"
if [[ $force != 1 && -s $target.bin && -s $target.elf ]]; then
    rebuild=0
    for input in "${inputs[@]}"; do
        if [[ ! -f $input || $input -nt $target.bin ]]; then
            rebuild=1
            break
        fi
    done
    if [[ $rebuild == 0 ]]; then exit 0; fi
fi

if command -v aarch64-linux-gnu-gcc >/dev/null; then
    compiler=(aarch64-linux-gnu-gcc)
elif command -v clang >/dev/null; then
    compiler=(clang --target=aarch64-none-elf)
else
    echo 'FreeRTOS requires aarch64-linux-gnu-gcc or clang.' >&2
    exit 1
fi

run_binutils() {
    if command -v "$1" >/dev/null; then
        "$@"
    else
        "$root/scripts/docker-env.sh" exec --offline "$@"
    fi
}

# Keep all intermediate objects private to this build. Publish the binary
# only after the link and objcopy both succeed, even on a forced rebuild.
output="${output#"$root"/}"
mkdir -p "$output"
work="$(mktemp -d "$output/.$name.XXXXXXXX")"
trap 'rm -rf -- "$work"' EXIT
sed 's/^[[:space:]]*;/\/\//' "$port/portASM.S" > "$work/portASM.S"

includes=(-I"$guest" -I"$guest/include" -I"$kernel/include" -I"$port")
# The MMU is off at boot. Neither unaligned accesses nor SIMD copies are safe.
cflags=(-mgeneral-regs-only -mstrict-align -fno-builtin -O2 -Wall -Wextra)
objects=()
echo "[freertos] Building $name with ${compiler[*]}"
for source in "${sources[@]}" "$guest/boot.S" "$work/portASM.S"; do
    obj="$work/$(basename "${source%.*}").o"
    flags=()
    if [[ $source == *.c ]]; then flags=("${cflags[@]}"); fi
    "${compiler[@]}" "${defines[@]}" -ffreestanding "${flags[@]}" "${includes[@]}" -c "$source" -o "$obj"
    objects+=("$obj")
done
run_binutils aarch64-linux-gnu-ld -nostdlib -T "$guest/linker.ld" -o "$work/$name.elf" "${objects[@]}"
run_binutils aarch64-linux-gnu-objcopy -O binary "$work/$name.elf" "$work/$name.bin"
mv -f -- "$work/$name.elf" "$target.elf"
mv -f -- "$work/$name.bin" "$target.bin"
echo "[freertos] Built $target.bin ($(stat -c%s "$target.bin") bytes)"
