// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use taichu_arch::context::TrapFrame;
use taichu_arch::gicv3::{gicd, ListRegister, LrState};
use taichu_arch::mmu::{FrameAllocator, Stage2Attr, Stage2PageTable, TableLevels, TlbInvalidator};
use taichu_arch::vgicv3::{GicV3HwLrs, VirtualGicV3};
use taichu_arch::{GuestPhysAddr, IrqId, PhysAddr, VcpuId, VmId};
use taichu_config::{
    decode_h1cfg, encode_h1cfg, qemu_virt_preset, validate_config, HyperSystemConfig,
    IvshmemChannelConfig, IvshmemPeer, MemoryRegion, PassthroughDevice, SchedPolicy, SysRegAcl,
    VmConfig, VmOsImages, VmType,
};
use taichu_core::{
    handle_sync_trap, hypercall_abi, IvshmemDevice, LogLevel, PartitionManager, PhysFrameAllocator,
    PriorityScheduler, TelemetryRing, TrapOutcome, VcpuKey, VcpuState, VdevBus, VdevSlot,
    VirtioMmioTrap, Vpci, VpciFunction, Vpl011, Vsyscfg, TAICHU_ABI_VERSION,
};
use taichu_dm::{
    GuestMemoryMap, MemoryBlockBackend, RingNetBackend, SplitVirtqueue, VirtioBlkDevice,
    VirtioNetDevice, VirtioNetHdr, VringDesc, SECTOR_SIZE, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN,
    VIRTIO_NET_HDR_LEN, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VRING_DESC_SIZE,
};

struct BenchRow {
    name: &'static str,
    metric: &'static str,
    value: String,
    unit: &'static str,
}

fn emit(
    rows: &mut Vec<BenchRow>,
    name: &'static str,
    metric: &'static str,
    val: f64,
    unit: &'static str,
) {
    let val_str = if (val - val.round()).abs() < 1e-6 && val.abs() >= 100.0 {
        format!("{:.0}", val)
    } else if val.abs() >= 100.0 {
        format!("{:.2}", val)
    } else {
        format!("{:.3}", val)
    };
    println!("BENCH|{name}|{metric}={val_str}|{unit}");
    rows.push(BenchRow {
        name,
        metric,
        value: val_str,
        unit,
    });
}

struct NoopTlb;
impl TlbInvalidator for NoopTlb {
    fn invalidate_el2_stage1(&mut self) {}
    fn invalidate_stage2_vm(&mut self, _vmid: VmId) {}
}

struct MockLrs {
    num_lrs: usize,
    hcr: u64,
    eisr: u64,
    lrs: [ListRegister; 16],
}

impl MockLrs {
    fn new(num_lrs: usize) -> Self {
        Self {
            num_lrs,
            hcr: 0,
            eisr: 0,
            lrs: [ListRegister::EMPTY; 16],
        }
    }
}

impl GicV3HwLrs for MockLrs {
    fn num_lrs(&self) -> usize {
        self.num_lrs
    }
    fn read_hcr(&self) -> u64 {
        self.hcr
    }
    fn write_hcr(&mut self, val: u64) {
        self.hcr = val;
    }
    fn read_eisr(&self) -> u64 {
        self.eisr
    }
    fn read_elrsr(&self) -> u64 {
        let mut mask = 0u64;
        for i in 0..self.num_lrs {
            if matches!(self.lrs[i].state, LrState::Invalid) {
                mask |= 1 << i;
            }
        }
        mask
    }
    fn read_lr(&self, idx: usize) -> ListRegister {
        self.lrs[idx]
    }
    fn write_lr(&mut self, idx: usize, lr: ListRegister) {
        self.lrs[idx] = lr;
    }
}

