#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
operation="$1"
port="$2"
slot="$3"
guest="$4"
trials="$5"
stress="$6"
throughput_trials=3
images=out/guest-images
vmm=out/kernel-rk3588-dual/aarch64-unknown-none-softfloat/release/taichu-rk3588-dual.img
data=out/rk3588/studio
loader="$data/ram-loader.bin"

[[ "$port" =~ ^COM[1-9][0-9]{0,2}$ ]] || { echo 'Invalid Windows serial port' >&2; exit 2; }
mkdir -p "$data"
exec 9>"$data/$port.lock"
flock -n 9 || { echo "Another Studio process is using $port" >&2; exit 1; }
printf 'STUDIO_PORT %s\n' "$port"

windows_path() {
    wslpath -w "$root/$1"
}

run_ps() {
    local script="$1"
    shift
    powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass \
        -File "$(windows_path "scripts/board/$script.ps1")" -PortName "$port" "$@"
}

control() {
    run_ps control_rk3588 -Action "$@"
}

require_boot_images() {
    local file
    for file in "$loader" "$vmm" "$images/Image" "$images/linux-guest-interactive.dtb" "$images/initramfs.cpio.gz" "$images/freertos.bin"; do
        if [[ ! -s "$file" ]]; then
            echo "Missing $file. Build the RK3588 images in Studio first." >&2
            return 1
        fi
    done
}

ram_boot() {
    require_boot_images
    control Boot -ImageDirectory "$(windows_path "$images")" \
        -VmmImage "$(windows_path "$vmm")" -RamLoader "$(windows_path "$loader")"
}

change_guest() {
    local action="$1" guest_slot="$2" kind="$3"
    local image="$images/${kind,,}.bin"
    if [[ ! -s "$image" ]]; then
        echo "Missing $image. Build the RK3588 images in Studio first." >&2
        return 1
    fi
    control "$action" -Slot "$guest_slot" -Guest "$kind" -GuestImage "$(windows_path "$image")"
}

measure() {
    local mode="$1"
    shift
    echo "STUDIO_PHASE $mode"
    run_ps measure_rk3588_rtos -Mode "$mode" -Trials "$trials" -StressSeconds "$stress" \
        -ThroughputTrials "$throughput_trials" "$@" \
        | tee "$run/${mode,,}.log"
}

publish() {
    python3 scripts/board/summarize_rk3588.py "$run" "$1" "$trials" "$stress" "$port" \
        --throughput-trials "$throughput_trials"
}

case "$operation" in
    inspect) control Inspect ;;
    boot_dual) ram_boot ;;
    boot_triple)
        [[ -s "$images/threadx.bin" ]] || { echo 'Build the ThreadX image in Studio first.' >&2; exit 1; }
        ram_boot
        change_guest Load 3 ThreadX
        ;;
    load) change_guest Load "$slot" "$guest" ;;
    replace) change_guest Replace "$slot" "$guest" ;;
    unload) control Unload -Slot "$slot" ;;
    benchmark_triple)
        run="$(mktemp -d "$data/run.XXXXXXXX")"
        if [[ -s "$images/threadx.bin" ]]; then
            measure Triple -ThreadXImage "$(windows_path "$images/threadx.bin")"
        else
            measure Triple -UseRunningGuests
        fi
        publish triple
        control Inspect
        ;;
    benchmark_compare)
        require_boot_images
        [[ -s "$images/threadx.bin" ]] || { echo 'Build the ThreadX image in Studio first.' >&2; exit 1; }
        run="$(mktemp -d "$data/run.XXXXXXXX")"
        control PrepareCompare | tee "$run/prepare.log"
        restore_threadx=false
        if grep -q '^STUDIO_RESTORE_THREADX' "$run/prepare.log"; then restore_threadx=true; fi

        if ! measure FreeRTOS; then
            if "$restore_threadx"; then change_guest Load 3 ThreadX; fi
            exit 1
        fi
        result=0
        measure ThreadX -ThreadXImage "$(windows_path "$images/threadx.bin")" || result=$?
        if [[ "$result" -eq 0 ]]; then publish compare || result=$?; fi
        echo 'STUDIO_PHASE Restore'
        ram_boot
        if "$restore_threadx"; then change_guest Load 3 ThreadX; fi
        if [[ "$result" -ne 0 ]]; then exit "$result"; fi
        ;;
    *) echo "Unknown RK3588 operation: $operation" >&2; exit 2 ;;
esac
