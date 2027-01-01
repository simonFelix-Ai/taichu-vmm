#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TAICHU_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

TAICHU_IMAGE="${TAICHU_IMAGE:-taichu-sdk:latest}"
TAICHU_GUEST_BUILDER_IMAGE="${TAICHU_GUEST_BUILDER_IMAGE:-taichu-guest-builder:latest}"
TAICHU_OFFLINE="${TAICHU_OFFLINE:-}"

usage() {
    cat <<'EOF'
Taichu Docker / Podman 一体化环境与离线镜像管理工具
Taichu Containerized SDK & Air-Gapped Image Wrapper

用法 / Usage:
  ./scripts/docker-env.sh <command> [options]

命令 / Commands:
  build [--guest-builder] [ARGS...]
                               构建镜像 (默认构建完整 SDK; --guest-builder 源码交叉编译环境)
                               Build image (default: full SDK; --guest-builder: AArch64 guest toolchain)
  save  [OUT_FILE]  导出离线镜像压缩包 (.tar.zst 或 .tar.gz) 及 .sha256 校验文件
                               Export offline image archive (.tar.zst / .tar.gz) + .sha256
  load  <ARCHIVE_PATH>         在离线内网机器导入镜像 (.tar.zst / .tar.gz / .tgz / .tar)
                               Load exported image archive on an air-gapped host
  test                         在离线容器 (--network none) 中运行 fmt/test/clippy/no_std/aarch64 check
                               Run full workspace tests, clippy, no_std & aarch64 check offline
  qemu                         在离线容器 (--network none) 中编译 taichu-kernel 并运行 QEMU EL2 验证
                               Build taichu-kernel & run QEMU EL2 verification offline
  qemu-dual [--prepare] [--interactive]
                               同时运行 Linux 6.6 (BusyBox) + FreeRTOS 双分区并发验证
                               Run concurrent Linux 6.6 (BusyBox) + FreeRTOS EL1 guests on QEMU EL2
  prepare-guests [--force]     准备 QEMU 双系统 Guest 镜像到 out/guest-images/
                               Prepare the QEMU dual-OS guest images in out/guest-images/
  ensure-guests <qemu-dual|qemu-dual-src>
                               准备目标缺少的 Guest 镜像
                               Prepare missing guest images for the selected dual-OS target
  build-guests [--force] [--defconfig]
                               全量从源码交叉编译 Linux 6.6 内核 + BusyBox + FreeRTOS 到 out/guest-images-src/
                               Cross-compile Linux 6.6 + BusyBox + FreeRTOS from source into out/guest-images-src/
  qemu-dual-src [--rebuild] [--defconfig] [--interactive]
                               从源码交叉编译 Linux + BusyBox + FreeRTOS 并运行 QEMU EL2 双系统并发验证
                               Build Linux + BusyBox + FreeRTOS from source and run Dual-OS QEMU EL2 verification
  cli <ARGS...>                调用已安装的 Studio CLI / Use the installed Studio CLI
  studio                       启动宿主机工作台 / Launch installed Studio on the host
  shell  [--offline]           进入容器交互式 bash 终端 (工作目录挂载于 /workspace)
                               Open interactive bash shell inside SDK container
  exec   [--offline] [--stdin] <CMD...>  在容器内执行任意命令
                               Run arbitrary command inside SDK container
  help                         显示本帮助信息 / Show this help

运行或导出镜像时，若本地缺少所需镜像，脚本会先构建。首次构建可能需要联网。
Run and save commands build missing local images first. The initial build may need network access.

环境变量 / Environment Variables:
  CONTAINER_ENGINE             容器引擎: docker 或 podman (默认自动探测)
  TAICHU_IMAGE                 SDK 镜像名 (默认: taichu-sdk:latest)
  TAICHU_GUEST_BUILDER_IMAGE   Guest 构建镜像名 (默认: taichu-guest-builder:latest)
  UBUNTU_MIRROR                可选 Ubuntu 软件源域名 / Optional Ubuntu package mirror
  HOST / PORT                  Studio 发布地址与端口 (默认: 127.0.0.1:8080)
  TAICHU_OFFLINE               设为 1 禁止自动构建缺失镜像和下载依赖，容器使用 --network none

无外网交付典型流程 / Air-Gapped Workflow:
  [在线构建机 / Online Host]
    ./scripts/docker-env.sh build
    ./scripts/docker-env.sh save out/dist/taichu-sdk.tar.zst

  [无外网客户机 / Air-Gapped Host]
    ./scripts/docker-env.sh load out/dist/taichu-sdk.tar.zst
    ./scripts/docker-env.sh test
    ./scripts/docker-env.sh qemu
EOF
}

