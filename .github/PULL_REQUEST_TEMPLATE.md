## Summary

Describe what this PR changes and why.

## Related Issues

Closes #

## Verification Checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --workspace`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo check -p taichu-config --no-default-features`
- [ ] `cargo check -p taichu-core --target aarch64-unknown-none-softfloat`
- [ ] `./scripts/run_qemu.sh --build` (if EL2 kernel/arch/core/config touched)

## Governance & Licensing

- [ ] Every commit includes a `Signed-off-by:` line (`git commit -s`, DCO).
- [ ] I agree to the Dual-License Contributor License Agreement in `CONTRIBUTING.md`.
- [ ] New `.rs` / `.S` files under `vmm/` carry the required SPDX license header.
- [ ] No absolute local host paths or third-party proprietary names were introduced.
