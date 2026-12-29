# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
# Copyright (c) 2026 Hyper-1 Project Contributors
#
# Multi-stage Dockerfile for Taichu (Ubuntu 24.04 LTS base):
#   - Default target (sdk): Air-gapped full development, bare-metal AArch64 build,
#     QEMU EL2 simulation (with pre-vendored Cargo crates).
#
# Build examples:
#   ./scripts/docker-env.sh build
#
# Optional mirror acceleration (e.g. USTC in China):
#   ./scripts/docker-env.sh build \
#     --build-arg UBUNTU_MIRROR=mirrors.ustc.edu.cn \
#     --build-arg RUSTUP_DIST_SERVER=https://mirrors.ustc.edu.cn/rust-static \
#     --build-arg RUSTUP_UPDATE_ROOT=https://mirrors.ustc.edu.cn/rust-static/rustup \
#     --build-arg CARGO_CRATES_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/

ARG UBUNTU_VERSION=24.04
ARG RUST_VERSION=1.85.1
ARG GUEST_BUILD_PACKAGES="gcc-aarch64-linux-gnu libc6-dev-arm64-cross binutils-aarch64-linux-gnu bc bison flex libssl-dev libelf-dev python3 xz-utils bzip2 cpio gawk file"

# -----------------------------------------------------------------------------
# Stage 0: Shared Ubuntu 24.04 + Rust toolchain base
# -----------------------------------------------------------------------------
FROM ubuntu:${UBUNTU_VERSION} AS rust-base

ARG DEBIAN_FRONTEND=noninteractive
ARG UBUNTU_MIRROR=""
ARG RUST_VERSION=1.85.1
ARG RUSTUP_DIST_SERVER=""
ARG RUSTUP_UPDATE_ROOT=""

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN if [ -n "${UBUNTU_MIRROR}" ]; then \
        for f in /etc/apt/sources.list /etc/apt/sources.list.d/ubuntu.sources; do \
            if [ -f "$f" ]; then \
                sed -i "s|archive.ubuntu.com|${UBUNTU_MIRROR}|g; s|security.ubuntu.com|${UBUNTU_MIRROR}|g; s|ports.ubuntu.com|${UBUNTU_MIRROR}|g" "$f"; \
            fi; \
        done; \
    fi \
    && apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        gcc \
        libc6-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN set -eux; \
    arch="$(uname -m)"; \
    case "${arch}" in \
        x86_64|amd64) rustup_arch="x86_64-unknown-linux-gnu" ;; \
        aarch64|arm64) rustup_arch="aarch64-unknown-linux-gnu" ;; \
        *) echo "Unsupported architecture: ${arch}" >&2; exit 1 ;; \
    esac; \
    if [ -n "${RUSTUP_DIST_SERVER}" ]; then \
        export RUSTUP_DIST_SERVER="${RUSTUP_DIST_SERVER}"; \
    fi; \
    if [ -n "${RUSTUP_UPDATE_ROOT}" ]; then \
        export RUSTUP_UPDATE_ROOT="${RUSTUP_UPDATE_ROOT}"; \
    fi; \
    update_root="${RUSTUP_UPDATE_ROOT:-https://static.rust-lang.org/rustup}"; \
    curl -fsSL "${update_root}/dist/${rustup_arch}/rustup-init" -o /tmp/rustup-init; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y \
        --profile minimal \
        --default-toolchain "${RUST_VERSION}" \
        -c clippy,rustfmt,llvm-tools \
        -t aarch64-unknown-none-softfloat \
        --no-modify-path; \
    rm -f /tmp/rustup-init; \
    mkdir -p /etc/profile.d; \
    printf 'export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo\nexport PATH=/usr/local/cargo/bin:$PATH\n' > /etc/profile.d/rust.sh; \
    rustc --version; \
    cargo --version

# -----------------------------------------------------------------------------
# Stage 1: Vendor all workspace + bare-metal kernel crates
# -----------------------------------------------------------------------------
FROM rust-base AS vendorer

ARG CARGO_CRATES_MIRROR=""

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY vmm/crates/ ./vmm/crates/

