// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARMv8-A 4 KiB-granule Stage-1 (EL2) and Stage-2 (IPA -> PA) Page Table Engine.
//!
//! Hardware-independent via [`FrameAllocator`] and [`TlbInvalidator`] traits so every
//! mapping, unmapping, block-splitting, translation, and frame-reclamation path is
//! thoroughly unit-tested on `x86_64` hosts using a safe mock allocator.

use core::fmt;

use crate::sysreg::{
    dsb_ish, mair_el2, tlbi_alle2is, tlbi_stage2_ipa_scoped, tlbi_stage2_range_scoped,
    tlbi_stage2_vm_scoped, tlbi_vae2is, tlbi_vae2is_range,
};
use crate::types::{GuestPhysAddr, PhysAddr, VirtAddr, VmId, PAGE_SIZE};

/// Number of 64-bit entries in a 4 KiB translation table (`512 * 8 = 4096`).
pub const ENTRIES_PER_TABLE: usize = 512;

/// 1 GiB block size (L1 entry with 4 KiB granule).
pub const SIZE_1G: u64 = 1 << 30;
/// 2 MiB block size (L2 entry with 4 KiB granule).
pub const SIZE_2M: u64 = 1 << 21;
/// 4 KiB page size (L3 entry with 4 KiB granule).
pub const SIZE_4K: u64 = PAGE_SIZE as u64;

const DESC_VALID: u64 = 1 << 0;
const DESC_TABLE_OR_PAGE: u64 = 1 << 1;
const DESC_ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;
const DESC_AF: u64 = 1 << 10;
const DESC_XN: u64 = 1 << 54;

/// A single 4 KiB-aligned translation table of 512 64-bit descriptors.
#[repr(C, align(4096))]
#[derive(Clone)]
pub struct PageTable {
    /// Raw 64-bit VMSAv8-64 descriptors.
    pub entries: [u64; ENTRIES_PER_TABLE],
}

impl Default for PageTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PageTable {
    /// Creates an empty (all-invalid) page table.
    pub const fn new() -> Self {
        Self {
            entries: [0u64; ENTRIES_PER_TABLE],
        }
    }

    /// Zeroes all 512 descriptors.
    pub fn clear(&mut self) {
        self.entries.fill(0);
    }

    /// Returns `true` if every descriptor in this table is invalid (`0`).
    #[inline]
    pub fn is_empty(&self) -> bool {
        for chunk in self.entries.chunks_exact(8) {
            let any = chunk[0]
                | chunk[1]
                | chunk[2]
                | chunk[3]
                | chunk[4]
                | chunk[5]
                | chunk[6]
                | chunk[7];
            if (any & DESC_VALID) != 0 {
                return false;
            }
        }
        true
    }
}

/// Errors returned by Stage-1 or Stage-2 page table operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmuError {
    /// Input address or size is not aligned to at least 4 KiB, or `size == 0`.
    UnalignedOrEmpty,
    /// Address arithmetic overflowed `u64` or exceeded the configured VA/IPA bit width.
    AddressOverflow,
    /// The VMID does not fit in the target CPU's VMID field.
    VmidOverflow,
    /// [`FrameAllocator::alloc_frame`] returned `None`.
    OutOfFrames,
    /// Attempted to map over an already-mapped region without unmapping first.
    AlreadyMapped,
    /// Attempted to unmap an address range that is not mapped.
    NotMapped,
}

impl fmt::Display for MmuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnalignedOrEmpty => write!(f, "unaligned address or zero size"),
            Self::AddressOverflow => write!(f, "address overflow or unsupported address width"),
            Self::VmidOverflow => write!(f, "VMID exceeds hardware width"),
            Self::OutOfFrames => write!(f, "frame allocator exhausted"),
            Self::AlreadyMapped => write!(f, "region already mapped"),
            Self::NotMapped => write!(f, "region not mapped"),
        }
    }
}

/// Hardware-independent physical frame allocator and page-table memory accessor.
///
/// Implementing [`table_ref`](Self::table_ref) and [`table_mut`](Self::table_mut) on the
/// allocator allows host unit tests to back physical frames with safe Rust arrays, while
/// bare-metal EL2 hypervisor code maps `PhysAddr` directly via identity or linear offset.
pub trait FrameAllocator {
    /// Allocates one zeroed 4 KiB physical frame.
    fn alloc_frame(&mut self) -> Option<PhysAddr>;

    /// Frees one 4 KiB physical frame previously allocated by this allocator.
    ///
    /// # Safety
    /// Caller must ensure `pa` is no longer referenced by any active page table or TLB entry.
    unsafe fn dealloc_frame(&mut self, pa: PhysAddr);

    /// Returns an immutable reference to the [`PageTable`] stored at `table_pa`.
    fn table_ref(&self, table_pa: PhysAddr) -> &PageTable;

    /// Returns a mutable reference to the [`PageTable`] stored at `table_pa`.
    fn table_mut(&mut self, table_pa: PhysAddr) -> &mut PageTable;
}

/// Bare-metal EL2 identity-mapped [`PageTable`] accessor helper.
///
/// # Safety
/// `table_pa` must be a valid, 4 KiB-aligned, mapped physical address of a [`PageTable`]
/// with no aliasing mutable references.
#[inline]
pub unsafe fn identity_table_ref<'a>(table_pa: PhysAddr) -> &'a PageTable {
    // SAFETY: Caller guarantees valid mapped 4 KiB-aligned PageTable at `table_pa`.
    unsafe { &*(table_pa.as_u64() as usize as *const PageTable) }
}

/// Bare-metal EL2 identity-mapped mutable [`PageTable`] accessor helper.
///
/// # Safety
/// `table_pa` must be a valid, 4 KiB-aligned, mapped physical address of a [`PageTable`]
/// with exclusive access.
#[inline]
pub unsafe fn identity_table_mut<'a>(table_pa: PhysAddr) -> &'a mut PageTable {
    // SAFETY: Caller guarantees exclusive valid mapped 4 KiB-aligned PageTable at `table_pa`.
    unsafe { &mut *(table_pa.as_u64() as usize as *mut PageTable) }
}

/// Page count threshold below which unmaps issue targeted `tlbi vae2is` / `tlbi ipas2e1is`
/// instead of a full `tlbi alle2is` / `tlbi vmalls12e1is`.
pub const TARGETED_TLBI_MAX_PAGES: u64 = 16;

/// TLB invalidation hook so page table unmaps/updates are testable on host and execute
/// architectural `tlbi` barriers on AArch64 hardware. For live tables each operation
/// must publish descriptor changes and wait for completion across all CPU walkers
/// before returning. A no-op implementation is only valid for offline tables.
pub trait TlbInvalidator {
    /// Invalidates EL2 Stage-1 TLB entries (`tlbi alle2is`).
    fn invalidate_el2_stage1(&mut self);
    /// Invalidates Stage-1 & Stage-2 TLB entries for `vmid` (`tlbi vmalls12e1is`).
    fn invalidate_stage2_vm(&mut self, vmid: VmId);

    /// Invalidates an EL2 Stage-1 VA range, defaulting to full invalidation.
    #[inline]
    fn invalidate_el2_stage1_range(&mut self, va: VirtAddr, size: u64) {
        let _ = (va, size);
        self.invalidate_el2_stage1();
    }

    /// Invalidates a Stage-2 IPA range for `vmid`, defaulting to full VMID invalidation.
    #[inline]
    fn invalidate_stage2_range(&mut self, vmid: VmId, ipa: GuestPhysAddr, size: u64) {
        let _ = (ipa, size);
        self.invalidate_stage2_vm(vmid);
    }

    /// Break-Before-Make TLB invalidation invoked after clearing a live Stage-1 block
    /// descriptor and before installing its replacement table descriptor.
    #[inline]
    fn invalidate_el2_stage1_bbm(&mut self, va: VirtAddr) {
        let _ = va;
        self.invalidate_el2_stage1();
    }

    /// Break-Before-Make Stage-2 TLB invalidation invoked after clearing a live Stage-2 block
    /// descriptor and before installing its replacement table descriptor.
    #[inline]
    fn invalidate_stage2_bbm(&mut self, vmid: VmId, ipa: GuestPhysAddr) {
        let _ = ipa;
        self.invalidate_stage2_vm(vmid);
    }
}

/// Computes `(aligned_start, page_count)` for targeted per-page TLB invalidation.
///
/// - Returns `Some((0, 0))` when `size == 0` (nothing to invalidate).
/// - Returns `Some((aligned_start, pages))` when `1 <= pages <= TARGETED_TLBI_MAX_PAGES`.
/// - Returns `None` when `addr + (size - 1)` overflows `u64` or spans `> TARGETED_TLBI_MAX_PAGES`,
///   signaling the caller to fall back to a full TLB invalidation.
#[inline]
pub const fn targeted_tlbi_page_range(addr: u64, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return Some((0, 0));
    }
    let Some(end_incl) = addr.checked_add(size - 1) else {
        return None;
    };
    let start_page = addr >> 12;
    let end_page = end_incl >> 12;
    let pages = (end_page - start_page) + 1;
    if pages <= TARGETED_TLBI_MAX_PAGES {
        Some((start_page << 12, pages))
    } else {
        None
    }
}

/// Production ARMv8-A TLB invalidator issuing targeted `tlbi vae2is` / `tlbi ipas2e1is` for
/// small ranges (`<= 16` pages) and global `tlbi alle2is` / `tlbi vmalls12e1is` otherwise,
/// with VMID-scoped Stage-2 invalidation and Break-Before-Make block split support.
#[derive(Debug, Default, Clone, Copy)]
pub struct HardwareTlbInvalidator;

impl TlbInvalidator for HardwareTlbInvalidator {
    #[inline]
    fn invalidate_el2_stage1(&mut self) {
        tlbi_alle2is();
    }

    #[inline]
    fn invalidate_stage2_vm(&mut self, vmid: VmId) {
        tlbi_stage2_vm_scoped(vmid.as_u16());
    }

    #[inline]
    fn invalidate_el2_stage1_range(&mut self, va: VirtAddr, size: u64) {
        match targeted_tlbi_page_range(va.as_u64(), size) {
            Some((_, 0)) => {}
            Some((start, pages)) => tlbi_vae2is_range(start, pages),
            None => tlbi_alle2is(),
        }
    }

    #[inline]
    fn invalidate_stage2_range(&mut self, vmid: VmId, ipa: GuestPhysAddr, size: u64) {
        match targeted_tlbi_page_range(ipa.as_u64(), size) {
            Some((_, 0)) => {}
            Some((start, pages)) => tlbi_stage2_range_scoped(vmid.as_u16(), start, pages),
            None => tlbi_stage2_vm_scoped(vmid.as_u16()),
        }
    }

