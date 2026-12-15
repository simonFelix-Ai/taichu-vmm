#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Runs in the ATK-DLRK3588 vendor Linux, over the board console.
set -eu
export LC_ALL=C

model=/usr/share/model/RK3588/mobilenet_v1.rknn
image=/userdata/belle-nuit-testchart-1080p.png
power=/sys/kernel/debug/rknpu/power
frequency=/sys/class/devfreq/dmc/cur_freq
# RK3588 TRM Part 2, Table 1-2 and section 1.4.6. MobileNet uses NPU core 0.
read_shaper=0xfdf72288
write_shaper=0xfdf72088
limit=0x10
samples=600
work=$(mktemp -d)
pid=
saved_read=
saved_write=

read_register() {
    io -4 -r "$1" | awk 'length($2) == 8 && $2 ~ /^[[:xdigit:]]+$/ { print "0x" $2; found=1 } END { exit !found }'
}

restore() {
    if [ -n "$saved_write" ]; then
        ok=0
        io -4 -w "$read_shaper" "$saved_read" || ok=1
        io -4 -w "$write_shaper" "$saved_write" || ok=1
        [ "$ok" = 0 ] && [ "$(read_register "$read_shaper")" = "$saved_read" ] &&
            [ "$(read_register "$write_shaper")" = "$saved_write" ] || return 1
        printf '[RKQOS] restored read=%s write=%s\n' "$saved_read" "$saved_write"
        saved_write=
    fi
}

cleanup() {
    status=$?
    trap - EXIT HUP INT TERM
    restore || status=1
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
    exit "$status"
}

trap cleanup EXIT
trap 'exit 1' HUP INT TERM

test "$(hostname)" = ATK-DLRK3588
test -r "$model" && test -r "$image" && test -r "$power" && test -r "$frequency"
test "$(basename "$(readlink /sys/bus/platform/devices/fdab0000.npu/driver)")" = RKNPU
for program in rknn_common_test io stdbuf timeout awk; do command -v "$program" >/dev/null; done

require_active() {
    kill -0 "$pid" && [ "$(cat "$power")" = on ]
}

count_frames() {
    awk '/Elapse Time = .* FPS = [0-9]/ { ++n } END { print n+0 }' "$work/npu.log"
}

wait_frames() {
    requested=$1
    for _ in $(seq 1 60); do
        require_active || return 1
        [ "$(count_frames)" -lt "$requested" ] || return 0
        sleep 0.25
    done
    tail -10 "$work/npu.log" >&2
    return 1
}

window() {
    start=$(( $(count_frames) + 21 ))
    end=$((start + samples - 1))
    dmc_start=$(cat "$frequency")
    wait_frames "$end"
    dmc_end=$(cat "$frequency")
    awk -v start="$start" -v end="$end" -v phase="$1" -v lo="$dmc_start" -v hi="$dmc_end" '
        /Elapse Time = .* FPS = [0-9]/ && ++frame >= start && frame <= end {
            fps = $NF + 0
            if (fps > 0) { ++n; seconds += 1 / fps }
        }
        END {
            if (n != end - start + 1 || seconds <= 0) exit 1
            printf "[RKQOS] %s frames=%d fps=%.3f dmc_start_hz=%s dmc_end_hz=%s\n", phase, n, n / seconds, lo, hi
        }' "$work/npu.log"
}

timeout 65 stdbuf -oL rknn_common_test "$model" "$image" 50000 >"$work/npu.log" 2>&1 &
pid=$!
# Allow the driver to power on before checking runtime state or touching its NoC ports.
for _ in $(seq 1 20); do
    [ "$(count_frames)" -lt 20 ] || break
    sleep 0.25
done
wait_frames 20
printf '[RKQOS] load %s\n' "$(cat /sys/kernel/debug/rknpu/load)"
old_read=$(read_register "$read_shaper")
old_write=$(read_register "$write_shaper")
printf '[RKQOS] baseline read=%s write=%s\n' "$old_read" "$old_write"
window baseline

# Arm the restore trap before the first write. Access the NPU0 registers only
# while the native driver is keeping the device active. Preserve reserved bits.
require_active
saved_read=$old_read
saved_write=$old_write
io -4 -w "$read_shaper" "$(printf '0x%08x' "$(((old_read & ~255) | limit))")"
io -4 -w "$write_shaper" "$(printf '0x%08x' "$(((old_write & ~255) | limit))")"
new_read=$(read_register "$read_shaper")
new_write=$(read_register "$write_shaper")
test "$((new_read & 255))" = "$((limit))" && test "$((new_write & 255))" = "$((limit))"
printf '[RKQOS] shaped read=%s write=%s\n' "$new_read" "$new_write"
window shaped
restore
window restored
