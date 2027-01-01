// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Taichu Bare-Metal AArch64 EL2 Type-1 Hypervisor Kernel (`taichu-kernel`).

#![no_std]
#![no_main]

extern crate alloc;

mod allocator;
mod console;
#[cfg(feature = "rk3588-qual")]
mod dsu_probe;
#[cfg(not(feature = "dual-os"))]
mod guest;
#[cfg(feature = "dual-os")]
mod lifecycle;
#[cfg(feature = "dual-os")]
mod linux_cpu;
#[cfg(all(feature = "rk3588", feature = "dual-os"))]
mod linux_restart;
mod platform;
mod profile;
#[cfg(feature = "rk3588-qual")]
mod rtos_timer;
mod stage1;

use core::panic::PanicInfo;
#[cfg(feature = "dual-os")]
use core::sync::atomic::{AtomicUsize, Ordering};

use taichu_arch::context::{
    enter_trap_frame, install_vectors, register_trap_handler, ExceptionSource, TrapFrame,
};
#[cfg(feature = "dual-os")]
use taichu_arch::gicv3::{
    ich_hcr_el2, write_icc_sgi1r_el1, write_ich_hcr_el2, write_ich_vmcr_el2, Sgi1rValue,
};
use taichu_arch::gicv3::{read_icc_iar1_el1, write_icc_dir_el1, write_icc_eoir1_el1};
use taichu_arch::mmu::Stage2PageTable;
use taichu_arch::sysreg::{
    cnthctl_el2, current_el, physical_address_size, read_elr_el2, read_esr_el2, read_far_el2,
    supports_16bit_vmids, wfi, write_cnthctl_el2, write_cntvoff_el2, write_hcr_el2,
    write_vmpidr_el2, write_vtcr_el2, write_vttbr_el2, ExceptionClass,
};
#[cfg(feature = "dual-os")]
use taichu_arch::sysreg::{read_mpidr_el1, smc_call};
#[cfg(not(feature = "dual-os"))]
use taichu_arch::timer::ticks_to_ns;
#[cfg(feature = "dual-os")]
use taichu_arch::timer::timer_irq;
use taichu_arch::timer::{read_cntfrq_hz, read_cntpct};
use taichu_arch::vgicv3::HardwareGicV3Lrs;
#[cfg(feature = "dual-os")]
use taichu_arch::VmId;
use taichu_arch::{IrqId, PhysAddr, VcpuId};
use taichu_config::{validate_config, HyperConfigBlob};
#[cfg(not(feature = "dual-os"))]
use taichu_core::handle_sync_trap;
#[cfg(feature = "dual-os")]
use taichu_core::trap::handle_sync_trap_with_sgi;
use taichu_core::{
    handle_irq_trap, AuditEventKind, IrqSafeSpinLock, IrqTrapOutcome, LogLevel, PartitionManager,
    PhysFrameAllocator, PriorityScheduler, TrapOutcome, GLOBAL_TELEMETRY,
};

const BOOT_H1CFG_LEN: usize = include_bytes!(concat!(env!("OUT_DIR"), "/boot.h1cfg")).len();

#[link_section = ".taichu_boot_config"]
static BOOT_H1CFG: [u8; BOOT_H1CFG_LEN] = *include_bytes!(concat!(env!("OUT_DIR"), "/boot.h1cfg"));

const FRAME_POOL_PA: u64 = 0x4200_0000;
const FRAME_POOL_COUNT: usize = 4096; // 16 MiB of 4 KiB frames
#[cfg(feature = "dual-os")]
const MAX_DUAL_OS_CPUS: usize = 8;

#[cfg(feature = "dual-os")]
static PCPU_VM_ID: [AtomicUsize; MAX_DUAL_OS_CPUS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

#[derive(Clone, Copy, Default)]
struct TrapMetrics {
    sync_total: u64,
    data_aborts: u64,
    hvc_calls: u64,
    smc_calls: u64,
    sysreg_traps: u64,
    irq_traps: u64,
    ivshmem_doorbells: usize,
}

#[allow(dead_code)]
struct HypervisorState {
    alloc: PhysFrameAllocator,
    sched: PriorityScheduler,
    partitions: PartitionManager,
    active_vm_idx: usize,
    active_vcpu_idx: usize,
    hyp_timer_irq: IrqId,
    maint_irq: IrqId,
    metrics: TrapMetrics,
    #[cfg(feature = "dual-os")]
    runtime: lifecycle::RuntimeGuests,
    // Physical CPUs whose timer PPI is held off until the guest enables it.
    #[cfg(feature = "dual-os")]
    deferred_timer_ppis: u32,
    #[cfg(all(feature = "rk3588", feature = "dual-os"))]
    linux_boot: Option<taichu_config::HyperSystemConfig>,
}

static HYPERVISOR_STATE: IrqSafeSpinLock<Option<HypervisorState>> = IrqSafeSpinLock::new(None);

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    kprintln!("[TAICHU-EL2] PANIC: {}", info);
    halt_forever()
}

fn halt_forever() -> ! {
    loop {
        wfi();
    }
}

fn detect_dtb(arg_dtb_pa: u64) -> (u64, u32) {
    const FDT_MAGIC_BE: u32 = 0xD00D_FEED;
    const QEMU_DEFAULT_DTB_PA: u64 = stage1::RAM_START;
    let candidate = if arg_dtb_pa != 0 || cfg!(feature = "rk3588") {
        arg_dtb_pa
    } else {
        QEMU_DEFAULT_DTB_PA
    };
    // The vendor U-Boot keeps the DTB in its first DRAM bank, typically at 0x0830_0000.
    let (ram_start, ram_end) = if cfg!(feature = "rk3588") && candidate < 0x0840_0000 {
        (0x0020_0000, 0x0840_0000)
    } else {
        (stage1::RAM_START, stage1::RAM_END)
    };
    if !(ram_start..=ram_end - 8).contains(&candidate) || candidate & 7 != 0 {
        return (arg_dtb_pa, 0);
    }
    // SAFETY: The bootloader supplies a DTB pointer into physical RAM, or we probe the QEMU default.
    let (magic, totalsize) = unsafe {
        let ptr = candidate as usize as *const u32;
        let m = u32::from_be(core::ptr::read_volatile(ptr));
        let sz = u32::from_be(core::ptr::read_volatile(ptr.add(1)));
        (m, sz)
    };
    if magic == FDT_MAGIC_BE && totalsize >= 40 && u64::from(totalsize) <= ram_end - candidate {
        (candidate, totalsize)
    } else {
        (arg_dtb_pa, 0)
    }
}

