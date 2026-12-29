// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Typed architectural primitives for Taichu.
//!
//! Eliminates untyped `u64` confusion between Physical Addresses (`PhysAddr`),
//! Hypervisor Virtual Addresses (`VirtAddr`), and Guest Intermediate Physical
//! Addresses (`GuestPhysAddr`), as well as VM, vCPU, and IRQ identifiers.

use core::fmt;

/// Standard 4 KiB page size in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Log2 of [`PAGE_SIZE`].
pub const PAGE_SHIFT: usize = 12;

/// Bitmask for page-offset bits (`0xFFF`).
pub const PAGE_MASK: u64 = (PAGE_SIZE as u64) - 1;

/// Macro generating strongly-typed address newtypes with checked alignment and offset arithmetic.
macro_rules! impl_addr_type {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        #[repr(transparent)]
        pub struct $name(pub u64);

        impl $name {
            /// Zero address constant.
            pub const ZERO: Self = Self(0);

            /// Creates a new address from a raw `u64`.
            #[inline]
            pub const fn new(addr: u64) -> Self {
                Self(addr)
            }

            /// Returns the raw `u64` value.
            #[inline]
            pub const fn as_u64(self) -> u64 {
                self.0
            }

            /// Converts the address to `usize`, returning `None` if it does not fit.
            #[inline]
            pub const fn as_usize(self) -> Option<usize> {
                if self.0 <= usize::MAX as u64 {
                    Some(self.0 as usize)
                } else {
                    None
                }
            }

            /// Returns `true` if the address is zero.
            #[inline]
            pub const fn is_null(self) -> bool {
                self.0 == 0
            }

            /// Returns `true` if `self` is aligned to `align` (must be a non-zero power of two).
            #[inline]
            pub const fn is_aligned(self, align: u64) -> bool {
                align.is_power_of_two() && (self.0 & (align - 1)) == 0
            }

            /// Returns `true` if `self` is aligned to a 4 KiB page boundary.
            #[inline]
            pub const fn is_page_aligned(self) -> bool {
                (self.0 & PAGE_MASK) == 0
            }

            /// Returns the offset within the 4 KiB page.
            #[inline]
            pub const fn page_offset(self) -> u64 {
                self.0 & PAGE_MASK
            }

            /// Returns the 4 KiB page frame / page number (`addr >> 12`).
            #[inline]
            pub const fn page_number(self) -> u64 {
                self.0 >> PAGE_SHIFT
            }

            /// Constructs an address from a 4 KiB page number (`pfn << 12`), returning `None` on overflow.
            #[inline]
            pub const fn from_page_number(pfn: u64) -> Option<Self> {
                if pfn > (u64::MAX >> PAGE_SHIFT) {
                    None
                } else {
                    Some(Self(pfn << PAGE_SHIFT))
                }
            }

            /// Aligns `self` down to `align` (returns `None` if `align` is not a power of two).
            #[inline]
            pub const fn align_down(self, align: u64) -> Option<Self> {
                if !align.is_power_of_two() {
                    return None;
                }
                Some(Self(self.0 & !(align - 1)))
            }

            /// Aligns `self` up to `align` (returns `None` on overflow or non-power-of-two `align`).
            #[inline]
            pub const fn align_up(self, align: u64) -> Option<Self> {
                if !align.is_power_of_two() {
                    return None;
                }
                let mask = align - 1;
                match self.0.checked_add(mask) {
                    Some(sum) => Some(Self(sum & !mask)),
                    None => None,
                }
            }

            /// Aligns `self` down to the containing 4 KiB page boundary.
            #[inline]
            pub const fn align_down_page(self) -> Self {
                Self(self.0 & !PAGE_MASK)
            }

            /// Aligns `self` up to the next 4 KiB page boundary, returning `None` on overflow.
            #[inline]
            pub const fn align_up_page(self) -> Option<Self> {
                self.align_up(PAGE_SIZE as u64)
            }

            /// Checked addition with a byte offset.
            #[inline]
            pub const fn checked_add(self, offset: u64) -> Option<Self> {
                match self.0.checked_add(offset) {
                    Some(val) => Some(Self(val)),
                    None => None,
                }
            }

            /// Checked subtraction of a byte offset.
            #[inline]
            pub const fn checked_sub(self, offset: u64) -> Option<Self> {
                match self.0.checked_sub(offset) {
                    Some(val) => Some(Self(val)),
                    None => None,
                }
            }

            /// Computes `self - base`, returning `None` if `self < base`.
            #[inline]
            pub const fn checked_offset_from(self, base: Self) -> Option<u64> {
                self.0.checked_sub(base.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({:#018x})", stringify!($name), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{:#018x}", self.0)
            }
        }

        impl fmt::LowerHex for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::LowerHex::fmt(&self.0, f)
            }
        }

        impl fmt::UpperHex for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::UpperHex::fmt(&self.0, f)
            }
        }
    };
}

