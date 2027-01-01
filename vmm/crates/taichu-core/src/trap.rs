// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! EL2 Synchronous & IRQ Trap Router.
//!
//! Dispatches ARMv8-A EL2 traps (`ESR_EL2`) for:
//! - Data Abort (`EC = 0x24`) -> virtual GICv3 (`GICD`/`GICR`) or [`crate::vdev::VdevBus`]
//! - `HVC64` (`EC = 0x16`) -> vPSCI + [`crate::hypercall`]
//! - `SMC64` (`EC = 0x17`) -> vPSCI/SMCCC
//! - System Register traps (`EC = 0x18`, e.g., `ICC_SGI1R_EL1`)
//! - `WFI`/`WFE` (`EC = 0x01`)
//! - Physical IRQ handling -> preemption tick, maintenance refill, or passthrough vIRQ injection.

use taichu_arch::context::TrapFrame;
use taichu_arch::gicv3::Sgi1rValue;
use taichu_arch::sysreg::ExceptionClass;
use taichu_arch::vgicv3::GicV3HwLrs;
use taichu_arch::{GuestPhysAddr, IrqId, VcpuId};

use crate::hypercall::{dispatch_hypercall, HypercallOutcome};
use crate::sched::{PriorityScheduler, SchedDecision, VcpuKey};
use crate::telemetry::{AuditEventKind, LogLevel, TelemetryRing, DEFAULT_TELEMETRY_CAPACITY};
use crate::vcpu::{FaultReason, VcpuState};
use crate::vdev::VdevError;
use crate::vm::VmPartition;

/// Outcome returned by [`handle_sync_trap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapOutcome {
    /// Return directly to guest (e.g., `HVC`, where `ELR_EL2` already points to `PC + 4`).
    Resume,
    /// `ELR_EL2` was advanced past the trapped instruction; resume guest.
    AdvanceAndResume,
    /// Calling vCPU yielded its time slice.
    Yield,
    /// Calling vCPU blocked (e.g., `WFI` or PSCI `CPU_SUSPEND`).
    Block,
    /// Calling vCPU powered off via PSCI `CPU_OFF`.
    VcpuOff,
    /// Secondary vCPU powered on via PSCI `CPU_ON` — caller/scheduler should wake `target_vcpu`.
    PsciCpuOn {
        target_vcpu: VcpuId,
        entry_point: GuestPhysAddr,
        context_id: u64,
    },
    /// Guest faulted and was safely isolated without panicking EL2.
    FaultVm(FaultReason),
    /// Guest requested clean power-off (`SYSTEM_OFF` or `VmShutdown`).
    ShutdownVm,
    /// Guest requested warm/cold reset (`SYSTEM_RESET`).
    ResetVm,
}

/// Outcome returned by [`handle_irq_trap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqTrapOutcome {
    /// Hypervisor preemption tick processed.
    SchedTick(SchedDecision),
    /// vGICv3 maintenance interrupt refilled List Registers.
    VgicMaintenance,
    /// Physical passthrough IRQ injected into target VM's `VirtualGicV3`.
    PassthroughInjected(IrqId),
    /// Spurious or untracked IRQ ignored safely.
    Ignored,
}

/// Routes a synchronous trap originating from `vm.vcpus[vcpu_idx]`.
pub fn handle_sync_trap(
    vm: &mut VmPartition,
    vcpu_idx: usize,
    frame: &mut TrapFrame,
    sched: &mut PriorityScheduler,
    telemetry: &TelemetryRing<DEFAULT_TELEMETRY_CAPACITY>,
) -> TrapOutcome {
    handle_sync_trap_with_sgi(vm, vcpu_idx, frame, sched, telemetry, |_| {})
}

