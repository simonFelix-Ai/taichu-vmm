# 太初 版本矩阵 (Edition Matrix)

本文档对比 **太初 社区版 (Community Edition)** 与 **商业版 / 企业版 (Commercial / Enterprise Edition)** 在内核能力、硬件板卡支持、Studio 工具链、功能安全认证及技术支持方面的差异。

---

## 版本能力对比

| 能力维度 | 社区版 (`GPL-2.0-only`) | 商业版 / 企业版 (`LicenseRef-Hyper1-Commercial`) |
| --- | --- | --- |
| **授权与分发条款** | `GPL-2.0-only` 开源授权；衍生作品须遵循 GPLv2 开源义务 | 允许闭源商业产品分发与专有扩展，无 GPL 传染性限制（详见 [COMMERCIAL_LICENSE.md](../COMMERCIAL_LICENSE.md)） |
| **核心 EL2 虚拟化内核与 Crate** | 完整包含 `taichu-config`、`taichu-arch`、`taichu-core`、`taichu-dm`、`taichu-kernel`、`taichu-bench` | 同源内核 + 商业分支长期维护补丁（LTS）、专有优化与安全热修复 |
| **硬件板卡预设与定制 BSP** | 内置已实测预设（`qemu-virt`、`atk-dlrk3588`）及 4 大行业场景模板 | 支持客户定制 SoC BSP 移植、私有外设直通/ACL 规则适配、Bootloader 与安全启动集成 |
| **太初 Studio Web UI / MCP / CLI** | 仅限个人、学术及非商业评估使用（`taichu-studio` CLI 9 子命令、20 个 REST API、11 个 MCP 工具、Web UI） | 商业团队席位授权、OEM 随硬件交付授权、企业私有化白标定制与 CI/CD 自动化集成 |
| **功能安全认证支持包** | 不包含认证文档与资质证据 | 提供面向 **ISO 26262**、**IEC 61508**、**EN 50128** 的需求追溯矩阵、架构安全手册、测试覆盖率与合规证据包 |
| **安全响应与技术支持 SLA** | 社区 GitHub Issues 尽力响应；遵循 [SECURITY.md](../SECURITY.md) 漏洞披露流程 | 专属工程团队 SLA 支持（7×24 / 工作日响应分级）、CVE 私有预警、现场/远程联调支持 |

---

## English Summary

| Capability | Community Edition (`GPL-2.0-only`) | Commercial / Enterprise Edition (`LicenseRef-Hyper1-Commercial`) |
| --- | --- | --- |
| **Distribution Rights** | Open-source under `GPL-2.0-only` | Proprietary / closed-source distribution & OEM bundling |
| **Core Kernel Crates** | `taichu-config`, `taichu-arch`, `taichu-core`, `taichu-dm`, `taichu-kernel`, `taichu-bench` | Full core crates + LTS security backports & proprietary enhancements |
| **Board Presets & BSPs** | Tested presets (`qemu-virt`, `atk-dlrk3588`) | Custom SoC BSP bring-up, proprietary peripheral ACLs & secure boot integration |
| **Taichu Studio (Web UI / MCP / CLI)** | Free for personal, academic & non-commercial evaluation | Commercial team seats, OEM distribution & white-label customization |
| **Safety Certification Packs** | Not included | ISO 26262 / IEC 61508 / EN 50128 traceability & compliance artifact packages |
| **Support & SLA** | Best-effort via community GitHub Issues | Dedicated engineering SLA, private CVE advisories & integration consulting |

如需获取商业版评估或报价，请联系唐先生（[tangzhongp@qq.com](mailto:tangzhongp@qq.com)）或提交 [商业授权咨询表单](../.github/ISSUE_TEMPLATE/commercial_inquiry.md)。
