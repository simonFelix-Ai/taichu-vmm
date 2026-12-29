// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARMv8-A EL2 System Register helpers, bitfield constants, ESR_EL2 decoders, and TLB/barrier operations.
//!
//! All `aarch64` inline assembly is gated behind `#[cfg(target_arch = "aarch64")]` so pure-Rust
//! bitfield builders, syndrome decoders, and host tests run cleanly on `x86_64`.

use core::fmt;

/// `HCR_EL2` (Hypervisor Configuration Register) bit definitions.
pub mod hcr_el2 {
    /// Enable Stage-2 address translation for EL1&0.
    pub const VM: u64 = 1 << 0;
    /// Set/Way Invalidation Override.
    pub const SWIO: u64 = 1 << 1;
    /// Protected Table Walk.
    pub const PTW: u64 = 1 << 2;
    /// Physical FIQ Routing to EL2.
    pub const FMO: u64 = 1 << 3;
    /// Physical IRQ Routing to EL2.
    pub const IMO: u64 = 1 << 4;
    /// Physical SError Routing to EL2.
    pub const AMO: u64 = 1 << 5;
    /// Virtual FIQ interrupt.
    pub const VF: u64 = 1 << 6;
    /// Virtual IRQ interrupt.
    pub const VI: u64 = 1 << 7;
    /// Virtual SError interrupt.
    pub const VSE: u64 = 1 << 8;
    /// Force Broadcast (`FB`).
    pub const FB: u64 = 1 << 9;
    /// Barrier Shareability Upgrade: Inner Shareable (`0b01 << 10`).
    pub const BSU_INNER: u64 = 0b01 << 10;
    /// Barrier Shareability Upgrade: Outer Shareable (`0b10 << 10`).
    pub const BSU_OUTER: u64 = 0b10 << 10;
    /// Trap `WFI` instructions executed at EL0/EL1.
    pub const TWI: u64 = 1 << 13;
    /// Trap `WFE` instructions executed at EL0/EL1.
    pub const TWE: u64 = 1 << 14;
    /// Trap ID group 3 registers.
    pub const TID3: u64 = 1 << 18;
    /// Trap `SMC` instructions executed at EL1.
    pub const TSC: u64 = 1 << 19;
    /// Trap Auxiliary Control Registers.
    pub const TACR: u64 = 1 << 21;
    /// Trap Data/Unified cache maintenance instructions by Set/Way.
    pub const TSW: u64 = 1 << 22;
    /// Trap EL1 Virtual Memory control writes.
    pub const TVM: u64 = 1 << 26;
    /// Trap General Exceptions (`TGE` — host OS runs in EL2 when set).
    pub const TGE: u64 = 1 << 27;
    /// Hypervisor Call Disable (`HCD`).
    pub const HCD: u64 = 1 << 29;
    /// Trap EL1 Virtual Memory control reads.
    pub const TRVM: u64 = 1 << 30;
    /// Execution state control for EL1 (`1` = AArch64, `0` = AArch32).
    pub const RW: u64 = 1 << 31;
    /// Stage-2 Data Cacheability Disable (`CD`).
    pub const CD: u64 = 1 << 32;
    /// Stage-2 Instruction Cacheability Disable (`ID`).
    pub const ID: u64 = 1 << 33;
    /// EL2 Host Mode (`E2H`, VHE).
    pub const E2H: u64 = 1 << 34;
    /// Trap `TLBI` instructions.
    pub const TTLB: u64 = 1 << 38;
    /// Default Taichu guest `HCR_EL2`: AArch64 EL1, Stage-2 enabled, IRQ/FIQ/SError routed to EL2,
    /// SMC and WFI trapped, inner-shareable barrier upgrade.
    pub const GUEST_DEFAULT: u64 = RW | VM | IMO | FMO | AMO | TSC | SWIO | BSU_INNER;
}

/// `SCTLR_EL2` (System Control Register, EL2) bit definitions.
pub mod sctlr_el2 {
    /// EL2 Stage-1 MMU Enable.
    pub const M: u64 = 1 << 0;
    /// Alignment check enable.
    pub const A: u64 = 1 << 1;
    /// Data and unified cache enable.
    pub const C: u64 = 1 << 2;
    /// Stack Alignment check enable.
    pub const SA: u64 = 1 << 3;
    /// Instruction cache enable.
    pub const I: u64 = 1 << 12;
    /// Write permission implies XN (`WXN`).
    pub const WXN: u64 = 1 << 19;
    /// Reserved1 bits required by ARMv8-A for non-VHE `SCTLR_EL2` (bits 4, 5, 11, 16, 18, 22, 23, 28, 29).
    pub const RES1: u64 = (1 << 4)
        | (1 << 5)
        | (1 << 11)
        | (1 << 16)
        | (1 << 18)
        | (1 << 22)
        | (1 << 23)
        | (1 << 28)
        | (1 << 29);

    /// Standard EL2 runtime value with Stage-1 MMU, D-cache, I-cache, and SA enabled.
    pub const ENABLED_MMU_CACHES: u64 = RES1 | M | C | I | SA;
}