// 1. phys_alloc_100k
fn bench_phys_alloc(rows: &mut Vec<BenchRow>) {
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 4096)
        .expect("host arena 4096 frames");

    // Warm up
    for _ in 0..1000 {
        let pa = alloc.alloc_frame().unwrap();
        unsafe { alloc.dealloc_frame(pa) };
    }

    const ITERS: usize = 100_000;
    let t0 = Instant::now();
    for _ in 0..ITERS {
        let pa = black_box(alloc.alloc_frame().unwrap());
        unsafe { alloc.dealloc_frame(pa) };
    }
    let dt = t0.elapsed();
    let ns_per_op = dt.as_nanos() as f64 / ITERS as f64;
    let mops = (ITERS as f64 / dt.as_secs_f64()) / 1e6;
    emit(
        rows,
        "phys_alloc_100k",
        "single_alloc_free_ns_per_op",
        ns_per_op,
        "ns/op",
    );
    emit(
        rows,
        "phys_alloc_100k",
        "single_alloc_free_mops",
        mops,
        "Mops/s",
    );

    const CONTIG_ITERS: usize = 500;
    let vm1 = VmId::new(1);
    let t1 = Instant::now();
    for _ in 0..CONTIG_ITERS {
        let pa = black_box(alloc.alloc_contiguous_for_vm(vm1, 16, 16).unwrap());
        alloc.try_dealloc_contiguous(pa, 16).unwrap();
    }
    let dt1 = t1.elapsed();
    let contig_ns = dt1.as_nanos() as f64 / CONTIG_ITERS as f64;
    let contig_mops = (CONTIG_ITERS as f64 / dt1.as_secs_f64()) / 1e6;
    emit(
        rows,
        "phys_alloc_100k",
        "contig_16f_ns_per_op",
        contig_ns,
        "ns/op",
    );
    emit(
        rows,
        "phys_alloc_100k",
        "contig_16f_mops",
        contig_mops,
        "Mops/s",
    );
}

// 2. stage2_mmu_64m
fn bench_stage2_mmu(rows: &mut Vec<BenchRow>) {
    let mut alloc =
        PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 4096).expect("host arena");
    let mut s2 = Stage2PageTable::try_new(VmId::new(1), TableLevels::Level3_39Bit, &mut alloc)
        .expect("stage2 root");
    let mut tlb = NoopTlb;

    let before_frames = alloc.used_frames();
    let t_map = Instant::now();
    s2.map_region(
        GuestPhysAddr::new(0x4000_0000),
        PhysAddr::new(0x4000_0000),
        64 * 1024 * 1024,
        Stage2Attr::GUEST_RAM_RWX,
        &mut alloc,
    )
    .expect("map 64 MiB");
    let map_us = t_map.elapsed().as_nanos() as f64 / 1000.0;
    let pt_frames = alloc.used_frames() - before_frames;

    const LOOKUPS: usize = 100_000;
    let t_tr = Instant::now();
    let mut acc = 0u64;
    for i in 0..LOOKUPS {
        let off = ((i as u64) * 4096) & (64 * 1024 * 1024 - 1);
        let (pa, _attr) = s2
            .translate(GuestPhysAddr::new(0x4000_0000 + off), &alloc)
            .unwrap();
        acc = acc.wrapping_add(pa.as_u64());
    }
    black_box(acc);
    let tr_dt = t_tr.elapsed();
    let ns_per_translate = tr_dt.as_nanos() as f64 / LOOKUPS as f64;

    let t_unmap = Instant::now();
    s2.unmap_region(
        GuestPhysAddr::new(0x4000_0000),
        64 * 1024 * 1024,
        &mut alloc,
        &mut tlb,
    )
    .expect("unmap 64 MiB");
    let unmap_us = t_unmap.elapsed().as_nanos() as f64 / 1000.0;

    emit(rows, "stage2_mmu_64m", "map_64m_total_us", map_us, "us");
    emit(
        rows,
        "stage2_mmu_64m",
        "translate_ns_per_op",
        ns_per_translate,
        "ns/op",
    );
    emit(rows, "stage2_mmu_64m", "unmap_64m_total_us", unmap_us, "us");
    emit(
        rows,
        "stage2_mmu_64m",
        "pt_frames_allocated",
        pt_frames as f64,
        "frames",
    );
}

