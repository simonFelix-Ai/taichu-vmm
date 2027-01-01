// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use super::*;

#[test]
fn partial_register_access_preserves_unaddressed_bytes_and_side_effects() {
    let mut uart = Vpl011::new(Vpl011::DEFAULT_BASE, Vpl011::DEFAULT_IRQ);
    uart.write(0x30, 1, 0).unwrap();
    assert_eq!(uart.read(0x30, 2), Ok(0x0300)); // RXE, TXE remain set
    uart.write(0x31, 1, 1).unwrap();
    assert_eq!(uart.read(0x31, 1), Ok(1));
    assert_eq!(uart.read(0x30, 4), Ok(0x0100));
    uart.push_rx_bytes(b"ab");
    assert_eq!(uart.read(1, 1), Ok(0)); // high byte must not pop RX
    assert_eq!(uart.read(0, 1), Ok(b'a' as u64));
    uart.write(1, 1, 0xff).unwrap();
    assert!(uart.drain_tx().is_empty());
}

#[test]
fn ivshmem_byte_lanes_and_masked_vector_are_independent() {
    let mut device = IvshmemDevice::new(
        "ipc",
        VmId(1),
        GuestPhysAddr::new(0xb100_0000),
        0,
        2,
        IrqId(90),
    );
    device.write(0, 4, 0xff00_0000).unwrap();
    device.write(0, 1, 1).unwrap();
    assert_eq!(device.read(0, 4), Ok(0xff00_0001));
    assert_eq!(device.read(3, 1), Ok(0xff));
    assert!(device.receive_doorbell(8));
    assert!(!device.receive_doorbell(31)); // another vector remains asserted
    assert_eq!(device.read(6, 2), Ok(0x8000));
    device.write(5, 1, 1).unwrap();
    assert_eq!(device.read(4, 4), Ok(1 << 31));
    device.write(7, 1, 0x80).unwrap();
    assert_eq!(device.read(4, 4), Ok(0));
    assert_eq!(device.write(14, 2, 1), Err(VdevError::InvalidSize(2)));
    assert!(device.take_pending_doorbells().is_empty());
}

#[test]
fn vpci_partial_command_writes_do_not_acknowledge_status() {
    let mut ecam = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    let mut dev = VpciFunction::ivshmem(0, 0xb100_0000, 0x9000_0000, 0x20_0000);
    dev.status |= 0xf900;
    ecam.add_function(dev);
    ecam.write(4, 2, 7).unwrap();
    assert_eq!(ecam.read(4, 4), Ok(0xf910_0007));
    ecam.write(6, 1, 0xff).unwrap();
    assert_eq!(ecam.read(6, 2), Ok(0xf910));
    ecam.write(7, 1, 0x81).unwrap();
    assert_eq!(ecam.read(4, 4), Ok(0x7810_0007));
}

#[test]
fn multifunction_slot_is_discoverable_after_insert_or_replacement() {
    let mut ecam = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    let endpoint = |bdf| VpciFunction::ivshmem(bdf, 0xb100_0000, 0x9000_0000, 0x20_0000);
    // A guest checks the header of function 0 before probing other functions.
    ecam.add_function(endpoint(0x10));
    ecam.add_function(endpoint(0x18));
    assert_eq!(ecam.read(0x1_000e, 1), Ok(0));
    ecam.add_function(endpoint(0x17));
    assert_eq!(ecam.read(0x1_000e, 1), Ok(0x80));
    assert_eq!(ecam.read(0x1_7000, 4), Ok(0x1110_1af4));
    assert_eq!(ecam.read(0x1_800e, 1), Ok(0));
    ecam.add_function(endpoint(0x10));
    assert_eq!(ecam.read(0x1_000e, 1), Ok(0x80));
    ecam.add_function(endpoint(0x109));
    ecam.add_function(endpoint(0x108));
    assert_eq!(ecam.read(0x10_800e, 1), Ok(0x80));
}

