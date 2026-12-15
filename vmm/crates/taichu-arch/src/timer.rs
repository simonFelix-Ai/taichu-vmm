// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARM Generic Timer driver (`CNTFRQ_EL0`, `CNTPCT_EL0`, `CNTHP_*_EL2`, `CNTV_*_EL0`, `CNTVOFF_EL2`).
//!
//! Provides both EL2 physical hypervisor timer primitives (for deterministic RT tick/preemption)
//! and virtual timer virtualization helpers (`CNTVOFF_EL2`, `VirtualTimerState`).

use crate::sysreg::{read_cntvoff_el2, write_cntvoff_el2};
use crate::types::IrqId;

/// Default PPI INTIDs for ARMv8 Generic Timers (`16 + PPI`).
pub mod timer_irq {
    use super::IrqId;

    /// Non-secure EL1 physical timer PPI (`16 + 14 = 30`).
    pub const EL1_PHYS: IrqId = IrqId(30);
    /// EL1 virtual timer PPI (`16 + 11 = 27`).
    pub const EL1_VIRT: IrqId = IrqId(27);
    /// Non-secure EL2 hypervisor physical timer PPI (`16 + 10 = 26`).
    pub const EL2_HYP_PHYS: IrqId = IrqId(26);
}

/// Timer control register (`CNT*_CTL_EL*`) bit definitions.
pub mod ctl {
    /// Timer Enable (`ENABLE`, bit 0).
    pub const ENABLE: u64 = 1 << 0;
    /// Interrupt Mask (`IMASK`, bit 1): `1` = masked, `0` = unmasked.
    pub const IMASK: u64 = 1 << 1;
    /// Interrupt Status (`ISTATUS`, bit 2, read-only): `1` = timer condition met.
    pub const ISTATUS: u64 = 1 << 2;
}

/// Reads `CNTFRQ_EL0` (counter frequency in Hz).
#[inline]
pub fn read_cntfrq_hz() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let freq: u64;
        // SAFETY: Reading CNTFRQ_EL0 has no memory side effects.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack));
        }
        freq
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        62_500_000
    }
}

/// Reads `CNTPCT_EL0` (physical system counter value).
#[inline]
pub fn read_cntpct() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let cnt: u64;
        // SAFETY: Reading CNTPCT_EL0 after ISB provides ordered physical counter value.
        unsafe {
            core::arch::asm!("isb", "mrs {}, cntpct_el0", out(reg) cnt, options(nomem, nostack));
        }
        cnt
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Reads `CNTVCT_EL0` (virtual counter = `CNTPCT_EL0 - CNTVOFF_EL2`).
#[inline]
pub fn read_cntvct() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let cnt: u64;
        // SAFETY: Reading CNTVCT_EL0 after ISB provides ordered virtual counter value.
        unsafe {
            core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) cnt, options(nomem, nostack));
        }
        cnt
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

macro_rules! timer_reg_rw {
    ($read_fn:ident, $write_fn:ident, $reg:literal, $doc:expr) => {
        #[doc = concat!("Reads `", $doc, "`.")]
        #[inline]
        pub fn $read_fn() -> u64 {
            #[cfg(target_arch = "aarch64")]
            {
                let val: u64;
                // SAFETY: Reading architectural timer register at EL2.
                unsafe {
                    core::arch::asm!(concat!("mrs {}, ", $reg), out(reg) val, options(nomem, nostack));
                }
                val
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                0
            }
        }

        #[doc = concat!("Writes `", $doc, "`.")]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Caller must execute at an exception level permitted to program this timer register."]
        #[inline]
        pub unsafe fn $write_fn(val: u64) {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: Caller guarantees EL2 execution context.
                unsafe {
                    core::arch::asm!(concat!("msr ", $reg, ", {}"), in(reg) val, options(nomem, nostack));
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                let _ = val;
            }
        }
    };
}

timer_reg_rw!(
    read_cnthp_ctl_el2,
    write_cnthp_ctl_el2,
    "cnthp_ctl_el2",
    "CNTHP_CTL_EL2"
);
timer_reg_rw!(
    read_cnthp_tval_el2,
    write_cnthp_tval_el2,
    "cnthp_tval_el2",
    "CNTHP_TVAL_EL2"
);
timer_reg_rw!(
    read_cnthp_cval_el2,
    write_cnthp_cval_el2,
    "cnthp_cval_el2",
    "CNTHP_CVAL_EL2"
);

