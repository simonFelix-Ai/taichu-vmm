# 太初 商业级 Type-1 Hypervisor 用户手册 (`USER_GUIDE`)

- **版本:** v0.4.0
- **适用产品:** 太初 ARMv8-A EL2 Type-1 Hypervisor & 太初 Studio
- **相关文档:** [开发者与客户完整使用指南 (`PRODUCT_USAGE_GUIDE`)](PRODUCT_USAGE_GUIDE.md) · [项目主页](../README.md) · [English README](../README_EN.md) · [商业系统架构](COMMERCIAL_ARCHITECTURE.md) · [实板测量说明](RK3588_MEASUREMENT.md)

---

## 第 1 章 环境要求与 Ubuntu 24.04 容器准备

所有编译、测试、QEMU ARM64 EL2 仿真与离线打包均统一在 **Ubuntu 24.04 LTS Docker / Podman SDK 容器（`taichu-sdk:latest`）** 内以 `--network none` 离线模式执行，宿主机**无需安装 Rust、`rustc`、`cargo`、`aarch64-unknown-none-softfloat`、`objcopy` 或 QEMU**。

| 组件 | 用途 | 宿主机验证方式 |
| --- | --- | --- |
| **容器引擎 (`docker` / `podman`)** | 源码构建与仿真使用 Ubuntu 24.04 `taichu-sdk:latest` | `docker --version` 或 `podman --version` |
| **容器守护进程（Daemon）** | 离线调度与 `--network none` 隔离构建（Studio View 4 自动体检） | `docker info` |
| **`zstd`（可选）** | 压缩导出 `out/dist/*.tar.zst` 离线镜像包（未安装时自动回退 gzip） | `zstd --version` |

> 单文件 Studio 内嵌 Web 界面。直接运行程序即可在 `127.0.0.1:8080` 使用配置编辑、校验及 DTS、H1CFG 导出。DTB 导出需要 `dtc`。工作区启动脚本会调用 SDK 中的 `dtc`，独立版使用本机可用的 `dtc`。

### 1.2 Ubuntu 24.04 LTS Docker / Podman 一体化环境与无外网离线交付

针对内网隔离、多发行版统一或快速评估场景，仓库根目录提供基于 **Ubuntu 24.04 LTS** 的[Dockerfile](../Dockerfile) 与封装脚本 [scripts/docker-env.sh](../scripts/docker-env.sh)（自动兼容 `docker` 与无守护进程的 `podman`，并按当前用户 UID 映射权限）：

- **镜像体积与预装组件**：
  - `taichu-sdk:latest`（默认目标 `sdk`，约 **`2.1 GB`**）：基于 Ubuntu 24.04 LTS，预装 Rust `1.85.1`、`aarch64-unknown-none-softfloat` 目标、`binutils-aarch64-linux-gnu`、`qemu-system-arm`、**`ipxe-qemu`**、`device-tree-compiler` 及全套离线 `cargo vendor` 依赖。

1. **在线构建与运行**：
   所需镜像在首次使用时自动构建。
   ```bash
   ./scripts/docker-env.sh test      # 在 --network none 离线容器中执行全套测试与 Clippy
   ./scripts/docker-env.sh qemu      # 在 --network none 离线容器中编译并运行 QEMU EL2 闭环验证
   ./scripts/start_studio.sh         # 启动宿主机 Web 工作台（访问 http://127.0.0.1:8080）
   ./scripts/docker-env.sh shell     # 进入交互式容器终端

   ```
2. **国内镜像源加速与 WSL2 网络提示**：
   若处于中国大陆网络环境或 WSL2 出现容器内 DNS/MTU 阻塞，可传入 USTC 镜像构建参数并附加 `--network=host`：
   ```bash
   ./scripts/docker-env.sh build --network=host \
     --build-arg UBUNTU_MIRROR=mirrors.ustc.edu.cn \
     --build-arg RUSTUP_DIST_SERVER=https://mirrors.ustc.edu.cn/rust-static \
     --build-arg RUSTUP_UPDATE_ROOT=https://mirrors.ustc.edu.cn/rust-static/rustup \
     --build-arg CARGO_CRATES_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/
   ```
   Studio Web UI 的「构建与交付」视图也提供这些构建选项。