    #[inline]
    fn invalidate_el2_stage1_bbm(&mut self, va: VirtAddr) {
        tlbi_vae2is(va.as_u64());
    }

    #[inline]
    fn invalidate_stage2_bbm(&mut self, vmid: VmId, ipa: GuestPhysAddr) {
        tlbi_stage2_ipa_scoped(vmid.as_u16(), ipa.as_u64());
    }
}

/// Configured translation address width for 4 KiB granule tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableLevels {
    /// 3-level walk (`L1 -> L2 -> L3`), covering 39-bit address space (512 GiB).
    Level3_39Bit,
    /// 4-level walk (`L0 -> L1 -> L2 -> L3`), covering 48-bit address space (256 TiB).
    Level4_48Bit,
}

impl TableLevels {
    /// Width of the input address (EL2 VA or guest IPA) covered by this root.
    pub const fn address_bits(self) -> u8 {
        match self {
            Self::Level3_39Bit => 39,
            Self::Level4_48Bit => 48,
        }
    }

    #[inline]
    const fn start_level(self) -> usize {
        match self {
            Self::Level4_48Bit => 0,
            Self::Level3_39Bit => 1,
        }
    }

    #[inline]
    const fn max_addr(self) -> u64 {
        1u64 << self.address_bits()
    }
}

/// ARMv8-A Shareability field (`SH[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Shareability {
    /// Non-shareable (`0b00`, used for Device memory).
    NonShareable = 0b00,
    /// Outer Shareable (`0b10`).
    OuterShareable = 0b10,
    /// Inner Shareable (`0b11`, standard for Normal SMP memory).
    InnerShareable = 0b11,
}

impl Shareability {
    const fn from_bits(bits: u64) -> Self {
        match bits & 0b11 {
            0b10 => Self::OuterShareable,
            0b11 => Self::InnerShareable,
            _ => Self::NonShareable,
        }
    }
}

// ============================================================================
// Stage-1 EL2 Page Table
// ============================================================================

/// Stage-1 EL2 memory type matching [`crate::sysreg::mair_el2`] slot indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Stage1MemType {
    /// Device-nGnRnE (MAIR index 0).
    DeviceNGnRnE = mair_el2::IDX_DEVICE_NGNRNE,
    /// Device-nGnRE (MAIR index 1).
    DeviceNGnRE = mair_el2::IDX_DEVICE_NGNRE,
    /// Normal Non-Cacheable (MAIR index 2).
    NormalNc = mair_el2::IDX_NORMAL_NC,
    /// Normal Write-Through (MAIR index 3).
    NormalWt = mair_el2::IDX_NORMAL_WT,
    /// Normal Write-Back Read/Write-Allocate (MAIR index 4).
    NormalWbWa = mair_el2::IDX_NORMAL_WB_WA,
}

impl Stage1MemType {
    const fn from_idx(idx: u64) -> Self {
        match idx & 0b111 {
            mair_el2::IDX_DEVICE_NGNRNE => Self::DeviceNGnRnE,
            mair_el2::IDX_DEVICE_NGNRE => Self::DeviceNGnRE,
            mair_el2::IDX_NORMAL_NC => Self::NormalNc,
            mair_el2::IDX_NORMAL_WT => Self::NormalWt,
            _ => Self::NormalWbWa,
        }
    }
}

/// Stage-1 EL2 access permissions (`AP[2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage1Access {
    /// Read-Write at EL2.
    ReadWrite,
    /// Read-Only at EL2.
    ReadOnly,
}

/// Stage-1 EL2 leaf descriptor attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage1Attr {
    /// Memory type (MAIR index).
    pub mem_type: Stage1MemType,
    /// Read/Write permission.
    pub access: Stage1Access,
    /// Execute-Never (`true` = non-executable).
    pub xn: bool,
    /// Shareability domain.
    pub sh: Shareability,
    /// Access Flag (`true` avoids software AF fault).
    pub af: bool,
}

impl Stage1Attr {
    /// Normal Write-Back Read/Write-Allocate Inner-Shareable Read-Write executable memory.
    pub const NORMAL_RWX: Self = Self {
        mem_type: Stage1MemType::NormalWbWa,
        access: Stage1Access::ReadWrite,
        xn: false,
        sh: Shareability::InnerShareable,
        af: true,
    };

    /// Normal Write-Back Read/Write-Allocate Inner-Shareable Read-Write Non-Execute memory.
    pub const NORMAL_RW: Self = Self {
        mem_type: Stage1MemType::NormalWbWa,
        access: Stage1Access::ReadWrite,
        xn: true,
        sh: Shareability::InnerShareable,
        af: true,
    };

    /// Normal Write-Back Read/Write-Allocate Inner-Shareable Read-Only Executable memory (`.text`).
    pub const NORMAL_RX: Self = Self {
        mem_type: Stage1MemType::NormalWbWa,
        access: Stage1Access::ReadOnly,
        xn: false,
        sh: Shareability::InnerShareable,
        af: true,
    };

    /// Normal Write-Back Read/Write-Allocate Inner-Shareable Read-Only Data (`.rodata`).
    pub const NORMAL_RO: Self = Self {
        mem_type: Stage1MemType::NormalWbWa,
        access: Stage1Access::ReadOnly,
        xn: true,
        sh: Shareability::InnerShareable,
        af: true,
    };

    /// Device-nGnRnE Non-Shareable Read-Write Non-Execute memory (MMIO).
    pub const DEVICE_RW: Self = Self {
        mem_type: Stage1MemType::DeviceNGnRnE,
        access: Stage1Access::ReadWrite,
        xn: true,
        sh: Shareability::NonShareable,
        af: true,
    };

    /// Encodes lower and upper Stage-1 leaf attributes (`bits [11:2]` and `[63:50]`).
    #[inline(always)]
    pub const fn encode_leaf(self, pa: PhysAddr, is_page_l3: bool) -> u64 {
        let type_bit = if is_page_l3 { DESC_TABLE_OR_PAGE } else { 0 };
        let ap_bit = match self.access {
            Stage1Access::ReadWrite => 0u64,
            Stage1Access::ReadOnly => 1u64 << 7,
        };
        let af_bit = if self.af { DESC_AF } else { 0 };
        let xn_bit = if self.xn { DESC_XN } else { 0 };
        DESC_VALID
            | type_bit
            | ((self.mem_type as u64 & 0b111) << 2)
            | ap_bit
            | ((self.sh as u64 & 0b11) << 8)
            | af_bit
            | (pa.as_u64() & DESC_ADDR_MASK)
            | xn_bit
    }

    /// Decodes a Stage-1 leaf descriptor into `(PhysAddr, Stage1Attr)`.
    #[inline(always)]
    pub const fn decode_leaf(desc: u64) -> (PhysAddr, Self) {
        let pa = PhysAddr::new(desc & DESC_ADDR_MASK);
        let mem_type = Stage1MemType::from_idx((desc >> 2) & 0b111);
        let access = if (desc & (1 << 7)) != 0 {
            Stage1Access::ReadOnly
        } else {
            Stage1Access::ReadWrite
        };
        let sh = Shareability::from_bits((desc >> 8) & 0b11);
        let af = (desc & DESC_AF) != 0;
        let xn = (desc & DESC_XN) != 0;
        (
            pa,
            Self {
                mem_type,
                access,
                xn,
                sh,
                af,
            },
        )
    }
}

/// Shared 4 KiB translation table core backing both Stage-1 and Stage-2 page tables.
#[derive(Debug)]
struct PageTableCore {
    root_pa: PhysAddr,
    levels: TableLevels,
}

impl PageTableCore {
    fn try_new<A: FrameAllocator>(levels: TableLevels, alloc: &mut A) -> Result<Self, MmuError> {
        let root_pa = alloc_table(alloc)?;
        debug_assert!(alloc.table_ref(root_pa).is_empty());
        Ok(Self { root_pa, levels })
    }

    #[inline]
    fn map_region<A: FrameAllocator>(
        &mut self,
        vaddr: u64,
        paddr: u64,
        size: u64,
        leaf_block_base: u64,
        scope: TlbScope,
        alloc: &mut A,
    ) -> Result<(), MmuError> {
        validate_range_args(vaddr, Some(paddr), size, self.levels.max_addr())?;
        map_region_batched(
            self.root_pa,
            self.levels.start_level(),
            vaddr,
            paddr,
            size,
            leaf_block_base,
            scope,
            alloc,
            &mut MappingTlb,
        )
    }

    #[inline]
    fn unmap_region<A: FrameAllocator>(
        &mut self,
        vaddr: u64,
        size: u64,
        alloc: &mut A,
        scope: TlbScope,
        tlb: &mut dyn TlbInvalidator,
    ) -> Result<(), MmuError> {
        validate_range_args(vaddr, None, size, self.levels.max_addr())?;
        let mut batch = UnmapBatch::new(scope, tlb);
        let res = unmap_range_recursive(
            self.root_pa,
            self.levels.start_level(),
            vaddr,
            vaddr + size,
            alloc,
            Some(&mut batch),
        );
        // A hole or a failed block split may follow an already removed prefix.
        batch.finish(vaddr, size, alloc);
        res
    }

    #[inline(always)]
    fn translate_raw<A: FrameAllocator>(&self, vaddr: u64, alloc: &A) -> Option<(u64, u64)> {
        let mut table_pa = self.root_pa;
        if matches!(self.levels, TableLevels::Level4_48Bit) {
            if vaddr >= (1u64 << 48) {
                return None;
            }
            let d0 = alloc.table_ref(table_pa).entries[((vaddr >> 39) & 0x1FF) as usize];
            if (d0 & (DESC_VALID | DESC_TABLE_OR_PAGE)) != (DESC_VALID | DESC_TABLE_OR_PAGE) {
                return None;
            }
            table_pa = PhysAddr::new(d0 & DESC_ADDR_MASK);
        } else if vaddr >= (1u64 << 39) {
            return None;
        }

        // L1: 1 GiB block or L2 table
        let d1 = alloc.table_ref(table_pa).entries[((vaddr >> 30) & 0x1FF) as usize];
        if (d1 & DESC_VALID) == 0 {
            return None;
        }
        if (d1 & DESC_TABLE_OR_PAGE) == 0 {
            return Some((d1, vaddr & (SIZE_1G - 1)));
        }
        table_pa = PhysAddr::new(d1 & DESC_ADDR_MASK);

        // L2: 2 MiB block or L3 table
        let d2 = alloc.table_ref(table_pa).entries[((vaddr >> 21) & 0x1FF) as usize];
        if (d2 & DESC_VALID) == 0 {
            return None;
        }
        if (d2 & DESC_TABLE_OR_PAGE) == 0 {
            return Some((d2, vaddr & (SIZE_2M - 1)));
        }
        table_pa = PhysAddr::new(d2 & DESC_ADDR_MASK);

        // L3: 4 KiB page (bit 1 must be 1)
        let d3 = alloc.table_ref(table_pa).entries[((vaddr >> 12) & 0x1FF) as usize];
        if (d3 & (DESC_VALID | DESC_TABLE_OR_PAGE)) == (DESC_VALID | DESC_TABLE_OR_PAGE) {
            Some((d3, vaddr & (SIZE_4K - 1)))
        } else {
            None
        }
    }
}

