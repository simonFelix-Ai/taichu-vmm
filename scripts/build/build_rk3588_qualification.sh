#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" != "1" ]]; then
    exec scripts/docker-env.sh exec bash scripts/build/build_rk3588_qualification.sh
fi

output="$PWD/out/rk3588/qualification"
mkdir -p "$output"
TAICHU_RK3588_QUALIFY=1 scripts/build/prepare_dual_os_images.sh

version=0.19.05
archive="$output/stress-ng-$version.tar.gz"
if [[ ! -s "$archive" ]]; then
    if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
        echo "Offline mode requires cached $archive" >&2
        exit 1
    fi
    curl -fLsS --retry 2 --connect-timeout 10 --max-time 120 \
        "https://codeload.github.com/stress-ng/stress-ng/tar.gz/refs/tags/V$version" -o "$archive.tmp"
    mv "$archive.tmp" "$archive"
fi
echo "9712c5505602c6db8017c15a2659a3185f5a4f81ddde745e9f45f9e10a9f86c4  $archive" | sha256sum --check
stress_src="$output/stress-ng-$version"
if [[ ! -x "$stress_src/stress-ng" ]]; then
    tar -xzf "$archive" -C "$output"
    STATIC=1 CC=aarch64-linux-gnu-gcc CXX=aarch64-linux-gnu-gcc \
        make -C "$stress_src" -j "${JOBS:-$(nproc)}" >"$output/stress-ng-build.log" 2>&1
    aarch64-linux-gnu-strip "$stress_src/stress-ng"
fi

stage="$(mktemp -d "$output/.build.XXXXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
rootfs="$stage/rootfs"
mkdir -m 700 "$rootfs"
gzip -dc out/guest-images/initramfs.cpio.gz | (cd "$rootfs" && cpio --quiet -id)
install -m 755 "$stress_src/stress-ng" "$rootfs/bin/stress-ng"
aarch64-linux-gnu-gcc -static -O2 -Wall -Wextra -Werror -s \
    -o "$rootfs/bin/ringcheck" vmm/guests/linux/rk3588_ringcheck.c
python3 - "$rootfs/init" <<'PY'
from pathlib import Path
import sys

init = Path(sys.argv[1])
original = init.read_text()
marker = "exec </dev/console >/dev/console 2>&1"
assert original.count(marker) == 1
init.write_text(original.replace(marker, marker + """
ringcheck recover || echo '[RKQUAL] journal recovery failed'
printf '[RKQUAL] ready cpus=%s\\n' "$(cat /sys/devices/system/cpu/online)"
"""))
PY
(cd "$rootfs" &&
    find . -exec touch -h -d @0 {} + &&
    find . -print0 | sort -z | cpio --quiet -o --reproducible --null -H newc --owner=0:0 | gzip -n) \
    >"$stage/initramfs-test.cpio.gz"

install -m 644 out/guest-images/Image out/guest-images/freertos-test.bin "$stage/"
dtb="$stage/linux-guest-test.dtb"
install -m 644 out/guest-images/linux-guest-interactive.dtb "$dtb"
fdtput -t x "$dtb" /chosen linux,initrd-end 0 "$(printf '%x' "$((0x55000000 + $(stat -c%s "$stage/initramfs-test.cpio.gz")))")"
fdtput -t s "$dtb" /chosen bootargs \
    "console=ttyAMA0,115200 rdinit=/init loglevel=4 panic=1 iomem=relaxed"

# Check the completed DTB and compressed initrd against the VMM snapshot
# capacities before replacing any files in the working boot set.
TAICHU_RK3588_QUAL_PAYLOAD_DIR="$stage" scripts/build/build_kernel.sh --rk3588-qual
install -m 644 out/kernel-rk3588-qualification/aarch64-unknown-none-softfloat/release/taichu-rk3588-qual.img "$stage/"
mv -f "$stage"/{Image,linux-guest-test.dtb,initramfs-test.cpio.gz,freertos-test.bin,taichu-rk3588-qual.img} "$output/"