/// Primary EL2 Rust entry jumped to from `taichu_arch::boot::_start(dtb_pa)`.
#[no_mangle]
pub extern "C" fn rust_main(dtb_pa: u64) -> ! {
    let (resolved_dtb_pa, dtb_size) = detect_dtb(dtb_pa);

    // SAFETY: The primary enters EL2 with the MMU off and BSS already cleared.
    let stage1_frames = unsafe { stage1::enable_primary() };
    #[cfg(feature = "rk3588")]
    platform::init_el2_cpu();

    // SAFETY: The EL2 identity map covers the platform UART as Device memory.
    unsafe {
        console::init();
    }

    kprintln!("========================================================================");
    kprintln!("  Taichu Commercial Type-1 Hypervisor v0.1.0 (Rust #![no_std] EL2)");
    kprintln!(
        "  CurrentEL=EL{}  DTB_PA={:#018x} ({}B)  CNTFRQ={} Hz",
        current_el(),
        resolved_dtb_pa,
        dtb_size,
        read_cntfrq_hz()
    );
    kprintln!("========================================================================");

    // Validate the embedded configuration against the kernel's physical resource policy.
    let (hdr, _payload) =
        HyperConfigBlob::verify_and_extract(&BOOT_H1CFG).expect("verify .h1cfg CRC32");
    let decoded_cfg = HyperConfigBlob::decode(&BOOT_H1CFG).expect("decode .h1cfg");
    let report = validate_config(&decoded_cfg);
    kprintln!(
        "[TAICHU-EL2] .h1cfg verified: magic={:?} v{} flags={:#06x} len={} crc32={:#010x} | validate: valid={} errors={} warnings={}",
        core::str::from_utf8(&hdr.magic).unwrap_or("?"),
        hdr.version,
        hdr.flags,
        hdr.payload_len,
        hdr.crc32,
        report.valid,
        report.error_count(),
        report.warning_count(),
    );
    assert!(report.valid, "boot configuration validation failed");
    drop(report);
    profile::PROFILE
        .check_assignments(&decoded_cfg)
        .expect("unsupported boot assignment");
    kprintln!("[TAICHU-EL2] DMA assignment disabled (no EL2 IOMMU domains)");
    #[cfg(feature = "rk3588")]
    platform::report_mpam(0);

    // Initialize the guest page-table allocator (16 MiB @ 0x4200_0000).
    // SAFETY: 0x4200_0000..0x4300_0000 is unused physical RAM inside taichu-el2 reservation.
    let mut alloc = unsafe {
        PhysFrameAllocator::new_identity(PhysAddr::new(FRAME_POOL_PA), FRAME_POOL_COUNT)
            .expect("PhysFrameAllocator::new_identity")
    };

    kprintln!(
        "[TAICHU-EL2] Stage-1 MMU enabled (4KiB granule, PARange={}-bit, used_frames={}, TTBR0={:#x}, WXN=1)",
        physical_address_size().bits(),
        stage1_frames,
        taichu_arch::sysreg::read_ttbr0_el2()
    );

    // Initialize GICv3 Distributor, Redistributor, and CPU interface.
    let gic = platform::gic();
    // SAFETY: GICD and GICR bases are mapped as Device-nGnRnE in Stage-1.
    unsafe {
        gic.init_distributor();
        gic.init_redistributor(0);
        gic.init_cpu_interface();
    }
    kprintln!("[TAICHU-EL2] GICv3 Distributor/Redistributor/ICC initialized");

    // Install the EL2 exception vector table and register the Rust trap dispatcher.
    register_trap_handler(el2_trap_handler);
    // SAFETY: Executing at EL2 with valid stack and vectors.
    unsafe {
        install_vectors();
    }
    #[cfg(feature = "rk3588-qual")]
    dsu_probe::report(0);
    kprintln!(
        "[TAICHU-EL2] VBAR_EL2 installed at {:#018x}",
        taichu_arch::context::vector_table_addr().as_u64()
    );

    // Create the scheduler and partitions from the validated configuration.
    let boot_cntpct = read_cntpct();
    let mut sched = PriorityScheduler::new(decoded_cfg.platform.cpu_count as usize);
    let mut partitions =
        PartitionManager::create_all_from_config(&decoded_cfg, &mut alloc, &mut sched, boot_cntpct)
            .expect("PartitionManager::create_all_from_config");

    // Reject an unsupported walk before touching guest RAM or starting another CPU.
    // Each CPU repeats this check against its own feature registers on entry.
    for vm in &partitions.partitions {
        guest_vtcr(&vm.stage2, &alloc);
    }
    let num_partitions = partitions.partitions.len();
    #[cfg(not(feature = "dual-os"))]
    {
        // Forward the guest's virtual PL011 to the platform console.
        let dom0 = &mut partitions.partitions[0];
        if let Some(vpl011) = dom0.vdev_bus.pl011_mut() {
            vpl011.set_tx_hook(Some(console::guest_pl011_tx_hook));
        }
        let guest_entry_ipa = decoded_cfg.vms[0].os_images.kernel_entry_ipa;
        let (entry_pa, attr) = dom0
            .stage2
            .translate(taichu_arch::GuestPhysAddr::new(guest_entry_ipa), &alloc)
            .expect("guest entry IPA must be mapped");
        assert_eq!(attr, taichu_arch::mmu::Stage2Attr::GUEST_RAM_RWX);
        assert!(entry_pa.is_page_aligned() && entry_pa.as_u64() < stage1::RAM_END);
        // SAFETY: The embedded guest fits in one writable, EL2 identity-mapped guest RAM page.
        let guest_bytes = unsafe { guest::install_embedded_guest(entry_pa.as_u64()) };

        GLOBAL_TELEMETRY.record(
            LogLevel::Info,
            AuditEventKind::BootInit,
            dom0.id,
            taichu_arch::VcpuId::BSP,
            boot_cntpct,
            0,
            guest_entry_ipa,
            guest_bytes as u64,
        );

        kprintln!(
            "[TAICHU-EL2] Created {} VM partitions; launching '{}' (VMID={}, Stage2 VTTBR={:#018x}, IPA={}-bit, entry={:#018x}, payload={}B)",
            num_partitions,
            dom0.name,
            dom0.stage2.vmid().as_u16(),
            dom0.stage2.vttbr_el2(),
            dom0.stage2.levels().address_bits(),
            guest_entry_ipa,
            guest_bytes,
        );

        let hyp_timer_irq = IrqId::new(decoded_cfg.platform.timer.hyp);
        let maint_irq = IrqId::new(decoded_cfg.platform.gic.maintenance_irq);
        // Reclaim boot-time decoded configuration allocations before non-returning `enter_trap_frame`.
        drop(decoded_cfg);
        let _ = sched.schedule_next(0);

        *HYPERVISOR_STATE.lock() = Some(HypervisorState {
            alloc,
            sched,
            partitions,
            active_vm_idx: 0,
            active_vcpu_idx: 0,
            hyp_timer_irq,
            maint_irq,
            metrics: TrapMetrics::default(),
        });
    }

    #[cfg(feature = "dual-os")]
    {
        #[cfg(feature = "rk3588")]
        verify_board_isolation(&decoded_cfg, &partitions, &alloc);

        let linux_entry = decoded_cfg.vms[0].os_images.kernel_entry_ipa;
        let linux_dtb = decoded_cfg.vms[0].os_images.dtb_entry_ipa;
        let freertos_entry = decoded_cfg.vms[1].os_images.kernel_entry_ipa;
        verify_dual_os_payloads(
            decoded_cfg.vms[0].os_images.kernel_load_pa,
            decoded_cfg.vms[0].os_images.dtb_load_pa,
            decoded_cfg.vms[1].os_images.kernel_load_pa,
        );
        #[cfg(feature = "rk3588")]
        let linux_boot = linux_restart::prepare(&decoded_cfg);
        taichu_arch::sysreg::dsb_sy();
        taichu_arch::sysreg::ic_ialluis();
        taichu_arch::sysreg::isb();

        if let Some(vpl011) = partitions.partitions[0].vdev_bus.pl011_mut() {
            vpl011.set_tx_hook(Some(console::vm0_pl011_tx_hook));
        }
        if let Some(vpl011) = partitions.partitions[1].vdev_bus.pl011_mut() {
            vpl011.set_tx_hook(Some(console::vm1_pl011_tx_hook));
        }

        let hyp_timer_irq = IrqId::new(decoded_cfg.platform.timer.hyp);
        let maint_irq = IrqId::new(decoded_cfg.platform.gic.maintenance_irq);

        let physical_uart_irq = IrqId::new(platform::UART_IRQ);
        // Enable the vGIC kick, maintenance and timer PPIs, and the platform UART.
        // SAFETY: GICv3 distributor/redistributor/CPU interface initialized on pCPU 0.
        unsafe {
            gic.enable_irq(0, IrqId::new(0));
            gic.enable_irq(0, maint_irq);
            gic.enable_irq(0, taichu_arch::timer::timer_irq::EL1_VIRT);
            gic.set_spi_route(physical_uart_irq, platform::cpu_affinity(0));
            gic.enable_irq(0, physical_uart_irq);
        }
        console::enable_physical_rx_irq();

        let pcpu0 = partitions.partitions[0].vcpus[0].pcpu_id as usize;
        let pcpu_rtos = partitions.partitions[1].vcpus[0].pcpu_id as usize;
        #[cfg(feature = "rk3588-qual")]
        platform::prepare_can(pcpu_rtos);
        PCPU_VM_ID[pcpu0].store(partitions.partitions[0].id.as_usize(), Ordering::Release);
        let _ = sched.schedule_next(pcpu0 as u32);
        partitions.mark_running(taichu_core::VcpuKey::new(linux_cpu::VM, VcpuId::BSP));

        let vttbr = partitions.partitions[0].stage2.vttbr_el2();
        let linux_vm_id = partitions.partitions[0].id;
        let linux_vmid = partitions.partitions[0].stage2.vmid().as_u16();
        let rtos_vmid = partitions.partitions[1].stage2.vmid().as_u16();
        let rtos_vttbr = partitions.partitions[1].stage2.vttbr_el2();

        GLOBAL_TELEMETRY.record(
            LogLevel::Info,
            AuditEventKind::BootInit,
            linux_vm_id,
            VcpuId::BSP,
            boot_cntpct,
            0,
            linux_entry,
            freertos_entry,
        );

        kprintln!(
            "[TAICHU-EL2] Dual-OS verified: Linux Image @ {:#010x}, DTB @ {:#010x}, FreeRTOS @ {:#010x}",
            linux_entry,
            linux_dtb,
            freertos_entry,
        );
        kprintln!(
            "[TAICHU-EL2] Created {} partitions: 'dom0-linux' (VMID={}, VTTBR={:#018x}, pCPU 0..1) + 'freertos-vm1' (VMID={}, VTTBR={:#018x}, pCPU {})",
            num_partitions,
            linux_vmid,
            vttbr,
            rtos_vmid,
            rtos_vttbr,
            pcpu_rtos,
        );

        let runtime = lifecycle::RuntimeGuests::new(decoded_cfg);
        *HYPERVISOR_STATE.lock() = Some(HypervisorState {
            alloc,
            sched,
            partitions,
            active_vm_idx: 0,
            active_vcpu_idx: 0,
            hyp_timer_irq,
            maint_irq,
            metrics: TrapMetrics::default(),
            runtime,
            deferred_timer_ppis: 0,
            #[cfg(feature = "rk3588")]
            linux_boot,
        });

        start_physical_cpu(linux_cpu::SECONDARY);
        start_physical_cpu(pcpu_rtos);
        start_physical_cpu(lifecycle::END_CPU - 1);

        kprintln!(
            "[TAICHU-EL2] pCPU {} launching 'dom0-linux' vCPU 0 @ {:#018x}",
            pcpu0,
            linux_entry
        );
    }

    // Use the same VM's root and walk parameters on first entry, CPU_ON and restart.
    let frame = {
        let mut guard = HYPERVISOR_STATE.lock();
        let state = guard.as_mut().expect("runtime state installed");
        let vm = &mut state.partitions.partitions[0];
        let vcpu = &vm.vcpus[0];
        install_guest_context(vcpu, &vm.stage2, &state.alloc);
        #[cfg(all(
            feature = "qemu-ipa48",
            not(any(feature = "dual-os", feature = "rk3588"))
        ))]
        guest::verify_installed_walk(&mut vm.stage2, &mut state.alloc, vcpu.trap_frame.elr_el2);
        vcpu.trap_frame
    };
    // SAFETY: The primary vCPU's guest registers and Stage-2 tables are installed.
    unsafe { enter_trap_frame(&frame) }
}