/// 4 KiB-granule EL2 Stage-1 page table manager.
#[derive(Debug)]
pub struct Stage1PageTable {
    core: PageTableCore,
}

impl Stage1PageTable {
    /// Allocates a new zeroed root table from `alloc`.
    pub fn try_new<A: FrameAllocator>(
        levels: TableLevels,
        alloc: &mut A,
    ) -> Result<Self, MmuError> {
        Ok(Self {
            core: PageTableCore::try_new(levels, alloc)?,
        })
    }

    /// Wraps an already-allocated root table physical address.
    ///
    /// # Safety
    /// `root_pa` must identify a valid tree matching `levels`. Each table must be
    /// uniquely owned, reachable exactly once and allocated by the allocator used
    /// for subsequent operations. Use 4 KiB aligned table PAs and the same 48-bit
    /// descriptor format as this module, without contiguous hints or LPA2.
    pub const unsafe fn from_raw(root_pa: PhysAddr, levels: TableLevels) -> Self {
        Self {
            core: PageTableCore { root_pa, levels },
        }
    }

    /// Returns the root table physical address (`TTBR0_EL2` base).
    #[inline]
    pub const fn root_pa(&self) -> PhysAddr {
        self.core.root_pa
    }

    /// Returns the configured translation levels.
    #[inline]
    pub const fn levels(&self) -> TableLevels {
        self.core.levels
    }

    /// Maps `[va, va + size)` to `[pa, pa + size)` with `attr`, automatically selecting
    /// 1 GiB blocks (L1), 2 MiB blocks (L2), and 4 KiB pages (L3) where aligned and
    /// batch-filling consecutive entries per translation table without re-walking from root.
    pub fn map_region<A: FrameAllocator>(
        &mut self,
        va: VirtAddr,
        pa: PhysAddr,
        size: u64,
        attr: Stage1Attr,
        alloc: &mut A,
    ) -> Result<(), MmuError> {
        self.core.map_region(
            va.as_u64(),
            pa.as_u64(),
            size,
            attr.encode_leaf(PhysAddr::ZERO, false),
            TlbScope::El2,
            alloc,
        )
    }

    /// Unmaps `[va, va + size)` (splitting 1 GiB / 2 MiB blocks with Break-Before-Make if
    /// partially unmapped), reclaims empty intermediate tables, and invokes targeted or full
    /// Stage-1 TLB invalidation. A failed split can leave a prefix unmapped.
    /// All changes are invalidated before returning, including on error.
    pub fn unmap_region<A: FrameAllocator, T: TlbInvalidator>(
        &mut self,
        va: VirtAddr,
        size: u64,
        alloc: &mut A,
        tlb: &mut T,
    ) -> Result<(), MmuError> {
        self.core
            .unmap_region(va.as_u64(), size, alloc, TlbScope::El2, tlb)
    }

    /// Translates `va` by walking the Stage-1 table, returning `(PhysAddr, Stage1Attr)` if mapped.
    #[inline(always)]
    pub fn translate<A: FrameAllocator>(
        &self,
        va: VirtAddr,
        alloc: &A,
    ) -> Option<(PhysAddr, Stage1Attr)> {
        let (leaf_desc, offset) = self.core.translate_raw(va.as_u64(), alloc)?;
        let (base_pa, attr) = Stage1Attr::decode_leaf(leaf_desc);
        Some((PhysAddr::new(base_pa.as_u64() | offset), attr))
    }
}

// ============================================================================
// Stage-2 IPA -> PA Page Table
// ============================================================================

/// Stage-2 Access Permissions (`S2AP[1:0]`, bits `[7:6]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Stage2Access {
    /// No read/write access (`0b00`).
    None = 0b00,
    /// Read-Only (`0b01`).
    ReadOnly = 0b01,
    /// Write-Only (`0b10`).
    WriteOnly = 0b10,
    /// Read-Write (`0b11`).
    ReadWrite = 0b11,
}

impl Stage2Access {
    const fn from_bits(bits: u64) -> Self {
        match bits & 0b11 {
            0b01 => Self::ReadOnly,
            0b10 => Self::WriteOnly,
            0b11 => Self::ReadWrite,
            _ => Self::None,
        }
    }
}

/// Stage-2 Memory Attribute (`MemAttr[3:0]`, bits `[5:2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Stage2MemAttr {
    /// Device-nGnRnE (`0b0000`).
    DeviceNGnRnE = 0b0000,
    /// Device-nGnRE (`0b0001`).
    DeviceNGnRE = 0b0001,
    /// Device-GRE (`0b0011`).
    DeviceGre = 0b0011,
    /// Normal Inner/Outer Non-Cacheable (`0b0101`).
    NormalNc = 0b0101,
    /// Normal Inner/Outer Write-Through (`0b1010`).
    NormalWt = 0b1010,
    /// Normal Inner/Outer Write-Back Cacheable (`0b1111`).
    NormalWb = 0b1111,
}

impl Stage2MemAttr {
    const fn from_bits(bits: u64) -> Self {
        match bits & 0xF {
            0b0000 => Self::DeviceNGnRnE,
            0b0001 => Self::DeviceNGnRE,
            0b0011 => Self::DeviceGre,
            0b0101 => Self::NormalNc,
            0b1010 => Self::NormalWt,
            _ => Self::NormalWb,
        }
    }
}

/// Stage-2 Execute-Never control (`XN[1:0]`, bits `[54:53]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Stage2Xn {
    /// Executable at both EL1 and EL0 (`0b00`).
    AllowAll = 0b00,
    /// Non-executable at both EL1 and EL0 (`0b10`, sets bit 54 in ARMv8.0).
    NoExecute = 0b10,
}

impl Stage2Xn {
    const fn from_bits(bits: u64) -> Self {
        if (bits & 0b10) != 0 {
            Self::NoExecute
        } else {
            Self::AllowAll
        }
    }
}

/// Stage-2 leaf descriptor attributes (`S2AP`, `MemAttr`, `AF`, `SH`, `XN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage2Attr {
    /// Stage-2 Read/Write access permissions.
    pub s2ap: Stage2Access,
    /// Stage-2 memory attributes (`MemAttr[3:0]`).
    pub mem_attr: Stage2MemAttr,
    /// Access Flag (`AF`, bit 10).
    pub af: bool,
    /// Shareability (`SH[1:0]`).
    pub sh: Shareability,
    /// Execute-Never (`XN[1:0]`).
    pub xn: Stage2Xn,
}

impl Stage2Attr {
    /// Guest RAM: Normal Write-Back, Inner-Shareable, Read-Write, Executable, AF=1.
    pub const GUEST_RAM_RWX: Self = Self {
        s2ap: Stage2Access::ReadWrite,
        mem_attr: Stage2MemAttr::NormalWb,
        af: true,
        sh: Shareability::InnerShareable,
        xn: Stage2Xn::AllowAll,
    };

    /// Writable IVSHMEM shared by peers, never executable.
    pub const GUEST_SHARED_RW: Self = Self {
        xn: Stage2Xn::NoExecute,
        ..Self::GUEST_RAM_RWX
    };

    /// Guest Read-Only / Shared Memory (e.g., IVSHMEM read-only peer): Normal WB, RO, XN, AF=1.
    pub const GUEST_RAM_RO: Self = Self {
        s2ap: Stage2Access::ReadOnly,
        mem_attr: Stage2MemAttr::NormalWb,
        af: true,
        sh: Shareability::InnerShareable,
        xn: Stage2Xn::NoExecute,
    };

    /// Guest Passthrough MMIO: Device-nGnRnE, Non-Shareable, Read-Write, XN, AF=1.
    pub const GUEST_DEVICE_RW: Self = Self {
        s2ap: Stage2Access::ReadWrite,
        mem_attr: Stage2MemAttr::DeviceNGnRnE,
        af: true,
        sh: Shareability::NonShareable,
        xn: Stage2Xn::NoExecute,
    };

    /// Encodes a Stage-2 block (`is_page_l3 = false`) or page (`is_page_l3 = true`) descriptor.
    #[inline(always)]
    pub const fn encode_leaf(self, pa: PhysAddr, is_page_l3: bool) -> u64 {
        let type_bit = if is_page_l3 { DESC_TABLE_OR_PAGE } else { 0 };
        let af_bit = if self.af { DESC_AF } else { 0 };
        DESC_VALID
            | type_bit
            | ((self.mem_attr as u64 & 0xF) << 2)
            | ((self.s2ap as u64 & 0b11) << 6)
            | ((self.sh as u64 & 0b11) << 8)
            | af_bit
            | (pa.as_u64() & DESC_ADDR_MASK)
            | ((self.xn as u64 & 0b11) << 53)
    }

    /// Decodes a Stage-2 leaf descriptor into `(PhysAddr, Stage2Attr)`.
    #[inline(always)]
    pub const fn decode_leaf(desc: u64) -> (PhysAddr, Self) {
        let pa = PhysAddr::new(desc & DESC_ADDR_MASK);
        let mem_attr = Stage2MemAttr::from_bits((desc >> 2) & 0xF);
        let s2ap = Stage2Access::from_bits((desc >> 6) & 0b11);
        let sh = Shareability::from_bits((desc >> 8) & 0b11);
        let af = (desc & DESC_AF) != 0;
        let xn = Stage2Xn::from_bits((desc >> 53) & 0b11);
        (
            pa,
            Self {
                s2ap,
                mem_attr,
                af,
                sh,
                xn,
            },
        )
    }
}

/// 4 KiB-granule Stage-2 (`IPA -> PA`) page table manager for a single VM.
#[derive(Debug)]
pub struct Stage2PageTable {
    vmid: VmId,
    core: PageTableCore,
}