detect_engine() {
    if [[ -n "${CONTAINER_ENGINE:-}" ]]; then
        if ! command -v "${CONTAINER_ENGINE}" >/dev/null 2>&1; then
            echo "[docker-env] ERROR: Specified CONTAINER_ENGINE '${CONTAINER_ENGINE}' not found in PATH." >&2
            exit 1
        fi
        printf '%s\n' "${CONTAINER_ENGINE}"
        return 0
    fi
    if command -v docker >/dev/null 2>&1; then
        printf 'docker\n'
        return 0
    fi
    if command -v podman >/dev/null 2>&1; then
        printf 'podman\n'
        return 0
    fi
    echo "[docker-env] ERROR: Neither 'docker' nor 'podman' was found in PATH." >&2
    echo "[docker-env] Hint: Install Docker Engine or Podman, or set CONTAINER_ENGINE." >&2
    exit 1
}

engine_user_flags() {
    local engine="$1"
    local engine_base
    engine_base="$(basename "${engine}")"
    if [[ "${engine_base}" == "podman" ]]; then
        RUN_USER_FLAGS=(--userns=keep-id -e HOME=/tmp)
    else
        RUN_USER_FLAGS=(--user "$(id -u):$(id -g)" -e HOME=/tmp)
    fi
}

tty_flags() {
    TTY_FLAGS=()
    if [[ -t 0 && -t 1 ]]; then
        TTY_FLAGS=(-it)
    fi
}

build_image() {
    local engine="$1" target="$2" image="$3"
    shift 3
    local build_args=(--target "${target}" -t "${image}")
    if [[ -n "${UBUNTU_MIRROR:-}" ]]; then
        build_args+=(--build-arg "UBUNTU_MIRROR=${UBUNTU_MIRROR}")
    fi

    echo "[docker-env] Building image '${image}' (target=${target}) using ${engine}..."
    "${engine}" build "${build_args[@]}" "$@" "${TAICHU_DIR}" || return $?
    echo "[docker-env] Build complete: ${image}"
}

ensure_image() {
    local engine="$1" target="$2" image="$3"
    if "${engine}" image inspect "${image}" >/dev/null 2>&1; then
        return 0
    fi
    if [[ "${TAICHU_OFFLINE}" == "1" ]]; then
        echo "[docker-env] Offline mode requires a local '${image}' image. Load it or build it in advance." >&2
        return 1
    fi

    # Keep stdout available for commands that stream data (e.g. tar).
    build_image "${engine}" "${target}" "${image}" >&2
}

cmd_build() {
    local engine
    engine="$(detect_engine)"
    local target="sdk"
    local image="${TAICHU_IMAGE}"
    local extra_args=()

    while [[ $# -gt 0 ]]; do
        case "$1" in
            --guest-builder)
                target="guest-builder"
                image="${TAICHU_GUEST_BUILDER_IMAGE}"
                shift
                ;;
            *)
                extra_args+=("$1")
                shift
                ;;
        esac
    done

    build_image "${engine}" "${target}" "${image}" "${extra_args[@]}"
}

