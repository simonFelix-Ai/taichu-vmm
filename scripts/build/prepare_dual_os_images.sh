#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
#
# Prepares ARM64 Linux 6.6 + BusyBox initramfs + Guest DTBs + FreeRTOS V11.1.0 ELF/BIN
# into out/guest-images/ for ./scripts/docker-env.sh qemu-dual.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TAICHU_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${TAICHU_DIR}/out/guest-images"
CACHE_DIR="${OUT_DIR}/cache"
FREERTOS_VER="11.1.0"
FREERTOS_NAME=freertos
if [[ "${TAICHU_RK3588_QUALIFY:-0}" == 1 ]]; then
    FREERTOS_NAME=freertos-test
fi

FORCE="0"
if [[ "${1:-}" == "--force" ]]; then
    FORCE="1"
fi

cd "${TAICHU_DIR}"
mkdir -p "${OUT_DIR}" "${CACHE_DIR}"

ALPINE_MIRRORS=(
    "https://mirrors.aliyun.com/alpine/v3.20/main/aarch64"
    "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.20/main/aarch64"
    "https://dl-cdn.alpinelinux.org/alpine/v3.20/main/aarch64"
)

fetch_first_ok() {
    local out_path="$1"
    shift
    if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
        # --force can re-extract an existing cache without refreshing it.
        [[ -s "$out_path" ]] && return 0
        echo "[prepare_dual_os] Offline mode requires cached $out_path" >&2
        return 1
    fi
    local url
    for url in "$@"; do
        echo "[prepare_dual_os] Fetching ${url} ..."
        if curl -fSL --retry 2 --connect-timeout 10 --max-time 180 -o "${out_path}.tmp" "${url}"; then
            mv "${out_path}.tmp" "${out_path}"
            return 0
        fi
        rm -f "${out_path}.tmp"
    done
    echo "[prepare_dual_os] ERROR: Failed to download $(basename "${out_path}") from all mirrors." >&2
    return 1
}

run_sdk_tool() {
    local tool="$1"
    shift
    if command -v "${tool}" >/dev/null 2>&1; then
        "${tool}" "$@"
    else
        "${TAICHU_DIR}/scripts/docker-env.sh" exec --offline "${tool}" "$@"
    fi
}

# 1. Resolve latest Alpine v3.20 aarch64 linux-virt and busybox-static versions
if [[ "${FORCE}" == "1" || ! -s "${OUT_DIR}/Image" || ! -s "${OUT_DIR}/initramfs.cpio.gz" ]]; then
    APKINDEX="${CACHE_DIR}/APKINDEX.tar.gz"
    if [[ "${FORCE}" == "1" || ! -f "${APKINDEX}" ]]; then
        urls=()
        for m in "${ALPINE_MIRRORS[@]}"; do
            urls+=("${m}/APKINDEX.tar.gz")
        done
        fetch_first_ok "${APKINDEX}" "${urls[@]}"
    fi

    LINUX_VER="$(tar -xzO -f "${APKINDEX}" APKINDEX | awk '/^P:linux-virt$/{getline; sub(/^V:/, ""); print}')"
    BUSYBOX_VER="$(tar -xzO -f "${APKINDEX}" APKINDEX | awk '/^P:busybox-static$/{getline; sub(/^V:/, ""); print}')"
    if [[ -z "${LINUX_VER}" || -z "${BUSYBOX_VER}" ]]; then
        echo "[prepare_dual_os] ERROR: Failed to parse linux-virt/busybox-static versions from APKINDEX." >&2
        exit 1
    fi
    echo "[prepare_dual_os] Resolved Alpine aarch64 packages: linux-virt=${LINUX_VER}, busybox-static=${BUSYBOX_VER}"
fi

# 2. Extract ARM64 Linux 6.6 Image from linux-virt APK (EFI zimg -> raw Image)
if [[ "${FORCE}" == "1" || ! -s "${OUT_DIR}/Image" ]]; then
    LINUX_APK="${CACHE_DIR}/linux-virt-${LINUX_VER}.apk"
    if [[ "${FORCE}" == "1" || ! -f "${LINUX_APK}" ]]; then
        urls=()
        for m in "${ALPINE_MIRRORS[@]}"; do
            urls+=("${m}/linux-virt-${LINUX_VER}.apk")
        done
        fetch_first_ok "${LINUX_APK}" "${urls[@]}"
    fi

    echo "[prepare_dual_os] Extracting ARM64 Linux Image from ${LINUX_APK} ..."
    python3 - "${LINUX_APK}" "${OUT_DIR}/Image" <<'PY'
import gzip, io, struct, sys, tarfile

apk_path, out_path = sys.argv[1], sys.argv[2]
with open(apk_path, "rb") as f:
    raw = f.read()

streams = []
pos = 0
while True:
    idx = raw.find(b"\x1f\x8b\x08", pos)
    if idx == -1:
        break
    streams.append(idx)
    pos = idx + 3

