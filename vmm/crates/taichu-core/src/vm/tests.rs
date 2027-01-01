// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use super::*;
use crate::sched::SchedDecision;
use taichu_config::{IvshmemChannelConfig, IvshmemPeer, MemoryRegion, VmOsImages};

pub(crate) fn test_qemu_config() -> HyperSystemConfig {
    HyperSystemConfig {
        vms: alloc::vec![
            VmConfig {
                id: 0,
                name: "dom0-linux".into(),
                vm_type: VmType::Service,
                vcpu_count: 2,
                vcpu_affinity: alloc::vec![0, 1],
                memory: alloc::vec![MemoryRegion::ram("dom0-ram", 0x5000_0000, 0x4000_0000)],
                os_images: VmOsImages {
                    kernel_entry_ipa: 0x5008_0000,
                    ..Default::default()
                },
                ..Default::default()
            },
            VmConfig {
                id: 1,
                name: "rtos-vm1".into(),
                vm_type: VmType::User,
                real_time: true,
                priority: 50,
                vcpu_count: 2,
                vcpu_affinity: alloc::vec![2, 3],
                memory: alloc::vec![MemoryRegion::ram("vm1-ram", 0xc000_0000, 0x4000_0000)],
                ..Default::default()
            },
        ],
        ivshmem_channels: alloc::vec![IvshmemChannelConfig {
            name: "ivshmem-ipc0".into(),
            phys_addr: 0x9000_0000,
            size: 0x0020_0000,
            peers: alloc::vec![
                IvshmemPeer {
                    vm_name: "dom0-linux".into(),
                    bdf: "00:02.0".into()
                },
                IvshmemPeer {
                    vm_name: "rtos-vm1".into(),
                    bdf: "00:02.0".into()
                },
            ],
        }],
        ..Default::default()
    }
}

pub(crate) fn test_mmio_acl_config() -> HyperSystemConfig {
    let mut cfg = HyperSystemConfig::default();
    cfg.platform.uart.base_addr = 0xfe66_0000;
    cfg.platform.uart.irq = 150;
    cfg.default_sys_reg_acl = alloc::vec![SysRegAcl {
        name: "CRU_GATE_CON00".into(),
        reg_addr: 0xFDD2_0300,
        write_mask: 0xFFFF_FFFF,
        set_only_mask: 0,
        clear_only_mask: 0x0000_FFFF,
        cache_value: 0,
    }];
    cfg.vms = alloc::vec![
        VmConfig {
            id: 0,
            name: "linux-dom0".into(),
            vm_type: VmType::Service,
            vcpu_count: 2,
            vcpu_affinity: alloc::vec![0, 1],
            memory: alloc::vec![MemoryRegion::ram("vm0-ram", 0x1000_0000, 0x3000_0000)],
            ..Default::default()
        },
        VmConfig {
            id: 1,
            name: "rtos-vm1".into(),
            vm_type: VmType::User,
            real_time: true,
            priority: 50,
            vcpu_count: 2,
            vcpu_affinity: alloc::vec![2, 3],
            memory: alloc::vec![MemoryRegion::ram("vm1-ram", 0x4000_0000, 0x3000_0000)],
            ..Default::default()
        },
    ];
    cfg
}

#[test]
fn device_register_initial_value_overrides_all_platform_defaults() {
    let mut cfg = test_mmio_acl_config();
    let mut rule = cfg.default_sys_reg_acl[0].clone();
    let ipa = GuestPhysAddr::new(rule.reg_addr);
    rule.cache_value = 0x1234;
    cfg.default_sys_reg_acl.push(rule.clone());
    rule.cache_value = 0x5678;
    cfg.vms[0]
        .passthrough_devices
        .push(taichu_config::PassthroughDevice {
            name: "clock".into(),
            compatible: "fixed-clock".into(),
            mmio_regions: Vec::new(),
            irqs: Vec::new(),
            sys_reg_acls: alloc::vec![rule],
        });
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    for (vm, value) in cfg.vms.iter().zip([0x5678, 0x1234]) {
        let mut vm = VmPartition::create_from_config(vm, &cfg, &mut alloc, 0).unwrap();
        assert_eq!(vm.vdev_bus.dispatch_read(ipa, 4), Ok(value));
    }
}