#[test]
fn virtio_full_buffer_preserves_kicks_for_each_queue() {
    let mut trap = VirtioMmioTrap::new(
        "net",
        VmId(1),
        GuestPhysAddr::new(0xa00_0000),
        IrqId(72),
        VirtioDeviceKind::Net,
    );
    for q in [0, 1] {
        trap.write(0x030, 4, q).unwrap();
        trap.write(0x038, 4, 256).unwrap();
        trap.write(0x044, 4, 1).unwrap();
    }
    for _ in 0..VirtioMmioTrap::MAX_PENDING_KICKS {
        trap.write(0x050, 4, 0).unwrap();
    }
    trap.write(0x050, 4, 1).unwrap();
    let kicks = trap.take_kicks();
    assert!(kicks.iter().any(|k| k.queue_index == 0));
    assert!(kicks.iter().any(|k| k.queue_index == 1));
    assert!(kicks.len() <= VirtioMmioTrap::MAX_PENDING_KICKS);
    assert!(trap.take_kicks().is_empty());
}

#[test]
fn virtio_only_publishes_valid_and_stable_queue_layouts() {
    let mut trap = VirtioMmioTrap::new(
        "blk",
        VmId(1),
        GuestPhysAddr::new(0xa00_0000),
        IrqId(72),
        VirtioDeviceKind::Blk,
    );
    let max = trap.read(0x034, 4).unwrap();
    for size in [0, 3, max * 2, 0x1_0008] {
        trap.write(0x038, 4, size).unwrap();
        trap.write(0x044, 4, 1).unwrap();
        trap.write(0x050, 4, 0).unwrap();
        assert_eq!(trap.read(0x044, 4), Ok(0), "size={size}");
        assert_eq!(trap.queue_addrs(0), None);
        assert!(trap.take_kicks().is_empty());
    }
    trap.write(0x038, 4, max).unwrap();
    trap.write(0x044, 4, 1).unwrap();
    trap.write(0x050, 4, 0).unwrap();
    for reg in [0x038, 0x080, 0x084, 0x090, 0x094, 0x0a0, 0x0a4] {
        trap.write(reg, 4, 8).unwrap();
    }
    assert_eq!(trap.queue_addrs(0), Some((max as u32, 0, 0, 0)));
    trap.write(0x044, 4, 0).unwrap();
    trap.write(0x038, 4, 8).unwrap();
    trap.write(0x080, 4, 0x4000).unwrap();
    trap.write(0x044, 4, 1).unwrap();
    assert_eq!(trap.queue_addrs(0), Some((8, 0x4000, 0, 0)));
    assert!(trap.take_kicks().is_empty());
}

#[test]
fn disabling_a_queue_discards_only_its_stale_kicks() {
    let mut trap = VirtioMmioTrap::new(
        "net",
        VmId(1),
        GuestPhysAddr::new(0xa00_0000),
        IrqId(72),
        VirtioDeviceKind::Net,
    );
    for q in [0, 1] {
        trap.write(0x030, 4, q).unwrap();
        trap.write(0x038, 4, 8).unwrap();
        trap.write(0x044, 4, 1).unwrap();
        trap.write(0x050, 4, q).unwrap();
    }
    trap.write(0x044, 4, 0).unwrap(); // disable queue 1
    trap.write(0x050, 4, 1).unwrap(); // queue 1 is no longer ready
    trap.write(0x044, 4, 1).unwrap(); // previous notification must not be replayed
    let kicks = trap.take_kicks();
    assert_eq!(kicks.len(), 1);
    assert_eq!(kicks[0].queue_index, 0);
}

#[test]
fn vpl011_tx_rx_and_primecell_ids() {
    let mut bus = VdevBus::new();
    bus.register(VdevSlot::Pl011(Vpl011::new(
        Vpl011::DEFAULT_BASE,
        Vpl011::DEFAULT_IRQ,
    )))
    .unwrap();

    // PrimeCell ID checks
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0FE0), 4)
            .unwrap(),
        0x11
    );
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0FF0), 4)
            .unwrap(),
        0x0D
    );

    // Guest writes "hi\n"
    for &b in b"hi\n" {
        bus.dispatch_write(GuestPhysAddr::new(0x0900_0000), 1, b as u64)
            .unwrap();
    }
    assert_eq!(bus.pl011_mut().unwrap().drain_tx_string(), "hi\n");

    // Enable RX IRQ and push host input
    bus.dispatch_write(GuestPhysAddr::new(0x0900_0038), 4, 1 << 4)
        .unwrap();
    bus.pl011_mut().unwrap().push_rx_bytes(b"A");
    assert!(bus.pl011().unwrap().is_irq_asserted());
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0000), 4)
            .unwrap(),
        b'A' as u64
    );
    assert!(!bus.pl011().unwrap().is_irq_asserted());
}

