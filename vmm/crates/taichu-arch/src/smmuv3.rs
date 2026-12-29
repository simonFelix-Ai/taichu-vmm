// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARM SMMUv3 Register Layout, Stream Table Entries (STE), Stage-1 Context Descriptors (CD),
//! and Command Queue abstractions for DMA isolation of passthrough devices.

use core::ptr::{read_volatile, write_volatile};

use crate::sysreg::PhysicalAddressSize;
use crate::types::{PhysAddr, VmId};

/// SMMUv3 MMIO register offsets.
pub mod reg {
    /// Identification Register 0 (`IDR0`).
    pub const IDR0: usize = 0x000;
    /// Identification Register 1 (`IDR1`).
    pub const IDR1: usize = 0x004;
    /// Identification Register 5 (`IDR5`).
    pub const IDR5: usize = 0x014;
    /// Control Register 0 (`CR0`).
    pub const CR0: usize = 0x020;
    /// Control Register 0 Acknowledge (`CR0ACK`).
    pub const CR0ACK: usize = 0x024;
    /// Control Register 1 (`CR1`).
    pub const CR1: usize = 0x028;
    /// Control Register 2 (`CR2`).
    pub const CR2: usize = 0x02C;
    /// Global Bypass Attribute (`GBPA`).
    pub const GBPA: usize = 0x044;
    /// Interrupt Control (`IRQ_CTRL`).
    pub const IRQ_CTRL: usize = 0x050;
    /// Global Error (`GERROR`).
    pub const GERROR: usize = 0x060;
    /// Global Error Acknowledge (`GERRORN`).
    pub const GERRORN: usize = 0x064;
    /// Stream Table Base Address (`STRTAB_BASE`, 64-bit).
    pub const STRTAB_BASE: usize = 0x080;
    /// Stream Table Base Configuration (`STRTAB_BASE_CFG`).
    pub const STRTAB_BASE_CFG: usize = 0x088;
    /// Command Queue Base (`CMDQ_BASE`, 64-bit).
    pub const CMDQ_BASE: usize = 0x090;
    /// Command Queue Producer Index (`CMDQ_PROD`).
    pub const CMDQ_PROD: usize = 0x098;
    /// Command Queue Consumer Index (`CMDQ_CONS`).
    pub const CMDQ_CONS: usize = 0x09C;
    /// Event Queue Base (`EVENTQ_BASE`, 64-bit).
    pub const EVENTQ_BASE: usize = 0x0A0;
    /// Event Queue Producer Index (`EVENTQ_PROD`).
    pub const EVENTQ_PROD: usize = 0x0A8;
    /// Event Queue Consumer Index (`EVENTQ_CONS`).
    pub const EVENTQ_CONS: usize = 0x0AC;

    /// `CR0`: SMMU Enable.
    pub const CR0_SMMUEN: u32 = 1 << 0;
    /// `CR0`: PRI Queue Enable.
    pub const CR0_PRIQEN: u32 = 1 << 1;
    /// `CR0`: Event Queue Enable.
    pub const CR0_EVTQEN: u32 = 1 << 2;
    /// `CR0`: Command Queue Enable.
    pub const CR0_CMDQEN: u32 = 1 << 3;

    /// `IDR0`: Stage-2 translation supported (`S2P`).
    pub const IDR0_S2P: u32 = 1 << 0;
    /// `IDR0`: Stage-1 translation supported (`S1P`).
    pub const IDR0_S1P: u32 = 1 << 1;
    /// `IDR0`: 16-bit VMID supported (`VMID16`).
    pub const IDR0_VMID16: u32 = 1 << 18;

    /// `GBPA`: Update bit (`bit 31`).
    pub const GBPA_UPDATE: u32 = 1 << 31;
    /// `GBPA`: Abort all incoming transactions when SMMU is disabled (`bit 20`).
    pub const GBPA_ABORT: u32 = 1 << 20;