impl_addr_type!(
    PhysAddr,
    "Host Physical Address (PA) in the EL2 physical address space."
);
impl_addr_type!(
    VirtAddr,
    "Hypervisor Virtual Address (VA) in the EL2 Stage-1 virtual address space."
);
impl_addr_type!(
    GuestPhysAddr,
    "Guest Intermediate Physical Address (IPA) translated via EL2 Stage-2 tables."
);

/// Virtual Machine Identifier (VMID).
///
/// `VmId(0)` is reserved for the hypervisor / Stage-2 disabled context; guest VMs
/// typically use `VmId(1)` (Dom0) and upward.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct VmId(pub u16);

impl VmId {
    /// Reserved VMID for hypervisor identity / non-guest context.
    pub const HYPERVISOR: Self = Self(0);
    /// Conventional VMID for the primary privileged service domain (Dom0).
    pub const DOM0: Self = Self(1);

    /// Creates a new [`VmId`].
    #[inline]
    pub const fn new(id: u16) -> Self {
        Self(id)
    }

    /// Returns the raw `u16` VMID.
    #[inline]
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    /// Returns the VMID as `usize` for array indexing.
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Debug for VmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VmId({})", self.0)
    }
}

impl fmt::Display for VmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VM#{}", self.0)
    }
}

/// Virtual CPU Identifier within a VM.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct VcpuId(pub u16);

impl VcpuId {
    /// Primary boot vCPU of a VM.
    pub const BSP: Self = Self(0);

    /// Creates a new [`VcpuId`].
    #[inline]
    pub const fn new(id: u16) -> Self {
        Self(id)
    }

    /// Returns the raw `u16` vCPU ID.
    #[inline]
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    /// Returns the vCPU ID as `usize` for array indexing.
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Debug for VcpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VcpuId({})", self.0)
    }
}

impl fmt::Display for VcpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vCPU#{}", self.0)
    }
}

/// ARM GIC Interrupt Identifier (INTID).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct IrqId(pub u32);

impl IrqId {
    /// First PPI INTID (16).
    pub const PPI_START: u32 = 16;
    /// First SPI INTID (32).
    pub const SPI_START: u32 = 32;
    /// Maximum standard SPI INTID (1019).
    pub const SPI_MAX: u32 = 1019;
    /// Spurious INTID (1023).
    pub const SPURIOUS: Self = Self(1023);
    /// First LPI INTID (8192).
    pub const LPI_START: u32 = 8192;

    /// Creates a new [`IrqId`].
    #[inline]
    pub const fn new(intid: u32) -> Self {
        Self(intid)
    }

    /// Creates an SGI [`IrqId`] if `id < 16`.
    #[inline]
    pub const fn sgi(id: u32) -> Option<Self> {
        if id < Self::PPI_START {
            Some(Self(id))
        } else {
            None
        }
    }

    /// Creates a PPI [`IrqId`] from a 0-based PPI index (`0..16` -> INTID `16..32`).
    #[inline]
    pub const fn ppi(ppi_index: u32) -> Option<Self> {
        if ppi_index < 16 {
            Some(Self(Self::PPI_START + ppi_index))
        } else {
            None
        }
    }

    /// Creates an SPI [`IrqId`] from a 0-based SPI offset (`0..988` -> INTID `32..1020`).
    #[inline]
    pub const fn spi(spi_index: u32) -> Option<Self> {
        if spi_index <= Self::SPI_MAX - Self::SPI_START {
            Some(Self(Self::SPI_START + spi_index))
        } else {
            None
        }
    }

    /// Returns the raw `u32` INTID.
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the INTID as `usize`.
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    /// Returns `true` if this is a Software Generated Interrupt (`0..=15`).
    #[inline]
    pub const fn is_sgi(self) -> bool {
        self.0 < Self::PPI_START
    }

    /// Returns `true` if this is a Private Peripheral Interrupt (`16..=31`).
    #[inline]
    pub const fn is_ppi(self) -> bool {
        self.0 >= Self::PPI_START && self.0 < Self::SPI_START
    }