timer_reg_rw!(
    read_cntv_ctl_el0,
    write_cntv_ctl_el0,
    "cntv_ctl_el0",
    "CNTV_CTL_EL0"
);
timer_reg_rw!(
    read_cntv_tval_el0,
    write_cntv_tval_el0,
    "cntv_tval_el0",
    "CNTV_TVAL_EL0"
);
timer_reg_rw!(
    read_cntv_cval_el0,
    write_cntv_cval_el0,
    "cntv_cval_el0",
    "CNTV_CVAL_EL0"
);

timer_reg_rw!(
    read_cntp_ctl_el0,
    write_cntp_ctl_el0,
    "cntp_ctl_el0",
    "CNTP_CTL_EL0"
);
timer_reg_rw!(
    read_cntp_tval_el0,
    write_cntp_tval_el0,
    "cntp_tval_el0",
    "CNTP_TVAL_EL0"
);
timer_reg_rw!(
    read_cntp_cval_el0,
    write_cntp_cval_el0,
    "cntp_cval_el0",
    "CNTP_CVAL_EL0"
);

/// Returns `true` when `ticks` exceeds the positive range of signed 32-bit `CNTHP_TVAL_EL2`
/// (`i32::MAX`) and must therefore be programmed via 64-bit `CNTHP_CVAL_EL2` instead.
#[inline]
pub const fn hyp_timer_uses_cval(ticks: u64) -> bool {
    ticks > i32::MAX as u64
}

/// Arms the EL2 physical hypervisor timer (`CNTHP_EL2`) to fire after `ticks` from now.
///
/// Uses `CNTHP_TVAL_EL2` when `ticks <= i32::MAX` and `CNTHP_CVAL_EL2` otherwise so values
/// with bit 31 set never sign-extend negative in `TVAL` and fire prematurely.
///
/// # Safety
/// Must be called from EL2.
pub unsafe fn arm_hyp_timer_ticks(ticks: u32) {
    // SAFETY: Caller guarantees EL2 context.
    unsafe {
        if hyp_timer_uses_cval(ticks as u64) {
            write_cnthp_cval_el2(read_cntpct().wrapping_add(ticks as u64));
        } else {
            write_cnthp_tval_el2(ticks as u64);
        }
        write_cnthp_ctl_el2(ctl::ENABLE);
    }
    crate::sysreg::isb();
}

/// Arms the EL2 physical hypervisor timer (`CNTHP_EL2`) for `duration_us` microseconds.
///
/// # Safety
/// Must be called from EL2 with non-zero `CNTFRQ_EL0`.
pub unsafe fn arm_hyp_timer_us(duration_us: u64) {
    let freq = read_cntfrq_hz();
    let ticks = us_to_ticks(duration_us, freq).max(1);
    // SAFETY: Caller guarantees EL2 context.
    unsafe {
        if hyp_timer_uses_cval(ticks) {
            write_cnthp_cval_el2(read_cntpct().wrapping_add(ticks));
        } else {
            write_cnthp_tval_el2(ticks);
        }
        write_cnthp_ctl_el2(ctl::ENABLE);
    }
    crate::sysreg::isb();
}

/// Disables and masks the EL2 physical hypervisor timer (`CNTHP_EL2`).
///
/// # Safety
/// Must be called from EL2.
pub unsafe fn disable_hyp_timer() {
    // SAFETY: Caller guarantees EL2 context.
    unsafe {
        write_cnthp_ctl_el2(ctl::IMASK);
    }
}

/// Sets the virtual timer offset `CNTVOFF_EL2` for the current vCPU.
///
/// # Safety
/// Must be called from EL2.
#[inline]
pub unsafe fn set_virtual_offset(offset: u64) {
    // SAFETY: Caller guarantees EL2 context.
    unsafe {
        write_cntvoff_el2(offset);
    }
    crate::sysreg::isb();
}

/// Reads the current `CNTVOFF_EL2` offset.
#[inline]
pub fn get_virtual_offset() -> u64 {
    read_cntvoff_el2()
}

/// Converts counter ticks to nanoseconds using overflow-safe `u128` arithmetic.
#[inline]
pub const fn ticks_to_ns(ticks: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    let ns = ((ticks as u128) * 1_000_000_000u128) / (freq_hz as u128);
    if ns > u64::MAX as u128 {
        u64::MAX
    } else {
        ns as u64
    }
}

/// Converts microseconds to counter ticks using overflow-safe `u128` arithmetic.
#[inline]
pub const fn us_to_ticks(duration_us: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    let ticks = ((duration_us as u128) * (freq_hz as u128)) / 1_000_000u128;
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}

/// Converts nanoseconds to counter ticks using overflow-safe `u128` arithmetic.
#[inline]
pub const fn ns_to_ticks(ns: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    let ticks = ((ns as u128) * (freq_hz as u128)) / 1_000_000_000u128;
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}