    /// `STRTAB_BASE`: Read-Allocate hint (`RA`, bit 62).
    pub const STRTAB_BASE_RA: u64 = 1 << 62;
    /// `STRTAB_BASE_CFG`: Linear stream table format (`FMT = 0b00`).
    pub const STRTAB_CFG_FMT_LINEAR: u32 = 0b00 << 16;
    /// `STRTAB_BASE_CFG`: 2-level stream table format (`FMT = 0b01`).
    pub const STRTAB_CFG_FMT_2LVL: u32 = 0b01 << 16;
}

/// Stream Table Entry `Config` mode (`bits [3:1]` of DW0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SteConfig {
    /// Abort all transactions silently/with fault (`0b000`).
    Abort = 0b000,
    /// Bypass Stage-1 and Stage-2 (`0b100`).
    Bypass = 0b100,
    /// Stage-1 translate, Stage-2 bypass (`0b101`).
    Stage1Only = 0b101,
    /// Stage-1 bypass, Stage-2 translate (`0b110`, standard hypervisor DMA isolation).
    Stage2Only = 0b110,
    /// Nested Stage-1 + Stage-2 (`0b111`).
    Nested = 0b111,
}

/// Stage-2 translation parameters programmed into a [`StreamTableEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteStage2Config {
    /// VMID assigned to this device's VM (`S2VMID`).
    pub vmid: VmId,
    /// Stage-2 root table physical address (`S2TTB`).
    pub root_table_pa: PhysAddr,
    /// Guest IPA width (e.g., `39` or `48`).
    pub ipa_bits: u8,
    /// Physical address size (`S2PS`).
    pub pa_size: PhysicalAddressSize,
}

/// 64-byte SMMUv3 Stream Table Entry (STE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, align(64))]
pub struct StreamTableEntry {
    /// Eight 64-bit double-words (`DW0..DW7`).
    pub dw: [u64; 8],
}

impl Default for StreamTableEntry {
    fn default() -> Self {
        Self::abort()
    }
}

impl StreamTableEntry {
    /// Creates an invalid/aborting STE (`V = 1`, `Config = Abort`).
    pub const fn abort() -> Self {
        let mut dw = [0u64; 8];
        dw[0] = 1 | ((SteConfig::Abort as u64) << 1);
        Self { dw }
    }

    /// Creates a bypass STE (`V = 1`, `Config = Bypass`).
    pub const fn bypass() -> Self {
        let mut dw = [0u64; 8];
        dw[0] = 1 | ((SteConfig::Bypass as u64) << 1);
        Self { dw }
    }

    /// Creates a Stage-2-only STE isolating a passthrough DMA master to a VM's Stage-2 page table.
    pub const fn stage2(cfg: SteStage2Config) -> Self {
        let mut dw = [0u64; 8];
        // DW0: V=1 (bit 0), Config=0b110 (bits [3:1])
        dw[0] = 1 | ((SteConfig::Stage2Only as u64) << 1);
        // DW1: SHCFG=0b01 (use incoming, bits [13:12])
        dw[1] = 0b01 << 12;
        // DW2: S2VMID [15:0]
        dw[2] = cfg.vmid.as_u16() as u64;
        // DW2[37:32]: S2T0SZ = 64 - ipa_bits
        let s2t0sz = (64u64.saturating_sub(cfg.ipa_bits as u64)) & 0x3F;
        // DW2[39:38]: S2SL0 (1 = L1 for 39-bit, 2 = L0 for 48-bit)
        let s2sl0: u64 = if cfg.ipa_bits >= 44 { 0b10 } else { 0b01 };
        // DW2[41:40]: S2IR0 = 0b01 (WB-WA), DW2[43:42]: S2OR0 = 0b01 (WB-WA), DW2[45:44]: S2SH0 = 0b11 (IS)
        // DW2[47:46]: S2TG = 0b00 (4K), DW2[50:48]: S2PS, DW2[51]: S2AA64 = 1,
        // DW2[53]: S2AFFD = 1, DW2[54]: S2PTW = 1, DW2[56]: S2R = 1 (record faults in Event Queue)
        dw[2] |= (s2t0sz << 32)
            | (s2sl0 << 38)
            | (0b01 << 40)
            | (0b01 << 42)
            | (0b11 << 44)
            | ((cfg.pa_size as u64) << 48)
            | (1 << 51)
            | (1 << 53)
            | (1 << 54)
            | (1 << 56);
        // DW3: S2TTB [51:4] (4KB aligned root table PA)
        dw[3] = cfg.root_table_pa.as_u64() & 0x000F_FFFF_FFFF_F000;
        Self { dw }
    }