#[test]
fn stage2_walk_covers_traps_without_installing_mappings() {
    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 64).unwrap();
    let boundary = 1u64 << 39;
    cfg.vms[0]
        .virtio_devices
        .push(taichu_config::VirtioDeviceConfig {
            name: "rng".into(),
            kind: taichu_config::VirtioDeviceKind::Rng,
            backend_path: String::new(),
            mmio_base: Some(boundary - taichu_config::VirtioDeviceConfig::MMIO_SIZE),
            irq: None,
            mac_addr: None,
        });
    let low = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(low.stage2.levels(), TableLevels::Level3_39Bit);
    cfg.vms[0].virtio_devices[0].mmio_base = Some(boundary);
    let mut high = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(high.stage2.levels(), TableLevels::Level4_48Bit);
    let ipa = GuestPhysAddr::new(boundary);
    assert!(high.stage2.translate(ipa, &alloc).is_none());
    assert_eq!(high.vdev_bus.dispatch_read(ipa, 4), Ok(0x7472_6976));
    let other = VmPartition::create_from_config(&cfg.vms[1], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(other.stage2.levels(), TableLevels::Level3_39Bit);

    // GIC traps are handled separately from the virtual device bus.
    cfg.platform.gic.gicd_base = boundary;
    let gic = VmPartition::create_from_config(&cfg.vms[1], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(gic.stage2.levels(), TableLevels::Level4_48Bit);
    assert!(gic.try_vgic_read(VcpuId::BSP, ipa, 4).is_some());
    cfg.platform.gic.gicd_base = 1u64 << 48;
    let used = alloc.used_frames();
    assert!(matches!(
        VmPartition::create_from_config(&cfg.vms[1], &cfg, &mut alloc, 0),
        Err(VmError::Mmu(MmuError::AddressOverflow))
    ));
    assert_eq!(alloc.used_frames(), used);
}

#[cfg(feature = "std")]
mod stage2_limits {
    use super::*;
    use taichu_config::{
        auto_fix_config, qemu_dual_os_preset, validate_config, PassthroughDevice, PAGE_SIZE_4K,
    };

    const LIMIT: u64 = 1 << 48;

    fn assert_overflow(cfg: &HyperSystemConfig, alloc: &mut PhysFrameAllocator, code: &str) {
        let used = alloc.used_frames();
        assert!(matches!(
            VmPartition::create_from_config(&cfg.vms[0], cfg, alloc, 0),
            Err(VmError::Mmu(MmuError::AddressOverflow))
        ));
        assert_eq!(alloc.used_frames(), used);
        let report = validate_config(cfg);
        assert!(
            !report.valid && report.diagnostics.iter().any(|d| d.code == code),
            "{report:?}"
        );
    }

    #[test]
    fn ipa_repair_preserves_the_last_stage2_page() {
        let mut cfg = qemu_dual_os_preset();
        let vm = &mut cfg.vms[0];
        vm.one_to_one_map = false;
        let mut last = MemoryRegion::ram("last", 0x4c00_0000, PAGE_SIZE_4K);
        last.guest_ipa = LIMIT - PAGE_SIZE_4K;
        let mut high = MemoryRegion::ram("high", 0x4c00_1000, PAGE_SIZE_4K);
        high.guest_ipa = LIMIT;
        vm.memory.extend([last, high]);

        let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 64).unwrap();
        assert_overflow(&cfg, &mut alloc, "IPA_OUT_OF_RANGE");
        let fix = auto_fix_config(&mut cfg);
        assert!(fix.validation_after.valid, "{fix:?}");

        let vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
        let relocated = cfg.vms[0].memory.last().unwrap().guest_ipa;
        let translate = |ipa| {
            vm.stage2
                .translate(GuestPhysAddr::new(ipa), &alloc)
                .unwrap()
                .0
        };
        assert_eq!(translate(LIMIT - 1), PhysAddr::new(0x4c00_0fff));
        assert_eq!(translate(relocated), PhysAddr::new(0x4c00_1000));
    }

    #[test]
    fn pa_overflow_must_not_retarget_a_passthrough_device() {
        let mut cfg = qemu_dual_os_preset();
        let vm = &mut cfg.vms[0];
        vm.one_to_one_map = false;
        let mut mmio = MemoryRegion::mmio("regs", 0x0f00_0000, PAGE_SIZE_4K);
        mmio.host_pa = LIMIT;
        vm.passthrough_devices.push(PassthroughDevice {
            name: "pcie".into(),
            compatible: "vendor,pcie".into(),
            mmio_regions: vec![mmio],
            irqs: vec![],
            sys_reg_acls: vec![],
        });

        let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 64).unwrap();
        assert_overflow(&cfg, &mut alloc, "PA_OUT_OF_RANGE");
        let fix = auto_fix_config(&mut cfg);
        assert!(!fix.validation_after.valid, "{fix:?}");
        let regs = &mut cfg.vms[0].passthrough_devices[0].mmio_regions[0];
        assert_eq!(regs.host_pa, LIMIT);

        regs.host_pa = LIMIT - PAGE_SIZE_4K;
        assert!(validate_config(&cfg).valid);
        let vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
        let ipa = GuestPhysAddr::new(0x0f00_0fff);
        let (pa, _) = vm.stage2.translate(ipa, &alloc).unwrap();
        assert_eq!(pa, PhysAddr::new(LIMIT - 1));
    }
}

