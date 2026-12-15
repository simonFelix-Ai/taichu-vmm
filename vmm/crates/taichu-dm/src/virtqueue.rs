// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Safe split-virtqueue descriptor table, available ring, and used ring engine
//! with strict Guest Physical Address (GPA) bounds checking via [`GuestMemoryMap`].
//!
//! Optimized for zero-copy slice access, O(1) single-region / binary-search GPA lookup,
//! and inline stack storage (`SegmentVec`) eliminating heap allocations on descriptor chains.

use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{fence, Ordering};

use taichu_arch::GuestPhysAddr;

/// VirtIO descriptor flag: buffer continues via `next` field.
pub const VRING_DESC_F_NEXT: u16 = 1 << 0;
/// VirtIO descriptor flag: buffer is device-writable (otherwise device-readable).
pub const VRING_DESC_F_WRITE: u16 = 1 << 1;
/// VirtIO descriptor flag: buffer contains indirect descriptor table.
pub const VRING_DESC_F_INDIRECT: u16 = 1 << 2;

/// VirtIO used ring flag: do not notify guest.
pub const VRING_USED_F_NO_NOTIFY: u16 = 1;
/// VirtIO avail ring flag: do not interrupt host.
pub const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;

/// Size of a single `virtq_desc` entry in bytes (16 bytes).
pub const VRING_DESC_SIZE: u64 = 16;

const INLINE_SEG_CAP: usize = 8;

/// Errors returned by bounds-checked guest memory or split-virtqueue operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtqueueError {
    /// Guest GPA range `[gpa, gpa + len)` is unmapped or overflows `u64`.
    OutOfBoundsGpa { gpa: GuestPhysAddr, len: u64 },
    /// Overlapping memory region registered into [`GuestMemoryMap`].
    OverlappingRegion,
    /// Invalid queue size (must be non-zero power of two `<= 32768`).
    InvalidQueueSize(u16),
    /// Descriptor index exceeds `queue_size - 1`.
    InvalidDescIndex(u16),
    /// Descriptor chain contains a cycle or exceeds `queue_size` descriptors.
    DescriptorCycle,
    /// Indirect descriptor tables are malformed or out-of-bounds.
    InvalidIndirectTable,
    /// Device-readable descriptor appeared after a device-writable (`VRING_DESC_F_WRITE`) descriptor.
    InvalidDescriptorOrder,
}

impl fmt::Display for VirtqueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBoundsGpa { gpa, len } => {
                write!(
                    f,
                    "guest GPA range [{:#x}, +{:#x}) out of bounds",
                    gpa.as_u64(),
                    len
                )
            }
            Self::OverlappingRegion => write!(f, "guest memory region overlaps existing mapping"),
            Self::InvalidQueueSize(n) => write!(f, "invalid split-virtqueue size {}", n),
            Self::InvalidDescIndex(i) => write!(f, "descriptor index {} out of range", i),
            Self::DescriptorCycle => write!(f, "descriptor chain cycle detected"),
            Self::InvalidIndirectTable => write!(f, "invalid indirect descriptor table"),
            Self::InvalidDescriptorOrder => {
                write!(
                    f,
                    "device-readable descriptor follows device-writable descriptor"
                )
            }
        }
    }
}

impl std::error::Error for VirtqueueError {}

/// One contiguous guest physical memory region backed safely by a `Vec<u8>`.
#[derive(Debug, Clone)]
pub struct GuestMemoryRegion {
    pub base_gpa: GuestPhysAddr,
    pub data: Vec<u8>,
}

impl GuestMemoryRegion {
    pub fn new(base_gpa: GuestPhysAddr, size: usize) -> Self {
        Self {
            base_gpa,
            data: vec![0u8; size],
        }
    }

    #[inline(always)]
    pub fn end_gpa(&self) -> u64 {
        self.base_gpa
            .as_u64()
            .saturating_add(self.data.len() as u64)
    }
}