#[cfg(all(feature = "dual-os", feature = "rk3588"))]
fn verify_board_isolation(
    config: &taichu_config::HyperSystemConfig,
    partitions: &PartitionManager,
    alloc: &PhysFrameAllocator,
) {
    use taichu_arch::mmu::Stage2Attr;
    use taichu_arch::{GuestPhysAddr, PAGE_SIZE};

    let mut private_pages = 0;
    let mut shared_pages = 0;
    for (owner, vm) in config.vms.iter().enumerate() {
        for region in &vm.memory {
            for offset in (0..region.size).step_by(PAGE_SIZE) {
                let ipa = GuestPhysAddr::new(region.guest_ipa + offset);
                let expected = PhysAddr::new(region.host_pa + offset);
                for (index, partition) in partitions.partitions.iter().enumerate() {
                    let actual = partition.stage2.translate(ipa, alloc).map(|(pa, _)| pa);
                    assert_eq!(
                        actual,
                        (owner == index).then_some(expected),
                        "private Stage-2 mapping",
                    );
                }
                private_pages += 1;
            }
        }
    }
    for channel in &config.ivshmem_channels {
        for offset in (0..channel.size).step_by(PAGE_SIZE) {
            let address = channel.phys_addr + offset;
            for partition in &partitions.partitions {
                let actual = partition
                    .stage2
                    .translate(GuestPhysAddr::new(address), alloc);
                let peer = channel
                    .peers
                    .iter()
                    .any(|peer| peer.vm_name == partition.name);
                assert_eq!(
                    actual,
                    peer.then_some((PhysAddr::new(address), Stage2Attr::GUEST_SHARED_RW)),
                    "shared Stage-2 mapping",
                );
            }
            shared_pages += 1;
        }
    }
    for (owner, vm) in config.vms.iter().enumerate() {
        for device in &vm.passthrough_devices {
            for region in &device.mmio_regions {
                for offset in (0..region.size).step_by(PAGE_SIZE) {
                    let ipa = GuestPhysAddr::new(region.guest_ipa + offset);
                    let expected = PhysAddr::new(region.host_pa + offset);
                    for (index, partition) in partitions.partitions.iter().enumerate() {
                        let actual = partition.stage2.translate(ipa, alloc);
                        assert_eq!(
                            actual,
                            (owner == index).then_some((expected, Stage2Attr::GUEST_DEVICE_RW)),
                            "exclusive device mapping",
                        );
                    }
                }
                kprintln!(
                    "[TAICHU-EL2] verified exclusive {} mapping to {}",
                    device.name,
                    vm.name
                );
            }
        }
    }
    kprintln!("[TAICHU-EL2] Stage-2 isolation verified private_pages={private_pages} shared_pages={shared_pages}");
}