#[test]
fn ivshmem_requires_a_reachable_ecam_page_per_peer() {
    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 16).unwrap();
    // The default ECAM ends immediately after bus 0x0f.
    for bdf in ["10:00.0", "bad-bdf"] {
        cfg.ivshmem_channels[0].peers[0].bdf = bdf.into();
        assert!(matches!(
            VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0),
            Err(VmError::InvalidConfig(_))
        ));
        assert_eq!(alloc.used_frames(), 0);
    }
    cfg.ivshmem_channels[0].peers[0].bdf = "0f:1f.7".into();
    let mut vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    let last = GuestPhysAddr::new(0xb0ff_f000);
    assert_eq!(vm.vdev_bus.dispatch_read(last, 4), Ok(0x1110_1af4));
}

#[test]
fn uart_sync_only_changes_its_own_partition_spi() {
    for (present, intid) in [(false, 33), (true, 0), (true, 35)] {
        let mut cfg = test_qemu_config();
        cfg.vms[0].virtual_pl011 = present;
        cfg.platform.uart.irq = intid;
        let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
        let mut vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
        let irq = IrqId(intid);
        let bsp = VcpuId::BSP;
        assert!(vm.vgic.inject_irq(bsp, irq, None));
        assert_eq!(vm.sync_uart_irq(), None);
        assert_eq!(vm.vgic.is_pending(bsp, irq), !present || intid == 0);
        if !present {
            continue;
        }
        vm.vgic.clear_pending(bsp, irq);
        let base = cfg.platform.uart.base_addr;
        vm.vdev_bus
            .dispatch_write(GuestPhysAddr::new(base + 0x38), 4, 1 << 4)
            .unwrap();
        vm.vdev_bus.pl011_mut().unwrap().push_rx_bytes(b"A");
        assert_eq!(vm.sync_uart_irq(), (intid != 0).then_some(bsp));
        assert_eq!(vm.vgic.is_pending(bsp, irq), intid != 0);
        assert_eq!(
            vm.vdev_bus.dispatch_read(GuestPhysAddr::new(base), 4),
            Ok(65)
        );
        assert_eq!(vm.sync_uart_irq(), None);
        assert!(!vm.vgic.is_pending(bsp, irq));
    }
}

#[test]
fn virtual_interrupts_must_fit_the_compiled_vgic() {
    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let end = taichu_arch::vgicv3::MAX_VGIC_IRQS as u32;
    cfg.platform.gic.max_spi_irq = end + 31;
    cfg.platform.uart.irq = end;
    assert!(matches!(
        VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0),
        Err(VmError::InvalidConfig(_))
    ));
    assert_eq!(alloc.used_frames(), 0);
    cfg.platform.uart.irq = end - 1;
    let vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(vm.vdev_bus.pl011().unwrap().irq(), IrqId(end - 1));
    cfg.platform.uart.irq = 33;
    cfg.platform.gic.max_spi_irq = 63;
    assert!(matches!(
        VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0),
        Err(VmError::InvalidConfig(_))
    ));
}

