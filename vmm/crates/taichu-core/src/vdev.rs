// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Virtual device (`VdevBus`) MMIO dispatch bus and commercial virtual devices.
//!
//! Includes:
//! - [`Vpl011`]: Virtual ARM PrimeCell PL011 UART emulator with TX/RX FIFOs and PrimeCell IDs.
//! - [`Vsyscfg`]: Strict deny-by-default CRU/PMUCRU/PMU bitmask ACL (`SysRegAcl`) mediator,
//!   eliminating the legacy `vsyscfg.c` unmapped physical MMIO read/write bypass.
//! - [`Vpci`]: Virtual PCIe ECAM configuration space emulator with BAR sizing and MSI/MSI-X caps.
//! - [`IvshmemDevice`]: Inter-VM shared memory MMIO doorbell & peer-ID notification device.
//! - [`VirtioMmioTrap`]: VirtIO MMIO v2 register block & split-queue notify trap forwarder.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use taichu_arch::{uart::pl011_reg, GuestPhysAddr, IrqId, VmId};
use taichu_config::{
    HardwarePlatform, IvshmemChannelConfig, SysRegAcl, VirtioDeviceConfig, VirtioDeviceKind,
    PAGE_SIZE_4K,
};

/// Errors produced by [`VdevBus`] registration or MMIO dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdevError {
    /// No virtual device owns the accessed guest IPA.
    NotFound,
    /// Registered MMIO region overlaps an existing device on the bus.
    Overlap,
    /// Access rejected by strict security policy (e.g., unconfigured [`Vsyscfg`] register).
    AccessDenied,
    /// Unsupported MMIO access width (must be 1, 2, 4, or 8 bytes).
    InvalidSize(u8),
    /// Unaligned or out-of-range register offset within a device.
    InvalidOffset(u64),
}

impl fmt::Display for VdevError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "no virtual device mapped at IPA"),
            Self::Overlap => write!(f, "virtual device MMIO range overlaps existing device"),
            Self::AccessDenied => write!(f, "virtual device access denied by ACL"),
            Self::InvalidSize(s) => write!(f, "invalid MMIO access size {}", s),
            Self::InvalidOffset(o) => write!(f, "invalid device offset {:#x}", o),
        }
    }
}

/// Trait implemented by all virtual MMIO devices attached to [`VdevBus`].
pub trait MmioDevice: Send {
    fn name(&self) -> &str;
    fn base(&self) -> GuestPhysAddr;
    fn size(&self) -> u64;
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError>;
    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError>;
}

/// Byte lanes of an aligned little-endian access within one 32-bit MMIO register.
struct Reg32Access {
    shift: u32,
    mask: u32,
}

impl Reg32Access {
    fn new(offset: u64, size: u8, limit: u64) -> Result<Self, VdevError> {
        if !matches!(size, 1 | 2 | 4) {
            return Err(VdevError::InvalidSize(size));
        }
        if offset & (size as u64 - 1) != 0
            || offset
                .checked_add(size as u64)
                .map_or(true, |end| end > limit)
        {
            return Err(VdevError::InvalidOffset(offset));
        }
        Ok(Self {
            shift: ((offset & 3) * 8) as u32,
            mask: u32::MAX >> (32 - u32::from(size) * 8),
        })
    }

    fn read(&self, reg: u32) -> u64 {
        ((reg >> self.shift) & self.mask) as u64
    }

    fn bits(&self, val: u64) -> u32 {
        (val as u32 & self.mask) << self.shift
    }

    fn merge(&self, reg: u32, val: u64) -> u32 {
        (reg & !(self.mask << self.shift)) | self.bits(val)
    }
}

// ============================================================================
// Vpl011: Virtual ARM PrimeCell PL011 UART
// ============================================================================

/// Virtual PL011 UART emulator (`0x0900_0000`, 4 KiB).
#[derive(Debug, Clone)]
pub struct Vpl011 {
    name: String,
    base: GuestPhysAddr,
    size: u64,
    irq: IrqId,
    tx_fifo: VecDeque<u8>,
    rx_fifo: VecDeque<u8>,
    tx_capacity: usize,
    rx_capacity: usize,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    imsc: u32,
    ris: u32,
    dmacr: u32,
    tx_hook: Option<fn(u8)>,
}

impl Vpl011 {
    pub const DEFAULT_BASE: GuestPhysAddr = GuestPhysAddr::new(0x0900_0000);
    pub const DEFAULT_SIZE: u64 = PAGE_SIZE_4K;
    pub const DEFAULT_IRQ: IrqId = IrqId(33);

    const FR_RXFE: u32 = pl011_reg::FR_RXFE;
    const FR_TXFF: u32 = pl011_reg::FR_TXFF;
    const FR_TXFE: u32 = pl011_reg::FR_TXFE;
    const INT_RX: u32 = 1 << 4;
    const INT_TX: u32 = 1 << 5;
    const INT_RT: u32 = 1 << 6;

    /// Creates a new [`Vpl011`] instance at `base` with virtual interrupt `irq`.
    pub fn new(base: GuestPhysAddr, irq: IrqId) -> Self {
        Self {
            name: String::from("vpl011"),
            base,
            size: Self::DEFAULT_SIZE,
            irq,
            tx_fifo: VecDeque::with_capacity(256),
            rx_fifo: VecDeque::with_capacity(256),
            tx_capacity: 4096,
            rx_capacity: 1024,
            ibrd: 0x27,
            fbrd: 0x09,
            lcr_h: 0x70,
            cr: 0x0301,
            ifls: 0x12,
            imsc: 0,
            ris: Self::INT_TX,
            dmacr: 0,
            tx_hook: None,
        }
    }

    /// Installs an optional physical console TX forwarder called for every guest-written byte.
    pub fn set_tx_hook(&mut self, hook: Option<fn(u8)>) {
        self.tx_hook = hook;
    }

    /// Returns the virtual IRQ assigned to this PL011 instance.
    #[inline]
    pub const fn irq(&self) -> IrqId {
        self.irq
    }

    /// Pushes bytes received from the host/physical console into the guest RX FIFO.
    pub fn push_rx_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.rx_fifo.len() < self.rx_capacity {
                self.rx_fifo.push_back(b);
            }
        }
        if !self.rx_fifo.is_empty() {
            self.ris |= Self::INT_RX | Self::INT_RT;
        }
    }

    /// Drains all bytes written by the guest into the TX FIFO.
    pub fn drain_tx(&mut self) -> Vec<u8> {
        self.tx_fifo.drain(..).collect()
    }

    /// Drains TX bytes as a lossy UTF-8 string (useful for diagnostics and tests).
    pub fn drain_tx_string(&mut self) -> String {
        let bytes = self.drain_tx();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Returns `true` when an unmasked PL011 interrupt (`MIS = RIS & IMSC != 0`) is asserted.
    #[inline]
    pub const fn is_irq_asserted(&self) -> bool {
        (self.ris & self.imsc) != 0
    }

    fn flags_register(&self) -> u32 {
        let mut fr = 0u32;
        if self.rx_fifo.is_empty() {
            fr |= Self::FR_RXFE;
        }
        if self.tx_hook.is_some() || self.tx_fifo.is_empty() {
            fr |= Self::FR_TXFE;
        }
        if self.tx_hook.is_none() && self.tx_fifo.len() >= self.tx_capacity {
            fr |= Self::FR_TXFF;
        }
        fr
    }
}