#[cfg(feature = "dual-os")]
fn verify_dual_os_payloads(linux_entry: u64, linux_dtb: u64, freertos_entry: u64) {
    // SAFETY: The boot profile checked these physical payload ranges against
    // private, identity-mapped RAM populated by QEMU or the board loader.
    unsafe {
        let img_magic = core::ptr::read_volatile((linux_entry + 56) as usize as *const u32);
        assert_eq!(
            img_magic,
            u32::from_le_bytes(*b"ARMd"),
            "invalid Linux ARM64 Image magic at {linux_entry:#x}"
        );
        let dtb_magic = u32::from_be(core::ptr::read_volatile(linux_dtb as usize as *const u32));
        assert_eq!(
            dtb_magic, 0xD00D_FEED,
            "invalid Linux guest DTB magic at {linux_dtb:#x}"
        );
        let rtos_insn = core::ptr::read_volatile(freertos_entry as usize as *const u32);
        assert_ne!(
            rtos_insn, 0,
            "missing FreeRTOS guest payload at {freertos_entry:#x}"
        );
    }
}

#[cfg(feature = "dual-os")]
#[inline]
fn current_cpu_id() -> usize {
    platform::cpu_index(read_mpidr_el1())
}

#[cfg(feature = "dual-os")]
fn start_physical_cpu(cpu_id: usize) {
    if cpu_id == 0 || cpu_id >= MAX_DUAL_OS_CPUS {
        return;
    }
    taichu_arch::boot::wake_secondary_cpu(cpu_id, secondary_cpu_main);
    let entry = taichu_arch::boot::secondary_entry_addr().as_u64();
    // SAFETY: The entry lies in EL2 RAM and the target affinity comes from the platform.
    let (status, _, _, _) = unsafe {
        smc_call(
            0xC400_0003,
            platform::cpu_affinity(cpu_id),
            entry,
            cpu_id as u64,
        )
    };
    if status as i32 != 0 && status as i32 != -4 {
        kprintln!(
            "[TAICHU-EL2] PSCI CPU_ON failed for pCPU {}: {}",
            cpu_id,
            status as i32
        );
    }
}

#[cfg(feature = "dual-os")]
fn send_kick_mask(mask: u32, self_cpu: usize) {
    let target_list = (mask & !(1u32 << self_cpu)) as u16;
    if target_list == 0 {
        return;
    }
    // Publish pending virtual interrupts before notifying the other CPUs.
    taichu_arch::sysreg::dsb_ish();
    if cfg!(feature = "rk3588") {
        for cpu in 0..MAX_DUAL_OS_CPUS {
            if target_list & (1 << cpu) != 0 {
                // SAFETY: SGI 0 is reserved for EL2 and each RK3588 affinity has Aff0=0.
                unsafe {
                    write_icc_sgi1r_el1(Sgi1rValue {
                        target_list: 1,
                        aff1: (platform::cpu_affinity(cpu) >> 8) as u8,
                        intid: IrqId::new(0),
                        aff2: 0,
                        irm_broadcast: false,
                        aff3: 0,
                    });
                }
            }
        }
    } else {
        // SAFETY: SGI 0 is reserved for EL2 and each bit selects a remote Aff0.
        unsafe {
            write_icc_sgi1r_el1(Sgi1rValue {
                target_list,
                aff1: 0,
                intid: IrqId::new(0),
                aff2: 0,
                irm_broadcast: false,
                aff3: 0,
            });
        }
    }
}

#[cfg(feature = "dual-os")]
fn secondary_cpu_main(cpu_id: u64) -> ! {
    let cpu = cpu_id as usize;
    #[cfg(feature = "rk3588")]
    platform::early_secondary_marker(cpu);
    // SAFETY: The primary installed the shared EL2 map before waking this CPU.
    unsafe { stage1::enable_secondary() };
    #[cfg(feature = "rk3588")]
    {
        platform::init_el2_cpu();
        platform::report_mpam(cpu);
        #[cfg(feature = "rk3588-qual")]
        dsu_probe::report(cpu);
        kprintln!("[TAICHU-EL2] pCPU {cpu} enabled EL2 Stage-1 MMU");
    }

    let gic = platform::gic();
    // SAFETY: GICD and GICR MMIO are mapped Device-nGnRnE in shared EL2 Stage-1 tables.
    unsafe {
        gic.init_redistributor(cpu);
        gic.init_cpu_interface();
        gic.enable_irq(cpu, IrqId::new(0));
        gic.enable_irq(cpu, IrqId::new(25));
        gic.enable_irq(cpu, taichu_arch::timer::timer_irq::EL1_VIRT);
    }
    #[cfg(feature = "rk3588")]
    kprintln!("[TAICHU-EL2] pCPU {cpu} enabled GICv3 CPU interface");

    let mut frame = lifecycle::idle_frame();
    if cpu == linux_cpu::SECONDARY {
        linux_cpu::park(cpu, &mut frame);
        linux_cpu::start_if_ready(cpu, &mut frame);
    } else {
        assert!(lifecycle::managed(cpu));
        // SAFETY: Physical wake IRQs must target EL2 while this CPU has no guest.
        unsafe { write_hcr_el2(lifecycle::IDLE_HCR_EL2) };
        lifecycle::enter_slot(cpu, &mut frame);
    }
    // SAFETY: Either a complete guest context or EL2 idle on this dedicated CPU.
    unsafe { enter_trap_frame(&frame) };
}