// 3. vgicv3_sync
fn bench_vgicv3(rows: &mut Vec<BenchRow>) {
    let mut vgic = VirtualGicV3::new(4, 256);
    let mut hw = MockLrs::new(4);

    vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
    vgic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 0xFFFF_FFFF);
    for intid in 32..64usize {
        vgic.emulate_gicd_write(gicd::IROUTER + intid * 8, 8, (intid % 4) as u64);
    }

    const IDLE_ITERS: usize = 50_000;
    let t_idle = Instant::now();
    for i in 0..IDLE_ITERS {
        let vcpu = VcpuId::new((i % 4) as u16);
        vgic.sync_to_lrs(vcpu, &mut hw);
    }
    black_box(hw.read_hcr());
    let idle_ns = t_idle.elapsed().as_nanos() as f64 / IDLE_ITERS as f64;
    emit(
        rows,
        "vgicv3_sync",
        "idle_sync_to_lrs_ns_per_op",
        idle_ns,
        "ns/op",
    );

    const ACTIVE_ITERS: usize = 50_000;
    let t_act = Instant::now();
    for i in 0..ACTIVE_ITERS {
        let vcpu_idx = (i % 4) as u16;
        let vcpu = VcpuId::new(vcpu_idx);
        let irq = IrqId::new(32 + (i % 4) as u32);
        vgic.inject_irq(vcpu, irq, None);
        vgic.sync_to_lrs(vcpu, &mut hw);
        hw.eisr = 1;
        vgic.sync_from_lrs(vcpu, &mut hw);
        hw.eisr = 0;
    }
    black_box(hw.read_hcr());
    let active_ns = t_act.elapsed().as_nanos() as f64 / ACTIVE_ITERS as f64;
    emit(
        rows,
        "vgicv3_sync",
        "inject_sync_cycle_ns_per_op",
        active_ns,
        "ns/op",
    );

    // Keep an unrelated IRQ active while another interrupt arrives and is retired.
    hw.lrs[0] = ListRegister {
        vintid: IrqId::new(7),
        state: LrState::Active,
        ..ListRegister::EMPTY
    };
    let t_busy = Instant::now();
    for _ in 0..ACTIVE_ITERS {
        vgic.inject_irq(VcpuId::BSP, IrqId::new(32), None);
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        black_box(hw.lrs[1]);
        hw.eisr = 1 << 1;
        vgic.sync_from_lrs(VcpuId::BSP, &mut hw);
        hw.eisr = 0;
    }
    let busy_ns = t_busy.elapsed().as_nanos() as f64 / ACTIVE_ITERS as f64;
    assert_eq!(hw.lrs[0].state, LrState::Active);
    emit(
        rows,
        "vgicv3_sync",
        "occupied_inject_cycle_ns",
        busy_ns,
        "ns/op",
    );

    // A single SPI routed to another vCPU must stay pending across local exits.
    vgic.inject_irq(VcpuId::BSP, IrqId::new(33), None);
    let t_remote = Instant::now();
    for _ in 0..ACTIVE_ITERS {
        vgic.sync_to_lrs(black_box(VcpuId::BSP), &mut hw);
    }
    let remote_ns = t_remote.elapsed().as_nanos() as f64 / ACTIVE_ITERS as f64;
    assert!(vgic.is_pending(VcpuId::new(1), IrqId::new(33)));
    emit(
        rows,
        "vgicv3_sync",
        "remote_spi_sync_ns",
        remote_ns,
        "ns/op",
    );
}

// 4. hvc_dispatch
// Host-side trap routing only. The embedded EL1 payload times the full EL2 round trip.
fn bench_hvc(rows: &mut Vec<BenchRow>) {
    let cfg = qemu_virt_preset();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(cfg.platform.cpu_count as usize);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let vm = &mut mgr.partitions[0];
    let mut frame = TrapFrame::new();
    frame.esr_el2 = (0x16 << 26) | (1 << 25); // HVC64
    const ITERS: usize = 500_000;
    for (level, metric) in [
        (LogLevel::Info, "get_version_info_ns"),
        (LogLevel::Debug, "get_version_debug_ns"),
    ] {
        let telemetry = TelemetryRing::new(level);
        let t = Instant::now();
        for _ in 0..ITERS {
            frame.x[0] = black_box(hypercall_abi::GET_VERSION);
            let outcome = handle_sync_trap(vm, 0, &mut frame, &mut sched, &telemetry);
            debug_assert_eq!(outcome, TrapOutcome::Resume);
            black_box(frame.x[0]);
        }
        let ns = t.elapsed().as_nanos() as f64 / ITERS as f64;
        assert_eq!(frame.x[0], TAICHU_ABI_VERSION);
        let expected = if level == LogLevel::Debug { ITERS } else { 0 };
        assert_eq!(telemetry.total_recorded(), expected as u64);
        emit(rows, "hvc_dispatch", metric, ns, "ns/op");
    }
}

