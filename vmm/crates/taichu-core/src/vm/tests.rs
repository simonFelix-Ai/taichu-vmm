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
