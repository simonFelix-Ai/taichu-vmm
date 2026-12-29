// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Virtual PSCI (Power State Coordination Interface) 1.0 / 1.1 handler for guest HVC/SMC traps.
//!
//! Decodes guest PSCI calls per ARM DEN0022D and returns a structured [`PsciAction`] so
//! `taichu-core` can execute vCPU power-on/off, VM shutdown/reset, or immediate register return.

use crate::types::GuestPhysAddr;

/// Standard ARM PSCI & SMCCC function IDs.
pub mod func_id {
    /// `SMCCC_VERSION` (`0x8000_0000`).
    pub const SMCCC_VERSION: u32 = 0x8000_0000;
    /// `PSCI_VERSION` (`0x8400_0000`).
    pub const PSCI_VERSION: u32 = 0x8400_0000;
    /// `CPU_SUSPEND` (SMC32, `0x8400_0001`).
    pub const CPU_SUSPEND_32: u32 = 0x8400_0001;
    /// `CPU_SUSPEND` (SMC64, `0xC400_0001`).
    pub const CPU_SUSPEND_64: u32 = 0xC400_0001;
    /// `CPU_OFF` (`0x8400_0002`).
    pub const CPU_OFF: u32 = 0x8400_0002;
    /// `CPU_ON` (SMC32, `0x8400_0003`).
    pub const CPU_ON_32: u32 = 0x8400_0003;
    /// `CPU_ON` (SMC64, `0xC400_0003`).
    pub const CPU_ON_64: u32 = 0xC400_0003;
    /// `AFFINITY_INFO` (SMC32, `0x8400_0004`).
    pub const AFFINITY_INFO_32: u32 = 0x8400_0004;
    /// `AFFINITY_INFO` (SMC64, `0xC400_0004`).
    pub const AFFINITY_INFO_64: u32 = 0xC400_0004;
    /// `MIGRATE_INFO_TYPE` (`0x8400_0006`).
    pub const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
    /// `SYSTEM_OFF` (`0x8400_0008`).
    pub const SYSTEM_OFF: u32 = 0x8400_0008;
    /// `SYSTEM_RESET` (`0x8400_0009`).
    pub const SYSTEM_RESET: u32 = 0x8400_0009;
    /// `PSCI_FEATURES` (`0x8400_000A`).
    pub const PSCI_FEATURES: u32 = 0x8400_000A;
}

/// Virtual PSCI version advertised to guests (`1.1` = `0x0001_0001`).
pub const VPSCI_VERSION_1_1: i64 = 0x0001_0001;
/// SMCCC version advertised to guests (`1.1` = `0x0001_0001`).
pub const SMCCC_VERSION_1_1: i64 = 0x0001_0001;

/// Standard PSCI return codes (ARM DEN0022D Section 5.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum PsciStatus {
    /// Operation succeeded (`0`).
    Success = 0,
    /// Operation or feature not supported (`-1`).
    NotSupported = -1,
    /// Invalid parameters supplied (`-2`).
    InvalidParameters = -2,
    /// Operation denied (`-3`).
    Denied = -3,
    /// Target CPU is already on (`-4`).
    AlreadyOn = -4,
    /// Target CPU power-on already in progress (`-5`).
    OnPending = -5,
    /// Internal failure (`-6`).
    InternalFailure = -6,
    /// Trusted OS not present (`-7`).
    NotPresent = -7,
    /// CPU is disabled (`-8`).
    Disabled = -8,
    /// Invalid entry point address (`-9`).
    InvalidAddress = -9,
}

impl PsciStatus {
    /// Returns the `i64` SMCCC return value.
    #[inline]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }
}

/// Structured action returned by [`handle_psci_call`] for `taichu-core` to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsciAction {
    /// Return an immediate integer result in guest `x0`.
    Return(i64),
    /// Suspend the calling vCPU (`WFI`/idle until interrupt or wake).
    CpuSuspend {
        /// Platform power-state parameter (`x1`).
        power_state: u32,
        /// Optional wake entry point IPA (`x2`) if power-down state.
        entry_point: GuestPhysAddr,
        /// Context ID passed in `x0` on warm resume (`x3`).
        context_id: u64,
    },
    /// Power off the calling vCPU (returns `Denied` if it is the last online vCPU or transitions offline).
    CpuOff,
    /// Power on target vCPU identified by `target_mpidr` (`x1`) at `entry_point` (`x2`) with `x0 = context_id` (`x3`).
    CpuOn {
        /// Target MPIDR affinity (`Aff3..Aff0`).
        target_mpidr: u64,
        /// Guest entry point IPA.
        entry_point: GuestPhysAddr,
        /// Argument placed into target vCPU's `x0`.
        context_id: u64,
    },
    /// Query affinity state (`0` = ON, `1` = OFF, `2` = ON_PENDING) for `target_affinity`.
    AffinityInfo {
        /// Target MPIDR affinity (`x1`).
        target_affinity: u64,
        /// Lowest affinity level (`x2`).
        lowest_affinity_level: u32,
    },
    /// Guest requested VM power-off (`SYSTEM_OFF`).
    SystemOff,
    /// Guest requested VM warm/cold reset (`SYSTEM_RESET`).
    SystemReset,
    /// Function ID in `x0` is not a PSCI/SMCCC-version call (forward to other HVC/SMC handlers).
    NotPsci,
}