/// Reports runnable remote recipients of SGIs and SPIs released by GICD writes.
/// Collect wakeups here and send them after releasing the VM lock.
pub fn handle_sync_trap_with_sgi(
    vm: &mut VmPartition,
    vcpu_idx: usize,
    frame: &mut TrapFrame,
    sched: &mut PriorityScheduler,
    telemetry: &TelemetryRing<DEFAULT_TELEMETRY_CAPACITY>,
    mut on_remote_irq: impl FnMut(u32),
) -> TrapOutcome {
    let vcpu_id = VcpuId::new(vcpu_idx as u16);
    let esr = frame.esr();
    let mut notify = |vcpu: &crate::vcpu::Vcpu| {
        if vcpu.id != vcpu_id && vcpu.is_runnable() {
            on_remote_irq(vcpu.pcpu_id);
        }
    };

    match esr.ec() {
        ExceptionClass::DataAbortLowerEl => {
            let Some(dabt) = esr.data_abort() else {
                return contain_vm_fault(
                    vm,
                    vcpu_idx,
                    FaultReason::DataAbort,
                    frame,
                    sched,
                    telemetry,
                );
            };
            if !dabt.isv || dabt.s1ptw {
                return contain_vm_fault(
                    vm,
                    vcpu_idx,
                    FaultReason::DataAbort,
                    frame,
                    sched,
                    telemetry,
                );
            }
            let ipa = frame.faulting_ipa();
            let size = dabt.access_bytes;

            if dabt.is_write {
                let raw_val = frame.read_gpr(dabt.srt);
                let masked_val = mask_to_access_width(raw_val, size);
                if vm.try_vgic_write_with_targets(ipa, size, masked_val, notify) {
                    frame.advance_pc();
                    return TrapOutcome::AdvanceAndResume;
                }
                match vm.vdev_bus.dispatch_write(ipa, size, masked_val) {
                    Ok(()) => {
                        frame.advance_pc();
                        TrapOutcome::AdvanceAndResume
                    }
                    Err(VdevError::AccessDenied) => {
                        telemetry.record(
                            LogLevel::Warn,
                            AuditEventKind::SysRegAclDenied,
                            vm.id,
                            vcpu_id,
                            0,
                            esr.iss(),
                            ipa.as_u64(),
                            masked_val,
                        );
                        contain_vm_fault(
                            vm,
                            vcpu_idx,
                            FaultReason::SecurityViolation,
                            frame,
                            sched,
                            telemetry,
                        )
                    }
                    Err(_) => {
                        telemetry.record(
                            LogLevel::Error,
                            AuditEventKind::MmioTrap,
                            vm.id,
                            vcpu_id,
                            0,
                            esr.iss(),
                            ipa.as_u64(),
                            masked_val,
                        );
                        contain_vm_fault(
                            vm,
                            vcpu_idx,
                            FaultReason::DataAbort,
                            frame,
                            sched,
                            telemetry,
                        )
                    }
                }
            } else {
                if let Some(val) = vm.try_vgic_read(vcpu_id, ipa, size) {
                    let final_val =
                        sign_extend_if_needed(val, size, dabt.sign_extend, dabt.is_64bit_reg);
                    frame.write_gpr(dabt.srt, final_val);
                    frame.advance_pc();
                    return TrapOutcome::AdvanceAndResume;
                }
                match vm.vdev_bus.dispatch_read(ipa, size) {
                    Ok(val) => {
                        let final_val =
                            sign_extend_if_needed(val, size, dabt.sign_extend, dabt.is_64bit_reg);
                        frame.write_gpr(dabt.srt, final_val);
                        frame.advance_pc();
                        TrapOutcome::AdvanceAndResume
                    }
                    Err(VdevError::AccessDenied) => {
                        telemetry.record(
                            LogLevel::Warn,
                            AuditEventKind::SysRegAclDenied,
                            vm.id,
                            vcpu_id,
                            0,
                            esr.iss(),
                            ipa.as_u64(),
                            0,
                        );
                        contain_vm_fault(
                            vm,
                            vcpu_idx,
                            FaultReason::SecurityViolation,
                            frame,
                            sched,
                            telemetry,
                        )
                    }
                    Err(_) => {
                        telemetry.record(
                            LogLevel::Error,
                            AuditEventKind::MmioTrap,
                            vm.id,
                            vcpu_id,
                            0,
                            esr.iss(),
                            ipa.as_u64(),
                            0,
                        );
                        contain_vm_fault(
                            vm,
                            vcpu_idx,
                            FaultReason::DataAbort,
                            frame,
                            sched,
                            telemetry,
                        )
                    }
                }
            }
        }
        ExceptionClass::Hvc64 => {
            // ARMv8-A HVC already sets ELR_EL2 = next instruction (PC + 4).
            handle_psci_or_hypercall(vm, vcpu_idx, frame, sched, telemetry, false)
        }
        ExceptionClass::Smc64 => {
            // ARMv8-A trapped SMC (HCR_EL2.TSC=1) leaves ELR_EL2 pointing at SMC -> advance PC.
            let outcome = handle_psci_or_hypercall(vm, vcpu_idx, frame, sched, telemetry, true);
            match outcome {
                TrapOutcome::Resume => {
                    frame.advance_pc();
                    TrapOutcome::AdvanceAndResume
                }
                // A board without a snapshot may deny SYSTEM_RESET and resume.
                TrapOutcome::Yield
                | TrapOutcome::Block
                | TrapOutcome::PsciCpuOn { .. }
                | TrapOutcome::ResetVm => {
                    frame.advance_pc();
                    outcome
                }
                other => other,
            }
        }
        ExceptionClass::SysReg => {
            // ISS bits for MSR/MRS: Op0[21:20], Op2[19:17], Op1[16:14], CRn[13:10], Rt[9:5], CRm[4:1], Direction[0]
            let iss = esr.iss();
            let op0 = (iss >> 20) & 0x3;
            let op2 = (iss >> 17) & 0x7;
            let op1 = (iss >> 14) & 0x7;
            let crn = (iss >> 10) & 0xF;
            let rt = ((iss >> 5) & 0x1F) as u8;
            let crm = (iss >> 1) & 0xF;
            let is_read = (iss & 1) != 0;

            // ICC_SGI1R_EL1: Op0=3, Op1=0, CRn=12, CRm=11, Op2=5, write
            if !is_read && op0 == 3 && op1 == 0 && crn == 12 && crm == 11 && op2 == 5 {
                let sgi_val = frame.read_gpr(rt);
                vm.vgic
                    .inject_sgi_with_targets(vcpu_id, Sgi1rValue::decode(sgi_val), |i| {
                        if let Some(vcpu) = vm.vcpus.get(i) {
                            notify(vcpu);
                        }
                    });
                frame.advance_pc();
                return TrapOutcome::AdvanceAndResume;
            }

            // Other trapped sysregs: RAZ / WI safely + advance PC.
            if is_read {
                frame.write_gpr(rt, 0);
            }
            frame.advance_pc();
            TrapOutcome::AdvanceAndResume
        }
        ExceptionClass::WfiWfe => {
            frame.advance_pc();
            let is_wfe = (esr.iss() & 1) != 0;
            if is_wfe {
                let _ = sched.yield_current(vm.vcpus.get(vcpu_idx).map_or(0, |v| v.pcpu_id));
                TrapOutcome::Yield
            } else {
                if let Some(v) = vm.vcpus.get_mut(vcpu_idx) {
                    v.state = VcpuState::Blocked;
                }
                let _ = sched.block_vcpu(VcpuKey::new(vm.id, vcpu_id));
                TrapOutcome::Block
            }
        }
        ExceptionClass::InstructionAbortLowerEl => contain_vm_fault(
            vm,
            vcpu_idx,
            FaultReason::InstructionAbort,
            frame,
            sched,
            telemetry,
        ),
        _ => contain_vm_fault(
            vm,
            vcpu_idx,
            FaultReason::IllegalException,
            frame,
            sched,
            telemetry,
        ),
    }
}

