#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
#
# Full from-source AArch64 cross-compilation pipeline for Taichu Dual-OS guests:
#   1. Linux Kernel (upstream source -> out/guest-images-src/Image)
#   2. BusyBox (upstream source, static ARM64 -> out/guest-images-src/initramfs.cpio.gz)
#   3. Linux Guest DTBs (auto-verify + interactive -> out/guest-images-src/linux-guest-*.dtb)
#   4. FreeRTOS-Kernel (upstream source + vmm/guests/freertos -> out/guest-images-src/freertos.bin)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TAICHU_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${TAICHU_DIR}/out/guest-images-src"
CACHE_DIR="${OUT_DIR}/cache"
LINUX_CFG_FRAG="${TAICHU_DIR}/vmm/guests/linux/taichu_virt.config"

LINUX_VERSION="${LINUX_VERSION:-6.6.63}"
BUSYBOX_VERSION="${BUSYBOX_VERSION:-1.36.1}"
FREERTOS_VERSION="${FREERTOS_VERSION:-11.1.0}"
JOBS="${JOBS:-$(nproc)}"

FORCE="0"
USE_DEFCONFIG="0"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --force)
            FORCE="1"
            shift
            ;;
        --defconfig)
            USE_DEFCONFIG="1"
            shift
            ;;
        *)
            echo "[build_dual_os_from_source] ERROR: Unknown option '$1'" >&2
            exit 1
            ;;
    esac
done

for tool in aarch64-linux-gnu-gcc aarch64-linux-gnu-ld aarch64-linux-gnu-objcopy make flex bison bc dtc cpio gzip tar xz bzip2 python3 file; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "[build_dual_os_from_source] ERROR: Required tool '${tool}' not found in PATH." >&2
        echo "[build_dual_os_from_source] Hint: Run via ./scripts/docker-env.sh build-guests" >&2
        exit 1
    fi
done

mkdir -p "${OUT_DIR}" "${CACHE_DIR}"

fetch_first_ok() {
    local out_path="$1"
    shift
    if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
        echo "[build_dual_os_from_source] Offline mode requires cached $out_path" >&2
        return 1
    fi
    command -v curl >/dev/null || { echo "Install curl to download $out_path" >&2; return 1; }
    local url
    for url in "$@"; do
        echo "[build_dual_os_from_source] Fetching ${url} ..."
        if curl -fSL --retry 2 --connect-timeout 15 --max-time 600 -o "${out_path}.tmp" "${url}"; then
            mv "${out_path}.tmp" "${out_path}"
            return 0
        fi
        rm -f "${out_path}.tmp"
    done
    echo "[build_dual_os_from_source] ERROR: Failed to download $(basename "${out_path}") from all mirrors." >&2
    return 1
}

# -----------------------------------------------------------------------------
# 1. Cross-compile Linux Kernel from source -> out/guest-images-src/Image
# -----------------------------------------------------------------------------
LINUX_MAJOR="${LINUX_VERSION%%.*}"
LINUX_TAR="${CACHE_DIR}/linux-${LINUX_VERSION}.tar.xz"
LINUX_SRC="${CACHE_DIR}/linux-${LINUX_VERSION}"
LINUX_BUILD="${CACHE_DIR}/build-linux"

if [[ "${FORCE}" == "1" || ! -s "${OUT_DIR}/Image" ]]; then
    if [[ ! -f "${LINUX_TAR}" ]]; then
        fetch_first_ok "${LINUX_TAR}" \
            "https://mirrors.aliyun.com/linux-kernel/v${LINUX_MAJOR}.x/linux-${LINUX_VERSION}.tar.xz" \
            "https://mirrors.tuna.tsinghua.edu.cn/kernel/v${LINUX_MAJOR}.x/linux-${LINUX_VERSION}.tar.xz" \
            "https://cdn.kernel.org/pub/linux/kernel/v${LINUX_MAJOR}.x/linux-${LINUX_VERSION}.tar.xz"
    fi

    if [[ ! -f "${LINUX_SRC}/Makefile" ]]; then
        echo "[build_dual_os_from_source] Extracting linux-${LINUX_VERSION}.tar.xz ..."
        rm -rf "${LINUX_SRC}"
        tar -xJf "${LINUX_TAR}" -C "${CACHE_DIR}"
    fi

    if [[ "${FORCE}" == "1" ]]; then
        rm -rf "${LINUX_BUILD}"
    fi
    mkdir -p "${LINUX_BUILD}"

    if [[ "${USE_DEFCONFIG}" == "1" ]]; then
        echo "[build_dual_os_from_source] Configuring Linux ${LINUX_VERSION} (ARCH=arm64 defconfig)..."
        make -C "${LINUX_SRC}" O="${LINUX_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- defconfig
    else
        echo "[build_dual_os_from_source] Configuring Linux ${LINUX_VERSION} (minimal taichu_virt.config)..."
        make -C "${LINUX_SRC}" O="${LINUX_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- allnoconfig
        ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- \
            "${LINUX_SRC}/scripts/kconfig/merge_config.sh" -m -O "${LINUX_BUILD}" \
            "${LINUX_BUILD}/.config" "${LINUX_CFG_FRAG}"
        make -C "${LINUX_SRC}" O="${LINUX_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- olddefconfig
    fi

    echo "[build_dual_os_from_source] Building Linux ${LINUX_VERSION} Image (-j${JOBS})..."
    make -C "${LINUX_SRC}" O="${LINUX_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- -j"${JOBS}" Image

    cp -f "${LINUX_BUILD}/arch/arm64/boot/Image" "${OUT_DIR}/Image.tmp"
    python3 - "${OUT_DIR}/Image.tmp" <<'PY'