    /// Returns `true` if `Valid` bit 0 is set.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        (self.dw[0] & 1) != 0
    }

    /// Returns the `S2VMID` field (`DW2[15:0]`).
    #[inline]
    pub const fn s2_vmid(&self) -> VmId {
        VmId::new((self.dw[2] & 0xFFFF) as u16)
    }

    /// Returns the `S2TTB` Stage-2 root table address (`DW3`).
    #[inline]
    pub const fn s2_ttb(&self) -> PhysAddr {
        PhysAddr::new(self.dw[3] & 0x000F_FFFF_FFFF_F000)
    }
}

/// 64-byte SMMUv3 Stage-1 Context Descriptor (CD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(64))]
pub struct ContextDescriptor {
    /// Eight 64-bit double-words (`DW0..DW7`).
    pub dw: [u64; 8],
}

impl ContextDescriptor {
    /// Creates an AArch64 4 KiB-granule Stage-1 Context Descriptor.
    pub const fn new_stage1(
        va_bits: u8,
        pa_size: PhysicalAddressSize,
        ttbr0_pa: PhysAddr,
        asid: u16,
        mair: u64,
    ) -> Self {
        let mut dw = [0u64; 8];
        let t0sz = (64u64.saturating_sub(va_bits as u64)) & 0x3F;
        // DW0: T0SZ[5:0], TG0=0b00[7:6], IR0=0b01[9:8], OR0=0b01[11:10], SH0=0b11[13:12],
        // EPD1=1[15], IPS[18:16], AFFD=1[19], V=1[31], AA64=1[41], ASID[63:48]
        dw[0] = t0sz
            | (0b01 << 8)
            | (0b01 << 10)
            | (0b11 << 12)
            | (1 << 15)
            | ((pa_size as u64) << 16)
            | (1 << 19)
            | (1 << 31)
            | (1 << 41)
            | ((asid as u64) << 48);
        dw[1] = ttbr0_pa.as_u64() & 0x000F_FFFF_FFFF_F000;
        dw[3] = mair;
        Self { dw }
    }

    /// Returns `true` if the `V` (bit 31) is set.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        (self.dw[0] & (1 << 31)) != 0
    }
}

/// 16-byte SMMUv3 Command Queue entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C, align(16))]
pub struct SmmuCommand {
    /// Two 64-bit command words.
    pub dw: [u64; 2],
}

impl SmmuCommand {
    /// Opcode: `CMD_CFGI_STE` (`0x03`).
    pub const OP_CFGI_STE: u64 = 0x03;
    /// Opcode: `CMD_CFGI_ALL` (`0x04`).
    pub const OP_CFGI_ALL: u64 = 0x04;
    /// Opcode: `CMD_TLBI_S12_VMALL` (`0x28`).
    pub const OP_TLBI_S12_VMALL: u64 = 0x28;
    /// Opcode: `CMD_TLBI_NSNH_ALL` (`0x30`).
    pub const OP_TLBI_NSNH_ALL: u64 = 0x30;
    /// Opcode: `CMD_SYNC` (`0x46`).
    pub const OP_SYNC: u64 = 0x46;

    /// Builds `CMD_CFGI_STE` to invalidate a single Stream ID (`sid`) STE cache entry.
    pub const fn cfgi_ste(sid: u32, leaf: bool) -> Self {
        Self {
            dw: [
                Self::OP_CFGI_STE | ((sid as u64) << 32),
                if leaf { 1 } else { 0 },
            ],
        }
    }

    /// Builds `CMD_CFGI_ALL` to invalidate all cached STEs/CDs.
    pub const fn cfgi_all() -> Self {
        Self {
            dw: [Self::OP_CFGI_ALL, 31],
        }
    }