fn guest_vtcr(stage2: &Stage2PageTable, alloc: &PhysFrameAllocator) -> u64 {
    stage2
        .vtcr_el2(physical_address_size(), supports_16bit_vmids(), alloc)
        .expect("unsupported Stage-2 IPA, PA or VMID width on this CPU")
}

fn install_guest_context(
    vcpu: &taichu_core::Vcpu,
    stage2: &Stage2PageTable,
    alloc: &PhysFrameAllocator,
) {
    assert_eq!(vcpu.vm_id, stage2.vmid());
    let vtcr = guest_vtcr(stage2, alloc);
    // SAFETY: Executing at EL2 on the CPU assigned to this vCPU, with valid Stage-2 tables.
    unsafe {
        #[cfg(feature = "dual-os")]
        {
            write_ich_hcr_el2(ich_hcr_el2::EN);
            write_ich_vmcr_el2(0);
        }
        write_vtcr_el2(vtcr);
        write_vttbr_el2(stage2.vttbr_el2());
        write_hcr_el2(vcpu.hcr_el2);
        taichu_arch::sysreg::isb();
        // Check VS, PS, TG0, cacheability, shareability, SL0 and T0SZ on this CPU.
        const WALK_FIELDS: u64 = (1 << 20) - 1;
        assert_eq!(
            taichu_arch::sysreg::read_vtcr_el2() & WALK_FIELDS,
            vtcr & WALK_FIELDS,
        );
        assert_eq!(taichu_arch::sysreg::read_vttbr_el2(), stage2.vttbr_el2());
        write_vmpidr_el2(vcpu.mpidr);
        write_cntvoff_el2(vcpu.timer.cntvoff);
        write_cnthctl_el2(cnthctl_el2::EL1PCTEN | cnthctl_el2::EL1PCEN);
        vcpu.el1_sysregs.restore_to_hw();
        #[cfg(feature = "dual-os")]
        taichu_arch::sysreg::tlbi_vmalls12e1();
        #[cfg(not(feature = "dual-os"))]
        taichu_arch::sysreg::tlbi_vmalls12e1is();
    }
}

#[cfg(feature = "dual-os")]
fn hardware_lrs(cpu: usize) -> HardwareGicV3Lrs {
    #[cfg(feature = "rk3588-qual")]
    return HardwareGicV3Lrs::new(rtos_timer::reserved(cpu));
    #[cfg(not(feature = "rk3588-qual"))]
    {
        let _ = cpu;
        HardwareGicV3Lrs::default()
    }
}

#[cold]
#[inline(never)]
fn handle_fatal_el2_trap(source: ExceptionSource) -> ! {
    kprintln!(
        "[TAICHU-EL2] Fatal EL2 trap {:?}: ESR={:#018x} ELR={:#018x} FAR={:#018x}",
        source,
        read_esr_el2(),
        read_elr_el2(),
        read_far_el2()
    );
    halt_forever()
}

#[cold]
#[inline(never)]
#[allow(dead_code)]
fn handle_vm_fault_halt(reason: taichu_core::FaultReason, elr: u64, ipa: u64, esr: u64) -> ! {
    kprintln!(
        "[TAICHU-EL2] Contained VM fault {:?}: ELR={:#018x} IPA={:#018x} ESR={:#018x}",
        reason,
        elr,
        ipa,
        esr
    );
    #[cfg(all(feature = "rk3588", not(feature = "dual-os")))]
    {
        let (esr_el1, elr_el1, far_el1): (u64, u64, u64);
        // SAFETY: Retain the underlying EL1 syndrome before resetting the smoke-test image.
        unsafe {
            core::arch::asm!(
                "mrs {esr}, esr_el1", "mrs {elr}, elr_el1",
                "mrs {far}, far_el1",
                esr = out(reg) esr_el1, elr = out(reg) elr_el1,
                far = out(reg) far_el1,
                options(nomem, nostack),
            );
        }
        kprintln!(
            "[TAICHU-EL2] Guest exception state ESR_EL1={esr_el1:#018x} ELR_EL1={elr_el1:#018x} FAR_EL1={far_el1:#018x}"
        );
        platform::reset_after_smoke_test();
    }
    halt_forever()
}

#[cfg(not(feature = "dual-os"))]
#[cold]
#[inline(never)]
fn print_shutdown_summary_and_halt(
    used_frames: usize,
    free_frames: usize,
    m: TrapMetrics,
    vttbr: u64,
    hvc_256_ticks: u64,
    mmio_64_ticks: u64,
) -> ! {
    let hs = allocator::heap_stats();
    let events = GLOBAL_TELEMETRY.snapshot(256);
    let freq = read_cntfrq_hz();
    let hvc_ns_per_call = ticks_to_ns(hvc_256_ticks, freq) / 256;
    let mmio_ns_per_trap = ticks_to_ns(mmio_64_ticks, freq) / 64;
    kprintln!("------------------------------------------------------------------------");
    kprintln!(
        "[TAICHU-EL2] VM Shutdown Telemetry Summary (VTTBR={:#018x}):",
        vttbr
    );
    kprintln!(
        "  Traps: total_sync={} data_aborts={} hvc64={} smc64={} sysreg={} irq={}",
        m.sync_total,
        m.data_aborts,
        m.hvc_calls,
        m.smc_calls,
        m.sysreg_traps,
        m.irq_traps
    );
    kprintln!(
        "  EL1->EL2 Cycles: 256x HVC={} ticks ({} ns/call) | 64x Vpci MMIO={} ticks ({} ns/trap)",
        hvc_256_ticks,
        hvc_ns_per_call,
        mmio_64_ticks,
        mmio_ns_per_trap
    );
    kprintln!(
        "  IPC/Mem: ivshmem_doorbells={} frames_used={}/{} heap_active={}B bump={}B/{}B (allocs={} hits={} reclaims={})",
        m.ivshmem_doorbells,
        used_frames,
        used_frames + free_frames,
        hs.active_bytes,
        hs.bump_bytes,
        hs.total_bytes,
        hs.total_allocs,
        hs.freelist_hits,
        hs.freelist_reclaims
    );
    kprintln!(
        "  TelemetryRing: captured={} total_recorded={}",
        events.len(),
        GLOBAL_TELEMETRY.total_recorded()
    );
    kprintln!("[TAICHU-EL2] System shutdown complete");
    #[cfg(feature = "rk3588")]
    platform::reset_after_smoke_test();
    #[cfg(not(feature = "rk3588"))]
    // SAFETY: Only the QEMU smoke profile reaches this PSCI SYSTEM_OFF call.
    unsafe {
        let _ = taichu_arch::sysreg::smc_call(0x8400_0008, 0, 0, 0);
    }
    halt_forever()
}