#[test]
fn vsyscfg_strict_deny_by_default_and_acl_masks() {
    let rules = alloc::vec![
        SysRegAcl {
            name: "CRU_GATE_CON00".into(),
            reg_addr: 0xFDD2_0300,
            write_mask: 0xFFFF_FFFF,
            set_only_mask: 0,
            clear_only_mask: 0x0000_FFFF,
            cache_value: 0x0000_0000,
        },
        SysRegAcl {
            name: "PMU_PWR_DWN_ST".into(),
            reg_addr: 0xFDD9_0098,
            write_mask: 0,
            set_only_mask: 0,
            clear_only_mask: 0,
            cache_value: 0x80,
        },
    ];
    let mut bus = VdevBus::new();
    bus.register(VdevSlot::Syscfg(Vsyscfg::from_rules(rules).unwrap()))
        .unwrap();

    // Unconfigured register MUST be denied on both read and write (no physical bypass!)
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0xFDD2_0990), 4),
        Err(VdevError::AccessDenied)
    );
    assert_eq!(
        bus.dispatch_write(GuestPhysAddr::new(0xFDD2_0990), 4, 0x1234),
        Err(VdevError::AccessDenied)
    );

    // Read-only entry returns cached value and denies writes
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0xFDD9_0098), 4)
            .unwrap(),
        0x80
    );
    assert_eq!(
        bus.dispatch_write(GuestPhysAddr::new(0xFDD9_0098), 4, 0),
        Err(VdevError::AccessDenied)
    );

    // CRU_GATE_CON00 has clear_only_mask=0xFFFF: writing 0x0001_0001 must keep lower 16 bits cleared!
    bus.dispatch_write(GuestPhysAddr::new(0xFDD2_0300), 4, 0x0001_0001)
        .unwrap();
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0xFDD2_0300), 4)
            .unwrap(),
        0x0001_0000
    );
}

#[test]
fn vpci_ecam_bar_probe_and_ivshmem_doorbell() {
    let mut bus = VdevBus::new();
    let mut vpci = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    vpci.add_function(VpciFunction::ivshmem(
        0x0010,
        0xB100_0000,
        0x9000_0000,
        0x20_0000,
    ));
    bus.register(VdevSlot::PciEcam(vpci)).unwrap();

    let ivshm = IvshmemDevice::new(
        "ivshmem-ipc0",
        VmId::new(0),
        GuestPhysAddr::new(0xB100_0000),
        0,
        2,
        IrqId(90),
    );
    bus.register(VdevSlot::Ivshmem(ivshm)).unwrap();

    // BDF 00:02.0 -> offset = (2 << 15) = 0x1_0000
    let dev_ven = bus
        .dispatch_read(GuestPhysAddr::new(0xB001_0000), 4)
        .unwrap();
    assert_eq!(dev_ven, 0x1110_1AF4);

    // BAR0 size probe
    bus.dispatch_write(GuestPhysAddr::new(0xB001_0010), 4, 0xFFFF_FFFF)
        .unwrap();
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0xB001_0010), 4)
            .unwrap(),
        0xFFFF_F000
    );

    // Unpopulated BDF returns 0xFFFF_FFFF
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0xB002_0000), 4)
            .unwrap(),
        0xFFFF_FFFF
    );

    // Ring IVSHMEM doorbell targeting peer 1 vector 3
    bus.dispatch_write(GuestPhysAddr::new(0xB100_000C), 4, (1 << 16) | 3)
        .unwrap();
    let events = bus
        .ivshmem_devices_mut()
        .next()
        .unwrap()
        .take_pending_doorbells();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].target_peer, 1);
    assert_eq!(events[0].vector_id, 3);
}