// Include ESR decoding, GIC routing, register writeback and the PC advance.
// The direct bus benchmark below only measures the device lookup and access.
fn bench_mmio_trap(rows: &mut Vec<BenchRow>) {
    use taichu_arch::uart::pl011_reg;

    const ITERS: u64 = 1_000_000;
    let cfg = qemu_virt_preset();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(cfg.platform.cpu_count as usize);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let vm = &mut mgr.partitions[0];
    let telemetry = TelemetryRing::new(LogLevel::Info);
    for (metric, offset, write) in [
        ("pl011_fr_read_ns", pl011_reg::FR, false),
        ("pl011_imsc_write_ns", pl011_reg::IMSC, true),
    ] {
        let mut frame = TrapFrame::new();
        // Lower-EL data abort, 32-bit instruction, valid ISS, 4-byte transfer using W0.
        frame.esr_el2 = (0x24 << 26) | (1 << 25) | (1 << 24) | (2 << 22) | (u64::from(write) << 6);
        frame.hpfar_el2 = (cfg.platform.uart.base_addr >> 12) << 4;
        frame.far_el2 = offset as u64;
        frame.x[0] = 0x10;
        let start = Instant::now();
        for _ in 0..ITERS {
            black_box(handle_sync_trap(vm, 0, &mut frame, &mut sched, &telemetry));
        }
        let ns = start.elapsed().as_nanos() as f64 / ITERS as f64;
        assert_eq!(frame.elr_el2, ITERS * 4);
        assert_eq!(frame.x[0], if write { 0x10 } else { 0x90 });
        assert_eq!(telemetry.total_recorded(), 0);
        emit(rows, "mmio_trap", metric, ns, "ns/op");
    }
}

// 5. sched_64vcpu
fn bench_sched(rows: &mut Vec<BenchRow>) {
    let mut sched = PriorityScheduler::new(4);
    let mut keys = Vec::with_capacity(64);
    for i in 0..64u16 {
        let vm = VmId::new((i / 4) + 1);
        let vcpu = VcpuId::new(i % 4);
        let pcpu = (i % 4) as u32;
        let prio = (i * 4) as u8;
        sched
            .register_vcpu(
                vm,
                vcpu,
                pcpu,
                prio,
                SchedPolicy::RoundRobin,
                4,
                VcpuState::Ready,
            )
            .unwrap();
        keys.push(VcpuKey::new(vm, vcpu));
    }
    for pcpu in 0..4u32 {
        let _ = sched.schedule_next(pcpu);
    }

    const ITERS: usize = 100_000;
    let t0 = Instant::now();
    for i in 0..ITERS {
        let pcpu = (i % 4) as u32;
        match i % 4 {
            0 | 1 => {
                black_box(sched.on_timer_tick(pcpu));
            }
            2 => {
                let k = keys[i % 64];
                let _ = black_box(sched.block_vcpu(k));
                let _ = black_box(sched.wake_vcpu(k));
            }
            _ => {
                black_box(sched.schedule_next(pcpu));
            }
        }
    }
    let ns_per_op = t0.elapsed().as_nanos() as f64 / ITERS as f64;
    emit(
        rows,
        "sched_64vcpu",
        "sched_op_ns_per_op",
        ns_per_op,
        "ns/op",
    );
}

