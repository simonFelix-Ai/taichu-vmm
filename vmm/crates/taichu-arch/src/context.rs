// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! EL2 exception vector trap frames, vCPU architectural context, and trap dispatch hooks.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sysreg::{cnthctl_el2, hcr_el2, spsr_el2, EsrEl2};
use crate::types::{GuestPhysAddr, VirtAddr};

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(include_str!("vector.S"));

/// Classification of the 16 ARMv8-A EL2 exception vector slots (`VBAR_EL2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum ExceptionSource {
    /// Current EL (EL2t, SP_EL0) Synchronous.
    CurrentElSp0Sync = 0,
    /// Current EL (EL2t, SP_EL0) IRQ.
    CurrentElSp0Irq = 1,
    /// Current EL (EL2t, SP_EL0) FIQ.
    CurrentElSp0Fiq = 2,
    /// Current EL (EL2t, SP_EL0) SError.
    CurrentElSp0SError = 3,

    /// Current EL (EL2h, SP_EL2) Synchronous.
    CurrentElSpxSync = 4,
    /// Current EL (EL2h, SP_EL2) IRQ.
    CurrentElSpxIrq = 5,
    /// Current EL (EL2h, SP_EL2) FIQ.
    CurrentElSpxFiq = 6,
    /// Current EL (EL2h, SP_EL2) SError.
    CurrentElSpxSError = 7,

    /// Lower EL (AArch64 EL1/EL0) Synchronous.
    LowerEl64Sync = 8,
    /// Lower EL (AArch64 EL1/EL0) IRQ.
    LowerEl64Irq = 9,
    /// Lower EL (AArch64 EL1/EL0) FIQ.
    LowerEl64Fiq = 10,
    /// Lower EL (AArch64 EL1/EL0) SError.
    LowerEl64SError = 11,

    /// Lower EL (AArch32 EL1/EL0) Synchronous.
    LowerEl32Sync = 12,
    /// Lower EL (AArch32 EL1/EL0) IRQ.
    LowerEl32Irq = 13,
    /// Lower EL (AArch32 EL1/EL0) FIQ.
    LowerEl32Fiq = 14,
    /// Lower EL (AArch32 EL1/EL0) SError.
    LowerEl32SError = 15,
}

impl ExceptionSource {
    /// Converts a raw vector index (`0..16`) into [`ExceptionSource`].
    pub const fn from_u64(raw: u64) -> Option<Self> {
        match raw {
            0 => Some(Self::CurrentElSp0Sync),
            1 => Some(Self::CurrentElSp0Irq),
            2 => Some(Self::CurrentElSp0Fiq),
            3 => Some(Self::CurrentElSp0SError),
            4 => Some(Self::CurrentElSpxSync),
            5 => Some(Self::CurrentElSpxIrq),
            6 => Some(Self::CurrentElSpxFiq),
            7 => Some(Self::CurrentElSpxSError),
            8 => Some(Self::LowerEl64Sync),
            9 => Some(Self::LowerEl64Irq),
            10 => Some(Self::LowerEl64Fiq),
            11 => Some(Self::LowerEl64SError),
            12 => Some(Self::LowerEl32Sync),
            13 => Some(Self::LowerEl32Irq),
            14 => Some(Self::LowerEl32Fiq),
            15 => Some(Self::LowerEl32SError),
            _ => None,
        }
    }

    /// Returns `true` if the trap originated from a guest (Lower EL).
    #[inline]
    pub const fn is_from_guest(self) -> bool {
        (self as u64) >= 8
    }
}

