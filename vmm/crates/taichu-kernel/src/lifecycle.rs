// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! EL2 serial management for the two private guest slots on QEMU virt and RK3588.

use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};

use taichu_arch::context::TrapFrame;
use taichu_arch::gicv3::{reset_virtual_interface, write_icc_dir_el1};
use taichu_arch::sysreg::{
    clean_data_to_poc, decode_vttbr_el2, dsb_sy, hcr_el2, isb, read_hcr_el2, read_vttbr_el2,
    spsr_el2, sync_guest_code, tlbi_vmalls12e1is, write_hcr_el2, write_vttbr_el2,
};
use taichu_arch::timer::{read_cntpct, timer_irq, write_cntp_ctl_el0, write_cntv_ctl_el0};
use taichu_arch::{IrqId, VcpuId, VmId};
use taichu_config::{HyperSystemConfig, MemoryRegion, VmConfig, VmOsImages, VmType};
use taichu_core::{AuditEventKind, LogLevel, VmLifecycleState, GLOBAL_TELEMETRY};

use crate::{console, kprintln, HypervisorState, HYPERVISOR_STATE, PCPU_VM_ID};

pub const FIRST_CPU: usize = 2;
pub const END_CPU: usize = 4;
pub const GUEST_IPA: u64 = taichu_config::boot::RTOS_SLOT_BASE;
pub const SLOT_RAM: u64 = taichu_config::boot::RTOS_SLOT_SIZE;
const ENTER_CONSOLE: u8 = 0x1c; // Ctrl+\
const LINE_CAPACITY: usize = 255;
const MAX_IMAGE: usize = SLOT_RAM as usize;
// IRQs targeted at EL1 cannot wake the management path at EL2.
pub const IDLE_HCR_EL2: u64 = hcr_el2::RW | hcr_el2::IMO;
static STOP_REQUESTS: AtomicU32 = AtomicU32::new(0);

pub const fn managed(cpu: usize) -> bool {
    cpu >= FIRST_CPU && cpu < END_CPU
}

const fn guest_id(cpu: usize) -> VmId {
    VmId::new(cpu as u16)
}

const fn host_ram(cpu: usize) -> u64 {
    GUEST_IPA + (cpu - FIRST_CPU) as u64 * SLOT_RAM
}

enum Slot {
    Empty,
    Receiving {
        name: String,
        size: usize,
        written: usize,
    },
    Starting,
    Running,
    Stopping,
}

pub struct RuntimeGuests {
    slots: [Slot; END_CPU - FIRST_CPU],
    config: HyperSystemConfig,
    console: bool,
    line: [u8; LINE_CAPACITY],
    line_len: usize,
    overflow: bool,
}

impl RuntimeGuests {
    pub fn new(mut config: HyperSystemConfig) -> Self {
        // A replacement gets private RAM and emulated devices with fresh state.
        config.vms.clear();
        config.ivshmem_channels.clear();
        config.default_sys_reg_acl.clear();
        Self {
            slots: [Slot::Starting, Slot::Empty],
            config,
            console: false,
            line: [0; LINE_CAPACITY],
            line_len: 0,
            overflow: false,
        }
    }

    fn slot(&mut self, cpu: usize) -> &mut Slot {
        &mut self.slots[cpu - FIRST_CPU]
    }
}

fn reply(ok: bool, message: core::fmt::Arguments<'_>) {
    let result = if ok { "OK" } else { "ERR" };
    kprintln!("\n[TAICHU-GUEST] {result} {message}");
}

/// Consumes management input. Bytes outside management mode still reach the focused guest.
pub fn serial_byte(state: &mut HypervisorState, byte: u8) -> bool {
    let runtime = &mut state.runtime;
    if byte == ENTER_CONSOLE {
        runtime.console = true;
        runtime.line_len = 0;
        runtime.overflow = false;
        reply(true, format_args!("console (help lists commands)"));
        return true;
    }
    if !runtime.console {
        return false;
    }
    match byte {
        b'\r' | b'\n' => {
            let len = core::mem::take(&mut runtime.line_len);
            if core::mem::take(&mut runtime.overflow) {
                reply(false, format_args!("line too long"));
            } else if len != 0 {
                let line = runtime.line;
                let result = core::str::from_utf8(&line[..len])
                    .map_err(|_| "expected ASCII command")
                    .and_then(|line| command(state, line));
                if let Err(message) = result {
                    reply(false, format_args!("{message}"));
                }
            }
        }
        8 | 127 if !runtime.overflow => {
            runtime.line_len = runtime.line_len.saturating_sub(1);
        }
        32..=126 if runtime.line_len < LINE_CAPACITY => {
            runtime.line[runtime.line_len] = byte;
            runtime.line_len += 1;
        }
        _ => runtime.overflow = true,
    }
    true
}

