# ATK-DLRK3588 双域实板验证

## 在 Studio 操作

无源码的 Linux 宿主机可使用 [RK3588 实板验收便携包](RK3588_STUDIO_PORTABLE.md)，从文件管理器启动 Studio，直接部署固定版本的双域镜像。

用连接开发板的 Linux 宿主机打开本地 Studio，进入 **目标板卡 → ATK-DLRK3588 → 实板工具 → Linux + FreeRTOS 实板验收**。Studio 会枚举连接到宿主机的 `/dev/ttyACM*` 和 `/dev/ttyUSB*` 串口。直连网口的主机和板卡 IPv4 默认为 `192.0.2.1` 和 `192.0.2.2`。请使用两个不同的单播地址。

- 默认从板载 Linux 选择 **部署并运行验收**，通过直连 HTTP 暂存镜像，U-Boot 校验后从 RAM 启动，验收结束回到板载 Linux 清理。工作区版首次部署会构建缺少的镜像。仅选 **部署到 RAM** 或从 U-Boot、现有双域镜像重新部署标准镜像时使用 TFTP，默认服务目录为 `/srv/tftp`。**审计板载 IOMMU** 可单独运行。
- 选择 **标准检查组合** 或单项、采样轮数、Panic 注入次数和可选的 IRQ 峰值上限。标准检查组合与干扰对照使用新的 RAM 启动。正常热重启为独立项目。CAN、共享内存与故障恢复可选 **在当前镜像上运行**。
- **后台任务**显示阶段和日志。完成后在 **性能报告** 查看数据，并下载 JSON 与串口原始日志。CAN 环回失败时，其他已完成检查仍保留在报告中。故障恢复只在选择相应检查且注入次数大于零时执行。

## 命令行复跑

宿主机使用 Linux、Python 3 和 太初 SDK。串口默认是 `/dev/ttyACM0`，速率 1,500,000 波特。下例与 Studio 从板载 Linux 部署标准检查组合的参数一致。宿主机直连网口为 `192.0.2.1/24`，板卡临时使用 `192.0.2.2`。

```bash
./scripts/build/build_rk3588_qualification.sh
./scripts/board/qualify_rk3588.py all --reboot-from vendor --vendor-http \
    --port /dev/ttyACM0 --check all \
    --server-ip 192.0.2.1 --board-ip 192.0.2.2 \
    --trials 3 --panic-attempts 0 --irq-budget-us 5
```

选择 `--check warm_reboot` 可复跑界面默认的正常热重启。单测 CAN1 使用 `--check can --can-rounds 100`，去掉 IRQ 门限。标准组合只跑一轮 CAN1。

板卡已在 U-Boot 提示符时，将 `--reboot-from vendor --vendor-http` 换成 `--tftp-root /srv/tftp` 并启动 TFTP 服务。从双域镜像重新部署时再加 `--reboot-from qualification`，通过 VMM 物理串口管理命令重新进入 U-Boot。每个镜像在启动前通过 U-Boot 核对 CRC32，已验证的 RAM 内容可复用。单独运行 `boot` 可只部署，随后在该次启动上运行一次 `run`。在板载 Linux 上运行 `audit` 可单独采集设备树与 IOMMU 分组。故障注入次数默认为零。报告和串口原始记录位于 `out/rk3588/qualification/results/`，可通过 `--results` 分开保存多次实验。

## 1 kHz 中断、共享缓存和 DDR

FreeRTOS 读取架构计数器，记录定时器截止点到 ISR 入口、ISR 到任务分派，以及相邻分派间隔相对 1 ms 的抖动。每个窗口含 2,048 次采样，报告 P99、最大值、重设截止点的次数和任务来不及消费的样本数。统计值使用实板 `CNTFRQ_EL0` 换算。使用 `--irq-budget-us 5` 时，空闲、满载、限额、Qwen、正常热重启和故障恢复中实际采集的 IRQ 峰值均须不超过 5 μs。未设门限也要求没有漏周期、提前到达、窗口覆盖或截止点重设。计数不完整会使验收失败。CAN1 和共享内存单项没有单独的 IRQ 时延判定。

新报告标记为 `schema: 2`。五个阶段都使用 `windows` 数组，`window_max_irq_us` 是窗口内最高值，`max_irq_us` 是包括窗口间隔的连续峰值。判定取两者较大值。持续观测周期 `observed_cycles` 至少覆盖全部窗口的样本数。旧报告的空闲数据是裸数组，Studio 仍可读取，缺失的连续计数显示为横线。旧版“已完成”结论不能替代新版峰值判定。

