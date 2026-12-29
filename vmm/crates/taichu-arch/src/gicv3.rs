// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARM GICv3 Hardware Driver (`GICD`, `GICR`, `ICC_*`, and `ICH_*` virtualization registers).
//!
//! All `aarch64` system register instructions and MMIO volatile accesses compile cleanly on
//! `x86_64` hosts so bitfield encoders/decoders and `ListRegister` structures can be unit-tested.

use core::ptr::{read_volatile, write_volatile};

use crate::types::{IrqId, PhysAddr};

/// GICv3 Distributor (`GICD`) register offsets.
pub mod gicd {
    /// Distributor Control Register (`GICD_CTLR`).
    pub const CTLR: usize = 0x0000;
    /// Interrupt Controller Type Register (`GICD_TYPER`).
    pub const TYPER: usize = 0x0004;
    /// Distributor Implementer Identification Register (`GICD_IIDR`).
    pub const IIDR: usize = 0x0008;
    /// Interrupt Group Registers (`GICD_IGROUPR<n>`).
    pub const IGROUPR: usize = 0x0080;
    /// Interrupt Set-Enable Registers (`GICD_ISENABLER<n>`).
    pub const ISENABLER: usize = 0x0100;
    /// Interrupt Clear-Enable Registers (`GICD_ICENABLER<n>`).
    pub const ICENABLER: usize = 0x0180;
    /// Interrupt Set-Pending Registers (`GICD_ISPENDR<n>`).
    pub const ISPENDR: usize = 0x0200;
    /// Interrupt Clear-Pending Registers (`GICD_ICPENDR<n>`).
    pub const ICPENDR: usize = 0x0280;
    /// Interrupt Set-Active Registers (`GICD_ISACTIVER<n>`).
    pub const ISACTIVER: usize = 0x0300;
    /// Interrupt Clear-Active Registers (`GICD_ICACTIVER<n>`).
    pub const ICACTIVER: usize = 0x0380;
    /// Interrupt Priority Registers (`GICD_IPRIORITYR<n>`).
    pub const IPRIORITYR: usize = 0x0400;
    /// Interrupt Processor Targets Registers (`GICD_ITARGETSR<n>`, legacy/non-ARE).
    pub const ITARGETSR: usize = 0x0800;
    /// Interrupt Configuration Registers (`GICD_ICFGR<n>`).
    pub const ICFGR: usize = 0x0C00;
    /// Interrupt Group Modifier Registers (`GICD_IGRPMODR<n>`).
    pub const IGRPMODR: usize = 0x0D00;
    /// Interrupt Routing Registers (`GICD_IROUTER<n>`, 64-bit, starting at INTID 32).
    pub const IROUTER: usize = 0x6000;
    /// Peripheral ID2 Register (`GICD_PIDR2`, bits `[7:4]` = ArchRev `0x3` for GICv3).
    pub const PIDR2: usize = 0xFFE8;
    /// ArchRev = 0x3 (GICv3) in `PIDR2`.
    pub const PIDR2_ARCH_REV_GICV3: u32 = 0x30;

    /// `GICD_CTLR`: Enable Group 0.
    pub const CTLR_ENABLE_GRP0: u32 = 1 << 0;
    /// `GICD_CTLR`: Enable Non-secure Group 1 (`EnableGrp1NS` / `EnableGrp1A`).
    pub const CTLR_ENABLE_GRP1_NS: u32 = 1 << 1;
    /// `GICD_CTLR`: Enable Secure Group 1.
    pub const CTLR_ENABLE_GRP1_S: u32 = 1 << 2;
    /// `GICD_CTLR`: Affinity Routing Enable, Non-secure (`ARE_NS`).
    pub const CTLR_ARE_NS: u32 = 1 << 5;
    /// `GICD_CTLR`: Register Write Pending (`RWP`).
    pub const CTLR_RWP: u32 = 1 << 31;

    /// `GICD_IROUTER`: Interrupt Routing Mode (`1` = 1-of-N, `0` = specific PE affinity).
    pub const IROUTER_IRM: u64 = 1 << 31;
}

/// GICv3 Redistributor (`GICR`) register offsets relative to a PE's Redistributor frame.
pub mod gicr {
    /// Offset of the SGI/PPI frame (`SGI_base`) from `RD_base`.
    pub const SGI_BASE: usize = 0x10000;
    /// Standard per-PE Redistributor stride in GICv3 (`128 KiB`).
    pub const STRIDE_V3: usize = 0x20000;
    /// Per-PE Redistributor stride in GICv4 (`256 KiB`).
    pub const STRIDE_V4: usize = 0x40000;

    /// Redistributor Control Register (`GICR_CTLR`).
    pub const CTLR: usize = 0x0000;
    /// Redistributor Implementer Identification Register (`GICR_IIDR`).
    pub const IIDR: usize = 0x0004;
    /// Register Write Pending in GICR_CTLR (GICD_CTLR uses bit 31 instead).
    pub const CTLR_RWP: u32 = 1 << 3;
    /// Redistributor Type Register (`GICR_TYPER`, 64-bit).
    pub const TYPER: usize = 0x0008;
    /// Redistributor Wake Register (`GICR_WAKER`).
    pub const WAKER: usize = 0x0014;
    /// Redistributor LPI Configuration Table Base (`GICR_PROPBASER`, 64-bit).
    pub const PROPBASER: usize = 0x0070;
    /// Redistributor LPI Pending Table Base (`GICR_PENDBASER`, 64-bit).
    pub const PENDBASER: usize = 0x0078;