fn command(state: &mut HypervisorState, line: &str) -> Result<(), &'static str> {
    let mut args = line.split_ascii_whitespace();
    let Some(op) = args.next() else { return Ok(()) };
    #[cfg(feature = "rk3588-qual")]
    if op == "reboot-board" && args.next().is_none() {
        reply(true, format_args!("reboot-board"));
        // SAFETY: This explicit management command is accepted only on the
        // physical serial console of the RAM qualification image.
        unsafe { taichu_arch::sysreg::smc_call(0x8400_0009, 0, 0, 0) };
        return Err("firmware did not reboot the board");
    }
    if matches!(op, "help" | "list" | "exit") {
        if args.next().is_some() {
            return Err("unexpected argument");
        }
        match op {
            "help" => reply(
                true,
                format_args!(
                "list | unload SLOT | prepare SLOT NAME SIZE | data SLOT HEX | start SLOT | exit"
            ),
            ),
            "exit" => {
                state.runtime.console = false;
                reply(true, format_args!("exit"));
            }
            _ => {
                for cpu in FIRST_CPU..END_CPU {
                    let vm = state.partitions.get(guest_id(cpu));
                    let name = vm.map_or("-", |vm| vm.name.as_str());
                    match state.runtime.slot(cpu) {
                        Slot::Empty => kprintln!("\n[TAICHU-GUEST] slot {cpu} empty"),
                        Slot::Receiving {
                            name,
                            size,
                            written,
                        } => kprintln!(
                            "\n[TAICHU-GUEST] slot {cpu} receiving {name} {written}/{size}"
                        ),
                        Slot::Starting => kprintln!("\n[TAICHU-GUEST] slot {cpu} starting {name}"),
                        Slot::Running => kprintln!("\n[TAICHU-GUEST] slot {cpu} running {name}"),
                        Slot::Stopping => kprintln!("\n[TAICHU-GUEST] slot {cpu} stopping {name}"),
                    }
                }
                reply(true, format_args!("list"));
            }
        }
        return Ok(());
    }

    let cpu = args
        .next()
        .and_then(|slot| slot.parse().ok())
        .filter(|&cpu| managed(cpu))
        .ok_or("slot must be 2 or 3")?;
    match op {
        "prepare" => {
            let name = args
                .next()
                .filter(|name| {
                    name.len() <= 32
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
                .ok_or("expected guest name (1..32 letters, digits, - or _)")?;
            let size = args
                .next()
                .and_then(|len| len.parse::<usize>().ok())
                .filter(|&len| (4..=MAX_IMAGE).contains(&len))
                .ok_or("image must be 4 bytes to 64 MiB")?;
            if args.next().is_some() {
                return Err("unexpected argument");
            }
            if !matches!(state.runtime.slot(cpu), Slot::Empty) {
                return Err("unload the slot before preparing a new image");
            }
            if state.partitions.partitions.iter().any(|vm| vm.name == name) {
                return Err("guest name already in use");
            }

            // SAFETY: The empty slot has no users or device mappings. Both slots have
            // disjoint Stage-1 identity-mapped RAM. Publish the scrub to the point of
            // coherency before a replacement guest can read the range with caches off.
            unsafe {
                core::ptr::write_bytes(host_ram(cpu) as *mut u8, 0, SLOT_RAM as usize);
                clean_data_to_poc(host_ram(cpu), SLOT_RAM as usize);
            }
            *state.runtime.slot(cpu) = Slot::Receiving {
                name: name.into(),
                size,
                written: 0,
            };
            reply(true, format_args!("prepare {cpu}"));
        }
        "data" => {
            let hex = args.next().ok_or("expected hexadecimal image bytes")?;
            if args.next().is_some() || hex.len() % 2 != 0 {
                return Err("expected pairs of hexadecimal digits");
            }
            let mut bytes = [0; LINE_CAPACITY / 2];
            let len = hex.len() / 2;
            for (i, pair) in hex.as_bytes().chunks_exact(2).enumerate() {
                let hi = (pair[0] as char).to_digit(16).ok_or("invalid hex digit")?;
                let lo = (pair[1] as char).to_digit(16).ok_or("invalid hex digit")?;
                bytes[i] = (hi * 16 + lo) as u8;
            }
            let Slot::Receiving { size, written, .. } = state.runtime.slot(cpu) else {
                return Err("slot must be prepared before uploading data");
            };
            if len > *size - *written {
                return Err("data exceeds declared image size");
            }
            // SAFETY: This slot is offline and the sequential write fits its declared size.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    (host_ram(cpu) as *mut u8).add(*written),
                    len,
                );
            }
            *written += len;
            reply(true, format_args!("data {cpu} {written}"));
        }
        "start" => {
            if args.next().is_some() {
                return Err("unexpected argument");
            }
            let Slot::Receiving {
                name,
                size,
                written,
            } = state.runtime.slot(cpu)
            else {
                return Err("slot must be prepared before starting");
            };
            if size != written {
                return Err("image transfer is incomplete");
            }
            let image_size = *size;
            let mut memory = MemoryRegion::ram("private-ram", host_ram(cpu), SLOT_RAM);
            memory.guest_ipa = GUEST_IPA;
            let vm = VmConfig {
                id: guest_id(cpu).as_u16() - 1,
                name: name.clone(),
                vm_type: VmType::User,
                one_to_one_map: host_ram(cpu) == GUEST_IPA,
                vcpu_count: 1,
                vcpu_affinity: alloc::vec![cpu as u32],
                exclusive_cpus: true,
                memory: alloc::vec![memory],
                virtual_pl011: true,
                os_images: VmOsImages {
                    kernel_load_pa: host_ram(cpu),
                    kernel_entry_ipa: GUEST_IPA,
                    kernel_size: image_size as u64,
                    ..VmOsImages::default()
                },
                ..VmConfig::default()
            };

            if let Err(error) = state.partitions.add_from_config(
                &vm,
                &state.runtime.config,
                &mut state.alloc,
                &mut state.sched,
                read_cntpct(),
            ) {
                reply(false, format_args!("{error}"));
                return Ok(());
            }
            // SAFETY: The slot is offline and the image resides in identity-mapped guest RAM.
            unsafe { sync_guest_code(host_ram(cpu), image_size) };
            *state.runtime.slot(cpu) = Slot::Starting;
            reply(true, format_args!("start {cpu}"));
            crate::send_kick_mask(1 << cpu, crate::current_cpu_id());
        }
        "unload" => {
            if args.next().is_some() {
                return Err("unexpected argument");
            }
            match state.runtime.slot(cpu) {
                Slot::Receiving { .. } => *state.runtime.slot(cpu) = Slot::Empty,
                Slot::Running | Slot::Starting => {
                    *state.runtime.slot(cpu) = Slot::Stopping;
                    STOP_REQUESTS.fetch_or(1 << cpu, Ordering::Release);
                    crate::send_kick_mask(1 << cpu, crate::current_cpu_id());
                }
                Slot::Empty | Slot::Stopping => {}
            }
            reply(true, format_args!("unload {cpu}"));
        }
        _ => return Err("unknown command (try help)"),
    }
    Ok(())
}

