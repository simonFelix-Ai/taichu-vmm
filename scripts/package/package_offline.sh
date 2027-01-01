#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TAICHU_DIR="$(cd "${SCRIPTS_DIR}/.." && pwd)"
OUT_DIR="${OUT_DIR:-${TAICHU_DIR}/out/dist}"

resolve_version() {
    if [[ -n "${TAICHU_VERSION:-}" ]]; then
        printf '%s\n' "${TAICHU_VERSION}"
        return 0
    fi
    if command -v git >/dev/null 2>&1 && git -C "${TAICHU_DIR}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        git -C "${TAICHU_DIR}" describe --tags --always --dirty 2>/dev/null || printf 'dev\n'
    else
        printf 'dev\n'
    fi
}

VERSION="$(resolve_version)"
ARCH="$(uname -m)"

usage() {
    cat <<'EOF'
Taichu 无外网商业离线交付打包工具
Taichu Air-Gapped Offline Release Bundler

用法 / Usage:
  ./scripts/package_offline.sh <command> [options]

命令 / Commands:
  vmm-bundle [--target qemu|qemu-dual|qemu-dual-src]
      打包 VMM、启动配置和验证脚本。双系统包同时包含已准备的 Guest 镜像。
      Package the VMM, boot configuration and launch check. Dual-OS targets include prepared guests.

  source-bundle
      打包离线源码包 (内含 cargo vendor 依赖与 .cargo/config.toml，断网可直接编译)
      Create offline source tarball with vendored Cargo dependencies

  studio-bundle
      导出当前选中的 Studio 程序，仅限获授权的交付场景。
      Copy the selected Studio executable for authorized delivery.

  docker-bundle
      导出 SDK 容器镜像 / Export the VMM SDK image.

  all
      打包 VMM 评估包、离线源码和 SDK 容器镜像，并生成 SHA256SUMS.txt

  help
      显示本帮助信息 / Show this help

环境变量 / Environment Variables:
  TAICHU_VERSION     覆盖版本号 (默认取 git describe)
  TAICHU_OFFLINE     设为 1 时使用已有 SDK 镜像和本地缓存，不自动构建镜像
  OUT_DIR            输出目录 (默认: ./out/dist)
  CONTAINER_ENGINE   传递给 docker-env.sh (docker 或 podman)
EOF
}

require_cmd() {
    local cmd="$1"
    local hint="${2:-}"
    if ! command -v "${cmd}" >/dev/null 2>&1; then
        echo "[package_offline] ERROR: Required command '${cmd}' not found in PATH." >&2
        if [[ -n "${hint}" ]]; then
            echo "[package_offline] Hint: ${hint}" >&2
        fi
        exit 1
    fi
}

