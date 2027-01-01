// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use taichu_config::boot::{
    KernelProfile, CAN1_BASE, CAN1_IRQ, MODEL_INITRD_CAPACITY, MODEL_RAM_BASE, MODEL_RAM_SIZE,
};
use taichu_config::presets::qemu_smoke_preset;
use taichu_config::{
    atk_dlrk3588_preset, qemu_dual_os_preset, qemu_virt_preset, validate_config, MemAttr,
    MemoryRegion, PassthroughDevice, PciPassthroughConfig, SysRegAcl,
};

fn can1() -> PassthroughDevice {
    PassthroughDevice {
        name: "can1-pio".into(),
        compatible: "rockchip,can-2.0".into(),
        mmio_regions: vec![MemoryRegion::mmio("can1", CAN1_BASE, 0x1000)],
        irqs: vec![CAN1_IRQ],
        sys_reg_acls: Vec::new(),
    }
}

#[test]
fn smmu_description_and_stream_ids_do_not_authorize_assignment() {
    let cfg = qemu_smoke_preset();
    assert!(cfg.platform.smmu.is_some());
    assert!(validate_config(&cfg).is_valid());
    assert_eq!(KernelProfile::QemuSmoke.check_assignments(&cfg), Ok(()));
    assert!(KernelProfile::QemuSmoke
        .check_assignments(&qemu_virt_preset())
        .is_err());
    let mut pci = cfg.clone();
    pci.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "00:03.0".into(),
        vbdf: None,
        description: "test".into(),
        iommu_stream_ids: vec![5],
        irqs: vec![],
    });
    assert!(KernelProfile::QemuSmoke.check_assignments(&pci).is_err());
    let mut direct = cfg.clone();
    direct.vms[1].passthrough_devices.push(can1());
    assert!(KernelProfile::QemuSmoke.check_assignments(&direct).is_err());
    let mut irq = cfg;
    irq.vms[0].extra_irqs.push(91);
    assert!(KernelProfile::QemuSmoke.check_assignments(&irq).is_err());
}

#[test]
fn physical_windows_are_checked_independently_of_declared_ram() {
    let policy = KernelProfile::DualOs;
    let cfg = qemu_dual_os_preset();
    assert_eq!(policy.check_assignments(&cfg), Ok(()));
    for (pa, size) in [
        (0x0905_0000, 0x1000), // controller registers
        (0x4200_0000, 0x1000), // EL2 table pool
        (0x6fff_f000, 0x2000), // intersects IVSHMEM
        (0x7600_0000, 0x1000), // dynamic slot
        (u64::MAX - 4095, 0x1000),
    ] {
        let mut bad = cfg.clone();
        let r = MemoryRegion::ram("additional", pa, size);
        bad.platform.ram_regions.push(r.clone());
        bad.vms[0].memory.push(r);
        assert!(policy.check_assignments(&bad).is_err(), "{pa:#x}");
    }
    for pa in [0, 0x0905_0000, 0x7000_1000, 0x7200_0000, 0x7600_0000] {
        let mut bad = cfg.clone();
        bad.ivshmem_channels[0].phys_addr = pa;
        assert!(policy.check_assignments(&bad).is_err(), "{pa:#x}");
    }
    let mut bad = qemu_smoke_preset();
    bad.vms[0].memory[0].attr = MemAttr::Device;
    assert!(KernelProfile::QemuSmoke.check_assignments(&bad).is_err());
}

#[test]
fn dual_os_payloads_must_resolve_to_private_ram_before_el2_reads_them() {
    let policy = KernelProfile::DualOs;
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[0].os_images.dtb_entry_ipa += 0x1000;
    assert!(policy.check_assignments(&cfg).is_err());
    cfg.vms[0].os_images.dtb_load_pa += 0x1000;
    assert_eq!(policy.check_assignments(&cfg), Ok(()));
    cfg.vms[0].os_images.ramdisk_size = u64::MAX;
    assert!(policy.check_assignments(&cfg).is_err());
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[1].vcpu_affinity = vec![3];
    assert!(policy.check_assignments(&cfg).is_err());
}

