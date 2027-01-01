# 太初 开发者与客户完整产品使用指南 (`PRODUCT_USAGE_GUIDE`)

- **适用版本:** v0.4.0
- **适用对象:** 终端商业客户、系统集成与交付工程师、Guest（Linux / Zephyr / RTOS / 裸金属）应用开发者、嵌入式 BSP 与虚拟机监控器开发者
- **关联文档:** [项目主页](../README.md) · [English README](../README_EN.md) · [详细参考手册 (`USER_GUIDE`)](USER_GUIDE.md) · [商业系统架构](COMMERCIAL_ARCHITECTURE.md) · [实板测量说明](RK3588_MEASUREMENT.md) · [版本能力矩阵](EDITION_MATRIX.md)

---

## 第 1 章 产品定位与 v0.4.0 真实能力就绪度矩阵

**太初** 是面向混合关键性（Mixed-Criticality）场景打造的 **ARMv8-A EL2 Type-1 裸金属虚拟机监控器（`#![no_std]` Rust）** 与 **太初 Studio 工程配置工作台**，用于在同一颗多核 ARM64 SoC 上将硬实时控制域（RTOS / 裸金属）与通用富操作系统域（Linux Dom0 / DomU）进行硬件级隔离。

在正式部署前，请务必对照下表区分 **“开箱即用能力”**、**“需要目标板 BSP 适配的能力”** 与 **“商业授权/认证交付件”**，以便准确规划研发与交付边界：

| 能力维度 | 当前状态 (`v0.4.0`) | 对应组件 / 源码依据 | 客户或开发者如何使用 |
| --- | --- | --- | --- |
| **Studio 配置生成、静态校验与一键修复** | **开箱即用** | `taichu-studio` + `taichu-config` | Web UI（4 大视图）、9 个 CLI 子命令、27 个 REST API、15 个 MCP 工具 |
| **Zero-CLI 构建、QEMU EL2 仿真与离线交付中心（View 4）** | **开箱即用** | `taichu-studio`（`/api/ops/*`） | 浏览器内 1 键环境体检、测试/基准/内核/QEMU 实机验证、Docker 镜像管理、离线打包、实时控制台取消与 `out/dist/` 产物下载 |
| **板卡预设与行业场景** | **已实测目标** | [presets.rs](../vmm/crates/taichu-config/src/presets.rs)、[scenarios.rs](../vmm/crates/taichu-config/src/scenarios.rs) | QEMU virt 与正点原子 ATK-DLRK3588 |
| **部署产物导出（`.h1cfg` / `.dts` / `.dtb` / `run_qemu.sh` / 交付包）** | **开箱即用** | [export_dts.rs](../vmm/crates/taichu-config/src/export_dts.rs)、[codec.rs](../vmm/crates/taichu-config/src/codec.rs) | 通过 `cli bundle` 或 `GET /api/export/bundle` 一键导出 |
| **QEMU ARM64 EL2 全链路闭环验证** | **开箱即用** | [scripts/run_qemu.sh](../scripts/run_qemu.sh)、[vmm/crates/taichu-kernel](../vmm/crates/taichu-kernel/src/main.rs) | 运行 `./scripts/docker-env.sh qemu` 验证 EL2→EL1 隔离与周期遥测 |
| **Rust SDK / 设备模型集成** | **开箱即用** | `taichu-config`（支持 `--no-default-features`）、`taichu-arch`、`taichu-core`、`taichu-dm` | 直接作为 Rust 依赖嵌入定制控制面、Dom0 VirtIO 后端或自有内核 |
| **物理单板实机启动真实 Linux + Zephyr 镜像** | **需按第 5 章做 BSP 适配** | [build.rs](../vmm/crates/taichu-kernel/build.rs)、[main.rs](../vmm/crates/taichu-kernel/src/main.rs)、[guest.rs](../vmm/crates/taichu-kernel/src/guest.rs) | 当前默认嵌入 `qemu_virt_preset()` 与演示用 `_guest_el1_start` 载荷；真机需替换配置路径、硬件基址并用 U-Boot 加载外部 `Image`/RTOS 二进制 |
| **定制 SoC BSP、安全认证证据包（ISO 26262 / IEC 61508 / EN 50128）与 SLA** | **商业/企业版提供** | [EDITION_MATRIX.md](EDITION_MATRIX.md)、[COMMERCIAL_LICENSE.md](../COMMERCIAL_LICENSE.md) | 联系唐先生（[tangzhongp@qq.com](mailto:tangzhongp@qq.com)）或提交商业授权咨询 |