impl Stage2PageTable {
    /// Allocates a new zeroed Stage-2 root table from `alloc` for `vmid`.
    pub fn try_new<A: FrameAllocator>(
        vmid: VmId,
        levels: TableLevels,
        alloc: &mut A,
    ) -> Result<Self, MmuError> {
        Ok(Self {
            vmid,
            core: PageTableCore::try_new(levels, alloc)?,
        })
    }

    /// Wraps an existing Stage-2 root table physical address.
    ///
    /// # Safety
    /// `root_pa` must identify a valid tree matching `levels`. Each table must be
    /// uniquely owned, reachable exactly once and allocated by the allocator used
    /// for subsequent operations. Use 4 KiB aligned table PAs and the same 48-bit
    /// descriptor format as this module, without contiguous hints or LPA2.
    pub const unsafe fn from_raw(vmid: VmId, root_pa: PhysAddr, levels: TableLevels) -> Self {
        Self {
            vmid,
            core: PageTableCore { root_pa, levels },
        }
    }

    /// Returns the VMID associated with this Stage-2 table.
    #[inline]
    pub const fn vmid(&self) -> VmId {
        self.vmid
    }

    /// Returns the configured Stage-2 walk depth and IPA width.
    pub const fn levels(&self) -> TableLevels {
        self.core.levels
    }

    /// Builds the control register for this root on the target CPU. Never truncate
    /// the VMID or select a shorter walk to fit a CPU with a smaller PARange.
    /// A narrow output address size also constrains **every** child table and
    /// leaf PA. Check them before activation, including trees imported via
    /// `from_raw`. Live updates must fit all participating CPUs' PA ranges.
    pub fn vtcr_el2<A: FrameAllocator>(
        &self,
        ps: crate::sysreg::PhysicalAddressSize,
        vmid_16bit: bool,
        alloc: &A,
    ) -> Result<u64, MmuError> {
        let bits = self.levels().address_bits();
        let ps = ps.without_lpa2();
        let limit = 1u64 << ps.bits();
        if bits > ps.bits() || self.root_pa().as_u64() >= limit {
            return Err(MmuError::AddressOverflow);
        }
        if !vmid_16bit && self.vmid.as_u16() > u8::MAX as u16 {
            return Err(MmuError::VmidOverflow);
        }
        if ps.bits() < 48 {
            check_table_outputs(self.root_pa(), self.levels().start_level(), limit, alloc)?;
        }
        Ok(crate::sysreg::vtcr_el2::build_4k(bits, ps, vmid_16bit))
    }

    /// Returns the physical address of the Stage-2 root table.
    #[inline]
    pub const fn root_pa(&self) -> PhysAddr {
        self.core.root_pa
    }

    /// Returns the `VTTBR_EL2` register encoding for this VM.
    #[inline]
    pub const fn vttbr_el2(&self) -> u64 {
        crate::sysreg::encode_vttbr_el2(self.vmid.as_u16(), self.core.root_pa.as_u64())
    }

    /// Maps guest IPA `[ipa, ipa + size)` to host PA `[pa, pa + size)` with `attr`,
    /// batch-filling consecutive entries per L1/L2/L3 table without re-walking from root.
    pub fn map_region<A: FrameAllocator>(
        &mut self,
        ipa: GuestPhysAddr,
        pa: PhysAddr,
        size: u64,
        attr: Stage2Attr,
        alloc: &mut A,
    ) -> Result<(), MmuError> {
        self.core.map_region(
            ipa.as_u64(),
            pa.as_u64(),
            size,
            attr.encode_leaf(PhysAddr::ZERO, false),
            TlbScope::Guest(self.vmid),
            alloc,
        )
    }

    /// Unmaps `[ipa, ipa + size)` (splitting huge blocks with Break-Before-Make if partially
    /// unmapped), reclaims empty intermediate tables, and invokes targeted or full Stage-2
    /// TLB invalidation. A failed split can leave a prefix unmapped.
    /// All changes are invalidated before returning, including on error.
    pub fn unmap_region<A: FrameAllocator, T: TlbInvalidator>(
        &mut self,
        ipa: GuestPhysAddr,
        size: u64,
        alloc: &mut A,
        tlb: &mut T,
    ) -> Result<(), MmuError> {
        self.core
            .unmap_region(ipa.as_u64(), size, alloc, TlbScope::Guest(self.vmid), tlb)
    }

    /// Translates `ipa` through Stage-2 tables, returning `(PhysAddr, Stage2Attr)` if mapped.
    #[inline(always)]
    pub fn translate<A: FrameAllocator>(
        &self,
        ipa: GuestPhysAddr,
        alloc: &A,
    ) -> Option<(PhysAddr, Stage2Attr)> {
        let (leaf_desc, offset) = self.core.translate_raw(ipa.as_u64(), alloc)?;
        let (base_pa, attr) = Stage2Attr::decode_leaf(leaf_desc);
        Some((PhysAddr::new(base_pa.as_u64() | offset), attr))
    }

    /// Releases all translation table frames. Mapped guest memory is owned by the caller.
    ///
    /// # Safety
    /// No CPU or device may walk these tables again. For a table that was active, the caller
    /// must quiesce its users and invalidate cached translations before freeing it.
    pub unsafe fn release<A: FrameAllocator>(self, alloc: &mut A) {
        free_unlinked_subtree(self.core.root_pa, self.core.levels.start_level(), alloc);
    }
}

// ============================================================================
// Shared 4KB Page Table Walker / Mapper / Block Splitter
// ============================================================================

#[inline(always)]
const fn level_shift(level: usize) -> u32 {
    match level {
        0 => 39,
        1 => 30,
        2 => 21,
        _ => 12,
    }
}

#[inline(always)]
const fn level_span(level: usize) -> u64 {
    1u64 << level_shift(level)
}

#[inline(always)]
const fn level_offset_mask(level: usize) -> u64 {
    level_span(level) - 1
}

#[inline(always)]
const fn level_index(addr: u64, level: usize) -> usize {
    ((addr >> level_shift(level)) & 0x1FF) as usize
}

#[inline(always)]
const fn is_block_eligible(va: u64, pa: u64, rem: u64, block_size: u64) -> bool {
    let mask = block_size - 1;
    (va & mask) == 0 && (pa & mask) == 0 && rem >= block_size
}

#[inline(always)]
const fn encode_table_desc(next_table_pa: PhysAddr) -> u64 {
    DESC_VALID | DESC_TABLE_OR_PAGE | (next_table_pa.as_u64() & DESC_ADDR_MASK)
}

// A lower PARange on the executing CPU constrains live updates too. A hosted
// allocator models the complete descriptor range until a target is selected.
#[inline]
fn output_limit() -> u64 {
    #[cfg(target_os = "none")]
    return 1 << crate::sysreg::physical_address_size().without_lpa2().bits();
    #[cfg(not(target_os = "none"))]
    return 1 << 48;
}

fn check_table_outputs<A: FrameAllocator>(
    table: PhysAddr,
    level: usize,
    limit: u64,
    alloc: &A,
) -> Result<(), MmuError> {
    for &desc in &alloc.table_ref(table).entries {
        if desc & DESC_VALID == 0 {
            continue;
        }
        let pa = desc & DESC_ADDR_MASK;
        // Table and block sizes are powers of two, aligned and smaller than
        // the PA limit. If the base fits, the last byte must fit as well.
        if pa >= limit {
            return Err(MmuError::AddressOverflow);
        }
        if is_table_desc(desc, level) {
            check_table_outputs(PhysAddr::new(pa), level + 1, limit, alloc)?;
        }
    }
    Ok(())
}

fn alloc_table<A: FrameAllocator>(alloc: &mut A) -> Result<PhysAddr, MmuError> {
    let pa = alloc.alloc_frame().ok_or(MmuError::OutOfFrames)?;
    if !pa.is_page_aligned() || pa.as_u64() >= output_limit() {
        // SAFETY: No descriptor has been published for this allocation.
        unsafe { alloc.dealloc_frame(pa) };
        return Err(MmuError::AddressOverflow);
    }
    Ok(pa)
}

#[inline(always)]
const fn is_table_desc(desc: u64, level: usize) -> bool {
    level < 3 && (desc & (DESC_VALID | DESC_TABLE_OR_PAGE)) == (DESC_VALID | DESC_TABLE_OR_PAGE)
}

#[inline(always)]
const fn is_leaf_desc(desc: u64, level: usize) -> bool {
    if (desc & DESC_VALID) == 0 {
        return false;
    }
    match level {
        0 => false, // ARMv8-A 4 KiB granule does not permit L0 block descriptors
        3 => (desc & DESC_TABLE_OR_PAGE) != 0,
        _ => (desc & DESC_TABLE_OR_PAGE) == 0,
    }
}

fn validate_range_args(
    vaddr: u64,
    paddr: Option<u64>,
    size: u64,
    max_addr: u64,
) -> Result<(), MmuError> {
    if size == 0 || ((vaddr | paddr.unwrap_or(0) | size) & (SIZE_4K - 1)) != 0 {
        return Err(MmuError::UnalignedOrEmpty);
    }
    let end = vaddr.checked_add(size).ok_or(MmuError::AddressOverflow)?;
    if end > max_addr {
        return Err(MmuError::AddressOverflow);
    }
    if let Some(pa) = paddr {
        if pa.checked_add(size).ok_or(MmuError::AddressOverflow)? > output_limit() {
            return Err(MmuError::AddressOverflow);
        }
    }
    Ok(())
}

// Bare-metal mappings can be observed by hardware even if a later batch fails.
// Hosted arenas have no CPU walkers and cannot execute privileged TLBI instructions.
#[cfg(target_os = "none")]
use self::HardwareTlbInvalidator as MappingTlb;

#[cfg(not(target_os = "none"))]
struct MappingTlb;

#[cfg(not(target_os = "none"))]
impl TlbInvalidator for MappingTlb {
    fn invalidate_el2_stage1(&mut self) {}
    fn invalidate_stage2_vm(&mut self, _: VmId) {}
}