    /// Builds `CMD_TLBI_S12_VMALL` to invalidate all Stage-1 & Stage-2 TLB entries for `vmid`.
    pub const fn tlbi_s12_vmall(vmid: VmId) -> Self {
        Self {
            dw: [Self::OP_TLBI_S12_VMALL | ((vmid.as_u16() as u64) << 32), 0],
        }
    }

    /// Builds `CMD_SYNC` (completion barrier).
    pub const fn sync() -> Self {
        Self {
            dw: [Self::OP_SYNC, 0],
        }
    }
}

/// Architectural maximum `LOG2SIZE` for SMMUv3 Command/Event Queues (`2^19` entries).
pub const MAX_QUEUE_LOG2_SIZE: u32 = 19;

/// Returns `true` if `sid` is within a linear Stream Table configured for `2^log2_sids` entries.
#[inline]
pub const fn is_valid_sid(sid: u32, log2_sids: u32) -> bool {
    if log2_sids >= 32 {
        true
    } else {
        (sid as u64) < (1u64 << log2_sids)
    }
}

/// Writes `ste` into a linear Stream Table slice if `sid` is in bounds, returning `false` otherwise.
#[inline]
pub fn write_ste(table: &mut [StreamTableEntry], sid: u32, ste: StreamTableEntry) -> bool {
    if let Some(slot) = table.get_mut(sid as usize) {
        *slot = ste;
        true
    } else {
        false
    }
}

/// Circular Command/Event Queue index helper (`log2_entries` size, wrap bit at `log2_entries`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueIndex {
    log2_size: u32,
    raw: u32,
}

impl QueueIndex {
    #[inline]
    const fn clamp_log2(log2_size: u32) -> u32 {
        if log2_size > MAX_QUEUE_LOG2_SIZE {
            MAX_QUEUE_LOG2_SIZE
        } else {
            log2_size
        }
    }

    /// Creates a zeroed queue index for `2^log2_size` entries (clamped to `<= 19`).
    pub const fn new(log2_size: u32) -> Self {
        Self {
            log2_size: Self::clamp_log2(log2_size),
            raw: 0,
        }
    }

    /// Wraps a raw hardware `PROD`/`CONS` register value (masking off upper `ERR`/RES0 bits).
    pub const fn from_raw(log2_size: u32, raw: u32) -> Self {
        let clamped = Self::clamp_log2(log2_size);
        Self {
            log2_size: clamped,
            raw: raw & ((1u32 << (clamped + 1)) - 1),
        }
    }

    /// Returns the clamped `log2_size` of this queue index.
    #[inline]
    pub const fn log2_size(self) -> u32 {
        self.log2_size
    }

    /// Returns the raw register value (index + wrap bit).
    #[inline]
    pub const fn raw(self) -> u32 {
        self.raw
    }

    /// Returns the array slot index (`0 .. 2^log2_size`).
    #[inline]
    pub const fn slot(self) -> usize {
        (self.raw & ((1u32 << self.log2_size) - 1)) as usize
    }

    /// Returns the wrap bit (`0` or `1`).
    #[inline]
    pub const fn wrap(self) -> bool {
        (self.raw & (1u32 << self.log2_size)) != 0
    }

    /// Advances the index by 1, flipping the wrap bit at `2^log2_size`.
    #[inline]
    pub const fn inc(self) -> Self {
        let mask = (1u32 << (self.log2_size + 1)) - 1;
        Self {
            log2_size: self.log2_size,
            raw: (self.raw + 1) & mask,
        }
    }

    /// Returns `true` if `prod` and `cons` indicate the queue is empty.
    #[inline]
    pub const fn is_empty(prod: Self, cons: Self) -> bool {
        prod.log2_size == cons.log2_size && prod.raw == cons.raw
    }

    /// Returns `true` if `prod` and `cons` indicate the queue is full.
    #[inline]
    pub const fn is_full(prod: Self, cons: Self) -> bool {
        prod.log2_size == cons.log2_size && prod.slot() == cons.slot() && prod.wrap() != cons.wrap()
    }