#[test]
fn vdev_bus_rejects_straddling_and_unaligned_accesses() {
    let mut bus = VdevBus::new();
    bus.register(VdevSlot::Pl011(Vpl011::new(
        Vpl011::DEFAULT_BASE,
        Vpl011::DEFAULT_IRQ,
    )))
    .unwrap();

    // Access straddling the end of 4 KiB Vpl011 region (0xFFE + 4 > 0x1000) must fail.
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0FFE), 4),
        Err(VdevError::InvalidOffset(0xFFE))
    );
    assert_eq!(
        bus.dispatch_write(GuestPhysAddr::new(0x0900_0FFE), 4, 0),
        Err(VdevError::InvalidOffset(0xFFE))
    );
    // Invalid MMIO access size (0 or 3 bytes).
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0000), 0),
        Err(VdevError::InvalidSize(0))
    );
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0000), 3),
        Err(VdevError::InvalidSize(3))
    );
    // Unaligned 4-byte read at offset 0x02 inside Vpl011.
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0002), 4),
        Err(VdevError::InvalidOffset(0x02))
    );
    // 1-byte read of CR (0x0301) must mask to 0x01.
    assert_eq!(
        bus.dispatch_read(GuestPhysAddr::new(0x0900_0030), 1)
            .unwrap(),
        0x01
    );
}

#[test]
fn vsyscfg_rockchip_hiword_write_enable_and_set_clear_only_semantics() {
    let rules = alloc::vec![
        // Rockchip hiword-masked register: upper 16 bits = write-enable for lower 16 bits.
        SysRegAcl {
            name: "CRU_GATE_CON10".into(),
            reg_addr: 0xFDD2_0328,
            write_mask: 0x000F_000F,
            set_only_mask: 0x0000_0004,   // bit 2: set-only (0 -> 1)
            clear_only_mask: 0x0000_0003, // bits 0..1: clear-only (1 -> 0)
            cache_value: 0x0000_0003,     // bits 0 and 1 initially 1
        },
        // Standard (non-hiword) bitmask register.
        SysRegAcl {
            name: "STD_CTL".into(),
            reg_addr: 0xFDD2_0400,
            write_mask: 0x0000_00FF,
            set_only_mask: 0x0000_0001,
            clear_only_mask: 0x0000_0002,
            cache_value: 0x0000_0002,
        },
    ];
    let mut syscfg = Vsyscfg::from_rules(rules).unwrap();

    // 1. Writing without upper-16 write-enable strobe must NOT modify lower-16 bits!
    syscfg.write(0x328, 4, 0x0000_000C).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0328), Some(0x0000_0003));

    // 2. Clear bit 0 only (hiword strobe 0x0001, data 0x0000): bit 1 MUST remain preserved (1)!
    syscfg.write(0x328, 4, 0x0001_0000).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0328), Some(0x0001_0002));

    // 3. Attempt to re-set clear-only bit 0 + set forbidden bit 4 (strobe 0x0015, data 0x0015):
    //    bit 4 strobe stripped by write_mask, bit 0 blocked by clear_only, bit 2 set (0 -> 1).
    syscfg.write(0x328, 4, 0x0015_0015).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0328), Some(0x0005_0006));

    // 4. Attempt to clear set-only bit 2 (strobe 0x0004, data 0x0000): bit 2 MUST stay 1!
    syscfg.write(0x328, 4, 0x0004_0000).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0328), Some(0x0004_0006));

    // 5. Standard register: set_only bit 0 stays 0 when guest writes 0 to bit 0!
    syscfg.write(0x400, 4, 0x0000_0012).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0400), Some(0x0000_0012));
    // Now set bit 0 and clear bit 1.
    syscfg.write(0x400, 4, 0x0000_0011).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0400), Some(0x0000_0011));
    // Attempting to clear bit 0 or set bit 1 must be blocked.
    syscfg.write(0x400, 4, 0x0000_0002).unwrap();
    assert_eq!(syscfg.cached_value(0xFDD2_0400), Some(0x0000_0001));

    // 6. Unaligned 4-byte access rejected.
    assert_eq!(syscfg.read(0x32A, 4), Err(VdevError::InvalidOffset(0x32A)));
}

