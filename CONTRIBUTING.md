# Contributing to Taichu

Thank you for your interest in contributing to **Taichu**! Please follow the workflow, code quality checklist, DCO sign-off, and Dual-License Contributor License Agreement (CLA) requirements below before opening a Pull Request.

---

## 1. Contribution Workflow

1. Fork the repository and create a topic branch from `main` (e.g. `feat/vgic-lpi`, `fix/mmu-unmap`).
2. Keep changes focused and well-scoped; follow formatting rules in [rustfmt.toml](rustfmt.toml) (`edition = "2021"`, `max_width = 100`).
3. Include the appropriate SPDX header in new files under `vmm/` (`GPL-2.0-only OR LicenseRef-Hyper1-Commercial` for the VMM and guest sources).
4. Run the full verification checklist locally before pushing.
5. Sign off every commit (`git commit -s`) and submit a Pull Request using [`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md).

---

## 2. Coding & Testing Checklist

All Pull Requests targeting Rust crates must pass the following checks cleanly:

```bash
# Run formatting, workspace tests, Clippy, no_std and AArch64 checks in the SDK
./scripts/docker-env.sh test

# Build the kernel and verify EL2 -> EL1 boot and telemetry in QEMU
./scripts/docker-env.sh qemu
```

For `unsafe` Rust or AArch64 inline/global assembly in `taichu-arch`, `taichu-core`, or `taichu-kernel`, every `unsafe` block must include a concise `// SAFETY:` comment explaining the upheld hardware/memory invariants.

---

## 3. Developer Certificate of Origin (DCO)

Every commit submitted to this repository **must** include a `Signed-off-by` line certifying that you have the right to submit the contribution under the project's licensing terms:

```bash
git commit -s -m "feat(core): description of change"
```

By adding `Signed-off-by: Your Name <your.email@example.com>`, you certify the [Developer Certificate of Origin (DCO v1.1)](https://developercertificate.org/).

---

## 4. Dual-License Contributor License Agreement (CLA)

Because **Taichu** is distributed under an Open-Core dual-license model (`GPL-2.0-only OR LicenseRef-Hyper1-Commercial` for core crates — see [COMMERCIAL_LICENSE.md](COMMERCIAL_LICENSE.md)):

By submitting a Pull Request or patch to this repository, you agree to grant the Taichu Project maintainers a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright and patent license to use, reproduce, modify, sublicense, and distribute your contribution under **both**:

1. **`GPL-2.0-only`** (for open-source community releases of the core crates); and
2. **`LicenseRef-Hyper1-Commercial`** (allowing upstream maintainers to continue offering commercial licenses, proprietary BSP integrations, and safety certification deliverables).

You retain copyright to your original contributions. If you are contributing on behalf of an employer, please confirm that your employer authorizes this dual-license grant.

---

## 5. Community Standards

All participants are expected to uphold our [Code of Conduct](CODE_OF_CONDUCT.md).