---

## 第 2 章 按角色快速导航

根据您的角色选择最直接的使用路径：

| 您的角色 | 核心诉求 | 推荐起点与主要工具 | 阅读章节 |
| --- | --- | --- | --- |
| **产品评估客户 / 架构师** | 评估产品功能、隔离能力与性能指标，无需命令行快速演示运行 | `./scripts/start_studio.sh`（进入 View 4 `4. 构建与交付` 一键测试/QEMU/打包） | 第 1、3、6 章 |
| **系统集成 / 产线交付工程师** | 为 QEMU virt 或正点原子 ATK-DLRK3588 生成无冲突分区配置、自动修复冲突并集成 CI/CD 导出交付包 | `taichu-studio cli`（`scenario` / `validate` / `auto-fix` / `bundle`）或 REST / MCP | 第 3、7 章 |
| **Guest 应用开发者（Linux / Zephyr / RTOS）** | 在虚拟机内部调用 Hypercall 打印日志、做 IVSHMEM 核间/域间通信、使用 vPL011 / 虚拟定时器与 CRU ACL | SMCCC `0x8600_0000..=0x8600_0005`、vPCI `0x1AF4:0x1110` BAR0 | 第 4 章 |
| **嵌入式底层与 BSP 开发者** | 将导出的 `.h1cfg` 编入 `taichu-kernel`、在真实硬件上用 U-Boot 启动 Linux + RTOS、扩展新 SoC 或集成 `taichu-dm` | `vmm/crates/taichu-kernel`、`vmm/crates/taichu-config/src/presets.rs`、`vmm/crates/taichu-dm` | 第 5、7 章 |

---

## 第 3 章 客户与系统集成工程师使用指南

### 3.1 环境准备（统一 Docker 环境，免装本机 Rust）

所有编译、测试、QEMU EL2 仿真与商业打包工作统一在 **Ubuntu 24.04 LTS Docker / Podman 容器**中离线完成，宿主机只需安装 **Docker 或 Podman**（无需在宿主机安装 Rust、`rustc`、`cargo`、`objcopy` 或 QEMU）：

- **首次启动或构建**会由 `docker-env.sh` 自动构建缺失的镜像。断网环境可先通过 `docker-env.sh load` 导入镜像。
- **仅使用现成发行包（无构建需求）**：
  仅做配置设计、校验和基础导出时，复制匹配 CPU 架构的 Studio 单文件至 Linux，赋予执行权限后直接运行。界面默认监听 `127.0.0.1:8080`。DTB 导出另需 `dtc`。

#### Ubuntu 24.04 LTS 容器镜像与无外网交付选型建议（推荐客户按角色选用）