cmd_save() (
    local engine
    engine="$(detect_engine)"
    local target="sdk"
    local image="${TAICHU_IMAGE}"
    local base_name="taichu-sdk"

    local arch ext out_file
    arch="$(uname -m)"
    if command -v zstd >/dev/null 2>&1; then
        ext="tar.zst"
    else
        ext="tar.gz"
    fi

    out_file="${1:-${TAICHU_DIR}/out/dist/${base_name}-${arch}.${ext}}"
    case "${out_file}" in
        *.zst)
            if ! command -v zstd >/dev/null 2>&1; then
                echo "[docker-env] ERROR: 'zstd' is required to write ${out_file}" >&2
                exit 1
            fi
            ;;
        *.tar.gz|*.tgz|*.tar)
            ;;
        *)
            echo "[docker-env] ERROR: Unsupported archive extension for '${out_file}' (use .tar.zst, .tar.gz, or .tar)." >&2
            exit 1
            ;;
    esac

    ensure_image "${engine}" "${target}" "${image}"
    local directory name staging
    directory="$(dirname -- "${out_file}")"
    name="$(basename -- "${out_file}")"
    mkdir -p -- "$directory"
    staging="$(mktemp -d "$directory/.save.XXXXXXXX")"
    trap 'rm -rf -- "$staging"' EXIT

    echo "[docker-env] Exporting '${image}' -> ${out_file}..."
    if [[ "${out_file}" == *.zst ]]; then
        "${engine}" save "${image}" | zstd -T0 -10 -q -f -o "$staging/$name"
    elif [[ "${out_file}" == *.tar.gz || "${out_file}" == *.tgz ]]; then
        "${engine}" save "${image}" | gzip -c > "$staging/$name"
    else
        "${engine}" save -o "$staging/$name" "${image}"
    fi

    # Neither the compressor nor a failed save may truncate a usable SDK.
    # Compute the sidecar using the final basename before publishing either.
    (cd -- "$staging" && sha256sum -- "$name" > "$name.sha256")
    if command -v flock >/dev/null 2>&1; then
        exec 9< "$directory"
        flock 9
    fi
    if [[ -d "$out_file" || -d "$out_file.sha256" ]]; then
        echo "[docker-env] Output file or checksum is a directory: $out_file" >&2
        exit 1
    fi
    # package_offline may have catalogued an earlier standalone SDK save.
    # Only refresh this archive's existing entry, never unrelated checksums.
    local published=("$name") sums="$directory/SHA256SUMS.txt"
    local line checksum update=false
    if [[ -f "$sums" && ! -L "$sums" ]]; then
        checksum="$(<"$staging/$name.sha256")"
        while IFS= read -r line || [[ -n "$line" ]]; do
            if [[ "$line" =~ ^\\?[[:xdigit:]]{64}'  ' && "${line#*  }" == "${checksum#*  }" ]]; then
                line="$checksum"
                update=true
            fi
            printf '%s\n' "$line"
        done < "$sums" > "$staging/SHA256SUMS.txt"
    fi
    mv -fT -- "$staging/$name" "$out_file"
    mv -fT -- "$staging/$name.sha256" "$out_file.sha256"
    if "$update"; then
        mv -fT -- "$staging/SHA256SUMS.txt" "$sums"
        published+=("SHA256SUMS.txt")
    fi
    if [[ "${TAICHU_DELIVERY_RECEIPT:-}" == 1 ]]; then
        (cd -- "$directory" && stat --printf='[taichu-delivery] %d:%i:%s %n\n' -- "${published[@]}")
    fi
    echo "[docker-env] Checksum written: ${out_file}.sha256"
    echo "[docker-env] Saved offline image: ${out_file}"
)

cmd_load() {
    local engine
    engine="$(detect_engine)"
    local archive="${1:-}"
    if [[ -z "${archive}" ]]; then
        echo "[docker-env] ERROR: Missing archive path. Usage: $0 load <ARCHIVE_PATH>" >&2
        exit 1
    fi
    if [[ ! -f "${archive}" ]]; then
        echo "[docker-env] ERROR: Archive file not found: ${archive}" >&2
        exit 1
    fi

    echo "[docker-env] Loading offline image from ${archive} using ${engine}..."
    case "${archive}" in
        *.tar.zst|*.zst)
            if ! command -v zstd >/dev/null 2>&1; then
                echo "[docker-env] ERROR: 'zstd' is required to decompress ${archive}" >&2
                exit 1
            fi
            zstd -dc "${archive}" | "${engine}" load
            ;;
        *.tar.gz|*.tgz)
            gzip -dc "${archive}" | "${engine}" load
            ;;
        *.tar)
            "${engine}" load -i "${archive}"
            ;;
        *)
            echo "[docker-env] ERROR: Unsupported archive format: ${archive}" >&2
            exit 1
            ;;
    esac
    echo "[docker-env] Image loaded successfully."
}