/// `MAIR_EL2` (Memory Attribute Indirection Register, EL2) constants.
///
/// Attribute slots used consistently by [`crate::mmu::Stage1Attr`]:
/// - Index 0 (`0x00`): Device-nGnRnE
/// - Index 1 (`0x04`): Device-nGnRE
/// - Index 2 (`0x44`): Normal Non-Cacheable
/// - Index 3 (`0xBB`): Normal Write-Through
/// - Index 4 (`0xFF`): Normal Write-Back Read/Write-Allocate
pub mod mair_el2 {
    /// Device-nGnRnE encoding.
    pub const ATTR_DEVICE_NGNRNE: u64 = 0x00;
    /// Device-nGnRE encoding.
    pub const ATTR_DEVICE_NGNRE: u64 = 0x04;
    /// Normal Non-Cacheable encoding.
    pub const ATTR_NORMAL_NC: u64 = 0x44;
    /// Normal Outer/Inner Write-Through encoding.
    pub const ATTR_NORMAL_WT: u64 = 0xBB;
    /// Normal Outer/Inner Write-Back Read/Write-Allocate encoding.
    pub const ATTR_NORMAL_WB_WA: u64 = 0xFF;

    /// MAIR slot index for Device-nGnRnE.
    pub const IDX_DEVICE_NGNRNE: u64 = 0;
    /// MAIR slot index for Device-nGnRE.
    pub const IDX_DEVICE_NGNRE: u64 = 1;
    /// MAIR slot index for Normal Non-Cacheable.
    pub const IDX_NORMAL_NC: u64 = 2;
    /// MAIR slot index for Normal Write-Through.
    pub const IDX_NORMAL_WT: u64 = 3;
    /// MAIR slot index for Normal Write-Back RW-Allocate.
    pub const IDX_NORMAL_WB_WA: u64 = 4;

    /// Default `MAIR_EL2` value matching the slot indices above.
    pub const DEFAULT: u64 = (ATTR_DEVICE_NGNRNE << (IDX_DEVICE_NGNRNE * 8))
        | (ATTR_DEVICE_NGNRE << (IDX_DEVICE_NGNRE * 8))
        | (ATTR_NORMAL_NC << (IDX_NORMAL_NC * 8))
        | (ATTR_NORMAL_WT << (IDX_NORMAL_WT * 8))
        | (ATTR_NORMAL_WB_WA << (IDX_NORMAL_WB_WA * 8));
}

/// Physical address size encoding (`PS` field in `TCR_EL2` / `VTCR_EL2` / `ID_AA64MMFR0_EL1.PARange`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum PhysicalAddressSize {
    /// 32-bit PA (4 GiB)
    Bits32 = 0b000,
    /// 36-bit PA (64 GiB)
    Bits36 = 0b001,
    /// 40-bit PA (1 TiB)
    Bits40 = 0b010,
    /// 42-bit PA (4 TiB)
    Bits42 = 0b011,
    /// 44-bit PA (16 TiB)
    Bits44 = 0b100,
    /// 48-bit PA (256 TiB)
    Bits48 = 0b101,
    /// 52-bit PA (4 PiB, ARMv8.2-LPA)
    Bits52 = 0b110,
}

impl PhysicalAddressSize {
    /// Decodes `PARange` bits (`[3:0]` of `ID_AA64MMFR0_EL1`).
    pub const fn from_parange(raw: u64) -> Self {
        match raw & 0xF {
            0b000 => Self::Bits32,
            0b001 => Self::Bits36,
            0b010 => Self::Bits40,
            0b011 => Self::Bits42,
            0b100 => Self::Bits44,
            0b101 => Self::Bits48,
            _ => Self::Bits52,
        }
    }

    /// Returns the number of physical address bits.
    pub const fn bits(self) -> u8 {
        match self {
            Self::Bits32 => 32,
            Self::Bits36 => 36,
            Self::Bits40 => 40,
            Self::Bits42 => 42,
            Self::Bits44 => 44,
            Self::Bits48 => 48,
            Self::Bits52 => 52,
        }
    }

    /// Maximum output width for the 4 KiB descriptor format used here (no LPA2).
    pub const fn without_lpa2(self) -> Self {
        match self {
            Self::Bits52 => Self::Bits48,
            other => other,
        }
    }
}

/// `TCR_EL2` (Translation Control Register, EL2) builder for 4 KiB granule.
pub mod tcr_el2 {
    use super::PhysicalAddressSize;

    /// Inner cacheability: Write-Back Read/Write-Allocate.
    pub const IRGN0_WB_WA: u64 = 0b01 << 8;
    /// Outer cacheability: Write-Back Read/Write-Allocate.
    pub const ORGN0_WB_WA: u64 = 0b01 << 10;
    /// Shareability: Inner Shareable.
    pub const SH0_IS: u64 = 0b11 << 12;
    /// Granule size: 4 KiB (`TG0 = 0b00`).
    pub const TG0_4K: u64 = 0b00 << 14;
    /// Required RES1 bits in non-VHE `TCR_EL2` (bits 23 and 31).
    pub const RES1: u64 = (1 << 23) | (1 << 31);

    /// Builds a `TCR_EL2` value for 4 KiB granule with `va_bits` (e.g. 39 or 48) and `ps`.
    #[inline]
    pub const fn build_4k(va_bits: u8, ps: PhysicalAddressSize) -> u64 {
        let t0sz = (64u64).saturating_sub(va_bits as u64) & 0x3F;
        RES1 | t0sz | IRGN0_WB_WA | ORGN0_WB_WA | SH0_IS | TG0_4K | ((ps as u64) << 16)
    }
}

/// `VTCR_EL2` (Virtualization Translation Control Register) builder for 4 KiB Stage-2.
pub mod vtcr_el2 {
    use super::PhysicalAddressSize;

