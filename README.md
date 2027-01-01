# 太初 Taichu VMM

[English](README_EN.md) · [产品使用指南](docs/PRODUCT_USAGE_GUIDE.md) · [开发者手册](docs/USER_GUIDE.md) · [授权与版本](docs/EDITION_MATRIX.md)

太初是运行在 ARMv8-A EL2 的 Type-1 虚拟机监控器。内核用 Rust 编写，通过 Stage-2 地址转换、虚拟中断和 CPU 分区管理多个客户机。配套的 Taichu Studio 提供 Web 工作台、CLI、REST API 和 MCP 接口，用于配置资源、检查冲突和导出部署文件。

| 你的目标 | 从这里开始 |
| --- | --- |
| 评估配置流程 | 启动 Studio，选择 QEMU virt 或 ATK-DLRK3588，检查 CPU、内存和设备分配，导出配置 |
| 验证内核运行 | 在 QEMU 上启动 EL2，观察 EL1 客户机的串口输出和关机标记 |
| 在开发板上运行 Linux 与 RTOS | 阅读 [RK3588 RAM 启动](docs/RK3588_BRINGUP.md) 和 [Linux + FreeRTOS 验收](docs/RK3588_QUALIFICATION.md) |
| 集成或移植 | 参考 [架构与板卡适配](docs/COMMERCIAL_ARCHITECTURE.md)、[CLI、API 与 Hypercall](docs/USER_GUIDE.md) |

## 快速开始

在 x86_64 或 ARM64 Linux（含 WSL）上运行以下命令。首次启动从 [GitHub Releases](https://github.com/simonFelix-Ai/taichu-vmm/releases) 下载最新的 Studio 稳定版，验证签名和 SHA-256 后缓存到 `out/studio/`。自动更新需要 Python 3、OpenSSL 和 curl 或 wget。配置编辑和校验无需 Rust 或 Docker。

```bash
git clone https://github.com/simonFelix-Ai/taichu-vmm.git
cd taichu-vmm
./scripts/start_studio.sh
```

启动时每 24 小时最多检查一次更新。断网或更新失败时继续使用已验证的缓存。若要跳过联网检查，可用 `TAICHU_OFFLINE=1 ./scripts/start_studio.sh`，请提前准备已验证的缓存或本地程序。需要回退时，停止 Studio，运行 `./scripts/rollback_studio.sh` 后重新启动。详见[更新与回退](docs/USER_GUIDE.md#41-启动-http-服务器)。

打开[本地工作台](http://127.0.0.1:8080)。无外网环境可将已校验的程序安装到 `out/bin/taichu-studio` 并赋予执行权限。Studio 使用当前用户的串口和网络权限，试用范围见[授权说明](COMMERCIAL_LICENSE.md)。编译、导出 DTB 和 QEMU 仿真使用 Docker。

### 独立使用开源 VMM

VMM 完整开源，无需 Studio 即可构建、仿真、校验配置和导出部署文件。在已克隆的仓库根目录启动 Docker，首次执行以下命令会联网构建 SDK 镜像。

```bash
./scripts/docker-env.sh exec --offline cargo run --locked --offline -p taichu-config --example config
```

示例将 JSON、DTS 和 H1CFG 写入 `out/config/`。修改配置后，在命令末尾追加 `-- out/config/cockpit.json` 即可重新校验和导出。

### 在 QEMU 验证内核

```bash
./scripts/docker-env.sh test
./scripts/docker-env.sh qemu
```

脚本会检查启动、设备访问、HVC 和关机标记，成功时输出 `SUCCESS`。串口记录保存在 `out/logs/taichu_qemu_boot.log`。这项测试使用内置 EL1 客户机。Linux 与 RTOS 双系统需要另外准备镜像，参见 [用户手册](docs/USER_GUIDE.md)。

## 实板评估与交付

- 实板调试和仿真使用同一个工作台，无需重新启动。按[实板指南](docs/RK3588_QUALIFICATION.md) 准备 Python 3、串口权限和直连网络，在工作台选择 **ATK-DLRK3588 → 实板工具**。
- [测量说明](docs/RK3588_MEASUREMENT.md) 介绍 IRQ 延迟、任务分派和抖动。采样峰值不能作为最坏延迟保证。
- [内存与设备边界](docs/USER_GUIDE.md#33-验证内存权限页表位宽与设备边界) 说明 EL2 权限与 Stage-2 验证方法。当前内核拒绝分配 DMA 设备，尚未建立 SMMU/IOMMU 隔离域。
- [便携包说明](docs/RK3588_STUDIO_PORTABLE.md) 介绍版本校验和复测方法。镜像、日志和交付包由使用者在本地生成，默认写入 `out/`。

## 源码与授权

- [vmm/crates](vmm/crates) 包含架构支持、核心、设备模型、配置、基准和裸机内核。核心组件采用 [GPL-2.0-only](LICENSE) 或[商业许可](COMMERCIAL_LICENSE.md)。[vmm/guests](vmm/guests) 提供客户机适配代码。
- Studio 闭源，按[商业许可](COMMERCIAL_LICENSE.md)独立分发，可用于个人、学术和非商业评估。商业授权请联系[唐先生](mailto:tangzhongp@qq.com)。
- [scripts](scripts) 提供构建、仿真、板卡测试和离线打包工具。参与开发请阅读[贡献指南](CONTRIBUTING.md)，报告安全问题请遵循[安全政策](SECURITY.md)。
