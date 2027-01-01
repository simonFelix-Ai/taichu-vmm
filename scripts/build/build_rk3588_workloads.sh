#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

out="$PWD/out/rk3588/real-load"
base="$PWD/out/rk3588/qualification"
mkdir -p "$out"

model_rev=9217f5db79a29953eb74d5343926648285ec7e67
model_sha=74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db
model="$out/qwen.gguf"
if ! echo "$model_sha  $model" | sha256sum --check --status; then
    if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
        echo "Offline mode requires a verified local model at $model" >&2
        exit 1
    fi
    curl --fail --location --silent --show-error --continue-at - --retry 2 \
        --connect-timeout 20 --max-time 900 \
        "https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/$model_rev/qwen2.5-0.5b-instruct-q4_k_m.gguf" \
        -o "$model.tmp"
    echo "$model_sha  $model.tmp" | sha256sum --check
    mv "$model.tmp" "$model"
fi

if [[ "${TAICHU_SDK_IN_CONTAINER:-0}" != "1" ]] || ! command -v aarch64-linux-gnu-g++ >/dev/null || ! command -v cmake >/dev/null ||
   ! command -v cargo >/dev/null || ! command -v cpio >/dev/null || ! command -v fdtput >/dev/null; then
    image=taichu-rk3588-workloads:local
    if ! docker image inspect "$image" >/dev/null 2>&1; then
        if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
            echo "Offline mode requires a local $image image" >&2
            exit 1
        fi
        sdk="${TAICHU_SDK_IMAGE:-taichu-sdk:latest}"
        docker build --build-arg "TAICHU_WORKLOADS_BASE=$sdk" -t "$image" - <<'DOCKERFILE'
ARG TAICHU_WORKLOADS_BASE
FROM ${TAICHU_WORKLOADS_BASE}
RUN apt-get update -qq && apt-get install -y --no-install-recommends cmake g++-aarch64-linux-gnu && rm -rf /var/lib/apt/lists/*
DOCKERFILE
    fi
    net_flags=()
    if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
        net_flags=(--network none --pull=never -e TAICHU_OFFLINE=1 -e CARGO_NET_OFFLINE=true)
    fi
    exec docker run --rm "${net_flags[@]}" -v "$PWD:/workspace" -w /workspace "$image" \
        bash scripts/build/build_rk3588_workloads.sh
fi

bash scripts/build/build_rk3588_qualification.sh

tag=b5630
revision=4c763c8d1b4d4de20bf364ec1837430783cba984
source="$out/llama-src"
build="$out/llama-build-$tag"
if [[ ! -x "$build/bin/llama-bench" ]]; then
    if [[ ! -d "$source/.git" ]]; then
        if [[ "${TAICHU_OFFLINE:-}" == 1 ]]; then
            echo "Offline mode requires cached llama.cpp sources in $source" >&2
            exit 1
        fi
        GIT_LFS_SKIP_SMUDGE=1 git clone --depth 1 --single-branch --branch "$tag" \
            https://github.com/ggml-org/llama.cpp.git "$source"
    fi
    [[ "$(git -C "$source" rev-parse HEAD)" = "$revision" ]]
    git -C "$source" diff --quiet HEAD --
    cmake -S "$source" -B "$build" -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
        -DCMAKE_C_COMPILER=aarch64-linux-gnu-gcc -DCMAKE_CXX_COMPILER=aarch64-linux-gnu-g++ \
        -DCMAKE_EXE_LINKER_FLAGS=-static -DBUILD_SHARED_LIBS=OFF \
        -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DGGML_CPU_ARM_ARCH=armv8.2-a+dotprod \
        -DLLAMA_CURL=OFF -DLLAMA_BUILD_TESTS=OFF -DLLAMA_BUILD_EXAMPLES=OFF -DLLAMA_BUILD_SERVER=OFF
    cmake --build "$build" --target llama-bench -j "${JOBS:-4}"
fi
scripts/build/build_kernel.sh --rk3588-workloads

stage=$(mktemp -d "$out/assets.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage/opt/rk-workloads" "$stage/bin"
install -m 755 vmm/guests/linux/rk3588_qwenbench.sh "$stage/bin/qwenbench"
install -m 755 "$build/bin/llama-bench" "$stage/opt/rk-workloads/llama-bench"
aarch64-linux-gnu-strip "$stage/opt/rk-workloads/llama-bench"
ln "$model" "$stage/opt/rk-workloads/qwen.gguf"
# Linux supports concatenated compressed and uncompressed newc archives.
cp "$base/initramfs-test.cpio.gz" "$stage/initramfs"
base_bytes=$(stat -c%s "$stage/initramfs")
truncate -s "$(((base_bytes + 3) / 4 * 4))" "$stage/initramfs"
(cd "$stage" && find bin opt -print0 | sort -z | cpio --quiet -o --reproducible --null -H newc --owner=0:0) \
    >>"$stage/initramfs"
dtb="$stage/linux-workloads.dtb"
initrd_bytes=$(stat -c%s "$stage/initramfs")
if ((initrd_bytes == 0 || initrd_bytes >= 0x50000000 / 2)); then
    echo "Model initramfs must fit below the midpoint of the 1.25 GiB Linux model bank" >&2
    exit 1
fi
cp "$base/linux-guest-test.dtb" "$dtb"
fdtput -c "$dtb" /memory@80000000
fdtput -t s "$dtb" /memory@80000000 device_type memory
fdtput -t x "$dtb" /memory@80000000 reg 0 80000000 0 50000000
fdtput -t x "$dtb" /chosen linux,initrd-start 0 80000000
fdtput -t x "$dtb" /chosen linux,initrd-end 0 "$(printf '%x' "$((0x80000000 + initrd_bytes))")"
fdtput -t s "$dtb" /chosen bootargs 'console=ttyAMA0,115200 rdinit=/init loglevel=4 panic=0 iomem=relaxed'
install -m 644 out/kernel-rk3588-workloads/aarch64-unknown-none-softfloat/release/taichu-rk3588-workloads.img "$out/"
mv "$dtb" "$out/"
mv "$stage/initramfs" "$out/initramfs-workloads.cpio"