/// Complete EL2 trap frame saved/restored by `vector.S`.
///
/// Exact layout is verified against `vector.S` offsets (`304` bytes, 16-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct TrapFrame {
    /// General-purpose registers `x0..=x30` (`x30` is link register `LR`).
    pub x: [u64; 31],
    /// Saved `SP_EL0`.
    pub sp_el0: u64,
    /// Saved `SP_EL1`.
    pub sp_el1: u64,
    /// Exception Link Register (`ELR_EL2` — faulting or return PC).
    pub elr_el2: u64,
    /// Saved Program Status Register (`SPSR_EL2`).
    pub spsr_el2: u64,
    /// Exception Syndrome Register (`ESR_EL2`).
    pub esr_el2: u64,
    /// Fault Address Register (`FAR_EL2` — faulting VA).
    pub far_el2: u64,
    /// Hypervisor IPA Fault Address Register (`HPFAR_EL2` — bits `[47:12]` in `[39:4]`).
    pub hpfar_el2: u64,
}

impl Default for TrapFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl TrapFrame {
    /// Returns a zeroed [`TrapFrame`].
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp_el0: 0,
            sp_el1: 0,
            elr_el2: 0,
            spsr_el2: 0,
            esr_el2: 0,
            far_el2: 0,
            hpfar_el2: 0,
        }
    }

    /// Reads general-purpose register `reg` (`0..=30`; `31` reads `XZR` = `0`).
    #[inline]
    pub const fn read_gpr(&self, reg: u8) -> u64 {
        if (reg as usize) < 31 {
            self.x[reg as usize]
        } else {
            0
        }
    }

    /// Writes general-purpose register `reg` (`0..=30`; writes to `31` / `XZR` are ignored).
    #[inline]
    pub fn write_gpr(&mut self, reg: u8, val: u64) {
        if (reg as usize) < 31 {
            self.x[reg as usize] = val;
        }
    }

    /// Returns the decoded `ESR_EL2` syndrome.
    #[inline]
    pub const fn esr(&self) -> EsrEl2 {
        EsrEl2::new(self.esr_el2)
    }

    /// Advances `ELR_EL2` past the trapped instruction (`+4` or `+2` per `ESR_EL2.IL`).
    #[inline]
    pub fn advance_pc(&mut self) {
        self.elr_el2 = self.elr_el2.wrapping_add(self.esr().instr_len_bytes());
    }

    /// Reconstructs the full faulting Guest IPA from `HPFAR_EL2` and `FAR_EL2[11:0]`.
    #[inline]
    pub const fn faulting_ipa(&self) -> GuestPhysAddr {
        let ipa_page = (self.hpfar_el2 & 0x0000_0FFF_FFFF_FFF0) << 8;
        let page_off = self.far_el2 & 0xFFF;
        GuestPhysAddr::new(ipa_page | page_off)
    }
}

/// EL1 system registers saved and restored on vCPU context switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct El1SysRegs {
    /// `SCTLR_EL1`
    pub sctlr_el1: u64,
    /// `TTBR0_EL1`
    pub ttbr0_el1: u64,
    /// `TTBR1_EL1`
    pub ttbr1_el1: u64,
    /// `TCR_EL1`
    pub tcr_el1: u64,
    /// `MAIR_EL1`
    pub mair_el1: u64,
    /// `AMAIR_EL1`
    pub amair_el1: u64,
    /// `VBAR_EL1`
    pub vbar_el1: u64,
    /// `ELR_EL1`
    pub elr_el1: u64,
    /// `SPSR_EL1`
    pub spsr_el1: u64,
    /// `ESR_EL1`
    pub esr_el1: u64,
    /// `FAR_EL1`
    pub far_el1: u64,
    /// `CONTEXTIDR_EL1`
    pub contextidr_el1: u64,
    /// `TPIDR_EL0`
    pub tpidr_el0: u64,
    /// `TPIDRRO_EL0`
    pub tpidrro_el0: u64,
    /// `TPIDR_EL1`
    pub tpidr_el1: u64,
    /// `PAR_EL1`
    pub par_el1: u64,
    /// `CPACR_EL1`
    pub cpacr_el1: u64,
    /// `MDSCR_EL1`
    pub mdscr_el1: u64,
    /// `CNTKCTL_EL1`
    pub cntkctl_el1: u64,
    /// `CNTV_CTL_EL0`
    pub cntv_ctl_el0: u64,
    /// `CNTV_CVAL_EL0`
    pub cntv_cval_el0: u64,
    /// `CNTP_CTL_EL0`
    pub cntp_ctl_el0: u64,
    /// `CNTP_CVAL_EL0`
    pub cntp_cval_el0: u64,
}