#[test]
fn stage2_walk_matches_the_exclusive_end_of_this_vms_mappings() {
    use taichu_arch::mmu::SIZE_4K;
    use taichu_arch::sysreg::PhysicalAddressSize::{Bits40, Bits48};

    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let boundary = 1u64 << 39;
    let mut last = MemoryRegion::ram("last-page", 0x4100_0000, SIZE_4K);
    last.guest_ipa = boundary - SIZE_4K;
    cfg.vms[0].memory.push(last);
    // A high shared mapping belongs only to the second VM.
    cfg.ivshmem_channels[0].phys_addr = boundary;
    cfg.ivshmem_channels[0].peers.remove(0);

    let low = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    let high = VmPartition::create_from_config(&cfg.vms[1], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(low.stage2.levels(), TableLevels::Level3_39Bit);
    let vtcr = low.stage2.vtcr_el2(Bits40, false, &alloc).unwrap();
    assert_eq!(vtcr & 0xff, (1 << 6) | 25);
    assert!(low
        .stage2
        .translate(GuestPhysAddr::new(boundary - 1), &alloc)
        .is_some());
    assert!(low
        .stage2
        .translate(GuestPhysAddr::new(boundary), &alloc)
        .is_none());

    assert_eq!(high.stage2.levels(), TableLevels::Level4_48Bit);
    let vtcr = high.stage2.vtcr_el2(Bits48, true, &alloc).unwrap();
    assert_eq!(vtcr & 0xff, (2 << 6) | 16);
    assert_eq!(
        high.stage2.vtcr_el2(Bits40, true, &alloc),
        Err(MmuError::AddressOverflow)
    );
    assert_eq!(
        high.stage2
            .translate(GuestPhysAddr::new(boundary), &alloc)
            .unwrap()
            .0,
        PhysAddr::new(boundary),
    );

    // Move the private mapping across the boundary without changing the output PA.
    cfg.vms[0].memory.last_mut().unwrap().guest_ipa = boundary;
    let moved = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    assert_eq!(moved.stage2.levels(), TableLevels::Level4_48Bit);
    assert_eq!(
        moved
            .stage2
            .translate(GuestPhysAddr::new(boundary), &alloc)
            .unwrap()
            .0,
        PhysAddr::new(0x4100_0000),
    );
}

#[test]
fn create_partitions_from_qemu_preset_and_route_ivshmem() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 2048).unwrap();
    let mut sched = PriorityScheduler::new(4);

    let mut mgr = PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 100)
        .expect("create_all_from_config should succeed");
    assert_eq!(mgr.partitions.len(), 2);

    // Verify Stage-2 translation for Dom0 RAM (0x5000_0000 -> 0x5000_0000)
    let dom0 = &mgr.partitions[0];
    let (pa, _) = dom0
        .stage2
        .translate(GuestPhysAddr::new(0x5008_0000), &alloc)
        .expect("Dom0 kernel IPA must map");
    assert_eq!(pa, PhysAddr::new(0x5008_0000));

    // Verify IVSHMEM shared memory mapped in both Dom0 and VM1
    let (shm_pa, attr) = mgr.partitions[1]
        .stage2
        .translate(GuestPhysAddr::new(0x9000_1000), &alloc)
        .expect("IVSHMEM must map in VM1");
    assert_eq!(shm_pa, PhysAddr::new(0x9000_1000));
    assert_eq!(attr, Stage2Attr::GUEST_SHARED_RW);
    assert_eq!(attr.xn, Stage2Xn::NoExecute);

    // Dom0 rings IVSHMEM doorbell for peer 1 vector 2 -> delivered to VM1 vGICv3!
    mgr.partitions[0]
        .vdev_bus
        .dispatch_write(GuestPhysAddr::new(0xB100_000C), 4, (1 << 16) | 2)
        .unwrap();
    assert_eq!(mgr.route_ivshmem_doorbells(), 1);
    assert!(mgr.partitions[1].vgic.is_pending(VcpuId::BSP, IrqId(90)));
    let _ = SchedDecision::Idle;
}