#[cfg(not(feature = "dual-os"))]
fn el2_trap_handler(frame: &mut TrapFrame, source: ExceptionSource) {
    if !source.is_from_guest() {
        handle_fatal_el2_trap(source);
    }

    match source {
        ExceptionSource::LowerEl64Irq | ExceptionSource::LowerEl32Irq => {
            let irq = read_icc_iar1_el1();
            if !irq.is_special() {
                let mut deactivate_phys = true;
                {
                    let mut guard = HYPERVISOR_STATE.lock();
                    if let Some(state) = guard.as_mut() {
                        state.metrics.irq_traps += 1;
                        let vm_idx = state.active_vm_idx;
                        let vcpu_idx = state.active_vcpu_idx;
                        let mut hw_lrs = HardwareGicV3Lrs::default();
                        let outcome = handle_irq_trap(
                            &mut state.partitions.partitions[vm_idx],
                            vcpu_idx,
                            0,
                            irq,
                            state.hyp_timer_irq,
                            state.maint_irq,
                            &mut hw_lrs,
                            &mut state.sched,
                        );
                        if matches!(outcome, IrqTrapOutcome::PassthroughInjected(_)) {
                            // Sync passthrough LR (HW=1) so guest EOI deactivates physical IRQ.
                            state.partitions.partitions[vm_idx]
                                .vgic
                                .sync_to_lrs(VcpuId::new(vcpu_idx as u16), &mut hw_lrs);
                            deactivate_phys = false;
                        }
                    }
                }
                // SAFETY: `irq` was acknowledged via `read_icc_iar1_el1()`. Under EOImode=1,
                // `ICC_EOIR1_EL1` drops priority and `ICC_DIR_EL1` deactivates non-passthrough IRQs.
                unsafe {
                    write_icc_eoir1_el1(irq);
                    if deactivate_phys {
                        write_icc_dir_el1(irq);
                    }
                }
            }
            return;
        }
        ExceptionSource::LowerEl64Fiq
        | ExceptionSource::LowerEl32Fiq
        | ExceptionSource::LowerEl64SError
        | ExceptionSource::LowerEl32SError => {
            handle_fatal_el2_trap(source);
        }
        _ => {}
    }

    let mut shutdown_summary: Option<(usize, usize, TrapMetrics, u64, u64, u64)> = None;
    let mut fault_reason = None;

    {
        let mut guard = HYPERVISOR_STATE.lock();
        let Some(state) = guard.as_mut() else {
            halt_forever();
        };

        state.metrics.sync_total += 1;
        match frame.esr().ec() {
            ExceptionClass::DataAbortLowerEl => state.metrics.data_aborts += 1,
            ExceptionClass::Hvc64 => state.metrics.hvc_calls += 1,
            ExceptionClass::Smc64 => state.metrics.smc_calls += 1,
            ExceptionClass::SysReg => state.metrics.sysreg_traps += 1,
            _ => {}
        }

        let vm_idx = state.active_vm_idx;
        let vcpu_idx = state.active_vcpu_idx;
        let outcome = handle_sync_trap(
            &mut state.partitions.partitions[vm_idx],
            vcpu_idx,
            frame,
            &mut state.sched,
            &GLOBAL_TELEMETRY,
        );
        if state.partitions.partitions[vm_idx]
            .vdev_bus
            .has_pending_ivshmem()
        {
            state.metrics.ivshmem_doorbells += state.partitions.route_ivshmem_doorbells();
        }

        match outcome {
            TrapOutcome::Resume | TrapOutcome::AdvanceAndResume => return,
            TrapOutcome::ShutdownVm => {
                shutdown_summary = Some((
                    state.alloc.used_frames(),
                    state.alloc.free_frames(),
                    state.metrics,
                    state.partitions.partitions[vm_idx].stage2.vttbr_el2(),
                    frame.x[1],
                    frame.x[2],
                ));
            }
            TrapOutcome::FaultVm(reason) => {
                fault_reason = Some((
                    reason,
                    frame.elr_el2,
                    frame.faulting_ipa().as_u64(),
                    frame.esr_el2,
                ));
            }
            other => {
                kprintln!("[TAICHU-EL2] Trap outcome {:?}; halting vCPU", other);
                halt_forever();
            }
        }
    }

    if let Some((reason, elr, ipa, esr)) = fault_reason {
        handle_vm_fault_halt(reason, elr, ipa, esr);
    }

    if let Some((used_frames, free_frames, m, vttbr, hvc_256_ticks, mmio_64_ticks)) =
        shutdown_summary
    {
        print_shutdown_summary_and_halt(
            used_frames,
            free_frames,
            m,
            vttbr,
            hvc_256_ticks,
            mmio_64_ticks,
        );
    }
}

// Convert delayed LR withdrawals and reroutes using the actual CPU pinning.
#[cfg(feature = "dual-os")]
fn deferred_irq_kicks(vm: &mut taichu_core::VmPartition) -> u32 {
    let mut targets = vm.vgic.take_deferred_kicks();
    let mut mask = 0;
    while targets != 0 {
        let idx = targets.trailing_zeros() as usize;
        targets &= targets - 1;
        if let Some(cpu) = vm.vcpus.get(idx).filter(|v| v.is_runnable()) {
            mask |= 1 << cpu.pcpu_id;
        }
    }
    mask
}

#[cfg(feature = "dual-os")]
fn sync_vm_uart_irq(vm: &mut taichu_core::VmPartition, cur_vcpu_idx: usize) -> u32 {
    if let Some(target_vcpu) = vm.sync_uart_irq() {
        if target_vcpu.as_usize() != cur_vcpu_idx {
            if let Some(v) = vm.vcpus.get(target_vcpu.as_usize()) {
                if v.is_runnable() {
                    return 1u32 << v.pcpu_id;
                }
            }
        }
    }
    0
}

// The physical UART remains routed to pCPU 0 even when Linux offlines CPU 0.
#[cfg(feature = "dual-os")]
fn handle_uart_rx(cpu: usize, active: Option<(VmId, VcpuId)>) -> u32 {
    let mut kick_mask = 0;
    let mut rx_buf = [0u8; 64];
    let mut rx_len = 0usize;
    while rx_len < rx_buf.len() {
        let Some(b) = console::try_getc_physical() else {
            break;
        };
        rx_buf[rx_len] = b;
        rx_len += 1;
    }

    for &b in &rx_buf[..rx_len] {
        let mut guard = HYPERVISOR_STATE.lock();
        if let Some(state) = guard.as_mut() {
            if lifecycle::serial_byte(state, b) {
                continue;
            }
            if b == 0x1D {
                lifecycle::focus_next(state);
                continue;
            }
            let target_vm = lifecycle::focus_vm_id(console::focused_vm());
            if let Some(vm) = state.partitions.get_mut(target_vm) {
                if let Some(pl011) = vm.vdev_bus.pl011_mut() {
                    pl011.push_rx_bytes(&[b]);
                }
                if let Some(target_vcpu) = vm.sync_uart_irq() {
                    if active == Some((target_vm, target_vcpu)) {
                        let mut hw_lrs = hardware_lrs(cpu);
                        vm.vgic.sync_from_lrs(target_vcpu, &mut hw_lrs);
                        vm.vgic.sync_to_lrs(target_vcpu, &mut hw_lrs);
                        kick_mask |= deferred_irq_kicks(vm);
                    } else if let Some(v) = vm.vcpus.get(target_vcpu.as_usize()) {
                        if v.is_runnable() {
                            kick_mask |= 1u32 << v.pcpu_id;
                        }
                    }
                }
            }
        }
    }
    kick_mask
}