run_in_sdk() {
    local offline_mode="$1"
    shift

    local engine
    engine="$(detect_engine)"
    engine_user_flags "${engine}"
    tty_flags
    if [[ "${1:-}" == --stdin ]]; then
        # Keep binary pipelines open without allocating a pseudo-terminal.
        TTY_FLAGS=(-i)
        shift
    fi

    local net_flags=()
    if [[ "${offline_mode}" == "1" ]]; then
        net_flags=(--network none -e CARGO_NET_OFFLINE=true)
    fi
    if [[ "${TAICHU_OFFLINE}" == "1" ]]; then
        net_flags+=(-e TAICHU_OFFLINE=1)
    fi

    ensure_image "${engine}" sdk "${TAICHU_IMAGE}"
    exec "${engine}" run --rm --init --pull=never \
        "${TTY_FLAGS[@]}" \
        "${RUN_USER_FLAGS[@]}" \
        "${net_flags[@]}" \
        -e TAICHU_SDK_IN_CONTAINER=1 \
        -v "${TAICHU_DIR}:/workspace" \
        -w /workspace \
        "${TAICHU_IMAGE}" \
        "$@"
}

cmd_test() {
    local offline="${TAICHU_OFFLINE:-1}"
    run_in_sdk "${offline}" /bin/bash -c '
        set -euo pipefail
        cargo fmt --all -- --check
        # The bare-metal kernel is deliberately excluded from the host workspace.
        cargo fmt --manifest-path vmm/crates/taichu-kernel/Cargo.toml -- --check
        cargo test --locked --workspace --offline
        cargo clippy --locked --workspace --all-targets --offline -- -D warnings
        cargo check --locked --manifest-path vmm/crates/taichu-config/Cargo.toml --no-default-features --offline
        cargo check --locked -p taichu-core --target aarch64-unknown-none-softfloat --offline
    '
}

cmd_qemu() {
    local offline="${TAICHU_OFFLINE:-1}"
    run_in_sdk "${offline}" ./scripts/qemu/run_qemu.sh --build
}

cmd_qemu_dual() {
    local offline="${TAICHU_OFFLINE:-1}"
    local prepare="0"
    local interactive="0"

    while [[ $# -gt 0 ]]; do
        case "$1" in
            --prepare)
                prepare="1"
                shift
                ;;
            --interactive|-i)
                interactive="1"
                shift
                ;;
            *)
                echo "[docker-env] ERROR: Unknown option '$1' for qemu-dual." >&2
                exit 1
                ;;
        esac
    done

    if [[ "${prepare}" == "1" ]]; then
        cmd_prepare_guests
    else
        cmd_ensure_guests qemu-dual
    fi

    local qemu_args=()
    if [[ "${interactive}" == "1" ]]; then
        qemu_args+=(--interactive)
    fi
    run_dual_qemu "${offline}" guest-images "${qemu_args[@]}"
}

run_guest_builder() {
    local engine
    engine="$(detect_engine)"
    engine_user_flags "${engine}"
    tty_flags

    local net_flags=()
    if [[ "${TAICHU_OFFLINE}" == "1" ]]; then
        net_flags=(--network none -e CARGO_NET_OFFLINE=true -e TAICHU_OFFLINE=1)
    fi
    ensure_image "${engine}" guest-builder "${TAICHU_GUEST_BUILDER_IMAGE}"
    echo "[docker-env] Preparing guest artifacts in '${TAICHU_GUEST_BUILDER_IMAGE}'..."
    "${engine}" run --rm --init --pull=never \
        "${TTY_FLAGS[@]}" \
        "${RUN_USER_FLAGS[@]}" \
        "${net_flags[@]}" \
        -v "${TAICHU_DIR}:/workspace" \
        -w /workspace \
        "${TAICHU_GUEST_BUILDER_IMAGE}" \
        "$@"
}

cmd_prepare_guests() {
    if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" == "1" ]]; then
        "${SCRIPT_DIR}/build/prepare_dual_os_images.sh" "$@"
    else
        run_guest_builder ./scripts/build/prepare_dual_os_images.sh "$@"
    fi
}

cmd_build_guests() {
    if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" == "1" ]]; then
        "${SCRIPT_DIR}/build/build_dual_os_from_source.sh" "$@"
    else
        run_guest_builder ./scripts/build/build_dual_os_from_source.sh "$@"
    fi
}