判定 IRQ 峰值时使用原始计数与计数器频率，报告中四舍五入后的微秒值只供显示。每个窗口的 P99 均不得超过对应最大值。Linux 双核的忙碌率需要两份完整的起止计数，时间区间和计数增量必须有效。Linux 可能向下修正 `iowait`，因此允许它单独减少，但 `idle + iowait` 增量不能为负。

Studio 的串口吞吐测试按指定轮数检查连续编号和起止时间。每轮两个 worker 各处理 256 MiB，两个结果都符合预期才计入该轮 512 MiB 的吞吐。Studio 默认要求 3 轮，缺少最后一轮同样判为失败。

验收 FreeRTOS 支持一次提交 1–20 个连续窗口。先冻结连续计数再集中输出，采样中不切换串口焦点。`capture_mode=rtos_batch` 表示该方式，`serial_windows` 表示逐窗命令的兼容路径。两种方式的测量扰动和连续观测长度不同，不宜把全部峰值差异归于 VMM。P99 使用最近秩，原地保留最高 1% 及分位点。抖动窗口少一个相邻间隔，统计 2,047 次。

同一个 FreeRTOS 实例依次测试关闭私有缓存时的空闲和满载、启用私有缓存时的空闲和满载，再测试 Linux 压测进程受 CPU 配额限制的情况。满载使用 `stress-ng` 的两个 CPU worker 和两个 STREAM worker，报告 Linux 各核忙碌率与 STREAM 读写速率。报告另记 STREAM worker 合计用户和系统 CPU 时间 `stream_cpu_s` 以及实际时长 `stream_wall_s`，单位为秒。四个 worker 竞争同一配额时，分到 STREAM 的 CPU 时间会波动。吞吐始终采用两路 STREAM 报告的原始读写速率之和。限制配置是 `cpu.max=60000 100000`，即每 100 ms 合计允许占用 60 ms CPU。该配额用于比较减少 CPU 侧内存流量的效果。NPU 或 ISP 自身的 DMA 流量需要在对应硬件主设备侧管控。