pub fn stop_requested(cpu: usize) -> bool {
    STOP_REQUESTS.load(Ordering::Acquire) & (1 << cpu) != 0
}

extern "C" fn idle() -> ! {
    loop {
        taichu_arch::sysreg::wfi();
    }
}

pub fn idle_frame() -> TrapFrame {
    let mut frame = TrapFrame::new();
    frame.elr_el2 = idle as *const () as u64;
    frame.spsr_el2 = spsr_el2::M_EL2H | spsr_el2::D | spsr_el2::A | spsr_el2::F;
    frame
}

/// Retire the current CPU's guest context before publishing a parking
/// acknowledgement. An assigned CPU may still be waiting for its first entry.
pub(crate) fn retire_guest(cpu: usize, id: VmId) {
    assert_eq!(cpu, crate::current_cpu_id());
    let active = read_hcr_el2() & hcr_el2::VM != 0;
    if active {
        assert_eq!(decode_vttbr_el2(read_vttbr_el2()).0, id.as_u16());
    }
    // SAFETY: EL2 with IRQs masked on this guest's dedicated CPU. Disable
    // Stage-2 walks, then invalidate the old VMID while it is still selected.
    unsafe {
        write_cntv_ctl_el0(0);
        write_cntp_ctl_el0(0);
        reset_virtual_interface();
        // The previous virtual timer may have been delegated to a hardware LR,
        // already deactivated by the guest, or never acknowledged on this CPU.
        dsb_sy();
        crate::platform::gic().clear_peripheral_irq(cpu, timer_irq::EL1_VIRT);
        write_hcr_el2(IDLE_HCR_EL2);
        isb();
        if active {
            tlbi_vmalls12e1is();
        }
        write_vttbr_el2(0);
        isb();
    }
    PCPU_VM_ID[cpu].store(0, Ordering::Release);
}