/// Pure-Rust virtual timer state tracked per-vCPU for scheduling & virtual IRQ injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtualTimerState {
    /// Guest `CNTVOFF_EL2` offset (`virtual_cnt = physical_cnt - cntvoff`).
    pub cntvoff: u64,
    /// Saved `CNTV_CTL_EL0`.
    pub cntv_ctl: u64,
    /// Saved `CNTV_CVAL_EL0` comparator value.
    pub cntv_cval: u64,
}

impl VirtualTimerState {
    /// Creates a new `VirtualTimerState` anchored at `boot_cntpct` so guest virtual time starts at `0`.
    pub const fn new_anchored(boot_cntpct: u64) -> Self {
        Self {
            cntvoff: boot_cntpct,
            cntv_ctl: 0,
            cntv_cval: 0,
        }
    }

    /// Computes the current guest virtual counter (`CNTVCT`) given physical counter `now_pct`.
    #[inline]
    pub const fn virtual_counter(&self, now_pct: u64) -> u64 {
        now_pct.wrapping_sub(self.cntvoff)
    }

    /// Returns `true` if the virtual timer is enabled, unmasked, and its deadline has expired.
    #[inline]
    pub const fn is_irq_pending(&self, now_pct: u64) -> bool {
        let enabled = (self.cntv_ctl & ctl::ENABLE) != 0;
        let masked = (self.cntv_ctl & ctl::IMASK) != 0;
        enabled && !masked && self.virtual_counter(now_pct) >= self.cntv_cval
    }

    /// Returns the remaining physical ticks until the virtual timer deadline (or `Some(0)` if expired),
    /// or `None` if disabled/masked.
    pub const fn remaining_ticks(&self, now_pct: u64) -> Option<u64> {
        let enabled = (self.cntv_ctl & ctl::ENABLE) != 0;
        let masked = (self.cntv_ctl & ctl::IMASK) != 0;
        if !enabled || masked {
            return None;
        }
        let vct = self.virtual_counter(now_pct);
        Some(self.cntv_cval.saturating_sub(vct))
    }

    /// Saves `CNTV_CTL_EL0` and `CNTV_CVAL_EL0` from hardware.
    pub fn save_from_hw(&mut self) {
        self.cntv_ctl = read_cntv_ctl_el0();
        self.cntv_cval = read_cntv_cval_el0();
    }

    /// Restores `CNTVOFF_EL2`, `CNTV_CTL_EL0`, and `CNTV_CVAL_EL0` to hardware.
    ///
    /// # Safety
    /// Must be called from EL2 before entering the owning vCPU.
    pub unsafe fn restore_to_hw(&self) {
        // SAFETY: Caller guarantees EL2 context.
        unsafe {
            write_cntvoff_el2(self.cntvoff);
            write_cntv_cval_el0(self.cntv_cval);
            write_cntv_ctl_el0(self.cntv_ctl);
        }
        crate::sysreg::isb();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_nanosecond_conversions() {
        let freq = 24_000_000; // 24 MHz (RK3588)
        assert_eq!(ns_to_ticks(1_000_000_000, freq), 24_000_000);
        assert_eq!(us_to_ticks(1_000_000, freq), 24_000_000);
        assert_eq!(ticks_to_ns(24_000, freq), 1_000_000); // 1 ms
        assert_eq!(ticks_to_ns(100, 0), 0);
        assert_eq!(ns_to_ticks(100, 0), 0);
        assert_eq!(us_to_ticks(100, 0), 0);

        // Overflow saturation and signed TVAL boundary check
        assert_eq!(ticks_to_ns(u64::MAX, 1), u64::MAX);
        assert_eq!(us_to_ticks(u64::MAX, 62_500_000), u64::MAX);
        assert!(!hyp_timer_uses_cval(i32::MAX as u64));
        assert!(hyp_timer_uses_cval((i32::MAX as u64) + 1));
        assert!(hyp_timer_uses_cval(us_to_ticks(60_000_000, 62_500_000)));
    }

    #[test]
    fn virtual_timer_deadline_and_offset() {
        let mut vt = VirtualTimerState::new_anchored(1_000_000);
        assert_eq!(vt.virtual_counter(1_000_500), 500);
        assert_eq!(vt.remaining_ticks(1_000_500), None);

        vt.cntv_ctl = ctl::ENABLE;
        vt.cntv_cval = 1_000;
        assert!(!vt.is_irq_pending(1_000_500));
        assert_eq!(vt.remaining_ticks(1_000_500), Some(500));
        assert!(vt.is_irq_pending(1_001_000));
        assert_eq!(vt.remaining_ticks(1_001_000), Some(0));

        vt.cntv_ctl |= ctl::IMASK;
        assert!(!vt.is_irq_pending(1_001_500));
    }
}