import sys
with open(sys.argv[1], "rb") as f:
    hdr = f.read(64)
assert hdr[56:60] == b"ARMd", f"Invalid ARM64 Image magic: {hdr[56:60]!r}"
PY
    mv -f -- "${OUT_DIR}/Image.tmp" "${OUT_DIR}/Image"
    echo "[build_dual_os_from_source] Built ${OUT_DIR}/Image ($(stat -c%s "${OUT_DIR}/Image") bytes)"
else
    echo "[build_dual_os_from_source] Reusing cached ${OUT_DIR}/Image"
fi

# -----------------------------------------------------------------------------
# 2. Cross-compile BusyBox from source (static ARM64) -> initramfs.cpio.gz
# -----------------------------------------------------------------------------
BB_TAR="${CACHE_DIR}/busybox-${BUSYBOX_VERSION}.tar.bz2"
BB_SRC="${CACHE_DIR}/busybox-${BUSYBOX_VERSION}"
BB_BUILD="${CACHE_DIR}/build-busybox"

if [[ "${FORCE}" == "1" || ! -s "${OUT_DIR}/initramfs.cpio.gz" ]]; then
    if [[ ! -f "${BB_TAR}" ]]; then
        fetch_first_ok "${BB_TAR}" \
            "https://busybox.net/downloads/busybox-${BUSYBOX_VERSION}.tar.bz2" \
            "https://sources.buildroot.net/busybox/busybox-${BUSYBOX_VERSION}.tar.bz2"
    fi

    if [[ ! -f "${BB_SRC}/Makefile" ]]; then
        echo "[build_dual_os_from_source] Extracting busybox-${BUSYBOX_VERSION}.tar.bz2 ..."
        rm -rf "${BB_SRC}"
        tar -xjf "${BB_TAR}" -C "${CACHE_DIR}"
    fi

    if [[ "${FORCE}" == "1" ]]; then
        rm -rf "${BB_BUILD}"
    fi
    mkdir -p "${BB_BUILD}"

    echo "[build_dual_os_from_source] Configuring BusyBox ${BUSYBOX_VERSION} (static ARM64)..."
    make -C "${BB_SRC}" O="${BB_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- defconfig
    sed -i 's/^# CONFIG_STATIC is not set$/CONFIG_STATIC=y/' "${BB_BUILD}/.config"
    # Disable CONFIG_TC to avoid TCA_CBQ_MAX removal in Linux >= 6.8 UAPI headers
    sed -i 's/^CONFIG_TC=y$/# CONFIG_TC is not set/' "${BB_BUILD}/.config"
    sed -i 's/^CONFIG_FEATURE_TC_INGRESS=y$/# CONFIG_FEATURE_TC_INGRESS is not set/' "${BB_BUILD}/.config"
    yes "" | make -C "${BB_SRC}" O="${BB_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- oldconfig >/dev/null || true

    if ! grep -q '^CONFIG_STATIC=y$' "${BB_BUILD}/.config"; then
        echo "[build_dual_os_from_source] ERROR: CONFIG_STATIC=y did not stick in BusyBox .config" >&2
        exit 1
    fi

    echo "[build_dual_os_from_source] Building BusyBox ${BUSYBOX_VERSION} (-j${JOBS})..."
    make -C "${BB_SRC}" O="${BB_BUILD}" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- -j"${JOBS}" busybox

    BB_FILE_DESC="$(file "${BB_BUILD}/busybox")"
    echo "[build_dual_os_from_source] busybox binary: ${BB_FILE_DESC}"
    if [[ "${BB_FILE_DESC}" != *"ARM aarch64"* || "${BB_FILE_DESC}" != *"statically linked"* ]]; then
        echo "[build_dual_os_from_source] ERROR: Expected statically linked ARM aarch64 busybox binary" >&2
        exit 1
    fi

    ROOTFS_TMP="$(mktemp -d "${CACHE_DIR}/rootfs.XXXXXXXX")"
    trap 'rm -rf "${ROOTFS_TMP}"' EXIT
    mkdir -p "${ROOTFS_TMP}"/{bin,sbin,usr/bin,usr/sbin,dev,proc,sys,tmp,etc,mnt,root}
    cp -f "${BB_BUILD}/busybox" "${ROOTFS_TMP}/bin/busybox"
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
echo "[LINUX-BUSYBOX] Source-built Linux $(uname -r) + BusyBox ready on Taichu VM0 (CPUs=$(nproc))"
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
        find . -print0 | cpio --null -ov --format=newc --owner=0:0 2>/dev/null | gzip -9 > "${OUT_DIR}/initramfs.cpio.gz.tmp"
    )
    mv -f -- "${OUT_DIR}/initramfs.cpio.gz.tmp" "${OUT_DIR}/initramfs.cpio.gz"
    rm -rf "${ROOTFS_TMP}"
    trap - EXIT
    echo "[build_dual_os_from_source] Built ${OUT_DIR}/initramfs.cpio.gz ($(stat -c%s "${OUT_DIR}/initramfs.cpio.gz") bytes)"