// 6. vdev_mmio_100k
fn bench_vdev_mmio(rows: &mut Vec<BenchRow>) {
    let mut bus = VdevBus::new();
    let vpl011 = Vpl011::new(GuestPhysAddr::new(0x0900_0000), IrqId::new(33));
    bus.register(VdevSlot::Pl011(vpl011)).unwrap();

    let acls: Vec<SysRegAcl> = (0..32u64)
        .map(|i| SysRegAcl {
            name: format!("CRU_{i}"),
            reg_addr: 0xFDD2_0300 + i * 4,
            write_mask: 0xFFFF_FFFF,
            set_only_mask: 0,
            clear_only_mask: 0,
            cache_value: 0x1234_0000 + i,
        })
        .collect();
    let vsyscfg = Vsyscfg::new(GuestPhysAddr::new(0xFDD2_0000), 0x1000, acls);
    bus.register(VdevSlot::Syscfg(vsyscfg)).unwrap();

    let mut vpci = Vpci::new(Vpci::DEFAULT_ECAM_BASE, Vpci::DEFAULT_ECAM_SIZE);
    for dev in 0..16u16 {
        let bdf = dev << 3;
        vpci.add_function(VpciFunction::ivshmem(
            bdf,
            0x1000_0000 + (dev as u64) * 0x1000,
            0x9000_0000 + (dev as u64) * 0x10_0000,
            0x10_0000,
        ));
    }
    bus.register(VdevSlot::PciEcam(vpci)).unwrap();

    let ivsh = IvshmemDevice::new(
        "ivshmem-ipc0",
        VmId::new(1),
        GuestPhysAddr::new(0x0A10_0000),
        0,
        2,
        IrqId::new(60),
    );
    bus.register(VdevSlot::Ivshmem(ivsh)).unwrap();

    let vtrap = VirtioMmioTrap::new(
        "virtio-blk0",
        VmId::new(1),
        GuestPhysAddr::new(0x0A00_3E00),
        IrqId::new(79),
        taichu_config::VirtioDeviceKind::Blk,
    );
    bus.register(VdevSlot::VirtioTrap(vtrap)).unwrap();

    let mut acc = 0u64;
    let t0 = Instant::now();
    // 50,000 burst hits on Vpl011
    for i in 0..50_000usize {
        if i % 2 == 0 {
            acc = acc.wrapping_add(
                bus.dispatch_read(GuestPhysAddr::new(0x0900_0018), 4)
                    .unwrap(),
            );
        } else {
            bus.dispatch_write(GuestPhysAddr::new(0x0900_0000), 1, b'A' as u64)
                .unwrap();
        }
    }
    // 50,000 lookups across Vsyscfg / Vpci / Ivshmem / VirtioTrap
    for i in 0..50_000usize {
        match i % 4 {
            0 => {
                let reg = 0xFDD2_0300 + ((i % 32) as u64) * 4;
                acc = acc.wrapping_add(bus.dispatch_read(GuestPhysAddr::new(reg), 4).unwrap());
            }
            1 => {
                let dev = (i % 16) as u64;
                let ecam_addr = Vpci::DEFAULT_ECAM_BASE.as_u64() + (dev << 15);
                acc =
                    acc.wrapping_add(bus.dispatch_read(GuestPhysAddr::new(ecam_addr), 4).unwrap());
            }
            2 => {
                acc = acc.wrapping_add(
                    bus.dispatch_read(GuestPhysAddr::new(0x0A10_0008), 4)
                        .unwrap(),
                );
            }
            _ => {
                acc = acc.wrapping_add(
                    bus.dispatch_read(GuestPhysAddr::new(0x0A00_3E00), 4)
                        .unwrap(),
                );
            }
        }
    }
    black_box(acc);
    let ns_per_op = t0.elapsed().as_nanos() as f64 / 100_000.0;
    emit(
        rows,
        "vdev_mmio_100k",
        "mmio_dispatch_ns_per_op",
        ns_per_op,
        "ns/op",
    );
}