#[test]
fn ivshmem_bar2_preserves_high_addresses_across_probe_and_restore() {
    const BAR2: u64 = 0x1_0018;
    const BAR3: u64 = BAR2 + 4;
    let mut bus = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    bus.add_function(VpciFunction::ivshmem(
        0x0010,
        0xb100_0000,
        0x12_9020_0000,
        0x20_0000,
    ));
    let low = bus.read(BAR2, 4).unwrap();
    let high = bus.read(BAR3, 4).unwrap();
    assert_eq!(low, 0x9020_000c); // prefetchable, 64-bit memory
    assert_eq!(high, 0x12);
    bus.write(BAR2, 4, u32::MAX as u64).unwrap();
    bus.write(BAR3, 4, u32::MAX as u64).unwrap();
    assert_eq!(bus.read(BAR2, 4), Ok(0xffe0_000c));
    assert_eq!(bus.read(BAR3, 4), Ok(0xffff_ffff));
    bus.write(BAR2, 4, low).unwrap();
    bus.write(BAR3, 4, high).unwrap();
    assert_eq!(bus.read(BAR2, 4), Ok(low));
    assert_eq!(bus.read(BAR3, 4), Ok(high));
    bus.write(BAR3, 1, 0x21).unwrap();
    assert_eq!(bus.read(BAR3, 4), Ok(0x21));
    assert_eq!(bus.read(BAR2, 4), Ok(low));

    // Existing low-address guests keep their original 32-bit BAR encoding.
    bus.add_function(VpciFunction::ivshmem(
        0x0020,
        0xb100_1000,
        0x9000_0000,
        0x20_0000,
    ));
    assert_eq!(bus.read(0x2_0018, 4), Ok(0x9000_0008));
    bus.write(0x2_001c, 4, u32::MAX as u64).unwrap();
    assert_eq!(bus.read(0x2_001c, 4), Ok(0));
}

#[test]
fn vpci_ecam_alignment_and_bdf_bounds() {
    let mut vpci = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    vpci.add_function(VpciFunction::ivshmem(
        0x0010,
        0xB100_0000,
        0x9000_0000,
        0x3000,
    ));

    // Unaligned 2-byte or 4-byte ECAM accesses must be rejected (no cross-DWORD straddling).
    assert_eq!(
        vpci.read(0x1_0002, 4),
        Err(VdevError::InvalidOffset(0x1_0002))
    );
    assert_eq!(
        vpci.write(0x1_0001, 2, 0),
        Err(VdevError::InvalidOffset(0x1_0001))
    );
    assert_eq!(
        vpci.read(0x1_0FFE, 4),
        Err(VdevError::InvalidOffset(0x1_0FFE))
    );
    // Out-of-ECAM-bounds access rejected.
    assert_eq!(
        vpci.read(Vpci::DEFAULT_ECAM_SIZE, 4),
        Err(VdevError::InvalidOffset(Vpci::DEFAULT_ECAM_SIZE))
    );
    // Non-power-of-two BAR2 size (0x3000) rounds up to 0x4000 for valid PCI BAR probe mask.
    vpci.write(0x1_0018, 4, 0xFFFF_FFFF).unwrap();
    let probe = vpci.read(0x1_0018, 4).unwrap();
    assert_eq!(probe & !0xF, 0xFFFF_C000);
}