    /// Returns the number of queued entries between `cons` and `prod`.
    #[inline]
    pub const fn used_entries(prod: Self, cons: Self) -> usize {
        if prod.log2_size != cons.log2_size {
            return 0;
        }
        let cap = 1usize << prod.log2_size;
        if prod.wrap() == cons.wrap() {
            prod.slot().saturating_sub(cons.slot())
        } else {
            cap.saturating_sub(cons.slot()) + prod.slot()
        }
    }
}

/// Hardware SMMUv3 MMIO controller handle.
#[derive(Debug, Clone, Copy)]
pub struct SmmuV3 {
    base: PhysAddr,
}

impl SmmuV3 {
    /// Creates a new [`SmmuV3`] handle for the mapped MMIO base `base`.
    ///
    /// # Safety
    /// `base` must point to a valid mapped SMMUv3 MMIO register block.
    pub const unsafe fn new(base: PhysAddr) -> Self {
        Self { base }
    }

    #[inline]
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: Constructor contract guarantees valid mapped SMMUv3 MMIO.
        unsafe { read_volatile((self.base.as_u64() as usize + offset) as *const u32) }
    }

    #[inline]
    fn write32(&self, offset: usize, val: u32) {
        // SAFETY: Constructor contract guarantees valid mapped SMMUv3 MMIO.
        unsafe { write_volatile((self.base.as_u64() as usize + offset) as *mut u32, val) }
    }

    #[inline]
    fn write64(&self, offset: usize, val: u64) {
        // SAFETY: Constructor contract guarantees valid mapped SMMUv3 MMIO.
        unsafe { write_volatile((self.base.as_u64() as usize + offset) as *mut u64, val) }
    }

    /// Returns `true` if hardware advertises Stage-2 translation (`IDR0.S2P == 1`).
    pub fn supports_stage2(&self) -> bool {
        (self.read32(reg::IDR0) & reg::IDR0_S2P) != 0
    }

    /// Returns `true` if hardware advertises 16-bit VMIDs (`IDR0.VMID16 == 1`).
    pub fn supports_vmid16(&self) -> bool {
        (self.read32(reg::IDR0) & reg::IDR0_VMID16) != 0
    }

    /// Programs a linear Stream Table and Command/Event queues, then enables the SMMUv3.
    pub fn enable_linear(
        &self,
        strtab_pa: PhysAddr,
        log2_sids: u32,
        cmdq_pa: PhysAddr,
        log2_cmdq: u32,
        eventq_pa: PhysAddr,
        log2_eventq: u32,
    ) {
        // Disable SMMU and wait for CR0ACK
        self.write32(reg::CR0, 0);
        while (self.read32(reg::CR0ACK) & reg::CR0_SMMUEN) != 0 {
            core::hint::spin_loop();
        }

        // Enforce abort-on-bypass via GBPA while configuring
        self.write32(reg::GBPA, reg::GBPA_UPDATE | reg::GBPA_ABORT);
        while (self.read32(reg::GBPA) & reg::GBPA_UPDATE) != 0 {
            core::hint::spin_loop();
        }

        self.write64(
            reg::STRTAB_BASE,
            (strtab_pa.as_u64() & 0x000F_FFFF_FFFF_FFC0) | reg::STRTAB_BASE_RA,
        );
        self.write32(
            reg::STRTAB_BASE_CFG,
            reg::STRTAB_CFG_FMT_LINEAR | log2_sids.min(32),
        );

        let cmdq_q = log2_cmdq.min(MAX_QUEUE_LOG2_SIZE) as u64;
        self.write64(
            reg::CMDQ_BASE,
            (cmdq_pa.as_u64() & 0x000F_FFFF_FFFF_FFE0) | cmdq_q,
        );
        self.write32(reg::CMDQ_PROD, 0);
        self.write32(reg::CMDQ_CONS, 0);

        let evtq_q = log2_eventq.min(MAX_QUEUE_LOG2_SIZE) as u64;
        self.write64(
            reg::EVENTQ_BASE,
            (eventq_pa.as_u64() & 0x000F_FFFF_FFFF_FFE0) | evtq_q,
        );
        self.write32(reg::EVENTQ_PROD, 0);
        self.write32(reg::EVENTQ_CONS, 0);

        let cr0 = reg::CR0_SMMUEN | reg::CR0_CMDQEN | reg::CR0_EVTQEN;
        self.write32(reg::CR0, cr0);
        while (self.read32(reg::CR0ACK) & cr0) != cr0 {
            core::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    fn ste_and_cd_layout_and_stage2_encoding() {
        assert_eq!(size_of::<StreamTableEntry>(), 64);
        assert_eq!(align_of::<StreamTableEntry>(), 64);
        assert_eq!(size_of::<ContextDescriptor>(), 64);
        assert_eq!(size_of::<SmmuCommand>(), 16);

        let ste = StreamTableEntry::stage2(SteStage2Config {
            vmid: VmId::new(3),
            root_table_pa: PhysAddr::new(0x4100_2000),
            ipa_bits: 39,
            pa_size: PhysicalAddressSize::Bits40,
        });
        assert!(ste.is_valid());
        assert_eq!((ste.dw[0] >> 1) & 0b111, SteConfig::Stage2Only as u64);
        assert_eq!(ste.s2_vmid(), VmId::new(3));
        assert_eq!(ste.s2_ttb(), PhysAddr::new(0x4100_2000));
        assert_eq!((ste.dw[2] >> 32) & 0x3F, 25); // 64 - 39
        assert_eq!((ste.dw[2] >> 38) & 0x3, 0b01); // SL0 = 1

        let cd = ContextDescriptor::new_stage1(
            39,
            PhysicalAddressSize::Bits40,
            PhysAddr::new(0x4200_0000),
            7,
            crate::sysreg::mair_el2::DEFAULT,
        );
        assert!(cd.is_valid());
        assert_eq!(cd.dw[0] >> 48, 7);
    }

    #[test]
    fn command_queue_wrap_arithmetic() {
        let mut prod = QueueIndex::new(3); // 8 slots
        let mut cons = QueueIndex::new(3);
        assert!(QueueIndex::is_empty(prod, cons));
        assert!(!QueueIndex::is_full(prod, cons));

        for _ in 0..8 {
            assert!(!QueueIndex::is_full(prod, cons));
            prod = prod.inc();
        }
        assert!(QueueIndex::is_full(prod, cons));
        assert_eq!(prod.slot(), 0);
        assert!(prod.wrap());

        cons = cons.inc();
        assert!(!QueueIndex::is_full(prod, cons));
        assert!(!QueueIndex::is_empty(prod, cons));
        assert_eq!(QueueIndex::used_entries(prod, cons), 7);

        // Wrap around twice so both wrap bits return to false
        for _ in 0..7 {
            cons = cons.inc();
        }
        assert!(QueueIndex::is_empty(prod, cons));
        assert_eq!(QueueIndex::used_entries(prod, cons), 0);

        // Oversized log2_size must clamp to MAX_QUEUE_LOG2_SIZE (19) without shift overflow,
        // and upper CMDQ_CONS.ERR bits [30:24] must be stripped cleanly.
        let clamped = QueueIndex::from_raw(31, (0x7Fu32 << 24) | 0x0008_0005);
        assert_eq!(clamped.log2_size(), MAX_QUEUE_LOG2_SIZE);
        assert!(clamped.wrap());
        assert_eq!(clamped.slot(), 5);

        // STE bounds checks
        assert!(is_valid_sid(0, 8));
        assert!(is_valid_sid(255, 8));
        assert!(!is_valid_sid(256, 8));
        assert!(is_valid_sid(u32::MAX, 32));
        let mut strtab = [StreamTableEntry::abort(); 4];
        assert!(write_ste(&mut strtab, 3, StreamTableEntry::bypass()));
        assert!(!write_ste(&mut strtab, 4, StreamTableEntry::bypass()));
    }
}
