# 太初 商业授权指南 (Commercial Licensing Guide)

**太初** 采用 **Open-Core（开源内核 + 商业套件）** 与 **双授权（Dual-Licensing）** 模式，兼顾开源社区透明度与企业级闭源交付、专属硬件板卡支持及功能安全认证诉求。

---

## 1. 授权结构总览

| 组件范围 | 包含 Crate / 目录 | 授权协议 (`SPDX`) | 适用场景 |
| --- | --- | --- | --- |
| **太初 核心虚拟化引擎** | `taichu-config`、`taichu-arch`、`taichu-core`、`taichu-dm`、`taichu-kernel`、`taichu-bench` | `GPL-2.0-only OR LicenseRef-Hyper1-Commercial` | 开源/评估使用 `GPL-2.0-only`；闭源商业产品分发、私有 BSP 集成或功能安全认证需获取商业授权 |
| **太初 Studio 工具链与前端** | 独立发布的 `taichu-studio` | `LicenseRef-Hyper1-Commercial` | 个人学习、学术研究及非商业评估免费；商业团队生产、OEM 交付及定制化集成需购买席位或企业授权 |

完整 GPLv2 许可证原文请参阅仓库根目录 [LICENSE](LICENSE)；社区版与商业版/企业版功能对比请参阅 [EDITION_MATRIX.md](https://github.com/simonFelix-Ai/taichu-vmm/blob/main/docs/EDITION_MATRIX.md)。

---

## 2. 核心 Crate 双授权说明 (`GPL-2.0-only OR LicenseRef-Hyper1-Commercial`)

### 2.1 社区版授权 (`GPL-2.0-only`)

在遵循 GNU General Public License v2.0（仅 v2 版本）的前提下，您可以自由使用、修改和分发上述 6 个核心 Crate，用于：

- 开源项目开发、学术研究与技术原型验证；
- 在严格履行 GPLv2 传染性条款（向最终用户公开完整衍生源代码与构建脚本）的前提下构建嵌入式系统。

### 2.2 商业授权 (`LicenseRef-Hyper1-Commercial`)

如您的业务属于以下任意情形，必须提前向 太初 官方申请并签署商业授权协议：

1. **闭源或专有产品分发**：在商业设备、汽车域控、工业控制器或边缘设备中集成 太初 内核或衍生代码，且不希望受 GPLv2 开源义务约束；
2. **专有硬件 BSP 与驱动集成**：将闭源 SoC BSP、安全启动链、私有 SMMU/GIC/外设适配代码与 太初 链接或打包分发；
3. **功能安全认证交付物**：需要针对 **ISO 26262**（汽车）、**IEC 61508**（工业）或 **EN 50128**（轨交）的追溯矩阵、工具链资质证据、静态分析报告与审计文档包。

---

## 3. 太初 Studio 与 Web UI 授权 (`LicenseRef-Hyper1-Commercial`)

自仓库拆分起，Studio 服务端、CLI、MCP 与 Web 界面作为闭源商业软件单独发行。历史版本适用发布时的许可。企业试用请联系作者确认范围和期限。

- **个人 / 学术 / 非商业评估**：允许免费下载、本地运行与非营利性技术评估；
- **商业生产与 OEM 交付**：企业研发团队生产使用、随商用硬件设备 OEM 预装或二次白标集成，须购买按席位（Seat）或按项目/企业的商业授权。

---

## 4. 商业授权咨询与联系渠道

- **商业授权咨询**：唐先生（[tangzhongp@qq.com](mailto:tangzhongp@qq.com)）
- **GitHub 商业询盘模板**：请通过本仓库的 [商业授权与企业咨询表单](https://github.com/simonFelix-Ai/taichu-vmm/blob/main/.github/ISSUE_TEMPLATE/commercial_inquiry.md) 提交您的目标芯片平台、产品行业、预期部署规模与功能安全/SLA 需求。

---

## English Summary

**Taichu** uses a dual-license Open-Core model:

- **Core Hypervisor & Tooling Crates** (`taichu-config`, `taichu-arch`, `taichu-core`, `taichu-dm`, `taichu-kernel`, `taichu-bench`) are dual-licensed under **`GPL-2.0-only OR LicenseRef-Hyper1-Commercial`**:
  - **`GPL-2.0-only`** covers open-source projects, academic research, and evaluation under standard GPLv2 terms.
  - **`LicenseRef-Hyper1-Commercial`** is required for closed-source/proprietary product distribution, proprietary BSP integration, or safety certification artifact packages (ISO 26262 / IEC 61508 / EN 50128).
- **Taichu Studio & Web UI** are distributed separately as proprietary software under **`LicenseRef-Hyper1-Commercial`**:
  - Free for personal, academic, and non-commercial evaluation.
  - A commercial seat or enterprise/OEM license is required for production, OEM bundling, or commercial team usage.

For commercial licensing inquiries, OEM agreements, or custom BSP / certification packages, email Mr. Tang at [tangzhongp@qq.com](mailto:tangzhongp@qq.com) or open an issue using [`.github/ISSUE_TEMPLATE/commercial_inquiry.md`](https://github.com/simonFelix-Ai/taichu-vmm/blob/main/.github/ISSUE_TEMPLATE/commercial_inquiry.md).