RUN if [ -n "${CARGO_CRATES_MIRROR}" ]; then \
        mkdir -p /usr/local/cargo; \
        printf '[source.crates-io]\nreplace-with = "mirror"\n\n[source.mirror]\nregistry = "%s"\n' \
            "${CARGO_CRATES_MIRROR}" > /usr/local/cargo/config.toml; \
    fi \
    && cargo vendor --respect-source-config --locked --sync vmm/crates/taichu-kernel/Cargo.toml /opt/taichu/vendor

# -----------------------------------------------------------------------------
# Stage 2: Full SDK base (Ubuntu 24.04 + Rust + bare-metal target + QEMU + binutils + dtc + vendor)
# -----------------------------------------------------------------------------
FROM rust-base AS sdk-base

ARG DEBIAN_FRONTEND=noninteractive
ARG INSTALL_AARCH64_GCC=0

RUN EXTRA_PKGS=""; \
    if [ "${INSTALL_AARCH64_GCC}" = "1" ]; then EXTRA_PKGS="gcc-aarch64-linux-gnu"; fi; \
    apt-get update && apt-get install -y --no-install-recommends \
        binutils-aarch64-linux-gnu \
        qemu-system-arm \
        ipxe-qemu \
        device-tree-compiler \
        git \
        make \
        zstd \
        tar \
        gzip \
        ${EXTRA_PKGS} \
    && rm -rf /var/lib/apt/lists/*

COPY --from=vendorer /opt/taichu/vendor /opt/taichu/vendor

RUN printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "/opt/taichu/vendor"\n' \
        > /usr/local/cargo/config.toml \
    && rm -rf /usr/local/cargo/registry \
    && chmod -R a+rX /opt/taichu /usr/local/rustup /usr/local/cargo \
    && chmod 0777 /usr/local/cargo

ENV TAICHU_SDK_IN_CONTAINER=1
WORKDIR /workspace

# -----------------------------------------------------------------------------
# Stage 3: AArch64 Linux / BusyBox / FreeRTOS from-source cross-compile image
# -----------------------------------------------------------------------------
FROM ubuntu:${UBUNTU_VERSION} AS guest-builder

ARG DEBIAN_FRONTEND=noninteractive
ARG UBUNTU_MIRROR=""
ARG GUEST_BUILD_PACKAGES

RUN if [ -n "${UBUNTU_MIRROR}" ]; then \
        for f in /etc/apt/sources.list /etc/apt/sources.list.d/ubuntu.sources; do \
            if [ -f "$f" ]; then \
                sed -i "s|archive.ubuntu.com|${UBUNTU_MIRROR}|g; s|security.ubuntu.com|${UBUNTU_MIRROR}|g; s|ports.ubuntu.com|${UBUNTU_MIRROR}|g" "$f"; \
            fi; \
        done; \
    fi \
    && apt-get update && apt-get install -y --no-install-recommends \
        ${GUEST_BUILD_PACKAGES} \
        gcc \
        libc6-dev \
        make \
        gzip \
        tar \
        device-tree-compiler \
        curl \
        git \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
CMD ["/bin/bash"]

# -----------------------------------------------------------------------------
# Stage 4 (default): Full air-gapped SDK image (Ubuntu 24.04)
# -----------------------------------------------------------------------------
FROM sdk-base AS sdk

ARG DEBIAN_FRONTEND=noninteractive
ARG GUEST_BUILD_PACKAGES
RUN apt-get update && apt-get install -y --no-install-recommends ${GUEST_BUILD_PACKAGES} \
    && rm -rf /var/lib/apt/lists/*

LABEL io.taichu.sdk.guest-tools="1"

LABEL org.opencontainers.image.title="Taichu SDK" \
      org.opencontainers.image.description="Air-gapped AArch64 EL2 Hypervisor SDK on Ubuntu 24.04 (Rust, bare-metal target, QEMU, dtc, vendored crates)" \
      org.opencontainers.image.source="https://github.com/simonFelix-Ai/taichu-vmm" \
      org.opencontainers.image.licenses="GPL-2.0-only OR LicenseRef-Hyper1-Commercial"

CMD ["/bin/bash"]