    /// Returns `true` if this is a per-PE private interrupt (SGI or PPI, `< 32`).
    #[inline]
    pub const fn is_private(self) -> bool {
        self.0 < Self::SPI_START
    }

    /// Returns `true` if this is a Shared Peripheral Interrupt (`32..=1019`).
    #[inline]
    pub const fn is_spi(self) -> bool {
        self.0 >= Self::SPI_START && self.0 <= Self::SPI_MAX
    }

    /// Returns `true` if this is a Locality-specific Peripheral Interrupt (`>= 8192`).
    #[inline]
    pub const fn is_lpi(self) -> bool {
        self.0 >= Self::LPI_START
    }

    /// Returns `true` if this is a special / spurious INTID (`1020..=1023`).
    #[inline]
    pub const fn is_special(self) -> bool {
        self.0 >= 1020 && self.0 <= 1023
    }
}

impl fmt::Debug for IrqId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IrqId({})", self.0)
    }
}

impl fmt::Display for IrqId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IRQ#{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr_alignment_and_checked_arithmetic() {
        let pa = PhysAddr::new(0x4000_1234);
        assert!(!pa.is_page_aligned());
        assert_eq!(pa.page_offset(), 0x234);
        assert_eq!(pa.page_number(), 0x4_0001);
        assert_eq!(pa.align_down_page(), PhysAddr::new(0x4000_1000));
        assert_eq!(pa.align_up_page(), Some(PhysAddr::new(0x4000_2000)));
        assert_eq!(
            PhysAddr::new(0x4000_1000).align_up_page(),
            Some(PhysAddr::new(0x4000_1000))
        );
        assert_eq!(pa.align_up(3), None);
        assert_eq!(pa.align_down(0), None);

        let max = PhysAddr::new(u64::MAX - 100);
        assert_eq!(max.align_up_page(), None);
        assert_eq!(max.checked_add(101), None);
        assert_eq!(max.checked_add(100), Some(PhysAddr::new(u64::MAX)));

        let base = GuestPhysAddr::new(0x8000_0000);
        let top = base.checked_add(0x2000).unwrap();
        assert_eq!(top.checked_offset_from(base), Some(0x2000));
        assert_eq!(base.checked_offset_from(top), None);
        assert_eq!(
            top.checked_sub(0x3000),
            Some(GuestPhysAddr::new(0x7FFF_F000))
        );
        assert_eq!(base.checked_sub(0x8000_0001), None);
        assert_eq!(VirtAddr::from_page_number(1), Some(VirtAddr::new(4096)));
        assert_eq!(VirtAddr::from_page_number(u64::MAX), None);
    }

    #[test]
    fn irq_id_classification() {
        assert!(IrqId::sgi(0).unwrap().is_sgi());
        assert!(IrqId::sgi(15).unwrap().is_private());
        assert!(IrqId::sgi(16).is_none());

        let ppi = IrqId::ppi(11).unwrap();
        assert_eq!(ppi.as_u32(), 27);
        assert!(ppi.is_ppi());
        assert!(ppi.is_private());
        assert!(!ppi.is_spi());

        let spi = IrqId::spi(1).unwrap();
        assert_eq!(spi.as_u32(), 33);
        assert!(spi.is_spi());
        assert!(!spi.is_private());
        assert_eq!(IrqId::spi(987), Some(IrqId::new(1019)));
        assert!(IrqId::spi(988).is_none());
        assert!(IrqId::spi(1000).is_none());
        // Guard against u32 wrap-around near u32::MAX
        assert!(IrqId::spi(u32::MAX).is_none());
        assert!(IrqId::spi(u32::MAX - IrqId::SPI_START + 1).is_none());

        assert!(IrqId::SPURIOUS.is_special());
        assert!(IrqId::new(8192).is_lpi());
    }

    #[test]
    fn addr_u64_max_overflow_edges() {
        let top = PhysAddr::new(u64::MAX);
        assert_eq!(top.align_up(2), None);
        assert_eq!(top.align_up(1u64 << 63), None);
        assert_eq!(top.checked_add(1), None);
        assert_eq!(top.align_down(1u64 << 63), Some(PhysAddr::new(1u64 << 63)));

        let high_aligned = GuestPhysAddr::new(1u64 << 63);
        assert_eq!(high_aligned.align_up(1u64 << 63), Some(high_aligned));
        assert_eq!(
            GuestPhysAddr::new((1u64 << 63) + 1).align_up(1u64 << 63),
            None
        );
    }
}