    /// Inner cacheability: Write-Back Read/Write-Allocate.
    pub const IRGN0_WB_WA: u64 = 0b01 << 8;
    /// Outer cacheability: Write-Back Read/Write-Allocate.
    pub const ORGN0_WB_WA: u64 = 0b01 << 10;
    /// Shareability: Inner Shareable.
    pub const SH0_IS: u64 = 0b11 << 12;
    /// Granule size: 4 KiB (`TG0 = 0b00`).
    pub const TG0_4K: u64 = 0b00 << 14;
    /// Required RES1 bit (bit 31).
    pub const RES1: u64 = 1 << 31;
    /// Enable 16-bit VMID (`VS = 1`, bit 19).
    pub const VS_16BIT_VMID: u64 = 1 << 19;

    /// Builds a `VTCR_EL2` value for 4 KiB granule.
    ///
    /// - `ipa_bits = 39` uses 3-level walk starting at L1 (`SL0 = 1`, `T0SZ = 25`).
    /// - `ipa_bits = 48` uses 4-level walk starting at L0 (`SL0 = 2`, `T0SZ = 16`).
    #[inline]
    pub const fn build_4k(ipa_bits: u8, ps: PhysicalAddressSize, vmid_16bit: bool) -> u64 {
        let t0sz = (64u64).saturating_sub(ipa_bits as u64) & 0x3F;
        let sl0: u64 = if ipa_bits >= 44 { 0b10 } else { 0b01 };
        let vs = if vmid_16bit { VS_16BIT_VMID } else { 0 };
        RES1 | t0sz
            | (sl0 << 6)
            | IRGN0_WB_WA
            | ORGN0_WB_WA
            | SH0_IS
            | TG0_4K
            | ((ps as u64) << 16)
            | vs
    }
}

/// Encodes `VTTBR_EL2` from a 16-bit VMID and 4 KiB-aligned Stage-2 root table PA.
#[inline]
pub const fn encode_vttbr_el2(vmid: u16, root_table_pa: u64) -> u64 {
    ((vmid as u64) << 48) | (root_table_pa & 0x0000_FFFF_FFFF_F000)
}

/// Decodes `(vmid, root_table_pa)` from a `VTTBR_EL2` value.
#[inline]
pub const fn decode_vttbr_el2(vttbr: u64) -> (u16, u64) {
    let vmid = (vttbr >> 48) as u16;
    let pa = vttbr & 0x0000_FFFF_FFFF_F000;
    (vmid, pa)
}

/// `CNTHCTL_EL2` bit definitions (Counter-timer Hypervisor Control Register).
pub mod cnthctl_el2 {
    /// Do not trap EL0/EL1 reads of `CNTPCT_EL0` (`EL1PCTEN`).
    pub const EL1PCTEN: u64 = 1 << 0;
    /// Do not trap EL0/EL1 accesses to `CNTP_*_EL0` (`EL1PCEN`).
    pub const EL1PCEN: u64 = 1 << 1;
    /// Enable event stream from virtual counter (`EVNTEN`).
    pub const EVNTEN: u64 = 1 << 2;
}

/// `SPSR_EL2` bit definitions for returning to EL1h / EL2h.
pub mod spsr_el2 {
    /// Mode field: EL1h (`0b0101`).
    pub const M_EL1H: u64 = 0b0101;
    /// Mode field: EL1t (`0b0100`).
    pub const M_EL1T: u64 = 0b0100;
    /// Mode field: EL2h (`0b1001`).
    pub const M_EL2H: u64 = 0b1001;
    /// Mask FIQ (`F` bit 6).
    pub const F: u64 = 1 << 6;
    /// Mask IRQ (`I` bit 7).
    pub const I: u64 = 1 << 7;
    /// Mask SError (`A` bit 8).
    pub const A: u64 = 1 << 8;
    /// Mask Debug (`D` bit 9).
    pub const D: u64 = 1 << 9;
    /// All DAIF interrupts masked.
    pub const DAIF_MASK: u64 = D | A | I | F;
    /// Initial `SPSR_EL2` when entering a fresh AArch64 guest vCPU in EL1h with DAIF masked.
    pub const GUEST_EL1H_MASKED: u64 = DAIF_MASK | M_EL1H;
}

/// Decodes `MPIDR_EL1` affinity levels `(aff3, aff2, aff1, aff0)`.
#[inline]
pub const fn decode_mpidr(mpidr: u64) -> (u8, u8, u8, u8) {
    let aff0 = (mpidr & 0xFF) as u8;
    let aff1 = ((mpidr >> 8) & 0xFF) as u8;
    let aff2 = ((mpidr >> 16) & 0xFF) as u8;
    let aff3 = ((mpidr >> 32) & 0xFF) as u8;
    (aff3, aff2, aff1, aff0)
}

/// Encodes `(aff3, aff2, aff1, aff0)` into an `MPIDR_EL1` / `VMPIDR_EL2` affinity value (with RES1 bit 31).
#[inline]
pub const fn encode_mpidr(aff3: u8, aff2: u8, aff1: u8, aff0: u8) -> u64 {
    (1u64 << 31)
        | ((aff3 as u64) << 32)
        | ((aff2 as u64) << 16)
        | ((aff1 as u64) << 8)
        | (aff0 as u64)
}