    /// `GICR_WAKER`: ProcessorSleep bit.
    pub const WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
    /// `GICR_WAKER`: ChildrenAsleep bit.
    pub const WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
    /// `GICR_TYPER`: Last redistributor in series bit.
    pub const TYPER_LAST: u64 = 1 << 4;

    /// SGI/PPI Group Register 0 (`GICR_IGROUPR0`).
    pub const IGROUPR0: usize = SGI_BASE + 0x0080;
    /// SGI/PPI Set-Enable Register 0 (`GICR_ISENABLER0`).
    pub const ISENABLER0: usize = SGI_BASE + 0x0100;
    /// SGI/PPI Clear-Enable Register 0 (`GICR_ICENABLER0`).
    pub const ICENABLER0: usize = SGI_BASE + 0x0180;
    /// SGI/PPI Set-Pending Register 0 (`GICR_ISPENDR0`).
    pub const ISPENDR0: usize = SGI_BASE + 0x0200;
    /// SGI/PPI Clear-Pending Register 0 (`GICR_ICPENDR0`).
    pub const ICPENDR0: usize = SGI_BASE + 0x0280;
    /// SGI/PPI Set-Active Register 0 (`GICR_ISACTIVER0`).
    pub const ISACTIVER0: usize = SGI_BASE + 0x0300;
    /// SGI/PPI Clear-Active Register 0 (`GICR_ICACTIVER0`).
    pub const ICACTIVER0: usize = SGI_BASE + 0x0380;
    /// SGI/PPI Priority Registers (`GICR_IPRIORITYR0..7`).
    pub const IPRIORITYR0: usize = SGI_BASE + 0x0400;
    /// SGI/PPI Configuration Registers (`GICR_ICFGR0..1`).
    pub const ICFGR0: usize = SGI_BASE + 0x0C00;
    /// SGI/PPI Group Modifier Register 0 (`GICR_IGRPMODR0`).
    pub const IGRPMODR0: usize = SGI_BASE + 0x0D00;
    /// Peripheral ID2 Register (`GICR_PIDR2`, bits `[7:4]` = ArchRev `0x3` for GICv3).
    pub const PIDR2: usize = 0xFFE8;
    /// ArchRev = 0x3 (GICv3) in `PIDR2`.
    pub const PIDR2_ARCH_REV_GICV3: u32 = 0x30;
}

/// `ICC_SRE_EL2` bit definitions.
pub mod icc_sre_el2 {
    /// System Register Enable (`SRE`, bit 0).
    pub const SRE: u64 = 1 << 0;
    /// Disable FIQ bypass (`DFB`, bit 1).
    pub const DFB: u64 = 1 << 1;
    /// Disable IRQ bypass (`DIB`, bit 2).
    pub const DIB: u64 = 1 << 2;
    /// Enable lower-EL access to `ICC_SRE_EL1` (`Enable`, bit 3).
    pub const ENABLE: u64 = 1 << 3;
}

/// `ICC_CTLR_EL1` bit definitions.
pub mod icc_ctlr_el1 {
    /// End of Interrupt Mode (`EOImode`, bit 1): `1` separates priority drop (`EOIR`) from deactivate (`DIR`).
    pub const EOI_MODE: u64 = 1 << 1;
}

/// `ICH_HCR_EL2` (Interrupt Controller Hyp Control Register) bit definitions.
pub mod ich_hcr_el2 {
    /// Enable virtual CPU interface (`En`, bit 0).
    pub const EN: u64 = 1 << 0;
    /// Underflow Interrupt Enable (`UIE`, bit 1).
    pub const UIE: u64 = 1 << 1;
    /// List Register Entry Not Present Interrupt Enable (`LRENPIE`, bit 2).
    pub const LRENPIE: u64 = 1 << 2;
    /// No Pending Interrupt Enable (`NPIE`, bit 3).
    pub const NPIE: u64 = 1 << 3;
    /// `VGrp1EIE` (bit 6).
    pub const VGRP1_EIE: u64 = 1 << 6;
    /// `VGrp1DIE` (bit 7).
    pub const VGRP1_DIE: u64 = 1 << 7;
    /// `EOIcount` shift (bits `[31:27]`).
    pub const EOICOUNT_SHIFT: u32 = 27;
}

/// Interrupt trigger mode (level-sensitive vs edge-triggered).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerMode {
    /// Level-sensitive (`0b00` in `ICFGR`).
    Level,
    /// Rising-edge triggered (`0b10` in `ICFGR`).
    Edge,
}

/// State field (`[63:62]`) of an `ICH_LR<n>_EL2` List Register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum LrState {
    /// Entry is invalid / empty (`0b00`).
    Invalid = 0b00,
    /// Interrupt is pending (`0b01`).
    Pending = 0b01,
    /// Interrupt is active (`0b10`).
    Active = 0b10,
    /// Interrupt is both pending and active (`0b11`).
    PendingAndActive = 0b11,
}

impl LrState {
    /// Decodes the 2-bit `State` field.
    pub const fn from_bits(bits: u64) -> Self {
        match bits & 0b11 {
            0b01 => Self::Pending,
            0b10 => Self::Active,
            0b11 => Self::PendingAndActive,
            _ => Self::Invalid,
        }
    }
}