/// Handles a trapped guest PSCI `HVC`/`SMC` call (`x0 = func_id, x1 = arg0, x2 = arg1, x3 = arg2`)
/// and produces a [`PsciAction`].
pub const fn handle_psci_call(func_id: u32, arg0: u64, arg1: u64, arg2: u64) -> PsciAction {
    match func_id {
        func_id::SMCCC_VERSION => PsciAction::Return(SMCCC_VERSION_1_1),
        func_id::PSCI_VERSION => PsciAction::Return(VPSCI_VERSION_1_1),
        func_id::CPU_SUSPEND_32 | func_id::CPU_SUSPEND_64 => {
            let is_32 = func_id == func_id::CPU_SUSPEND_32;
            let power_state = arg0 as u32;
            let entry = if is_32 { arg1 & 0xFFFF_FFFF } else { arg1 };
            let ctx = if is_32 { arg2 & 0xFFFF_FFFF } else { arg2 };
            // DEN0022D: StateType bit 16 = 1 indicates powerdown where entry_point must be aligned.
            if (power_state & (1 << 16)) != 0 {
                let align_mask = if is_32 { 0x1 } else { 0x3 };
                if (entry & align_mask) != 0 {
                    return PsciAction::Return(PsciStatus::InvalidAddress.as_i64());
                }
            }
            PsciAction::CpuSuspend {
                power_state,
                entry_point: GuestPhysAddr::new(entry),
                context_id: ctx,
            }
        }
        func_id::CPU_OFF => PsciAction::CpuOff,
        func_id::CPU_ON_32 | func_id::CPU_ON_64 => {
            let is_32 = func_id == func_id::CPU_ON_32;
            let target_mpidr = if is_32 { arg0 & 0xFFFF_FFFF } else { arg0 };
            let valid_mpidr_mask = if is_32 {
                0x0000_0000_00FF_FFFF
            } else {
                0x0000_00FF_00FF_FFFF
            };
            if (target_mpidr & !valid_mpidr_mask) != 0 {
                return PsciAction::Return(PsciStatus::InvalidParameters.as_i64());
            }
            let entry = if is_32 { arg1 & 0xFFFF_FFFF } else { arg1 };
            let align_mask = if is_32 { 0x1 } else { 0x3 };
            if (entry & align_mask) != 0 {
                return PsciAction::Return(PsciStatus::InvalidAddress.as_i64());
            }
            let ctx = if is_32 { arg2 & 0xFFFF_FFFF } else { arg2 };
            PsciAction::CpuOn {
                target_mpidr,
                entry_point: GuestPhysAddr::new(entry),
                context_id: ctx,
            }
        }
        func_id::AFFINITY_INFO_32 | func_id::AFFINITY_INFO_64 => {
            let is_32 = func_id == func_id::AFFINITY_INFO_32;
            let target_affinity = if is_32 { arg0 & 0xFFFF_FFFF } else { arg0 };
            let valid_mpidr_mask = if is_32 {
                0x0000_0000_00FF_FFFF
            } else {
                0x0000_00FF_00FF_FFFF
            };
            let lowest_affinity_level = arg1 as u32;
            if (target_affinity & !valid_mpidr_mask) != 0 || lowest_affinity_level > 3 {
                return PsciAction::Return(PsciStatus::InvalidParameters.as_i64());
            }
            PsciAction::AffinityInfo {
                target_affinity,
                lowest_affinity_level,
            }
        }
        func_id::MIGRATE_INFO_TYPE => PsciAction::Return(2), // Trusted OS not present / MP-capable
        func_id::SYSTEM_OFF => PsciAction::SystemOff,
        func_id::SYSTEM_RESET => PsciAction::SystemReset,
        func_id::PSCI_FEATURES => PsciAction::Return(psci_features(arg0 as u32)),
        other if is_psci_func_id(other) => PsciAction::Return(PsciStatus::NotSupported.as_i64()),
        _ => PsciAction::NotPsci,
    }
}

