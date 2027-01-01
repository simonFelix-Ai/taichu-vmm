// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use taichu_config::{
    auto_fix_config, boot::KernelProfile, compile_dts_to_dtb, qemu_dual_os_preset,
    qemu_virt_preset, render_vm_dts, validate_config, HyperSystemConfig, MemoryRegion,
    PassthroughDevice, PciPassthroughConfig,
};

fn assert_error(cfg: &HyperSystemConfig, code: &str) {
    let report = validate_config(cfg);
    assert!(
        !report.valid && report.diagnostics.iter().any(|d| d.code == code),
        "expected {code}, got {report:?}"
    );
}

fn assert_stable(cfg: &mut HyperSystemConfig) {
    let original = cfg.clone();
    let report = auto_fix_config(cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(report.fixed_count, 0, "{report:?}");
    assert_eq!(*cfg, original);
}

#[test]
fn vm_ids_must_fit_the_one_based_runtime_vmid() {
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[0].id = u16::MAX - 1;
    cfg.vms[1].id = 0;
    assert_stable(&mut cfg);

    cfg.vms[0].id = u16::MAX;
    assert_error(&cfg, "VM_ID_OUT_OF_RANGE");
    let report = auto_fix_config(&mut cfg);
    assert_eq!(report.fixed_count, 1);
    assert_eq!(cfg.vms[1].id, 0);
    assert_stable(&mut cfg);
}

#[test]
fn shared_ipa_applies_only_to_attached_peers_with_explicit_backing() {
    let mut cfg = qemu_dual_os_preset();
    let shared = cfg.ivshmem_channels[0].phys_addr;
    let rtos = &mut cfg.vms[1];
    rtos.one_to_one_map = false;
    rtos.memory[0].guest_ipa = shared;
    rtos.os_images.kernel_entry_ipa = shared;

    let mut detached = cfg.clone();
    detached.ivshmem_channels[0].peers.pop();
    assert_stable(&mut detached);

    let mut automatic = cfg.clone();
    automatic.ivshmem_channels[0].phys_addr = 0;
    automatic.vms[1].memory[0].guest_ipa = 0;
    assert_stable(&mut automatic);

    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, shared);
    assert_eq!(KernelProfile::DualOs.check_assignments(&cfg), Ok(()));
    assert_stable(&mut cfg);
}

fn pcie_device() -> PassthroughDevice {
    PassthroughDevice {
        name: "pcie".into(),
        compatible: "vendor,pcie".into(),
        mmio_regions: vec![MemoryRegion::mmio("pcie-regs", 0xf000_0000, 0x1000)],
        irqs: vec![],
        sys_reg_acls: vec![],
    }
}

#[test]
fn passthrough_mmio_must_not_shadow_a_peers_shared_mapping() {
    let mut cfg = qemu_dual_os_preset();
    let mut dev = pcie_device();
    dev.mmio_regions[0].guest_ipa = cfg.ivshmem_channels[0].phys_addr + 0x1000;
    cfg.vms[0].passthrough_devices.push(dev);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn virtio_uses_per_vm_half_open_windows_including_implicit_bases() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].virtio_devices[0].mmio_base = None;
    cfg.vms[0].virtio_devices[1].mmio_base = Some(0x0a00_0200);
    cfg.vms[1].virtio_devices = cfg.vms[0].virtio_devices.clone();
    assert_stable(&mut cfg);

    for base in [0x0a00_0000, 0x0a00_0100, cfg.vms[0].memory[0].guest_ipa] {
        cfg.vms[0].virtio_devices[1].mmio_base = Some(base);
        assert_error(&cfg, "IPA_OVERLAP");
        auto_fix_config(&mut cfg);
        assert_eq!(cfg.vms[0].virtio_devices[0].mmio_base, None);
        assert_stable(&mut cfg);
    }

    cfg.vms[0].virtio_devices[1].mmio_base = Some(u64::MAX - 0x100);
    assert_error(&cfg, "VIRTIO_MMIO_OVERFLOW");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn ram_fallback_does_not_reuse_partially_occupied_platform_memory() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.ram_regions[0].size = 0x4000_0000;
    cfg.vms[0].memory[0] = MemoryRegion::ram("oversized", 0x4020_0000, 0x4000_0000);
    cfg.vms[1].memory[0].size = 0x1000_0000;
    assert_error(&cfg, "PA_OVERLAP");

    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert!(report
        .validation_after
        .diagnostics
        .iter()
        .any(|d| d.code == "MEM_OUTSIDE_PLATFORM_RAM"));
    assert_eq!(cfg.vms[0].memory[0].size, 0x4000_0000);
    assert_eq!(cfg.vms[1].memory[0].size, 0x1000_0000);
    assert_stable(&mut cfg);
}