/// Exception Class (`ESR_EL2.EC`, bits `[31:26]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExceptionClass {
    /// Unknown reason (`0x00`).
    Unknown = 0x00,
    /// Trapped `WFI` or `WFE` (`0x01`).
    WfiWfe = 0x01,
    /// Trapped `HVC` in AArch64 (`0x16`).
    Hvc64 = 0x16,
    /// Trapped `SMC` in AArch64 (`0x17`).
    Smc64 = 0x17,
    /// Trapped `MSR`/`MRS`/system instruction in AArch64 (`0x18`).
    SysReg = 0x18,
    /// Instruction Abort from a lower Exception Level (`0x20`).
    InstructionAbortLowerEl = 0x20,
    /// Instruction Abort taken without a change in Exception Level (`0x21`).
    InstructionAbortSameEl = 0x21,
    /// Data Abort from a lower Exception Level (`0x24`).
    DataAbortLowerEl = 0x24,
    /// Data Abort taken without a change in Exception Level (`0x25`).
    DataAbortSameEl = 0x25,
    /// Unrecognized EC value.
    Other(u8),
}

impl ExceptionClass {
    /// Decodes a 6-bit `EC` field.
    pub const fn from_u8(ec: u8) -> Self {
        match ec & 0x3F {
            0x00 => Self::Unknown,
            0x01 => Self::WfiWfe,
            0x16 => Self::Hvc64,
            0x17 => Self::Smc64,
            0x18 => Self::SysReg,
            0x20 => Self::InstructionAbortLowerEl,
            0x21 => Self::InstructionAbortSameEl,
            0x24 => Self::DataAbortLowerEl,
            0x25 => Self::DataAbortSameEl,
            other => Self::Other(other),
        }
    }
}

/// Decoded Data Abort `ISS` (when `EC == DataAbortLowerEl` or `DataAbortSameEl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataAbortIss {
    /// Instruction Syndrome Valid (`ISV`, bit 24).
    pub isv: bool,
    /// Syndrome Access Size (`SAS`, bits `[23:22]`): `1, 2, 4, or 8` bytes.
    pub access_bytes: u8,
    /// Syndrome Sign Extend (`SSE`, bit 21).
    pub sign_extend: bool,
    /// Syndrome Register Transfer (`SRT`, bits `[20:16]`, 0..=31).
    pub srt: u8,
    /// Sixty-Four bit register (`SF`, bit 15).
    pub is_64bit_reg: bool,
    /// Write not Read (`WnR`, bit 6): `true` = store, `false` = load.
    pub is_write: bool,
    /// Fault on Stage-2 translation of a Stage-1 page table walk (`S1PTW`, bit 7).
    pub s1ptw: bool,
    /// Data Fault Status Code (`DFSC`, bits `[5:0]`).
    pub dfsc: u8,
}

impl DataAbortIss {
    /// Decodes a 25-bit `ISS` field from `ESR_EL2`.
    pub const fn decode(iss: u32) -> Self {
        let sas = ((iss >> 22) & 0x3) as u8;
        let access_bytes = 1u8 << sas;
        Self {
            isv: (iss & (1 << 24)) != 0,
            access_bytes,
            sign_extend: (iss & (1 << 21)) != 0,
            srt: ((iss >> 16) & 0x1F) as u8,
            is_64bit_reg: (iss & (1 << 15)) != 0,
            is_write: (iss & (1 << 6)) != 0,
            s1ptw: (iss & (1 << 7)) != 0,
            dfsc: (iss & 0x3F) as u8,
        }
    }
}

/// Decoded `ESR_EL2` register.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct EsrEl2(pub u64);

impl EsrEl2 {
    /// Creates a new `EsrEl2` wrapper.
    #[inline]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw `u64` register value.
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Returns the Exception Class (`EC`, bits `[31:26]`).
    #[inline]
    pub const fn ec(self) -> ExceptionClass {
        ExceptionClass::from_u8(((self.0 >> 26) & 0x3F) as u8)
    }

    /// Returns the Instruction Length bit (`IL`, bit 25): `true` for 32-bit, `false` for 16-bit.
    #[inline]
    pub const fn il_32bit(self) -> bool {
        (self.0 & (1 << 25)) != 0
    }

    /// Returns the instruction byte length (`4` if `IL == 1`, else `2`).
    #[inline]
    pub const fn instr_len_bytes(self) -> u64 {
        if self.il_32bit() {
            4
        } else {
            2
        }
    }

    /// Returns the 25-bit Instruction Specific Syndrome (`ISS`, bits `[24:0]`).
    #[inline]
    pub const fn iss(self) -> u32 {
        (self.0 & 0x01FF_FFFF) as u32
    }

    /// Returns the 16-bit immediate from `HVC` or `SMC` `ISS` (`imm16`, bits `[15:0]`).
    #[inline]
    pub const fn imm16(self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    /// Decodes Data Abort fields if `EC` is a Data Abort; otherwise `None`.
    #[inline]
    pub const fn data_abort(self) -> Option<DataAbortIss> {
        match self.ec() {
            ExceptionClass::DataAbortLowerEl | ExceptionClass::DataAbortSameEl => {
                Some(DataAbortIss::decode(self.iss()))
            }
            _ => None,
        }
    }
}

impl fmt::Debug for EsrEl2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EsrEl2")
            .field("raw", &format_args!("{:#018x}", self.0))
            .field("ec", &self.ec())
            .field("il_32bit", &self.il_32bit())
            .field("iss", &format_args!("{:#09x}", self.iss()))
            .finish()
    }
}