#[test]
fn ivshmem_peer_vector_bounds_and_virtio_queue_sel_isolation() {
    let mut ivshm = IvshmemDevice::new(
        "ipc-bounds",
        VmId::new(1),
        GuestPhysAddr::new(0xB100_0000),
        0,
        2,
        IrqId(90),
    );
    // Out-of-range peer (>= max_peers) and vector (>= 32) must be rejected.
    assert!(!ivshm.try_ring_doorbell(2, 0));
    assert!(!ivshm.try_ring_doorbell(1, 32));
    assert!(!ivshm.receive_doorbell(32));
    assert_eq!(ivshm.read(IvshmemDevice::REG_INT_STATUS, 4).unwrap(), 0);
    // Partial-width write to doorbell must fail.
    assert_eq!(
        ivshm.write(IvshmemDevice::REG_DOORBELL, 2, 0),
        Err(VdevError::InvalidSize(2))
    );
    // Valid doorbell succeeds.
    assert!(ivshm.try_ring_doorbell(1, 31));
    assert!(ivshm.receive_doorbell(31));
    assert_eq!(
        ivshm.read(IvshmemDevice::REG_INT_STATUS, 4).unwrap(),
        1u64 << 31
    );

    // VirtioMmioTrap: queue_sel >= 4 must NOT clobber queue 3 and QueueNumMax must return 0.
    let mut trap = VirtioMmioTrap::new(
        "virtio-net0",
        VmId::new(1),
        GuestPhysAddr::new(0x0A00_0000),
        IrqId(72),
        VirtioDeviceKind::Net,
    );
    trap.write(0x030, 4, 3).unwrap();
    trap.write(0x038, 4, 64).unwrap();
    trap.write(0x044, 4, 1).unwrap();
    // Now select invalid queue 9 and attempt writes.
    trap.write(0x030, 4, 9).unwrap();
    assert_eq!(trap.read(0x034, 4).unwrap(), 0);
    trap.write(0x038, 4, 999).unwrap();
    trap.write(0x044, 4, 0).unwrap();
    // Queue 3 must remain untouched!
    assert_eq!(trap.queue_addrs(3), Some((64, 0, 0, 0)));
    // Invalid queue notify ignored.
    trap.write(0x050, 4, 7).unwrap();
    assert!(trap.take_kicks().is_empty());
}

#[test]
fn virtio_reset_forgets_queued_work_and_allows_fresh_negotiation() {
    let mut trap = VirtioMmioTrap::new(
        "virtio-net0",
        VmId::new(1),
        GuestPhysAddr::new(0x0A00_0000),
        IrqId(72),
        VirtioDeviceKind::Net,
    );
    trap.write(0x014, 4, 1).unwrap(); // DeviceFeaturesSel
    trap.write(0x024, 4, 1).unwrap(); // DriverFeaturesSel
    trap.write(0x020, 4, 1).unwrap();
    for queue in 0..=1 {
        trap.write(0x030, 4, queue).unwrap();
        trap.write(0x038, 4, 8).unwrap();
        for offset in [0x080, 0x090, 0x0a0] {
            trap.write(offset, 4, 0x1000 * (offset + queue)).unwrap();
            trap.write(offset + 4, 4, 1).unwrap();
        }
        trap.write(0x044, 4, 1).unwrap();
    }
    trap.write(0x070, 4, 15).unwrap(); // DRIVER_OK
    trap.write(0x050, 4, 1).unwrap();
    trap.raise_used_buffer_irq();
    assert_eq!(trap.pending_kicks.len(), 1);

    trap.write(0x070, 4, 0).unwrap(); // Device reset
    assert!(trap.take_kicks().is_empty());
    assert_eq!(trap.read(0x060, 4), Ok(0));
    assert_eq!(trap.read(0x070, 4), Ok(0));
    assert_eq!(trap.read(0x010, 4), Ok(0));
    assert_eq!(trap.driver_features_sel, 0);
    assert_eq!(trap.driver_features, 0);
    for queue in 0..=1 {
        assert_eq!(trap.queue_addrs(queue), None);
        assert_eq!(trap.queue_num[queue], 0);
        assert_eq!(trap.queue_desc[queue], 0);
        assert_eq!(trap.queue_driver[queue], 0);
        assert_eq!(trap.queue_device[queue], 0);
    }

    // Selection is back at queue 0. Only the new notification reaches Dom0.
    trap.write(0x038, 4, 16).unwrap();
    trap.write(0x080, 4, 0x1000).unwrap();
    trap.write(0x090, 4, 0x2000).unwrap();
    trap.write(0x0a0, 4, 0x3000).unwrap();
    trap.write(0x044, 4, 1).unwrap();
    trap.write(0x070, 4, 15).unwrap();
    trap.write(0x050, 4, 0).unwrap();
    assert_eq!(trap.queue_addrs(0), Some((16, 0x1000, 0x2000, 0x3000)));
    let kicks = trap.take_kicks();
    assert_eq!(kicks.len(), 1);
    assert_eq!(kicks[0].queue_index, 0);
    assert_eq!(kicks[0].device_name, "virtio-net0");
    assert_eq!(kicks[0].irq, IrqId(72));
}