/// Called on the slot's own CPU, with IRQs masked, after its interrupt is acknowledged.
pub fn unload(cpu: usize, frame: &mut TrapFrame) {
    #[cfg(feature = "rk3588-qual")]
    if cpu == FIRST_CPU {
        crate::rtos_timer::disable();
    }
    let mut guard = HYPERVISOR_STATE.lock();
    let state = guard.as_mut().expect("runtime state installed");
    let id = guest_id(cpu);

    if let Some(vm) = state.partitions.get(id) {
        assert_eq!(vm.vcpus.len(), 1);
        assert_eq!(vm.vcpus[0].pcpu_id as usize, cpu);
        #[cfg(feature = "rk3588-qual")]
        if vm.passthrough_irqs.contains(&crate::platform::CAN_IRQ) {
            // SAFETY: The guest is stopped on its only CPU.
            unsafe { crate::platform::quiesce_can(cpu) };
        }
        retire_guest(cpu, id);
        // A slot may exit with an expired timer before enabling its virtual PPI.
        // The next guest must inherit the normal, unmasked physical interrupt.
        crate::resume_timer_ppi(&mut state.deferred_timer_ppis, cpu);
        // SAFETY: The only CPU has retired the VMID and the runtime lock prevents
        // re-entry. The optional PIO device is stopped and no DMA devices are assigned.
        unsafe {
            state
                .partitions
                .remove_quiesced(id, &mut state.alloc, &mut state.sched)
                .expect("managed partition exists");
        }
        console::detach_slot(cpu);
        GLOBAL_TELEMETRY.record(
            LogLevel::Info,
            AuditEventKind::VmRemoved,
            id,
            VcpuId::BSP,
            read_cntpct(),
            cpu as u32,
            host_ram(cpu),
            SLOT_RAM,
        );
        kprintln!("\n[TAICHU-GUEST] unloaded slot {cpu}");
    }
    STOP_REQUESTS.fetch_and(!(1 << cpu), Ordering::Release);
    *state.runtime.slot(cpu) = Slot::Empty;
    *frame = idle_frame();
}