/// Bounds-checked guest physical memory map sorted by `base_gpa` with O(1) single-region fast path
/// and zero-copy slice accessors.
#[derive(Debug, Default, Clone)]
pub struct GuestMemoryMap {
    regions: Vec<GuestMemoryRegion>,
    last_region: usize,
}

impl GuestMemoryMap {
    pub fn new() -> Self {
        Self {
            regions: Vec::new(),
            last_region: 0,
        }
    }

    /// Registers a zeroed guest RAM region `[base_gpa, base_gpa + size)` in sorted `base_gpa` order.
    pub fn add_region(
        &mut self,
        base_gpa: GuestPhysAddr,
        size: usize,
    ) -> Result<(), VirtqueueError> {
        let start = base_gpa.as_u64();
        let end = start
            .checked_add(size as u64)
            .ok_or(VirtqueueError::OutOfBoundsGpa {
                gpa: base_gpa,
                len: size as u64,
            })?;
        let insert_idx = self
            .regions
            .partition_point(|r| r.base_gpa.as_u64() < start);
        if let Some(prev) = insert_idx.checked_sub(1).and_then(|i| self.regions.get(i)) {
            if start < prev.end_gpa() {
                return Err(VirtqueueError::OverlappingRegion);
            }
        }
        if let Some(next) = self.regions.get(insert_idx) {
            if next.base_gpa.as_u64() < end {
                return Err(VirtqueueError::OverlappingRegion);
            }
        }
        self.regions
            .insert(insert_idx, GuestMemoryRegion::new(base_gpa, size));
        self.last_region = insert_idx;
        Ok(())
    }

    /// Checks whether `[gpa, gpa + len)` is fully contained within a single guest memory region.
    #[inline]
    pub fn check_range(&self, gpa: GuestPhysAddr, len: u64) -> Result<(), VirtqueueError> {
        self.locate(gpa, len).map(|_| ())
    }

    /// Returns a zero-copy immutable slice over `[gpa, gpa + len)`.
    #[inline(always)]
    pub fn slice(&self, gpa: GuestPhysAddr, len: usize) -> Result<&[u8], VirtqueueError> {
        let (idx, offset) = self.locate(gpa, len as u64)?;
        Ok(&self.regions[idx].data[offset..offset + len])
    }

    /// Returns a zero-copy mutable slice over `[gpa, gpa + len)`.
    #[inline(always)]
    pub fn slice_mut(
        &mut self,
        gpa: GuestPhysAddr,
        len: usize,
    ) -> Result<&mut [u8], VirtqueueError> {
        let (idx, offset) = self.locate(gpa, len as u64)?;
        self.last_region = idx;
        Ok(&mut self.regions[idx].data[offset..offset + len])
    }

    /// Copies `dst.len()` bytes starting at `gpa` into `dst`.
    #[inline]
    pub fn read_bytes(&self, gpa: GuestPhysAddr, dst: &mut [u8]) -> Result<(), VirtqueueError> {
        let src = self.slice(gpa, dst.len())?;
        dst.copy_from_slice(src);
        Ok(())
    }

    /// Copies `src` bytes into guest memory starting at `gpa`.
    #[inline]
    pub fn write_bytes(&mut self, gpa: GuestPhysAddr, src: &[u8]) -> Result<(), VirtqueueError> {
        let dst = self.slice_mut(gpa, src.len())?;
        dst.copy_from_slice(src);
        Ok(())
    }