#[test]
fn ivshmem_kicks_follow_spi_routing_and_skip_powered_off_cpus() {
    use taichu_arch::gicv3::gicd;

    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let bell = GuestPhysAddr::new(0xb100_000c);
    let irq = IrqId(90);
    let target = VcpuId(1);
    let vgic = &mut mgr.partitions[1].vgic;
    vgic.emulate_gicd_write(gicd::IROUTER + irq.as_usize() * 8, 8, 1);
    vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
    vgic.emulate_gicd_write(gicd::ISENABLER + 8, 4, 1 << 26);
    let mut kicks = Vec::new();
    for state in [VcpuState::Running, VcpuState::Halted] {
        mgr.partitions[1].vcpus[1].state = state;
        mgr.partitions[0]
            .vdev_bus
            .dispatch_write(bell, 4, 1 << 16)
            .unwrap();
        assert_eq!(
            mgr.route_ivshmem_doorbells_with_kick(|cpu| kicks.push(cpu)),
            1
        );
        assert!(mgr.partitions[1].vgic.is_pending(target, irq));
        mgr.partitions[1].vgic.clear_pending(target, irq);
        assert_eq!(kicks, [3]);
    }
}

#[test]
fn masked_ivshmem_vectors_remain_pending_until_cleared_or_unmasked() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let mask = GuestPhysAddr::new(0xb100_0000);
    let status = GuestPhysAddr::new(0xb100_0004);
    let bell = GuestPhysAddr::new(0xb100_000c);
    mgr.partitions[1]
        .vdev_bus
        .dispatch_write(mask, 4, 3)
        .unwrap();
    for vector in [0, 1] {
        mgr.partitions[0]
            .vdev_bus
            .dispatch_write(bell, 4, (1 << 16) | vector)
            .unwrap();
    }
    assert_eq!(mgr.route_ivshmem_doorbells(), 0);
    assert_eq!(mgr.partitions[1].vdev_bus.dispatch_read(status, 4), Ok(3));
    mgr.partitions[1]
        .vdev_bus
        .dispatch_write(status, 4, 1)
        .unwrap();
    mgr.partitions[1]
        .vdev_bus
        .dispatch_write(mask, 4, 0)
        .unwrap();
    assert_eq!(mgr.route_ivshmem_doorbells(), 1);
    assert!(mgr.partitions[1].vgic.is_pending(VcpuId::BSP, IrqId(90)));
    assert_eq!(mgr.route_ivshmem_doorbells(), 0);
    mgr.partitions[1].shutdown();
    mgr.partitions[0]
        .vdev_bus
        .dispatch_write(bell, 4, (1 << 16) | 5)
        .unwrap();
    assert_eq!(mgr.route_ivshmem_doorbells(), 0);
    assert_eq!(mgr.partitions[1].vdev_bus.dispatch_read(status, 4), Ok(2));
}

#[test]
fn failed_partition_batch_preserves_existing_scheduler_ownership() {
    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let mut sched = PriorityScheduler::new(4);
    // A different owner has only a secondary vCPU registered under VMID 1.
    // The incoming partition would register IDs 0 and 1, never this exact key.
    let owner = VcpuKey::new(VmId::new(1), VcpuId::new(17));
    sched
        .register_vcpu(
            owner.vm_id,
            owner.vcpu_id,
            0,
            3,
            SchedPolicy::StaticPriority,
            1,
            VcpuState::Ready,
        )
        .unwrap();
    sched.schedule_next(0);
    cfg.vms[1].vcpu_affinity[0] = 4;
    assert!(PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).is_err());
    assert_eq!(sched.current_vcpu(0), Some(owner));
    assert_eq!(sched.vcpu_state(owner), Some(VcpuState::Running));
    assert_eq!(
        sched.vcpu_state(VcpuKey::new(owner.vm_id, VcpuId::BSP)),
        None
    );
    assert_eq!(alloc.used_frames(), 0);

    // Reverse the order so the batch must roll back its own successful registration.
    cfg.vms[1].vcpu_affinity[0] = 2;
    cfg.vms.swap(0, 1);
    assert!(PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).is_err());
    assert_eq!(sched.current_vcpu(0), Some(owner));
    let other = VmId::new(2);
    assert_eq!(sched.vcpu_state(VcpuKey::new(other, VcpuId::BSP)), None);
    assert_eq!(alloc.used_frames(), 0);

    // Fault containment still owns its VMID even if it has no vCPU entries.
    sched.fault_contain_vm(other, FaultReason::DataAbort);
    let mut mgr = PartitionManager::new();
    assert!(mgr
        .add_from_config(&cfg.vms[0], &cfg, &mut alloc, &mut sched, 0)
        .is_err());
    assert!(sched.is_vm_faulted(other));
    assert_eq!(alloc.used_frames(), 0);
    assert!(mgr.partitions.is_empty());
}