/// Release a physical PPI when its virtual interrupt is enabled or its guest
/// has retired and quiesced the timer. Call under the hypervisor state lock.
#[cfg(feature = "dual-os")]
fn resume_timer_ppi(deferred: &mut u32, cpu: usize) {
    let bit = 1u32 << cpu;
    if *deferred & bit != 0 {
        // SAFETY: Only initialized redistributors enter the deferred mask.
        unsafe { platform::gic().enable_irq(cpu, timer_irq::EL1_VIRT) };
        *deferred &= !bit;
    }
}

#[cfg(feature = "dual-os")]
fn el2_trap_handler(frame: &mut TrapFrame, source: ExceptionSource) {
    let cpu = current_cpu_id();
    #[cfg(feature = "rk3588-qual")]
    if dsu_probe::recover_read(frame, source) {
        return;
    }
    if cpu <= linux_cpu::SECONDARY && source == ExceptionSource::CurrentElSpxIrq {
        let irq = read_icc_iar1_el1();
        if irq == IrqId::new(platform::UART_IRQ) {
            send_kick_mask(handle_uart_rx(cpu, None), cpu);
        }
        lifecycle::acknowledge(irq);
        if irq == IrqId::new(0) {
            #[cfg(feature = "rk3588")]
            if cpu == linux_cpu::BSP && linux_restart::pending() {
                linux_restart::restart(frame);
                return;
            }
            linux_cpu::start_if_ready(cpu, frame);
        }
        return;
    }
    if lifecycle::managed(cpu) && source == ExceptionSource::CurrentElSpxIrq {
        let irq = read_icc_iar1_el1();
        lifecycle::acknowledge(irq);
        if irq == IrqId::new(0) {
            lifecycle::enter_slot(cpu, frame);
        }
        return;
    }
    if !source.is_from_guest() {
        handle_fatal_el2_trap(source);
    }

    let vm_id = VmId::new(PCPU_VM_ID[cpu].load(Ordering::Acquire) as u16);
    // The boot profile pins Linux to CPUs 0 and 1. Each managed slot has one vCPU.
    let vcpu_idx = if vm_id == linux_cpu::VM { cpu } else { 0 };
    if vm_id.as_u16() == 0 {
        halt_forever();
    }
    let vcpu_id = VcpuId::new(vcpu_idx as u16);

    match source {
        ExceptionSource::LowerEl64Irq | ExceptionSource::LowerEl32Irq => {
            let irq = read_icc_iar1_el1();
            if irq.is_special() {
                return;
            }

            #[cfg(feature = "rk3588")]
            if vm_id == linux_cpu::VM && linux_restart::pending() {
                lifecycle::acknowledge(irq);
                if cpu == linux_cpu::SECONDARY {
                    linux_cpu::park(cpu, frame);
                } else {
                    linux_restart::restart(frame);
                }
                return;
            }

            if lifecycle::managed(cpu) && lifecycle::stop_requested(cpu) {
                lifecycle::acknowledge(irq);
                lifecycle::unload(cpu, frame);
                return;
            }

            #[cfg(feature = "rk3588-qual")]
            if rtos_timer::deliver(cpu, irq) {
                return;
            }

            let mut deactivate_phys = true;
            let mut kick_mask = 0u32;

            if irq == IrqId::new(platform::UART_IRQ) {
                kick_mask = handle_uart_rx(cpu, Some((vm_id, vcpu_id)));
            } else {
                let mut guard = HYPERVISOR_STATE.lock();
                if let Some(state) = guard.as_mut() {
                    state.metrics.irq_traps += 1;
                    let maint_irq = state.maint_irq;
                    let hyp_timer_irq = state.hyp_timer_irq;
                    let vm = state
                        .partitions
                        .get_mut(vm_id)
                        .expect("active partition exists");
                    let mut hw_lrs = hardware_lrs(cpu);

                    vm.vgic.sync_from_lrs(vcpu_id, &mut hw_lrs);
                    if irq == timer_irq::EL1_VIRT {
                        if vm.vgic.is_enabled(vcpu_id, irq) {
                            vm.vgic.inject_irq(vcpu_id, irq, Some(irq));
                            deactivate_phys = false;
                        } else {
                            // Linux can arm CNTV before enabling its PPI on CPU_ON.
                            // Mask delivery at the physical GIC so the level can
                            // reassert without a guest write to CNTV_CTL_EL0.
                            // SAFETY: This CPU owns the acknowledged timer PPI.
                            unsafe { platform::gic().disable_irq(cpu, irq) };
                            state.deferred_timer_ppis |= 1 << cpu;
                        }
                    } else if irq == maint_irq {
                        kick_mask |= sync_vm_uart_irq(vm, vcpu_idx);
                    } else if irq != IrqId::new(0) {
                        let outcome = handle_irq_trap(
                            vm,
                            vcpu_idx,
                            cpu as u32,
                            irq,
                            hyp_timer_irq,
                            maint_irq,
                            &mut hw_lrs,
                            &mut state.sched,
                        );
                        if matches!(outcome, IrqTrapOutcome::PassthroughInjected(_)) {
                            deactivate_phys = false;
                        }
                    }
                    // SGI 0 is the refill kick. Other IRQs can also coincide
                    // with a guest EOI and make a queued interrupt eligible.
                    vm.vgic.sync_to_lrs(vcpu_id, &mut hw_lrs);
                    kick_mask |= deferred_irq_kicks(vm);
                }
            }

            send_kick_mask(kick_mask, cpu);
            // SAFETY: `irq` was acknowledged via `read_icc_iar1_el1()`; EOImode=1 requires EOIR
            // and DIR unless delegated via HW=1 List Register.
            unsafe {
                write_icc_eoir1_el1(irq);
                if deactivate_phys {
                    write_icc_dir_el1(irq);
                }
            }
            return;
        }
        ExceptionSource::LowerEl64Fiq
        | ExceptionSource::LowerEl32Fiq
        | ExceptionSource::LowerEl64SError
        | ExceptionSource::LowerEl32SError => {
            handle_fatal_el2_trap(source);
        }
        _ => {}
    }

    let mut kick_mask = 0u32;
    let mut fault_diag: Option<(taichu_core::FaultReason, u64, u64, u64, [u8; 32], usize)> = None;
    let mut shutdown_vm_name: Option<([u8; 32], usize)> = None;
    let mut reset_requested = false;
    let mut vcpu_off = false;

    {
        let mut guard = HYPERVISOR_STATE.lock();
        let Some(state) = guard.as_mut() else {
            halt_forever();
        };

        state.metrics.sync_total += 1;
        let ec = frame.esr().ec();
        match ec {
            ExceptionClass::DataAbortLowerEl => state.metrics.data_aborts += 1,
            ExceptionClass::Hvc64 => state.metrics.hvc_calls += 1,
            ExceptionClass::Smc64 => state.metrics.smc_calls += 1,
            ExceptionClass::SysReg => state.metrics.sysreg_traps += 1,
            _ => {}
        }

        let mut vm = state
            .partitions
            .get_mut(vm_id)
            .expect("active partition exists");
        // A guest can acknowledge or EOI without trapping. Observe those
        // transitions before exposing pending/active bits through GIC MMIO.
        let mut hw_lrs = hardware_lrs(cpu);
        vm.vgic.sync_from_lrs(vcpu_id, &mut hw_lrs);
        let outcome = handle_sync_trap_with_sgi(
            vm,
            vcpu_idx,
            frame,
            &mut state.sched,
            &GLOBAL_TELEMETRY,
            |pcpu| kick_mask |= 1u32 << pcpu,
        );

        // Publish peer IRQs under the partition lock before updating the local
        // LRs. Remote CPUs receive the same EL2 wakeup used by virtual SGIs.
        if vm.vdev_bus.has_pending_ivshmem() {
            state.metrics.ivshmem_doorbells += state
                .partitions
                .route_ivshmem_doorbells_with_kick(|pcpu| kick_mask |= 1u32 << pcpu);
            vm = state
                .partitions
                .get_mut(vm_id)
                .expect("active partition exists");
        }

        kick_mask |= sync_vm_uart_irq(vm, vcpu_idx);

        #[cfg(feature = "rk3588-qual")]
        if rtos_timer::reserved(cpu) {
            rtos_timer::configure(&vm.vgic);
        }
        if state.deferred_timer_ppis != 0 && ec == ExceptionClass::DataAbortLowerEl {
            // GICR writes may target a different vCPU. Re-enable only the
            // pinned CPUs whose virtual PPI is enabled in this partition.
            for target in &vm.vcpus {
                if vm.vgic.is_enabled(target.id, timer_irq::EL1_VIRT) {
                    resume_timer_ppi(&mut state.deferred_timer_ppis, target.pcpu_id as usize);
                }
            }
        }
        if matches!(outcome, TrapOutcome::VcpuOff) {
            vm.vgic.retire_lrs(vcpu_id);
        } else {
            vm.vgic.sync_to_lrs(vcpu_id, &mut hw_lrs);
        }
        kick_mask |= deferred_irq_kicks(vm);

        match outcome {
            TrapOutcome::Resume | TrapOutcome::AdvanceAndResume | TrapOutcome::Yield => {}
            TrapOutcome::Block => {
                // Each dual-OS vCPU owns its pCPU. We resume this same frame
                // after standby or a trapped WFI, so finish the scheduler
                // transition before remote IRQs check whether to kick it.
                let key = taichu_core::VcpuKey::new(vm_id, vcpu_id);
                state.sched.wake_vcpu(key).expect("active vCPU registered");
                vm.vcpus[vcpu_idx].state =
                    state.sched.vcpu_state(key).expect("active vCPU registered");
            }
            TrapOutcome::PsciCpuOn { target_vcpu, .. } => {
                if let Some(v) = vm.vcpus.get(target_vcpu.as_usize()) {
                    // The target is either starting EL2 or parked there after CPU_OFF.
                    kick_mask |= 1u32 << v.pcpu_id;
                }
            }
            TrapOutcome::ShutdownVm => {
                let mut nb = [0u8; 32];
                let nlen = vm.name.len().min(nb.len());
                nb[..nlen].copy_from_slice(&vm.name.as_bytes()[..nlen]);
                shutdown_vm_name = Some((nb, nlen));
            }
            TrapOutcome::ResetVm => {
                reset_requested = true;
            }
            TrapOutcome::VcpuOff => {
                vcpu_off = true;
            }
            TrapOutcome::FaultVm(reason) => {
                let mut nb = [0u8; 32];
                let nlen = vm.name.len().min(nb.len());
                nb[..nlen].copy_from_slice(&vm.name.as_bytes()[..nlen]);
                fault_diag = Some((
                    reason,
                    frame.elr_el2,
                    frame.faulting_ipa().as_u64(),
                    frame.esr_el2,
                    nb,
                    nlen,
                ));
            }
        }
    }

    #[cfg(feature = "rk3588")]
    if vm_id == linux_cpu::VM {
        console::flush_linux_tx();
    }
    send_kick_mask(kick_mask, cpu);

    if lifecycle::managed(cpu)
        && (shutdown_vm_name.is_some() || reset_requested || fault_diag.is_some() || vcpu_off)
    {
        if let Some((reason, elr, ipa, esr, _, _)) = fault_diag {
            kprintln!(
                "[TAICHU-EL2] Contained fault on guest slot {}: {:?} ELR={:#018x} IPA={:#018x} ESR={:#018x}",
                cpu, reason, elr, ipa, esr,
            );
        }
        lifecycle::unload(cpu, frame);
        return;
    }

    if let Some((nb, nlen)) = shutdown_vm_name {
        let vm_name = core::str::from_utf8(&nb[..nlen]).unwrap_or("vm");
        kprintln!("\n[TAICHU-EL2] Dual-OS shutdown requested by '{}'", vm_name);
        kprintln!("[TAICHU-EL2] System shutdown complete");
        // SAFETY: PSCI SYSTEM_OFF (0x8400_0008) powers off QEMU virt machine cleanly.
        unsafe {
            let _ = smc_call(0x8400_0008, 0, 0, 0);
        }
        halt_forever();
    }

    if reset_requested {
        #[cfg(feature = "rk3588")]
        if vm_id == linux_cpu::VM {
            linux_restart::request(cpu, frame);
            return;
        }
        // SAFETY: PSCI SYSTEM_RESET (0x8400_0009) resets QEMU virt machine.
        unsafe {
            let _ = smc_call(0x8400_0009, 0, 0, 0);
        }
        halt_forever();
    }

    if let Some((reason, elr, ipa, esr, nb, nlen)) = fault_diag {
        let vm_name = core::str::from_utf8(&nb[..nlen]).unwrap_or("vm");
        kprintln!(
            "[TAICHU-EL2] Contained fault in '{}' vCPU {} (pCPU {}): {:?} ELR={:#018x} IPA={:#018x} ESR={:#018x}",
            vm_name,
            vcpu_idx,
            cpu,
            reason,
            elr,
            ipa,
            esr
        );
        halt_forever();
    }

    if vcpu_off {
        linux_cpu::park(cpu, frame);
    }
}
