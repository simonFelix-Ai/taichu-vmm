# ATK-DLRK3588 RAM 启动

Linux 宿主机上的 1 kHz 干扰、CAN 环回、共享内存和故障恢复，从 **目标板卡 → ATK-DLRK3588 → 实板工具 → Linux + FreeRTOS 实板验收** 运行。见 [双域实板验证](RK3588_QUALIFICATION.md)。

## 在 Studio 操作实板

在能访问 Windows COM 口的 WSL 工作区启动 Studio。WSL 需要 Python 3 和可用的 Docker 或 Podman。SDK 容器负责构建镜像，Studio 在 WSL 宿主机运行以连接 Windows 串口。

```bash
./scripts/start_studio.sh
```

在浏览器打开 `http://127.0.0.1:8080`，在目标板卡中选择 **ATK-DLRK3588**，点击旁边的 **实板工具**。关闭占用串口的终端并选择板卡的 Windows COM 口，默认是 `COM3`。

1. 点击 **检测板卡** 查看 U-Boot 或 太初 状态。若镜像尚未准备，点击 **构建镜像**，然后选择启动双系统或三系统。部署经串口传输，RAM 中 CRC32 相符的镜像分块可直接复用。
2. 在 **运行中的系统** 选择槽位和镜像即可加载、卸载或替换 ThreadX 与 FreeRTOS。给槽位 2 重新加载 FreeRTOS 会建立动态 Guest，重新 RAM 启动可恢复启动镜像中的原始 FreeRTOS 配置。
3. 三系统测试可使用正在运行的 ThreadX，也可自动加载空的槽位 3。同核对比依次测量 pCPU 2 上的 FreeRTOS 和 ThreadX，再重新 RAM 启动以恢复原配置。展开任务日志可查看进度，完成后在 **性能报告** 查看 P99、最大值、Linux 吞吐量和队列计数。报告与串口原始记录保存在 `out/rk3588/studio/`。

## U-Boot 加载地址

使用 Windows 的 COM3，串口参数为 1,500,000 波特、8N1、无流控。板卡网线连接 Windows 的有线接口时，TFTP 服务监听该接口的 IPv4 地址。WSL 负责构建镜像。下列 U-Boot 地址与 ATK-DLRK3588 当前的启动布局对应。

| 文件 | 加载地址 | 用途 |
| --- | --- | --- |
| `taichu-rk3588.img` 或 `taichu-rk3588-dual.img` | `0x40200000` | 单 Guest 验证或双系统 VMM |
| U-Boot 已加载的板级 DTB | `0x08300000` | 传给 VMM 的板级设备树 |
| `Image` | `0x50200000` | Linux Guest |
| `linux-guest-auto.dtb` 或 `linux-guest-interactive.dtb` | `0x54000000` | Linux Guest 设备树 |
| `initramfs.cpio.gz` | `0x55000000` | Linux Guest 根文件系统 |
| `freertos.bin` | `0x72000000` | FreeRTOS Guest |

## 构建

在已装好 太初 SDK 的环境中运行。双系统 Guest 文件可由 `./scripts/docker-env.sh prepare-guests` 生成。

```bash
./scripts/build/build_kernel.sh --rk3588
./scripts/build/build_kernel.sh --rk3588 --dual-os
```

VMM 镜像分别位于 `out/kernel-rk3588/aarch64-unknown-none-softfloat/release/` 和 `out/kernel-rk3588-dual/aarch64-unknown-none-softfloat/release/`。将所需镜像和 `out/guest-images/` 中对应的 Guest 文件放入 Windows TFTP 根目录。串口中断自动启动，停在 `=>`。用 `bdinfo` 确认板级 DTB 地址，并为当前 U-Boot 会话设置 `ipaddr` 和 `serverip`。

## 启动

先运行自带的 EL1 验证 Guest。串口应出现 `Stage-2 MMIO -> vPL011 UART OK` 和 `System shutdown complete`。出现 `Contained VM fault` 时保留 `ESR_EL1`、`ELR_EL1` 和 `FAR_EL1` 行，用于定位最初的 EL1 异常。

```text
if tftp 0x40200000 taichu-rk3588.img; then booti 0x40200000 - 0x08300000; fi
```

双系统将 Linux `Image`、DTB、initramfs 和 FreeRTOS 分别加载到上表中的地址。配套 DTB 的 `/chosen` 已记录 initramfs 的位置和长度。依次执行以下加载命令，确认每一步完成后再启动。