impl MmioDevice for Vpl011 {
    fn name(&self) -> &str {
        &self.name
    }

    fn base(&self) -> GuestPhysAddr {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    #[inline]
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        const PRIMECELL_IDS: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0D, 0xF0, 0x05, 0xB1];
        let lanes = Reg32Access::new(offset, size, self.size)?;
        let val = match (offset & !3) as usize {
            pl011_reg::DR if lanes.shift == 0 => {
                let b = self.rx_fifo.pop_front().unwrap_or(0);
                if self.rx_fifo.is_empty() {
                    self.ris &= !(Self::INT_RX | Self::INT_RT);
                }
                b as u32
            }
            pl011_reg::FR => self.flags_register(),
            pl011_reg::IBRD => self.ibrd,
            pl011_reg::FBRD => self.fbrd,
            pl011_reg::LCR_H => self.lcr_h,
            pl011_reg::CR => self.cr,
            pl011_reg::IFLS => self.ifls,
            pl011_reg::IMSC => self.imsc,
            pl011_reg::RIS => self.ris,
            pl011_reg::MIS => self.ris & self.imsc,
            pl011_reg::DMACR => self.dmacr,
            0xFE0..=0xFFC if (offset & 3) == 0 => PRIMECELL_IDS[((offset - 0xFE0) >> 2) as usize],
            _ => 0,
        };
        Ok(lanes.read(val))
    }

    #[inline]
    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        let lanes = Reg32Access::new(offset, size, self.size)?;
        match (offset & !3) as usize {
            pl011_reg::DR if lanes.shift == 0 => {
                let byte = val as u8;
                self.ris |= Self::INT_TX;
                if let Some(hook) = self.tx_hook {
                    hook(byte);
                } else {
                    if self.tx_fifo.len() >= self.tx_capacity {
                        self.tx_fifo.pop_front();
                    }
                    self.tx_fifo.push_back(byte);
                }
            }
            pl011_reg::IBRD => self.ibrd = lanes.merge(self.ibrd, val) & 0xFFFF,
            pl011_reg::FBRD => self.fbrd = lanes.merge(self.fbrd, val) & 0x3F,
            pl011_reg::LCR_H => self.lcr_h = lanes.merge(self.lcr_h, val) & 0xFF,
            pl011_reg::CR => self.cr = lanes.merge(self.cr, val) & 0xFFFF,
            pl011_reg::IFLS => self.ifls = lanes.merge(self.ifls, val) & 0x3F,
            pl011_reg::IMSC => self.imsc = lanes.merge(self.imsc, val) & 0x7FF,
            pl011_reg::ICR => self.ris &= !lanes.bits(val),
            pl011_reg::DMACR => self.dmacr = lanes.merge(self.dmacr, val) & 0x7,
            _ => {}
        }
        Ok(())
    }
}

// ============================================================================
// Vsyscfg: Strict Deny-by-Default CRU/PMUCRU/PMU Register ACL Mediator
// ============================================================================

/// CRU / PMUCRU / PMU register bitmask ACL mediator (`SysRegAcl`).
///
/// Enforces **strict deny-by-default**: any read or write to a register address not explicitly
/// present in the ACL table returns [`VdevError::AccessDenied`], fixing the legacy `vsyscfg.c`
/// unmapped physical MMIO bypass vulnerability.
#[derive(Debug, Clone)]
pub struct Vsyscfg {
    name: String,
    base: GuestPhysAddr,
    size: u64,
    reg_addrs: Vec<u64>,
    acls: Vec<SysRegAcl>,
    denied_count: u64,
    filtered_write_count: u64,
    hw_read: Option<fn(u64) -> u64>,
    hw_write: Option<fn(u64, u64)>,
}

impl Vsyscfg {
    /// Builds a [`Vsyscfg`] mediator covering `[base, base + size)` with explicit `rules`.
    pub fn new(base: GuestPhysAddr, size: u64, mut rules: Vec<SysRegAcl>) -> Self {
        rules.sort_by_key(|r| r.reg_addr);
        // Keep last rule if duplicate reg_addr values were provided.
        let mut deduped: Vec<SysRegAcl> = Vec::with_capacity(rules.len());
        for rule in rules {
            if let Some(last) = deduped.last_mut() {
                if last.reg_addr == rule.reg_addr {
                    *last = rule;
                    continue;
                }
            }
            deduped.push(rule);
        }
        let reg_addrs = deduped.iter().map(|r| r.reg_addr).collect();
        Self {
            name: String::from("vsyscfg"),
            base,
            size,
            reg_addrs,
            acls: deduped,
            denied_count: 0,
            filtered_write_count: 0,
            hw_read: None,
            hw_write: None,
        }
    }

    /// Creates a [`Vsyscfg`] covering the bounding 4 KiB-aligned page span of `rules`.
    pub fn from_rules(rules: Vec<SysRegAcl>) -> Option<Self> {
        let (base, size) = SysRegAcl::mmio_window(&rules)?;
        Some(Self::new(GuestPhysAddr::new(base), size, rules))
    }

    /// Installs optional hardware MMIO hooks used only for ACL-permitted addresses.
    pub fn set_hw_hooks(
        &mut self,
        hw_read: Option<fn(u64) -> u64>,
        hw_write: Option<fn(u64, u64)>,
    ) {
        self.hw_read = hw_read;
        self.hw_write = hw_write;
    }

    /// Returns the number of denied (unconfigured or read-only write) accesses.
    #[inline]
    pub const fn denied_count(&self) -> u64 {
        self.denied_count
    }

    /// Returns the number of ACL-filtered register writes committed.
    #[inline]
    pub const fn filtered_write_count(&self) -> u64 {
        self.filtered_write_count
    }

    #[inline(always)]
    fn find_rule(&self, reg_addr: u64) -> Option<usize> {
        let slice = &self.reg_addrs;
        if slice.is_empty() {
            return None;
        }
        let mut base = 0usize;
        let mut len = slice.len();
        while len > 1 {
            let half = len >> 1;
            let probe = slice[base + half];
            base = if probe <= reg_addr { base + half } else { base };
            len -= half;
        }
        if slice[base] == reg_addr {
            Some(base)
        } else {
            None
        }
    }