impl El1SysRegs {
    /// Returns reset EL1 system register defaults (MMU off, FP/SIMD enabled in EL1/EL0).
    pub const fn reset_defaults() -> Self {
        Self {
            sctlr_el1: 0x30C5_0830, // RES1 bits for AArch64 EL1, MMU & caches off
            ttbr0_el1: 0,
            ttbr1_el1: 0,
            tcr_el1: 0,
            mair_el1: 0,
            amair_el1: 0,
            vbar_el1: 0,
            elr_el1: 0,
            spsr_el1: 0,
            esr_el1: 0,
            far_el1: 0,
            contextidr_el1: 0,
            tpidr_el0: 0,
            tpidrro_el0: 0,
            tpidr_el1: 0,
            par_el1: 0,
            cpacr_el1: 0b11 << 20, // FPEN = 0b11 (no FP/SIMD trap)
            mdscr_el1: 0,
            cntkctl_el1: 0,
            cntv_ctl_el0: 0,
            cntv_cval_el0: 0,
            cntp_ctl_el0: 0,
            cntp_cval_el0: 0,
        }
    }

    /// Saves the hardware EL1 system registers into `self` (no-op on non-aarch64 hosts).
    pub fn save_from_hw(&mut self) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Saving EL1 guest state while executing at EL2.
        unsafe {
            core::arch::asm!(
                "mrs {0}, sctlr_el1",
                "mrs {1}, ttbr0_el1",
                "mrs {2}, ttbr1_el1",
                "mrs {3}, tcr_el1",
                out(reg) self.sctlr_el1,
                out(reg) self.ttbr0_el1,
                out(reg) self.ttbr1_el1,
                out(reg) self.tcr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "mrs {0}, mair_el1",
                "mrs {1}, amair_el1",
                "mrs {2}, vbar_el1",
                "mrs {3}, elr_el1",
                out(reg) self.mair_el1,
                out(reg) self.amair_el1,
                out(reg) self.vbar_el1,
                out(reg) self.elr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "mrs {0}, spsr_el1",
                "mrs {1}, esr_el1",
                "mrs {2}, far_el1",
                "mrs {3}, contextidr_el1",
                out(reg) self.spsr_el1,
                out(reg) self.esr_el1,
                out(reg) self.far_el1,
                out(reg) self.contextidr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "mrs {0}, tpidr_el0",
                "mrs {1}, tpidrro_el0",
                "mrs {2}, tpidr_el1",
                "mrs {3}, par_el1",
                out(reg) self.tpidr_el0,
                out(reg) self.tpidrro_el0,
                out(reg) self.tpidr_el1,
                out(reg) self.par_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "mrs {0}, cpacr_el1",
                "mrs {1}, mdscr_el1",
                "mrs {2}, cntkctl_el1",
                "mrs {3}, cntv_ctl_el0",
                out(reg) self.cpacr_el1,
                out(reg) self.mdscr_el1,
                out(reg) self.cntkctl_el1,
                out(reg) self.cntv_ctl_el0,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "mrs {0}, cntv_cval_el0",
                "mrs {1}, cntp_ctl_el0",
                "mrs {2}, cntp_cval_el0",
                out(reg) self.cntv_cval_el0,
                out(reg) self.cntp_ctl_el0,
                out(reg) self.cntp_cval_el0,
                options(nomem, nostack),
            );
        }
    }

    /// Restores the hardware EL1 system registers from `self`.
    ///
    /// # Safety
    /// Must only be called from EL2 before entering the target vCPU.
    pub unsafe fn restore_to_hw(&self) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller guarantees EL2 execution context for restoring guest EL1 system state.
        unsafe {
            core::arch::asm!(
                "msr sctlr_el1, {0}",
                "msr ttbr0_el1, {1}",
                "msr ttbr1_el1, {2}",
                "msr tcr_el1, {3}",
                in(reg) self.sctlr_el1,
                in(reg) self.ttbr0_el1,
                in(reg) self.ttbr1_el1,
                in(reg) self.tcr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "msr mair_el1, {0}",
                "msr amair_el1, {1}",
                "msr vbar_el1, {2}",
                "msr elr_el1, {3}",
                in(reg) self.mair_el1,
                in(reg) self.amair_el1,
                in(reg) self.vbar_el1,
                in(reg) self.elr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "msr spsr_el1, {0}",
                "msr esr_el1, {1}",
                "msr far_el1, {2}",
                "msr contextidr_el1, {3}",
                in(reg) self.spsr_el1,
                in(reg) self.esr_el1,
                in(reg) self.far_el1,
                in(reg) self.contextidr_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "msr tpidr_el0, {0}",
                "msr tpidrro_el0, {1}",
                "msr tpidr_el1, {2}",
                "msr par_el1, {3}",
                in(reg) self.tpidr_el0,
                in(reg) self.tpidrro_el0,
                in(reg) self.tpidr_el1,
                in(reg) self.par_el1,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "msr cpacr_el1, {0}",
                "msr mdscr_el1, {1}",
                "msr cntkctl_el1, {2}",
                "msr cntv_ctl_el0, {3}",
                in(reg) self.cpacr_el1,
                in(reg) self.mdscr_el1,
                in(reg) self.cntkctl_el1,
                in(reg) self.cntv_ctl_el0,
                options(nomem, nostack),
            );
            core::arch::asm!(
                "msr cntv_cval_el0, {0}",
                "msr cntp_ctl_el0, {1}",
                "msr cntp_cval_el0, {2}",
                "isb",
                in(reg) self.cntv_cval_el0,
                in(reg) self.cntp_ctl_el0,
                in(reg) self.cntp_cval_el0,
                options(nomem, nostack),
            );
        }
    }
}