// 7. dm_virtio_20k
fn bench_dm_virtio(rows: &mut Vec<BenchRow>) {
    // 7a: VirtioBlk 20,000 x 4 KiB reads
    let mut mem = GuestMemoryMap::new();
    mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x10_0000)
        .unwrap();

    let desc_gpa = GuestPhysAddr::new(0x5000_0000);
    let avail_gpa = GuestPhysAddr::new(0x5000_2000);
    let used_gpa = GuestPhysAddr::new(0x5000_4000);
    let qsize = 64u16;
    let mut vq = SplitVirtqueue::new(&mem, qsize, desc_gpa, avail_gpa, used_gpa).unwrap();

    let mut disk_data = vec![0u8; 256 * SECTOR_SIZE];
    for (idx, b) in disk_data.iter_mut().enumerate() {
        *b = (idx & 0xFF) as u8;
    }
    let backend = MemoryBlockBackend::from_bytes(disk_data, false, "TAICHU-BENCH-BLK");
    let mut blk = VirtioBlkDevice::new(backend);

    let hdr_gpa = GuestPhysAddr::new(0x5001_0000);
    let data_gpa = GuestPhysAddr::new(0x5002_0000);
    let status_gpa = GuestPhysAddr::new(0x5003_0000);
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();

    // Set up descriptor chain 0 -> 1 -> 2
    VringDesc {
        addr: hdr_gpa,
        len: 16,
        flags: VRING_DESC_F_NEXT,
        next: 1,
    }
    .write_to(&mut mem, desc_gpa)
    .unwrap();
    VringDesc {
        addr: data_gpa,
        len: 4096,
        flags: VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
        next: 2,
    }
    .write_to(
        &mut mem,
        GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
    )
    .unwrap();
    VringDesc {
        addr: status_gpa,
        len: 1,
        flags: VRING_DESC_F_WRITE,
        next: 0,
    }
    .write_to(
        &mut mem,
        GuestPhysAddr::new(desc_gpa.as_u64() + 2 * VRING_DESC_SIZE),
    )
    .unwrap();

    const BLK_ITERS: usize = 20_000;
    let t_blk = Instant::now();
    for i in 0..BLK_ITERS {
        let sector = ((i * 8) % 248) as u64;
        mem.write_bytes(
            GuestPhysAddr::new(hdr_gpa.as_u64() + 8),
            &sector.to_le_bytes(),
        )
        .unwrap();
        let slot = (i as u16) % qsize;
        mem.write_u16_le(
            GuestPhysAddr::new(avail_gpa.as_u64() + 4 + (slot as u64) * 2),
            0,
        )
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), (i + 1) as u16)
            .unwrap();
        let n = blk.process_queue(&mut vq, &mut mem).unwrap();
        debug_assert_eq!(n, 1);
    }
    let dt_blk = t_blk.elapsed();
    let mut st = [0u8; 1];
    mem.read_bytes(status_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    assert_eq!(blk.stats.reads, BLK_ITERS as u64);
    let blk_iops = BLK_ITERS as f64 / dt_blk.as_secs_f64();
    let blk_mbps = (BLK_ITERS as f64 * 4096.0) / (1024.0 * 1024.0 * dt_blk.as_secs_f64());
    emit(rows, "dm_virtio_20k", "blk_4k_read_iops", blk_iops, "IOPS");
    emit(rows, "dm_virtio_20k", "blk_4k_read_mbps", blk_mbps, "MB/s");

    // 7b: VirtioNet 20,000 x 1500B TX/RX frames
    let mut net_mem = GuestMemoryMap::new();
    net_mem
        .add_region(GuestPhysAddr::new(0x6000_0000), 0x10_0000)
        .unwrap();
    let tx_desc = GuestPhysAddr::new(0x6000_0000);
    let tx_avail = GuestPhysAddr::new(0x6000_2000);
    let tx_used = GuestPhysAddr::new(0x6000_4000);
    let rx_desc = GuestPhysAddr::new(0x6000_6000);
    let rx_avail = GuestPhysAddr::new(0x6000_8000);
    let rx_used = GuestPhysAddr::new(0x6000_a000);
    let mut tx_vq = SplitVirtqueue::new(&net_mem, qsize, tx_desc, tx_avail, tx_used).unwrap();
    let mut rx_vq = SplitVirtqueue::new(&net_mem, qsize, rx_desc, rx_avail, rx_used).unwrap();

    let net_backend = RingNetBackend::new([0x52, 0x54, 0xAA, 0xBB, 0xCC, 0xDD], true, 64);
    let mut net = VirtioNetDevice::new(net_backend);

    const FRAME_LEN: usize = 1500;
    let tx_buf = GuestPhysAddr::new(0x6001_0000);
    let rx_buf = GuestPhysAddr::new(0x6002_0000);
    let mut pkt = Vec::with_capacity(VIRTIO_NET_HDR_LEN + FRAME_LEN);
    pkt.extend_from_slice(&VirtioNetHdr::default().to_bytes());
    pkt.resize(VIRTIO_NET_HDR_LEN + FRAME_LEN, 0x5A);
    net_mem.write_bytes(tx_buf, &pkt).unwrap();

    VringDesc {
        addr: tx_buf,
        len: pkt.len() as u32,
        flags: 0,
        next: 0,
    }
    .write_to(&mut net_mem, tx_desc)
    .unwrap();
    VringDesc {
        addr: rx_buf,
        len: (VIRTIO_NET_HDR_LEN + FRAME_LEN) as u32,
        flags: VRING_DESC_F_WRITE,
        next: 0,
    }
    .write_to(&mut net_mem, rx_desc)
    .unwrap();

    const NET_ITERS: usize = 20_000;
    let t_net = Instant::now();
    for i in 0..NET_ITERS {
        let slot = (i as u16) % qsize;
        let next_idx = (i + 1) as u16;
        net_mem
            .write_u16_le(
                GuestPhysAddr::new(tx_avail.as_u64() + 4 + (slot as u64) * 2),
                0,
            )
            .unwrap();
        net_mem
            .write_u16_le(GuestPhysAddr::new(tx_avail.as_u64() + 2), next_idx)
            .unwrap();
        net_mem
            .write_u16_le(
                GuestPhysAddr::new(rx_avail.as_u64() + 4 + (slot as u64) * 2),
                0,
            )
            .unwrap();
        net_mem
            .write_u16_le(GuestPhysAddr::new(rx_avail.as_u64() + 2), next_idx)
            .unwrap();

        let tx_n = net.process_tx(&mut tx_vq, &mut net_mem).unwrap();
        let rx_n = net.process_rx(&mut rx_vq, &mut net_mem).unwrap();
        debug_assert_eq!(tx_n, 1);
        debug_assert_eq!(rx_n, 1);
    }
    let dt_net = t_net.elapsed();
    assert_eq!(net.stats.tx_packets, NET_ITERS as u64);
    assert_eq!(net.stats.rx_packets, NET_ITERS as u64);
    let net_fps = NET_ITERS as f64 / dt_net.as_secs_f64();
    let net_mbps = (NET_ITERS as f64 * FRAME_LEN as f64) / (1024.0 * 1024.0 * dt_net.as_secs_f64());
    emit(
        rows,
        "dm_virtio_20k",
        "net_1500b_txrx_fps",
        net_fps,
        "frames/s",
    );
    emit(
        rows,
        "dm_virtio_20k",
        "net_1500b_txrx_mbps",
        net_mbps,
        "MB/s",
    );
}