hash_bundles() (
    cd -- "$1"
    local files=() f
    shopt -s nullglob
    for f in *.tar.gz *.tar.zst *.tar taichu-studio-linux-x86_64 taichu-studio-linux-aarch64; do
        [[ -f "$f" ]] || continue
        # Omit the previous generation of files about to be replaced.
        if [[ -n "${2:-}" && -f "${2}/$f" ]]; then continue; fi
        files+=("$f")
    done
    if [[ ${#files[@]} -gt 0 ]]; then
        sha256sum -- "${files[@]}"
    fi
)

publish_bundles() (
    # Keep all outputs of one invocation out of Studio's catalog until every
    # build, export and checksum succeeds. Renames stay on the same filesystem.
    require_cmd sha256sum
    mkdir -p -- "$OUT_DIR"
    local delivery staging file name
    delivery="$(cd -- "$OUT_DIR" && pwd)"
    staging="$(mktemp -d "$delivery/.delivery.XXXXXXXX")"
    trap 'rm -rf -- "$staging"' EXIT
    local OUT_DIR="$staging"
    "$@"
    if command -v flock >/dev/null 2>&1; then
        exec 9< "$delivery"
        flock 9
    fi
    local staged=("$staging"/*) published=()
    for file in "${staged[@]}"; do
        name="${file##*/}"
        [[ "$name" != *.sha256 ]] || continue
        published+=("$name")
        # An existing installation can have a per-file checksum as well as
        # the shared catalog. Never leave one describing the prior version.
        if [[ -f "$delivery/$name.sha256" && ! -f "$file.sha256" ]]; then
            (cd -- "$staging" && sha256sum -- "$name" > "$name.sha256")
            staged+=("$file.sha256")
        fi
    done
    {
        hash_bundles "$delivery" "$staging"
        hash_bundles "$staging"
    } > "$staging/SHA256SUMS.txt"
    staged+=("$staging/SHA256SUMS.txt")
    published+=("SHA256SUMS.txt")
    for file in "${staged[@]}"; do
        if [[ ! -s "$file" || -d "$delivery/${file##*/}" ]]; then
            echo "[package_offline] Invalid bundle or destination: ${file##*/}" >&2
            exit 1
        fi
    done
    for file in "${staged[@]}"; do
        mv -fT -- "$file" "$delivery/${file##*/}"
    done
    # Record the exact files while still holding the publication lock. Two
    # concurrent clients may produce the same kind or even the same name.
    if [[ "${TAICHU_DELIVERY_RECEIPT:-}" == 1 ]]; then
        (cd -- "$delivery" && stat --printf='[taichu-delivery] %d:%i:%s %n\n' -- "${published[@]}")
    fi
    for name in "${published[@]}"; do
        echo "[package_offline] Published $delivery/$name"
    done
    if [[ "$1" == cmd_all ]]; then cat "$delivery/SHA256SUMS.txt"; fi
)

cmd_vmm_bundle() (
    local target=qemu
    if [[ $# -eq 2 && "$1" == "--target" ]]; then
        target="$2"
    elif [[ $# -ne 0 ]]; then
        echo "[package_offline] Usage: $0 vmm-bundle [--target qemu|qemu-dual|qemu-dual-src]" >&2
        exit 1
    fi
    local name_target=qemu-virt kernel_output=out/cargo binary_name=taichu.bin runner=run_qemu.sh
    local guest_dir=""
    local kernel_args=()
    case "${target}" in
        qemu)
            ;;
        qemu-dual|qemu-dual-src)
            name_target="${target}"
            kernel_output=out/kernel-dual
            binary_name=taichu-dual.bin
            runner=run_qemu_dual.sh
            kernel_args=(--dual-os)
            if [[ "${target}" == qemu-dual ]]; then
                guest_dir="${TAICHU_DIR}/out/guest-images"
            else
                guest_dir="${TAICHU_DIR}/out/guest-images-src"
            fi
            ;;
        *)
            echo "[package_offline] ERROR: Unknown VMM bundle target '${target}'." >&2
            exit 1
            ;;
    esac

    local guest_files=(Image initramfs.cpio.gz linux-guest-auto.dtb linux-guest-interactive.dtb freertos.bin)
    local file
    if [[ -n "${guest_dir}" ]]; then
        "${SCRIPTS_DIR}/docker-env.sh" ensure-guests "${target}"
        for file in "${guest_files[@]}"; do
            if [[ ! -f "${guest_dir}/${file}" || ! -s "${guest_dir}/${file}" ]]; then
                echo "[package_offline] ERROR: Missing or empty guest artifact: ${guest_dir}/${file}" >&2
                exit 1
            fi
        done
    fi

    require_cmd tar
    require_cmd gzip

    if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" == "1" ]]; then
        CARGO_NET_OFFLINE=true "${SCRIPTS_DIR}/build/build_kernel.sh" "${kernel_args[@]}"
    else
        "${SCRIPTS_DIR}/docker-env.sh" exec --offline ./scripts/build/build_kernel.sh "${kernel_args[@]}"
    fi

    local tmp_dir
    tmp_dir="$(mktemp -d "${OUT_DIR}/.package.XXXXXXXX")"
    trap 'rm -rf -- "${tmp_dir}"' EXIT

    local bundle_name="taichu-vmm-${name_target}-${VERSION}-aarch64"
    local stage="${tmp_dir}/${bundle_name}"
    local release_dir="${TAICHU_DIR}/${kernel_output}/aarch64-unknown-none-softfloat/release"
    local runtime_files=(taichu-kernel "${binary_name}" boot.h1cfg "${runner}")
    mkdir -p "${stage}"
    cp -- "${release_dir}/taichu-kernel" "${release_dir}/${binary_name}" "${release_dir}/boot.h1cfg" \
        "${SCRIPTS_DIR}/qemu/${runner}" "${TAICHU_DIR}/LICENSE" "${TAICHU_DIR}/COMMERCIAL_LICENSE.md" "${stage}/"
    chmod +x "${stage}/${runner}"

    cat > "${stage}/README.txt" <<EOF
Taichu VMM 运行评估包 / Evaluation Bundle — ${name_target}

运行 Run: ./${runner}
运行环境 Prerequisites: Bash, GNU timeout (coreutils) and qemu-system-aarch64.

taichu-kernel  AArch64 ELF，供 QEMU 启动 / ELF used by QEMU
${binary_name}  AArch64 裸二进制 / Raw AArch64 binary
boot.h1cfg     与 ELF 内嵌配置一致 / Exact copy of the embedded boot configuration

内核启动时读取编译进镜像的配置。此包对应 QEMU virt，真机交付需要目标板 BSP 和客户机镜像。
The kernel reads the configuration embedded in the image. Physical boards require a board-specific
BSP and guest images.
EOF

    if [[ -n "${guest_dir}" ]]; then
        mkdir -p "${stage}/guest-images"
        for file in "${guest_files[@]}"; do
            cp -- "${guest_dir}/${file}" "${stage}/guest-images/"
            runtime_files+=("guest-images/${file}")
        done
        cat >> "${stage}/README.txt" <<'EOF'

guest-images/ 包含 Linux、BusyBox initramfs、两种启动模式的 DTB 和 FreeRTOS 镜像。
Guest binaries are included in guest-images/. Run ./run_qemu_dual.sh --interactive for the BusyBox shell.
EOF
    else
        cat >> "${stage}/README.txt" <<'EOF'

随包包含内嵌演示 Guest，验证脚本检查 EL2 启动、EL1 Guest 和正常关机。
The embedded demo guest exercises EL2 boot, EL1 guest execution and clean shutdown.
EOF
    fi

    (
        cd "${stage}"
        sha256sum "${runtime_files[@]}" > SHA256SUMS.txt
    )
    local archive="${bundle_name}.tar.gz"
    tar -C "${tmp_dir}" -czf "${OUT_DIR}/${archive}" "${bundle_name}"
)

cmd_source_bundle() (
    require_cmd tar
    require_cmd gzip

    mkdir -p "${TAICHU_DIR}/out"
    local tmp_dir
    tmp_dir="$(mktemp -d "${TAICHU_DIR}/out/.package.XXXXXXXX")"
    trap 'rm -rf -- "${tmp_dir}"' EXIT

    local bundle_name="taichu-src-offline-${VERSION}"
    local stage="${tmp_dir}/${bundle_name}"
    mkdir -p "${stage}"

    echo "[package_offline] Staging offline source tree (${bundle_name})..."
    local item
    for item in \
        Cargo.toml Cargo.lock rustfmt.toml Dockerfile .dockerignore \
        LICENSE COMMERCIAL_LICENSE.md \
        README.md README_EN.md CHANGELOG.md CONTRIBUTING.md SECURITY.md CODE_OF_CONDUCT.md
    do
        if [[ -f "${TAICHU_DIR}/${item}" ]]; then
            cp -a "${TAICHU_DIR}/${item}" "${stage}/${item}"
        fi
    done

    local source_dirs=(vmm)
    for item in scripts docs; do
        if [[ -d "${TAICHU_DIR}/${item}" ]]; then
            source_dirs+=("${item}")
        fi
    done

    # Filter local build products here, never in vendor where files are checksummed.
    tar -C "${TAICHU_DIR}" --exclude='target' --exclude='target-dual' --exclude='node_modules' \
        --exclude='__pycache__' --exclude='*.pyc' --exclude='.env' --exclude='*.log' \
        -cf - "${source_dirs[@]}" \
        | tar -C "${stage}" -xf -

    mkdir -p "${stage}/.cargo"
    local config="${stage}/.cargo/config.toml"
    local marker='# Generated by scripts/package/package_offline.sh for air-gapped offline builds'
    cp "${TAICHU_DIR}/.cargo/config.toml" "${config}"
    local bundled=0
    if grep -Fxq "${marker}" "${config}"; then
        bundled=1
    fi

    # Only an extracted bundle has both our Cargo configuration and a vendor tree.
    if [[ "${bundled}" == 1 && -d "${TAICHU_DIR}/vendor" ]]; then
        cp -a "${TAICHU_DIR}/vendor/." "${stage}/vendor"
    elif [[ "${TAICHU_SDK_IN_CONTAINER:-0}" == "1" && -d /opt/taichu/vendor ]]; then
        cp -a /opt/taichu/vendor "${stage}/vendor"
    else
        "${SCRIPTS_DIR}/docker-env.sh" exec --offline \
            tar -C /opt/taichu -cf - vendor | tar -C "${stage}" -xf -
    fi

    if [[ "${bundled}" == 0 ]]; then
        printf '\n%s\n' "${marker}" >> "${config}"
        cat >> "${config}" <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"

[net]
offline = true
EOF
    fi

    local archive="${OUT_DIR}/${bundle_name}.tar.gz"
    echo "[package_offline] Packing ${bundle_name}.tar.gz..."
    tar -C "${tmp_dir}" -czf "${archive}" "${bundle_name}"
)

cmd_studio_bundle() (
    [[ $# -eq 0 ]] || { echo "Usage: $0 studio-bundle" >&2; exit 2; }
    local studio_bin
    studio_bin="$("$SCRIPTS_DIR/resolve_studio.sh")"
    install -m 755 "$studio_bin" "$OUT_DIR/taichu-studio-linux-${ARCH}"
)

cmd_docker_bundle() {
    [[ $# -eq 0 ]] || { echo "Usage: $0 docker-bundle" >&2; exit 2; }
    local ext
    if command -v zstd >/dev/null 2>&1; then
        ext="tar.zst"
    else
        ext="tar.gz"
    fi

    if [[ "${TAICHU_OFFLINE:-}" != 1 ]]; then
        "${SCRIPTS_DIR}/docker-env.sh" build
    fi
    TAICHU_DELIVERY_RECEIPT=0 "${SCRIPTS_DIR}/docker-env.sh" save "${OUT_DIR}/taichu-sdk-${VERSION}-linux-${ARCH}.${ext}"
}

cmd_all() {
    cmd_vmm_bundle
    cmd_source_bundle
    cmd_docker_bundle
}

main() {
    local subcmd="${1:-help}"
    if [[ $# -gt 0 ]]; then
        shift
    fi

    case "${subcmd}" in
        help|-h|--help)
            usage
            ;;
        vmm-bundle)
            publish_bundles cmd_vmm_bundle "$@"
            ;;
        source-bundle)
            publish_bundles cmd_source_bundle "$@"
            ;;
        studio-bundle)
            publish_bundles cmd_studio_bundle "$@"
            ;;
        docker-bundle)
            publish_bundles cmd_docker_bundle "$@"
            ;;
        all)
            publish_bundles cmd_all "$@"
            ;;
        *)
            echo "[package_offline] ERROR: Unknown command '${subcmd}'." >&2
            echo >&2
            usage >&2
            exit 1
            ;;
    esac
}

main "$@"