vmlinuz = None
for idx in reversed(streams):
    try:
        dec = gzip.decompress(raw[idx:])
        tf = tarfile.open(fileobj=io.BytesIO(dec))
        for m in tf.getmembers():
            if m.name == "boot/vmlinuz-virt":
                vmlinuz = tf.extractfile(m).read()
                break
        if vmlinuz is not None:
            break
    except Exception:
        pass

if vmlinuz is None:
    raise RuntimeError("boot/vmlinuz-virt not found in APK")

if vmlinuz[56:60] == b"ARMd":
    image = vmlinuz
elif vmlinuz[0:2] == b"MZ" and vmlinuz[4:8] == b"zimg":
    payload_off, payload_size = struct.unpack_from("<II", vmlinuz, 8)
    comp = vmlinuz[24:32].split(b"\x00")[0]
    if comp != b"gzip":
        raise RuntimeError(f"Unsupported zimg compression: {comp!r}")
    image = gzip.decompress(vmlinuz[payload_off : payload_off + payload_size])
else:
    raise RuntimeError("Unrecognized vmlinuz-virt header")

if image[56:60] != b"ARMd":
    raise RuntimeError(f"Extracted kernel lacks ARMd magic: {image[56:60]!r}")

with open(out_path, "wb") as f:
    f.write(image)
print(f"[prepare_dual_os] Wrote {out_path} ({len(image)} bytes)")
PY
fi

# 3. Build BusyBox initramfs.cpio.gz
if [[ "${FORCE}" == "1" || ! -s "${OUT_DIR}/initramfs.cpio.gz" ]]; then
    BUSYBOX_APK="${CACHE_DIR}/busybox-static-${BUSYBOX_VER}.apk"
    if [[ "${FORCE}" == "1" || ! -f "${BUSYBOX_APK}" ]]; then
        urls=()
        for m in "${ALPINE_MIRRORS[@]}"; do
            urls+=("${m}/busybox-static-${BUSYBOX_VER}.apk")
        done
        fetch_first_ok "${BUSYBOX_APK}" "${urls[@]}"
    fi

    ROOTFS_TMP="$(mktemp -d "${CACHE_DIR}/rootfs.XXXXXXXX")"
    trap 'rm -rf "${ROOTFS_TMP}"' EXIT
    mkdir -p "${ROOTFS_TMP}"/{bin,sbin,usr/bin,usr/sbin,dev,proc,sys,tmp,etc,mnt,root}

    python3 - "${BUSYBOX_APK}" "${ROOTFS_TMP}/bin/busybox" <<'PY'
import gzip, io, sys, tarfile

apk_path, out_path = sys.argv[1], sys.argv[2]
with open(apk_path, "rb") as f:
    raw = f.read()

streams = []
pos = 0
while True:
    idx = raw.find(b"\x1f\x8b\x08", pos)
    if idx == -1:
        break
    streams.append(idx)
    pos = idx + 3

bb = None
for idx in reversed(streams):
    try:
        dec = gzip.decompress(raw[idx:])
        tf = tarfile.open(fileobj=io.BytesIO(dec))
        for m in tf.getmembers():
            if m.name in ("bin/busybox.static", "bin/busybox"):
                bb = tf.extractfile(m).read()
                break
        if bb is not None:
            break
    except Exception:
        pass

if bb is None:
    raise RuntimeError("bin/busybox.static not found in APK")

with open(out_path, "wb") as f:
    f.write(bb)
print(f"[prepare_dual_os] Extracted busybox.static ({len(bb)} bytes)")
PY
    chmod 0755 "${ROOTFS_TMP}/bin/busybox"
    ln -sf busybox "${ROOTFS_TMP}/bin/sh"

    cat > "${ROOTFS_TMP}/init" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/busybox mount -t tmpfs tmpfs /tmp
/bin/busybox --install -s /bin
[ -c /dev/console ] || mknod -m 600 /dev/console c 5 1
hostname taichu-linux

echo ""
echo "========================================================================"
echo "[LINUX-BUSYBOX] Linux $(uname -r) + BusyBox ready on Taichu VM0 (CPUs=$(nproc))"
echo "[LINUX-BUSYBOX] Concurrent RTOS partition 'freertos-vm1' running on pCPU 2"
echo "[LINUX-BUSYBOX] Keys: Ctrl+] switches Linux <-> FreeRTOS | Ctrl+A X quits QEMU"
echo "========================================================================"

if grep -qw "taichu_auto_verify=1" /proc/cmdline; then
    echo "[LINUX-BUSYBOX] VERIFY_OK: uname=$(uname -r) cpus=$(nproc) busybox=$(busybox | head -n 1)"
    sleep 2
    echo "[LINUX-BUSYBOX] Auto-verify complete; invoking poweroff..."
    exec poweroff -f
fi

exec </dev/console >/dev/console 2>&1
if command -v setsid >/dev/null 2>&1 && command -v cttyhack >/dev/null 2>&1; then
    exec setsid cttyhack /bin/sh