// 8. config_stress_1k (16 VMs / 128 devices)
fn build_stress_config() -> HyperSystemConfig {
    let mut cfg = qemu_virt_preset();
    cfg.platform.cpu_count = 16;
    cfg.platform.cpu_mpidrs = (0..16).collect();
    cfg.platform.gic.max_spi_irq = 511;
    cfg.platform.ram_regions = vec![MemoryRegion::ram("sys-ram", 0x4000_0000, 0x2_0000_0000)];
    cfg.hypervisor_reserved_ram = vec![MemoryRegion::ram("hyp-el2", 0x4000_0000, 0x0400_0000)];

    cfg.vms.clear();
    let mut next_irq = 120u32;
    for vm_idx in 0..16u16 {
        let vm_ram_base = 0x5000_0000u64 + (vm_idx as u64) * 0x0400_0000;
        let mut devs = Vec::with_capacity(8);
        for d in 0..8u64 {
            let mmio_base = 0x1000_0000u64 + (vm_idx as u64) * 0x10_0000 + d * 0x1000;
            devs.push(PassthroughDevice {
                name: format!("dev-{vm_idx}-{d}"),
                compatible: "vendor,mmio-dev".to_string(),
                mmio_regions: vec![MemoryRegion::mmio(
                    format!("mmio-{vm_idx}-{d}"),
                    mmio_base,
                    0x1000,
                )],
                irqs: vec![next_irq],
                sys_reg_acls: vec![SysRegAcl {
                    name: format!("ACL_{vm_idx}_{d}"),
                    reg_addr: 0xFDD2_0000 + ((vm_idx as u64) * 8 + d) * 4,
                    write_mask: 0x00FF_00FF,
                    set_only_mask: 0,
                    clear_only_mask: 0,
                    cache_value: 0,
                }],
            });
            next_irq += 1;
        }
        cfg.vms.push(VmConfig {
            id: vm_idx,
            name: format!("vm-{vm_idx:02}"),
            vm_type: if vm_idx == 0 {
                VmType::Service
            } else {
                VmType::User
            },
            real_time: vm_idx % 2 == 1,
            one_to_one_map: true,
            priority: 60 + (vm_idx as u32),
            sched_policy: SchedPolicy::StaticPriority,
            time_slice_us: 1000,
            vcpu_count: 1,
            vcpu_affinity: vec![vm_idx as u32],
            exclusive_cpus: true,
            memory: vec![MemoryRegion::ram(
                format!("ram-{vm_idx}"),
                vm_ram_base,
                0x0400_0000,
            )],
            passthrough_devices: devs,
            pci_devices: vec![],
            virtio_devices: vec![],
            extra_irqs: vec![],
            virtual_pl011: true,
            os_images: VmOsImages::default(),
        });
    }

    cfg.ivshmem_channels = vec![IvshmemChannelConfig {
        name: "ipc-bus0".to_string(),
        phys_addr: 0x1_0000_0000,
        size: 0x0020_0000,
        peers: (0..4)
            .map(|i| IvshmemPeer {
                vm_name: format!("vm-{i:02}"),
                bdf: "00:02.0".to_string(),
            })
            .collect(),
    }];
    cfg
}