/// Routes a physical EL2 IRQ trap on `pcpu_id` while `vm.vcpus[vcpu_idx]` is active.
#[allow(clippy::too_many_arguments)]
pub fn handle_irq_trap<L: GicV3HwLrs>(
    vm: &mut VmPartition,
    vcpu_idx: usize,
    pcpu_id: u32,
    irq_id: IrqId,
    hyp_timer_irq: IrqId,
    maintenance_irq: IrqId,
    hw_lrs: &mut L,
    sched: &mut PriorityScheduler,
) -> IrqTrapOutcome {
    if irq_id == hyp_timer_irq {
        let decision = sched.on_timer_tick(pcpu_id);
        return IrqTrapOutcome::SchedTick(decision);
    }
    if irq_id == maintenance_irq {
        vm.vgic
            .handle_maintenance_irq(VcpuId::new(vcpu_idx as u16), hw_lrs);
        return IrqTrapOutcome::VgicMaintenance;
    }
    if vm.passthrough_irqs.contains(&irq_id) {
        vm.vgic
            .inject_irq(VcpuId::new(vcpu_idx as u16), irq_id, Some(irq_id));
        return IrqTrapOutcome::PassthroughInjected(irq_id);
    }
    IrqTrapOutcome::Ignored
}

fn handle_psci_or_hypercall(
    vm: &mut VmPartition,
    vcpu_idx: usize,
    frame: &mut TrapFrame,
    sched: &mut PriorityScheduler,
    telemetry: &TelemetryRing<DEFAULT_TELEMETRY_CAPACITY>,
    is_smc: bool,
) -> TrapOutcome {
    use taichu_arch::vpsci::{handle_psci_call, PsciAction, PsciStatus};

    /// MPIDR_EL1 affinity bitmask: Aff3[39:32] | Aff2[23:16] | Aff1[15:8] | Aff0[7:0].
    const MPIDR_AFFINITY_MASK: u64 = 0x0000_00FF_00FF_FFFF;

    let vcpu_id = VcpuId::new(vcpu_idx as u16);
    // Reject non-zero upper 32 bits in x0 so 64-bit values cannot alias 32-bit SMCCC/PSCI IDs.
    // SMCCC vendor hypervisor calls (0x86xx_xxxx) never enter the PSCI decoder.
    let action = if frame.x[0] <= u32::MAX as u64 && frame.x[0] >> 24 != 0x86 {
        handle_psci_call(frame.x[0] as u32, frame.x[1], frame.x[2], frame.x[3])
    } else {
        PsciAction::NotPsci
    };

    match action {
        PsciAction::Return(val) => {
            frame.x[0] = val as u64;
            TrapOutcome::Resume
        }
        PsciAction::CpuSuspend { .. } => {
            if let Some(v) = vm.vcpus.get_mut(vcpu_idx) {
                v.state = VcpuState::Blocked;
            }
            let _ = sched.block_vcpu(VcpuKey::new(vm.id, vcpu_id));
            frame.x[0] = PsciStatus::Success.as_i64() as u64;
            TrapOutcome::Block
        }
        PsciAction::CpuOff => {
            if let Some(v) = vm.vcpus.get_mut(vcpu_idx) {
                v.state = VcpuState::Halted;
            }
            let _ = sched.halt_vcpu(VcpuKey::new(vm.id, vcpu_id));
            frame.x[0] = PsciStatus::Success.as_i64() as u64;
            TrapOutcome::VcpuOff
        }
        PsciAction::CpuOn {
            target_mpidr,
            entry_point,
            context_id,
        } => {
            if (target_mpidr & !MPIDR_AFFINITY_MASK) != 0 {
                frame.x[0] = PsciStatus::InvalidParameters.as_i64() as u64;
                return TrapOutcome::Resume;
            }
            let target_idx = vm
                .vcpus
                .iter()
                .position(|v| (v.mpidr & MPIDR_AFFINITY_MASK) == target_mpidr);
            let Some(tidx) = target_idx else {
                frame.x[0] = PsciStatus::InvalidParameters.as_i64() as u64;
                return TrapOutcome::Resume;
            };
            if !matches!(vm.vcpus[tidx].state, VcpuState::Created | VcpuState::Halted) {
                frame.x[0] = PsciStatus::AlreadyOn.as_i64() as u64;
                return TrapOutcome::Resume;
            }
            vm.vcpus[tidx].configure_entry(entry_point, context_id);
            let target_vcpu = vm.vcpus[tidx].id;
            let _ = sched.online_vcpu(VcpuKey::new(vm.id, target_vcpu));
            telemetry.record(
                LogLevel::Info,
                AuditEventKind::VcpuOnline,
                vm.id,
                target_vcpu,
                0,
                0,
                entry_point.as_u64(),
                context_id,
            );
            frame.x[0] = PsciStatus::Success.as_i64() as u64;
            TrapOutcome::PsciCpuOn {
                target_vcpu,
                entry_point,
                context_id,
            }
        }
        PsciAction::AffinityInfo {
            target_affinity, ..
        } => {
            let status = if (target_affinity & !MPIDR_AFFINITY_MASK) != 0 {
                PsciStatus::InvalidParameters.as_i64()
            } else {
                vm.vcpus
                    .iter()
                    .find(|v| (v.mpidr & MPIDR_AFFINITY_MASK) == target_affinity)
                    .map_or(PsciStatus::InvalidParameters.as_i64(), |v| {
                        if matches!(
                            v.state,
                            VcpuState::Created | VcpuState::Halted | VcpuState::Faulted
                        ) {
                            1 // OFF
                        } else {
                            0 // ON
                        }
                    })
            };
            frame.x[0] = status as u64;
            TrapOutcome::Resume
        }
        PsciAction::SystemOff => {
            vm.shutdown();
            let _ = sched.halt_vm(vm.id);
            telemetry.record(
                LogLevel::Info,
                AuditEventKind::VmShutdown,
                vm.id,
                vcpu_id,
                0,
                0,
                0,
                0,
            );
            TrapOutcome::ShutdownVm
        }
        PsciAction::SystemReset => {
            telemetry.record(
                LogLevel::Info,
                AuditEventKind::VmReset,
                vm.id,
                vcpu_id,
                0,
                0,
                0,
                0,
            );
            TrapOutcome::ResetVm
        }
        PsciAction::NotPsci => {
            if is_smc {
                frame.x[0] = PsciStatus::NotSupported.as_i64() as u64;
                return TrapOutcome::Resume;
            }
            match dispatch_hypercall(vm, vcpu_id, frame, telemetry) {
                HypercallOutcome::Resume => TrapOutcome::Resume,
                HypercallOutcome::Yield => {
                    let pcpu = vm.vcpus.get(vcpu_idx).map_or(0, |v| v.pcpu_id);
                    let _ = sched.yield_current(pcpu);
                    TrapOutcome::Yield
                }
                HypercallOutcome::ShutdownVm => {
                    let _ = sched.halt_vm(vm.id);
                    TrapOutcome::ShutdownVm
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
fn contain_vm_fault(
    vm: &mut VmPartition,
    vcpu_idx: usize,
    reason: FaultReason,
    frame: &TrapFrame,
    sched: &mut PriorityScheduler,
    telemetry: &TelemetryRing<DEFAULT_TELEMETRY_CAPACITY>,
) -> TrapOutcome {
    let vcpu_id = VcpuId::new(vcpu_idx as u16);
    vm.contain_fault(vcpu_idx, reason, frame);
    sched.fault_contain_vm(vm.id, reason);
    telemetry.record(
        LogLevel::Error,
        AuditEventKind::VmFaulted,
        vm.id,
        vcpu_id,
        0,
        reason as u32,
        frame.faulting_ipa().as_u64(),
        frame.esr_el2,
    );
    TrapOutcome::FaultVm(reason)
}

#[inline(always)]
const fn mask_to_access_width(val: u64, size: u8) -> u64 {
    match size {
        1 => val & 0xFF,
        2 => val & 0xFFFF,
        4 => val & 0xFFFF_FFFF,
        _ => val,
    }
}

#[inline]
const fn sign_extend_if_needed(val: u64, size: u8, sign_extend: bool, is_64bit: bool) -> u64 {
    let masked = mask_to_access_width(val, size);
    if !sign_extend {
        return if is_64bit {
            masked
        } else {
            masked & 0xFFFF_FFFF
        };
    }
    let extended = match size {
        1 => (masked as u8 as i8) as i64 as u64,
        2 => (masked as u16 as i16) as i64 as u64,
        4 => (masked as u32 as i32) as i64 as u64,
        _ => masked,
    };
    if is_64bit {
        extended
    } else {
        extended & 0xFFFF_FFFF
    }
}

#[cfg(test)]
mod tests;