fi
exec /bin/sh
EOF
    chmod 0755 "${ROOTFS_TMP}/init"

    (
        cd "${ROOTFS_TMP}"
        find . -print0 | cpio --null -ov --format=newc --owner=0:0 2>/dev/null | gzip -9 > "${OUT_DIR}/initramfs.cpio.gz"
    )
    rm -rf "${ROOTFS_TMP}"
    trap - EXIT
    echo "[prepare_dual_os] Wrote ${OUT_DIR}/initramfs.cpio.gz ($(stat -c%s "${OUT_DIR}/initramfs.cpio.gz") bytes)"
fi

# 4. Generate & compile Linux Guest DTBs (auto-verify + interactive)
INITRD_START="0x55000000"
INITRD_SIZE="$(stat -c%s "${OUT_DIR}/initramfs.cpio.gz")"
INITRD_END="$(printf '0x%x' $((0x55000000 + INITRD_SIZE)))"

write_guest_dts() {
    local dts_path="$1"
    local bootargs="$2"
    cat > "${dts_path}" <<EOF
/dts-v1/;

/ {
    compatible = "linux,dummy-virt";
    #address-cells = <2>;
    #size-cells = <2>;
    interrupt-parent = <0x8005>;

    chosen {
        stdout-path = "/pl011@9000000";
        linux,initrd-start = <0x0 ${INITRD_START}>;
        linux,initrd-end = <0x0 ${INITRD_END}>;
        bootargs = "${bootargs}";
    };

    memory@50000000 {
        device_type = "memory";
        reg = <0x0 0x50000000 0x0 0x20000000>;
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu@0 {
            device_type = "cpu";
            compatible = "arm,cortex-a53";
            enable-method = "psci";
            reg = <0>;
        };

        cpu@1 {
            device_type = "cpu";
            compatible = "arm,cortex-a53";
            enable-method = "psci";
            reg = <1>;
        };
    };

    psci {
        compatible = "arm,psci-1.0", "arm,psci-0.2";
        method = "hvc";
    };

    intc@8000000 {
        compatible = "arm,gic-v3";
        #interrupt-cells = <3>;
        #address-cells = <2>;
        #size-cells = <2>;
        ranges;
        interrupt-controller;
        #redistributor-regions = <1>;
        reg = <0x0 0x08000000 0x0 0x10000>,
              <0x0 0x080a0000 0x0 0x40000>;
        phandle = <0x8005>;
    };

    timer {
        compatible = "arm,armv8-timer";
        always-on;
        interrupts = <1 13 4>,
                     <1 14 4>,
                     <1 11 4>,
                     <1 10 4>;
    };

    apb_pclk: apb-pclk {
        compatible = "fixed-clock";
        #clock-cells = <0>;
        clock-frequency = <24000000>;
        clock-output-names = "clk24mhz";
    };

    pl011@9000000 {
        compatible = "arm,pl011", "arm,primecell";
        reg = <0x0 0x09000000 0x0 0x1000>;
        interrupts = <0 1 4>;
        clocks = <&apb_pclk>, <&apb_pclk>;
        clock-names = "uartclk", "apb_pclk";
    };
};
EOF
}

write_guest_dts "${CACHE_DIR}/linux-guest-auto.dts" \
    "console=ttyAMA0,115200 earlycon=pl011,0x09000000 rdinit=/init loglevel=6 taichu_auto_verify=1"
write_guest_dts "${CACHE_DIR}/linux-guest-interactive.dts" \
    "console=ttyAMA0,115200 earlycon=pl011,0x09000000 rdinit=/init loglevel=6"

run_sdk_tool dtc -I dts -O dtb -o out/guest-images/linux-guest-auto.dtb out/guest-images/cache/linux-guest-auto.dts
run_sdk_tool dtc -I dts -O dtb -o out/guest-images/linux-guest-interactive.dtb out/guest-images/cache/linux-guest-interactive.dts
echo "[prepare_dual_os] Compiled Linux guest DTBs (initrd: ${INITRD_START}..${INITRD_END})"

# 5. Fetch FreeRTOS-Kernel V11.1.0 & cross-compile vmm/guests/freertos -> out/guest-images/freertos.bin
FREERTOS_TAR="${CACHE_DIR}/FreeRTOS-Kernel-${FREERTOS_VER}.tar.gz"
FREERTOS_KERNEL_DIR="${CACHE_DIR}/FreeRTOS-Kernel-${FREERTOS_VER}"

if [[ "${FORCE}" == "1" || ! -f "${FREERTOS_TAR}" ]]; then
    fetch_first_ok "${FREERTOS_TAR}" \
        "https://github.com/FreeRTOS/FreeRTOS-Kernel/archive/refs/tags/V${FREERTOS_VER}.tar.gz"
fi
if [[ "${FORCE}" == "1" || ! -d "${FREERTOS_KERNEL_DIR}/portable/GCC/ARM_AARCH64_SRE" ]]; then
    rm -rf "${FREERTOS_KERNEL_DIR}"
    tar -xzf "${FREERTOS_TAR}" -C "${CACHE_DIR}"
fi

bash "$SCRIPT_DIR/build_freertos_guest.sh" "$OUT_DIR" "$FREERTOS_KERNEL_DIR" "$FREERTOS_NAME" "$FORCE"

echo "[prepare_dual_os] All Dual-OS guest artifacts ready in ${OUT_DIR}/"