    /// Returns the cached value for `reg_addr`, if present in the ACL table.
    #[inline]
    pub fn cached_value(&self, reg_addr: u64) -> Option<u64> {
        let idx = self.find_rule(reg_addr)?;
        Some(self.acls[idx].cache_value)
    }
}

impl MmioDevice for Vsyscfg {
    fn name(&self) -> &str {
        &self.name
    }

    fn base(&self) -> GuestPhysAddr {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    #[inline]
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        if !matches!(size, 4 | 8) {
            return Err(VdevError::InvalidSize(size));
        }
        if (offset & (size as u64 - 1)) != 0
            || offset
                .checked_add(size as u64)
                .map_or(true, |e| e > self.size)
        {
            return Err(VdevError::InvalidOffset(offset));
        }
        let reg_addr = self.base.as_u64().saturating_add(offset);
        let Some(idx) = self.find_rule(reg_addr) else {
            self.denied_count += 1;
            return Err(VdevError::AccessDenied);
        };
        let acl = &mut self.acls[idx];
        if let Some(read_fn) = self.hw_read {
            acl.cache_value = read_fn(reg_addr);
        }
        let val = if size == 4 {
            acl.cache_value & 0xFFFF_FFFF
        } else {
            acl.cache_value
        };
        Ok(val)
    }

    #[inline]
    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        if !matches!(size, 4 | 8) {
            return Err(VdevError::InvalidSize(size));
        }
        if (offset & (size as u64 - 1)) != 0
            || offset
                .checked_add(size as u64)
                .map_or(true, |e| e > self.size)
        {
            return Err(VdevError::InvalidOffset(offset));
        }
        let reg_addr = self.base.as_u64().saturating_add(offset);
        let Some(idx) = self.find_rule(reg_addr) else {
            self.denied_count += 1;
            return Err(VdevError::AccessDenied);
        };
        let acl = &mut self.acls[idx];
        // Read-only entry (`write_mask == 0 && set_only_mask == 0 && clear_only_mask == 0`): deny writes!
        if acl.write_mask == 0 && acl.set_only_mask == 0 && acl.clear_only_mask == 0 {
            self.denied_count += 1;
            return Err(VdevError::AccessDenied);
        }

        let overlap = acl.set_only_mask & acl.clear_only_mask;
        let lo_mask = acl.write_mask & 0xFFFF;
        let hi_mask = (acl.write_mask >> 16) & 0xFFFF;

        let enforced =
            if size == 4 && acl.write_mask <= 0xFFFF_FFFF && hi_mask != 0 && hi_mask == lo_mask {
                // Rockchip CRU/PMUCRU/GRF 32-bit hiword-masked register:
                // Bits [31:16] are write-enable strobes for bits [15:0]. Only bits permitted by
                // `write_mask` AND enabled in the guest's upper-16 write-enable strobe may update.
                let we_bits = ((val >> 16) & 0xFFFF) & hi_mask;
                let eff_lo = we_bits & !overlap;
                let old_lo = acl.cache_value & 0xFFFF;
                let val_lo = val & 0xFFFF;
                let set_lo = eff_lo & acl.set_only_mask;
                let clr_lo = eff_lo & acl.clear_only_mask;
                let normal_lo = eff_lo & !(set_lo | clr_lo);
                let new_lo = (old_lo & !eff_lo)
                    | (val_lo & normal_lo)
                    | ((old_lo | val_lo) & set_lo)
                    | ((old_lo & val_lo) & clr_lo);
                (we_bits << 16) | new_lo
            } else {
                let width_mask = if size == 4 { 0xFFFF_FFFF } else { u64::MAX };
                let eff_mask = (acl.write_mask & width_mask) & !overlap;
                let old = acl.cache_value;
                let set_mask = eff_mask & acl.set_only_mask;
                let clr_mask = eff_mask & acl.clear_only_mask;
                let normal_mask = eff_mask & !(set_mask | clr_mask);
                (old & !eff_mask)
                    | (val & normal_mask)
                    | ((old | val) & set_mask)
                    | ((old & val) & clr_mask)
            };

        acl.cache_value = enforced;
        self.filtered_write_count += 1;

        if let Some(write_fn) = self.hw_write {
            write_fn(reg_addr, enforced);
        }
        Ok(())
    }
}

// ============================================================================
// Vpci: Virtual PCIe ECAM Configuration Space Emulator
// ============================================================================

/// Virtual PCIe BAR descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VpciBar {
    pub base: u64,
    pub size: u32,
    pub is_io: bool,
    pub is_64bit: bool,
    pub prefetchable: bool,
    size_probe: bool,
}

impl VpciBar {
    /// Creates a 32-bit MMIO BAR of `size` bytes (rounded up to power-of-two, min 16 bytes).
    pub const fn mmio32(base: u64, size: u32, prefetchable: bool) -> Self {
        Self {
            base,
            size,
            is_io: false,
            is_64bit: false,
            prefetchable,
            size_probe: false,
        }
    }

    #[inline]
    const fn aligned_size_mask(&self) -> u32 {
        if self.size == 0 {
            return 0;
        }
        let pow2 = if self.size.is_power_of_two() {
            self.size
        } else {
            match self.size.checked_next_power_of_two() {
                Some(v) => v,
                None => 1u32 << 31,
            }
        };
        let clamped = if pow2 < 16 { 16 } else { pow2 };
        !(clamped - 1)
    }

    fn read_u32(&self) -> u32 {
        if self.size == 0 {
            return 0;
        }
        let type_bits = if self.is_io {
            0x1
        } else {
            let mem_type = if self.is_64bit { 0x2 << 1 } else { 0 };
            let pref = if self.prefetchable { 1 << 3 } else { 0 };
            mem_type | pref
        };
        let mask = self.aligned_size_mask();
        if self.size_probe {
            mask | type_bits
        } else {
            ((self.base as u32) & mask) | type_bits
        }
    }

    fn write_u32(&mut self, val: u32) {
        if self.size == 0 {
            return;
        }
        if val == 0xFFFF_FFFF {
            self.size_probe = true;
        } else {
            self.size_probe = false;
            let mask = self.aligned_size_mask();
            self.base = (self.base & !0xFFFF_FFFF) | ((val & mask) as u64);
        }
    }
}

/// Virtual PCIe MSI capability metadata (`Cap ID = 0x05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VpciMsiCap {
    pub offset: u8,
    pub msg_ctrl: u16,
    pub msg_addr: u64,
    pub msg_data: u16,
}

impl Default for VpciMsiCap {
    fn default() -> Self {
        Self {
            offset: 0x40,
            msg_ctrl: 0x0080, // 64-bit address capable, disabled
            msg_addr: 0,
            msg_data: 0,
        }
    }
}

/// Virtual PCIe MSI-X capability metadata (`Cap ID = 0x11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VpciMsixCap {
    pub offset: u8,
    pub msg_ctrl: u16,
    pub table_bar: u8,
    pub table_offset: u32,
    pub pba_bar: u8,
    pub pba_offset: u32,
}