/// Complete architectural context for a guest vCPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct VcpuContext {
    /// General-purpose registers and EL2 trap return state.
    pub trap: TrapFrame,
    /// Guest EL1 system registers.
    pub el1: El1SysRegs,
    /// `HCR_EL2` configuration for this vCPU.
    pub hcr_el2: u64,
    /// `VTTBR_EL2` (VMID + Stage-2 root table PA).
    pub vttbr_el2: u64,
    /// `VMPIDR_EL2` (virtual MPIDR exposed to guest EL1).
    pub vmpidr_el2: u64,
    /// `CNTVOFF_EL2` (virtual timer offset for this VM/vCPU).
    pub cntvoff_el2: u64,
    /// `CNTHCTL_EL2` (EL1 physical counter/timer access policy).
    pub cnthctl_el2: u64,
}

impl Default for VcpuContext {
    fn default() -> Self {
        Self::new()
    }
}

impl VcpuContext {
    /// Creates a fresh zeroed [`VcpuContext`] configured for AArch64 EL1h execution.
    pub const fn new() -> Self {
        let mut trap = TrapFrame::new();
        trap.spsr_el2 = spsr_el2::GUEST_EL1H_MASKED;
        Self {
            trap,
            el1: El1SysRegs::reset_defaults(),
            hcr_el2: hcr_el2::GUEST_DEFAULT,
            vttbr_el2: 0,
            vmpidr_el2: 1 << 31,
            cntvoff_el2: 0,
            cnthctl_el2: cnthctl_el2::EL1PCTEN | cnthctl_el2::EL1PCEN,
        }
    }

