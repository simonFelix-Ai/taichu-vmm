// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use std::path::{Path, PathBuf};

use taichu_config::{
    atk_dlrk3588_preset, encode_h1cfg, qemu_dual_os_preset, qemu_virt_preset, validate_config,
    HyperSystemConfig, MemoryRegion, SysRegAcl, VmOsImages,
};

// EL2 must be able to restore every byte of each Linux payload. A file that
// exceeds its reserved range may boot once but would be truncated on restart.
fn validate_linux_payloads(images: &VmOsImages, directory: &Path) {
    for (name, capacity) in [
        ("Image", images.kernel_size),
        ("linux-guest-test.dtb", images.dtb_size),
        ("initramfs-test.cpio.gz", images.ramdisk_size),
    ] {
        let path = directory.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let file = path
            .metadata()
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        let bytes = file.len();
        assert!(
            file.is_file() && (1..=capacity).contains(&bytes),
            "{name} must be a non-empty file within its {capacity}-byte reservation (got {bytes})"
        );
    }
}

fn build_rk3588_config(dual_os: bool) -> HyperSystemConfig {
    let mut cfg = atk_dlrk3588_preset();
    if dual_os {
        if std::env::var_os("CARGO_FEATURE_RK3588_QUAL").is_some() {
            cfg.boot_metadata.load_path = "taichu-rk3588-qual.img".into();
            cfg.platform.gic.max_spi_irq = 511;
            cfg.vms[1]
                .passthrough_devices
                .push(taichu_config::PassthroughDevice {
                    name: "can1-pio".into(),
                    compatible: "rockchip,can-2.0".into(),
                    mmio_regions: vec![MemoryRegion::mmio("can1", 0xfea6_0000, 0x1000)],
                    irqs: vec![374], // Rockchip DT SPI 342 plus the GIC SPI base.
                    sys_reg_acls: Vec::new(),
                });
            if std::env::var_os("CARGO_FEATURE_RK3588_WORKLOADS").is_some() {
                let ram = MemoryRegion::ram("linux-model-ram", 0x8000_0000, 0x5000_0000);
                cfg.boot_metadata.load_path = "taichu-rk3588-workloads.img".into();
                cfg.platform.ram_regions.push(ram.clone());
                cfg.vms[0].memory.push(ram);
            } else if let Some(dir) = std::env::var_os("TAICHU_RK3588_QUAL_PAYLOAD_DIR") {
                validate_linux_payloads(&cfg.vms[0].os_images, Path::new(&dir));
            }
        }
    } else {
        cfg.hypervisor_reserved_ram.truncate(1);
        cfg.boot_metadata.load_path = "taichu-rk3588.img".into();
        let demo = &mut cfg.vms[0];
        demo.vcpu_count = 1;
        demo.vcpu_affinity.truncate(1);
        demo.os_images = VmOsImages {
            os_name: "Embedded EL1 verification guest".into(),
            kernel_load_pa: 0x5008_0000,
            kernel_entry_ipa: 0x5008_0000,
            kernel_size: 0x1000,
            ..VmOsImages::default()
        };
    }
    cfg
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ld_path = manifest_dir.join("aarch64-qemu.ld");
    println!("cargo:rustc-link-arg=-T{}", ld_path.display());
    println!("cargo:rustc-link-arg=-z");
    println!("cargo:rustc-link-arg=max-page-size=4096");
    println!("cargo:rerun-if-changed={}", ld_path.display());
    println!("cargo:rerun-if-changed=../taichu-config/src/presets.rs");
    println!("cargo:rerun-if-changed=../taichu-config/src/codec.rs");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_DUAL_OS");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588_QUAL");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588_WORKLOADS");
    println!("cargo:rerun-if-env-changed=TAICHU_RK3588_QUAL_PAYLOAD_DIR");

    let dual_os = std::env::var_os("CARGO_FEATURE_DUAL_OS").is_some();
    let mut cfg = if std::env::var_os("CARGO_FEATURE_RK3588").is_some() {
        build_rk3588_config(dual_os)
    } else if dual_os {
        qemu_dual_os_preset()
    } else {
        qemu_virt_preset()
    };
    cfg.default_sys_reg_acl.push(SysRegAcl {
        name: "VIRT_SYSCFG_CTL".into(),
        reg_addr: 0x0906_0000,
        write_mask: 0x0000_FFFF,
        set_only_mask: 0,
        clear_only_mask: 0,
        cache_value: 0,
    });
    let report = validate_config(&cfg);
    assert!(
        report.valid,
        "compile-time boot config validation failed: {:?}",
        report.diagnostics
    );

    let blob = encode_h1cfg(&cfg).expect("compile-time encode_h1cfg");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("boot.h1cfg"), &blob).expect("write OUT_DIR/boot.h1cfg");
}