// ============================================================================
// AArch64 System Register Read/Write & Barrier Helpers
// ============================================================================

/// Generates safe `read_<reg>()` and `write_<reg>(val)` functions for AArch64 system registers.
/// On non-aarch64 hosts, `read_*` returns `0` and `write_*` is a no-op so dependent host-testable
/// abstractions compile cleanly without target errors.
macro_rules! define_sysreg_rw {
    ($read_fn:ident, $write_fn:ident, $reg:literal, $doc:expr) => {
        #[doc = concat!("Reads `", $doc, "`.")]
        #[inline]
        pub fn $read_fn() -> u64 {
            #[cfg(target_arch = "aarch64")]
            {
                let val: u64;
                // SAFETY: Reading this architectural system register at EL2 has no memory side effects.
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
        #[doc = "Caller must ensure the new register value is valid for the current EL2 execution context."]
        #[inline]
        pub unsafe fn $write_fn(val: u64) {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: Caller guarantees architectural validity of writing this system register at EL2.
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

/// Generates a read-only AArch64 system register accessor.
macro_rules! define_sysreg_ro {
    ($read_fn:ident, $reg:literal, $doc:expr) => {
        #[doc = concat!("Reads `", $doc, "`.")]
        #[inline]
        pub fn $read_fn() -> u64 {
            #[cfg(target_arch = "aarch64")]
            {
                let val: u64;
                // SAFETY: Reading this architectural read-only system register has no side effects.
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
    };
}

define_sysreg_rw!(read_hcr_el2, write_hcr_el2, "hcr_el2", "HCR_EL2");
define_sysreg_rw!(read_vttbr_el2, write_vttbr_el2, "vttbr_el2", "VTTBR_EL2");
define_sysreg_rw!(read_vtcr_el2, write_vtcr_el2, "vtcr_el2", "VTCR_EL2");
define_sysreg_rw!(read_sctlr_el2, write_sctlr_el2, "sctlr_el2", "SCTLR_EL2");
define_sysreg_rw!(read_mair_el2, write_mair_el2, "mair_el2", "MAIR_EL2");
define_sysreg_rw!(read_tcr_el2, write_tcr_el2, "tcr_el2", "TCR_EL2");
define_sysreg_rw!(read_ttbr0_el2, write_ttbr0_el2, "ttbr0_el2", "TTBR0_EL2");
define_sysreg_rw!(read_vbar_el2, write_vbar_el2, "vbar_el2", "VBAR_EL2");
define_sysreg_rw!(read_elr_el2, write_elr_el2, "elr_el2", "ELR_EL2");
define_sysreg_rw!(read_spsr_el2, write_spsr_el2, "spsr_el2", "SPSR_EL2");
define_sysreg_rw!(read_tpidr_el2, write_tpidr_el2, "tpidr_el2", "TPIDR_EL2");
define_sysreg_rw!(
    read_cntvoff_el2,
    write_cntvoff_el2,
    "cntvoff_el2",
    "CNTVOFF_EL2"
);
define_sysreg_rw!(
    read_cnthctl_el2,
    write_cnthctl_el2,
    "cnthctl_el2",
    "CNTHCTL_EL2"
);
define_sysreg_rw!(
    read_vmpidr_el2,
    write_vmpidr_el2,
    "vmpidr_el2",
    "VMPIDR_EL2"
);
define_sysreg_rw!(read_vpidr_el2, write_vpidr_el2, "vpidr_el2", "VPIDR_EL2");

define_sysreg_ro!(read_mpidr_el1, "mpidr_el1", "MPIDR_EL1");
define_sysreg_ro!(read_current_el, "CurrentEL", "CurrentEL");
define_sysreg_ro!(read_esr_el2, "esr_el2", "ESR_EL2");
define_sysreg_ro!(read_far_el2, "far_el2", "FAR_EL2");
define_sysreg_ro!(read_hpfar_el2, "hpfar_el2", "HPFAR_EL2");
define_sysreg_ro!(
    read_id_aa64mmfr0_el1,
    "id_aa64mmfr0_el1",
    "ID_AA64MMFR0_EL1"
);
define_sysreg_ro!(
    read_id_aa64mmfr1_el1,
    "id_aa64mmfr1_el1",
    "ID_AA64MMFR1_EL1"
);

/// Returns the current Exception Level (`0..=3`, expecting `2` in hypervisor).
#[inline]
pub fn current_el() -> u8 {
    ((read_current_el() >> 2) & 0x3) as u8
}

/// Returns the physical address range (`PhysicalAddressSize`) supported by this CPU.
#[inline]
pub fn physical_address_size() -> PhysicalAddressSize {
    PhysicalAddressSize::from_parange(read_id_aa64mmfr0_el1())
}

/// Whether this CPU implements 16-bit VMIDs (ID_AA64MMFR1_EL1.VMIDBits).
#[inline]
pub fn supports_16bit_vmids() -> bool {
    (read_id_aa64mmfr1_el1() >> 4) & 0xf == 0b0010
}

/// Executes `DSB SY`.
#[inline]
pub fn dsb_sy() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Barrier instruction with no direct UB side effects.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack));
    }
}

/// Executes `DSB ISH`.
#[inline]
pub fn dsb_ish() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Barrier instruction with no direct UB side effects.
    unsafe {
        core::arch::asm!("dsb ish", options(nostack));
    }
}

/// Executes `ISB`.
#[inline]
pub fn isb() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Instruction synchronization barrier.
    unsafe {
        core::arch::asm!("isb", options(nostack));
    }
}

/// Encodes the operand for `TLBI VAE2IS, Xt` (`VA[55:12]` in bits `[43:0]`, clearing TTL/RES0).
#[inline(always)]
pub const fn encode_tlbi_vae2_operand(va: u64) -> u64 {
    (va >> 12) & 0x0000_0FFF_FFFF_FFFF
}

/// Encodes the operand for `TLBI IPAS2E1IS, Xt` (`IPA[47:12]` in bits `[35:0]`, clearing TTL/NS).
#[inline(always)]
pub const fn encode_tlbi_ipas2_operand(ipa: u64) -> u64 {
    (ipa >> 12) & 0x0000_000F_FFFF_FFFF
}

/// Returns `true` if `VTTBR_EL2` must be temporarily switched to `target_vmid` before issuing
/// VMID-scoped Stage-2 TLB invalidations (`tlbi ipas2e1is` / `tlbi vmalls12e1is`).
#[inline(always)]
pub const fn vttbr_needs_vmid_switch(current_vttbr: u64, target_vmid: u16) -> bool {
    decode_vttbr_el2(current_vttbr).0 != target_vmid
}

/// Invalidates all EL2 Stage-1 TLB entries on the current CPU (`tlbi alle2`).
#[inline]
pub fn tlbi_alle2() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: This changes only the executing CPU's EL2 translation cache.
    unsafe {
        core::arch::asm!(
            "dsb nshst",
            "tlbi alle2",
            "dsb nsh",
            "isb",
            options(nostack)
        );
    }
}