    /// Initializes the vCPU entry point (`ELR_EL2`), initial argument `x0` (e.g., guest DTB IPA),
    /// and Stage-2 `VTTBR_EL2`.
    pub fn configure_boot(
        &mut self,
        entry_ipa: GuestPhysAddr,
        x0_arg: u64,
        vttbr_el2: u64,
        vmpidr_el2: u64,
    ) {
        self.trap = TrapFrame::new();
        self.trap.elr_el2 = entry_ipa.as_u64();
        self.trap.spsr_el2 = spsr_el2::GUEST_EL1H_MASKED;
        self.trap.x[0] = x0_arg;
        self.el1 = El1SysRegs::reset_defaults();
        self.vttbr_el2 = vttbr_el2;
        self.vmpidr_el2 = vmpidr_el2;
    }

    /// Loads this vCPU's EL2 virtualization and EL1 system registers onto the current physical core.
    ///
    /// # Safety
    /// Must be called from EL2 with interrupts masked before entering the vCPU via `eret`.
    /// The caller must program VTCR_EL2 for this root's walk and VMID width,
    /// and complete any required TLB maintenance and synchronization before entry.
    pub unsafe fn load_to_hw(&self) {
        // SAFETY: Caller guarantees EL2 context with interrupts masked.
        unsafe {
            crate::sysreg::write_hcr_el2(self.hcr_el2);
            crate::sysreg::write_vttbr_el2(self.vttbr_el2);
            crate::sysreg::write_vmpidr_el2(self.vmpidr_el2);
            crate::sysreg::write_cntvoff_el2(self.cntvoff_el2);
            crate::sysreg::write_cnthctl_el2(self.cnthctl_el2);
            self.el1.restore_to_hw();
        }
    }
}

/// Signature for the kernel-registered EL2 trap handler.
pub type TrapHandlerFn = fn(&mut TrapFrame, ExceptionSource);

static TRAP_HANDLER_ADDR: AtomicUsize = AtomicUsize::new(0);

/// Registers the hypervisor EL2 trap handler invoked from `vector.S`.
pub fn register_trap_handler(handler: TrapHandlerFn) {
    TRAP_HANDLER_ADDR.store(handler as usize, Ordering::Release);
}

/// Returns the virtual address of `_el2_vectors` (for setting `VBAR_EL2`).
pub fn vector_table_addr() -> VirtAddr {
    #[cfg(target_arch = "aarch64")]
    {
        extern "C" {
            static _el2_vectors: u8;
        }
        // SAFETY: Taking the address of a linker/assembly symbol without dereferencing it.
        let addr = unsafe { &_el2_vectors as *const u8 as u64 };
        VirtAddr::new(addr)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        VirtAddr::ZERO
    }
}

/// Installs `_el2_vectors` into `VBAR_EL2` and issues an `ISB`.
///
/// # Safety
/// Must be called at EL2 after the EL2 stack is configured.
pub unsafe fn install_vectors() {
    let addr = vector_table_addr().as_u64();
    // SAFETY: Caller guarantees EL2 execution context and valid stack.
    unsafe {
        crate::sysreg::write_vbar_el2(addr);
    }
    crate::sysreg::isb();
}

/// Restores `frame` and transitions directly to `ELR_EL2` via `eret` (does not return).
///
/// # Safety
/// `frame` must contain a valid `ELR_EL2`, `SPSR_EL2`, and Stage-2/Stage-1 mappings for the target EL.
#[cfg(target_arch = "aarch64")]
pub unsafe fn enter_trap_frame(frame: &TrapFrame) -> ! {
    extern "C" {
        fn el2_restore_and_eret(frame: *const TrapFrame) -> !;
    }
    // SAFETY: Caller guarantees valid TrapFrame and memory mappings.
    unsafe { el2_restore_and_eret(frame as *const TrapFrame) }
}