3. **无外网客户机离线迁移（`save` / `load`）**：
   - 在有外网机器执行 `./scripts/docker-env.sh build && ./scripts/docker-env.sh save out/dist/taichu-sdk.tar.zst`（生成镜像压缩包及 `.sha256` 校验文件）。
   - 将压缩包拷贝至无外网目标机后执行 `./scripts/docker-env.sh load out/dist/taichu-sdk.tar.zst`，随后即可断网运行 `test` 和 `qemu`。离线源码包不含 Studio，请从 [GitHub Releases](https://github.com/simonFelix-Ai/taichu-vmm/releases) 下载对应架构的程序与同名 `.sha256` 文件，在下载目录执行 `sha256sum -c taichu-studio-linux-$(uname -m).sha256`，校验通过后将程序复制到工作区的 `out/bin/taichu-studio` 并赋予执行权限。
   - 严格断网运行前设置 `export TAICHU_OFFLINE=1`。Studio 启动器跳过联网检查，可回退到已验证的上一版。没有可用版本时需设置 `TAICHU_STUDIO_BIN` 或安装本地程序。SDK 与 Guest 构建容器禁用网络，缺少镜像时直接提示准备镜像。仅使用 `exec --offline` 或 `shell --offline` 会隔离运行容器的网络，仍允许首次自动构建镜像。显式的 `docker-env.sh build` 是单独的镜像准备步骤，可能需要联网。
4. **离线交付形态（[scripts/package_offline.sh](../scripts/package_offline.sh)）**：
   - **VMM 运行评估包**（`./scripts/package_offline.sh vmm-bundle [--target qemu|qemu-dual|qemu-dual-src]`）：生成 AArch64 ELF、裸二进制、内嵌 `boot.h1cfg` 和启动验证脚本。默认 `qemu` 使用内嵌演示 Guest，解压后运行 `./run_qemu.sh`。双系统包额外携带 Linux、BusyBox、FreeRTOS 和两种启动模式的 DTB，解压后运行 `./run_qemu_dual.sh`。
     - `qemu-dual` 使用 `out/guest-images/`，缺少镜像时自动准备预制 Guest。
     - `qemu-dual-src` 使用 `out/guest-images-src/`，缺少镜像时在 SDK 内从源码构建 Linux、BusyBox 和 FreeRTOS。
     - 在 Studio 的「构建与交付」页顶部选择运行形态。同一选择用于「编译与测试」的内核编译、QEMU 验证和「镜像与打包」的 VMM 打包。首次准备 Guest 可能需要联网。解压运行评估包需要 Bash 和 `qemu-system-aarch64`。
   - **开发者离线源码包**（`./scripts/package_offline.sh source-bundle`）：导出源码、Cargo vendor 依赖和离线 Cargo 配置，供离线重编译。解压后在包根目录再次运行该命令，会复用包内的 `vendor/` 和离线配置，无需再启动 Docker。变更依赖时请先更新锁文件及对应的 vendor 内容，并用空 Cargo 缓存复验。源码目录中的 Python 字节码、构建目录、`node_modules`、`.env` 和日志不会打入包中。
   - **Studio 单文件**（`./scripts/package_offline.sh studio-bundle`）：将当前选中的程序复制到 `out/dist/taichu-studio-linux-<架构>`，可复制到同架构 Linux 直接执行。校验值写入 `SHA256SUMS.txt`，授权文件通过 `licenses` 子命令查看。内核另用 `vmm-bundle` 交付。
   - **离线 Docker 镜像包**（`./scripts/package_offline.sh docker-bundle`）可导出完整 VMM SDK 镜像。默认先构建镜像。`TAICHU_OFFLINE=1` 时，`docker-bundle` 和 `all` 直接导出本地 `TAICHU_IMAGE`，请提前核对镜像版本。严格离线时，`prepare-guests --force` 使用已有缓存重新生成 Guest 文件。

打包需要 `sha256sum`。脚本在输出目录中暂存本次交付的全部文件，构建、压缩或校验失败时保留上一版。请预留新旧两版同时占用的磁盘空间。在 Linux 上安装 `flock` 后，同一目录的多个发布进程会依次替换文件，最后更新 `SHA256SUMS.txt`。单个文件通过重命名替换，整个目录分步更新。若发布过程中断，请重新执行打包，待写入结束后在交付目录运行 `sha256sum -c SHA256SUMS.txt` 再分发。

> **WSL / Linux Docker 凭证辅助提示**：若宿主机 `~/.docker/config.json` 中残留 Windows Docker Desktop 遗留字段 `"credsStore": "desktop.exe"`，原生 `docker build`/`run` 可能报错找不到凭证程序；Studio 构建与交付中心会自动隔离处理该问题，手动排查请参阅第 9.2 节 Q6。

---

## 第 2 章 Docker 容器内构建、单元测试与交叉编译验证

所有命令默认在仓库根目录（[Cargo.toml](../Cargo.toml)）通过 [scripts/docker-env.sh](../scripts/docker-env.sh) 执行，宿主机无需安装 Rust。

### 2.1 运行全工作空间测试（离线 Docker 单元与集成测试）

`Cargo.toml` 将 `taichu-config`、`taichu-arch`、`taichu-core`、`taichu-dm`、`taichu-bench` 纳入 `members`，并将裸金属 `vmm/crates/taichu-kernel` 置于 `exclude`：

```bash
# 一键在 --network none 容器中完成全量 workspace 测试、Clippy -D warnings 与 no_std 检查
./scripts/docker-env.sh test
```

测试覆盖范围：
- `taichu-config`：两个板卡预设与四个行业模板的静态校验、一键冲突自动修复（`auto_fix_config`）、PA/IPA/CPU/IRQ/MMIO/4KB 冲突检测、纯二进制 `.h1cfg`（`H1CFG_FLAG_COMPACT_BIN = 0x0002`）CRC32 损坏拒绝、DTS/`dtc` 编译。
- `taichu-arch`：4 KiB 3/4 级批量 Stage-1/Stage-2 页表映射与大页拆分、vGICv3 注入与维护中断重填、SMMUv3 描述符和命令队列辅助代码、vPSCI 1.0/1.1。
- `taichu-core`：惰性污点清零 `PhysFrameAllocator`、256 级 O(1) 优先级调度器、`VdevBus` / `Vsyscfg` CRU ACL、SMCCC Hypercall、遥测环。
- `taichu-dm`：零堆分配 Split-Virtqueue 描述符越界/环路防护、`VirtioBlkDevice`、`VirtioNetDevice`、`VirtioConsoleDevice`。

### 2.2 在容器内执行精细格式化、Clippy 与 `#![no_std]` / 裸金属编译检查

如需在容器内单独执行某一门禁步骤或交叉编译内核，可使用 `--offline` 透传参数给 `docker-env.sh exec`：

```bash
# 1. 代码格式化与严格 Clippy 检查
./scripts/docker-env.sh exec --offline cargo fmt --all -- --check
./scripts/docker-env.sh exec --offline cargo clippy --offline --workspace --all-targets -- -D warnings

# 2. 验证 taichu-config 在关闭 std（纯 #![no_std] + alloc）下可编译
./scripts/docker-env.sh exec --offline cargo check --offline --manifest-path vmm/crates/taichu-config/Cargo.toml --no-default-features

# 3. 验证 taichu-core 交叉编译到 aarch64-unknown-none-softfloat
./scripts/docker-env.sh exec --offline cargo check --offline -p taichu-core --target aarch64-unknown-none-softfloat

# 4. 在容器内编译 taichu-kernel Release ELF 并提取 taichu.bin
./scripts/docker-env.sh exec --offline ./scripts/build/build_kernel.sh
```

---

## 第 3 章 QEMU ARM64 EL2 实机仿真验证（Docker 统一运行）

### 3.1 启动脚本与环境变量

直接通过 `./scripts/docker-env.sh qemu` 在离线容器内编译 `taichu-kernel` 并启动 QEMU EL2 验证（底层调用 [scripts/run_qemu.sh](../scripts/run_qemu.sh)）：

```bash
# 在 --network none 容器中编译 taichu-kernel 并启动 QEMU 验证
./scripts/docker-env.sh qemu

# 自定义超时时间（默认 15 秒）
./scripts/docker-env.sh exec --offline env TAICHU_QEMU_TIMEOUT=30 ./scripts/run_qemu.sh --build
```

脚本实际执行的 QEMU 机器参数为：
- `-machine virt,gic-version=3,virtualization=true`
- `-cpu cortex-a53 -smp 4 -m 512M -nographic -serial mon:stdio`
- `-kernel out/cargo/aarch64-unknown-none-softfloat/release/taichu-kernel`

### 3.2 预期串口输出与阶段解析

运行成功后，串口日志会输出至标准输出并保存于 `out/logs/taichu_qemu_boot.log`（可通过环境变量 `TAICHU_QEMU_LOG` 自定义路径），脚本自动校验全部关键标记并退出码 `0`：

1. **EL2 启动与硬件确认**：打印 `CurrentEL=EL2`、`DTB_PA=0x0000000040000000` 及 `CNTFRQ`。
2. **`.h1cfg` CRC32 校验与静态验证**：`taichu-kernel` 在编译期（`build.rs`）生成并嵌入 `$OUT_DIR/boot.h1cfg`，启动时以零 `serde` `#![no_std]` 解码器校验，输出 `.h1cfg verified: magic="H1CF" v1 flags=0x0002 len=... crc32=0x... | validate: valid=true errors=0 warnings=0`。
3. **EL2 Stage-1 MMU 与 GICv3/向量表初始化**：输出 `Stage-1 MMU enabled (4KiB granule, ..., WXN=1)`、`GICv3 Distributor/Redistributor/ICC initialized` 与 `VBAR_EL2 installed at ...`。
4. **Stage-2 VM 分区与 EL1 访客执行**：创建 2 个 VM 分区并启动 `dom0-linux`（`VMID=1`），EL1 访客依次完成：
   - `[EL1-GUEST] Stage-2 MMIO -> vPL011 UART OK`（验证 Stage-2 Data Abort 陷入模拟）
   - `[EL1-GUEST] CNTVCT_EL0 + Vpci(0x1AF4:0x1110) + HVC(GET_VERSION/PUTCHAR/IVSHMEM) OK`（验证虚拟计时器、IVSHMEM vPCI 设备配置空间读取及 SMCCC Hypercall）
5. **关机遥测汇总**：输出 `[TAICHU-EL2] VM Shutdown Telemetry Summary`（含 `Traps` 计数、`ivshmem_doorbells`、`frames_used`、堆分配统计与 `TelemetryRing` 记录数）以及 `[TAICHU-EL2] System shutdown complete`。

非交互验证需要 GNU `timeout`。脚本同时检查启动标记、遥测、关机和 QEMU 退出状态。超时或外部终止均会失败，即使日志已经打印关机行。更新源码后请用 `--build` 重新编译，旧版单系统镜像可能在打印关机行后继续等待。单系统和双系统的超时分别由 `TAICHU_QEMU_TIMEOUT`（默认 15 秒）与 `TAICHU_QEMU_DUAL_TIMEOUT`（默认 60 秒）控制。

### 3.3 验证内存权限、页表位宽与设备边界

启动主核在使用控制台锁前建立 EL2 恒等映射，各个次核复用同一张根表。`.text` 含启动入口和异常向量，权限为 RX。`.rodata` 和启动配置只读且不可执行。其余已映射 RAM 可读写且不可执行，外设寄存器使用 Device 属性并禁止执行。串口的 `WXN=1` 表示 EL2 已回读确认写权限隐含禁止执行。

默认 512 MiB QEMU 验证镜像在 `0x50000000` 和 `0x58000000` 分别安排 128 MiB 和 96 MiB 私有 RAM，2 MiB 共享区位于 `0x5e000000`。通用 `qemu-virt` 导出预设仍使用自己的内存布局。每个 Guest 按自己实际映射的最高 IPA 选择页表，最大地址低于 `2^39` 时使用 39 位，达到该边界时使用 48 位。超出 CPU 支持范围会在进入 Guest 前报错。

在具备 Python 3、Rust 裸机目标、AArch64 binutils 和 QEMU 的构建环境中，从仓库根目录运行以下回归测试。测试使用临时目录和内置 EL1 程序，无需 Linux 镜像。

```bash
python3 scripts/qemu/test_el2_mmu.py
cargo test --offline --locked -p taichu-arch mmu::tests
cargo test --offline --locked -p taichu-config --test boot_policy
```

第一项通过 QMP 读取物理内存，按 ELF 段边界检查所有 EL2 叶子描述符。它还会编译带 `qemu-ipa48` 特性的验证镜像，用 `-cpu max` 从 IPA `0x8050080000` 运行位于 PA `0x50080000` 的程序，并检查 Cortex-A53 在进入同一 Guest 前拒绝 48 位页表。该测试镜像在安装 Stage-2 后、进入 EL1 前用 `AT S12E1R` 检查大页拆分、取消映射、重新绑定和恢复。后两项覆盖页表回收顺序、部分失败、低内存拆块及物理资源准入。

下面的命令在 SDK 中编译双系统内核，运行三次独立的 EL1 中断测试，无需外部 Guest 镜像。

1. 让定时器先到期，再启用虚拟 GIC 的 PPI 27，验证取消定时器、两次本核启用和一次跨核启用，覆盖 Linux 热插拔上线时可能发生的先后顺序。
2. 让槽位 2 在定时器中断延迟投递期间退出，通过 QMP 读回物理 GIC 的使能位，确认卸载后已恢复该中断。
3. 两个 VM 通过 IVSHMEM 往返通知 16 轮。VM0 写入 MMIO 门铃，VM1 调用 `IVSHMEM_NOTIFY` 回复。双方核对中断号和向量并写 1 清除状态。探针还检查待机恢复、解除向量屏蔽、目标 vCPU 上线前已有挂起中断，以及其他 vCPU 重新启用 SPI 这四种投递顺序。

```bash
./scripts/docker-env.sh exec --offline python3 -B scripts/qemu/test_timer_ppi.py --build
```

双系统镜像准备好后，可在具备上述工具的环境中运行以下检查。

```bash
./scripts/qemu/run_qemu_dual.sh --build
python3 scripts/qemu/test_guest_lifecycle.py --cycles 24 --hotplug-cycles 8
```

第一条命令验证 Linux 和 FreeRTOS 并行启动。脚本检查前三次 FreeRTOS 心跳中的 tick 和队列计数是否递增，这只能证明启动初期取得进展。第二条命令另起一个 QEMU 实例，先让 Linux CPU 1 和 CPU 0 分别下线再上线，每核重复 8 次并从 sysfs 核对在线 CPU。此项需要支持 CPU 热插拔的 Linux 镜像，默认 `--hotplug-cycles 0` 跳过该项。随后轮换槽位 3 和 2，每个槽位各执行 24 轮，覆盖串口卸载、Guest 主动关机和连续发送启动与卸载命令。每次退出都检查槽位为空，最后由 Linux 关机。

源码版 Linux 使用 `vmm/guests/linux/taichu_virt.config` 的 `CONFIG_HOTPLUG_CPU=y`。旧缓存中没有 `cpu*/online` 时，先执行 `./scripts/docker-env.sh qemu-dual-src --rebuild` 重建，再用 `TAICHU_GUEST_IMG_DIR="$PWD/out/guest-images-src" python3 scripts/qemu/test_guest_lifecycle.py --cycles 24 --hotplug-cycles 8` 验证源码版镜像。

串口出现 `DMA assignment disabled` 表示内核拒绝分配 DMA 设备。目前没有建立 SMMU/IOMMU 硬件隔离域，CPU Stage-2 无法限制已有 DMA 主设备。板级配置里的 SMMU 节点和 Stream ID 只描述硬件。RK3588 验收与模型镜像仅允许指定 RTOS 使用 CAN1 的 PIO 页面和中断。详见[内存与设备边界](COMMERCIAL_ARCHITECTURE.md#33-dma-and-device-assignment)。

---

## 第 4 章 太初 Studio Web UI 使用指南

### 4.1 启动 HTTP 服务器

工作空间内的 [scripts/start_studio.sh](../scripts/start_studio.sh) 使用 Python 3、OpenSSL 及 curl 或 wget，按版本号选择最新正式发布的 `studio-vX.Y.Z`。草稿、预发布版和 VMM 版本均跳过。脚本先用仓库公钥验证 `studio-update.json` 中的签名，再核对版本、架构和程序 SHA-256。仓库内的签名清单允许已有的 0.1.0 缓存离线启动。

有可用缓存时，启动脚本每 24 小时最多检查一次更新。断网、下载失败或验签失败时保留可用版本。自动升级后保留上一版。停止 Studio，执行 `./scripts/rollback_studio.sh`，再用原命令启动。回退后会跳过被退回的版本，直到发布更高版本。

若已安装 `out/bin/taichu-studio`，优先运行该版本。`TAICHU_STUDIO_BIN` 指定的程序优先级最高。服务在 Linux 或 WSL 宿主机上运行，使用当前用户的串口和网络权限。切换目标板卡无需重启。工作台通过 SDK 容器编译设备树和内核、执行测试及运行 QEMU。

```bash
./scripts/start_studio.sh
# 默认仅向本机发布 8080 端口，可改用其他端口
PORT=9090 ./scripts/start_studio.sh
```

如需在启动时加载工作空间内的配置文件，可运行以下命令。

```bash
./scripts/start_studio.sh --config ./out/config/my-config.json
```

`taichu-studio serve` 命令行选项：

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | HTTP 监听 IP 或主机名 |
| `--port <PORT>` | `8080` | TCP 监听端口 |
| `--ui-dir <DIR>` | 内嵌 Web UI | 静态 Web UI 目录路径 |
| `--config <FILE>` | `qemu-virt` 默认预设 | 可选初始加载的 `HyperSystemConfig` JSON 文件 |

启动后在浏览器访问 `http://127.0.0.1:8080/`。Web UI 默认采用简体中文界面（`lang="zh-CN"`），顶部持久化命令栏支持 **中 / EN 实时语言切换**、打开 **行业场景向导**、切换目标板卡预设（`Target:` 下拉框）、查看全局冲突状态徽章以及点击 **保存并校验** 同步提交。

### 4.2 四大核心工程视图

1. **`1. 系统拓扑 (System Topology)`**
   - 顶部内置 **AI 快捷配置栏**（接入 `POST /api/config/quick-intent`，支持输入中文/英文意图一键生成场景、新增实时/Linux 域或修复冲突）及 **行业场景向导** 入口（4 大商用场景一键应用）。
   - 左侧展示当前目标板卡硬件规格与 5 套内置板卡预设切换卡片；主画布展示 4 核物理 CPU 亲和性矩阵、分段式物理内存地址空间条与 IVSHMEM 共享内存通道列表。
2. **`2. 虚拟机与 ACL (VM Partitions & ACL)`**
   - 左侧分区列表支持选择、新增与删除 VM（`Service` / `Kernel` / `User`、`real_time`、`one_to_one_map`、`priority 0..=254`、`sched_policy`）。
   - 支持配置 vCPU 数量与物理核亲和性勾选、`os_images`（Kernel/DTB/Ramdisk PA 与 IPA 及 `bootargs`）、PA-to-IPA 内存段映射表、直通设备 MMIO/IRQ、VirtIO 设备及 **CRU/PMUCRU 寄存器位掩码 ACL**（`reg_addr`、`write_mask`、`set_only_mask`、`clear_only_mask`、`cache_value`）。
   - 在 **虚拟机配置 → 内存** 中，展开内存段可输入 `256MB`、`256 MiB`、十进制字节值或 `0x10000000`。容量立即显示十六进制和字节数，起始地址下方显示换算后的单位。Studio 将 `KB`、`MB`、`GB` 按 1024 进制换算，`256MB` 保存为 `268435456` 字节。内存映射、IVSHMEM 和 MMIO 的地址与大小须按 4 KiB 对齐。
3. **`3. 配置校验与导出 (Config validation & export)`**
   - 左侧实时展示 `validate_config` 输出的 `ERROR` / `WARNING` 诊断条目（含错误码、JSON 路径及修复建议），提供 **一键自动修复冲突** 按钮（调用 `POST /api/config/autofix`），并配备 **原生 JSON 配置导入 / 导出** 拖拽区（支持导入并校验本地 `taichu-config.json` via `PUT /api/config`）。
   - 右侧提供语法高亮预览（DTS、`.h1cfg` 十六进制、原生 JSON、QEMU 脚本）与导出/下载卡片：系统与各 VM `.dts`、经 `dtc` 编译的 `.dtb`、CRC32 保护的紧凑二进制 `.h1cfg`（`flags=0x0002`）、原生配置 JSON (`taichu-config.json`)、`run_qemu.sh` 以及 **下载配置包**（`GET /api/export/bundle`）。
4. **`4. 构建与交付 (Build & delivery)` — Docker 统一 & Zero-CLI 运维中心**
   - 客户无需在终端输入任何命令行，也无需在宿主机安装 Rust 工具链，即可在浏览器内闭环完成全部 Docker 化研发、验证与离线交付全流程：
     * **构建环境体检**：显示当前 SDK 容器及 Docker / Podman 的实际连接状态。SDK 容器内可直接编译、测试、运行 QEMU 和生成源码包、便携包。镜像管理及包含镜像的全量打包需要可用的容器引擎，默认在宿主机通过 `docker-env.sh` 执行。
     * **统一 Docker 构建引擎**：所有编译、测试与 QEMU 验证固定运行在 **Ubuntu 24.04 Docker (`--network none`)** 离线容器中。
     * **验证与内核编译**：QEMU virt 板卡可选择内嵌 Guest、预制双系统或源码双系统。当前无 EL2 BSP 的实体板卡可校验和导出配置，工作区测试及基准仍可运行。
     * **SDK 镜像管理**：支持构建、导出和导入 SDK 镜像。可选 USTC 镜像源及 `--network=host`。
     * **离线打包**：生成 VMM 运行评估包、Studio 单文件或开发者离线源码包。
     * **实时流式控制台与 `out/dist/` 产物下载中心**：实时流式输出任务日志并支持 **Cancel（一键取消任务）**，同时在 `out/dist/` Artifact Download Center 中直接列出、查看 SHA256/体积并下载所有构建与离线交付产物。

---

## 第 5 章 太初 Studio CLI 命令行指南

通过 `taichu-studio cli <SUBCOMMAND>` 可在 CI/CD 流水线或无头环境中执行全部配置管理、场景生成、自动修复、校验与构建产物生成操作（共 **9 个子命令**）。

### 5.1 子命令全览

| 子命令 | 参数 | 返回码 | 功能描述 |
| --- | --- | --- | --- |
| `init` | `-b, --board <ID>`（默认 `qemu-virt`）<br>`-o, --output <JSON>` | `0` / `1` | 从内置板卡预设初始化标准 `HyperSystemConfig` JSON 文件 |
| `scenario` | `-s, --scenario <ID>`<br>`[-b, --board <ID>]`<br>`-o, --output <JSON>` | `0` / `1` | 基于 4 大商业行业场景生成零冲突 `HyperSystemConfig` JSON（未指定 `-b` 时采用场景推荐板卡） |
| `auto-fix` | `-i, --input <JSON>`<br>`-o, --output <JSON>` | `0` / `1` | 自动修复 4KB 对齐、PA/MMIO/IPA 重叠、CPU 独占核、IRQ、IVSHMEM/BDF 与 ACL 冲突 |
| `validate` | `-i, --input <JSON>` | `0`（无 Error）<br>`1`（存在 Error） | 执行全量静态安全与资源冲突检查并输出诊断详情 |
| `export-dts` | `-i, --input <JSON>`<br>`-o, --output <DIR>` | `0` / `1` | 在目标目录生成 `system.dts` 及每个 VM 对应的 `<vm_name>.dts` |
| `export-dtb` | `-i, --input <JSON>`<br>`-o, --output <DTB>` | `0` / `1` | 生成系统 DTS 并调用 `dtc` 编译为二进制 `.dtb` 文件 |
| `export-bin` | `-i, --input <JSON>`<br>`-o, --output <H1CFG>` | `0` / `1` | 编码生成带 `H1CF` 魔数与 IEEE CRC32 校验头的紧凑二进制 `.h1cfg`（`0x0002`）文件 |
| `export-qemu` | `-i, --input <JSON>`<br>`-o, --output <SH_FILE>` | `0` / `1` | 导出带可执行权限（`0755`）的 QEMU ARM64 启动脚本 |
| `bundle` | `-i, --input <JSON>`<br>`-o, --output <DIR>` | `0` / `1` | 一键打包全套交付目录（`config.json`、`taichu.h1cfg`、`system.dts`+VM `.dts`、`system.dtb`、`run_qemu.sh`、`DEPLOYMENT_MANIFEST.json`） |

### 5.2 实战演练：基于行业场景生成、修复与打包全套交付物

在仓库根目录运行以下命令。`docker-env.sh cli` 使用宿主机的 Studio 二进制，生成的配置和部署文件保存在宿主机的 `out/config/` 下。工作区启动脚本调用 SDK 中的 `dtc`，直接执行独立程序则使用宿主机的 `dtc`。编译器不可用时，`bundle` 仍输出 DTS，请检查 `DEPLOYMENT_MANIFEST.json` 的 `dtb_included` 和 `dtb_error`。

```bash
mkdir -p out/config
# 步骤 1：应用「智能汽车 · 舱驾一体域控」场景到 QEMU ARM64 virt
./scripts/docker-env.sh cli scenario -s auto-cockpit-adas -b qemu-virt -o out/config/cockpit.json

# 步骤 2：执行静态安全校验（确认无 Error）
./scripts/docker-env.sh cli validate -i out/config/cockpit.json

# 步骤 3：若手工编辑 JSON 引入了重叠/对齐冲突，一键自动修复
./scripts/docker-env.sh cli auto-fix -i out/config/cockpit.json -o out/config/cockpit_fixed.json

# 步骤 4：单独导出紧凑二进制 .h1cfg 与编译 .dtb，并用 dtc 反编译验证
./scripts/docker-env.sh cli export-bin -i out/config/cockpit_fixed.json -o out/config/cockpit.h1cfg
./scripts/docker-env.sh cli export-dtb -i out/config/cockpit_fixed.json -o out/config/cockpit.dtb
./scripts/docker-env.sh exec --offline dtc -I dtb -O dts out/config/cockpit.dtb | head -n 30

# 步骤 5：一键生成完整交付目录（含 JSON、.h1cfg、DTS/DTB、run_qemu.sh 与清单）
./scripts/docker-env.sh cli bundle -i out/config/cockpit_fixed.json -o out/config/cockpit_bundle
```

---

## 第 6 章 REST API 参考

`taichu-studio serve` 通过内置多工作线程 Keep-Alive HTTP/1.1 服务器（`std::net::TcpListener`）提供以下 **27 个 REST 接口**（含原有 20 个配置/导出接口 + 新增 7 组 `/api/ops/*` Zero-CLI 构建与运维接口），所有响应默认启用 CORS（`Access-Control-Allow-Origin: *`），请求体上限 `16 MiB`。

### 6.1 端点一览表

| 分类 | 方法 | 路径 | 请求体 | 响应内容（HTTP 200） |
| --- | --- | --- | --- | --- |
| **状态与预设** | `GET` | `/api/health` | 无 | `{ status, version, dtc_available, qemu_available }` |
| | `GET` | `/api/boards` | 无 | `BoardPresetInfo[]`（5 个内置板卡元数据） |
| | `GET` | `/api/scenarios` | 无 | `ScenarioInfo[]`（4 个商业行业场景元数据） |
| **配置与智能操作** | `GET` | `/api/config` | 无 | `{ config: HyperSystemConfig, validation: ValidationReport }` |
| | `PUT` | `/api/config` | `HyperSystemConfig` JSON | `{ config, validation }`（导入/替换当前配置并校验） |
| | `POST` | `/api/config/preset/:board_id` | 无 | `{ config, validation }`（加载指定板卡预设） |
| | `POST` | `/api/config/scenario/:scenario_id` | 可选 `{ "board_id": "..." }` | `{ config, validation }`（应用行业场景到指定或默认板卡） |
| | `POST` | `/api/config/validate` | `HyperSystemConfig` JSON | `ValidationReport`（无状态校验，不修改当前活动配置） |
| | `POST` | `/api/config/autofix` | 无 | `{ config, validation, fix_report: AutoFixReport }`（一键修复冲突） |
| | `POST` | `/api/config/quick-intent` | `{ "intent": "..." }` | `{ action_summary, config, validation }`（中英文自然语言快速配置） |
| **VM 管理** | `POST` | `/api/vms` | `VmConfig` JSON | `{ config, validation }`（按 `vm.id` 新增或更新 VM） |
| | `PUT` | `/api/vms/:id` | `VmConfig` JSON | `{ config, validation }`（按路径中的数字 ID 或 VM 名称更新） |
| | `DELETE` | `/api/vms/:id` | 无 | `{ config, validation }`（按 ID 或名称删除 VM） |
| **IVSHMEM** | `POST` | `/api/ivshmem` | `IvshmemChannelConfig` JSON | `{ config, validation }`（按 `channel.name` 新增或更新通道） |
| | `DELETE` | `/api/ivshmem/:name` | 无 | `{ config, validation }`（按名称删除共享内存通道） |
| **产物导出** | `GET` | `/api/export/dts` | 无 | `{ filename: "system.dts", content, vm_dts: [{ name, filename, content }] }` |
| | `GET` | `/api/export/dtb` | 无 | `{ filename, size_bytes, sha256, base64 }` |
| | `GET` | `/api/export/bin` | 无 | `{ filename, size_bytes, crc32, magic, version, flags, format, base64, hex_preview }`（`flags=2`, `format="compact_bin"`） |
| | `GET` | `/api/export/qemu` | 无 | `{ filename, content }`（QEMU 启动脚本） |
| | `GET` | `/api/export/bundle` | 无 | `{ manifest: BundleManifest, files: BundleFile[] }`（全套部署打包） |
| **Zero-CLI 构建与运维 (`/api/ops/*`)** | `GET` | `/api/ops/env`（支持 `?refresh=1`） | 无 | Docker / Podman 引擎、Daemon、`taichu-sdk:latest` 镜像 3 项就绪度探测报告（固定 `recommended_mode = "docker"`）；传入 `?refresh=1` 强制重新探测 |
| | `GET` | `/api/ops/actions` | 无 | 运维动作目录与可用状态（测试、基准、内核构建、QEMU EL2、镜像管理和离线打包） |
| | `POST` | `/api/ops/jobs` | `{ "action": "...", "mode"?: "docker", "use_cn_mirrors"?: bool, "network_host"?: bool, "archive_name"?: string }` | 在 Docker 离线模式下异步提交后台任务并返回任务元数据（传 `"native"` 或 `env_setup_target` 返回 `400 Bad Request`） |
| | `GET` | `/api/ops/jobs` | 无 | 返回全部近期任务摘要列表 |
| | `GET` | `/api/ops/jobs/:id`（支持 `?since_line=N`） | 无 | 返回指定任务实时状态、流式日志行（`?since_line=N` 增量拉取）及结构化解析摘要（如 `qemu_summary`） |
| | `POST` | `/api/ops/jobs/:id/cancel` | 无 | 请求终止正在执行的后台任务并返回最新状态 |
| | `GET` | `/api/ops/artifacts` / `/api/ops/artifacts/:filename` | 无 | 列出 `out/dist/` 离线交付与镜像产物清单；指定 `:filename` 时直接流式下载文件 |

常见错误状态码：`400 Bad Request`（非法 JSON 或参数）、`404 Not Found`（未知预设/场景/VM/通道/任务/产物）、`500 Internal Server Error`（`dtc` 执行失败等）。

### 6.2 `curl` 调用示例

```bash
BASE="http://127.0.0.1:8080"

# 1. 健康检查、板卡预设与行业场景列表
curl -s "$BASE/api/health" | jq .
curl -s "$BASE/api/boards" | jq '.[].id'
curl -s "$BASE/api/scenarios" | jq '.[].id'

# 2. 应用「智能汽车·舱驾一体」场景到 QEMU virt 并查看校验结果
curl -s -X POST "$BASE/api/config/scenario/auto-cockpit-adas" \
  -H 'Content-Type: application/json' -d '{"board_id":"qemu-virt"}' | jq '.validation'

# 3. 自然语言快速配置与一键自动修复
curl -s -X POST "$BASE/api/config/quick-intent" \
  -H 'Content-Type: application/json' -d '{"intent":"新增实时控制域"}' | jq '.action_summary'
curl -s -X POST "$BASE/api/config/autofix" | jq '.fix_report'

# 4. 导出紧凑二进制 .h1cfg 与全套部署清单
curl -s "$BASE/api/export/bin" | jq '{filename, size_bytes, magic, version, flags, format, crc32}'
curl -s "$BASE/api/export/bundle" | jq '.manifest'

# 5. Zero-CLI 运维中心：环境探测、触发 QEMU EL2 验证、轮询状态、增量日志与产物清单
curl -s "$BASE/api/ops/env?refresh=1" | jq .
curl -s "$BASE/api/ops/actions" | jq .
JOB_ID=$(curl -s -X POST "$BASE/api/ops/jobs" \
  -H 'Content-Type: application/json' \
  -d '{"action":"run_qemu","mode":"docker"}' | jq -r '.id')
curl -s "$BASE/api/ops/jobs/$JOB_ID?since_line=0" | jq '{status, qemu_summary}'
curl -s "$BASE/api/ops/artifacts" | jq .
```

---

## 第 7 章 MCP Server 集成指南

`taichu-studio mcp [--config <JSON>]` 通过标准输入输出（`stdin`/`stdout`，诊断日志仅写 `stderr`）实现了 **Model Context Protocol (MCP)**，协议版本为 `2024-11-05`（JSON-RPC 2.0，同时兼容**换行分隔 JSON** 与 **`Content-Length` 帧头**两种传输格式）。

### 7.1 客户端配置示例

在支持 stdio MCP 的 IDE / Agent 客户端配置中添加：

```json
{
  "mcpServers": {
    "taichu-studio": {
      "command": "/path/to/taichu-studio",
      "args": ["mcp"],
      "env": {}
    }
  }
}
```

> 将 `command` 替换为单文件可执行程序的绝对路径，例如工作区内的 `out/bin/taichu-studio`。

### 7.2 全部 15 个 MCP 工具与参数 Schema

| 工具名 (`name`) | 功能说明 | `inputSchema` 参数与必填项 |
| --- | --- | --- |
| `list_boards` | 列出所有 5 个内置板卡预设及 SoC/CPU/RAM/GIC 元数据 | `{}`（无参数） |
| `list_scenarios` | 列出 4 个内置商业行业场景及推荐板卡元数据 | `{}`（无参数） |
| `load_board_preset` | 加载指定板卡预设为当前活动配置 | `board_id`: `string`（**必填**，如 `"qemu-virt"`） |
| `apply_scenario` | 将指定行业场景应用到目标或默认板卡预设 | `scenario_id`: `"auto-cockpit-adas" \| "industrial-plc-vision" \| "rail-energy-safety" \| "edge-dual-linux"`（**必填**）；`board_id`: `string`（可选） |
| `auto_fix_config` | 一键自动修复对齐、PA/IPA/MMIO/CPU/IRQ/IVSHMEM/BDF/ACL 冲突 | `config`: `object`（可选，省略时原地修复当前活动配置） |
| `get_config` | 返回当前 `HyperSystemConfig` 与 `ValidationReport` | `{}`（无参数） |
| `upsert_vm` | 按 `vm.id` 新增或更新虚拟机分区 | `vm`: `object`（**必填**，`VmConfig` 对象） |
| `delete_vm` | 按数字 ID 或名称删除虚拟机分区 | `id_or_name`: `string \| integer`（**必填**） |
| `upsert_ivshmem` | 按 `channel.name` 新增或更新 IVSHMEM 通道 | `channel`: `object`（**必填**，`IvshmemChannelConfig` 对象） |
| `validate_config` | 校验传入配置或当前活动配置（不修改活动状态） | `config`: `object`（可选，`HyperSystemConfig`） |
| `export_artifacts` | 导出指定格式或全部工程产物 | `format`: `"dts" \| "dtb" \| "bin" \| "qemu" \| "all"`（**必填**） |
| `check_environment` | 探测 Docker/Podman 引擎、Daemon、Ubuntu 24.04 SDK 镜像 3 项就绪状态 | `refresh`: `boolean`（可选，为 `true` 时强制刷新探针缓存） |
| `run_studio_task` | 在工作台后台通过 Docker 触发构建、测试、QEMU EL2 验证、镜像操作或离线交付打包任务 | `action`: `string`（**必填**）；扁平可选字段：`mode?: "docker"`、`use_cn_mirrors?: boolean`、`network_host?: boolean`、`archive_name?: string`、`wait?: boolean` |
| `get_task_status` | 查询指定运维任务 ID 的运行状态、日志输出与结构化结果摘要 | `job_id`: `string`（**必填**）；`tail_lines`: `integer`（可选，返回末尾 N 行日志） |
| `list_delivery_artifacts` | 列出 `out/dist/` 目录下所有已生成的离线交付包与镜像归档及其校验元数据 | `{}`（无参数） |

### 7.3 管道冒烟测试示例

```bash
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"apply_scenario","arguments":{"scenario_id":"auto-cockpit-adas","board_id":"qemu-virt"}}}' \
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"export_artifacts","arguments":{"format":"bin"}}}' \
| ./taichu-studio mcp
```

---

## 第 8 章 板卡预设、`.h1cfg` 二进制格式、冲突诊断码与新板卡移植

### 8.1 已实测板卡预设 (`vmm/crates/taichu-config/src/presets.rs`)

| 预设 ID (`id`) | 别名 | SoC `compatible` | CPU 架构 | GIC 版本 | 串口 UART | 典型特性 |
| --- | --- | --- | --- | --- | --- | --- |
| `qemu-virt` | `qemu` | `linux,dummy-virt` | 4× Cortex-A53 | `GicVersion::V3` | PL011 @ `0x0900_0000` (IRQ 33) | SMMUv3 (`0x0905_0000`)、2 VM (`dom0-linux` + `rtos-vm1`)、`ivshmem-ipc0` |
| `atk-dlrk3588` | `rk3588`, `dlrk3588` | `rockchip,rk3588` | 4× Cortex-A55 + 4× Cortex-A76 | GICv3 | DW-8250 @ `0xfeb5_0000` (1.5 Mbaud) | 正点原子实板 RAM 启动 Linux + FreeRTOS |

上述两个板卡 ID 对应通用编辑模板。核对内核内嵌配置时，使用 `preset_by_id` 或配套 Studio 的 `cli init -b` 选择下表的启动预设。预设包含对应的虚拟寄存器访问规则，生成的配置保留原板卡 ID。

| 启动预设 | 板卡 ID | `scripts/build/build_kernel.sh` 参数 | `boot.h1cfg` 所在目录 |
| --- | --- | --- | --- |
| `qemu-smoke` | `qemu-virt` | 无 | `out/cargo/aarch64-unknown-none-softfloat/release/` |
| `qemu-dual` | `qemu-virt` | `--dual-os` | `out/kernel-dual/aarch64-unknown-none-softfloat/release/` |
| `rk3588-dual` | `atk-dlrk3588` | `--rk3588 --dual-os` | `out/kernel-rk3588-dual/aarch64-unknown-none-softfloat/release/` |

### 8.2 `.h1cfg` 紧凑二进制容器格式 (`vmm/crates/taichu-config/src/codec.rs`)

`.h1cfg` 采用纯原生 **16 字节小端（Little-Endian）头部 + 紧凑小端二进制负载**（无 JSON、无 `serde`），可在 `#![no_std]`（仅需 `alloc` 与 `crc32fast`）环境下完成零外部依赖解析与完整性校验：

| 字节偏移 | 长度 | 字段名 | 说明 |
| --- | --- | --- | --- |
| `0..4` | 4 B | `magic` | 固定魔数 `b"H1CF"`（`0x48 0x31 0x43 0x46`） |
| `4..6` | 2 B | `version` | 容器版本号 `u16`（当前 `H1CFG_VERSION = 1`） |
| `6..8` | 2 B | `flags` | 负载格式标志 `u16`（仅支持 `H1CFG_FLAG_COMPACT_BIN = 0x0002`） |
| `8..12` | 4 B | `payload_len` | 紧随其后的紧凑二进制负载字节长度 `u32` |
| `12..16` | 4 B | `crc32` | IEEE CRC32 校验码 `u32`（计算范围为头部前 12 字节 `bytes[0..12]` 拼接 `payload`） |
| `16..16+payload_len` | N B | `payload` | ULEB128 变长整数 + 定长小端二进制编码的 `HyperSystemConfig` |

若魔数不匹配、版本不支持、`flags != 0x0002`、文件截断或 CRC32 不一致，`HyperConfigBlob::decode` 将直接返回 `ConfigError::InvalidMagic` / `UnsupportedVersion` / `TruncatedBlob` / `CrcMismatch`，阻止 EL2 内核使用损坏配置启动。

### 8.3 静态冲突与安全诊断码 (`vmm/crates/taichu-config/src/validator.rs`)

| 类别 | 诊断码 (`code`) | 级别 | 触发条件与修复建议 |
| --- | --- | --- | --- |
| **内存与对齐** | `MEM_ZERO_SIZE` / `MMIO_ZERO_SIZE` | `Error` | 区域大小为 0；必须为非零且 4 KiB 对齐。 |
| | `MEM_UNALIGNED_4K` / `MMIO_UNALIGNED_4K` | `Error` | `host_pa`、`guest_ipa` 或 `size` 未按 `0x1000`（4096 B）对齐。 |
| | `MEM_PA_OVERFLOW` / `MEM_IPA_OVERFLOW`（及 `MMIO_*`） | `Error` | 起始地址加长度发生 `u64` 溢出。 |
| | `PA_OVERLAP` | `Error` | Hypervisor 保留 RAM、各 VM 物理内存或 IVSHMEM 物理区间发生重叠。 |
| | `IPA_OVERLAP` | `Error` | 同一 VM 内 RAM 与直通 MMIO 的 `guest_ipa` 空间重叠。 |
| | `MEM_OUTSIDE_PLATFORM_RAM` | `Warning` | VM 内存区间落在 `platform.ram_regions` 声明范围之外。 |
| **CPU 与 VM 标识** | `PLAT_NO_CPUS` / `PLAT_MPIDR_LEN_MISMATCH` | `Error` / `Warning` | `cpu_count == 0` 报错；`cpu_mpidrs.len() != cpu_count` 告警。 |
| | `VM_EMPTY_NAME` / `VM_DUPLICATE_NAME` / `VM_DUPLICATE_ID` | `Error` | VM 名称为空或名称/ID 重复。 |
| | `VM_ZERO_VCPUS` / `VM_NO_MEMORY` | `Error` / `Warning` | `vcpu_count == 0` 报错；未配置 RAM 区间告警。 |
| | `VM_IDLE_PRIORITY` | `Warning` | VM 优先级 `>= 255`，与 IDLE 保留优先级 255 冲突。 |
| | `CPU_AFFINITY_COUNT_MISMATCH` | `Error` | `vcpu_affinity.len() != vcpu_count`。 |
| | `CPU_CORE_OUT_OF_RANGE` / `CPU_DUPLICATE_IN_VM` | `Error` | 核号超出 `0..cpu_count` 或同 VM 多个 vCPU 绑定同一物理核。 |
| | `CPU_CORE_CONFLICT` | `Error` | 启用 `exclusive_cpus` 时多个 VM 争用同一物理核心。 |
| **中断与 GIC** | `GIC_MISSING_GICD` / `GICV3_MISSING_GICR` / `GIC_MAX_IRQ_OUT_OF_RANGE` | `Error` | 缺少 GICD/GICR（GICv3/v4）基址或 `max_spi_irq > 1019`。 |
| | `UART_ZERO_BASE` | `Warning` | 平台 UART 基址为 `0x0`。 |
| | `IRQ_OUT_OF_RANGE` | `Error` | 直通中断不在有效物理 SPI 范围 `[32..=max_spi_irq]` 内。 |
| | `IRQ_CONFLICT` | `Error` | 同一物理 SPI 被多个 VM 或平台串口/SMMU 重复占用。 |
| | `VIRTUAL_IRQ_OUT_OF_RANGE` | `Error` | VirtIO 或 IVSHMEM 门铃使用了平台范围外的 SPI。还需确认目标内核的虚拟 GIC 容量。 |
| | `VIRTUAL_IRQ_CONFLICT` | `Error` | 同一 VM 中，门铃、VirtIO、虚拟串口或直映中断占用相同的虚拟 IRQ。不同 VM 可以复用虚拟 IRQ 号。 |
| **MMIO 与 ACL** | `MMIO_OVERLAP` | `Error` | 同一物理设备 MMIO 区域被分配给多个直通设备/VM。 |
| | `ACL_ZERO_REG_ADDR` / `ACL_UNALIGNED_REG_ADDR` | `Error` | `SysRegAcl.reg_addr` 为 0 或未按 4 字节对齐。 |
| | `ACL_CONFLICTING_HL_MASKS` | `Error` | `set_only_mask`（`h_mask`）与 `clear_only_mask`（`l_mask`）存在重叠比特。 |
| | `ACL_MASK_OUTSIDE_WRITE_MASK` | `Error` | `set_only_mask \| clear_only_mask` 中存在未被 `write_mask` 允许的比特。 |
| | `ACL_NOOP_ENTRY` | `Warning` | `write_mask`/`set_only_mask`/`clear_only_mask`/`cache_value` 全为 0。 |
| **PCI / IVSHMEM** | `BDF_INVALID` / `BDF_COLLISION` | `Error` | PCI BDF 格式非 `BB:DD.F` 或同 VM 内虚拟 BDF 冲突。 |
| | `PCI_PHYS_BDF_CONFLICT` | `Error` | 物理 PCI 地址重复。即使指定了不同的 `vbdf`，物理设备仍只能分配一次。修复后应对照板卡设备清单核实地址。 |
| | `IVSHMEM_BDF_OUT_OF_RANGE` | `Error` | 虚拟 ECAM 必须容纳端点完整的 4 KiB 配置页。请选择该 VM 窗口内的空闲地址。 |
| | `IVSHMEM_EMPTY_NAME` / `IVSHMEM_DUPLICATE_NAME` | `Error` | IVSHMEM 通道名为空或重复。 |
| | `IVSHMEM_UNALIGNED_SIZE` / `IVSHMEM_UNALIGNED_PA` | `Error` | 通道大小为 0 或 `size`/`phys_addr` 未按 4 KiB 对齐。 |
| | `IVSHMEM_FEW_PEERS` | `Warning` | 连接通道的 Peer 少于 2 个。 |
| | `IVSHMEM_UNKNOWN_VM` / `IVSHMEM_INVALID_BDF` / `IVSHMEM_BDF_COLLISION` | `Error` | Peer 引用不存在的 VM、BDF 非法或与同 VM 其他 PCI/IVSHMEM 设备冲突。 |

### 8.4 新板卡移植步骤

1. **收集 SoC 硬件参数**：从目标 SoC TRM 或原厂设备树提取物理核 `MPIDR_EL1`、RAM 地址段、串口类型（`Pl011` / `Dw8250` / `Ns16550`）与时钟/波特率/`reg_shift`、GIC 基址（`GICD`/`GICR`/`GITS` 或 GICv2 `GICC`/`GICH`/`GICV`）及可选 `SMMUv3` 基址与中断。
2. **编写预设（或准备 JSON 配置）**：在 `vmm/crates/taichu-config/src/presets.rs` 新增板卡构造函数并在 `list_board_presets()` / `preset_by_id()` 注册；若存在时钟/电源控制寄存器（例如 SoC 的时钟与复位寄存器），按 4 字节对齐填充 `SysRegAcl`。
3. **预设测试与静态验证**：在 Docker SDK 中运行 `./scripts/docker-env.sh test` 与 `./scripts/docker-env.sh cli validate` 确保新增预设 `valid = true` 且零 `Error`。
4. **生成与上板验证**：通过 `taichu-studio cli bundle`（或 `export-bin` + `export-dtb`）导出 `.h1cfg` 和 `.dtb`，在 `taichu-kernel` 对接对应板级物理基址，并通过 U-Boot `booti` 在 EL2 模式启动验证串口输出与 Stage-2 隔离。

---

## 第 9 章 SMCCC Hypercall ABI 与常见问题 (FAQ)

### 9.1 SMCCC Hypercall ABI (`vmm/crates/taichu-core/src/hypercall.rs`)

太初 在 EL1 访客通过 `HVC #0` 陷入 EL2 时，采用 **ARM SMCCC 厂商自定义 Hypervisor 调用号空间（`0x8600_0000..=0x8600_0005`）**，避免与标准 PSCI（`0x8400_xxxx` / `0xC400_xxxx`）冲突。调用参数通过 `x0..x3` 传入，返回状态码写入 `x0`（`0` 成功、`-1` `NotSupported`、`-2` `InvalidArg`、`-3` `Denied`）。

| 功能号 (`x0`) | 名称 | 输入参数 (`x1..x3`) | 返回值与行为说明 |
| --- | --- | --- | --- |
| `0x8600_0000` | `GET_VERSION` | 无 | `x0 = 0x0001_0000`（ABI v1.0） |
| `0x8600_0001` | `CONSOLE_PUTCHAR` | `x1`: 低 8 位字符字节（`x1 & 0xFF`） | 写入调用方 VM 的虚拟 `Vpl011` 控制台；若未启用 `Vpl011` 返回 `-1` |
| `0x8600_0002` | `IVSHMEM_NOTIFY` | `x1`: `channel_idx`<br>`x2`: `target_peer`<br>`x3`: `vector_id` | 校验 `channel_idx` 归属当前 VM 后触发目标 Peer 门铃并记录遥测事件 |
| `0x8600_0003` | `VM_YIELD` | 无 | 当前 vCPU 主动让出剩余时间片，触发调度器重选 |
| `0x8600_0004` | `VM_SHUTDOWN` | 无 | 请求当前 VM 分区优雅关机并记录 `VmShutdown` 审计事件 |
| `0x8600_0005` | `GET_TELEMETRY` | `x1`: `query_index` | `x1 = (total << 32) \| buffered`；`x2 = 打包(seq, kind, level, vm_id)`；`x3 = addr` |

### 9.2 常见问题 (FAQ)

- **Q1：在 `x86_64` 主机上执行 `./scripts/docker-env.sh test` 会尝试编译裸金属 `taichu-kernel` 吗？**\
  不会。根 [Cargo.toml](../Cargo.toml) 已显式设置 `exclude = ["vmm/crates/taichu-kernel"]`，`./scripts/docker-env.sh test` 负责验证宿主机 Crate 单元/集成测试与 `no_std` 门禁，而裸金属 `taichu-kernel` 的交叉编译与 EL2 实机启动则通过 `./scripts/docker-env.sh qemu` 在同一容器内独立验证。
- **Q2：为什么 `taichu-studio serve` 页面右下角或顶部显示离线演示模式？**
  若直接通过浏览器以 `file://` 协议打开 网页文件，前端无法访问 `/api/health`，会自动切换为离线演示模式；请通过 `./scripts/start_studio.sh` 启动 HTTP 服务并访问 `http://127.0.0.1:8080/`。
- **Q3：运行 `export-dtb` 或点击 Web UI 的 DTB 导出提示失败怎么办？**<br>
  请运行 `./scripts/docker-env.sh exec --offline dtc --version` 检查 SDK 中的设备树编译器，或调用 `GET /api/health` 确认 `"dtc_available": true`。
- **Q4：`run_qemu.sh` 等待超时退出怎么办？**<br>
  默认超时为 `15` 秒，可在负载较高环境中运行 `./scripts/docker-env.sh exec --offline env TAICHU_QEMU_TIMEOUT=30 ./scripts/run_qemu.sh --build`，并检查 `out/logs/taichu_qemu_boot.log`（或 `$TAICHU_QEMU_LOG`）定位具体串口输出阶段。
- **Q5：为什么 `PA_OVERLAP` 或 `CPU_CORE_CONFLICT` 在单核/单内存调试时报错？**<br>
  `taichu-config` 校验器默认执行商用级强隔离规则（包含 `hypervisor_reserved_ram`、各 VM `memory` 与 `ivshmem_channels` 的物理地址互斥，以及 `exclusive_cpus = true` 时的核独占检查）。如需多 VM 分时复用同一物理核心，可将对应 VM 的 `exclusive_cpus` 设为 `false` 并保持 `priority < 255`。
- **Q6：在 WSL2 或 Linux 宿主机执行 `docker build` / `docker run` 时报 `desktop.exe` / `docker-desktop` 凭证错误怎么办？**
  当 WSL2/Linux 宿主机的 `~/.docker/config.json` 中残留 Windows Docker Desktop 遗留的 `"credsStore": "desktop.exe"` 时，Docker CLI 会尝试调用不存在的凭证助手并中断构建。在 **太初 Studio View 4（`4. 构建与交付`）** 中触发 Docker 任务时，Studio 会自动隔离并绕过该无效配置；若您在终端手工执行 `docker` 命令，可先备份并将 `~/.docker/config.json` 中的 `"credsStore": "desktop.exe"` 移除。