#[test]
fn mixed_cpu_affinities_keep_exclusive_cores_when_capacity_is_available() {
    for shared in 0..2 {
        let mut cfg = qemu_virt_preset();
        cfg.vms[shared].exclusive_cpus = false;
        cfg.vms[1].vcpu_affinity = vec![1, 2];
        let exclusive = cfg.vms[1 - shared].vcpu_affinity.clone();
        assert_error(&cfg, "CPU_CORE_CONFLICT");
        auto_fix_config(&mut cfg);
        assert_eq!(cfg.vms[1 - shared].vcpu_affinity, exclusive);
        assert!(cfg.vms[1 - shared].exclusive_cpus);
        assert!(!cfg.vms[shared].exclusive_cpus);
        assert_stable(&mut cfg);
    }
}

#[test]
fn vm_dts_reserves_the_aggregate_pcie_node_name() {
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[0].passthrough_devices.push(pcie_device());
    cfg.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "00:03.0".into(),
        vbdf: None,
        description: "pcie endpoint".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    });
    assert!(validate_config(&cfg).valid);
    let dts = render_vm_dts(&cfg, &cfg.vms[0]);
    compile_dts_to_dtb(&dts).expect("passthrough and PCI endpoint nodes must be distinct");
}

#[test]
fn reserved_trap_windows_follow_the_actual_devices_attached_to_each_vm() {
    let mut cfg = qemu_virt_preset();
    let uart = cfg.platform.uart.base_addr;
    for base in [uart, 0xb000_0000, 0xb100_0000] {
        cfg.vms[0].virtio_devices[0].mmio_base = Some(base);
        assert_error(&cfg, "IPA_OVERLAP");
        auto_fix_config(&mut cfg);
        assert_stable(&mut cfg);
    }

    cfg.vms[0].virtual_pl011 = false;
    cfg.ivshmem_channels[0].peers.remove(0);
    for base in [uart, 0xb000_0000, 0xb100_0000] {
        cfg.vms[0].virtio_devices[0].mmio_base = Some(base);
        assert_stable(&mut cfg);
    }
}

#[test]
fn ram_relocation_preserves_direct_image_offsets_and_independent_staging_buffers() {
    for mut cfg in [qemu_dual_os_preset(), qemu_virt_preset()] {
        let before = cfg.vms[0].clone();
        let old_base = before.memory[0].host_pa;
        cfg.hypervisor_reserved_ram
            .push(MemoryRegion::ram("board-reserved", old_base, 0x200000));
        assert_error(&cfg, "PA_OVERLAP");

        auto_fix_config(&mut cfg);
        assert_stable(&mut cfg);
        let vm = &cfg.vms[0];
        let new_base = vm.memory[0].host_pa;
        assert_ne!(new_base, old_base);
        if before.os_images.kernel_load_pa < old_base {
            assert_eq!(vm.os_images, before.os_images);
        } else {
            assert_eq!(
                vm.os_images.kernel_load_pa - new_base,
                before.os_images.kernel_load_pa - old_base
            );
            assert_eq!(
                vm.os_images.dtb_load_pa - new_base,
                before.os_images.dtb_load_pa - old_base
            );
            assert_eq!(
                vm.os_images.ramdisk_load_pa - new_base,
                before.os_images.ramdisk_load_pa - old_base
            );
            assert_eq!(
                vm.os_images.kernel_entry_ipa,
                before.os_images.kernel_entry_ipa
            );
        }
    }
}

#[test]
fn vm_memory_dts_agrees_with_the_mapped_guest_address() {
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[0].memory[0].guest_ipa = 0x1_2000_0000;
    let dts = render_vm_dts(&cfg, &cfg.vms[0]);
    assert!(dts.contains("reg = <0x00000001 0x20000000 0x00000000 0x20000000>;"));
}