/// Decoded/encoded `ICH_LR<n>_EL2` List Register entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListRegister {
    /// Virtual INTID (`[31:0]`).
    pub vintid: IrqId,
    /// Optional physical INTID (`[41:32]`) when `hw == true`.
    pub pintid: Option<IrqId>,
    /// Interrupt priority (`0x00` highest .. `0xFF` lowest, `[55:48]`).
    pub priority: u8,
    /// `true` for Group 1 (normal guest IRQ), `false` for Group 0.
    pub group1: bool,
    /// Request EOI maintenance interrupt when `hw == false` (`EOI` bit 41).
    pub eoi_maintenance: bool,
    /// Current virtual interrupt state (`[63:62]`).
    pub state: LrState,
}

impl ListRegister {
    /// Empty invalid List Register (`0`).
    pub const EMPTY: Self = Self {
        vintid: IrqId(0),
        pintid: None,
        priority: 0,
        group1: true,
        eoi_maintenance: false,
        state: LrState::Invalid,
    };

    /// Encodes `self` into the 64-bit `ICH_LR<n>_EL2` register format.
    pub const fn encode(self) -> u64 {
        if matches!(self.state, LrState::Invalid) {
            return 0;
        }
        let mut raw = (self.vintid.as_u32() as u64)
            | (((self.priority as u64) & 0xFF) << 48)
            | ((self.state as u64) << 62);
        if self.group1 {
            raw |= 1 << 60;
        }
        if let Some(pintid) = self.pintid {
            raw |= 1 << 61; // HW = 1
            raw |= ((pintid.as_u32() as u64) & 0x3FF) << 32;
        } else if self.eoi_maintenance {
            raw |= 1 << 41; // EOI = 1 (software-only virtual IRQ maintenance)
        }
        raw
    }

    /// Decodes a raw 64-bit `ICH_LR<n>_EL2` value.
    pub const fn decode(raw: u64) -> Self {
        let state = LrState::from_bits(raw >> 62);
        let hw = (raw & (1 << 61)) != 0;
        let group1 = (raw & (1 << 60)) != 0;
        let priority = ((raw >> 48) & 0xFF) as u8;
        let pintid = if hw {
            Some(IrqId::new(((raw >> 32) & 0x3FF) as u32))
        } else {
            None
        };
        let eoi_maintenance = !hw && ((raw & (1 << 41)) != 0);
        let vintid = IrqId::new((raw & 0xFFFF_FFFF) as u32);
        Self {
            vintid,
            pintid,
            priority,
            group1,
            eoi_maintenance,
            state,
        }
    }
}

/// Decoded `ICC_SGI1R_EL1` write value trapped from a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sgi1rValue {
    /// Target List bitmap (bits `[15:0]`, PE `Aff0` offset `0..15`).
    pub target_list: u16,
    /// Affinity level 1 (`[23:16]`).
    pub aff1: u8,
    /// Virtual SGI INTID (`[27:24]`, `0..=15`).
    pub intid: IrqId,
    /// Affinity level 2 (`[39:32]`).
    pub aff2: u8,
    /// Interrupt Routing Mode (`IRM`, bit 40): `true` = broadcast to all except self.
    pub irm_broadcast: bool,
    /// Affinity level 3 (`[55:48]`).
    pub aff3: u8,
}

impl Sgi1rValue {
    /// Decodes an `ICC_SGI1R_EL1` 64-bit value.
    pub const fn decode(raw: u64) -> Self {
        Self {
            target_list: (raw & 0xFFFF) as u16,
            aff1: ((raw >> 16) & 0xFF) as u8,
            intid: IrqId(((raw >> 24) & 0xF) as u32),
            aff2: ((raw >> 32) & 0xFF) as u8,
            irm_broadcast: (raw & (1 << 40)) != 0,
            aff3: ((raw >> 48) & 0xFF) as u8,
        }
    }

    /// Encodes `self` into a 64-bit `ICC_SGI1R_EL1` value.
    pub const fn encode(self) -> u64 {
        (self.target_list as u64)
            | ((self.aff1 as u64) << 16)
            | (((self.intid.as_u32() as u64) & 0xF) << 24)
            | ((self.aff2 as u64) << 32)
            | (if self.irm_broadcast { 1 << 40 } else { 0 })
            | ((self.aff3 as u64) << 48)
    }
}

// ============================================================================
// ICC / ICH System Register Helpers
// ============================================================================