/// Installs a prepared partition on this CPU, or enters EL2 idle until the start SGI.
pub fn enter_slot(cpu: usize, frame: &mut TrapFrame) {
    if stop_requested(cpu) {
        unload(cpu, frame);
        return;
    }
    #[cfg(feature = "rk3588")]
    kprintln!("[TAICHU-EL2] pCPU {cpu} entering guest slot");
    let mut guard = HYPERVISOR_STATE.lock();
    let state = guard.as_mut().expect("runtime state installed");
    if !matches!(state.runtime.slot(cpu), Slot::Starting) {
        return;
    }
    let id = guest_id(cpu);
    let vm = state
        .partitions
        .get_mut(id)
        .expect("starting partition exists");
    vm.vdev_bus
        .pl011_mut()
        .expect("managed UART")
        .set_tx_hook(Some(if cpu == FIRST_CPU {
            console::vm1_pl011_tx_hook
        } else {
            console::vm2_pl011_tx_hook
        }));
    let vcpu = &mut vm.vcpus[0];
    let _ = state.sched.schedule_next(cpu as u32);
    vcpu.state = taichu_core::VcpuState::Running;
    vm.lifecycle = VmLifecycleState::Running;
    *frame = vcpu.trap_frame;
    #[cfg(feature = "rk3588")]
    kprintln!("[TAICHU-EL2] pCPU {cpu} clearing previous guest register state");
    reset_private_registers();
    #[cfg(feature = "rk3588")]
    kprintln!("[TAICHU-EL2] pCPU {cpu} installing guest context");
    crate::install_guest_context(vcpu, &vm.stage2, &state.alloc);
    #[cfg(feature = "rk3588-qual")]
    if cpu == FIRST_CPU && vm.passthrough_irqs.contains(&crate::platform::CAN_IRQ) {
        crate::rtos_timer::enable();
    }
    PCPU_VM_ID[cpu].store(id.as_usize(), Ordering::Release);
    *state.runtime.slot(cpu) = Slot::Running;
    GLOBAL_TELEMETRY.record(
        LogLevel::Info,
        AuditEventKind::VmCreated,
        id,
        VcpuId::BSP,
        read_cntpct(),
        cpu as u32,
        host_ram(cpu),
        SLOT_RAM,
    );
    kprintln!(
        "[TAICHU-EL2] pCPU {cpu} launching '{}' vCPU 0 @ {:#018x}",
        vm.name,
        frame.elr_el2,
    );
    kprintln!("\n[TAICHU-GUEST] running slot {cpu} {}", vm.name);
}

pub(crate) fn reset_private_registers() {
    static ZERO: [u8; 512] = [0; 512];
    // Cortex-A53 has FP/ASIMD and no SVE. The EL2 build uses the soft-float ABI.
    // Mask debug and PMU access for managed guests on this dedicated CPU.
    // SAFETY: Executed at EL2 before entering a new guest on the slot CPU.
    unsafe {
        core::arch::asm!(
            "mrs {debug}, mdcr_el2",
            "orr {debug}, {debug}, #0x40",    // TPM
            "orr {debug}, {debug}, #0x300",   // TDE and TDA
            "msr mdcr_el2, {debug}",
            ".arch_extension fp",
            "msr fpcr, xzr", "msr fpsr, xzr",
            "ldp q0, q1, [{buf}, #0]", "ldp q2, q3, [{buf}, #32]",
            "ldp q4, q5, [{buf}, #64]", "ldp q6, q7, [{buf}, #96]",
            "ldp q8, q9, [{buf}, #128]", "ldp q10, q11, [{buf}, #160]",
            "ldp q12, q13, [{buf}, #192]", "ldp q14, q15, [{buf}, #224]",
            "ldp q16, q17, [{buf}, #256]", "ldp q18, q19, [{buf}, #288]",
            "ldp q20, q21, [{buf}, #320]", "ldp q22, q23, [{buf}, #352]",
            "ldp q24, q25, [{buf}, #384]", "ldp q26, q27, [{buf}, #416]",
            "ldp q28, q29, [{buf}, #448]", "ldp q30, q31, [{buf}, #480]",
            ".arch_extension nofp",
            debug = out(reg) _,
            buf = in(reg) ZERO.as_ptr(),
            options(nostack, readonly),
        );
    }
}

/// Console input routes by VMID. Return to Linux after the focused guest disappears.
pub fn focus_next(state: &HypervisorState) {
    let current = console::focused_vm();
    let next = (1..=END_CPU - FIRST_CPU)
        .find(|&candidate| {
            candidate > current && matches!(state.runtime.slots[candidate - 1], Slot::Running)
        })
        .unwrap_or(0);
    console::set_focus(next);
}

pub const fn focus_vm_id(index: usize) -> VmId {
    if index == 0 {
        VmId::new(1)
    } else {
        guest_id(index + FIRST_CPU - 1)
    }
}

pub fn acknowledge(irq: IrqId) {
    if !irq.is_special() {
        // SAFETY: The caller acknowledged this IRQ on the current physical CPU.
        unsafe {
            taichu_arch::gicv3::write_icc_eoir1_el1(irq);
            write_icc_dir_el1(irq);
        }
    }
}