#[test]
fn effective_mmio_windows_must_fit_even_when_physical_regions_fit() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.uart.size = 0x100;
    cfg.platform.uart.base_addr = u64::MAX - 0xfff;
    // The virtual PL011 occupies a full page regardless of physical UART size.
    assert_error(&cfg, "VDEV_MMIO_OVERFLOW");
    cfg.platform.uart.base_addr -= 0x1000;
    assert_stable(&mut cfg);

    let mut cfg = qemu_virt_preset();
    cfg.platform.pci_ranges.push(taichu_config::PciHostRange {
        bus_start: 0,
        bus_end: 0,
        cfg_base: u64::MAX - 0xf_ffff,
        cfg_size: 0x1000,
        apb_base: 0,
        apb_size: 0,
        bar_spaces: vec![],
        bridge_bdfs: vec![],
    });
    assert_error(&cfg, "VDEV_MMIO_OVERFLOW");
    cfg.platform.pci_ranges[0].cfg_base -= 0x10_0000;
    assert_stable(&mut cfg);

    let mut cfg = qemu_virt_preset();
    cfg.default_sys_reg_acl.push(taichu_config::SysRegAcl {
        name: "last-page".into(),
        reg_addr: u64::MAX - 0x1003,
        write_mask: 1,
        set_only_mask: 0,
        clear_only_mask: 0,
        cache_value: 0,
    });
    // An 8-byte access at the previous page's last word reaches the last page.
    assert_error(&cfg, "VDEV_MMIO_OVERFLOW");
    cfg.default_sys_reg_acl.last_mut().unwrap().reg_addr -= 4;
    assert_stable(&mut cfg);

    let mut first = cfg.default_sys_reg_acl.last().unwrap().clone();
    first.reg_addr = 4;
    cfg.default_sys_reg_acl.push(first);
    cfg.default_sys_reg_acl[0].reg_addr = u64::MAX - 0xfff;
    assert_error(&cfg, "VDEV_MMIO_OVERFLOW");
}

#[test]
fn virtio_respects_custom_ecam_and_only_mounted_doorbells() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.pci_ranges.push(taichu_config::PciHostRange {
        bus_start: 0,
        bus_end: 0,
        cfg_base: 0xa000_0000,
        cfg_size: 0x1000,
        apb_base: 0,
        apb_size: 0,
        bar_spaces: vec![],
        bridge_bdfs: vec![],
    });
    // The virtual ECAM window spans at least one entire bus (1 MiB).
    cfg.vms[0].virtio_devices[0].mmio_base = Some(0xa00f_fe00);
    assert_error(&cfg, "IPA_OVERLAP");
    for base in [0xa010_0000, 0xb000_0000, 0xb100_1000] {
        cfg.vms[0].virtio_devices[0].mmio_base = Some(base);
        assert_stable(&mut cfg);
    }

    let mut second = cfg.ivshmem_channels[0].clone();
    second.name = "second".into();
    second.phys_addr += second.size;
    for peer in &mut second.peers {
        peer.bdf = "00:03.0".into();
    }
    cfg.ivshmem_channels.push(second);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn no_room_for_ram_keeps_the_requested_size_and_reports_the_conflict() {
    let mut cfg = qemu_dual_os_preset();
    cfg.hypervisor_reserved_ram = vec![MemoryRegion::ram("full", 0, u64::MAX - 0xfff)];
    let original = cfg.clone();
    let report = auto_fix_config(&mut cfg);
    assert!(!report.validation_after.valid);
    assert_error(&cfg, "PA_OVERLAP");
    assert_eq!(report.fixed_count, 0);
    assert_eq!(cfg, original);
}

