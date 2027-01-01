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
fn smoke_entry_must_translate_to_a_complete_rwx_private_page() {
    for (profile, mut cfg) in [
        (KernelProfile::QemuSmoke, qemu_smoke_preset()),
        (KernelProfile::Rk3588Smoke, atk_dlrk3588_preset()),
    ] {
        // EL2 installs the embedded guest through the IPA translation,
        // independently of the staged kernel_load_pa and kernel_size.
        let vm = &mut cfg.vms[0];
        vm.one_to_one_map = false;
        vm.memory[0].guest_ipa = 0x1_0000_0000;
        let end = vm.memory[0].guest_end().unwrap();
        vm.os_images.kernel_entry_ipa = end - 4096;
        assert!(validate_config(&cfg).valid);
        assert_eq!(profile.check_assignments(&cfg), Ok(()));

        for entry in [end, end - 4, cfg.ivshmem_channels[0].phys_addr] {
            let mut invalid = cfg.clone();
            invalid.vms[0].os_images.kernel_entry_ipa = entry;
            assert!(validate_config(&invalid).valid);
            assert!(
                profile.check_assignments(&invalid).is_err(),
                "{profile:?} {entry:#x}"
            );
        }
        for attr in [MemAttr::NormalWriteBack, MemAttr::NormalNonCacheable] {
            let mut invalid = cfg.clone();
            let region = &mut invalid.vms[0].memory[0];
            region.attr = attr;
            region.read_only = attr == MemAttr::NormalWriteBack;
            assert!(validate_config(&invalid).valid);
            assert!(
                profile.check_assignments(&invalid).is_err(),
                "{profile:?} {attr:?}"
            );
        }
    }
}

#[test]
fn smoke_guest_can_probe_its_uart_pci_function_and_first_doorbell() {
    for (profile, cfg) in [
        (KernelProfile::QemuSmoke, qemu_smoke_preset()),
        (KernelProfile::Rk3588Smoke, atk_dlrk3588_preset()),
    ] {
        let reject = |bad: &taichu_config::HyperSystemConfig| {
            assert!(validate_config(bad).valid);
            assert!(profile.check_assignments(bad).is_err());
        };
        let mut bad = cfg.clone();
        bad.vms[0].virtual_pl011 = false;
        reject(&bad);
        let mut bad = cfg.clone();
        bad.vms[0].vcpu_affinity.swap(0, 1);
        reject(&bad);
        let mut bad = cfg.clone();
        bad.ivshmem_channels[0].peers.swap(0, 1);
        reject(&bad);
        let mut bad = cfg.clone();
        bad.platform.uart.base_addr += 4096;
        reject(&bad);
        let mut bad = cfg.clone();
        bad.ivshmem_channels[0].peers.pop();
        reject(&bad);
        bad.ivshmem_channels.clear();
        reject(&bad);
        let mut bad = cfg.clone();
        bad.ivshmem_channels[0].peers[0].bdf = "00:03.0".into();
        reject(&bad);
        // The probe is an absolute ECAM read, independent of the BDF spelling.
        bad.ivshmem_channels[0].peers[0].bdf = "0x10".into();
        assert_eq!(profile.check_assignments(&bad), Ok(()));
    }
}

#[test]
fn dual_os_reserves_both_runtime_slots_even_before_cpu3_has_a_guest() {
    let mut cfg = qemu_dual_os_preset();
    let policy = KernelProfile::DualOs;
    cfg.platform
        .ram_regions
        .push(MemoryRegion::mmio("io", 0x79ff_f000, 4096));
    assert!(policy.check_assignments(&cfg).is_err());
    cfg.platform.ram_regions.pop();
    cfg.platform.cpu_count = 3;
    cfg.platform.cpu_mpidrs.truncate(3);
    assert!(validate_config(&cfg).valid);
    assert!(policy.check_assignments(&cfg).is_err());
    let mut cfg = qemu_dual_os_preset();
    cfg.platform.ram_regions[0].size = 0x3600_0000;
    assert!(validate_config(&cfg).valid);
    assert!(policy.check_assignments(&cfg).is_err());
    cfg.platform
        .ram_regions
        .push(MemoryRegion::ram("slot3", 0x7600_0000, 0x0400_0000));
    assert_eq!(policy.check_assignments(&cfg), Ok(()));
    cfg.platform.ram_regions[1].read_only = true;
    assert!(policy.check_assignments(&cfg).is_err());
    cfg.platform.ram_regions[1].read_only = false;
    cfg.hypervisor_reserved_ram
        .push(MemoryRegion::ram("EL2", 0x79ff_f000, 4096));
    assert!(validate_config(&cfg).valid);
    assert!(policy.check_assignments(&cfg).is_err());
}

#[test]
fn writable_memory_cannot_be_allocated_in_a_read_only_platform_bank() {
    let mut cfg = qemu_smoke_preset();
    cfg.platform.ram_regions[0].read_only = true;
    assert!(KernelProfile::QemuSmoke.check_assignments(&cfg).is_err());
    cfg.vms[0].memory[0].host_pa = 0x4010_0000;
    let report = taichu_config::auto_fix_config(&mut cfg);
    assert!(!report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.vms[0].memory[0].host_pa, 0x4010_0000);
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