#[test]
fn linux_boot_reservations_must_be_disjoint_even_when_each_fits_in_ram() {
    let policy = KernelProfile::DualOs;
    let mut cfg = qemu_dual_os_preset();
    let images = &mut cfg.vms[0].os_images;
    images.dtb_load_pa = images.kernel_load_pa + images.kernel_size;
    images.dtb_entry_ipa = images.dtb_load_pa;
    images.ramdisk_load_pa = images.dtb_load_pa + images.dtb_size;
    images.ramdisk_entry_ipa = images.ramdisk_load_pa;
    let (kernel, dtb, ramdisk) = (
        images.kernel_load_pa,
        images.dtb_load_pa,
        images.ramdisk_load_pa,
    );
    assert_eq!(policy.check_assignments(&cfg), Ok(()));
    for (dtb, ramdisk) in [(dtb - 4, ramdisk), (dtb, kernel), (dtb, ramdisk - 4)] {
        let mut bad = cfg.clone();
        let l = &mut bad.vms[0].os_images;
        l.dtb_load_pa = dtb;
        l.dtb_entry_ipa = dtb;
        l.ramdisk_load_pa = ramdisk;
        l.ramdisk_entry_ipa = ramdisk;
        assert!(validate_config(&bad).is_valid());
        assert_eq!(
            policy.check_assignments(&bad),
            Err("overlapping Linux boot payload reservations")
        );
    }
}

#[test]
fn qualification_allows_only_can1_pio_and_limits_model_ram_to_linux() {
    let mut cfg = atk_dlrk3588_preset();
    let policy = KernelProfile::Rk3588Qualification;
    assert_eq!(KernelProfile::DualOs.check_assignments(&cfg), Ok(()));
    cfg.platform.gic.max_spi_irq = 511;
    cfg.vms[1].passthrough_devices.push(can1());
    assert!(validate_config(&cfg).is_valid());
    assert_eq!(policy.check_assignments(&cfg), Ok(()));
    assert!(KernelProfile::DualOs.check_assignments(&cfg).is_err());
    for invalid in 0..10 {
        let mut bad = cfg.clone();
        let dev = &mut bad.vms[1].passthrough_devices[0];
        match invalid {
            0 => dev.mmio_regions[0].host_pa += 0x1000,
            1 => dev.mmio_regions[0].guest_ipa += 0x1000,
            2 => dev.mmio_regions[0].size += 0x1000,
            3 => dev.mmio_regions[0].attr = MemAttr::NormalWriteBack,
            4 => dev.irqs[0] += 1,
            5 => bad.vms[0].passthrough_devices.push(can1()),
            6 => dev.mmio_regions[0].read_only = true,
            7 => dev.sys_reg_acls.push(SysRegAcl {
                name: "unexpected register".into(),
                reg_addr: CAN1_BASE,
                write_mask: 1,
                set_only_mask: 0,
                clear_only_mask: 0,
                cache_value: 0,
            }),
            8 => dev.compatible = "other".into(),
            _ => bad.vms[1].passthrough_devices.push(can1()),
        }
        assert!(policy.check_assignments(&bad).is_err());
    }

    let model_ram = MemoryRegion::ram("linux-model-ram", MODEL_RAM_BASE, MODEL_RAM_SIZE);
    cfg.platform.ram_regions.push(model_ram.clone());
    cfg.vms[0].memory.push(model_ram.clone());
    assert!(policy.check_assignments(&cfg).is_err());
    let workloads = KernelProfile::Rk3588Workloads;
    // A standard-image ramdisk is never the one loaded by the model script.
    assert!(workloads.check_assignments(&cfg).is_err());
    let images = &mut cfg.vms[0].os_images;
    images.ramdisk_load_pa = MODEL_RAM_BASE;
    images.ramdisk_entry_ipa = MODEL_RAM_BASE;
    images.ramdisk_size = MODEL_INITRD_CAPACITY;
    assert_eq!(workloads.check_assignments(&cfg), Ok(()));
    let mut bad = cfg.clone();
    bad.vms[0].os_images.ramdisk_size += 1;
    assert!(workloads.check_assignments(&bad).is_err());
    let mut bad = cfg.clone();
    bad.vms[0].memory.last_mut().unwrap().size -= 4096;
    assert!(workloads.check_assignments(&bad).is_err());
    cfg.vms[0].memory.pop();
    cfg.vms[1].memory.push(model_ram);
    assert!(workloads.check_assignments(&cfg).is_err());
}