#[test]
fn virtio_respects_the_combined_system_register_window() {
    let mut cfg = qemu_virt_preset();
    let first = taichu_config::SysRegAcl {
        name: "VIRT_SYSCFG_CTL".into(),
        reg_addr: 0x0906_0000,
        write_mask: 0xffff,
        set_only_mask: 0,
        clear_only_mask: 0,
        cache_value: 0,
    };
    cfg.default_sys_reg_acl.push(first.clone());
    cfg.vms[0].virtio_devices[0].mmio_base = Some(0x0906_0000);
    assert_error(&cfg, "IPA_OVERLAP");
    cfg.vms[0].virtio_devices[0].mmio_base = Some(0x0906_1000);
    assert_stable(&mut cfg);

    let mut dev = pcie_device();
    dev.sys_reg_acls.push(taichu_config::SysRegAcl {
        reg_addr: 0x0906_2000,
        ..first
    });
    // Vsyscfg traps a single window spanning all rules, including the gap.
    cfg.vms[0].passthrough_devices.push(dev);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn staged_images_keep_their_load_addresses_when_guest_ram_moves() {
    let mut cfg = qemu_virt_preset();
    cfg.ivshmem_channels[0].phys_addr = 0xa000_0000;
    let vm = &mut cfg.vms[0];
    vm.one_to_one_map = false;
    vm.memory[0].guest_ipa = 0x9000_0000;
    vm.os_images.kernel_entry_ipa = 0x9008_0000;
    vm.os_images.dtb_entry_ipa = 0x9400_0000;
    let mut images = vm.os_images.clone();
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    let vm = &cfg.vms[0];
    assert_ne!(vm.memory[0].guest_ipa, 0x9000_0000);
    images.kernel_entry_ipa = vm.memory[0].guest_ipa + 0x80000;
    images.dtb_entry_ipa = vm.memory[0].guest_ipa + 0x400_0000;
    assert_eq!(vm.os_images, images);
    assert_stable(&mut cfg);
}

#[test]
fn vgic_traps_reserve_the_configured_distributor_and_redistributor_ranges() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.gic.gicd_base = 0x0a00_0000;
    let gic = cfg.platform.gic.clone();
    for base in [gic.gicd_base, gic.gicr_base + gic.gicr_size - 0x200] {
        cfg.vms[0].virtio_devices[0].mmio_base = Some(base);
        assert_error(&cfg, "IPA_OVERLAP");
        auto_fix_config(&mut cfg);
        assert_stable(&mut cfg);
    }
    cfg.vms[0].virtio_devices[0].mmio_base = Some(gic.gicd_base + gic.gicd_size);
    assert_stable(&mut cfg);
}

#[test]
fn ram_and_passthrough_cannot_cover_traps_even_without_virtio() {
    let mut cfg = qemu_dual_os_preset();
    cfg.platform.uart.base_addr = cfg.vms[1].memory[0].host_pa;
    assert_error(&cfg, "IPA_OVERLAP");
    let vm = &mut cfg.vms[1];
    vm.one_to_one_map = false;
    vm.memory[0].guest_ipa = cfg.ivshmem_channels[0].phys_addr;
    vm.os_images.kernel_entry_ipa = vm.memory[0].guest_ipa;
    auto_fix_config(&mut cfg);
    assert_ne!(cfg.vms[1].memory[0].guest_ipa, cfg.platform.uart.base_addr);
    assert_stable(&mut cfg);

    let mut dev = pcie_device();
    dev.mmio_regions[0].guest_ipa = cfg.platform.gic.gicr_base;
    cfg.vms[1].passthrough_devices.push(dev);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn shared_mapping_respects_only_its_peers_fixed_windows() {
    let mut cfg = qemu_dual_os_preset();
    cfg.platform.uart.base_addr = cfg.ivshmem_channels[0].phys_addr;
    cfg.vms[1].virtual_pl011 = false;
    let mut detached = cfg.clone();
    detached.ivshmem_channels[0].peers.remove(0);
    assert_stable(&mut detached);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
}

#[test]
fn ivshmem_doorbells_require_a_usable_32_bit_pci_bar_space() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.pci_ranges.push(taichu_config::PciHostRange {
        bus_start: 0,
        bus_end: 31,
        cfg_base: 0xb000_0000,
        cfg_size: 0x0200_0000,
        apb_base: 0,
        apb_size: 0,
        bar_spaces: vec![],
        bridge_bdfs: vec![],
    });
    // The default BAR0 lies inside this extended ECAM. Never move fixed traps silently.
    assert_error(&cfg, "IPA_OVERLAP");
    assert!(!auto_fix_config(&mut cfg).validation_after.valid);
    cfg.platform.pci_ranges[0].bar_spaces = vec![
        MemoryRegion::mmio("high", 0x1_0000_0000, 0x1000),
        MemoryRegion::mmio("small", 0xa100_0000, 0x800),
        MemoryRegion::ram("ram", 0xa200_0000, 0x1000),
    ];
    assert_error(&cfg, "IPA_OVERLAP");

    let mut bar = MemoryRegion::mmio("doorbell", 0x1_2000_0000, 0x1000);
    bar.guest_ipa = 0xa000_0000;
    cfg.platform.pci_ranges[0].bar_spaces.push(bar);
    assert_stable(&mut cfg);
    cfg.vms[0].virtio_devices[0].mmio_base = Some(0xa000_0000);
    assert_error(&cfg, "IPA_OVERLAP");
}