VMM SDK 提供编译、测试与仿真环境。Studio 宿主机试用程序通过 [GitHub Releases](https://github.com/simonFelix-Ai/taichu-vmm/releases) 分发。

| 客户 / 团队场景 | 推荐交付包 / 命令 | 宿主机前提条件 | 能力范围 |
| --- | --- | --- | --- |
| **评估客户 / 产线配置与导出** | `./scripts/package_offline.sh studio-bundle` 导出当前选中的 `taichu-studio-linux-<架构>` | 同架构 Linux，无需 Rust 或 Docker | 内嵌 Web UI、CLI、MCP、配置校验和导出 |
| **客户验证 VMM 启动** | 在「构建与交付」页顶部选择运行形态，再到「镜像与打包」生成 VMM 运行评估包 | Bash、GNU `timeout`、`qemu-system-aarch64` | 解压后运行 `./run_qemu.sh` 或 `./run_qemu_dual.sh` 验证预编译 VMM 与随包 Guest |
| **研发 / 测试 / 编译内核与 QEMU EL2 仿真（无外网）** | `./scripts/docker-env.sh load` 导入 `taichu-sdk` 离线镜像 | 仅需 Docker 或 Podman（断网 `--network none` 可用） | 完整工作空间测试、微基准、`taichu-kernel` 交叉编译与 QEMU EL2 仿真 |
| **开发者离线重编译** | `./scripts/package_offline.sh source-bundle` | Docker 或 Podman SDK | 导出 VMM 源码和 Cargo vendor 依赖 |

QEMU 评估包使用内核编译时嵌入的配置。物理板卡部署需要目标板 BSP 和对应的客户机镜像。

> **国内 USTC 镜像加速与 WSL2 构建示例**：在线构建 Docker 镜像时，可通过以下参数启用中科大镜像源（WSL2 环境建议追加 `--network=host` 避免虚拟网桥超时）：
> ```bash
> ./scripts/docker-env.sh build --network=host \
>   --build-arg UBUNTU_MIRROR=mirrors.ustc.edu.cn \
>   --build-arg RUSTUP_DIST_SERVER=https://mirrors.ustc.edu.cn/rust-static \
>   --build-arg RUSTUP_UPDATE_ROOT=https://mirrors.ustc.edu.cn/rust-static/rustup \
>   --build-arg CARGO_CRATES_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/
> ```

### 3.2 方式 A：使用 太初 Studio Web 图形工作台（推荐评估与交互式配置）

1. 在仓库根目录运行 `./scripts/start_studio.sh`。首次启动自动下载并验证最新稳定版，后续启动每 24 小时最多检查一次更新。仿真和实板调试共用同一入口，在界面中选择目标板卡即可。
   ```bash
   ./scripts/start_studio.sh
   # 可选自定义监听地址与端口：
   # HOST=127.0.0.1 PORT=9090 ./scripts/start_studio.sh
   ```
   > 将已有的客户 JSON 配置文件放在仓库内，然后运行 `./scripts/start_studio.sh --config ./out/config/my-config.json`。

2. **访问界面**：在浏览器打开 `http://127.0.0.1:8080/`（纯本地离线渲染，零外链字体/CDN；切勿通过 `file://` 直接打开 `index.html`，否则前端会因无法请求 `/api/health` 而进入离线演示模式）。顶部命令栏支持 **中 / EN** 实时切换。

3. **Zero-CLI 全链路工程工作流（四步完成，客户无需手敲终端命令）**：
   - **第 1 步 — 选择行业场景或板卡预设（视图 `1. 系统拓扑`）**：
     - 可点击顶部 **行业场景向导**，选择 `auto-cockpit-adas`（智能汽车舱驾一体）、`industrial-plc-vision`（工业运动控制+AI视觉）、`rail-energy-safety`（轨交能源安全监控）或 `edge-dual-linux`（边缘双域隔离），并搭配目标板卡（如 `qemu-virt` 或 `atk-dlrk3588`）。
     - 或在顶部 **AI 快捷配置栏** 输入中/英文自然语言意图（如 `"为 QEMU virt 生成智能汽车舱驾一体方案"`、`"新增实时控制域"`、`"自动修复冲突"`）快速生成或调整拓扑。
     - 主画布会实时可视化 **物理 CPU 亲和性矩阵**、**物理 RAM 分布条** 与 **IVSHMEM 共享内存通道**。
   - **第 2 步 — 精细编辑分区与权限（视图 `2. 虚拟机与 ACL`）**：
     - 选中或新建 VM，设置 `vm_type`（`Service` 服务域 / `Kernel` 独立内核域 / `User` 用户域）、`real_time`、`priority`（有效范围 `0..=254`，`255` 为系统 `IDLE` 保留）、`exclusive_cpus` 与 `vcpu_affinity`。
     - 在 `os_images` 中填写各分区镜像物理加载地址与入口 IPA（`kernel_load_pa` / `kernel_entry_ipa`、`dtb_load_pa` / `dtb_entry_ipa`、`ramdisk_load_pa`、`bootargs`）。
     - 在物理设备直通下配置 **CRU/PMUCRU 寄存器位掩码 ACL**（`reg_addr` 须 4 字节对齐，精确限定 `write_mask`、`set_only_mask`、`clear_only_mask` 与 `cache_value`）。
   - **第 3 步 — 校验、修复与配置导出（视图 `3. 配置校验与导出`）**：
     - 点击顶部 **保存并校验**，左侧诊断列表会显示所有 `ERROR` / `WARNING`（含诊断码、JSON 路径与修复建议）。
     - 若手工修改导致 PA/IPA 重叠、4 KiB 未对齐、核争用或 BDF 冲突，点击 **一键自动修复冲突** 即可自动收敛为合法配置。
     - 支持拖拽导入/导出原生 `taichu-config.json`，并可预览或一键下载 **全套交付包（Bundle）**。
   - **第 4 步 — 一键 Docker 构建、EL2 仿真与离线交付（视图 `4. 构建与交付` / Zero-CLI Ops Center）**：
     - **构建环境体检**：显示当前 SDK 与 Docker / Podman 连接状态。在 SDK 容器内直接运行编译、测试和 QEMU。镜像管理入口仅在 Studio 能访问容器引擎时显示。
     - **统一构建引擎**：所有编译、测试与 QEMU 仿真统一在 **Ubuntu 24.04 Docker (`--network none`)** 离线容器内执行，无需任何本机 Rust 环境。
     - **1 键测试 / 基准 / 内核编译 / QEMU EL2 实机验证**：直接点击触发容器内 Workspace 测试、Release 微基准、裸金属 `taichu-kernel` 编译或 QEMU EL2 闭环验证，并自动展示**结构化 EL2 遥测回显**（`CurrentEL=EL2`、`.h1cfg` 校验、`Stage-1 MMU`、`vPL011`、`Vpci/HVC`、`VM Shutdown Telemetry`）。
     - **Ubuntu 24.04 Docker SDK 镜像管理**：1 键构建（内置 **USTC 国内镜像源** 与 **`--network=host`** 开关）、导出（`save`）与导入（`load`）`taichu-sdk:latest` 离线归档。
     - **离线打包**：生成 VMM 运行评估包、Studio 单文件和开发者离线源码包。全量 VMM 归档仅包含评估包、源码和 SDK 镜像，Studio 需单独导出。
     - **实时流式控制台与 `out/dist/` 产物下载中心**：支持查看实时滚动构建日志、随时点击 **Cancel** 取消任务，并在下方 **`out/dist/` Artifact Download Center** 直接下载生成的离线交付压缩包与校验文件。

### 3.3 方式 B：命令行 CLI 与 CI/CD 自动化流水线

`taichu-studio cli` 提供 **9 个无头子命令**（完整参数表见 [USER_GUIDE.md 第 5 章](USER_GUIDE.md#第-5-章-taichu-studio-cli-命令行指南)），适合嵌入企业 GitLab CI / GitHub Actions 或自动化构建脚本：

```bash
# 1. 从行业场景 + 目标板卡生成初始配置（或使用 `cli init -b qemu-virt`）
./scripts/docker-env.sh cli scenario -s auto-cockpit-adas -b qemu-virt -o ./out/cockpit.json

# 2. 若需容错修复外部传入的配置文件，先执行 auto-fix，再执行强制门禁 validate（有 Error 时返回非零退出码 1）
./scripts/docker-env.sh cli auto-fix -i ./out/cockpit.json -o ./out/cockpit.fixed.json
./scripts/docker-env.sh cli validate -i ./out/cockpit.fixed.json

# 3. 导出全套产线交付物（含 .json / .h1cfg / .dts / .dtb / run_qemu.sh / DEPLOYMENT_MANIFEST.json）
./scripts/docker-env.sh cli bundle -i ./out/cockpit.fixed.json -o ./out/cockpit_bundle
```

如果您只需要单一格式，也可单独调用 `export-bin`（`.h1cfg`）、`export-dts`、`export-dtb` 或 `export-qemu`。

### 3.4 方式 C：REST API 与 MCP（IDE / Agent 工具集成）

- **27 个 HTTP/1.1 Keep-Alive REST 接口**：除 20 个配置与产物导出接口外，新增 7 组 `/api/ops/*` 运维接口（`GET /api/ops/env`、`GET /api/ops/actions`、`POST /api/ops/jobs`、`GET /api/ops/jobs`、`GET /api/ops/jobs/:id`、`POST /api/ops/jobs/:id/cancel`、`GET /api/ops/artifacts` 与 `/api/ops/artifacts/:filename`），适合集成到企业内部 DevOps 平台或自动化测试台架。完整接口表与 `curl` 示例请参阅 [USER_GUIDE.md 第 6 章](USER_GUIDE.md#第-6-章-rest-api-参考)。
- **15 个 stdio MCP 工具（JSON-RPC 2.0）**：在支持 MCP 的 IDE 或 AI Agent 客户端中注册以下配置，即可通过自然语言直接调用 `list_boards`、`apply_scenario`、`auto_fix_config`、`upsert_vm`、`validate_config`、`export_artifacts`，以及新增的 `check_environment`、`run_studio_task`、`get_task_status`、`list_delivery_artifacts` 等运维工具：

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

### 3.5 交付包（Bundle）产物说明与下游用法

通过 `cli bundle` 或 `GET /api/export/bundle` 导出的目录结构及用途如下：

| 交付文件 | 内容与格式 | 下游消费方与使用方法 |
| --- | --- | --- |
| `config.json` | 规范化的 `HyperSystemConfig` JSON | 纳入客户 Git 配置库做版本追溯；下次可直接导入 Studio 微调 |
| `taichu.h1cfg` | 16B 小端魔数/CRC32 校验头 + 紧凑二进制负载（`flags = 0x0002`） | 默认 EL2 内核只读取编译期嵌入的配置。定制配置的集成方式见第 5.2 节 |
| `system.dts` & `<vm>.dts` | Hypervisor 系统设备树与各 VM 客户机设备树源码 | 供内核/RTOS 团队审查内存划分、中断路由、IVSHMEM 节点 |
| `system.dtb` | 由 `dtc` 编译生成的二进制 Flattened Device Tree | 在未安装 `dtc` 时不会生成此文件；供 Bootloader（U-Boot）或 QEMU 检验 |
| `run_qemu.sh` | 可执行（`0755`）QEMU 启动参考脚本 | 供开发与 QA 团队在 `qemu-virt` 上快速启动验证 |
| `DEPLOYMENT_MANIFEST.json` | 交付清单（板卡、校验状态、SHA256 / CRC32、文件列表） | 供产线烧录系统与安全合规审计核对文件完整性 |

`qemu-virt` 与 `atk-dlrk3588` 是通用编辑模板。若要复现标准内核的内嵌配置，请在支持启动预设的 Studio 中使用 `cli init -b`，按[用户指南第 8.1 节](USER_GUIDE.md)选用 `qemu-smoke`、`qemu-dual` 或 `rk3588-dual`。最后一项用于 RK3588 实板。

QEMU 脚本以脚本所在目录为基准。运行前放入匹配的 `taichu-kernel` ELF。默认 `qemu-virt` 与 `qemu-smoke` 使用 `nand_flash.img`。`qemu-dual` 须配套 `--dual-os` 内核和 `guest-images/` 双系统镜像。脚本将外部配置放在 `0x40f00000` 供定制内核使用。QEMU 启动成功本身不能证明修改过的配置已经生效，可用实际内核提取的 `boot.h1cfg` 与导出文件逐字节核对。

---

## 第 4 章 Guest 客户机开发指南（Linux / Zephyr / 裸金属）

运行在 太初 EL1 客户机域中的操作系统或裸金属控制程序，通过标准 ARM 架构指令和虚拟化接口与 EL2 内核及对端 VM 交互。

### 4.1 调用 SMCCC Hypercall ABI（`0x8600_0000..=0x8600_0005`）

太初 使用 SMCCC 厂商自定义空间（`0x8600_xxxx`，通过 `HVC #0` 陷入），不会与标准 ARM PSCI（`0x8400_xxxx` / `0xC400_xxxx`）冲突。参数通过 `x0..x3` 传入，返回值状态码在 `x0`（`0` = `Ok`，`-1` = `NotSupported`，`-2` = `InvalidArg`，`-3` = `Denied`）。

| `x0` 功能号 | 名称 | 输入寄存器 | 返回寄存器与语义 |
| --- | --- | --- | --- |
| `0x8600_0000` | `GET_VERSION` | 无 | `x0 = 0x0001_0000`（ABI v1.0） |
| `0x8600_0001` | `CONSOLE_PUTCHAR` | `x1` 低 8 位字符 | 向本 VM 的 `Vpl011` 控制台输出 1 字节；未启用则返回 `-1` |
| `0x8600_0002` | `IVSHMEM_NOTIFY` | `x1=channel_idx`, `x2=target_peer`, `x3=vector_id` | 校验通道归属权与范围后触发对端门铃并写入审计环 |
| `0x8600_0003` | `VM_YIELD` | 无 | 主动让出当前 vCPU 剩余时间片 |
| `0x8600_0004` | `VM_SHUTDOWN` | 无 | 请求本 VM 分区优雅关机 |
| `0x8600_0005` | `GET_TELEMETRY` | `x1=query_index` | `x1=(total<<32)\|buffered`, `x2=打包(seq,kind,level,vm_id)`, `x3=addr` |

#### AArch64 C 语言封装示例（Linux 内核驱动 / Zephyr / 裸金属 C）

```c
#include <stdint.h>

#define TAICHU_HVC_GET_VERSION      0x86000000ULL
#define TAICHU_HVC_CONSOLE_PUTCHAR  0x86000001ULL
#define TAICHU_HVC_IVSHMEM_NOTIFY   0x86000002ULL
#define TAICHU_HVC_VM_YIELD         0x86000003ULL
#define TAICHU_HVC_VM_SHUTDOWN      0x86000004ULL
#define TAICHU_HVC_GET_TELEMETRY    0x86000005ULL

struct hvc_res {
    uint64_t x0, x1, x2, x3;
};

static inline struct hvc_res taichu_hvc(uint64_t fid, uint64_t a1, uint64_t a2, uint64_t a3) {
    register uint64_t r0 __asm__("x0") = fid;
    register uint64_t r1 __asm__("x1") = a1;
    register uint64_t r2 __asm__("x2") = a2;
    register uint64_t r3 __asm__("x3") = a3;
    __asm__ volatile("hvc #0"
                     : "+r"(r0), "+r"(r1), "+r"(r2), "+r"(r3)
                     :
                     : "memory");
    return (struct hvc_res){ r0, r1, r2, r3 };
}

static inline int64_t taichu_ivshmem_notify(uint16_t ch, uint16_t peer, uint16_t vec) {
    return (int64_t)taichu_hvc(TAICHU_HVC_IVSHMEM_NOTIFY, ch, peer, vec).x0;
}
```

#### `#![no_std]` Rust Guest 封装示例

```rust
#[inline(always)]
pub unsafe fn taichu_hvc(fid: u64, a1: u64, a2: u64, a3: u64) -> (u64, u64, u64, u64) {
    let (r0, r1, r2, r3): (u64, u64, u64, u64);
    core::arch::asm!(
        "hvc #0",
        inout("x0") fid => r0,
        inout("x1") a1 => r1,
        inout("x2") a2 => r2,
        inout("x3") a3 => r3,
        options(nostack)
    );
    (r0, r1, r2, r3)
}
```

### 4.2 使用 IVSHMEM 进行域间零拷贝共享内存通信

1. **枚举虚拟 PCIe 设备**：太初 在 Guest 的 vPCI ECAM 基址上将每个 IVSHMEM 端点暴露为标准 PCI 设备，**Vendor ID = `0x1AF4`，Device ID = `0x1110`**（设备号按 `bdf` 配置映射，如 `00:02.0` 对应 ECAM 偏移 `2 << 15 = 0x10000`）。
2. **读写共享内存数据区**：由配置中 `ivshmem_channels` 指定的共享物理内存（在双方 VM 的 Stage-2 映射为 Normal Write-Back 内存），Guest 可按常规共享环形缓冲区（Ring Buffer）读写数据（注意 ARM64 多核间使用 `dmb ish` 保证可见性）。
3. **BAR0 控制寄存器与门铃通知**（[vdev.rs](../vmm/crates/taichu-core/src/vdev.rs#L930-L936)）：

| BAR0 偏移 | 寄存器 | 读写属性 | 用途与约束 |
| --- | --- | --- | --- |
| `0x00` | `REG_INT_MASK` | R/W (32-bit) | 中断屏蔽位掩码 |
| `0x04` | `REG_INT_STATUS` | R / W1C (32-bit) | 读当前挂起向量掩码；写 1 清除对应位 |
| `0x08` | `REG_ID` | RO (32-bit) | 读取本 VM 在该通道的 `peer_id` |
| `0x0C` | `REG_DOORBELL` | WO (32-bit) | 写入 `(target_peer << 16) \| vector_id` 触发门铃（须满足 `target_peer < max_peers` 且 `vector_id < 32`） |
| `0x10` | `REG_MAX_PEERS` | RO (32-bit) | 读取该通道最大对端数量 |

> 裸金属或轻量级 RTOS Guest 也可以直接调用 Hypercall `IVSHMEM_NOTIFY`（`0x8600_0002`）发送门铃，无需初始化完整 PCIe 子系统。

### 4.3 虚拟外设、计时器与安全隔离注意事项

- **虚拟串口 `vPL011` MMIO 陷阱指令约束**：EL2 通过解析 `ESR_EL2.ISV`（Instruction Syndrome Valid）模拟 MMIO。裸金属 Guest 访问 `vPL011`（如 `0x0900_0000`）时，请使用普通无回写访存指令（如 `strb w0, [x1]`、`ldrb w0, [x1]`），避免带前/后变址回写（如 `strb w0, [x1], #1`），否则硬件不会置位 `ISV=1`。
- **虚拟定时器**：Guest 可直接读取 `CNTVCT_EL0` / `CNTFRQ_EL0` 并操作 `CNTV_TVAL_EL0` / `CNTV_CTL_EL0`（虚拟定时器 PPI 为 INTID `27`）。
- **Rockchip CRU/PMUCRU ACL 机制**：若配置了 `SysRegAcl`，写入共享时钟/复位寄存器须遵循 Rockchip **高 16 位写使能（hiword write-enable）** 协议（即比特 `i+16` 必须为 1 才能更新比特 `i`，且必须落在 `write_mask` 允许范围内；同时满足 `set_only_mask` / `clear_only_mask` 约束）。
- **Deny-by-Default 隔离边界**：Guest 访问任何未在 `memory`、`passthrough_devices` 或 `VdevBus` 映射的物理地址，会由 EL2 拦截并安全注入同步 Data Abort（或按故障策略隔离冻结），绝不会穿透到真实硬件或其它 VM 内存。

---

## 第 5 章 嵌入式开发与真机上板指南（开发者进阶）

### 5.1 将 太初 Crate 作为 Rust SDK 库使用

各核心 Crate 均具备清晰边界，可独立嵌入您的定制工程：

1. **在固件/Bootloader/自定义 EL2 内核中零 `serde` 解析 `.h1cfg`**：
   ```toml
   [dependencies]
   taichu-config = { path = "vmm/crates/taichu-config", default-features = false }
   ```
   调用 `HyperConfigBlob::decode(bytes)` 即可在 `#![no_std]` + `alloc` 环境下完成魔数/CRC32 校验与反序列化，运行时仅依赖 `crc32fast`。
2. **在 Dom0 服务域中集成 VirtIO 设备后端（`taichu-dm`）**：
   - 使用 `GuestMemoryMap` 映射客户机物理内存区间；
   - 通过 `SplitVirtqueue` 解析并严格校验 Guest 描述符链（含 `VRING_DESC_F_WRITE` 读写序、Indirect 16B 对齐与越界/死循环防护）；
   - 挂载 `VirtioBlkDevice`（`MemoryBlockBackend` / `FileBlockBackend`）、`VirtioNetDevice`（`RingNetBackend`）或 `VirtioConsoleDevice`。

### 5.2 将 Studio 导出的 `.h1cfg` 编入 `taichu-kernel`

当前仓库中的 [vmm/crates/taichu-kernel/build.rs](../vmm/crates/taichu-kernel/build.rs) 默认在编译期调用 `qemu_virt_preset()` 生成 `$OUT_DIR/boot.h1cfg`。若需编入客户定制配置（例如通过 Studio 导出的 `my_board.h1cfg`）：

1. 将导出的 `.h1cfg` 放入板级目录（或通过环境变量传入路径），在 `build.rs` 中先用 `HyperConfigBlob::verify_and_extract` / `validate_config` 做编译期校验并写入 `out_dir.join("boot.h1cfg")`（或直接修改 `build.rs` 中的配置源）。
2. 在 Docker SDK 容器内重新编译并提取纯裸金属二进制镜像（当前 Release 体积约 `230 KB` ELF / `226 KB` `.bin`）：
   ```bash
   ./scripts/docker-env.sh exec --offline ./scripts/build/build_kernel.sh
   ```

### 5.3 正点原子 ATK-DLRK3588 实板部署

在 Studio 选择 **目标板卡 → ATK-DLRK3588 → 实板工具 → Linux + FreeRTOS 实板验收**，可构建镜像、部署到 RAM 并运行测试。参见 [RK3588 实板验证](RK3588_QUALIFICATION.md)。

### 5.4 新增自定义板卡预设

若需将自有 SoC 固化为 Studio 的自定义板卡预设：

1. 在 [vmm/crates/taichu-config/src/presets.rs](../vmm/crates/taichu-config/src/presets.rs) 添加 `BoardPresetInfo` 与构造函数，并在 `list_board_presets()` / `preset_by_id()` 注册；
2. 配置完整的 `cpu_mpidrs`、`ram_regions`、`uart`、`gic`、可选 `smmu`、`hypervisor_reserved_ram` 与共享寄存器 `default_sys_reg_acl`；
3. 在离线 Docker SDK 容器中运行全套验证门禁确保零冲突且不破坏 `#![no_std]`：
   ```bash
   ./scripts/docker-env.sh exec --offline cargo fmt --all -- --check
   ./scripts/docker-env.sh test
   ./scripts/docker-env.sh exec --offline cargo check --offline -p taichu-core --target aarch64-unknown-none-softfloat
   ./scripts/docker-env.sh qemu
   ```

---

## 第 6 章 开源 vs 商业授权选型指南

太初 采用 **Open-Core 双授权体系**（详见 [COMMERCIAL_LICENSE.md](../COMMERCIAL_LICENSE.md) 与 [EDITION_MATRIX.md](EDITION_MATRIX.md)）：

| 使用场景 | 适用许可 | 说明与注意事项 |
| --- | --- | --- |
| **个人学习、学术研究、开源评估** | `GPL-2.0-only`（核心 Crate） / 免费评估（`taichu-studio`） | 修改核心 Crate 并分发二进制时须依据 GPLv2 公开对应源码 |
| **商业产品闭源集成、OEM 硬件随附出货、专有 BSP 开发** | `LicenseRef-Hyper1-Commercial` | 免除 GPLv2 传染性开源义务，允许闭源分发专有驱动与业务逻辑 |
| **企业团队日常使用 太初 Studio / CI/CD 产线** | `LicenseRef-Hyper1-Commercial` | 需获取商业团队席位或企业授权 |
| **车规/工控/轨交功能安全认证（ISO 26262 / IEC 61508 / EN 50128）** | 商业 / 企业版 | 包含需求追溯矩阵、架构安全手册、测试覆盖率与认证证据包及专享 SLA |

---

## 第 7 章 常见问题与现场排查手册（Troubleshooting）

| 现象 / 报错 | 原因定位 | 解决方法 |
| --- | --- | --- |
| **Web UI 显示离线演示模式** | 直接用浏览器以 `file://` 打开了网页文件，无法访问 `/api/health` | 通过 `./scripts/start_studio.sh` 启动服务并访问 `http://127.0.0.1:8080/` |
| **`export-dtb` / `bundle` 未生成 `.dtb` 或报 `dtc` 不可用** | SDK 容器或其中的 `dtc` 不可用 | 运行 `./scripts/docker-env.sh exec --offline dtc --version` 检查 SDK，恢复后重启工作台 |
| **校验报错 `PA_OVERLAP` / `CPU_CORE_CONFLICT`** | 多 VM 物理 RAM 与 `hypervisor_reserved_ram`/IVSHMEM 重叠，或启用 `exclusive_cpus = true` 时共享核 | 点击 Web UI **一键自动修复冲突** 或执行 `taichu-studio cli auto-fix`；若有意分时共享核，将 `exclusive_cpus` 设为 `false` 且 `priority <= 254` |
| **`.h1cfg` 加载报 `InvalidMagic` / `CrcMismatch` / `TruncatedBlob`** | 文件损坏、传输截断或使用了非 `0x0002`（旧版格式）的配置文件 | 使用当前版本的 `taichu-studio cli export-bin` 重新编码生成 |
| **`./scripts/docker-env.sh qemu` 提示超时** | 宿主机负载过高，超过默认 `15` 秒等待上限 | 调大超时重跑：`./scripts/docker-env.sh exec --offline env TAICHU_QEMU_TIMEOUT=30 ./scripts/run_qemu.sh --build`，并查看 `out/logs/taichu_qemu_boot.log` |
| **EL1 Guest 串口或 MMIO 写操作触发 `Contained VM fault`** | Guest 访问了未映射 IPA、使用了带回写的访存指令导致 `ISV=0`，或写长度/对齐不合法 | 检查 VM `memory`/`passthrough_devices` 映射；裸金属 MMIO 使用不带回写的 `strb`/`str`/`ldr` 与自然对齐宽度 |
| **Rockchip CRU/PMUCRU 写寄存器无效或被拒绝** | 未按 Rockchip 高 16 位写使能格式写入，或触及未授权的比特位 | 检查目标位对应的 `bit + 16` 是否置 `1`，并核对配置中 `SysRegAcl` 的 `write_mask` / `set_only_mask` / `clear_only_mask` |
| **WSL / Linux 执行 Docker 报 `desktop.exe` 凭证错误** | 宿主机 `~/.docker/config.json` 残留 Windows Docker Desktop 的 `"credsStore": "desktop.exe"` 配置 | **太初 Studio View 4 会自动隔离并绕过该问题**；若在终端手工运行 `docker` 命令，请从 `~/.docker/config.json` 中删除 `"credsStore": "desktop.exe"` |