```text
tftp 0x50200000 Image
tftp 0x54000000 linux-guest-auto.dtb
tftp 0x55000000 initramfs.cpio.gz
tftp 0x72000000 freertos.bin
if tftp 0x40200000 taichu-rk3588-dual.img; then booti 0x40200000 - 0x08300000; fi
```

自动版设备树会执行启动检查并关闭测试系统。需要保留运行现场时，将 `linux-guest-interactive.dtb` 加载到同一地址。进入 BusyBox 后执行 `cat /sys/devices/system/cpu/online`，确认输出 `0-1`，并观察串口中的 `[FreeRTOS] heartbeat` 计数继续增长。

启动后确认 Linux 的 CPU0、CPU1 在线，FreeRTOS 在 pCPU 2 上持续产生心跳。此流程只写入 RAM。

## 动态替换备用 Guest

双系统启动后，Linux 使用 pCPU 0 和 1，FreeRTOS 使用槽位 2，槽位 3 用于加载额外的单 vCPU Guest。通过 `Ctrl+\` 进入 VMM 串口管理模式，输入 `list` 确认槽位 3 显示 `empty`。

1. 用 `prepare 3 NAME SIZE` 指定名称和镜像字节数。用 `data 3 HEX` 分块上传原始 ARM64 镜像，每块可使用 120 字节的十六进制数据。
2. 用 `start 3` 请求启动，并等待 `running slot 3`。镜像从 Guest IPA `0x72000000` 执行。
3. 用 `unload 3` 请求停止。等待 `unloaded slot 3`，再通过 `list` 确认槽位为空，然后上传另一份镜像。用 `exit` 回到 Guest 串口。

备用核在 EL2 空闲时保留物理 IRQ 到 EL2 的路由，以接收启动用的 SGI。卸载会在目标核清理中断和 Stage-2 状态。下次准备镜像时会清零槽位的 64 MiB 私有 RAM，并将清零写入同步到一致性点。[Arm 异常路由](https://documentation-service.arm.com/static/63a065c41d698c4dc521cb1c#page=33)

验证槽位清理时，可让 Guest A 写入私有内存标记，卸载后再让 Guest B 读取同一 Guest 地址，预期值为零。检查 Linux 在线 CPU 仍为 0–1，FreeRTOS 心跳持续增长。

## 启动 ThreadX 和复现实板测试

ThreadX Guest 使用 Eclipse ThreadX 6.4.5 的 Cortex-A55 GNU AArch64 端口。SDK 容器已包含 Git 和 `aarch64-linux-gnu` 交叉工具链。脚本将固定版本源码缓存到 `out/guest-images/cache/`，在 `out/guest-images/` 生成 `threadx.bin`、`threadx.elf` 和上游许可证 `threadx.LICENSE.txt`。[Eclipse ThreadX 6.4.5 源码](https://github.com/eclipse-threadx/threadx/tree/4b6e8100d932a3a67b34c6eb17f84f3bffb9e2ae)

```bash
./scripts/docker-env.sh exec ./scripts/build/build_threadx_guest.sh
```

用交互版 Linux DTB 启动 Linux 和 FreeRTOS 后，保持串口输入焦点在 Linux、槽位 3 为空。从 WSL 调用 Windows PowerShell 通过 COM3 上传 ThreadX 到槽位 3，并在 Linux 空闲和双核满载时同时采集两套 RTOS 的延迟。默认各采集两个约 20.48 秒的窗口，Linux 满载持续至少 150 秒。停止 CPU 压测后再执行三轮 Linux 双进程 SHA-256 吞吐测试。脚本结束后，三个系统继续运行。

```bash
mkdir -p out/rk3588/threadx
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass \
  -File "$(wslpath -w "$PWD/scripts/board/measure_rk3588_rtos.ps1")" \
  -Mode Triple -ThreadXImage "$(wslpath -w "$PWD/out/guest-images/threadx.bin")" \
  | tee out/rk3588/threadx/triple.log
```

同核对比先用 `-Mode FreeRTOS` 测量现有的 pCPU 2 FreeRTOS，再用 `-Mode ThreadX -ThreadXImage ...` 将槽位 2 替换为 ThreadX 并测量。对比完成后重新 RAM 启动 Linux 和 FreeRTOS，再执行 `-Mode Triple`。用 `Ctrl+]` 切换输入。ThreadX 串口支持 `status`、`quiet` 和 `verbose`，`latency` 会在测量结束后自动输出。`latency hold` 保留结果供 `report` 读取，三系统测量用这两个命令错开串口输出。ThreadX 的软件定时器到期处理在 tick ISR 中执行，应用定时器回调须使用 ISR 上下文允许的 API。