#[test]
fn sharing_preserves_valid_affinities_when_exclusive_capacity_is_exhausted() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].vcpu_count = 1;
    cfg.vms[0].vcpu_affinity = vec![0];
    cfg.vms[1].vcpu_affinity = vec![1, 2];
    cfg.vms.push(taichu_config::VmConfig {
        id: 2,
        name: "shared".into(),
        vcpu_count: 3,
        vcpu_affinity: vec![1, 2, 3],
        exclusive_cpus: false,
        memory: vec![MemoryRegion::ram("shared-ram", 0x9400_0000, 0x0200_0000)],
        ..Default::default()
    });
    let mut expected = cfg.clone();
    expected.vms[1].exclusive_cpus = false;
    assert_error(&cfg, "CPU_CORE_CONFLICT");
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_eq!(cfg, expected);
    assert_stable(&mut cfg);
}

#[test]
fn fixing_virtio_preserves_later_devices_with_valid_assignments() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].virtio_devices[0].mmio_base = Some(cfg.platform.uart.base_addr);
    cfg.vms[0].virtio_devices[1].mmio_base = Some(0x0a00_0000);
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_eq!(cfg.vms[0].virtio_devices[1].mmio_base, Some(0x0a00_0000));
    assert_stable(&mut cfg);
}

#[test]
fn vm_dts_preserves_passthrough_resources_and_describes_remapped_guest_addresses() {
    let mut cfg = qemu_dual_os_preset();
    cfg.vms[0].passthrough_devices.push(pcie_device());
    let identity = render_vm_dts(&cfg, &cfg.vms[0]);
    let resource = "reg = <0x00000000 0xf0000000 0x00000000 0x00001000>;";
    assert!(identity.contains(resource));
    assert!(!identity.contains("taichu,guest-reg"));

    cfg.vms[0].one_to_one_map = false;
    cfg.vms[0].passthrough_devices[0].mmio_regions[0].guest_ipa = 0x1_2000_0000;
    let remapped = render_vm_dts(&cfg, &cfg.vms[0]);
    assert!(remapped.contains(resource));
    assert!(remapped.contains("taichu,guest-reg = <0x00000001 0x20000000 0x00000000 0x00001000>;"));
    compile_dts_to_dtb(&remapped).expect("remapped guest resource must compile");
}

#[test]
fn ivshmem_bar2_uses_the_advertised_capacity_for_explicit_and_relocated_addresses() {
    let mut cfg = qemu_dual_os_preset();
    cfg.platform.uart.base_addr = cfg.ivshmem_channels[0].phys_addr;
    cfg.hypervisor_reserved_ram[0] = MemoryRegion::ram("reserved", 0x4000_0000, 0x0400_1000);
    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, 0x4420_0000);
    assert_stable(&mut cfg);

    // A 3 MiB mapping uses the 4 MiB PCI size mask, including above 4 GiB.
    cfg.ivshmem_channels[0].size = 0x0030_0000;
    cfg.ivshmem_channels[0].phys_addr = 0x1_0020_0000;
    assert_error(&cfg, "IVSHMEM_UNALIGNED_PA");
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, 0x1_0000_0000);
    assert_eq!(cfg.ivshmem_channels[0].size, 0x0030_0000);
    assert_stable(&mut cfg);
}

#[test]
fn ivshmem_bar2_alignment_survives_fallback_and_never_allocates_the_zero_sentinel() {
    let mut cfg = qemu_dual_os_preset();
    cfg.platform.ram_regions[0].size = 0x0020_1000;
    cfg.hypervisor_reserved_ram[0] = MemoryRegion::ram("reserved", 0x4000_0000, 0x1000);
    cfg.platform.uart.base_addr = cfg.ivshmem_channels[0].phys_addr;
    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    let addr = cfg.ivshmem_channels[0].phys_addr;
    assert_ne!(addr, 0);
    assert_eq!(addr % 0x0020_0000, 0);
    assert_stable(&mut cfg);

    cfg.ivshmem_channels[0].phys_addr = 0x1000;
    auto_fix_config(&mut cfg);
    assert_ne!(cfg.ivshmem_channels[0].phys_addr, 0);
    assert_stable(&mut cfg);
    cfg.ivshmem_channels[0].phys_addr = 0;
    assert_stable(&mut cfg);
}

#[test]
fn ivshmem_bar2_limit_only_applies_to_mounted_channels() {
    let mut cfg = qemu_dual_os_preset();
    cfg.ivshmem_channels[0].phys_addr = 0x1_0000_0000;
    cfg.ivshmem_channels[0].size = 0x8000_0000;
    assert_stable(&mut cfg);
    cfg.ivshmem_channels[0].size += 0x1000;
    assert_error(&cfg, "IVSHMEM_BAR2_TOO_LARGE");
    cfg.ivshmem_channels[0].peers.clear();
    cfg.ivshmem_channels[0].phys_addr += 0x1000;
    assert_stable(&mut cfg);
}

