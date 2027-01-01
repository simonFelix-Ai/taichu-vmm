// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use std::path::{Path, PathBuf};

#[path = "src/profile.rs"]
mod profile;

use taichu_config::boot::{
    CAN1_BASE, CAN1_IRQ, MODEL_INITRD_CAPACITY, MODEL_RAM_BASE, MODEL_RAM_SIZE,
};
use taichu_config::{
    encode_h1cfg, presets::rk3588_dual_os_preset, qemu_dual_os_preset, validate_config,
    HyperSystemConfig, MemoryRegion, VmOsImages,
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
    let mut cfg = rk3588_dual_os_preset();
    if dual_os {
        if std::env::var_os("CARGO_FEATURE_RK3588_QUAL").is_some() {
            cfg.boot_metadata.load_path = "taichu-rk3588-qual.img".into();
            cfg.platform.gic.max_spi_irq = 511;
            cfg.vms[1]
                .passthrough_devices
                .push(taichu_config::PassthroughDevice {
                    name: "can1-pio".into(),
                    compatible: "rockchip,can-2.0".into(),
                    mmio_regions: vec![MemoryRegion::mmio("can1", CAN1_BASE, 0x1000)],
                    irqs: vec![CAN1_IRQ], // Rockchip DT SPI 342 plus the GIC SPI base.
                    sys_reg_acls: Vec::new(),
                });
            if std::env::var_os("CARGO_FEATURE_RK3588_WORKLOADS").is_some() {
                let ram = MemoryRegion::ram("linux-model-ram", MODEL_RAM_BASE, MODEL_RAM_SIZE);
                cfg.boot_metadata.load_path = "taichu-rk3588-workloads.img".into();
                cfg.platform.ram_regions.push(ram.clone());
                cfg.vms[0].memory.push(ram);
                // Linux model RAM covers both default virtual PCI windows.
                // Place the ECAM and IVSHMEM doorbells immediately above it.
                let ecam = MODEL_RAM_BASE + MODEL_RAM_SIZE;
                let size = taichu_config::HardwarePlatform::DEFAULT_ECAM_SIZE;
                cfg.platform.pci_ranges.push(taichu_config::PciHostRange {
                    bus_start: 0,
                    bus_end: 15,
                    cfg_base: ecam,
                    cfg_size: size,
                    apb_base: 0,
                    apb_size: 0,
                    bar_spaces: vec![MemoryRegion::mmio("ivshmem-bar0", ecam + size, 0x1000)],
                    bridge_bdfs: Vec::new(),
                });
                let images = &mut cfg.vms[0].os_images;
                images.ramdisk_load_pa = MODEL_RAM_BASE;
                images.ramdisk_entry_ipa = MODEL_RAM_BASE;
                images.ramdisk_size = MODEL_INITRD_CAPACITY;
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
    println!("cargo:rerun-if-changed=src/profile.rs");
    println!("cargo:rerun-if-changed=../taichu-config/src/presets.rs");
    println!("cargo:rerun-if-changed=../taichu-config/src/codec.rs");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_DUAL_OS");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588_QUAL");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_RK3588_WORKLOADS");
    println!("cargo:rerun-if-env-changed=TAICHU_RK3588_QUAL_PAYLOAD_DIR");

    let dual_os = std::env::var_os("CARGO_FEATURE_DUAL_OS").is_some();
    let cfg = if std::env::var_os("CARGO_FEATURE_RK3588").is_some() {
        build_rk3588_config(dual_os)
    } else if dual_os {
        qemu_dual_os_preset()
    } else {
        let mut cfg = taichu_config::presets::qemu_smoke_preset();
        if cfg!(feature = "qemu-ipa48") {
            // Exercise L0 without requiring a 512 GiB host RAM bank. The second
            // partition and the low emulated MMIO addresses stay unchanged.
            let vm = &mut cfg.vms[0];
            vm.one_to_one_map = false;
            vm.memory[0].guest_ipa += 1 << 39;
            vm.os_images.kernel_entry_ipa += 1 << 39;
            vm.os_images.dtb_entry_ipa += 1 << 39;
        }
        cfg
    };
    let report = validate_config(&cfg);
    assert!(
        report.valid,
        "compile-time boot config validation failed: {:?}",
        report.diagnostics
    );

    profile::PROFILE
        .check_assignments(&cfg)
        .expect("unsupported boot assignment");
    let blob = encode_h1cfg(&cfg).expect("compile-time encode_h1cfg");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("boot.h1cfg"), &blob).expect("write OUT_DIR/boot.h1cfg");
}