fn bench_config_stress(rows: &mut Vec<BenchRow>) {
    let cfg = build_stress_config();
    let rep = validate_config(&cfg);
    assert!(
        rep.is_valid(),
        "stress config must be valid: {:?}",
        rep.diagnostics
    );

    const ITERS: usize = 1000;
    let mut val_ns = 0u128;
    let mut enc_ns = 0u128;
    let mut dec_ns = 0u128;

    for _ in 0..ITERS {
        let t0 = Instant::now();
        let rep = black_box(validate_config(&cfg));
        debug_assert!(rep.is_valid());
        let t1 = Instant::now();
        let blob = black_box(encode_h1cfg(&cfg).unwrap());
        let t2 = Instant::now();
        let decoded = black_box(decode_h1cfg(&blob).unwrap());
        let t3 = Instant::now();
        debug_assert_eq!(decoded.vms.len(), 16);

        val_ns += (t1 - t0).as_nanos();
        enc_ns += (t2 - t1).as_nanos();
        dec_ns += (t3 - t2).as_nanos();
    }

    let val_us = (val_ns as f64 / ITERS as f64) / 1000.0;
    let enc_us = (enc_ns as f64 / ITERS as f64) / 1000.0;
    let dec_us = (dec_ns as f64 / ITERS as f64) / 1000.0;
    let total_us = val_us + enc_us + dec_us;

    emit(
        rows,
        "config_stress_1k",
        "validate_us_per_op",
        val_us,
        "us/op",
    );
    emit(
        rows,
        "config_stress_1k",
        "encode_h1cfg_us_per_op",
        enc_us,
        "us/op",
    );
    emit(
        rows,
        "config_stress_1k",
        "decode_h1cfg_us_per_op",
        dec_us,
        "us/op",
    );
    emit(
        rows,
        "config_stress_1k",
        "combined_us_per_op",
        total_us,
        "us/op",
    );
}

fn report_kernel_sizes(rows: &mut Vec<BenchRow>) {
    let target_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../out/cargo/aarch64-unknown-none-softfloat/release");
    let elf_path = target_dir.join("taichu-kernel");
    let bin_path = target_dir.join("taichu.bin");

    if let Ok(meta) = std::fs::metadata(&elf_path) {
        emit(
            rows,
            "kernel_size",
            "taichu_kernel_elf_bytes",
            meta.len() as f64,
            "bytes",
        );
    }
    if let Ok(meta) = std::fs::metadata(&bin_path) {
        emit(
            rows,
            "kernel_size",
            "taichu_bin_bytes",
            meta.len() as f64,
            "bytes",
        );
    }
}

fn main() {
    println!("=== Taichu Baseline Release Microbenchmarks ===");
    let mut rows = Vec::new();

    if std::env::args().nth(1).as_deref() == Some("--traps") {
        bench_mmio_trap(&mut rows);
        bench_hvc(&mut rows);
        bench_vdev_mmio(&mut rows);
        return;
    }
    bench_mmio_trap(&mut rows);
    bench_phys_alloc(&mut rows);
    bench_stage2_mmu(&mut rows);
    bench_vgicv3(&mut rows);
    bench_hvc(&mut rows);
    bench_sched(&mut rows);
    bench_vdev_mmio(&mut rows);
    bench_dm_virtio(&mut rows);
    bench_config_stress(&mut rows);
    report_kernel_sizes(&mut rows);

    println!(
        "\n{:<25} | {:<28} | {:>14} | {:<10}",
        "Benchmark", "Metric", "Value", "Unit"
    );
    println!("{:-<25}-+-{:-<28}-+-{:-<14}-+-{:-<10}", "", "", "", "");
    for r in &rows {
        println!(
            "{:<25} | {:<28} | {:>14} | {:<10}",
            r.name, r.metric, r.value, r.unit
        );
    }
}