impl VpciMsixCap {
    /// Creates an MSI-X capability for `num_vectors` (encoded as `N - 1` in `msg_ctrl[10:0]`).
    pub const fn new(
        offset: u8,
        num_vectors: u16,
        table_bar: u8,
        table_offset: u32,
        pba_bar: u8,
        pba_offset: u32,
    ) -> Self {
        let n_minus_1 = num_vectors.saturating_sub(1) & 0x07FF;
        Self {
            offset,
            msg_ctrl: n_minus_1,
            table_bar: table_bar & 0x7,
            table_offset: table_offset & !0x7,
            pba_bar: pba_bar & 0x7,
            pba_offset: pba_offset & !0x7,
        }
    }

    #[inline]
    pub const fn enabled(&self) -> bool {
        (self.msg_ctrl & (1 << 15)) != 0
    }
}

#[inline(always)]
fn write_u64_half(reg: &mut u64, high: bool, val: u32) {
    if high {
        *reg = (*reg & 0xFFFF_FFFF) | ((val as u64) << 32);
    } else {
        *reg = (*reg & !0xFFFF_FFFF) | (val as u64);
    }
}

/// One virtual PCIe function mounted inside [`Vpci`].
#[derive(Debug, Clone)]
pub struct VpciFunction {
    pub bdf: u16,
    pub vendor_id: u16,
    pub device_id: u16,
    pub command: u16,
    pub status: u16,
    pub class_rev: u32,
    pub header_type: u8,
    pub subsystem_vendor_id: u16,
    pub subsystem_id: u16,
    pub interrupt_line: u8,
    pub interrupt_pin: u8,
    pub bars: [VpciBar; 6],
    pub msi: Option<VpciMsiCap>,
    pub msix: Option<VpciMsixCap>,
}

impl VpciFunction {
    const STATUS_W1C: u16 = 0xF900;

    /// Creates an IVSHMEM virtual PCI device (`1AF4:1110`, class `0x058000` RAM controller).
    pub fn ivshmem(bdf: u16, bar0_base: u64, bar2_shmem_base: u64, bar2_size: u32) -> Self {
        let mut bars = [VpciBar::default(); 6];
        bars[0] = VpciBar::mmio32(bar0_base, IvshmemChannelConfig::BAR0_SIZE as u32, false);
        bars[2] = VpciBar::mmio32(bar2_shmem_base, bar2_size.max(0x1000), true);
        // A high shared IPA needs the adjacent BAR3 register for bits 63:32.
        bars[2].is_64bit = bar2_shmem_base > u32::MAX as u64;
        Self {
            bdf,
            vendor_id: 0x1AF4,
            device_id: 0x1110,
            command: 0x0002, // Memory Space Enable
            status: 0x0010,  // Capabilities List present
            class_rev: 0x0580_0001,
            header_type: 0x00,
            subsystem_vendor_id: 0x1AF4,
            subsystem_id: 0x1110,
            interrupt_line: 0,
            interrupt_pin: 1,
            bars,
            msi: Some(VpciMsiCap {
                offset: 0x40,
                ..Default::default()
            }),
            msix: Some(VpciMsixCap::new(0x58, 16, 1, 0x0, 1, 0x800)),
        }
    }

    fn cap_pointer(&self) -> u8 {
        if let Some(msi) = &self.msi {
            msi.offset
        } else if let Some(msix) = &self.msix {
            msix.offset
        } else {
            0
        }
    }

    fn read_dword(&self, reg_aligned: u16) -> u32 {
        match reg_aligned {
            0x00 => ((self.device_id as u32) << 16) | (self.vendor_id as u32),
            0x04 => ((self.status as u32) << 16) | (self.command as u32),
            0x08 => self.class_rev,
            0x0C => (self.header_type as u32) << 16,
            0x10..=0x24 => {
                let idx = ((reg_aligned - 0x10) / 4) as usize;
                if idx > 0 && self.bars[idx - 1].is_64bit {
                    // All supported windows fit in the low 32 bits of the size.
                    if self.bars[idx].size_probe {
                        u32::MAX
                    } else {
                        (self.bars[idx - 1].base >> 32) as u32
                    }
                } else {
                    self.bars[idx].read_u32()
                }
            }
            0x2C => ((self.subsystem_id as u32) << 16) | (self.subsystem_vendor_id as u32),
            0x34 => self.cap_pointer() as u32,
            0x3C => ((self.interrupt_pin as u32) << 8) | (self.interrupt_line as u32),
            _ => self.read_cap_dword(reg_aligned),
        }
    }

    fn read_cap_dword(&self, reg_aligned: u16) -> u32 {
        if let Some(msi) = &self.msi {
            let next = self.msix.as_ref().map_or(0, |x| x.offset) as u32;
            match reg_aligned.checked_sub(msi.offset as u16) {
                Some(0) => return ((msi.msg_ctrl as u32) << 16) | (next << 8) | 0x05,
                Some(4) => return msi.msg_addr as u32,
                Some(8) => return (msi.msg_addr >> 32) as u32,
                Some(12) => return msi.msg_data as u32,
                _ => {}
            }
        }
        if let Some(msix) = &self.msix {
            match reg_aligned.checked_sub(msix.offset as u16) {
                Some(0) => return ((msix.msg_ctrl as u32) << 16) | 0x11,
                Some(4) => return (msix.table_offset & !0x7) | (msix.table_bar as u32 & 0x7),
                Some(8) => return (msix.pba_offset & !0x7) | (msix.pba_bar as u32 & 0x7),
                _ => {}
            }
        }
        0
    }

    fn write_dword(&mut self, reg_aligned: u16, val: u32) {
        match reg_aligned {
            0x04 => {
                self.command = (val as u16) & 0x0547;
                self.status &= !(((val >> 16) as u16) & Self::STATUS_W1C);
            }
            0x10..=0x24 => {
                let idx = ((reg_aligned - 0x10) / 4) as usize;
                if idx > 0 && self.bars[idx - 1].is_64bit {
                    self.bars[idx].size_probe = val == u32::MAX;
                    if !self.bars[idx].size_probe {
                        write_u64_half(&mut self.bars[idx - 1].base, true, val);
                    }
                } else {
                    self.bars[idx].write_u32(val);
                }
            }
            0x3C => self.interrupt_line = (val & 0xFF) as u8,
            _ => {
                if let Some(msi) = &mut self.msi {
                    match reg_aligned.checked_sub(msi.offset as u16) {
                        Some(0) => {
                            msi.msg_ctrl =
                                (msi.msg_ctrl & !0x0071) | (((val >> 16) as u16) & 0x0071)
                        }
                        Some(4) => write_u64_half(&mut msi.msg_addr, false, val & !0x3),
                        Some(8) => write_u64_half(&mut msi.msg_addr, true, val),
                        Some(12) => msi.msg_data = val as u16,
                        _ => {}
                    }
                }
                if let Some(msix) = &mut self.msix {
                    if reg_aligned == msix.offset as u16 {
                        msix.msg_ctrl = (msix.msg_ctrl & !0xC000) | (((val >> 16) as u16) & 0xC000);
                    }
                }
            }
        }
    }
}

