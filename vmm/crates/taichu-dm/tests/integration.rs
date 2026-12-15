// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use std::fs::OpenOptions;
use std::io::Write;

use taichu_arch::{GuestPhysAddr, PhysAddr, VcpuId, VmId};
use taichu_config::presets::qemu_virt_preset;
use taichu_core::{
    handle_sync_trap, LogLevel, MmioDevice, PartitionManager, PhysFrameAllocator,
    PriorityScheduler, TelemetryRing, TrapOutcome,
};
use taichu_dm::{
    FileBlockBackend, GuestMemoryMap, MemoryBlockBackend, RingNetBackend, SplitVirtqueue,
    VirtioBlkDevice, VirtioConsoleDevice, VirtioNetDevice, VirtioNetHdr, VringDesc, SECTOR_SIZE,
    VIRTIO_BLK_S_OK, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
    VIRTIO_NET_HDR_LEN, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VRING_DESC_SIZE,
};

fn make_dabt_esr(is_write: bool, size: u8, srt: u8) -> u64 {
    let sas = match size {
        1 => 0u64,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    let mut raw = (0x24u64 << 26) | (1 << 25) | (1 << 24) | (sas << 22) | ((srt as u64) << 16);
    if is_write {
        raw |= 1 << 6;
    }
    raw
}

#[test]
fn virtio_mmio_trap_to_taichu_dm_blk_end_to_end() {
    let cfg = qemu_virt_preset();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Info);

    // Guest Dom0 configures VirtIO-Blk MMIO trap @ 0x0a00_3e00 (queue 0, 8 descriptors)
    let virtio_blk_mmio = 0x0a00_3e00u64;
    let desc_gpa = 0x5000_0000u64;
    let avail_gpa = 0x5000_1000u64;
    let used_gpa = 0x5000_2000u64;

    let writes = [
        (0x030u64, 0u64),   // QueueSel = 0
        (0x038, 8),         // QueueNum = 8
        (0x080, desc_gpa),  // QueueDescLow
        (0x084, 0),         // QueueDescHigh
        (0x090, avail_gpa), // QueueDriverLow
        (0x094, 0),         // QueueDriverHigh
        (0x0A0, used_gpa),  // QueueDeviceLow
        (0x0A4, 0),         // QueueDeviceHigh
        (0x044, 1),         // QueueReady = 1
        (0x050, 0),         // QueueNotify(queue 0)
    ];

    let mut frame = taichu_arch::context::TrapFrame::new();
    for (off, val) in writes {
        frame.esr_el2 = make_dabt_esr(true, 4, 1);
        frame.x[1] = val;
        frame.hpfar_el2 = ((virtio_blk_mmio + off) >> 12) << 4;
        frame.far_el2 = (virtio_blk_mmio + off) & 0xFFF;
        assert_eq!(
            handle_sync_trap(
                &mut mgr.partitions[0],
                0,
                &mut frame,
                &mut sched,
                &telemetry
            ),
            TrapOutcome::AdvanceAndResume
        );
    }

    let kicks = mgr.drain_virtio_kicks();
    assert_eq!(kicks.len(), 1);
    assert_eq!(kicks[0].vm_id, VmId::new(1));
    assert_eq!(kicks[0].device_name, "virtio-blk0");
    assert_eq!(kicks[0].queue_index, 0);

    let trap = mgr.partitions[0]
        .vdev_bus
        .virtio_traps_mut()
        .find(|t| t.base() == GuestPhysAddr::new(virtio_blk_mmio))
        .unwrap();
    let (q_num, q_desc, q_avail, q_used) = trap.queue_addrs(0).unwrap();

    // Dom0 taichu-dm attaches GuestMemoryMap + SplitVirtqueue from trapped addresses
    let mut mem = GuestMemoryMap::new();
    mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x2_0000)
        .unwrap();
    let mut vq = SplitVirtqueue::new(
        &mem,
        q_num as u16,
        GuestPhysAddr::new(q_desc),
        GuestPhysAddr::new(q_avail),
        GuestPhysAddr::new(q_used),
    )
    .unwrap();

    let mut blk = VirtioBlkDevice::new(MemoryBlockBackend::new(32, false, "TAICHU-QEMU-BLK"));

    // Submit WRITE + FLUSH + READ + GET_ID
    let hdr_gpa = GuestPhysAddr::new(0x5000_4000);
    let data_gpa = GuestPhysAddr::new(0x5000_5000);
    let status_gpa = GuestPhysAddr::new(0x5000_6000);
    let payload = vec![0x5Au8; SECTOR_SIZE];

    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
    hdr[8..16].copy_from_slice(&2u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    mem.write_bytes(data_gpa, &payload).unwrap();

    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 1,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc))
    .unwrap();
    VringDesc {
        addr: data_gpa,
        len: SECTOR_SIZE as u32,
        flags: VRING_DESC_F_NEXT,
        next: 2,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + VRING_DESC_SIZE))
    .unwrap();
    VringDesc {
        addr: status_gpa,
        len: 1,
        flags: VRING_DESC_F_WRITE,
        next: 0,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 2 * VRING_DESC_SIZE))
    .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 4), 0)
        .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 2), 1)
        .unwrap();

    assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
    let mut st = [0u8; 1];
    mem.read_bytes(status_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Flush + GetId
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 2,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 3 * VRING_DESC_SIZE))
    .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 6), 3)
        .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 2), 2)
        .unwrap();
    assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);

    let id_gpa = GuestPhysAddr::new(0x5000_7000);
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_GET_ID.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 5,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 4 * VRING_DESC_SIZE))
    .unwrap();
    VringDesc {
        addr: id_gpa,
        len: 20,
        flags: VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
        next: 2,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 5 * VRING_DESC_SIZE))
    .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 8), 4)
        .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 2), 3)
        .unwrap();
    assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);

    let mut id_out = [0u8; 20];
    mem.read_bytes(id_gpa, &mut id_out).unwrap();
    assert!(id_out.starts_with(b"TAICHU-QEMU-BLK"));

    // Read back via VIRITO_BLK_T_IN
    let rd_gpa = GuestPhysAddr::new(0x5000_8000);
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 7,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 6 * VRING_DESC_SIZE))
    .unwrap();
    VringDesc {
        addr: rd_gpa,
        len: SECTOR_SIZE as u32,
        flags: VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
        next: 2,
    }
    .write_to(&mut mem, GuestPhysAddr::new(q_desc + 7 * VRING_DESC_SIZE))
    .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 10), 6)
        .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(q_avail + 2), 4)
        .unwrap();
    assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
    let mut rd_buf = vec![0u8; SECTOR_SIZE];
    mem.read_bytes(rd_gpa, &mut rd_buf).unwrap();
    assert_eq!(rd_buf, payload);

    // Raise completion interrupt on VirtioMmioTrap -> vGICv3 injection!
    trap.raise_used_buffer_irq();
    let irq = trap.irq();
    mgr.partitions[0].vgic.inject_irq(VcpuId::BSP, irq, None);
    assert!(mgr.partitions[0].vgic.is_pending(VcpuId::BSP, irq));
}

