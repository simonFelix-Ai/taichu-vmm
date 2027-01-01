# Taichu VMM

[中文](README.md) · [Architecture and porting](docs/COMMERCIAL_ARCHITECTURE.md) · [Edition matrix](docs/EDITION_MATRIX.md)

Taichu is a Rust Type-1 hypervisor for ARMv8-A EL2. It uses Stage-2 translation, virtual interrupts and CPU partitioning to manage multiple guests. Taichu Studio provides a web interface, CLI, REST API and MCP server for assigning resources, checking conflicts and exporting deployment files.

## Quick start

On x86_64 or ARM64 Linux (including WSL), the first launch downloads the latest stable [Studio trial](https://github.com/simonFelix-Ai/taichu-vmm/releases), verifies its signed manifest and SHA-256 digest, and caches it under `out/studio/`. The updater uses Python 3, OpenSSL and curl or wget. With a verified cache, the launcher checks at most once every 24 hours and works offline. Stop Studio and run `./scripts/rollback_studio.sh` to restore the previous version and skip the rejected release.

```bash
git clone https://github.com/simonFelix-Ai/taichu-vmm.git
cd taichu-vmm
./scripts/start_studio.sh
```

Open [Studio](http://127.0.0.1:8080). Studio runs on the host with your serial and network permissions. For offline installation, place the verified executable at `out/bin/taichu-studio` and make it executable. See the [evaluation terms](COMMERCIAL_LICENSE.md). Docker handles compilation, DTB export and QEMU simulation.

Use `TAICHU_OFFLINE=1 ./scripts/start_studio.sh` to skip update checks and use a verified cache or local executable. Prepare SDK images and guest dependencies before going offline. This setting also prevents automatic image builds and dependency downloads during normal builds and packaging. An explicit SDK image build can still require network access.

### Build and configure VMM independently

Start Docker in the cloned repository. The first command builds the SDK image online. Studio is optional.

```bash
./scripts/docker-env.sh exec --offline cargo run --locked --offline -p taichu-config --example config
```

The example writes JSON, DTS and H1CFG to `out/config/`. Append `-- out/config/cockpit.json` to validate an edited configuration and export it again.

## Boot the hypervisor in QEMU

```bash
./scripts/docker-env.sh test
./scripts/docker-env.sh qemu
```

The script prints `SUCCESS` after checking boot, device access, hypercalls and shutdown. Serial output goes to `out/logs/taichu_qemu_boot.log`. This smoke test runs a built-in EL1 guest. Linux and RTOS guests require separate images.

## Board evaluation

For a connected board, prepare Python 3, serial permissions and the network link. Select **ATK-DLRK3588 → Board tools** in the same Studio session. The Chinese guides cover [RAM boot](docs/RK3588_BRINGUP.md), [Linux and FreeRTOS qualification](docs/RK3588_QUALIFICATION.md), [timing measurements](docs/RK3588_MEASUREMENT.md) and [portable bundles](docs/RK3588_STUDIO_PORTABLE.md). Observed peaks do not establish worst-case latency. Verify DMA isolation for each device on the target board.

## Source and licensing

- [Core crates](vmm/crates) cover the architecture, hypervisor core, device model, configuration, benchmarks and bare-metal kernel. They are available under [GPL-2.0-only](LICENSE) or a [commercial license](COMMERCIAL_LICENSE.md). [Guest support](vmm/guests) includes Linux, FreeRTOS and ThreadX.
- Studio is distributed separately under a [proprietary license](COMMERCIAL_LICENSE.md) with free personal, academic and non-commercial evaluation. Contact [Mr. Tang](mailto:tangzhongp@qq.com) for commercial licensing.
- [Scripts](scripts) support builds, emulation, board tests and offline packaging. Generated files default to `out/`. See the [contribution guide](CONTRIBUTING.md) and [security policy](SECURITY.md).