/// Virtual PCIe ECAM host controller (`0xB000_0000` default base).
#[derive(Debug, Clone)]
pub struct Vpci {
    name: String,
    base: GuestPhysAddr,
    size: u64,
    bdfs: Vec<u16>,
    functions: Vec<VpciFunction>,
}

impl Vpci {
    pub const DEFAULT_ECAM_BASE: GuestPhysAddr =
        GuestPhysAddr::new(HardwarePlatform::DEFAULT_ECAM_BASE);
    pub const DEFAULT_ECAM_SIZE: u64 = HardwarePlatform::DEFAULT_ECAM_SIZE;

    /// Creates a new virtual PCIe ECAM controller at `base` with `size` bytes.
    pub fn new(base: GuestPhysAddr, size: u64) -> Self {
        Self {
            name: String::from("vpci-ecam"),
            base,
            size,
            bdfs: Vec::new(),
            functions: Vec::new(),
        }
    }

    /// Registers or replaces a virtual PCI function by BDF, keeping `bdfs` and `functions` sorted.
    pub fn add_function(&mut self, func: VpciFunction) {
        let bdf = func.bdf;
        match self.bdfs.binary_search(&bdf) {
            Ok(idx) => self.functions[idx] = func,
            Err(idx) => {
                self.bdfs.insert(idx, bdf);
                self.functions.insert(idx, func);
            }
        }
        // Guest enumeration probes function zero first. Advertise siblings
        // regardless of insertion order, including after replacing a function.
        let slot = bdf & !7;
        let first = self.bdfs.partition_point(|&b| b < slot);
        let end = self.bdfs.partition_point(|&b| b <= (slot | 7));
        if end - first > 1 {
            for dev in &mut self.functions[first..end] {
                dev.header_type |= 0x80;
            }
        }
    }

    #[inline(always)]
    fn find_func_idx(&self, bdf: u16) -> Option<usize> {
        let slice = &self.bdfs;
        if slice.is_empty() {
            return None;
        }
        let mut base = 0usize;
        let mut len = slice.len();
        while len > 1 {
            let half = len >> 1;
            let probe = slice[base + half];
            base = if probe <= bdf { base + half } else { base };
            len -= half;
        }
        if slice[base] == bdf {
            Some(base)
        } else {
            None
        }
    }

    /// Looks up a virtual PCI function by BDF.
    #[inline]
    pub fn function(&self, bdf: u16) -> Option<&VpciFunction> {
        let idx = self.find_func_idx(bdf)?;
        Some(&self.functions[idx])
    }

    /// Maximum PCIe ECAM address space (256 buses × 32 devices × 8 functions × 4 KiB = 256 MiB).
    pub const MAX_ECAM_SIZE: u64 = 1u64 << 28;

    #[inline(always)]
    fn decode_ecam(offset: u64) -> (u16, u16) {
        let bus = ((offset >> 20) & 0xFF) as u16;
        let dev = ((offset >> 15) & 0x1F) as u16;
        let func = ((offset >> 12) & 0x07) as u16;
        let bdf = (bus << 8) | (dev << 3) | func;
        let reg = (offset & 0xFFF) as u16;
        (bdf, reg)
    }
}

impl MmioDevice for Vpci {
    fn name(&self) -> &str {
        &self.name
    }

    fn base(&self) -> GuestPhysAddr {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    #[inline]
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        let lanes = Reg32Access::new(offset, size, self.size.min(Self::MAX_ECAM_SIZE))?;
        let (bdf, reg) = Self::decode_ecam(offset);
        let Some(idx) = self.find_func_idx(bdf) else {
            return Ok(lanes.read(u32::MAX));
        };
        let dword = self.functions[idx].read_dword(reg & !0x3);
        Ok(lanes.read(dword))
    }

    #[inline]
    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        let lanes = Reg32Access::new(offset, size, self.size.min(Self::MAX_ECAM_SIZE))?;
        let (bdf, reg) = Self::decode_ecam(offset);
        let Some(idx) = self.find_func_idx(bdf) else {
            return Ok(());
        };
        let dev = &mut self.functions[idx];
        let aligned = reg & !0x3;
        if size == 4 {
            dev.write_dword(aligned, val as u32);
        } else {
            let mut cur = dev.read_dword(aligned);
            if aligned == 0x04 {
                // Preserve command bytes, but never replay unrelated write-one-to-clear bits.
                cur &= !(u32::from(VpciFunction::STATUS_W1C) << 16);
            }
            dev.write_dword(aligned, lanes.merge(cur, val));
        }
        Ok(())
    }
}

// ============================================================================
// IvshmemDevice: Inter-VM Shared Memory Doorbell & Peer Notification
// ============================================================================

/// Notification emitted when a guest rings an IVSHMEM doorbell (MMIO or Hypercall).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IvshmemDoorbellEvent {
    pub channel_name: String,
    pub from_vm: VmId,
    pub from_peer: u16,
    pub target_peer: u16,
    pub vector_id: u16,
}

/// Virtual IVSHMEM BAR0 doorbell & peer-ID notification device.
#[derive(Debug, Clone)]
pub struct IvshmemDevice {
    name: String,
    channel_name: String,
    owner_vm: VmId,
    base: GuestPhysAddr,
    size: u64,
    peer_id: u16,
    max_peers: u16,
    irq: IrqId,
    int_mask: u32,
    int_status: u32,
    deferred: u32,
    pending_doorbells: VecDeque<IvshmemDoorbellEvent>,
}

impl IvshmemDevice {
    pub const REG_INT_MASK: u64 = 0x00;
    pub const REG_INT_STATUS: u64 = 0x04;
    pub const REG_ID: u64 = 0x08;
    pub const REG_DOORBELL: u64 = 0x0C;
    pub const REG_MAX_PEERS: u64 = 0x10;
    /// Maximum valid interrupt vector index (`int_status` is 32 bits wide: vectors `0..32`).
    pub const MAX_VECTORS: u16 = 32;
    /// Hard cap on queued outbound doorbells to prevent guest-induced EL2 heap exhaustion.
    pub const MAX_PENDING_DOORBELLS: usize = 256;