/// Entry point called by `vector.S` on any EL2 exception.
///
/// # Safety
/// Must only be called by the assembly trap prologue with a valid `TrapFrame` pointer.
#[no_mangle]
pub unsafe extern "C" fn taichu_el2_trap_dispatch(frame: *mut TrapFrame, vector_id: u64) {
    let addr = TRAP_HANDLER_ADDR.load(Ordering::Acquire);
    if addr != 0 {
        // SAFETY: `addr` was stored from a valid `TrapHandlerFn` via `register_trap_handler`,
        // and `frame` points to a valid aligned `TrapFrame` constructed by `vector.S`.
        let handler: TrapHandlerFn = unsafe { core::mem::transmute(addr) };
        let frame_ref = unsafe { &mut *frame };
        let source =
            ExceptionSource::from_u64(vector_id).unwrap_or(ExceptionSource::CurrentElSp0Sync);
        handler(frame_ref, source);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn trap_frame_layout_matches_vector_s() {
        assert_eq!(size_of::<TrapFrame>(), 304);
        assert_eq!(align_of::<TrapFrame>(), 16);
        assert_eq!(offset_of!(TrapFrame, x), 0x000);
        assert_eq!(offset_of!(TrapFrame, sp_el0), 0x0F8);
        assert_eq!(offset_of!(TrapFrame, sp_el1), 0x100);
        assert_eq!(offset_of!(TrapFrame, elr_el2), 0x108);
        assert_eq!(offset_of!(TrapFrame, spsr_el2), 0x110);
        assert_eq!(offset_of!(TrapFrame, esr_el2), 0x118);
        assert_eq!(offset_of!(TrapFrame, far_el2), 0x120);
        assert_eq!(offset_of!(TrapFrame, hpfar_el2), 0x128);
    }

    #[test]
    fn trap_frame_faulting_ipa_and_gpr_access() {
        let mut tf = TrapFrame::new();
        tf.write_gpr(5, 0xDEAD_BEEF);
        tf.write_gpr(31, 0x1234); // XZR ignored
        assert_eq!(tf.read_gpr(5), 0xDEAD_BEEF);
        assert_eq!(tf.read_gpr(31), 0);

        // HPFAR_EL2 holds IPA[51:12] in bits [43:4]; bit 63 (NS) and RES0 bits must be masked off
        tf.hpfar_el2 = (1u64 << 63) | 0x0000_0080_0010_u64; // IPA page = 0x8000_1000
        tf.far_el2 = 0xFFFF_0000_0000_0456; // page offset = 0x456
        assert_eq!(tf.faulting_ipa(), GuestPhysAddr::new(0x8000_1456));

        // 52-bit LPA IPA bit 48 (HPFAR bit 40)
        tf.hpfar_el2 = 0x0000_0100_0000_0010_u64;
        tf.far_el2 = 0x10;
        assert_eq!(tf.faulting_ipa(), GuestPhysAddr::new(0x0001_0000_0000_1010));

        tf.elr_el2 = 0x4000_0000;
        tf.esr_el2 = 1 << 25; // IL=1 -> 4 bytes
        tf.advance_pc();
        assert_eq!(tf.elr_el2, 0x4000_0004);

        tf.esr_el2 = 0; // IL=0 -> 2 bytes (AArch32 Thumb)
        tf.advance_pc();
        assert_eq!(tf.elr_el2, 0x4000_0006);

        assert_eq!(
            ExceptionSource::from_u64(8),
            Some(ExceptionSource::LowerEl64Sync)
        );
        assert!(ExceptionSource::LowerEl64Sync.is_from_guest());
        assert!(!ExceptionSource::CurrentElSpxSync.is_from_guest());
        assert_eq!(ExceptionSource::from_u64(16), None);
    }

    #[test]
    fn vcpu_context_boot_configuration() {
        let mut ctx = VcpuContext::new();
        ctx.configure_boot(
            GuestPhysAddr::new(0x8008_0000),
            0x8400_0000,
            0x0001_0000_4000_1000,
            crate::sysreg::encode_mpidr(0, 0, 0, 2),
        );
        assert_eq!(ctx.trap.elr_el2, 0x8008_0000);
        assert_eq!(ctx.trap.x[0], 0x8400_0000);
        assert_eq!(ctx.trap.spsr_el2, spsr_el2::GUEST_EL1H_MASKED);
    }
}