    #[inline(always)]
    pub fn read_u16_le(&self, gpa: GuestPhysAddr) -> Result<u16, VirtqueueError> {
        let s = self.slice(gpa, 2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    #[inline(always)]
    pub fn read_u32_le(&self, gpa: GuestPhysAddr) -> Result<u32, VirtqueueError> {
        let s = self.slice(gpa, 4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    #[inline(always)]
    pub fn read_u64_le(&self, gpa: GuestPhysAddr) -> Result<u64, VirtqueueError> {
        let s = self.slice(gpa, 8)?;
        Ok(u64::from_le_bytes(s.try_into().unwrap()))
    }

    #[inline(always)]
    pub fn write_u16_le(&mut self, gpa: GuestPhysAddr, val: u16) -> Result<(), VirtqueueError> {
        let dst = self.slice_mut(gpa, 2)?;
        dst.copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    #[inline(always)]
    pub fn write_u32_le(&mut self, gpa: GuestPhysAddr, val: u32) -> Result<(), VirtqueueError> {
        let dst = self.slice_mut(gpa, 4)?;
        dst.copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    #[inline(always)]
    fn locate(&self, gpa: GuestPhysAddr, len: u64) -> Result<(usize, usize), VirtqueueError> {
        let start = gpa.as_u64();
        if self.regions.len() == 1 {
            let r = &self.regions[0];
            let r_start = r.base_gpa.as_u64();
            let r_len = r.data.len() as u64;
            let off = start.wrapping_sub(r_start);
            if off <= r_len && len <= r_len - off {
                return Ok((0, off as usize));
            }
            return Err(VirtqueueError::OutOfBoundsGpa { gpa, len });
        }
        if let Some(r) = self.regions.get(self.last_region) {
            let r_start = r.base_gpa.as_u64();
            let r_len = r.data.len() as u64;
            let off = start.wrapping_sub(r_start);
            if off <= r_len && len <= r_len - off {
                return Ok((self.last_region, off as usize));
            }
        }
        let end = start
            .checked_add(len)
            .ok_or(VirtqueueError::OutOfBoundsGpa { gpa, len })?;
        let pos = self
            .regions
            .partition_point(|r| r.base_gpa.as_u64() <= start);
        if let Some(idx) = pos.checked_sub(1) {
            let r = &self.regions[idx];
            let r_start = r.base_gpa.as_u64();
            if end <= r.end_gpa() {
                return Ok((idx, (start - r_start) as usize));
            }
        }
        Err(VirtqueueError::OutOfBoundsGpa { gpa, len })
    }
}

/// Decoded 16-byte VirtIO descriptor (`struct vring_desc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VringDesc {
    pub addr: GuestPhysAddr,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl VringDesc {
    #[inline(always)]
    pub fn from_slice(raw: &[u8]) -> Self {
        Self {
            addr: GuestPhysAddr::new(u64::from_le_bytes(raw[0..8].try_into().unwrap())),
            len: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            flags: u16::from_le_bytes(raw[12..14].try_into().unwrap()),
            next: u16::from_le_bytes(raw[14..16].try_into().unwrap()),
        }
    }

    #[inline(always)]
    pub fn read_from(mem: &GuestMemoryMap, gpa: GuestPhysAddr) -> Result<Self, VirtqueueError> {
        let raw = mem.slice(gpa, 16)?;
        Ok(Self::from_slice(raw))
    }

    pub fn write_to(
        &self,
        mem: &mut GuestMemoryMap,
        gpa: GuestPhysAddr,
    ) -> Result<(), VirtqueueError> {
        let raw = mem.slice_mut(gpa, 16)?;
        raw[0..8].copy_from_slice(&self.addr.as_u64().to_le_bytes());
        raw[8..12].copy_from_slice(&self.len.to_le_bytes());
        raw[12..14].copy_from_slice(&self.flags.to_le_bytes());
        raw[14..16].copy_from_slice(&self.next.to_le_bytes());
        Ok(())
    }

    #[inline(always)]
    pub const fn is_write(&self) -> bool {
        (self.flags & VRING_DESC_F_WRITE) != 0
    }

    #[inline(always)]
    pub const fn has_next(&self) -> bool {
        (self.flags & VRING_DESC_F_NEXT) != 0
    }

    #[inline(always)]
    pub const fn is_indirect(&self) -> bool {
        (self.flags & VRING_DESC_F_INDIRECT) != 0
    }
}

/// A validated guest DMA buffer segment inside a descriptor chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorSegment {
    pub gpa: GuestPhysAddr,
    pub len: u32,
    pub writable: bool,
}

impl DescriptorSegment {
    const EMPTY: Self = Self {
        gpa: GuestPhysAddr::ZERO,
        len: 0,
        writable: false,
    };
}

/// Inline stack-backed segment list avoiding heap allocations for chains up to 8 segments.
#[derive(Clone)]
pub struct SegmentVec {
    inline: [DescriptorSegment; INLINE_SEG_CAP],
    inline_len: u8,
    overflow: Vec<DescriptorSegment>,
}

impl Default for SegmentVec {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentVec {
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            inline: [DescriptorSegment::EMPTY; INLINE_SEG_CAP],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.inline_len = 0;
        if !self.overflow.is_empty() {
            self.overflow.clear();
        }
    }

    #[inline(always)]
    pub fn push(&mut self, seg: DescriptorSegment) {
        if self.overflow.is_empty() {
            let idx = self.inline_len as usize;
            if idx < INLINE_SEG_CAP {
                self.inline[idx] = seg;
                self.inline_len += 1;
                return;
            }
            self.spill_to_overflow(seg);
        } else {
            self.overflow.push(seg);
        }
    }

    #[cold]
    fn spill_to_overflow(&mut self, seg: DescriptorSegment) {
        self.overflow.reserve(INLINE_SEG_CAP + 4);
        self.overflow
            .extend_from_slice(&self.inline[..self.inline_len as usize]);
        self.overflow.push(seg);
        self.inline_len = 0;
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[DescriptorSegment] {
        if self.overflow.is_empty() {
            &self.inline[..self.inline_len as usize]
        } else {
            &self.overflow
        }
    }
}

impl Deref for SegmentVec {
    type Target = [DescriptorSegment];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl PartialEq for SegmentVec {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for SegmentVec {}

impl fmt::Debug for SegmentVec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice().iter()).finish()
    }
}

/// Complete bounds-checked descriptor chain popped from the Available Ring.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DescriptorChain {
    pub head_idx: u16,
    pub readable: SegmentVec,
    pub writable: SegmentVec,
}

impl DescriptorChain {
    #[inline]
    pub const fn new() -> Self {
        Self {
            head_idx: 0,
            readable: SegmentVec::new(),
            writable: SegmentVec::new(),
        }
    }

    /// Total readable bytes across all device-readable segments.
    #[inline]
    pub fn total_readable_bytes(&self) -> usize {
        self.readable
            .iter()
            .fold(0usize, |acc, s| acc.saturating_add(s.len as usize))
    }

    /// Total writable bytes across all device-writable segments.
    #[inline]
    pub fn total_writable_bytes(&self) -> usize {
        self.writable
            .iter()
            .fold(0usize, |acc, s| acc.saturating_add(s.len as usize))
    }

    /// Reads all device-readable descriptor segments into `dst`, resizing/clearing `dst` in place.
    #[inline]
    pub fn read_all_into(
        &self,
        mem: &GuestMemoryMap,
        dst: &mut Vec<u8>,
    ) -> Result<(), VirtqueueError> {
        let total = self.total_readable_bytes();
        dst.clear();
        dst.reserve(total);
        for seg in self.readable.iter() {
            let src = mem.slice(seg.gpa, seg.len as usize)?;
            dst.extend_from_slice(src);
        }
        Ok(())
    }

    /// Reads all device-readable descriptor segments into a contiguous byte vector.
    pub fn read_all(&self, mem: &GuestMemoryMap) -> Result<Vec<u8>, VirtqueueError> {
        let mut out = Vec::new();
        self.read_all_into(mem, &mut out)?;
        Ok(out)
    }

    /// Writes `data` sequentially across device-writable descriptor segments starting at byte offset `start_offset`.
    /// Returns the number of bytes written.
    #[inline]
    pub fn write_at(
        &self,
        mem: &mut GuestMemoryMap,
        start_offset: usize,
        data: &[u8],
    ) -> Result<usize, VirtqueueError> {
        let mut remaining_skip = start_offset;
        let mut src_off = 0usize;
        for seg in self.writable.iter() {
            if src_off >= data.len() {
                break;
            }
            let seg_len = seg.len as usize;
            if remaining_skip >= seg_len {
                remaining_skip -= seg_len;
                continue;
            }
            let avail_in_seg = seg_len - remaining_skip;
            let to_copy = avail_in_seg.min(data.len() - src_off);
            let target_addr = seg.gpa.as_u64().checked_add(remaining_skip as u64).ok_or(
                VirtqueueError::OutOfBoundsGpa {
                    gpa: seg.gpa,
                    len: remaining_skip as u64,
                },
            )?;
            let target_gpa = GuestPhysAddr::new(target_addr);
            mem.write_bytes(target_gpa, &data[src_off..src_off + to_copy])?;
            remaining_skip = 0;
            src_off += to_copy;
        }
        Ok(src_off)
    }
}

/// Safe VirtIO 1.1+ Split Virtqueue engine with strict GPA bounds & cycle checks.
#[derive(Debug, Clone)]
pub struct SplitVirtqueue {
    pub queue_size: u16,
    pub desc_gpa: GuestPhysAddr,
    pub avail_gpa: GuestPhysAddr,
    pub used_gpa: GuestPhysAddr,
    last_avail_idx: u16,
    last_used_idx: u16,
}

impl SplitVirtqueue {
    /// Creates and bounds-checks a new [`SplitVirtqueue`] against `mem`.
    pub fn new(
        mem: &GuestMemoryMap,
        queue_size: u16,
        desc_gpa: GuestPhysAddr,
        avail_gpa: GuestPhysAddr,
        used_gpa: GuestPhysAddr,
    ) -> Result<Self, VirtqueueError> {
        if queue_size == 0 || !queue_size.is_power_of_two() || queue_size > 32768 {
            return Err(VirtqueueError::InvalidQueueSize(queue_size));
        }
        let q = queue_size as u64;
        mem.check_range(desc_gpa, q * VRING_DESC_SIZE)?;
        mem.check_range(avail_gpa, 4 + q * 2 + 2)?;
        mem.check_range(used_gpa, 4 + q * 8 + 2)?;

        Ok(Self {
            queue_size,
            desc_gpa,
            avail_gpa,
            used_gpa,
            last_avail_idx: 0,
            last_used_idx: 0,
        })
    }

    /// Returns the number of unread entries currently in the Available Ring.
    #[inline(always)]
    pub fn pending_avail(&self, mem: &GuestMemoryMap) -> Result<u16, VirtqueueError> {
        let avail_idx = mem.read_u16_le(GuestPhysAddr::new(self.avail_gpa.as_u64() + 2))?;
        Ok(avail_idx.wrapping_sub(self.last_avail_idx))
    }

    /// Pops the next available descriptor chain into a caller-reused [`DescriptorChain`]
    /// with zero heap allocations for standard chains (`<= 8` segments) and single-lookup
    /// avail/descriptor slices.
    #[inline]
    pub fn pop_avail_into(
        &mut self,
        mem: &GuestMemoryMap,
        chain: &mut DescriptorChain,
    ) -> Result<bool, VirtqueueError> {
        let q = self.queue_size as usize;
        let avail_bytes = mem.slice(self.avail_gpa, 4 + q * 2)?;
        let avail_idx = u16::from_le_bytes([avail_bytes[2], avail_bytes[3]]);
        if avail_idx == self.last_avail_idx {
            return Ok(false);
        }
        fence(Ordering::Acquire);

        let ring_slot = (self.last_avail_idx & (self.queue_size - 1)) as usize;
        let slot_off = 4 + ring_slot * 2;
        let head_idx = u16::from_le_bytes([avail_bytes[slot_off], avail_bytes[slot_off + 1]]);
        if head_idx >= self.queue_size {
            return Err(VirtqueueError::InvalidDescIndex(head_idx));
        }

        let desc_bytes = mem.slice(self.desc_gpa, q * (VRING_DESC_SIZE as usize))?;

        chain.head_idx = head_idx;
        chain.readable.clear();
        chain.writable.clear();
        let mut cur_idx = head_idx;
        let mut steps = 0u16;
        let mut seen_writable = false;

        loop {
            if steps >= self.queue_size {
                return Err(VirtqueueError::DescriptorCycle);
            }
            if cur_idx >= self.queue_size {
                return Err(VirtqueueError::InvalidDescIndex(cur_idx));
            }
            steps += 1;

            let off = (cur_idx as usize) * (VRING_DESC_SIZE as usize);
            let desc = VringDesc::from_slice(&desc_bytes[off..off + 16]);

            if desc.is_indirect() {
                // VirtIO 1.1+ §2.7.5.3.1: indirect descriptor MUST NOT set VRING_DESC_F_NEXT.
                if desc.has_next() {
                    return Err(VirtqueueError::InvalidIndirectTable);
                }
                self.parse_indirect(mem, &desc, chain, &mut seen_writable)?;
                break;
            } else {
                mem.check_range(desc.addr, desc.len as u64)?;
                let writable = desc.is_write();
                if writable {
                    seen_writable = true;
                } else if seen_writable {
                    // VirtIO 1.1+ §2.7.13.2: device-writable descriptors MUST follow all readable ones.
                    return Err(VirtqueueError::InvalidDescriptorOrder);
                }
                let seg = DescriptorSegment {
                    gpa: desc.addr,
                    len: desc.len,
                    writable,
                };
                if writable {
                    chain.writable.push(seg);
                } else {
                    chain.readable.push(seg);
                }
            }

            if desc.has_next() {
                cur_idx = desc.next;
            } else {
                break;
            }
        }

        self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
        Ok(true)
    }

    #[cold]
    fn parse_indirect(
        &self,
        mem: &GuestMemoryMap,
        desc: &VringDesc,
        chain: &mut DescriptorChain,
        seen_writable: &mut bool,
    ) -> Result<(), VirtqueueError> {
        // VirtIO 1.1+ §2.7.5.3: 16-byte aligned table, non-empty, multiple of 16 bytes,
        // and descriptor count bounded by `queue_size` (checked in u64 before u16 cast!).
        if (desc.addr.as_u64() & (VRING_DESC_SIZE - 1)) != 0
            || desc.len == 0
            || (desc.len as u64 % VRING_DESC_SIZE) != 0
        {
            return Err(VirtqueueError::InvalidIndirectTable);
        }
        let ind_count_u64 = (desc.len as u64) / VRING_DESC_SIZE;
        if ind_count_u64 == 0 || ind_count_u64 > self.queue_size as u64 {
            return Err(VirtqueueError::InvalidIndirectTable);
        }
        let ind_count = ind_count_u64 as u16;
        let ind_bytes = mem.slice(desc.addr, desc.len as usize)?;
        let mut ind_idx = 0u16;
        let mut ind_steps = 0u16;
        loop {
            if ind_steps >= ind_count {
                return Err(VirtqueueError::DescriptorCycle);
            }
            if ind_idx >= ind_count {
                return Err(VirtqueueError::InvalidIndirectTable);
            }
            ind_steps += 1;
            let off = (ind_idx as usize) * (VRING_DESC_SIZE as usize);
            let sub = VringDesc::from_slice(&ind_bytes[off..off + 16]);
            // VirtIO 1.1+ §2.7.5.3.1: indirect descriptors MUST NOT be nested.
            if sub.is_indirect() {
                return Err(VirtqueueError::InvalidIndirectTable);
            }
            mem.check_range(sub.addr, sub.len as u64)?;
            let writable = sub.is_write();
            if writable {
                *seen_writable = true;
            } else if *seen_writable {
                return Err(VirtqueueError::InvalidDescriptorOrder);
            }
            let seg = DescriptorSegment {
                gpa: sub.addr,
                len: sub.len,
                writable,
            };
            if writable {
                chain.writable.push(seg);
            } else {
                chain.readable.push(seg);
            }
            if sub.has_next() {
                ind_idx = sub.next;
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Pops the next available descriptor chain if present, validating indices, cycles,
    /// and every segment's GPA range against `mem`.
    #[inline]
    pub fn pop_avail(
        &mut self,
        mem: &GuestMemoryMap,
    ) -> Result<Option<DescriptorChain>, VirtqueueError> {
        let mut chain = DescriptorChain::new();
        if self.pop_avail_into(mem, &mut chain)? {
            Ok(Some(chain))
        } else {
            Ok(None)
        }
    }

    /// Writes a completion entry `(head_idx, bytes_written)` to the Used Ring and advances `used.idx`
    /// using a single mutable slice lookup.
    #[inline]
    pub fn push_used(
        &mut self,
        mem: &mut GuestMemoryMap,
        head_idx: u16,
        bytes_written: u32,
    ) -> Result<(), VirtqueueError> {
        if head_idx >= self.queue_size {
            return Err(VirtqueueError::InvalidDescIndex(head_idx));
        }
        let q = self.queue_size as usize;
        let used_bytes = mem.slice_mut(self.used_gpa, 4 + q * 8)?;
        let slot = (self.last_used_idx & (self.queue_size - 1)) as usize;
        let off = 4 + slot * 8;
        used_bytes[off..off + 4].copy_from_slice(&(head_idx as u32).to_le_bytes());
        used_bytes[off + 4..off + 8].copy_from_slice(&bytes_written.to_le_bytes());

        fence(Ordering::Release);
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        used_bytes[2..4].copy_from_slice(&self.last_used_idx.to_le_bytes());
        Ok(())
    }

    /// Returns `true` if the guest has NOT suppressed host interrupts (`VRING_AVAIL_F_NO_INTERRUPT`).
    #[inline]
    pub fn should_interrupt_guest(&self, mem: &GuestMemoryMap) -> Result<bool, VirtqueueError> {
        let avail_flags = mem.read_u16_le(self.avail_gpa)?;
        Ok((avail_flags & VRING_AVAIL_F_NO_INTERRUPT) == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_virtqueue_rejects_oob_and_cycles() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x1_0000)
            .unwrap();

        let desc_gpa = GuestPhysAddr::new(0x5000_0000);
        let avail_gpa = GuestPhysAddr::new(0x5000_1000);
        let used_gpa = GuestPhysAddr::new(0x5000_2000);
        let mut vq = SplitVirtqueue::new(&mem, 8, desc_gpa, avail_gpa, used_gpa).unwrap();

        VringDesc {
            addr: GuestPhysAddr::new(0x9999_0000),
            len: 512,
            flags: 0,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 1)
            .unwrap();

        assert!(matches!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::OutOfBoundsGpa { .. })
        ));

        VringDesc {
            addr: GuestPhysAddr::new(0x5000_3000),
            len: 64,
            flags: VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_3040),
            len: 64,
            flags: VRING_DESC_F_NEXT,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();

        assert_eq!(vq.pop_avail(&mem), Err(VirtqueueError::DescriptorCycle));
    }

    #[test]
    fn split_virtqueue_u16_wrapping_and_gpa_overflow() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x1_0000)
            .unwrap();

        let desc_gpa = GuestPhysAddr::new(0x5000_0000);
        let avail_gpa = GuestPhysAddr::new(0x5000_1000);
        let used_gpa = GuestPhysAddr::new(0x5000_2000);
        let mut vq = SplitVirtqueue::new(&mem, 8, desc_gpa, avail_gpa, used_gpa).unwrap();

        // Position indices right before u16 wrap (65534 -> 65535 -> 0 -> 1).
        vq.last_avail_idx = u16::MAX - 1;
        vq.last_used_idx = u16::MAX - 1;

        VringDesc {
            addr: GuestPhysAddr::new(0x5000_4000),
            len: 32,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();

        for step in 0..4u16 {
            let idx = (u16::MAX - 1).wrapping_add(step);
            let slot = (idx & 7) as u64;
            mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 4 + slot * 2), 0)
                .unwrap();
            mem.write_u16_le(
                GuestPhysAddr::new(avail_gpa.as_u64() + 2),
                idx.wrapping_add(1),
            )
            .unwrap();
            assert_eq!(vq.pending_avail(&mem).unwrap(), 1);
            let chain = vq.pop_avail(&mem).unwrap().expect("must pop wrapped entry");
            assert_eq!(chain.head_idx, 0);
            vq.push_used(&mut mem, chain.head_idx, 16).unwrap();
        }
        assert_eq!(vq.last_avail_idx, 2);
        assert_eq!(vq.last_used_idx, 2);
        assert_eq!(
            mem.read_u16_le(GuestPhysAddr::new(used_gpa.as_u64() + 2))
                .unwrap(),
            2
        );

        // GPA + len u64 overflow must be rejected cleanly.
        assert!(matches!(
            mem.check_range(GuestPhysAddr::new(u64::MAX - 8), 16),
            Err(VirtqueueError::OutOfBoundsGpa { .. })
        ));
    }

    #[test]
    fn split_virtqueue_indirect_and_write_order_validation() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x20_0000)
            .unwrap();

        let desc_gpa = GuestPhysAddr::new(0x5000_0000);
        let avail_gpa = GuestPhysAddr::new(0x5000_1000);
        let used_gpa = GuestPhysAddr::new(0x5000_2000);
        let mut vq = SplitVirtqueue::new(&mem, 8, desc_gpa, avail_gpa, used_gpa).unwrap();

        // 1. Readable descriptor following a writable descriptor must be rejected!
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_4000),
            len: 16,
            flags: VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_4100),
            len: 16,
            flags: 0, // readable after writable!
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 1)
            .unwrap();
        assert_eq!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::InvalidDescriptorOrder)
        );

        // 2. Unaligned indirect descriptor table rejected.
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_4004),
            len: 16,
            flags: VRING_DESC_F_INDIRECT,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        assert_eq!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::InvalidIndirectTable)
        );

        // 3. Oversized indirect table (65536 * 16 = 1 MiB, which would truncate u16 to 0!) rejected.
        VringDesc {
            addr: GuestPhysAddr::new(0x5001_0000),
            len: 65536 * 16,
            flags: VRING_DESC_F_INDIRECT,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        assert_eq!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::InvalidIndirectTable)
        );

        // 4. Indirect descriptor with VRING_DESC_F_NEXT rejected.
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_5000),
            len: 16,
            flags: VRING_DESC_F_INDIRECT | VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        assert_eq!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::InvalidIndirectTable)
        );

        // 5. Nested indirect descriptor rejected.
        let ind_gpa = GuestPhysAddr::new(0x5000_5000);
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_6000),
            len: 16,
            flags: VRING_DESC_F_INDIRECT,
            next: 0,
        }
        .write_to(&mut mem, ind_gpa)
        .unwrap();
        VringDesc {
            addr: ind_gpa,
            len: 16,
            flags: VRING_DESC_F_INDIRECT,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        assert_eq!(
            vq.pop_avail(&mem),
            Err(VirtqueueError::InvalidIndirectTable)
        );

        // 6. Valid 2-descriptor indirect chain succeeds!
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_6000),
            len: 32,
            flags: VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, ind_gpa)
        .unwrap();
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_6100),
            len: 64,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(ind_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();
        VringDesc {
            addr: ind_gpa,
            len: 32,
            flags: VRING_DESC_F_INDIRECT,
            next: 0,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        let chain = vq.pop_avail(&mem).unwrap().expect("valid indirect chain");
        assert_eq!(chain.readable.len(), 1);
        assert_eq!(chain.writable.len(), 1);
    }
}