    /// Creates a new IVSHMEM control device at `base` (4 KiB) for `owner_vm`.
    pub fn new(
        channel_name: impl Into<String>,
        owner_vm: VmId,
        base: GuestPhysAddr,
        peer_id: u16,
        max_peers: u16,
        irq: IrqId,
    ) -> Self {
        let cname = channel_name.into();
        Self {
            name: cname.clone(),
            channel_name: cname,
            owner_vm,
            base,
            size: IvshmemChannelConfig::BAR0_SIZE,
            peer_id,
            max_peers,
            irq,
            int_mask: 0,
            int_status: 0,
            deferred: 0,
            pending_doorbells: VecDeque::new(),
        }
    }

    #[inline]
    pub const fn peer_id(&self) -> u16 {
        self.peer_id
    }

    #[inline]
    pub const fn max_peers(&self) -> u16 {
        self.max_peers
    }

    #[inline]
    pub const fn irq(&self) -> IrqId {
        self.irq
    }

    #[inline]
    pub fn channel_name(&self) -> &str {
        &self.channel_name
    }

    /// Latches an incoming doorbell vector. Only this vector's mask determines
    /// whether an interrupt should be injected immediately.
    /// Out-of-range vector IDs (`>= 32`) are rejected without aliasing bit 31.
    pub fn receive_doorbell(&mut self, vector_id: u16) -> bool {
        if vector_id >= Self::MAX_VECTORS {
            return false;
        }
        let bit = 1u32 << vector_id;
        self.int_status |= bit;
        if self.int_mask & bit != 0 {
            self.deferred |= bit;
            return false;
        }
        self.deferred &= !bit;
        true
    }

    /// Return previously masked notifications exactly once on unmask.
    pub(crate) fn take_unmasked_vectors(&mut self) -> u32 {
        let released = self.deferred & !self.int_mask;
        self.deferred &= self.int_mask;
        released
    }

    /// Validates `target_peer < max_peers` and `vector_id < 32` and queues a doorbell ring,
    /// returning `false` if the target peer/vector is out of bounds or the queue is saturated.
    pub fn try_ring_doorbell(&mut self, target_peer: u16, vector_id: u16) -> bool {
        if target_peer >= self.max_peers || vector_id >= Self::MAX_VECTORS {
            return false;
        }
        if self.pending_doorbells.len() >= Self::MAX_PENDING_DOORBELLS {
            return false;
        }
        self.pending_doorbells.push_back(IvshmemDoorbellEvent {
            channel_name: self.channel_name.clone(),
            from_vm: self.owner_vm,
            from_peer: self.peer_id,
            target_peer,
            vector_id,
        });
        true
    }

    /// Records a validated doorbell ring initiated via hypercall or MMIO register write.
    pub fn ring_doorbell(&mut self, target_peer: u16, vector_id: u16) {
        let _ = self.try_ring_doorbell(target_peer, vector_id);
    }

    /// Drains all outbound doorbell events queued by this guest.
    pub fn take_pending_doorbells(&mut self) -> Vec<IvshmemDoorbellEvent> {
        self.pending_doorbells.drain(..).collect()
    }
}

impl MmioDevice for IvshmemDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn base(&self) -> GuestPhysAddr {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    #[inline]
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        let lanes = Reg32Access::new(offset, size, self.size)?;
        let val = match offset & !3 {
            Self::REG_INT_MASK => self.int_mask,
            Self::REG_INT_STATUS => self.int_status,
            Self::REG_ID => self.peer_id as u32,
            Self::REG_MAX_PEERS => self.max_peers as u32,
            Self::REG_DOORBELL => 0,
            _ => 0,
        };
        Ok(lanes.read(val))
    }

    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        let lanes = Reg32Access::new(offset, size, self.size)?;
        match offset & !3 {
            Self::REG_INT_MASK => self.int_mask = lanes.merge(self.int_mask, val),
            Self::REG_INT_STATUS => {
                let clear = lanes.bits(val);
                self.int_status &= !clear;
                self.deferred &= !clear;
            }
            Self::REG_DOORBELL => {
                if size != 4 {
                    return Err(VdevError::InvalidSize(size));
                }
                let v32 = val as u32;
                let vector_id = (v32 & 0xFFFF) as u16;
                let target_peer = ((v32 >> 16) & 0xFFFF) as u16;
                self.ring_doorbell(target_peer, vector_id);
            }
            _ => {}
        }
        Ok(())
    }
}

// ============================================================================
// VirtioMmioTrap: MMIO Trap Forwarder for Dom0 taichu-dm
// ============================================================================

/// Notification queued when a guest writes `QueueNotify` on a trapped VirtIO MMIO device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtioQueueKick {
    pub vm_id: VmId,
    pub device_name: String,
    pub mmio_base: GuestPhysAddr,
    pub queue_index: u32,
    pub irq: IrqId,
}

/// VirtIO MMIO v2 trap forwarder forwarding split-queue notifications to Dom0 `taichu-dm`.
#[derive(Debug, Clone)]
pub struct VirtioMmioTrap {
    name: String,
    vm_id: VmId,
    base: GuestPhysAddr,
    size: u64,
    irq: IrqId,
    device_id: u32,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    queue_num: [u32; 4],
    queue_ready: [u32; 4],
    queue_desc: [u64; 4],
    queue_driver: [u64; 4],
    queue_device: [u64; 4],
    interrupt_status: u32,
    status: u32,
    pending_kicks: VecDeque<VirtioQueueKick>,
}

impl VirtioMmioTrap {
    pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
    pub const VIRTIO_MMIO_VERSION: u32 = 2;
    pub const VIRTIO_MMIO_VENDOR: u32 = 0x554D_4551; // "QEMU"
    pub const MAX_QUEUES: usize = 4;
    pub const MAX_PENDING_KICKS: usize = 256;
    const QUEUE_NUM_MAX: u32 = 256;

    pub fn device_id_for_kind(kind: VirtioDeviceKind) -> u32 {
        match kind {
            VirtioDeviceKind::Net => 1,
            VirtioDeviceKind::Blk => 2,
            VirtioDeviceKind::Console => 3,
            VirtioDeviceKind::Rng => 4,
            VirtioDeviceKind::Gpu => 16,
        }
    }

    pub fn new(
        name: impl Into<String>,
        vm_id: VmId,
        base: GuestPhysAddr,
        irq: IrqId,
        kind: VirtioDeviceKind,
    ) -> Self {
        Self {
            name: name.into(),
            vm_id,
            base,
            size: VirtioDeviceConfig::MMIO_SIZE,
            irq,
            device_id: Self::device_id_for_kind(kind),
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            queue_num: [0; 4],
            queue_ready: [0; 4],
            queue_desc: [0; 4],
            queue_driver: [0; 4],
            queue_device: [0; 4],
            interrupt_status: 0,
            status: 0,
            pending_kicks: VecDeque::new(),
        }
    }

    /// Drains queued split-queue notifications ready for Dom0 `taichu-dm`.
    pub fn take_kicks(&mut self) -> Vec<VirtioQueueKick> {
        self.pending_kicks.drain(..).collect()
    }