#[test]
fn repeated_partition_replacement_and_failed_build_return_every_table_frame() {
    let mut cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 16).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr = PartitionManager::new();
    let linux = mgr
        .add_from_config(&cfg.vms[0], &cfg, &mut alloc, &mut sched, 0)
        .unwrap();
    let base = alloc.used_frames();
    for generation in 0..64 {
        let id = mgr
            .add_from_config(&cfg.vms[1], &cfg, &mut alloc, &mut sched, generation)
            .unwrap();
        assert!(alloc.used_frames() > base);
        // SAFETY: These host tables have never been installed on any CPU or device.
        unsafe { mgr.remove_quiesced(id, &mut alloc, &mut sched).unwrap() };
        assert_eq!(alloc.used_frames(), base);
        assert_eq!(alloc.double_free_events(), 0);
    }
    let duplicate = cfg.vms[1].memory[0].clone();
    cfg.vms[1].memory.push(duplicate);
    assert_eq!(
        mgr.add_from_config(&cfg.vms[1], &cfg, &mut alloc, &mut sched, 65),
        Err(VmError::Mmu(MmuError::AlreadyMapped))
    );
    assert_eq!(alloc.used_frames(), base);
    assert!(mgr
        .get(linux)
        .unwrap()
        .stage2
        .translate(GuestPhysAddr::new(0x5000_0000), &alloc)
        .is_some());
    // SAFETY: The last table is also local to this test and has no walkers.
    unsafe { mgr.remove_quiesced(linux, &mut alloc, &mut sched).unwrap() };
    assert_eq!(alloc.used_frames(), 0);
    assert_eq!(alloc.double_free_events(), 0);
}

#[test]
fn overflowing_register_windows_are_rejected_before_allocating_frames() {
    let mut cfg = test_mmio_acl_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 16).unwrap();
    cfg.default_sys_reg_acl[0].reg_addr = u64::MAX - 0x1003;
    for prefix in [None, Some(4)] {
        if let Some(addr) = prefix {
            let mut rule = cfg.default_sys_reg_acl[0].clone();
            rule.reg_addr = addr;
            cfg.default_sys_reg_acl.push(rule);
        }
        assert!(matches!(
            VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0),
            Err(VmError::InvalidConfig(_))
        ));
        assert_eq!(alloc.used_frames(), 0);
    }
}

#[test]
fn ivshmem_requires_assigned_representable_backing_only_for_mounted_peers() {
    for (addr, size) in [
        (0, 0x0020_0000),
        (0x9000_1000, 0x0020_0000),
        (0x1_0000_0000, 0x8000_1000),
    ] {
        let mut cfg = test_qemu_config();
        let ch = &mut cfg.ivshmem_channels[0];
        ch.phys_addr = addr;
        ch.size = size;
        ch.peers.pop();
        let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 16).unwrap();
        assert!(matches!(
            VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0),
            Err(VmError::InvalidConfig(_))
        ));
        assert_eq!(alloc.used_frames(), 0);
        let other = VmPartition::create_from_config(&cfg.vms[1], &cfg, &mut alloc, 0).unwrap();
        assert!(other
            .stage2
            .translate(GuestPhysAddr::new(addr), &alloc)
            .is_none());
    }
}