/// Invalidates all EL2 Stage-1 TLB entries across the Inner Shareable domain (`tlbi alle2is`).
#[inline]
pub fn tlbi_alle2is() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural TLB invalidation for EL2 Stage-1 followed by DSB ISH + ISB.
    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "tlbi alle2is",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

/// Invalidates a single 4 KiB EL2 Stage-1 TLB entry for `va` across Inner Shareable (`tlbi vae2is`).
#[inline]
pub fn tlbi_vae2is(va: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        let page = encode_tlbi_vae2_operand(va);
        // SAFETY: Architectural page-granular TLB invalidation for EL2 Stage-1.
        unsafe {
            core::arch::asm!(
                "dsb ishst",
                "tlbi vae2is, {}",
                "dsb ish",
                "isb",
                in(reg) page,
                options(nostack)
            );
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = va;
    }
}

/// Invalidates `pages` consecutive 4 KiB EL2 Stage-1 TLB entries starting at `start_va`
/// using a single `dsb ishst` / `dsb ish` / `isb` bracket.
#[inline]
pub fn tlbi_vae2is_range(start_va: u64, pages: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        if pages == 0 {
            return;
        }
        // SAFETY: Architectural range TLB invalidation for EL2 Stage-1.
        unsafe {
            core::arch::asm!("dsb ishst", options(nostack));
            let mut va = start_va;
            for _ in 0..pages {
                let page = encode_tlbi_vae2_operand(va);
                core::arch::asm!("tlbi vae2is, {}", in(reg) page, options(nostack));
                va = va.wrapping_add(4096);
            }
            core::arch::asm!("dsb ish", "isb", options(nostack));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (start_va, pages);
    }
}

/// Invalidates all Stage-1 & Stage-2 TLB entries for the current VMID in `VTTBR_EL2` (`tlbi vmalls12e1is`).
#[inline]
pub fn tlbi_vmalls12e1is() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural TLB invalidation for current VMID Stage-1+Stage-2 followed by DSB ISH + ISB.
    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "tlbi vmalls12e1is",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

/// Invalidates the current VMID's EL1 and Stage-2 translations on this CPU.
#[inline]
pub fn tlbi_vmalls12e1() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: The caller has selected the VMID in VTTBR_EL2.
    unsafe {
        core::arch::asm!(
            "dsb nshst",
            "tlbi vmalls12e1",
            "dsb nsh",
            "isb",
            options(nostack)
        );
    }
}

/// Invalidates a single 4 KiB Stage-2 IPA TLB entry for the current VMID (`tlbi ipas2e1is`).
#[inline]
pub fn tlbi_ipas2e1is(ipa: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        let page = encode_tlbi_ipas2_operand(ipa);
        // SAFETY: Architectural IPA-granular Stage-2 TLB invalidation for the active VMID.
        unsafe {
            core::arch::asm!(
                "dsb ishst",
                "tlbi ipas2e1is, {}",
                "dsb ish",
                "tlbi vmalle1is",
                "dsb ish",
                "isb",
                in(reg) page,
                options(nostack)
            );
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = ipa;
    }
}

/// Invalidates `pages` consecutive 4 KiB Stage-2 IPA TLB entries for the current VMID with a
/// single `tlbi vmalle1is` + barrier sequence.
#[inline]
pub fn tlbi_ipas2e1is_range(start_ipa: u64, pages: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        if pages == 0 {
            return;
        }
        // SAFETY: Architectural batched Stage-2 + Stage-1 TLB invalidation for the active VMID.
        unsafe {
            core::arch::asm!("dsb ishst", options(nostack));
            let mut ipa = start_ipa;
            for _ in 0..pages {
                let page = encode_tlbi_ipas2_operand(ipa);
                core::arch::asm!("tlbi ipas2e1is, {}", in(reg) page, options(nostack));
                ipa = ipa.wrapping_add(4096);
            }
            core::arch::asm!(
                "dsb ish",
                "tlbi vmalle1is",
                "dsb ish",
                "isb",
                options(nostack)
            );
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (start_ipa, pages);
    }
}

