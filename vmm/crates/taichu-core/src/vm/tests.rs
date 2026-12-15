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
    let (shm_pa, _) = mgr.partitions[1]
        .stage2
        .translate(GuestPhysAddr::new(0x9000_1000), &alloc)
        .expect("IVSHMEM must map in VM1");
    assert_eq!(shm_pa, PhysAddr::new(0x9000_1000));

    // Dom0 rings IVSHMEM doorbell for peer 1 vector 2 -> delivered to VM1 vGICv3!
    mgr.partitions[0]
        .vdev_bus
        .dispatch_write(GuestPhysAddr::new(0xB100_000C), 4, (1 << 16) | 2)
        .unwrap();
    assert_eq!(mgr.route_ivshmem_doorbells(), 1);
    assert!(mgr.partitions[1].vgic.is_pending(VcpuId::BSP, IrqId(90)));
    let _ = SchedDecision::Idle;
}