#[allow(clippy::too_many_arguments)]
fn map_region_batched<A: FrameAllocator>(
    root_pa: PhysAddr,
    start_level: usize,
    vaddr: u64,
    paddr: u64,
    size: u64,
    leaf_block_base: u64,
    scope: TlbScope,
    alloc: &mut A,
    tlb: &mut dyn TlbInvalidator,
) -> Result<(), MmuError> {
    let mut cur_va = vaddr;
    let mut cur_pa = paddr;
    let end_va = cur_va + size;
    let leaf_page_base = leaf_block_base | DESC_TABLE_OR_PAGE;

    while cur_va < end_va {
        let rem = end_va - cur_va;
        let (target_level, leaf_base) = if is_block_eligible(cur_va, cur_pa, rem, SIZE_1G) {
            (1usize, leaf_block_base)
        } else if is_block_eligible(cur_va, cur_pa, rem, SIZE_2M) {
            (2usize, leaf_block_base)
        } else {
            (3usize, leaf_page_base)
        };

        let mut created = [(PhysAddr::ZERO, 0usize, PhysAddr::ZERO); 3];
        let mut created_len = 0usize;
        let table_pa = match ensure_table_at_level(
            root_pa,
            start_level,
            target_level,
            cur_va,
            alloc,
            &mut created,
            &mut created_len,
        ) {
            Ok(pa) => pa,
            Err(err) => {
                rollback_mapping(
                    root_pa,
                    start_level,
                    vaddr,
                    cur_va,
                    &created[..created_len],
                    alloc,
                    UnmapBatch::new(scope, tlb),
                );
                return Err(err);
            }
        };

        let start_idx = level_index(cur_va, target_level);
        let shift = level_shift(target_level);
        let step = level_span(target_level);
        let count = ((rem >> shift) as usize).min(ENTRIES_PER_TABLE - start_idx);

        let leaf_table = alloc.table_mut(table_pa);
        let slice = &mut leaf_table.entries[start_idx..start_idx + count];
        for &existing in slice.iter() {
            if (existing & DESC_VALID) != 0 {
                rollback_mapping(
                    root_pa,
                    start_level,
                    vaddr,
                    cur_va,
                    &created[..created_len],
                    alloc,
                    UnmapBatch::new(scope, tlb),
                );
                return Err(MmuError::AlreadyMapped);
            }
        }
        let mut pa_bits = cur_pa & DESC_ADDR_MASK;
        for entry in slice.iter_mut() {
            *entry = leaf_base | pa_bits;
            pa_bits += step;
        }

        let mapped_bytes = (count as u64) * step;
        cur_va += mapped_bytes;
        cur_pa += mapped_bytes;
    }
    // Complete the leaf writes before a caller can hand the range to a running CPU.
    dsb_ish();
    Ok(())
}

#[cold]
#[inline(never)]
fn rollback_mapping<A: FrameAllocator>(
    root_pa: PhysAddr,
    start_level: usize,
    start: u64,
    end: u64,
    created: &[(PhysAddr, usize, PhysAddr)],
    alloc: &mut A,
    mut batch: UnmapBatch<'_>,
) {
    for &(parent_pa, idx, child_pa) in created.iter().rev() {
        alloc.table_mut(parent_pa).entries[idx] = 0;
        batch.retire(child_pa, alloc);
    }
    // The prefix consists entirely of whole leaves just installed by this call.
    let result = unmap_range_recursive(root_pa, start_level, start, end, alloc, Some(&mut batch));
    batch.finish(start, end - start, alloc);
    debug_assert!(result.is_ok());
}

#[inline]
fn ensure_table_at_level<A: FrameAllocator>(
    root_pa: PhysAddr,
    start_level: usize,
    target_level: usize,
    vaddr: u64,
    alloc: &mut A,
    created: &mut [(PhysAddr, usize, PhysAddr); 3],
    created_len: &mut usize,
) -> Result<PhysAddr, MmuError> {
    let mut table_pa = root_pa;
    for level in start_level..target_level {
        let idx = level_index(vaddr, level);
        let desc = alloc.table_ref(table_pa).entries[idx];
        if (desc & DESC_VALID) == 0 {
            let child_pa = alloc_table(alloc)?;
            debug_assert!(alloc.table_ref(child_pa).is_empty());
            dsb_ish();
            alloc.table_mut(table_pa).entries[idx] = encode_table_desc(child_pa);
            created[*created_len] = (table_pa, idx, child_pa);
            *created_len += 1;
            table_pa = child_pa;
        } else if is_table_desc(desc, level) {
            table_pa = PhysAddr::new(desc & DESC_ADDR_MASK);
        } else {
            return Err(MmuError::AlreadyMapped);
        }
    }
    Ok(table_pa)
}

fn split_block_into_table<A: FrameAllocator>(
    block_desc: u64,
    level: usize,
    alloc: &mut A,
) -> Result<PhysAddr, MmuError> {
    let child_table_pa = alloc_table(alloc)?;
    let base_pa = block_desc & DESC_ADDR_MASK;
    let child_level = level + 1;
    let child_span = level_span(child_level);
    // Both stages keep the block's attributes verbatim. Only the output PA
    // and the block/page descriptor type change when descending one level.
    let child_base = (block_desc & !DESC_ADDR_MASK)
        | if child_level == 3 {
            DESC_TABLE_OR_PAGE
        } else {
            0
        };
    let child_table = alloc.table_mut(child_table_pa);
    let mut pa_bits = base_pa;
    for entry in child_table.entries.iter_mut() {
        *entry = child_base | pa_bits;
        pa_bits += child_span;
    }
    Ok(child_table_pa)
}

#[cold]
#[inline(never)]
fn free_unlinked_subtree<A: FrameAllocator>(table_pa: PhysAddr, level: usize, alloc: &mut A) {
    if level < 3 {
        for index in 0..ENTRIES_PER_TABLE {
            let desc = alloc.table_ref(table_pa).entries[index];
            if is_table_desc(desc, level) {
                free_unlinked_subtree(PhysAddr::new(desc & DESC_ADDR_MASK), level + 1, alloc);
            }
        }
    }
    // SAFETY: The subtree is unreachable by any active translation walk.
    unsafe { alloc.dealloc_frame(table_pa) };
}

#[derive(Clone, Copy)]
enum TlbScope {
    El2,
    Guest(VmId),
}

// Bound the amount of stack consumed even when retiring a very large mapping.
// Do not use the detached pages themselves for bookkeeping while walks can be in flight.
const RETIRE_BATCH_SIZE: usize = 16;

struct UnmapBatch<'a> {
    scope: TlbScope,
    tlb: &'a mut dyn TlbInvalidator,
    dirty: bool,
    retired: [PhysAddr; RETIRE_BATCH_SIZE],
    len: usize,
}

impl<'a> UnmapBatch<'a> {
    fn new(scope: TlbScope, tlb: &'a mut dyn TlbInvalidator) -> Self {
        Self {
            scope,
            tlb,
            dirty: false,
            retired: [PhysAddr::ZERO; RETIRE_BATCH_SIZE],
            len: 0,
        }
    }

    fn break_before_make(&mut self, addr: u64) {
        match self.scope {
            TlbScope::El2 => self.tlb.invalidate_el2_stage1_bbm(VirtAddr::new(addr)),
            TlbScope::Guest(vm) => self.tlb.invalidate_stage2_bbm(vm, GuestPhysAddr::new(addr)),
        }
        self.dirty = true;
    }

    fn retire<A: FrameAllocator>(&mut self, pa: PhysAddr, alloc: &mut A) {
        self.retired[self.len] = pa;
        self.len += 1;
        if self.len == self.retired.len() {
            self.flush_tables(alloc);
        }
    }

    fn flush_tables<A: FrameAllocator>(&mut self, alloc: &mut A) {
        // A removed table descriptor spans more than the requested leaf range.
        // Invalidate intermediate walk caches for the whole translation regime.
        match self.scope {
            TlbScope::El2 => self.tlb.invalidate_el2_stage1(),
            TlbScope::Guest(vm) => self.tlb.invalidate_stage2_vm(vm),
        }
        for &pa in &self.retired[..self.len] {
            // SAFETY: Each parent link was cleared before the synchronous invalidation.
            unsafe { alloc.dealloc_frame(pa) };
        }
        self.len = 0;
        self.dirty = false;
    }

    fn finish<A: FrameAllocator>(&mut self, addr: u64, size: u64, alloc: &mut A) {
        if self.len != 0 {
            self.flush_tables(alloc);
        } else if self.dirty {
            match self.scope {
                TlbScope::El2 => self
                    .tlb
                    .invalidate_el2_stage1_range(VirtAddr::new(addr), size),
                TlbScope::Guest(vm) => {
                    self.tlb
                        .invalidate_stage2_range(vm, GuestPhysAddr::new(addr), size)
                }
            }
        }
    }
}