    fn notify_queue(&mut self, index: u32) {
        if self.queue_ready.get(index as usize) != Some(&1) {
            return;
        }
        if self.pending_kicks.len() == Self::MAX_PENDING_KICKS {
            // A kick signals available work on a ring. Under pressure keep
            // the first notification for each ring, in arrival order.
            let mut seen = 0u32;
            self.pending_kicks.retain(|kick| {
                let bit = 1 << kick.queue_index;
                let first = seen & bit == 0;
                seen |= bit;
                first
            });
            if seen & (1 << index) != 0 {
                return;
            }
        }
        self.pending_kicks.push_back(VirtioQueueKick {
            vm_id: self.vm_id,
            device_name: self.name.clone(),
            mmio_base: self.base,
            queue_index: index,
            irq: self.irq,
        });
    }

    /// Returns the configured descriptor/avail/used GPAs for queue `q` if ready.
    pub fn queue_addrs(&self, q: usize) -> Option<(u32, u64, u64, u64)> {
        if q < 4 && self.queue_ready[q] != 0 {
            Some((
                self.queue_num[q],
                self.queue_desc[q],
                self.queue_driver[q],
                self.queue_device[q],
            ))
        } else {
            None
        }
    }

    /// Asserts used-buffer interrupt bit for Dom0 completion delivery.
    pub fn raise_used_buffer_irq(&mut self) {
        self.interrupt_status |= 1;
    }

    #[inline]
    pub const fn irq(&self) -> IrqId {
        self.irq
    }
}

impl MmioDevice for VirtioMmioTrap {
    fn name(&self) -> &str {
        &self.name
    }

    fn base(&self) -> GuestPhysAddr {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        if size != 4 {
            return Err(VdevError::InvalidSize(size));
        }
        if (offset & 3) != 0 || offset.checked_add(4).map_or(true, |e| e > self.size) {
            return Err(VdevError::InvalidOffset(offset));
        }
        let val = match offset {
            0x000 => Self::VIRTIO_MMIO_MAGIC,
            0x004 => Self::VIRTIO_MMIO_VERSION,
            0x008 => self.device_id,
            0x00C => Self::VIRTIO_MMIO_VENDOR,
            0x010 => {
                // Advertise VIRTIO_F_VERSION_1 (bit 32 -> word 1 bit 0)
                if self.device_features_sel == 1 {
                    1
                } else {
                    0
                }
            }
            0x034 => {
                if (self.queue_sel as usize) < Self::MAX_QUEUES {
                    Self::QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            0x044 => self
                .queue_ready
                .get(self.queue_sel as usize)
                .copied()
                .unwrap_or(0),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            0x0FC => 1, // ConfigGeneration
            _ => 0,
        };
        Ok(val as u64)
    }

    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        if size != 4 {
            return Err(VdevError::InvalidSize(size));
        }
        if (offset & 3) != 0 || offset.checked_add(4).map_or(true, |e| e > self.size) {
            return Err(VdevError::InvalidOffset(offset));
        }
        let v = val as u32;
        let q = self.queue_sel as usize;
        // Keep the ring layout stable until the driver clears QueueReady.
        let configurable = self.queue_ready.get(q) == Some(&0);
        match offset {
            0x014 => self.device_features_sel = v,
            0x020 => write_u64_half(&mut self.driver_features, self.driver_features_sel == 1, v),
            0x024 => self.driver_features_sel = v,
            0x030 => self.queue_sel = v,
            0x038 if configurable => self.queue_num[q] = v,
            0x044 if q < Self::MAX_QUEUES => {
                if v & 1 == 0 {
                    self.queue_ready[q] = 0;
                    self.pending_kicks
                        .retain(|kick| kick.queue_index as usize != q);
                } else if self.queue_num[q].is_power_of_two()
                    && self.queue_num[q] <= Self::QUEUE_NUM_MAX
                {
                    self.queue_ready[q] = 1;
                }
            }
            0x050 => self.notify_queue(v),
            0x064 => self.interrupt_status &= !v,
            0x070 if v == 0 => {
                // A reinitialized driver must not inherit the previous queues or their work.
                self.status = 0;
                self.device_features_sel = 0;
                self.driver_features = 0;
                self.driver_features_sel = 0;
                self.queue_sel = 0;
                self.queue_num.fill(0);
                self.queue_ready.fill(0);
                self.queue_desc.fill(0);
                self.queue_driver.fill(0);
                self.queue_device.fill(0);
                self.pending_kicks.clear();
                self.interrupt_status = 0;
            }
            0x070 => self.status = v,
            0x080 | 0x084 if configurable => {
                write_u64_half(&mut self.queue_desc[q], offset == 0x084, v);
            }
            0x090 | 0x094 if configurable => {
                write_u64_half(&mut self.queue_driver[q], offset == 0x094, v);
            }
            0x0A0 | 0x0A4 if configurable => {
                write_u64_half(&mut self.queue_device[q], offset == 0x0A4, v);
            }
            _ => {}
        }
        Ok(())
    }
}

// ============================================================================
// VdevBus: Unified MMIO Dispatch Bus
// ============================================================================

/// Polymorphic device slot stored on [`VdevBus`].
#[derive(Debug)]
pub enum VdevSlot {
    Pl011(Vpl011),
    Syscfg(Vsyscfg),
    PciEcam(Vpci),
    Ivshmem(IvshmemDevice),
    VirtioTrap(VirtioMmioTrap),
    Custom(Box<dyn MmioDevice>),
}

impl fmt::Debug for dyn MmioDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmioDevice")
            .field("name", &self.name())
            .field("base", &self.base())
            .field("size", &self.size())
            .finish()
    }
}

macro_rules! delegate_vdev_slot {
    ($slot:expr, $method:ident $(, $arg:expr)*) => {
        match $slot {
            VdevSlot::Pl011(d) => d.$method($($arg),*),
            VdevSlot::Syscfg(d) => d.$method($($arg),*),
            VdevSlot::PciEcam(d) => d.$method($($arg),*),
            VdevSlot::Ivshmem(d) => d.$method($($arg),*),
            VdevSlot::VirtioTrap(d) => d.$method($($arg),*),
            VdevSlot::Custom(d) => d.$method($($arg),*),
        }
    };
}

impl MmioDevice for VdevSlot {
    fn name(&self) -> &str {
        delegate_vdev_slot!(self, name)
    }

    fn base(&self) -> GuestPhysAddr {
        delegate_vdev_slot!(self, base)
    }

    fn size(&self) -> u64 {
        delegate_vdev_slot!(self, size)
    }

    #[inline]
    fn read(&mut self, offset: u64, size: u8) -> Result<u64, VdevError> {
        delegate_vdev_slot!(self, read, offset, size)
    }

    #[inline]
    fn write(&mut self, offset: u64, size: u8, val: u64) -> Result<(), VdevError> {
        delegate_vdev_slot!(self, write, offset, size, val)
    }
}

