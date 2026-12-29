# Security Policy

## 1. Security Scope (EL2 Trusted Computing Base)

**Taichu** is a bare-metal ARMv8-A EL2 Type-1 Hypervisor designed for mixed-criticality isolation. We treat vulnerabilities affecting the EL2 Trusted Computing Base (TCB) and host tooling boundary with highest priority, including:

- **EL2 Privilege & Isolation Boundaries (`taichu-arch`, `taichu-core`, `taichu-kernel`)**:
  - Stage-1 / Stage-2 MMU page-table isolation escapes, improper TLBI invalidation, or memory-zeroing bypasses;
  - Exception vector (`VBAR_EL2`), `TrapFrame` context save/restore, or `unsafe` assembly/register handling flaws;
  - `VdevBus` MMIO dispatch, CRU/PMUCRU ACL bypasses, vGICv3 interrupt injection/routing flaws, SMMUv3 isolation bypasses, vPSCI or SMCCC Hypercall validation issues.
- **Dom0 Device Model & Configuration (`taichu-dm`, `taichu-config`)**:
  - Split-Virtqueue descriptor validation / GPA-to-HVA bounds escapes;
  - `.h1cfg` binary codec parser panics, integer overflows, or CRC32 verification bypasses.
- **Taichu Studio (`taichu-studio`)**:
  - HTTP REST API, CLI, or MCP server input validation, path traversal, or command execution flaws.

---

## 2. Responsible Disclosure

**Please do NOT report security vulnerabilities via public GitHub Issues or Pull Requests.**

Send vulnerability reports privately to:

- Mr. Tang ([tangzhongp@qq.com](mailto:tangzhongp@qq.com))

Please include:
1. Affected crate(s), file path(s), and commit/version (`v0.1.0`, etc.);
2. Technical description and impact (e.g., Guest-to-EL2 escape, cross-VM data leak, DoS);
3. Minimal reproduction steps or Proof-of-Concept (QEMU configuration, `.h1cfg`, or test case).

---

## 3. Response & Remediation SLA

| Milestone | Target SLA |
| --- | --- |
| **Initial Acknowledgment** | Within **2 business days** (48 hours) |
| **Triage & Severity Assessment** | Within **5 business days** |
| **Fix & Coordinated Disclosure Plan** | Target **30 days** for Critical/High EL2 TCB vulnerabilities (commercial LTS customers receive advance private advisories per SLA) |

We appreciate responsible disclosure and will credit reporters in security advisories unless anonymity is requested.