#[cfg(any(target_arch = "aarch64", test))]
const fn can_target_vmid(vtcr: u64, vmid: u16) -> bool {
    vmid <= u8::MAX as u16 || vtcr & vtcr_el2::VS_16BIT_VMID != 0
}

#[inline]
fn with_vmid_vttbr<F: FnOnce()>(vmid: u16, op: F) {
    #[cfg(target_arch = "aarch64")]
    {
        if !can_target_vmid(read_vtcr_el2(), vmid) {
            // A 16-bit target cannot be selected under an 8-bit VTCR. Cover
            // both stages for all VMIDs without changing the current walk.
            // SAFETY: EL2 maintenance for the current security state.
            unsafe {
                core::arch::asm!(
                    "dsb ishst",
                    "tlbi alle1is",
                    "dsb ish",
                    "isb",
                    options(nostack)
                );
            }
            return;
        }
        let saved = read_vttbr_el2();
        if vttbr_needs_vmid_switch(saved, vmid) {
            let daif: u64;
            // SAFETY: Executing at EL2 (which uses TTBR0_EL2, not VTTBR_EL2); temporarily
            // mask exceptions so no interrupt can observe a temporary VMID and null root.
            unsafe {
                core::arch::asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif, options(nostack));
                write_vttbr_el2(encode_vttbr_el2(vmid, 0));
                isb();
            }
            op();
            // SAFETY: Restore the previous VTTBR before restoring exception masks.
            unsafe {
                write_vttbr_el2(saved);
                isb();
                core::arch::asm!("msr daif, {}", in(reg) daif, options(nostack));
            }
        } else {
            op();
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = vmid;
        op();
    }
}

/// Invalidates both stages for `vmid`, temporarily switching `VTTBR_EL2` when
/// necessary. All scoped operations fall back to all VMIDs if VTCR.VS is too narrow.
#[inline]
pub fn tlbi_stage2_vm_scoped(vmid: u16) {
    with_vmid_vttbr(vmid, tlbi_vmalls12e1is);
}

/// Invalidates a single 4 KiB Stage-2 IPA TLB entry scoped to `vmid`.
#[inline]
pub fn tlbi_stage2_ipa_scoped(vmid: u16, ipa: u64) {
    with_vmid_vttbr(vmid, || tlbi_ipas2e1is(ipa));
}

/// Invalidates `pages` consecutive 4 KiB Stage-2 IPA TLB entries scoped to `vmid`.
#[inline]
pub fn tlbi_stage2_range_scoped(vmid: u16, start_ipa: u64, pages: u64) {
    with_vmid_vttbr(vmid, || tlbi_ipas2e1is_range(start_ipa, pages));
}

/// Invalidates the entire instruction cache (`ic ialluis`).
#[inline]
pub fn ic_ialluis() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Broadcast instruction cache invalidation.
    unsafe {
        core::arch::asm!("ic ialluis", "dsb ish", "isb", options(nostack));
    }
}

/// Invalidates the local CPU's instruction cache to the Point of Unification.
#[inline]
pub fn ic_iallu() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural local cache maintenance with completion barriers.
    unsafe {
        core::arch::asm!("ic iallu", "dsb nsh", "isb", options(nostack));
    }
}

/// Cleans a cacheable range for a reader that may have its caches disabled.
///
/// # Safety
/// The whole range must be mapped as normal memory.
pub unsafe fn clean_data_to_poc(address: u64, size: usize) {
    #[cfg(target_arch = "aarch64")]
    if size != 0 {
        let ctr: u64;
        // SAFETY: The caller guarantees that the supplied range is mapped.
        unsafe {
            core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
            let line_size = 4 << ((ctr >> 16) & 0xf);
            let mut line = address & !(line_size - 1);
            let last = (address + size as u64 - 1) & !(line_size - 1);
            loop {
                core::arch::asm!("dc cvac, {}", in(reg) line, options(nostack));
                if line == last {
                    break;
                }
                line += line_size;
            }
        }
        dsb_sy();
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (address, size);
}

/// Publishes instructions written through a cacheable mapping before guest entry.
///
/// # Safety
/// The whole range must be mapped as normal memory and no CPU may execute the
/// changed instructions until this function returns.
pub unsafe fn sync_guest_code(address: u64, size: usize) {
    if size != 0 {
        // SAFETY: The caller guarantees the mapping and excludes guest instruction fetch.
        unsafe { clean_data_to_poc(address, size) };
        ic_ialluis();
    }
}

/// Executes `WFI` (Wait For Interrupt).
#[inline]
pub fn wfi() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Low-power wait instruction.
    unsafe {
        core::arch::asm!("wfi", options(nomem, nostack));
    }
}

/// Executes `WFE` (Wait For Event).
#[inline]
pub fn wfe() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Low-power event wait instruction.
    unsafe {
        core::arch::asm!("wfe", options(nomem, nostack));
    }
}

/// Executes `SEV` (Send Event).
#[inline]
pub fn sev() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Wake cores parked in WFE.
    unsafe {
        core::arch::asm!("sev", options(nomem, nostack));
    }
}