#[test]
fn file_backed_blk_and_net_console_devices() {
    let tmp = std::env::temp_dir().join("taichu_dm_blk_test.img");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        f.write_all(&vec![0u8; SECTOR_SIZE * 8]).unwrap();
    }

    let mut mem = GuestMemoryMap::new();
    mem.add_region(GuestPhysAddr::new(0x6000_0000), 0x2_0000)
        .unwrap();
    let mut vq = SplitVirtqueue::new(
        &mem,
        8,
        GuestPhysAddr::new(0x6000_0000),
        GuestPhysAddr::new(0x6000_1000),
        GuestPhysAddr::new(0x6000_2000),
    )
    .unwrap();

    let fb = FileBlockBackend::open(&tmp, false, "FILE-BLK").unwrap();
    let mut blk = VirtioBlkDevice::new(fb);
    assert_eq!(blk.config.capacity_sectors, 8);

    let hdr_gpa = GuestPhysAddr::new(0x6000_4000);
    let data_gpa = GuestPhysAddr::new(0x6000_5000);
    let status_gpa = GuestPhysAddr::new(0x6000_6000);
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
    hdr[8..16].copy_from_slice(&1u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    mem.write_bytes(data_gpa, &vec![0x33u8; SECTOR_SIZE])
        .unwrap();

    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 1,
    }
    .write_to(&mut mem, GuestPhysAddr::new(0x6000_0000))
    .unwrap();
    VringDesc {
        addr: data_gpa,
        len: SECTOR_SIZE as u32,
        flags: VRING_DESC_F_NEXT,
        next: 2,
    }
    .write_to(&mut mem, GuestPhysAddr::new(0x6000_0000 + VRING_DESC_SIZE))
    .unwrap();
    VringDesc {
        addr: status_gpa,
        len: 1,
        flags: VRING_DESC_F_WRITE,
        next: 0,
    }
    .write_to(
        &mut mem,
        GuestPhysAddr::new(0x6000_0000 + 2 * VRING_DESC_SIZE),
    )
    .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(0x6000_1004), 0)
        .unwrap();
    mem.write_u16_le(GuestPhysAddr::new(0x6000_1002), 1)
        .unwrap();

    assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
    let _ = std::fs::remove_file(&tmp);

    // Quick sanity on VirtioNetDevice + VirtioConsoleDevice exports
    let net = VirtioNetDevice::new(RingNetBackend::new([0x52, 0x54, 0, 0, 0, 1], false, 4));
    assert_eq!(net.backend.mac, [0x52, 0x54, 0, 0, 0, 1]);
    let mut con = VirtioConsoleDevice::default();
    con.push_rx_bytes(b"ok");
    assert_eq!(VirtioNetHdr::default().to_bytes().len(), VIRTIO_NET_HDR_LEN);
    assert_eq!(net.stats.tx_packets, 0);
}

#[test]
fn file_backed_blk_sector_overflow_and_console_bounded_stream() {
    let tmp = std::env::temp_dir().join("taichu_dm_blk_overflow_test.img");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        f.write_all(&vec![0u8; SECTOR_SIZE * 4]).unwrap();
    }
    let mut fb = FileBlockBackend::open(&tmp, false, "OVERFLOW-BLK").unwrap();
    let mut buf = vec![0u8; SECTOR_SIZE];
    assert!(taichu_dm::BlockBackend::read_sectors(&mut fb, u64::MAX, &mut buf).is_err());
    assert!(taichu_dm::BlockBackend::read_sectors(&mut fb, 4, &mut buf).is_err());
    assert!(taichu_dm::BlockBackend::read_sectors(&mut fb, 0, &mut []).is_err());
    let _ = std::fs::remove_file(&tmp);

    // Console bounded buffer retains tail bytes without panicking when oversized input arrives.
    let mut con = VirtioConsoleDevice::new(64);
    let big: Vec<u8> = (0u8..128u8).collect();
    con.push_rx_bytes(&big);
    assert_eq!(con.rx_buf.len(), 64);
    assert_eq!(*con.rx_buf.front().unwrap(), 64);
    assert_eq!(*con.rx_buf.back().unwrap(), 127);
}