fn unmap_range_recursive<A: FrameAllocator>(
    table_pa: PhysAddr,
    level: usize,
    start: u64,
    end: u64,
    alloc: &mut A,
    mut batch: Option<&mut UnmapBatch<'_>>,
) -> Result<(), MmuError> {
    let span = level_span(level);
    let base_mask = !level_offset_mask(level);

    let mut cur = start;
    while cur < end {
        let idx = level_index(cur, level);
        let entry_start = cur & base_mask;
        let entry_end = entry_start + span;
        let slice_end = end.min(entry_end);
        let covers_full_entry = cur == entry_start && slice_end == entry_end;

        let desc = alloc.table_ref(table_pa).entries[idx];
        if (desc & DESC_VALID) == 0 {
            return Err(MmuError::NotMapped);
        }

        if is_leaf_desc(desc, level) {
            if covers_full_entry {
                // Batch-zero consecutive full-entry leaves inside the same table.
                let table = alloc.table_mut(table_pa);
                table.entries[idx] = 0;
                if let Some(live) = batch.as_deref_mut() {
                    live.dirty = true;
                }
                cur = slice_end;
                let mut next_idx = idx + 1;
                while next_idx < ENTRIES_PER_TABLE && (end - cur) >= span {
                    let next_desc = table.entries[next_idx];
                    if (next_desc & DESC_VALID) == 0 {
                        return Err(MmuError::NotMapped);
                    }
                    if !is_leaf_desc(next_desc, level) {
                        break;
                    }
                    table.entries[next_idx] = 0;
                    cur += span;
                    next_idx += 1;
                }
                continue;
            } else {
                // Prepare replacement child table and unmap the requested sub-range BEFORE
                // touching the live parent entry so OutOfFrames leaves the parent block intact.
                // Splitting may need the last frame currently held in the retire batch.
                if let Some(live) = batch.as_deref_mut() {
                    if live.len != 0 {
                        live.flush_tables(alloc);
                    }
                }
                let child_pa = split_block_into_table(desc, level, alloc)?;
                if let Err(err) =
                    unmap_range_recursive(child_pa, level + 1, cur, slice_end, alloc, None)
                {
                    free_unlinked_subtree(child_pa, level + 1, alloc);
                    return Err(err);
                }

                // Architectural Break-Before-Make (ARMv8-A DDI 0487 Section D5.10.1):
                // 1) Publish child table writes, 2) clear parent block descriptor (Break),
                // 3) invalidate TLB for the broken block, 4) install table descriptor (Make).
                dsb_ish();
                alloc.table_mut(table_pa).entries[idx] = 0;
                if let Some(live) = batch.as_deref_mut() {
                    live.break_before_make(entry_start);
                }
                alloc.table_mut(table_pa).entries[idx] = encode_table_desc(child_pa);
                dsb_ish();
            }
        } else if is_table_desc(desc, level) {
            // Table descriptor pointing to level + 1
            let child_pa = PhysAddr::new(desc & DESC_ADDR_MASK);
            let result = unmap_range_recursive(
                child_pa,
                level + 1,
                cur,
                slice_end,
                alloc,
                batch.as_deref_mut(),
            );
            if alloc.table_ref(child_pa).is_empty() {
                alloc.table_mut(table_pa).entries[idx] = 0;
                // A new block split (batch == None) contains only leaves. Each entry
                // is visited once, so only a previously linked child can become empty.
                batch
                    .as_deref_mut()
                    .expect("linked child")
                    .retire(child_pa, alloc);
            }
            result?;
        } else {
            return Err(MmuError::NotMapped);
        }

        cur = slice_end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        El2,
        Guest(VmId),
        Range(VmId, GuestPhysAddr, u64),
        Free(PhysAddr),
    }

    #[derive(Default, Clone)]
    struct Trace(Rc<RefCell<Vec<Event>>>);

    impl TlbInvalidator for Trace {
        fn invalidate_el2_stage1(&mut self) {
            self.0.borrow_mut().push(Event::El2);
        }
        fn invalidate_stage2_vm(&mut self, vm: VmId) {
            self.0.borrow_mut().push(Event::Guest(vm));
        }
        fn invalidate_stage2_range(&mut self, vm: VmId, ipa: GuestPhysAddr, size: u64) {
            self.0.borrow_mut().push(Event::Range(vm, ipa, size));
        }
    }

    struct MockFrameAllocator {
        next_pa: u64,
        frames: BTreeMap<PhysAddr, PageTable>,
        alloc_count: usize,
        free_count: usize,
        trace: Trace,
    }

    impl MockFrameAllocator {
        fn new(base: u64) -> Self {
            Self {
                next_pa: base,
                frames: BTreeMap::new(),
                alloc_count: 0,
                free_count: 0,
                trace: Trace::default(),
            }
        }

        fn live_frames(&self) -> usize {
            self.frames.len()
        }
    }

    impl FrameAllocator for MockFrameAllocator {
        fn alloc_frame(&mut self) -> Option<PhysAddr> {
            let pa = PhysAddr::new(self.next_pa);
            self.next_pa += SIZE_4K;
            self.frames.insert(pa, PageTable::new());
            self.alloc_count += 1;
            Some(pa)
        }

        unsafe fn dealloc_frame(&mut self, pa: PhysAddr) {
            assert!(self.frames.remove(&pa).is_some(), "double free of {pa:?}");
            self.free_count += 1;
            self.trace.0.borrow_mut().push(Event::Free(pa));
        }

        fn table_ref(&self, table_pa: PhysAddr) -> &PageTable {
            self.frames.get(&table_pa).expect("missing table frame")
        }

        fn table_mut(&mut self, table_pa: PhysAddr) -> &mut PageTable {
            self.frames.get_mut(&table_pa).expect("missing table frame")
        }
    }

    #[derive(Default)]
    struct MockTlb {
        el2_flushes: usize,
        vm_flushes: Vec<VmId>,
    }

    impl TlbInvalidator for MockTlb {
        fn invalidate_el2_stage1(&mut self) {
            self.el2_flushes += 1;
        }

        fn invalidate_stage2_vm(&mut self, vmid: VmId) {
            self.vm_flushes.push(vmid);
        }
    }

    #[test]
    fn detached_tables_are_freed_only_after_full_invalidation_even_on_error() {
        let mut alloc = MockFrameAllocator::new(0x2000_0000);
        let mut tlb = alloc.trace.clone();
        let mut s1 = Stage1PageTable::try_new(TableLevels::Level4_48Bit, &mut alloc).unwrap();
        s1.map_region(
            VirtAddr::ZERO,
            PhysAddr::ZERO,
            SIZE_4K,
            Stage1Attr::NORMAL_RW,
            &mut alloc,
        )
        .unwrap();
        s1.unmap_region(VirtAddr::ZERO, SIZE_4K, &mut alloc, &mut tlb)
            .unwrap();
        assert!(matches!(
            tlb.0.borrow().as_slice(),
            [Event::El2, Event::Free(_), Event::Free(_), Event::Free(_)]
        ));
        assert!(alloc.table_ref(s1.root_pa()).is_empty());

        let vm = VmId::new(7);
        let mut s2 = Stage2PageTable::try_new(vm, TableLevels::Level3_39Bit, &mut alloc).unwrap();
        s2.map_region(
            GuestPhysAddr::ZERO,
            PhysAddr::ZERO,
            2 * SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();
        tlb.0.borrow_mut().clear();
        s2.unmap_region(GuestPhysAddr::ZERO, SIZE_4K, &mut alloc, &mut tlb)
            .unwrap();
        assert_eq!(
            tlb.0.borrow().as_slice(),
            &[Event::Range(vm, GuestPhysAddr::ZERO, SIZE_4K)]
        );
        tlb.0.borrow_mut().clear();
        // The last leaf is removed before encountering a hole in the same table.
        assert_eq!(
            s2.unmap_region(
                GuestPhysAddr::new(SIZE_4K),
                2 * SIZE_4K,
                &mut alloc,
                &mut tlb
            ),
            Err(MmuError::NotMapped)
        );
        assert!(matches!(
            tlb.0.borrow().as_slice(),
            [Event::Guest(id), Event::Free(_), Event::Free(_)] if *id == vm
        ));
        assert!(alloc.table_ref(s2.root_pa()).is_empty());
        assert_eq!(alloc.live_frames(), 2);
    }

    #[test]
    fn full_retire_batch_then_leaf_only_tail_still_flushes() {
        let mut alloc = MockFrameAllocator::new(0x2000_0000);
        let mut tlb = alloc.trace.clone();
        let vm = VmId::new(8);
        let mut s2 = Stage2PageTable::try_new(vm, TableLevels::Level3_39Bit, &mut alloc).unwrap();
        // Offset PA by 4 KiB so that all mappings use L3 tables.
        let size = SIZE_2M * RETIRE_BATCH_SIZE as u64 + SIZE_4K;
        s2.map_region(
            GuestPhysAddr::ZERO,
            PhysAddr::new(SIZE_4K),
            size + SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();
        s2.unmap_region(GuestPhysAddr::ZERO, size, &mut alloc, &mut tlb)
            .unwrap();
        let events = tlb.0.borrow();
        assert_eq!(events.len(), RETIRE_BATCH_SIZE + 2);
        assert_eq!(events[0], Event::Guest(vm));
        assert!(events[1..=RETIRE_BATCH_SIZE]
            .iter()
            .all(|e| matches!(e, Event::Free(_))));
        assert_eq!(
            events[RETIRE_BATCH_SIZE + 1],
            Event::Range(vm, GuestPhysAddr::ZERO, size)
        );
        assert!(s2.translate(GuestPhysAddr::new(size), &alloc).is_some());
        assert_eq!(alloc.live_frames(), 3);
    }

    #[test]
    fn stage1_4level_mixed_4k_2m_1g_and_partial_unmap() {
        let mut alloc = MockFrameAllocator::new(0x1000_0000);
        let mut tlb = MockTlb::default();
        let mut s1 = Stage1PageTable::try_new(TableLevels::Level4_48Bit, &mut alloc).unwrap();

        // Map 1 GiB normal RAM at 0x4000_0000
        s1.map_region(
            VirtAddr::new(0x4000_0000),
            PhysAddr::new(0x4000_0000),
            SIZE_1G,
            Stage1Attr::NORMAL_RWX,
            &mut alloc,
        )
        .unwrap();
        // Only root + L1 allocated for a 1G block!
        assert_eq!(alloc.live_frames(), 2);

        // Map 4 KiB Device MMIO page
        s1.map_region(
            VirtAddr::new(0x0900_0000),
            PhysAddr::new(0x0900_0000),
            SIZE_4K,
            Stage1Attr::DEVICE_RW,
            &mut alloc,
        )
        .unwrap();

        let (pa_ram, attr_ram) = s1.translate(VirtAddr::new(0x4012_3456), &alloc).unwrap();
        assert_eq!(pa_ram, PhysAddr::new(0x4012_3456));
        assert_eq!(attr_ram, Stage1Attr::NORMAL_RWX);

        let (pa_dev, attr_dev) = s1.translate(VirtAddr::new(0x0900_0ABC), &alloc).unwrap();
        assert_eq!(pa_dev, PhysAddr::new(0x0900_0ABC));
        assert_eq!(attr_dev, Stage1Attr::DEVICE_RW);

        // Unmap 4 KiB inside the 1 GiB block -> triggers L1->L2->L3 block splitting!
        s1.unmap_region(VirtAddr::new(0x4020_1000), SIZE_4K, &mut alloc, &mut tlb)
            .unwrap();
        assert_eq!(tlb.el2_flushes, 2); // BBM default + final range invalidation
        assert!(s1.translate(VirtAddr::new(0x4020_1000), &alloc).is_none());
        // Neighboring pages remain mapped with identical attributes!
        assert_eq!(
            s1.translate(VirtAddr::new(0x4020_0000), &alloc),
            Some((PhysAddr::new(0x4020_0000), Stage1Attr::NORMAL_RWX))
        );
        assert_eq!(
            s1.translate(VirtAddr::new(0x4020_2000), &alloc),
            Some((PhysAddr::new(0x4020_2000), Stage1Attr::NORMAL_RWX))
        );

        // Unmap the Device MMIO page -> reclaims intermediate L1/L2/L3 tables!
        let before_free = alloc.free_count;
        s1.unmap_region(VirtAddr::new(0x0900_0000), SIZE_4K, &mut alloc, &mut tlb)
            .unwrap();
        assert!(alloc.free_count > before_free);
        assert!(s1.translate(VirtAddr::new(0x0900_0000), &alloc).is_none());
    }

    #[test]
    fn stage2_3level_ipa_to_pa_and_reclaim() {
        let mut alloc = MockFrameAllocator::new(0x2000_0000);
        let mut tlb = MockTlb::default();
        let mut s2 =
            Stage2PageTable::try_new(VmId::DOM0, TableLevels::Level3_39Bit, &mut alloc).unwrap();

        // Map 4 MiB + 8 KiB non-identity IPA -> PA
        s2.map_region(
            GuestPhysAddr::new(0x8000_0000),
            PhysAddr::new(0xC000_0000),
            2 * SIZE_2M + 2 * SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();

        // Map Read-Only IVSHMEM region
        s2.map_region(
            GuestPhysAddr::new(0x9000_0000),
            PhysAddr::new(0xF000_0000),
            SIZE_4K,
            Stage2Attr::GUEST_RAM_RO,
            &mut alloc,
        )
        .unwrap();

        // Verify translations
        let (pa1, attr1) = s2
            .translate(GuestPhysAddr::new(0x8020_0123), &alloc)
            .unwrap();
        assert_eq!(pa1, PhysAddr::new(0xC020_0123));
        assert_eq!(attr1, Stage2Attr::GUEST_RAM_RWX);

        let (pa2, attr2) = s2
            .translate(GuestPhysAddr::new(0x8040_1FFF), &alloc)
            .unwrap();
        assert_eq!(pa2, PhysAddr::new(0xC040_1FFF));
        assert_eq!(attr2, Stage2Attr::GUEST_RAM_RWX);

        let (pa_ro, attr_ro) = s2
            .translate(GuestPhysAddr::new(0x9000_0040), &alloc)
            .unwrap();
        assert_eq!(pa_ro, PhysAddr::new(0xF000_0040));
        assert_eq!(attr_ro.s2ap, Stage2Access::ReadOnly);
        assert_eq!(attr_ro.xn, Stage2Xn::NoExecute);

        // Mapping overlapping range fails cleanly
        let dup = s2.map_region(
            GuestPhysAddr::new(0x8000_0000),
            PhysAddr::new(0xD000_0000),
            SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        );
        assert_eq!(dup, Err(MmuError::AlreadyMapped));

        // Unmap everything -> only root frame should remain live!
        s2.unmap_region(
            GuestPhysAddr::new(0x8000_0000),
            2 * SIZE_2M + 2 * SIZE_4K,
            &mut alloc,
            &mut tlb,
        )
        .unwrap();
        s2.unmap_region(
            GuestPhysAddr::new(0x9000_0000),
            SIZE_4K,
            &mut alloc,
            &mut tlb,
        )
        .unwrap();
        assert_eq!(tlb.vm_flushes, alloc::vec![VmId::DOM0, VmId::DOM0]);
        assert_eq!(alloc.live_frames(), 1);
    }

    #[test]
    fn narrow_cpu_checks_leaf_and_intermediate_pas_before_activation() {
        use crate::sysreg::PhysicalAddressSize::{Bits40, Bits48};

        let limit = 1u64 << 40;
        for (base, output, valid) in [
            (0x1000, limit - SIZE_4K, true), // last valid leaf
            (0x1000, limit, false),          // high leaf
            (limit - SIZE_4K, 0, false),     // only root fits
            (limit - 2 * SIZE_4K, 0, false), // only L3 exceeds PS
            (limit, 0, false),               // high root
        ] {
            let mut alloc = MockFrameAllocator::new(base);
            let mut table =
                Stage2PageTable::try_new(VmId::DOM0, TableLevels::Level3_39Bit, &mut alloc)
                    .unwrap();
            table
                .map_region(
                    GuestPhysAddr::ZERO,
                    PhysAddr::new(output),
                    SIZE_4K,
                    Stage2Attr::GUEST_RAM_RWX,
                    &mut alloc,
                )
                .unwrap();
            assert!(table.vtcr_el2(Bits48, false, &alloc).is_ok());
            assert_eq!(
                table.vtcr_el2(Bits40, false, &alloc).map(|_| ()),
                if valid {
                    Ok(())
                } else {
                    Err(MmuError::AddressOverflow)
                },
            );
        }
    }

    #[test]
    fn stage2_control_rejects_vmids_that_alias_on_an_eight_bit_cpu() {
        use crate::sysreg::{vtcr_el2, PhysicalAddressSize};

        let mut alloc = MockFrameAllocator::new(0x1000_0000);
        let table = Stage2PageTable::try_new(VmId::new(256), TableLevels::Level3_39Bit, &mut alloc)
            .unwrap();
        assert_eq!(
            table.vtcr_el2(PhysicalAddressSize::Bits40, false, &alloc),
            Err(MmuError::VmidOverflow)
        );
        let vtcr = table
            .vtcr_el2(PhysicalAddressSize::Bits40, true, &alloc)
            .unwrap();
        assert_ne!(vtcr & vtcr_el2::VS_16BIT_VMID, 0);
    }

    #[test]
    fn validation_errors() {
        let mut alloc = MockFrameAllocator::new(0x3000_0000);
        let mut tlb = MockTlb::default();
        let mut s2 =
            Stage2PageTable::try_new(VmId::new(2), TableLevels::Level3_39Bit, &mut alloc).unwrap();

        assert_eq!(
            s2.map_region(
                GuestPhysAddr::new(0x1001),
                PhysAddr::new(0x2000),
                SIZE_4K,
                Stage2Attr::GUEST_DEVICE_RW,
                &mut alloc,
            ),
            Err(MmuError::UnalignedOrEmpty)
        );
        assert_eq!(
            s2.map_region(
                GuestPhysAddr::new(1u64 << 39),
                PhysAddr::new(0x2000),
                SIZE_4K,
                Stage2Attr::GUEST_DEVICE_RW,
                &mut alloc,
            ),
            Err(MmuError::AddressOverflow)
        );
        assert_eq!(
            s2.unmap_region(
                GuestPhysAddr::new(0x4000_0000),
                SIZE_4K,
                &mut alloc,
                &mut tlb
            ),
            Err(MmuError::NotMapped)
        );
    }

    #[test]
    fn batch_mapping_alignment_transitions_and_overlap_guard() {
        let mut alloc = MockFrameAllocator::new(0x4000_0000);
        let mut tlb = MockTlb::default();
        let mut s2 =
            Stage2PageTable::try_new(VmId::new(3), TableLevels::Level3_39Bit, &mut alloc).unwrap();

        // Map [0x801F_E000 .. 0xC020_2000): crosses 4K -> 2M -> 1G -> 2M -> 4K boundaries!
        let start = 0x8020_0000 - 2 * SIZE_4K;
        let end = 0xC000_0000 + SIZE_2M + 2 * SIZE_4K;
        let size = end - start;
        s2.map_region(
            GuestPhysAddr::new(start),
            PhysAddr::new(start),
            size,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();

        assert_eq!(
            s2.translate(GuestPhysAddr::new(start), &alloc),
            Some((PhysAddr::new(start), Stage2Attr::GUEST_RAM_RWX))
        );
        assert_eq!(
            s2.translate(GuestPhysAddr::new(0x9000_0123), &alloc),
            Some((PhysAddr::new(0x9000_0123), Stage2Attr::GUEST_RAM_RWX))
        );
        assert_eq!(
            s2.translate(GuestPhysAddr::new(0xC020_1000), &alloc),
            Some((PhysAddr::new(0xC020_1000), Stage2Attr::GUEST_RAM_RWX))
        );

        // Mid-batch overlap must fail without corrupting adjacent unmapped entry
        assert_eq!(
            s2.map_region(
                GuestPhysAddr::new(end),
                PhysAddr::new(end),
                SIZE_4K,
                Stage2Attr::GUEST_RAM_RWX,
                &mut alloc,
            ),
            Ok(())
        );
        assert_eq!(
            s2.map_region(
                GuestPhysAddr::new(end - SIZE_4K),
                PhysAddr::new(end - SIZE_4K),
                2 * SIZE_4K,
                Stage2Attr::GUEST_RAM_RWX,
                &mut alloc,
            ),
            Err(MmuError::AlreadyMapped)
        );

        s2.unmap_region(
            GuestPhysAddr::new(start),
            size + SIZE_4K,
            &mut alloc,
            &mut tlb,
        )
        .unwrap();
        assert_eq!(alloc.live_frames(), 1);
    }

    struct LimitedFrameAllocator {
        inner: MockFrameAllocator,
        limit: usize,
    }

    impl LimitedFrameAllocator {
        fn new(base: u64, limit: usize) -> Self {
            Self {
                inner: MockFrameAllocator::new(base),
                limit,
            }
        }
    }

    impl FrameAllocator for LimitedFrameAllocator {
        fn alloc_frame(&mut self) -> Option<PhysAddr> {
            if self.inner.live_frames() >= self.limit {
                return None;
            }
            self.inner.alloc_frame()
        }

        unsafe fn dealloc_frame(&mut self, pa: PhysAddr) {
            // SAFETY: Forwarding to MockFrameAllocator in unit test.
            unsafe { self.inner.dealloc_frame(pa) };
        }

        fn table_ref(&self, table_pa: PhysAddr) -> &PageTable {
            self.inner.table_ref(table_pa)
        }

        fn table_mut(&mut self, table_pa: PhysAddr) -> &mut PageTable {
            self.inner.table_mut(table_pa)
        }
    }

    #[derive(Default)]
    struct BbmRecordingTlb {
        stage2_bbm_ipas: Vec<(VmId, GuestPhysAddr)>,
        stage2_ranges: Vec<(VmId, GuestPhysAddr, u64)>,
    }

    impl TlbInvalidator for BbmRecordingTlb {
        fn invalidate_el2_stage1(&mut self) {}
        fn invalidate_stage2_vm(&mut self, _vmid: VmId) {}
        fn invalidate_stage2_range(&mut self, vmid: VmId, ipa: GuestPhysAddr, size: u64) {
            self.stage2_ranges.push((vmid, ipa, size));
        }
        fn invalidate_stage2_bbm(&mut self, vmid: VmId, ipa: GuestPhysAddr) {
            self.stage2_bbm_ipas.push((vmid, ipa));
        }
    }

    #[test]
    fn split_can_reuse_a_synchronously_retired_table_at_capacity() {
        let mut alloc = LimitedFrameAllocator::new(0x2000_0000, 3);
        let mut tlb = alloc.inner.trace.clone();
        let mut s2 =
            Stage2PageTable::try_new(VmId::DOM0, TableLevels::Level3_39Bit, &mut alloc).unwrap();
        let start = SIZE_2M - SIZE_4K;
        s2.map_region(
            GuestPhysAddr::new(start),
            PhysAddr::new(start),
            SIZE_2M + SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();
        assert_eq!(alloc.inner.live_frames(), 3);
        s2.unmap_region(GuestPhysAddr::new(start), 2 * SIZE_4K, &mut alloc, &mut tlb)
            .unwrap();
        assert!(matches!(
            tlb.0.borrow().as_slice(),
            [
                Event::Guest(VmId::DOM0),
                Event::Free(_),
                Event::Guest(VmId::DOM0),
                Event::Range(..)
            ]
        ));
        assert!(s2.translate(GuestPhysAddr::new(start), &alloc).is_none());
        assert!(s2.translate(GuestPhysAddr::new(SIZE_2M), &alloc).is_none());
        assert!(s2
            .translate(GuestPhysAddr::new(SIZE_2M + SIZE_4K), &alloc)
            .is_some());
        assert_eq!(alloc.inner.live_frames(), 3);
    }

    #[test]
    fn failed_map_flushes_created_tables_and_the_mapped_prefix_before_reuse() {
        let mut alloc = LimitedFrameAllocator::new(0x2000_0000, 4);
        let mut tlb = alloc.inner.trace.clone();
        let vm = VmId::new(9);
        let s2 = Stage2PageTable::try_new(vm, TableLevels::Level3_39Bit, &mut alloc).unwrap();
        // Two L2 tables and two L3 tables would be needed in addition to the root.
        let result = map_region_batched(
            s2.root_pa(),
            1,
            SIZE_1G - SIZE_4K,
            0,
            2 * SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX.encode_leaf(PhysAddr::ZERO, false),
            TlbScope::Guest(vm),
            &mut alloc,
            &mut tlb,
        );
        assert_eq!(result, Err(MmuError::OutOfFrames));
        assert!(matches!(
            tlb.0.borrow().as_slice(),
            [Event::Guest(id), Event::Free(_), Event::Free(_), Event::Free(_)] if *id == vm
        ));
        assert!(alloc.table_ref(s2.root_pa()).is_empty());
        assert_eq!(alloc.inner.live_frames(), 1);
    }

    #[test]
    fn table_addresses_must_fit_the_descriptor_even_on_lpa_cpus() {
        use crate::sysreg::PhysicalAddressSize;
        let mut alloc = MockFrameAllocator::new((1 << 48) - SIZE_4K);
        let mut s2 =
            Stage2PageTable::try_new(VmId::DOM0, TableLevels::Level4_48Bit, &mut alloc).unwrap();
        let vtcr = s2
            .vtcr_el2(PhysicalAddressSize::Bits52, false, &alloc)
            .unwrap();
        assert_eq!((vtcr >> 16) & 7, PhysicalAddressSize::Bits48 as u64);
        assert_eq!(
            s2.map_region(
                GuestPhysAddr::ZERO,
                PhysAddr::ZERO,
                SIZE_4K,
                Stage2Attr::GUEST_RAM_RWX,
                &mut alloc
            ),
            Err(MmuError::AddressOverflow)
        );
        assert_eq!(alloc.live_frames(), 1);
        assert!(alloc.table_ref(s2.root_pa()).is_empty());
        assert!(matches!(
            Stage1PageTable::try_new(TableLevels::Level4_48Bit, &mut alloc),
            Err(MmuError::AddressOverflow)
        ));
        assert_eq!(alloc.live_frames(), 1);
    }

    #[test]
    fn map_region_rolls_back_on_cross_table_already_mapped_and_oom() {
        let mut alloc = MockFrameAllocator::new(0x5000_0000);
        let mut s2 =
            Stage2PageTable::try_new(VmId::new(4), TableLevels::Level3_39Bit, &mut alloc).unwrap();

        // Pre-map a single page right at the start of L2 slot 1 (0x4020_0000)
        s2.map_region(
            GuestPhysAddr::new(0x4020_0000),
            PhysAddr::new(0x4020_0000),
            SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();
        let frames_before = alloc.live_frames();

        // Attempt to map [0x401F_F000 .. 0x4020_1000) spanning L3 table 0 (unmapped) into L3 table 1 (mapped)
        let res = s2.map_region(
            GuestPhysAddr::new(0x401F_F000),
            PhysAddr::new(0x401F_F000),
            2 * SIZE_4K,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        );
        assert_eq!(res, Err(MmuError::AlreadyMapped));
        // Rollback must have cleared 0x401F_F000 and reclaimed its empty L3 table!
        assert!(s2
            .translate(GuestPhysAddr::new(0x401F_F000), &alloc)
            .is_none());
        assert!(s2
            .translate(GuestPhysAddr::new(0x4020_0000), &alloc)
            .is_some());
        assert_eq!(alloc.live_frames(), frames_before);

        // OOM during multi-table mapping must leave zero mappings and zero leaked tables
        let mut lim = LimitedFrameAllocator::new(0x6000_0000, 2); // root + 1 table only
        let mut s2_oom =
            Stage2PageTable::try_new(VmId::new(5), TableLevels::Level3_39Bit, &mut lim).unwrap();
        // Mapping 4 KiB requires L1(root) + L2 + L3 = 3 frames -> fails on L3 allocation!
        assert_eq!(
            s2_oom.map_region(
                GuestPhysAddr::new(0x4000_0000),
                PhysAddr::new(0x4000_0000),
                SIZE_4K,
                Stage2Attr::GUEST_RAM_RWX,
                &mut lim,
            ),
            Err(MmuError::OutOfFrames)
        );
        assert_eq!(lim.inner.live_frames(), 1);
        assert!(s2_oom
            .translate(GuestPhysAddr::new(0x4000_0000), &lim)
            .is_none());
    }

    #[test]
    fn unmap_block_split_bbm_and_oom_preserves_parent_block() {
        // 1) Verify Break-Before-Make callback fires on 1G block split
        let mut alloc = MockFrameAllocator::new(0x7000_0000);
        let mut tlb = BbmRecordingTlb::default();
        let mut s2 =
            Stage2PageTable::try_new(VmId::new(6), TableLevels::Level3_39Bit, &mut alloc).unwrap();
        s2.map_region(
            GuestPhysAddr::new(0x4000_0000),
            PhysAddr::new(0x4000_0000),
            SIZE_1G,
            Stage2Attr::GUEST_RAM_RWX,
            &mut alloc,
        )
        .unwrap();
        s2.unmap_region(
            GuestPhysAddr::new(0x4020_1000),
            SIZE_4K,
            &mut alloc,
            &mut tlb,
        )
        .unwrap();
        assert_eq!(
            tlb.stage2_bbm_ipas,
            alloc::vec![(VmId::new(6), GuestPhysAddr::new(0x4000_0000))]
        );
        assert_eq!(
            tlb.stage2_ranges,
            alloc::vec![(VmId::new(6), GuestPhysAddr::new(0x4020_1000), SIZE_4K)]
        );
        assert!(s2
            .translate(GuestPhysAddr::new(0x4020_1000), &alloc)
            .is_none());
        assert_eq!(
            s2.translate(GuestPhysAddr::new(0x4020_0000), &alloc),
            Some((PhysAddr::new(0x4020_0000), Stage2Attr::GUEST_RAM_RWX))
        );

        // 2) OOM during L1->L2->L3 split (room for L2, no room for L3) must free L2 and keep 1G block intact!
        let mut lim = LimitedFrameAllocator::new(0x8000_0000, 2); // root + 1 extra frame only
        let mut tlb2 = BbmRecordingTlb::default();
        let mut s2_oom =
            Stage2PageTable::try_new(VmId::new(7), TableLevels::Level3_39Bit, &mut lim).unwrap();
        s2_oom
            .map_region(
                GuestPhysAddr::new(0x4000_0000),
                PhysAddr::new(0x4000_0000),
                SIZE_1G,
                Stage2Attr::GUEST_RAM_RWX,
                &mut lim,
            )
            .unwrap();
        assert_eq!(lim.inner.live_frames(), 1);
        assert_eq!(
            s2_oom.unmap_region(
                GuestPhysAddr::new(0x4020_1000),
                SIZE_4K,
                &mut lim,
                &mut tlb2
            ),
            Err(MmuError::OutOfFrames)
        );
        assert_eq!(lim.inner.live_frames(), 1);
        assert!(tlb2.stage2_bbm_ipas.is_empty());
        assert_eq!(
            s2_oom.translate(GuestPhysAddr::new(0x4020_1000), &lim),
            Some((PhysAddr::new(0x4020_1000), Stage2Attr::GUEST_RAM_RWX))
        );
    }

    #[test]
    fn targeted_tlbi_range_and_overflow_edges() {
        assert_eq!(targeted_tlbi_page_range(0x1000, 0), Some((0, 0)));
        assert_eq!(targeted_tlbi_page_range(0x1000, SIZE_4K), Some((0x1000, 1)));
        // Unaligned range straddling two 4 KiB pages must cover both pages
        assert_eq!(targeted_tlbi_page_range(0x1800, SIZE_4K), Some((0x1000, 2)));
        assert_eq!(targeted_tlbi_page_range(0x1000, 0x1800), Some((0x1000, 2)));
        // Exact threshold (16 pages) vs exceeding threshold (17 pages -> full flush None)
        assert_eq!(
            targeted_tlbi_page_range(0x1000, TARGETED_TLBI_MAX_PAGES * SIZE_4K),
            Some((0x1000, TARGETED_TLBI_MAX_PAGES))
        );
        assert_eq!(
            targeted_tlbi_page_range(0x1000, (TARGETED_TLBI_MAX_PAGES + 1) * SIZE_4K),
            None
        );
        // Very last 4 KiB page before u64::MAX works cleanly; wrapping past u64::MAX returns None
        assert_eq!(
            targeted_tlbi_page_range(u64::MAX - 0xFFF, SIZE_4K),
            Some((u64::MAX - 0xFFF, 1))
        );
        assert_eq!(
            targeted_tlbi_page_range(u64::MAX - 0xFFF, 2 * SIZE_4K),
            None
        );

        // u64::MAX wraparound in map_region / unmap_region rejected as AddressOverflow
        let mut alloc = MockFrameAllocator::new(0x9000_0000);
        let mut tlb = MockTlb::default();
        let mut s1 = Stage1PageTable::try_new(TableLevels::Level4_48Bit, &mut alloc).unwrap();
        assert_eq!(
            s1.map_region(
                VirtAddr::new(u64::MAX - 0xFFF),
                PhysAddr::new(0x4000_0000),
                SIZE_4K,
                Stage1Attr::NORMAL_RW,
                &mut alloc,
            ),
            Err(MmuError::AddressOverflow)
        );
        assert_eq!(
            s1.unmap_region(
                VirtAddr::new(u64::MAX - 0xFFF),
                SIZE_4K,
                &mut alloc,
                &mut tlb
            ),
            Err(MmuError::AddressOverflow)
        );

        // Invalid L0 block descriptor (valid=1, table=0 at L0) must not translate
        alloc.table_mut(s1.root_pa()).entries[0] = DESC_VALID;
        assert!(s1.translate(VirtAddr::new(0x1000), &alloc).is_none());
    }
}