#[test]
fn vpl011_tx_hook_never_stalls_txff_after_capacity() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static HOOK_BYTES: AtomicUsize = AtomicUsize::new(0);
    fn count_hook(_b: u8) {
        HOOK_BYTES.fetch_add(1, Ordering::Relaxed);
    }

    HOOK_BYTES.store(0, Ordering::Relaxed);
    let mut uart = Vpl011::new(Vpl011::DEFAULT_BASE, Vpl011::DEFAULT_IRQ);
    uart.set_tx_hook(Some(count_hook));

    for i in 0..5000u32 {
        uart.write(0x00, 1, (b'A' + (i % 26) as u8) as u64).unwrap();
    }
    assert_eq!(HOOK_BYTES.load(Ordering::Relaxed), 5000);
    let fr = uart.read(0x18, 4).unwrap() as u32;
    assert_eq!(fr & pl011_reg::FR_TXFF, 0);
    assert_ne!(fr & pl011_reg::FR_TXFE, 0);
}

#[test]
fn small_and_large_buses_apply_the_same_bounds_on_cold_and_cached_hits() {
    for count in [1, 8, 9, 16] {
        let mut bus = VdevBus::new();
        // Insert in reverse order so the cached index changes as slots move.
        for index in (0..count).rev() {
            let base = GuestPhysAddr::new(0x1000 + index * 0x2000);
            bus.register(VdevSlot::Pl011(Vpl011::new(base, Vpl011::DEFAULT_IRQ)))
                .unwrap();
        }
        for idx in (0..count).rev() {
            let base = 0x1000 + idx * 0x2000;
            for _ in 0..2 {
                assert_eq!(
                    bus.find_device_idx(base + 0xffc, 8),
                    Err(VdevError::InvalidOffset(0xffc))
                );
                assert_eq!(
                    bus.find_device_idx(base + 0xffc, 4),
                    Ok((idx as usize, 0xffc))
                );
                assert_eq!(bus.find_device_idx(base - 1, 1), Err(VdevError::NotFound));
                assert_eq!(
                    bus.find_device_idx(base + 0x1000, 1),
                    Err(VdevError::NotFound)
                );
            }
        }
        assert_eq!(bus.find_device_idx(u64::MAX, 8), Err(VdevError::NotFound));
        for width in [0, 3, 5, 7, 9, 16, 128, 255] {
            assert_eq!(
                bus.find_device_idx(0x1000, width),
                Err(VdevError::InvalidSize(width))
            );
        }
    }
}

#[test]
fn pl011_checks_direct_access_width_alignment_and_page_bounds() {
    let mut uart = Vpl011::new(Vpl011::DEFAULT_BASE, Vpl011::DEFAULT_IRQ);
    for size in [1, 2, 4] {
        let last = Vpl011::DEFAULT_SIZE - u64::from(size);
        assert!(uart.read(last, size).is_ok());
        assert!(uart.write(last, size, 0).is_ok());
        for offset in [last + 1, Vpl011::DEFAULT_SIZE, u64::MAX] {
            assert_eq!(
                uart.read(offset, size),
                Err(VdevError::InvalidOffset(offset))
            );
            assert_eq!(
                uart.write(offset, size, 0),
                Err(VdevError::InvalidOffset(offset))
            );
        }
    }
    for size in [0, 3, 8] {
        assert_eq!(uart.read(0, size), Err(VdevError::InvalidSize(size)));
        assert_eq!(uart.write(0, size, 0), Err(VdevError::InvalidSize(size)));
    }
}