macro_rules! gic_sysreg_rw {
    ($read_fn:ident, $write_fn:ident, $reg:literal, $doc:expr) => {
        #[doc = concat!("Reads `", $doc, "`.")]
        #[inline]
        pub fn $read_fn() -> u64 {
            #[cfg(target_arch = "aarch64")]
            {
                let val: u64;
                // SAFETY: Reading GICv3 system register at EL2.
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
        #[doc = "Caller must ensure GICv3 SRE is enabled and executing at EL2."]
        #[inline]
        pub unsafe fn $write_fn(val: u64) {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: Caller guarantees EL2 with GICv3 system register access enabled.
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

gic_sysreg_rw!(
    read_icc_sre_el2,
    write_icc_sre_el2,
    "icc_sre_el2",
    "ICC_SRE_EL2"
);
gic_sysreg_rw!(
    read_icc_sre_el1,
    write_icc_sre_el1,
    "icc_sre_el1",
    "ICC_SRE_EL1"
);
gic_sysreg_rw!(
    read_icc_pmr_el1,
    write_icc_pmr_el1,
    "icc_pmr_el1",
    "ICC_PMR_EL1"
);
gic_sysreg_rw!(
    read_icc_bpr1_el1,
    write_icc_bpr1_el1,
    "icc_bpr1_el1",
    "ICC_BPR1_EL1"
);
gic_sysreg_rw!(
    read_icc_ctlr_el1,
    write_icc_ctlr_el1,
    "icc_ctlr_el1",
    "ICC_CTLR_EL1"
);
gic_sysreg_rw!(
    read_icc_igrpen1_el1,
    write_icc_igrpen1_el1,
    "icc_igrpen1_el1",
    "ICC_IGRPEN1_EL1"
);
gic_sysreg_rw!(
    read_ich_hcr_el2,
    write_ich_hcr_el2,
    "ich_hcr_el2",
    "ICH_HCR_EL2"
);
gic_sysreg_rw!(
    read_ich_vmcr_el2,
    write_ich_vmcr_el2,
    "ich_vmcr_el2",
    "ICH_VMCR_EL2"
);

/// Reads `ICH_VTR_EL2` (Virtualization Type Register).
#[inline]
pub fn read_ich_vtr_el2() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Read-only GICv3 virtualization type register at EL2.
        unsafe {
            core::arch::asm!("mrs {}, ich_vtr_el2", out(reg) val, options(nomem, nostack));
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Reads `ICH_EISR_EL2` (End of Interrupt Status Register).
#[inline]
pub fn read_ich_eisr_el2() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Read-only GICv3 maintenance status register at EL2.
        unsafe {
            core::arch::asm!("mrs {}, ich_eisr_el2", out(reg) val, options(nomem, nostack));
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Reads `ICH_ELRSR_EL2` (Empty List Register Status Register).
#[inline]
pub fn read_ich_elrsr_el2() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Read-only GICv3 empty LR bitmap at EL2.
        unsafe {
            core::arch::asm!("mrs {}, ich_elrsr_el2", out(reg) val, options(nomem, nostack));
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Reads `ICH_MISR_EL2` (Maintenance Interrupt Status Register).
#[inline]
pub fn read_ich_misr_el2() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Read-only GICv3 maintenance status register at EL2.
        unsafe {
            core::arch::asm!("mrs {}, ich_misr_el2", out(reg) val, options(nomem, nostack));
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Reads `ICC_IAR1_EL1` to acknowledge the highest-priority pending Group 1 interrupt.
#[inline]
pub fn read_icc_iar1_el1() -> IrqId {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Acknowledging physical interrupt via GICv3 CPU interface.
        unsafe {
            core::arch::asm!("mrs {}, icc_iar1_el1", out(reg) val, options(nomem, nostack));
        }
        IrqId::new((val & 0x00FF_FFFF) as u32)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        IrqId::SPURIOUS
    }
}

/// Writes `ICC_EOIR1_EL1` to signal End-of-Interrupt (priority drop).
///
/// # Safety
/// `irq` must be an active INTID previously acknowledged from `ICC_IAR1_EL1`.
#[inline]
pub unsafe fn write_icc_eoir1_el1(irq: IrqId) {
    #[cfg(target_arch = "aarch64")]
    {
        let val = irq.as_u32() as u64;
        // SAFETY: Caller passes valid acknowledged INTID.
        unsafe {
            core::arch::asm!("msr icc_eoir1_el1, {}", in(reg) val, options(nomem, nostack));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = irq;
    }
}

/// Writes `ICC_DIR_EL1` to deactivate a physical interrupt (when `EOImode == 1`).
///
/// # Safety
/// `irq` must be an active INTID whose priority was dropped via `ICC_EOIR1_EL1`.
#[inline]
pub unsafe fn write_icc_dir_el1(irq: IrqId) {
    #[cfg(target_arch = "aarch64")]
    {
        let val = irq.as_u32() as u64;
        // SAFETY: Caller passes valid INTID for deactivation.
        unsafe {
            core::arch::asm!("msr icc_dir_el1, {}", in(reg) val, options(nomem, nostack));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = irq;
    }
}

/// Writes `ICC_SGI1R_EL1` to send a physical Group 1 SGI.
///
/// # Safety
/// Caller must provide a valid `Sgi1rValue` for the physical cluster topology.
#[inline]
pub unsafe fn write_icc_sgi1r_el1(sgi: Sgi1rValue) {
    #[cfg(target_arch = "aarch64")]
    {
        let raw = sgi.encode();
        // SAFETY: Caller provides valid SGI routing configuration.
        unsafe {
            core::arch::asm!("msr icc_sgi1r_el1, {}", in(reg) raw, options(nomem, nostack));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = sgi;
    }
}

/// Returns the number of implemented `ICH_LR<n>_EL2` List Registers (`(ICH_VTR_EL2 & 0x1F) + 1`, capped at 16).
#[inline]
pub fn num_list_registers() -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        let count = ((read_ich_vtr_el2() & 0x1F) as usize) + 1;
        count.min(16)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        4
    }
}

/// Reads `ICH_LR<idx>_EL2` for `idx < 16`.
pub fn read_ich_lr(idx: usize) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: Reading implemented List Register at EL2.
        unsafe {
            match idx {
                0 => core::arch::asm!("mrs {}, ich_lr0_el2", out(reg) val, options(nomem, nostack)),
                1 => core::arch::asm!("mrs {}, ich_lr1_el2", out(reg) val, options(nomem, nostack)),
                2 => core::arch::asm!("mrs {}, ich_lr2_el2", out(reg) val, options(nomem, nostack)),
                3 => core::arch::asm!("mrs {}, ich_lr3_el2", out(reg) val, options(nomem, nostack)),
                4 => core::arch::asm!("mrs {}, ich_lr4_el2", out(reg) val, options(nomem, nostack)),
                5 => core::arch::asm!("mrs {}, ich_lr5_el2", out(reg) val, options(nomem, nostack)),
                6 => core::arch::asm!("mrs {}, ich_lr6_el2", out(reg) val, options(nomem, nostack)),
                7 => core::arch::asm!("mrs {}, ich_lr7_el2", out(reg) val, options(nomem, nostack)),
                8 => core::arch::asm!("mrs {}, ich_lr8_el2", out(reg) val, options(nomem, nostack)),
                9 => core::arch::asm!("mrs {}, ich_lr9_el2", out(reg) val, options(nomem, nostack)),
                10 => {
                    core::arch::asm!("mrs {}, ich_lr10_el2", out(reg) val, options(nomem, nostack))
                }
                11 => {
                    core::arch::asm!("mrs {}, ich_lr11_el2", out(reg) val, options(nomem, nostack))
                }
                12 => {
                    core::arch::asm!("mrs {}, ich_lr12_el2", out(reg) val, options(nomem, nostack))
                }
                13 => {
                    core::arch::asm!("mrs {}, ich_lr13_el2", out(reg) val, options(nomem, nostack))
                }
                14 => {
                    core::arch::asm!("mrs {}, ich_lr14_el2", out(reg) val, options(nomem, nostack))
                }
                15 => {
                    core::arch::asm!("mrs {}, ich_lr15_el2", out(reg) val, options(nomem, nostack))
                }
                _ => val = 0,
            }
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = idx;
        0
    }
}

/// Writes `ICH_LR<idx>_EL2` for `idx < 16`.
///
/// # Safety
/// `idx` must be less than [`num_list_registers()`] and `val` must be a valid LR encoding.
pub unsafe fn write_ich_lr(idx: usize, val: u64) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Caller guarantees `idx` is implemented and executing at EL2.
    unsafe {
        match idx {
            0 => core::arch::asm!("msr ich_lr0_el2, {}", in(reg) val, options(nomem, nostack)),
            1 => core::arch::asm!("msr ich_lr1_el2, {}", in(reg) val, options(nomem, nostack)),
            2 => core::arch::asm!("msr ich_lr2_el2, {}", in(reg) val, options(nomem, nostack)),
            3 => core::arch::asm!("msr ich_lr3_el2, {}", in(reg) val, options(nomem, nostack)),
            4 => core::arch::asm!("msr ich_lr4_el2, {}", in(reg) val, options(nomem, nostack)),
            5 => core::arch::asm!("msr ich_lr5_el2, {}", in(reg) val, options(nomem, nostack)),
            6 => core::arch::asm!("msr ich_lr6_el2, {}", in(reg) val, options(nomem, nostack)),
            7 => core::arch::asm!("msr ich_lr7_el2, {}", in(reg) val, options(nomem, nostack)),
            8 => core::arch::asm!("msr ich_lr8_el2, {}", in(reg) val, options(nomem, nostack)),
            9 => core::arch::asm!("msr ich_lr9_el2, {}", in(reg) val, options(nomem, nostack)),
            10 => core::arch::asm!("msr ich_lr10_el2, {}", in(reg) val, options(nomem, nostack)),
            11 => core::arch::asm!("msr ich_lr11_el2, {}", in(reg) val, options(nomem, nostack)),
            12 => core::arch::asm!("msr ich_lr12_el2, {}", in(reg) val, options(nomem, nostack)),
            13 => core::arch::asm!("msr ich_lr13_el2, {}", in(reg) val, options(nomem, nostack)),
            14 => core::arch::asm!("msr ich_lr14_el2, {}", in(reg) val, options(nomem, nostack)),
            15 => core::arch::asm!("msr ich_lr15_el2, {}", in(reg) val, options(nomem, nostack)),
            _ => {}
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (idx, val);
    }
}

/// Disable the virtual CPU interface and discard all saved interrupt state.
///
/// # Safety
/// Execute at EL2 with interrupts masked, on a CPU with no running guest.
/// Physical interrupt sources delegated to LRs must be quiesced separately.
pub unsafe fn reset_virtual_interface() {
    // SAFETY: The caller owns the virtual interface. PREbits encodes the number
    // of preemption bits minus one. With 5, 6 or 7 bits there are 1, 2 or 4
    // active-priority registers per group, respectively.
    unsafe {
        write_ich_hcr_el2(0);
        crate::sysreg::isb();
        for idx in 0..num_list_registers() {
            write_ich_lr(idx, 0);
        }
        #[cfg(target_arch = "aarch64")]
        {
            let prebits = (read_ich_vtr_el2() >> 26) & 7;
            core::arch::asm!(
                "msr ich_ap0r0_el2, xzr",
                "msr ich_ap1r0_el2, xzr",
                options(nostack)
            );
            if prebits >= 5 {
                core::arch::asm!(
                    "msr ich_ap0r1_el2, xzr",
                    "msr ich_ap1r1_el2, xzr",
                    options(nostack)
                );
            }
            if prebits >= 6 {
                core::arch::asm!(
                    "msr ich_ap0r2_el2, xzr",
                    "msr ich_ap1r2_el2, xzr",
                    "msr ich_ap0r3_el2, xzr",
                    "msr ich_ap1r3_el2, xzr",
                    options(nostack),
                );
            }
        }
        write_ich_vmcr_el2(0);
        crate::sysreg::isb();
    }
}

// ============================================================================
// GICv3 MMIO Hardware Driver
// ============================================================================

/// Hardware GICv3 Distributor and Redistributor MMIO driver.
#[derive(Debug, Clone, Copy)]
pub struct GicV3Driver {
    gicd_base: PhysAddr,
    gicr_base: PhysAddr,
    gicr_stride: usize,
}

impl GicV3Driver {
    /// Creates a new [`GicV3Driver`] with mapped MMIO base addresses.
    ///
    /// Standard GICv3 uses `gicr_stride = gicr::STRIDE_V3` (`0x20000`).
    pub const fn new(gicd_base: PhysAddr, gicr_base: PhysAddr, gicr_stride: usize) -> Self {
        Self {
            gicd_base,
            gicr_base,
            gicr_stride,
        }
    }

    #[inline]
    unsafe fn gicd_read32(&self, offset: usize) -> u32 {
        // SAFETY: Caller guarantees `gicd_base + offset` is valid mapped GICD MMIO.
        unsafe { read_volatile((self.gicd_base.as_u64() as usize + offset) as *const u32) }
    }

    #[inline]
    unsafe fn gicd_write32(&self, offset: usize, val: u32) {
        // SAFETY: Caller guarantees `gicd_base + offset` is valid mapped GICD MMIO.
        unsafe { write_volatile((self.gicd_base.as_u64() as usize + offset) as *mut u32, val) }
    }

    #[inline]
    unsafe fn gicd_write64(&self, offset: usize, val: u64) {
        // SAFETY: Caller guarantees `gicd_base + offset` is valid mapped GICD MMIO.
        unsafe { write_volatile((self.gicd_base.as_u64() as usize + offset) as *mut u64, val) }
    }

    #[inline]
    unsafe fn gicr_read32(&self, cpu_idx: usize, offset: usize) -> u32 {
        let addr = self.gicr_base.as_u64() as usize + cpu_idx * self.gicr_stride + offset;
        // SAFETY: Caller guarantees valid mapped GICR MMIO for `cpu_idx`.
        unsafe { read_volatile(addr as *const u32) }
    }

    #[inline]
    unsafe fn gicr_write32(&self, cpu_idx: usize, offset: usize, val: u32) {
        let addr = self.gicr_base.as_u64() as usize + cpu_idx * self.gicr_stride + offset;
        // SAFETY: Caller guarantees valid mapped GICR MMIO for `cpu_idx`.
        unsafe { write_volatile(addr as *mut u32, val) }
    }

    #[inline]
    unsafe fn gicr_wait_rwp(&self, cpu_idx: usize) {
        // SAFETY: The caller supplies a mapped redistributor for this CPU.
        while (unsafe { self.gicr_read32(cpu_idx, gicr::CTLR) } & gicr::CTLR_RWP) != 0 {
            core::hint::spin_loop();
        }
    }

    #[inline]
    unsafe fn gicd_wait_rwp(&self) {
        while (unsafe { self.gicd_read32(gicd::CTLR) } & gicd::CTLR_RWP) != 0 {
            core::hint::spin_loop();
        }
    }

    /// Returns the maximum supported standard INTID from `GICD_TYPER.ITLinesNumber`.
    ///
    /// # Safety
    /// `gicd_base` must be valid mapped GICD MMIO.
    pub unsafe fn max_intid(&self) -> u32 {
        let typer = unsafe { self.gicd_read32(gicd::TYPER) };
        let it_lines = typer & 0x1F;
        (32 * (it_lines + 1)).min(1020)
    }

    /// Initializes the GICv3 Distributor (`GICD`): disables all SPIs, routes them to Non-secure
    /// Group 1 with default priority `0xA0`, and enables `ARE_NS | EnableGrp1NS`.
    ///
    /// # Safety
    /// Must be called once on the primary CPU with `gicd_base` mapped as Device-nGnRnE.
    pub unsafe fn init_distributor(&self) {
        // SAFETY: Caller guarantees single-init on primary core with valid GICD MMIO.
        unsafe {
            self.gicd_write32(gicd::CTLR, 0);
            self.gicd_wait_rwp();

            let max_lines = self.max_intid();
            let reg_count = (max_lines / 32) as usize;
            for i in 1..reg_count {
                self.gicd_write32(gicd::IGROUPR + i * 4, u32::MAX);
                self.gicd_write32(gicd::IGRPMODR + i * 4, 0);
                self.gicd_write32(gicd::ICENABLER + i * 4, u32::MAX);
                self.gicd_write32(gicd::ICPENDR + i * 4, u32::MAX);
                self.gicd_write32(gicd::ICACTIVER + i * 4, u32::MAX);
            }
            let prio_regs = (max_lines / 4) as usize;
            for i in 8..prio_regs {
                self.gicd_write32(gicd::IPRIORITYR + i * 4, 0xA0A0_A0A0);
            }
            for intid in 32..max_lines as usize {
                self.gicd_write64(gicd::IROUTER + intid * 8, 0);
            }

            self.gicd_write32(
                gicd::CTLR,
                gicd::CTLR_ARE_NS | gicd::CTLR_ENABLE_GRP1_NS | gicd::CTLR_ENABLE_GRP0,
            );
            self.gicd_wait_rwp();
        }
    }

    /// Wakes and initializes the per-CPU GICv3 Redistributor (`GICR`) for `cpu_idx`.
    ///
    /// # Safety
    /// `gicr_base` for `cpu_idx` must be valid mapped GICR MMIO.
    pub unsafe fn init_redistributor(&self, cpu_idx: usize) {
        // SAFETY: Caller guarantees valid GICR MMIO for `cpu_idx`.
        unsafe {
            let mut waker = self.gicr_read32(cpu_idx, gicr::WAKER);
            waker &= !gicr::WAKER_PROCESSOR_SLEEP;
            self.gicr_write32(cpu_idx, gicr::WAKER, waker);
            while (self.gicr_read32(cpu_idx, gicr::WAKER) & gicr::WAKER_CHILDREN_ASLEEP) != 0 {
                core::hint::spin_loop();
            }

            // Configure SGIs & PPIs (0..31) as Non-secure Group 1, disabled, default priority 0xA0.
            self.gicr_write32(cpu_idx, gicr::IGROUPR0, u32::MAX);
            self.gicr_write32(cpu_idx, gicr::IGRPMODR0, 0);
            self.gicr_write32(cpu_idx, gicr::ICENABLER0, u32::MAX);
            self.gicr_write32(cpu_idx, gicr::ICPENDR0, u32::MAX);
            self.gicr_write32(cpu_idx, gicr::ICACTIVER0, u32::MAX);
            for i in 0..8 {
                self.gicr_write32(cpu_idx, gicr::IPRIORITYR0 + i * 4, 0xA0A0_A0A0);
            }
            self.gicr_wait_rwp(cpu_idx);
        }
    }

    /// Initializes the per-CPU GICv3 CPU Interface (`ICC_*` + `ICH_HCR_EL2`) for EL2 virtualization.
    ///
    /// # Safety
    /// Must be called on each physical CPU at EL2 after [`Self::init_redistributor`].
    pub unsafe fn init_cpu_interface(&self) {
        // SAFETY: Caller guarantees EL2 execution after redistributor wake.
        unsafe {
            write_icc_sre_el2(
                icc_sre_el2::SRE | icc_sre_el2::DFB | icc_sre_el2::DIB | icc_sre_el2::ENABLE,
            );
            crate::sysreg::isb();
            write_icc_sre_el1(1);
            reset_virtual_interface();
            write_icc_pmr_el1(0xFF);
            write_icc_bpr1_el1(0);
            // Enable EOImode=1 so hypervisor drops priority with ICC_EOIR1_EL1 and lets
            // hardware List Registers (HW=1) or explicit ICC_DIR_EL1 deactivate physical IRQs.
            write_icc_ctlr_el1(icc_ctlr_el1::EOI_MODE);
            write_icc_igrpen1_el1(1);
            crate::sysreg::isb();
        }
    }

    /// Enables an SGI/PPI (in `GICR`) or SPI (in `GICD`).
    ///
    /// # Safety
    /// MMIO bases must be valid and mapped.
    pub unsafe fn enable_irq(&self, cpu_idx: usize, irq: IrqId) {
        let id = irq.as_u32() as usize;
        // SAFETY: Caller guarantees valid GICD/GICR MMIO.
        unsafe {
            if irq.is_private() {
                self.gicr_write32(cpu_idx, gicr::ISENABLER0, 1 << id);
            } else if irq.is_spi() {
                self.gicd_write32(gicd::ISENABLER + (id / 32) * 4, 1 << (id % 32));
            }
        }
    }

    /// Disables an SGI/PPI (in `GICR`) or SPI (in `GICD`).
    ///
    /// # Safety
    /// MMIO bases must be valid and mapped.
    pub unsafe fn disable_irq(&self, cpu_idx: usize, irq: IrqId) {
        let id = irq.as_u32() as usize;
        // SAFETY: Caller guarantees valid GICD/GICR MMIO.
        unsafe {
            if irq.is_private() {
                self.gicr_write32(cpu_idx, gicr::ICENABLER0, 1 << id);
                self.gicr_wait_rwp(cpu_idx);
            } else if irq.is_spi() {
                self.gicd_write32(gicd::ICENABLER + (id / 32) * 4, 1 << (id % 32));
                self.gicd_wait_rwp();
            }
        }
    }

    /// Discard the pending and active state of one stopped PPI or SPI.
    /// Write-one-to-clear works even if a guest has already deactivated it.
    /// SGIs, including the EL2 wakeup interrupt, are never cleared here.
    ///
    /// # Safety
    /// The caller must own the mapped interrupt and quiesce its source and CPU.
    /// Any acknowledged physical priority must already have been dropped.
    pub unsafe fn clear_peripheral_irq(&self, cpu_idx: usize, irq: IrqId) {
        let id = irq.as_u32() as usize;
        let bit = 1 << (id % 32);
        // SAFETY: The caller guarantees exclusive access to this peripheral IRQ.
        unsafe {
            if irq.is_ppi() {
                self.gicr_write32(cpu_idx, gicr::ICPENDR0, bit);
                self.gicr_write32(cpu_idx, gicr::ICACTIVER0, bit);
            } else if irq.is_spi() {
                let offset = id / 32 * 4;
                self.gicd_write32(gicd::ICPENDR + offset, bit);
                self.gicd_write32(gicd::ICACTIVER + offset, bit);
            }
        }
        crate::sysreg::dsb_sy();
    }

    /// Sets the 64-bit affinity route (`GICD_IROUTER`) for an SPI (`irq >= 32`).
    ///
    /// # Safety
    /// `gicd_base` must be valid mapped MMIO.
    pub unsafe fn set_spi_route(&self, irq: IrqId, mpidr_affinity: u64) {
        if irq.is_spi() {
            let offset = gicd::IROUTER + (irq.as_u32() as usize) * 8;
            // SAFETY: Caller guarantees valid GICD MMIO.
            unsafe {
                self.gicd_write64(offset, mpidr_affinity);
            }
        }
    }

    /// Sets trigger mode (`Level` or `Edge`) for a PPI or SPI.
    ///
    /// # Safety
    /// MMIO bases must be valid and mapped.
    pub unsafe fn set_trigger_mode(&self, cpu_idx: usize, irq: IrqId, mode: TriggerMode) {
        let id = irq.as_u32() as usize;
        let reg_idx = id / 16;
        let shift = (id % 16) * 2 + 1;
        // SAFETY: Caller guarantees valid GICD/GICR MMIO.
        unsafe {
            if irq.is_ppi() {
                let mut val = self.gicr_read32(cpu_idx, gicr::ICFGR0 + reg_idx * 4);
                match mode {
                    TriggerMode::Edge => val |= 1 << shift,
                    TriggerMode::Level => val &= !(1 << shift),
                }
                self.gicr_write32(cpu_idx, gicr::ICFGR0 + reg_idx * 4, val);
            } else if irq.is_spi() {
                let mut val = self.gicd_read32(gicd::ICFGR + reg_idx * 4);
                match mode {
                    TriggerMode::Edge => val |= 1 << shift,
                    TriggerMode::Level => val &= !(1 << shift),
                }
                self.gicd_write32(gicd::ICFGR + reg_idx * 4, val);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_only_the_selected_peripheral_irq() {
        let mut dist = alloc::vec![0u32; 0x1000 / 4];
        let mut redist = alloc::vec![0u32; 2 * gicr::STRIDE_V3 / 4];
        let gic = GicV3Driver::new(
            PhysAddr::new(dist.as_mut_ptr() as u64),
            PhysAddr::new(redist.as_mut_ptr() as u64),
            gicr::STRIDE_V3,
        );
        // SAFETY: Both simulated register banks are owned by this test. There
        // are no live sources or virtual/physical interrupt consumers.
        unsafe {
            gic.clear_peripheral_irq(1, IrqId::new(27));
            gic.clear_peripheral_irq(1, IrqId::new(0));
            gic.clear_peripheral_irq(1, IrqId::new(374));
        }
        for offset in [gicr::ICPENDR0, gicr::ICACTIVER0] {
            assert_eq!(redist[offset / 4], 0);
            assert_eq!(redist[(gicr::STRIDE_V3 + offset) / 4], 1 << 27);
        }
        for offset in [gicd::ICPENDR, gicd::ICACTIVER] {
            assert_eq!(dist[offset / 4 + 374 / 32], 1 << (374 % 32));
        }
        assert_eq!(redist.iter().filter(|&&v| v != 0).count(), 2);
        assert_eq!(dist.iter().filter(|&&v| v != 0).count(), 2);
    }

    #[test]
    fn list_register_hw_and_sw_roundtrip() {
        let sw_lr = ListRegister {
            vintid: IrqId::new(27),
            pintid: None,
            priority: 0x80,
            group1: true,
            eoi_maintenance: true,
            state: LrState::Pending,
        };
        let encoded_sw = sw_lr.encode();
        assert_eq!(ListRegister::decode(encoded_sw), sw_lr);
        assert_eq!(encoded_sw & (1 << 61), 0);
        assert_ne!(encoded_sw & (1 << 41), 0);

        let hw_lr = ListRegister {
            vintid: IrqId::new(33),
            pintid: Some(IrqId::new(65)),
            priority: 0x40,
            group1: true,
            eoi_maintenance: false,
            state: LrState::PendingAndActive,
        };
        let encoded_hw = hw_lr.encode();
        assert_eq!(ListRegister::decode(encoded_hw), hw_lr);
        assert_ne!(encoded_hw & (1 << 61), 0);

        // Invalid LR always encodes to 0 regardless of other fields
        assert_eq!(ListRegister::EMPTY.encode(), 0);
        // HW=1 must suppress EOI maintenance bit even if eoi_maintenance was set
        let hw_with_eoi = ListRegister {
            eoi_maintenance: true,
            ..hw_lr
        };
        assert_eq!(hw_with_eoi.encode() & (1 << 41), 0);
    }

    #[test]
    fn sgi1r_encode_decode() {
        let sgi = Sgi1rValue {
            target_list: 0b0101,
            aff1: 1,
            intid: IrqId::new(3),
            aff2: 2,
            irm_broadcast: true,
            aff3: 3,
        };
        assert_eq!(Sgi1rValue::decode(sgi.encode()), sgi);
    }
}