/// Per-VM MMIO dispatch bus owning all emulated & mediated virtual devices.
///
/// Maintains a compact packed `(base, len)` range index in lockstep with sorted `devices`
/// plus a 1-entry `last_hit` cache, avoiding touching `VdevSlot` cache lines during lookup
/// and rejecting region-straddling accesses in O(1).
#[derive(Debug, Default)]
pub struct VdevBus {
    ranges: Vec<(u64, u64)>,
    devices: Vec<VdevSlot>,
    last_hit: Option<usize>,
}

impl VdevBus {
    /// Creates an empty [`VdevBus`].
    pub const fn new() -> Self {
        Self {
            ranges: Vec::new(),
            devices: Vec::new(),
            last_hit: None,
        }
    }

    /// Registers a [`VdevSlot`] if its `[base, base + size)` does not overlap existing devices,
    /// maintaining sorted base-IPA order.
    pub fn register(&mut self, slot: VdevSlot) -> Result<(), VdevError> {
        let start = slot.base().as_u64();
        let size = slot.size();
        let end = start
            .checked_add(size)
            .ok_or(VdevError::InvalidOffset(start))?;
        if size == 0 {
            return Err(VdevError::InvalidOffset(start));
        }
        let insert_idx = self.ranges.partition_point(|&(b, _)| b < start);
        if let Some(prev_idx) = insert_idx.checked_sub(1) {
            let (prev_base, prev_len) = self.ranges[prev_idx];
            if start < prev_base + prev_len {
                return Err(VdevError::Overlap);
            }
        }
        if let Some(&(next_base, _)) = self.ranges.get(insert_idx) {
            if next_base < end {
                return Err(VdevError::Overlap);
            }
        }
        self.ranges.insert(insert_idx, (start, size));
        self.devices.insert(insert_idx, slot);
        self.last_hit = Some(insert_idx);
        Ok(())
    }

    /// Returns the number of registered virtual devices.
    #[inline]
    pub fn len(&self) -> usize {
        self.devices.len()
    }

    /// Returns `true` if no devices are registered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    /// Exclusive end of the highest trap. Registration keeps the ranges sorted,
    /// non-overlapping and checks the end address before insertion.
    pub(crate) fn end_ipa(&self) -> u64 {
        self.ranges.last().map_or(0, |(base, len)| base + len)
    }

    #[inline(always)]
    fn find_device_idx(&mut self, addr: u64, size: u8) -> Result<(usize, u64), VdevError> {
        if size == 0 || size > 8 || (size & (size - 1)) != 0 {
            return Err(VdevError::InvalidSize(size));
        }
        let size_u64 = size as u64;
        if self.ranges.len() <= 8 {
            for (idx, &(base, len)) in self.ranges.iter().enumerate() {
                let off = addr.wrapping_sub(base);
                if off < len {
                    if size_u64 <= len - off {
                        return Ok((idx, off));
                    }
                    return Err(VdevError::InvalidOffset(off));
                }
            }
            return Err(VdevError::NotFound);
        }
        if let Some(idx) = self.last_hit {
            if let Some(&(base, len)) = self.ranges.get(idx) {
                let off = addr.wrapping_sub(base);
                if off < len {
                    if size_u64 <= len - off {
                        return Ok((idx, off));
                    }
                    return Err(VdevError::InvalidOffset(off));
                }
            }
        }
        let pos = self.ranges.partition_point(|&(b, _)| b <= addr);
        let idx = pos.checked_sub(1).ok_or(VdevError::NotFound)?;
        let (base, len) = self.ranges[idx];
        let off = addr - base;
        if off < len {
            if size_u64 <= len - off {
                self.last_hit = Some(idx);
                Ok((idx, off))
            } else {
                Err(VdevError::InvalidOffset(off))
            }
        } else {
            Err(VdevError::NotFound)
        }
    }

    /// Dispatches a trapped guest MMIO read at `ipa`.
    #[inline]
    pub fn dispatch_read(&mut self, ipa: GuestPhysAddr, size: u8) -> Result<u64, VdevError> {
        let (idx, off) = self.find_device_idx(ipa.as_u64(), size)?;
        self.devices[idx].read(off, size)
    }

    /// Dispatches a trapped guest MMIO write at `ipa`.
    #[inline]
    pub fn dispatch_write(
        &mut self,
        ipa: GuestPhysAddr,
        size: u8,
        val: u64,
    ) -> Result<(), VdevError> {
        let (idx, off) = self.find_device_idx(ipa.as_u64(), size)?;
        self.devices[idx].write(off, size, val)
    }

    /// Returns mutable access to the first [`Vpl011`] UART device on this bus.
    pub fn pl011_mut(&mut self) -> Option<&mut Vpl011> {
        self.devices.iter_mut().find_map(|s| match s {
            VdevSlot::Pl011(u) => Some(u),
            _ => None,
        })
    }

    /// Returns immutable access to the first [`Vpl011`] UART device on this bus.
    pub fn pl011(&self) -> Option<&Vpl011> {
        self.devices.iter().find_map(|s| match s {
            VdevSlot::Pl011(u) => Some(u),
            _ => None,
        })
    }

    /// Returns mutable access to the [`Vsyscfg`] mediator on this bus.
    pub fn vsyscfg_mut(&mut self) -> Option<&mut Vsyscfg> {
        self.devices.iter_mut().find_map(|s| match s {
            VdevSlot::Syscfg(v) => Some(v),
            _ => None,
        })
    }

    /// Returns mutable access to the [`Vpci`] ECAM controller on this bus.
    pub fn vpci_mut(&mut self) -> Option<&mut Vpci> {
        self.devices.iter_mut().find_map(|s| match s {
            VdevSlot::PciEcam(p) => Some(p),
            _ => None,
        })
    }

    /// Iterates mutably over all [`IvshmemDevice`] endpoints on this bus.
    pub fn ivshmem_devices_mut(&mut self) -> impl Iterator<Item = &mut IvshmemDevice> {
        self.devices.iter_mut().filter_map(|s| match s {
            VdevSlot::Ivshmem(i) => Some(i),
            _ => None,
        })
    }

    /// A guest trap may have queued a notification or unmasked a latched vector.
    pub fn has_pending_ivshmem(&self) -> bool {
        self.devices.iter().any(|slot| {
            matches!(slot, VdevSlot::Ivshmem(dev)
                if !dev.pending_doorbells.is_empty() || dev.deferred & !dev.int_mask != 0)
        })
    }

    /// Iterates mutably over all [`VirtioMmioTrap`] devices on this bus.
    pub fn virtio_traps_mut(&mut self) -> impl Iterator<Item = &mut VirtioMmioTrap> {
        self.devices.iter_mut().filter_map(|s| match s {
            VdevSlot::VirtioTrap(t) => Some(t),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests;