#[test]
fn cockpit_shared_memory_starts_on_its_pci_bar_boundary() {
    let mut cfg = taichu_config::apply_scenario("auto-cockpit-adas", "atk-dlrk3588").unwrap();
    let ch = &cfg.ivshmem_channels[0];
    assert_eq!(ch.size, 0x0040_0000);
    assert_eq!(ch.phys_addr % ch.size, 0);
    assert_stable(&mut cfg);
}

#[test]
fn ivshmem_bar2_alignment_keeps_the_original_ram_bank_when_it_fits() {
    let mut cfg = qemu_dual_os_preset();
    let bank = MemoryRegion::ram("high-shared", 0x1_0000_1000, 0x0040_0000);
    cfg.ivshmem_channels[0].phys_addr = bank.host_pa;
    cfg.platform.ram_regions.push(bank);
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, 0x1_0020_0000);
    assert_stable(&mut cfg);
}

fn high_three_mib_channel() -> HyperSystemConfig {
    let mut cfg = qemu_virt_preset();
    cfg.ivshmem_channels[0].phys_addr = 0x1_0000_0000;
    cfg.ivshmem_channels[0].size = 0x0030_0000;
    cfg
}

#[test]
fn bar2_padding_excludes_other_bars_only_for_common_peers() {
    let mut cfg = high_three_mib_channel();
    let mut second = cfg.ivshmem_channels[0].clone();
    second.name = "second".into();
    second.phys_addr = 0x1_0038_0000;
    second.size = 0x0008_0000;
    for peer in &mut second.peers {
        peer.bdf = "00:03.0".into();
    }
    cfg.ivshmem_channels.push(second);
    let mut separate = cfg.clone();
    separate.ivshmem_channels[0].peers.pop();
    separate.ivshmem_channels[1].peers.remove(0);
    assert_stable(&mut separate);

    for first in [0, 1] {
        let mut shared = cfg.clone();
        shared.ivshmem_channels.swap(0, first);
        assert_error(&shared, "IPA_OVERLAP");
        assert_eq!(auto_fix_config(&mut shared).fixed_count, 1);
        assert_eq!(shared.ivshmem_channels[0], cfg.ivshmem_channels[first]);
        assert_stable(&mut shared);
    }

    // Aligning the first channel down also has to move the second BAR.
    cfg.ivshmem_channels[0].phys_addr = 0x1_0020_0000;
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, 0x1_0000_0000);
    assert_ne!(cfg.ivshmem_channels[1].phys_addr, 0x1_0038_0000);
    assert_stable(&mut cfg);
}

#[test]
fn bar2_padding_is_guest_address_space_only() {
    let mut cfg = high_three_mib_channel();
    // The 3 MiB backing ends here. The 4 MiB guest aperture continues for 1 MiB.
    let mut page = MemoryRegion::ram("extra", 0x1_0030_0000, 0x1000);
    page.guest_ipa = 0x1_0040_0000;
    cfg.vms[0].memory.push(page);
    cfg.vms[0].one_to_one_map = false;
    assert_stable(&mut cfg);

    cfg.vms[0].virtio_devices[0].mmio_base = Some(0x1_003f_fe00);
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.ivshmem_channels[0].phys_addr, 0x1_0000_0000);
    assert_stable(&mut cfg);

    cfg.platform.uart.base_addr = 0x1_003f_f000;
    assert_error(&cfg, "IPA_OVERLAP");
    auto_fix_config(&mut cfg);
    assert_ne!(cfg.ivshmem_channels[0].phys_addr, 0x1_0000_0000);
    assert_eq!(cfg.ivshmem_channels[0].size, 0x0030_0000);
    assert_stable(&mut cfg);
}

#[test]
fn bar2_end_can_overflow_even_when_the_backing_fits() {
    let mut cfg = high_three_mib_channel();
    cfg.ivshmem_channels[0].phys_addr = u64::MAX - 0x003f_ffff;
    let mut detached = cfg.clone();
    detached.ivshmem_channels[0].peers.clear();
    assert_stable(&mut detached);
    assert_error(&cfg, "IVSHMEM_BAR2_OVERFLOW");
    auto_fix_config(&mut cfg);
    assert_ne!(cfg.ivshmem_channels[0].phys_addr, 0);
    assert_eq!(cfg.ivshmem_channels[0].size, 0x0030_0000);
    assert_stable(&mut cfg);
}