/// Returns the `PSCI_FEATURES` bitmap (`0` = supported, `-1` = `NOT_SUPPORTED`) for `queried_func`.
pub const fn psci_features(queried_func: u32) -> i64 {
    match queried_func {
        func_id::SMCCC_VERSION
        | func_id::PSCI_VERSION
        | func_id::CPU_SUSPEND_32
        | func_id::CPU_SUSPEND_64
        | func_id::CPU_OFF
        | func_id::CPU_ON_32
        | func_id::CPU_ON_64
        | func_id::AFFINITY_INFO_32
        | func_id::AFFINITY_INFO_64
        | func_id::MIGRATE_INFO_TYPE
        | func_id::SYSTEM_OFF
        | func_id::SYSTEM_RESET
        | func_id::PSCI_FEATURES => 0,
        _ => PsciStatus::NotSupported.as_i64(),
    }
}

/// Checks whether `func_id` falls in the PSCI standard range (`0x8400_0000..=0x8400_001F` or `0xC400_0000..=0xC400_001F`).
#[inline]
pub const fn is_psci_func_id(func_id: u32) -> bool {
    (func_id >= 0x8400_0000 && func_id <= 0x8400_001F)
        || (func_id >= 0xC400_0000 && func_id <= 0xC400_001F)
        || func_id == func_id::SMCCC_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psci_dispatch_and_features() {
        assert_eq!(
            handle_psci_call(func_id::PSCI_VERSION, 0, 0, 0),
            PsciAction::Return(0x0001_0001)
        );
        assert_eq!(
            handle_psci_call(func_id::SMCCC_VERSION, 0, 0, 0),
            PsciAction::Return(0x0001_0001)
        );
        assert_eq!(
            handle_psci_call(func_id::MIGRATE_INFO_TYPE, 0, 0, 0),
            PsciAction::Return(2)
        );
        assert_eq!(
            handle_psci_call(func_id::CPU_OFF, 0, 0, 0),
            PsciAction::CpuOff
        );
        assert_eq!(
            handle_psci_call(func_id::SYSTEM_OFF, 0, 0, 0),
            PsciAction::SystemOff
        );
        assert_eq!(
            handle_psci_call(func_id::SYSTEM_RESET, 0, 0, 0),
            PsciAction::SystemReset
        );

        assert_eq!(
            handle_psci_call(func_id::CPU_ON_64, 0x1, 0x8008_0000, 0xCAFE),
            PsciAction::CpuOn {
                target_mpidr: 0x1,
                entry_point: GuestPhysAddr::new(0x8008_0000),
                context_id: 0xCAFE,
            }
        );

        assert_eq!(
            handle_psci_call(func_id::PSCI_FEATURES, func_id::CPU_ON_64 as u64, 0, 0),
            PsciAction::Return(0)
        );
        assert_eq!(
            handle_psci_call(func_id::PSCI_FEATURES, 0x8400_0099, 0, 0),
            PsciAction::Return(-1)
        );
        assert_eq!(handle_psci_call(0x8600_0001, 0, 0, 0), PsciAction::NotPsci);
        assert!(is_psci_func_id(func_id::CPU_ON_64));
        assert!(!is_psci_func_id(0x8600_0001));

        // Unimplemented PSCI IDs inside the PSCI range return NotSupported (-1), not NotPsci
        assert_eq!(
            handle_psci_call(0x8400_0005, 0, 0, 0),
            PsciAction::Return(PsciStatus::NotSupported.as_i64())
        );

        // CPU_ON_64 rejects misaligned entry point and reserved MPIDR bits
        assert_eq!(
            handle_psci_call(func_id::CPU_ON_64, 0x1, 0x8008_0002, 0),
            PsciAction::Return(PsciStatus::InvalidAddress.as_i64())
        );
        assert_eq!(
            handle_psci_call(func_id::CPU_ON_64, 1u64 << 31, 0x8008_0000, 0),
            PsciAction::Return(PsciStatus::InvalidParameters.as_i64())
        );

        // AFFINITY_INFO rejects lowest_affinity_level > 3
        assert_eq!(
            handle_psci_call(func_id::AFFINITY_INFO_64, 0x1, 4, 0),
            PsciAction::Return(PsciStatus::InvalidParameters.as_i64())
        );
        assert_eq!(
            handle_psci_call(func_id::AFFINITY_INFO_64, 0x1, 0, 0),
            PsciAction::AffinityInfo {
                target_affinity: 0x1,
                lowest_affinity_level: 0,
            }
        );

        // CPU_SUSPEND powerdown rejects unaligned resume address; standby ignores entry_point
        assert_eq!(
            handle_psci_call(func_id::CPU_SUSPEND_64, 1 << 16, 0x8008_0001, 0),
            PsciAction::Return(PsciStatus::InvalidAddress.as_i64())
        );
        assert!(matches!(
            handle_psci_call(func_id::CPU_SUSPEND_64, 0, 0x1, 0),
            PsciAction::CpuSuspend { .. }
        ));
    }
}
