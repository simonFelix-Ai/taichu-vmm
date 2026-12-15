// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Virtual CPU (`Vcpu`) execution state, register context, and fault isolation records.

use taichu_arch::context::{El1SysRegs, TrapFrame};
use taichu_arch::sysreg::{encode_mpidr, hcr_el2, spsr_el2};
use taichu_arch::timer::VirtualTimerState;
use taichu_arch::{GuestPhysAddr, VcpuId, VmId};
use taichu_config::SchedPolicy;

/// Lifecycle states of a guest [`Vcpu`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuState {
    /// Allocated and configured, not yet runnable.
    Created,
    /// Runnable in the scheduler's ready queue for its pinned physical CPU.
    Ready,
    /// Currently executing on its pinned physical CPU.
    Running,
    /// Suspended on WFI, virtual IRQ wait, or PSCI CPU_SUSPEND.
    Blocked,
    /// Contained guest fault; isolated and permanently excluded from scheduling.
    Faulted,
    /// Cleanly powered off via PSCI `CPU_OFF` / `SYSTEM_OFF` or hypervisor shutdown.
    Halted,
}

/// Classification of a contained guest fault on a [`Vcpu`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultReason {
    /// Unhandled or unauthorized Stage-2 Data Abort (e.g., unmapped IPA or ACL violation).
    DataAbort,
    /// Unhandled Instruction Abort from lower EL.
    InstructionAbort,
    /// Security violation (e.g., `Vsyscfg` deny-by-default hit or invalid hypercall).
    SecurityViolation,
    /// Unknown or illegal synchronous exception from guest.
    IllegalException,
    /// Lower-EL SError or fatal trap.
    GuestSError,
}

/// Captured diagnostic details when a [`Vcpu`] enters [`VcpuState::Faulted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpuFaultInfo {
    pub reason: FaultReason,
    pub esr_el2: u64,
    pub far_el2: u64,
    pub hpfar_el2: u64,
    pub elr_el2: u64,
    pub faulting_ipa: GuestPhysAddr,
}

/// Per-vCPU state combining architectural registers, virtual timer, priority, and pCPU affinity.
#[derive(Debug, Clone)]
pub struct Vcpu {
    pub id: VcpuId,
    pub vm_id: VmId,
    /// Static physical CPU core this vCPU is pinned to.
    pub pcpu_id: u32,
    /// Virtual MPIDR_EL1 / VMPIDR_EL2 exposed to the guest.
    pub mpidr: u64,
    /// Priority (`0` = highest real-time priority, `255` = lowest).
    pub priority: u8,
    pub policy: SchedPolicy,
    pub time_slice_ticks: u32,
    pub remaining_ticks: u32,
    pub state: VcpuState,
    pub fault_info: Option<VcpuFaultInfo>,
    pub trap_frame: TrapFrame,
    pub el1_sysregs: El1SysRegs,
    pub timer: VirtualTimerState,
    pub hcr_el2: u64,
    pub total_ticks_run: u64,
}

impl Vcpu {
    /// Creates a new [`Vcpu`] pinned to `pcpu_id` in [`VcpuState::Created`].
    pub fn new(
        vm_id: VmId,
        id: VcpuId,
        pcpu_id: u32,
        priority: u8,
        policy: SchedPolicy,
        time_slice_ticks: u32,
        boot_cntpct: u64,
    ) -> Self {
        let mpidr = encode_mpidr(0, 0, 0, id.as_u16() as u8);
        let slice = time_slice_ticks.max(1);
        let clamped_priority = priority.min(crate::sched::MAX_GUEST_PRIORITY);
        Self {
            id,
            vm_id,
            pcpu_id,
            mpidr,
            priority: clamped_priority,
            policy,
            time_slice_ticks: slice,
            remaining_ticks: slice,
            state: VcpuState::Created,
            fault_info: None,
            trap_frame: TrapFrame::new(),
            el1_sysregs: El1SysRegs::reset_defaults(),
            timer: VirtualTimerState::new_anchored(boot_cntpct),
            hcr_el2: hcr_el2::GUEST_DEFAULT,
            total_ticks_run: 0,
        }
    }

    /// Configures initial guest entry point (`ELR_EL2`), DTB IPA (`x0`), and EL1h SPSR.
    pub fn configure_entry(&mut self, entry_ipa: GuestPhysAddr, arg_x0: u64) {
        self.trap_frame = TrapFrame::new();
        self.trap_frame.elr_el2 = entry_ipa.as_u64();
        self.trap_frame.spsr_el2 = spsr_el2::GUEST_EL1H_MASKED;
        self.trap_frame.x[0] = arg_x0;
        self.el1_sysregs = El1SysRegs::reset_defaults();
        self.fault_info = None;
        self.remaining_ticks = self.time_slice_ticks;
        self.state = VcpuState::Ready;
    }

    /// Transitions this vCPU to [`VcpuState::Faulted`] with captured diagnostic state.
    pub fn mark_faulted(&mut self, reason: FaultReason, frame: &TrapFrame) {
        self.state = VcpuState::Faulted;
        self.fault_info = Some(VcpuFaultInfo {
            reason,
            esr_el2: frame.esr_el2,
            far_el2: frame.far_el2,
            hpfar_el2: frame.hpfar_el2,
            elr_el2: frame.elr_el2,
            faulting_ipa: frame.faulting_ipa(),
        });
    }

    /// Returns `true` if the vCPU can be scheduled (`Ready` or `Running`).
    #[inline]
    pub const fn is_runnable(&self) -> bool {
        matches!(self.state, VcpuState::Ready | VcpuState::Running)
    }

    /// Consumes one scheduler tick; returns `true` if the configured time slice expired.
    #[inline]
    pub fn consume_tick(&mut self) -> bool {
        self.total_ticks_run = self.total_ticks_run.saturating_add(1);
        if self.remaining_ticks > 1 {
            self.remaining_ticks -= 1;
            false
        } else {
            self.remaining_ticks = self.time_slice_ticks;
            true
        }
    }
}
