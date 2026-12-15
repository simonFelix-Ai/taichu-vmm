# Changelog

All notable changes to **Taichu** are documented in this file.

---

## [Unreleased]

### Migration to 太初 (Taichu)

- Update crate paths, CLI names, image tags and bundle filenames to the `taichu-` prefix. Rebuild the SDK, Studio and guest images together before running board checks.
- Use `TAICHU_*` environment variables and the `X-Taichu-Board` request header for external integrations. Existing configuration signatures, device-tree compatibility strings and the `.h1cfg` format are unchanged.

### Initial public source tree

- Build the ARM64 EL2 kernel and run its boot checks on QEMU virt.
- Configure QEMU virt and ATK-DLRK3588 in Studio, validate resource assignments and export deployment files.
- Build Linux, FreeRTOS and ThreadX guest components and run RK3588 checks from RAM.
- Package offline source, SDK and Studio bundles with the delivery scripts.