/// Masks all DAIF exceptions at EL2 (`msr daifset, #0xf`).
#[inline]
pub fn irq_disable() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Sets DAIF mask bits at EL2.
    unsafe {
        core::arch::asm!("msr daifset, #0xf", options(nomem, nostack));
    }
}

/// Unmasks IRQ and FIQ at EL2 (`msr daifclr, #0x3`).
#[inline]
pub fn irq_enable() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Clears IRQ/FIQ mask bits at EL2.
    unsafe {
        core::arch::asm!("msr daifclr, #0x3", options(nomem, nostack));
    }
}

/// Executes an `SMC #0` call to EL3 firmware (e.g., ATF PSCI).
///
/// # Safety
/// Caller must ensure `x0..x3` form a valid SMCCC call for the platform EL3 monitor.
#[inline]
pub unsafe fn smc_call(x0: u64, x1: u64, x2: u64, x3: u64) -> (u64, u64, u64, u64) {
    #[cfg(target_arch = "aarch64")]
    {
        let (r0, r1, r2, r3): (u64, u64, u64, u64);
        // SAFETY: Caller guarantees valid SMCCC arguments for EL3 monitor.
        unsafe {
            core::arch::asm!(
                "smc #0",
                inout("x0") x0 => r0,
                inout("x1") x1 => r1,
                inout("x2") x2 => r2,
                inout("x3") x3 => r3,
                options(nomem, nostack),
            );
        }
        (r0, r1, r2, r3)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (x0, x1, x2, x3);
        (u64::MAX, 0, 0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcr_and_vtcr_builders() {
        let tcr = tcr_el2::build_4k(39, PhysicalAddressSize::Bits40);
        assert_eq!(tcr & 0x3F, 25); // 64 - 39 = 25
        assert_eq!((tcr >> 16) & 0x7, PhysicalAddressSize::Bits40 as u64);

        let vtcr_39 = vtcr_el2::build_4k(39, PhysicalAddressSize::Bits40, true);
        assert_eq!(vtcr_39 & 0x3F, 25);
        assert_eq!((vtcr_39 >> 6) & 0x3, 0b01); // SL0 = 1 (L1 start)
        assert_ne!(vtcr_39 & vtcr_el2::VS_16BIT_VMID, 0);

        let vtcr_48 = vtcr_el2::build_4k(48, PhysicalAddressSize::Bits48, false);
        assert_eq!(vtcr_48 & 0x3F, 16);
        assert_eq!((vtcr_48 >> 6) & 0x3, 0b10); // SL0 = 2 (L0 start)
    }

    #[test]
    fn vttbr_and_mpidr_roundtrip() {
        let vttbr = encode_vttbr_el2(0x1234, 0x4000_2000);
        assert_eq!(decode_vttbr_el2(vttbr), (0x1234, 0x4000_2000));

        let mpidr = encode_mpidr(0, 1, 2, 3);
        assert_eq!(decode_mpidr(mpidr), (0, 1, 2, 3));
    }

    #[test]
    fn esr_el2_data_abort_decode() {
        // EC = 0x24 (DataAbortLowerEl), IL = 1 (bit 25), ISV = 1 (bit 24), SAS = 2 (4 bytes),
        // SRT = 5, WnR = 1 (write), DFSC = 0x07 (Translation fault level 3)
        let raw = (0x24u64 << 26) | (1 << 25) | (1 << 24) | (2 << 22) | (5 << 16) | (1 << 6) | 0x07;
        let esr = EsrEl2::new(raw);
        assert_eq!(esr.ec(), ExceptionClass::DataAbortLowerEl);
        assert_eq!(esr.instr_len_bytes(), 4);
        let dabt = esr.data_abort().unwrap();
        assert!(dabt.isv);
        assert_eq!(dabt.access_bytes, 4);
        assert_eq!(dabt.srt, 5);
        assert!(dabt.is_write);
        assert_eq!(dabt.dfsc, 0x07);
    }

    #[test]
    fn tlbi_operand_masking_and_vmid_scoping() {
        // High canonical VA bits [63:56] must not leak into ARMv8.4-TTL bits [47:44] or RES0 [63:48]
        let high_va = 0xFFFF_8000_4020_1ABC_u64;
        let vae2_op = encode_tlbi_vae2_operand(high_va);
        assert_eq!(vae2_op >> 44, 0);
        assert_eq!(vae2_op, (high_va >> 12) & 0x0000_0FFF_FFFF_FFFF);

        // Stage-2 IPA operand masks [35:0] (48-bit IPA >> 12), stripping NS bit 63 and TTL [47:44]
        let ipa_with_hi = 0x800F_0000_8000_3456_u64;
        let ipas2_op = encode_tlbi_ipas2_operand(ipa_with_hi);
        assert_eq!(ipas2_op >> 36, 0);
        assert_eq!(ipas2_op, 0x0000_0000_0008_0003);

        let vttbr_vm1 = encode_vttbr_el2(1, 0x4200_0000);
        assert!(!vttbr_needs_vmid_switch(vttbr_vm1, 1));
        assert!(vttbr_needs_vmid_switch(vttbr_vm1, 2));
        assert!(can_target_vmid(0, 255));
        assert!(!can_target_vmid(0, 256));
        assert!(can_target_vmid(vtcr_el2::VS_16BIT_VMID, u16::MAX));
    }
}