cmd_ensure_guests() {
    local target="${1:-}" directory prepare
    case "${target}" in
        qemu-dual) directory=guest-images; prepare=cmd_prepare_guests ;;
        qemu-dual-src) directory=guest-images-src; prepare=cmd_build_guests ;;
        *)
            echo "[docker-env] Usage: $0 ensure-guests <qemu-dual|qemu-dual-src>" >&2
            exit 2
            ;;
    esac
    shift

    local file
    for file in Image initramfs.cpio.gz linux-guest-auto.dtb linux-guest-interactive.dtb freertos.bin; do
        if [[ ! -f "${TAICHU_DIR}/out/${directory}/${file}" || ! -s "${TAICHU_DIR}/out/${directory}/${file}" ]]; then
            "${prepare}" "$@"
            return
        fi
    done
}

run_dual_qemu() {
    local offline="$1" directory="$2"
    shift 2
    if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" == "1" ]]; then
        exec env CARGO_NET_OFFLINE=true TAICHU_GUEST_IMG_DIR="${TAICHU_DIR}/out/${directory}" \
            "${SCRIPT_DIR}/qemu/run_qemu_dual.sh" --build "$@"
    fi
    run_in_sdk "${offline}" env TAICHU_GUEST_IMG_DIR="/workspace/out/${directory}" ./scripts/qemu/run_qemu_dual.sh --build "$@"
}

cmd_qemu_dual_src() {
    local offline="${TAICHU_OFFLINE:-1}"
    local rebuild="0"
    local defconfig="0"
    local interactive="0"

    while [[ $# -gt 0 ]]; do
        case "$1" in
            --rebuild)
                rebuild="1"
                shift
                ;;
            --defconfig)
                defconfig="1"
                shift
                ;;
            --interactive|-i)
                interactive="1"
                shift
                ;;
            *)
                echo "[docker-env] ERROR: Unknown option '$1' for qemu-dual-src." >&2
                exit 1
                ;;
        esac
    done

    local build_flags=()
    if [[ "${defconfig}" == "1" ]]; then
        build_flags+=(--defconfig)
    fi
    if [[ "${rebuild}" == "1" ]]; then
        cmd_build_guests --force "${build_flags[@]}"
    else
        cmd_ensure_guests qemu-dual-src "${build_flags[@]}"
    fi

    local qemu_args=()
    if [[ "${interactive}" == "1" ]]; then
        qemu_args+=(--interactive)
    fi
    run_dual_qemu "${offline}" guest-images-src "${qemu_args[@]}"
}

cmd_shell() {
    local offline="${TAICHU_OFFLINE:-0}"
    if [[ "${1:-}" == "--offline" ]]; then
        offline="1"
        shift
    fi
    run_in_sdk "${offline}" /bin/bash "$@"
}

cmd_exec() {
    local offline="${TAICHU_OFFLINE:-0}"
    if [[ "${1:-}" == "--offline" ]]; then
        offline="1"
        shift
    fi
    if [[ $# -eq 0 || ( "$1" == --stdin && $# -eq 1 ) ]]; then
        echo "[docker-env] ERROR: Missing command. Usage: $0 exec [--offline] [--stdin] <CMD...>" >&2
        exit 1
    fi
    run_in_sdk "${offline}" "$@"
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
        build)
            cmd_build "$@"
            ;;
        save)
            cmd_save "$@"
            ;;
        load)
            cmd_load "$@"
            ;;
        test)
            cmd_test "$@"
            ;;
        qemu)
            cmd_qemu "$@"
            ;;
        qemu-dual)
            cmd_qemu_dual "$@"
            ;;
        prepare-guests)
            cmd_prepare_guests "$@"
            ;;
        ensure-guests)
            cmd_ensure_guests "$@"
            ;;
        build-guests)
            cmd_build_guests "$@"
            ;;
        build-rk3588-guests)
            run_guest_builder ./scripts/build/build_rk3588_board.sh --guests
            ;;
        qemu-dual-src)
            cmd_qemu_dual_src "$@"
            ;;
        cli)
            exec "${SCRIPT_DIR}/studio_binary.sh" cli "$@"
            ;;
        studio)
            exec "${SCRIPT_DIR}/start_studio.sh" "$@"
            ;;
        shell)
            cmd_shell "$@"
            ;;
        exec)
            cmd_exec "$@"
            ;;
        *)
            echo "[docker-env] ERROR: Unknown command '${subcmd}'." >&2
            echo >&2
            usage >&2
            exit 1
            ;;
    esac
}

main "$@"