启动日志记录参与运行的各核 MPAM 特性字段。RK3588 的 A55 与 A76 共享 DSU L3。只有确认物理地址到 LLC set 的索引规则，并且让页分配、Stage-2 映射和共享区一起实施颜色约束后，才能用 Cache Coloring 隔离 LLC 容量。DDR 仲裁需要单独验证。Rockchip TRM 将 CPU 侧 QoS 描述为 DSU 端口级；同一个 DSU 服务两域时，调整 CPU 端口优先级不能给两个 Guest 分别配置带宽。NPU、ISP 等独立 master 可依据 TRM 的探针和 shaping 表分别验证带宽上限，并同时记录 DDR 计数器与 RTOS 尾延迟。[RK3588 DSU 设备树](https://github.com/torvalds/linux/blob/master/arch/arm64/boot/dts/rockchip/rk3588-base.dtsi) · [Rockchip RK3588 TRM Part 2](https://rockchip.fr/Rockchip%20RK3588%20TRM%20V1.0%20Part2.pdf#page=18) · [Arm MPAM 架构说明](https://documentation-service.arm.com/static/616ecbabac265639eac5957d#page=22)

## 模型、视觉与隔离验证

使用 `TAICHU_OFFLINE=1` 构建时，请预先准备 Guest 缓存、stress-ng 源码归档、`taichu-rk3588-workloads:local` 镜像，以及 `out/rk3588/real-load/` 下的 `qwen.gguf` 和对应的 llama.cpp 源码或已编译的 `llama-bench`。需要构建 ThreadX 时，提前准备指定版本源码或设置 `THREADX_SRC_DIR`。此开关限制自动下载和构建容器的外网访问。实板部署仍需按所选流程准备本地网络与串口。

在 Studio 的实板验收项目选择 **模型、视觉与隔离验证**，选择板卡当前状态和采样轮数，再点击 **部署并运行验收**。首次运行准备固定版本的 llama.cpp 与经过 SHA-256 校验的 Qwen2.5-0.5B-Instruct Q4_K_M 权重。板载 Linux 通过直连网口把本次启动所需的文件以可续传的 HTTP 下载暂存到 `/userdata`。U-Boot 按偏移读取各镜像并逐项校验 CRC32。模型所在的 initramfs 装入独立的 1.25 GiB Guest RAM 前，先核对 RAM 范围并清零。测试结束自动返回板载 Linux 清理暂存文件，报告记录清理状态。

模型镜像将 initramfs 放在 Linux 专用的 `0x80000000..0xd0000000` 内存区起点。构建和加载都要求文件小于 640 MiB，给解包留出空间。该内存区超出 EL2 恒等映射，模型镜像不创建恢复快照，Linux 请求 PSCI SYSTEM_RESET 时会收到 `DENIED`。正常热重启和故障恢复请使用标准验收镜像。

- **板载 Linux**先尝试从 ISP 相机节点取三帧，以实际采集字节数判定。随后运行板载 RKNN MobileNet V1，对比 NPU0 读写端口的默认配置、在途包上限 16 和恢复默认配置。每种配置采集 600 次推理，记录 FPS、DMC 频率和 shaper 读回。端口只有在原生驱动已开启 NPU 时才访问，任何常规退出都会恢复寄存器。
- **双域镜像**在 EL2 读取四个参与运行的核的 DSU ID、way 分配寄存器和 scheme。运行 FreeRTOS 1 kHz 对照和 Qwen 32 token 解码，分别比较 Linux 两核不限额和 `cpu.max=60000 100000`。模型测试通过共享内存启停实时计数，记录推理期间的 IRQ 峰值、漏周期与解码吞吐。[Arm DSU 分区寄存器](https://documentation-service.arm.com/static/64a533dbdf6cd61d528c4c76#page=118)
- Qwen 两组都使用两个解码线程和同一份模型。每轮记录 32 token 的解码速率，以及包含模型装载和预热在内的 RTOS 观测窗口。Studio 表格显示各组的平均 tokens/s、最高 IRQ 峰值、累计漏周期、成功解码轮数和 RTOS 采样周期总数。JSON 保留逐轮结果和模型传输的 HTTP 请求偏移量，便于核对断点续传。
- 完整并发验收需要 DSU 写权限经 EL3 交接、VMM 持有 NPU 和 ISP 的设备 DMA 域，以及可以取帧的相机链路。缺失项出现在报告的失败原因中。板载 Linux 的 NPU 数据来自没有 RTOS 运行的原生环境，因此 IRQ 峰值和漏周期栏只用于双域负载。[RK3588 NoC Shaper](https://dl.khadas.com/products/edge2/datasheet/rockchip-rk3588-trm-v1.0-part2.pdf#page=29)

## 物理设备和 DMA 隔离

RAM 测试镜像只允许 CAN1 的 4 KiB 寄存器窗口和 SPI 374 分配给 FreeRTOS。VMM 逐页核对 Stage-2 独占映射。控制器通过 RXSTX 自接收，将与 IDCODE 匹配的发送帧放入硬件接收 FIFO。FreeRTOS 对 256 个经典 CAN 帧检查内部环回，分别报告硬件 TX 和 RX 中断，每次仅发送一帧，等待硬件 RX 中断，然后验证 FIFO 头、帧 ID、长度和载荷。首个接收异常立即停止，防止继续发帧造成错位。[RK3588 上游驱动补丁](https://lists.openwall.net/netdev/2026/08/17/410) 和 [空 FIFO 判别方法](https://lists.openwall.net/netdev/2024/09/03/133) 说明了为何需要独立验证 FIFO 头。RX 中断后计数为零的次数单列在 `fifo_count_mismatches` 中。测试沿用 ATK-DLRK3588 U-Boot 的 CAN 时钟分频和引脚状态，CAN1 时钟门控及复位由 EL2 控制。[RK3588 CAN 接收路径](https://lists.openwall.net/linux-kernel/2026/07/30/1721) · [Rockchip CAN 配置与环回](https://docs.bit-brick.com/docs/ssom_3588/software/peripheral_driver/CAN)

| 外设 | 板载 Linux 的启动描述 | 启用分配所需条件 |
| --- | --- | --- |
| NPU | `fdab0000.npu` 属于 IOMMU group 0，连接 `fdab9000` 的 Rockchip IOMMU v2 | EL2 管理设备侧页表、TLB 与 reset，验证所有 NPU 核的 DMA 都经由受控页表 |
| ISP 和 CSI 采集 | `fdcb0000.rkisp` 和 `fdcc0000.rkisp` 分属 IOMMU group 14 和 15，`fdce0000.rkcif` 和 CIF 虚拟节点属于 group 16 | 现场确认传感器可取帧，识别采集链路上的所有 DMA 发起端，由 EL2 管理所用 IOMMU 和授权缓冲区，并校验故障与复位后的访问范围 |
| PCIe | 两个 SMMUv3 节点均禁用，未枚举 endpoint | 按板级 `iommu-map` 明确每个 RID 和 SID，核对别名、分组及可能绕开 SMMU 的 P2P 路径 |
| GMAC 和 PL330 | 板载设备树未声明对应的 `iommus` 或 `iommu-map` | 查实硬件请求路径或将 DMA 交由 EL2 后端管理 |

PCIe 分配应从 abort stream table 开始。只给经过硬件验证的 SID 配置指向该域 DMA 页表的 Stage-2 STE。DMA 页表只可覆盖该域私有缓冲区和显式授权的共享页。SMMU 队列、页表、全局控制寄存器和复位控制由 EL2 持有。启用设备的 bus master 前完成表安装、配置和 TLB 失效，并等待同步。回收时先停止设备和在途 DMA，再切回 abort STE、同步失效并回收页。通用 SMMUv3 助手位于 `taichu-arch/src/smmuv3.rs`。RK3588 运行时在建立 IOMMU 域之前拒绝分配 DMA 设备。[RK3588 上游 SMMUv3 设备树](https://github.com/torvalds/linux/blob/master/arch/arm64/boot/dts/rockchip/rk3588-base.dtsi)

## 共享内存和 Linux 热重启

共享区位于 `0x70000000`，只映射到这两个 Guest，大小为 2 MiB。基准给出 64 字节请求及 ACK 的 P50、P99、最大往返延迟，以及分批提交并逐字校验的单向 payload 吞吐。环中各索引只有一个写方，发布索引前使用内存屏障。

Linux 启动参数设置 `panic=1`。故障演练从 Guest SysRq 触发 Guest PSCI reset 请求。VMM 停止两个 Linux vCPU，清理它们的虚拟中断和转换状态，再恢复受保护的启动镜像，重建 Linux 分区并启动。标准配置按镜像保留区保存和恢复 Linux Image、DTB 和 initramfs，分别为 48、1 和 16 MiB。维持原快照偏移，跳过保留区间隙，复制和缓存清理从 94 MiB 降至 65 MiB。快照地址在首次启动时验证，恢复期间两核已停，批量复制在全局锁外进行。重启时在 Linux 所在的 CPU 上执行 TLB 和指令缓存失效。验收 FreeRTOS 的定时器使用独立的 vGIC List Register，EL2 可直接投递本地 PPI。RTOS 和共享区跨此次 Linux 重启保留。

标准验收构建先在暂存目录生成最终镜像。Linux Image、DTB 或压缩后的 initramfs 缺失、不是普通文件、为空或超过对应保留区时，构建失败并保留原验收镜像。这项检查在宿主机执行，EL2 仍按 65 MiB 恢复。

在 Studio 选择 **Linux 正常热重启**，可用标准验收镜像执行一次常规的 Guest 重启。从板载 Linux 部署时同样使用可续传的 HTTP 下载。从正在运行的标准验收镜像也可直接运行。验收先启用 RTOS 私有缓存，再同步 Guest 数据并调用 Linux reboot 系统调用。报告记录从发出重启命令到 Guest 就绪的时间、EL2 恢复耗时、RTOS IRQ 峰值、漏周期和共享队列续接。故障恢复项目仍可独立运行 Panic 回归。

恢复实验每个 RTOS 周期产生一条带序号的记录，重启后的 Linux 从上次 ACK 继续，逐条校验后提交新 ACK。Linux 通过共享内存开启采样，并在恢复就绪前冻结快照，采样期间无需切换 RTOS 串口焦点。报告通过架构计数器关联 IRQ 峰值和 EL2 的停核、复制及分区重建阶段。队列保留 16,384 条记录，在 1 kHz 时可覆盖约 16.38 秒积压，溢出或丢序会使测试失败。用户空间服务的端到端无损还要让提交游标与业务副作用在同一事务内落盘，或按消息 ID 幂等重放。此镜像的通信路径是共享内存队列。VirtIO 后端的设备 reset、队列重新协商，以及 in-flight 请求提交和重放需要单独实现与验证。