else
    echo "[build_dual_os_from_source] Reusing cached ${OUT_DIR}/initramfs.cpio.gz"
fi

# -----------------------------------------------------------------------------
# 3. Generate & compile Linux Guest DTBs (auto-verify + interactive)
# -----------------------------------------------------------------------------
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

dtc -I dts -O dtb -o "${OUT_DIR}/linux-guest-auto.dtb" "${CACHE_DIR}/linux-guest-auto.dts"
dtc -I dts -O dtb -o "${OUT_DIR}/linux-guest-interactive.dtb" "${CACHE_DIR}/linux-guest-interactive.dts"
echo "[build_dual_os_from_source] Compiled Linux guest DTBs (initrd: ${INITRD_START}..${INITRD_END})"

# -----------------------------------------------------------------------------
# 4. Cross-compile FreeRTOS-Kernel V11.1.0 from source -> freertos.bin
# -----------------------------------------------------------------------------
FREERTOS_TAR="${CACHE_DIR}/FreeRTOS-Kernel-${FREERTOS_VERSION}.tar.gz"
FREERTOS_ALT_TAR="${TAICHU_DIR}/out/guest-images/cache/FreeRTOS-Kernel-${FREERTOS_VERSION}.tar.gz"
FREERTOS_KERNEL_DIR="${CACHE_DIR}/FreeRTOS-Kernel-${FREERTOS_VERSION}"

if [[ ! -f "${FREERTOS_TAR}" ]]; then
    if [[ -f "${FREERTOS_ALT_TAR}" ]]; then
        cp -f "${FREERTOS_ALT_TAR}" "${FREERTOS_TAR}"
    else
        fetch_first_ok "${FREERTOS_TAR}" \
            "https://github.com/FreeRTOS/FreeRTOS-Kernel/archive/refs/tags/V${FREERTOS_VERSION}.tar.gz"
    fi
fi
if [[ "${FORCE}" == "1" || ! -d "${FREERTOS_KERNEL_DIR}/portable/GCC/ARM_AARCH64_SRE" ]]; then
    rm -rf "${FREERTOS_KERNEL_DIR}"
    tar -xzf "${FREERTOS_TAR}" -C "${CACHE_DIR}"
fi

bash "$SCRIPT_DIR/build_freertos_guest.sh" "$OUT_DIR" "$FREERTOS_KERNEL_DIR" freertos "$FORCE"

echo "========================================================================"
echo "[build_dual_os_from_source] Source-built Dual-OS artifacts in ${OUT_DIR}/:"
ls -lh "${OUT_DIR}/Image" "${OUT_DIR}/initramfs.cpio.gz" "${OUT_DIR}/linux-guest-auto.dtb" "${OUT_DIR}/linux-guest-interactive.dtb" "${OUT_DIR}/freertos.bin"
echo "========================================================================"
