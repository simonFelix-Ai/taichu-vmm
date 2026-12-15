// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Deterministic physical frame / buddy allocator with packed `u64` bitsets,
//! lazy dirty-frame zeroing, flat O(1) per-VM quota table, and double-free detection.
//!
//! Implements [`taichu_arch::mmu::FrameAllocator`] for both Stage-1 (EL2) and Stage-2 (VM) page
//! tables. Supports two backing modes:
//! - [`PhysFrameAllocator::new_identity`]: bare-metal EL2 identity-mapped physical RAM.
//! - [`PhysFrameAllocator::new_host_arena`]: safe heap-backed 4 KiB frame pool for `x86_64` unit tests.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use taichu_arch::mmu::{identity_table_mut, identity_table_ref, FrameAllocator, PageTable};
use taichu_arch::{PhysAddr, VmId};

const FAST_QUOTA_SLOTS: usize = 32;

/// Errors produced by physical frame allocation, deallocation, or quota enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    /// Requested frame count is zero or exceeds allocator capacity.
    InvalidRequest,
    /// Not enough contiguous free frames to satisfy the allocation.
    OutOfMemory,
    /// Address is outside managed physical bounds or not 4 KiB aligned.
    InvalidAddress,
    /// Attempted to free a frame that is already free (double-free detected).
    DoubleFree,
    /// Per-VM frame quota would be exceeded by this allocation.
    QuotaExceeded {
        vm_id: VmId,
        used: usize,
        limit: usize,
        requested: usize,
    },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest => write!(f, "invalid physical frame allocation request"),
            Self::OutOfMemory => write!(f, "physical frame allocator out of memory"),
            Self::InvalidAddress => write!(f, "address unaligned or outside managed range"),
            Self::DoubleFree => write!(f, "double-free detected on physical frame"),
            Self::QuotaExceeded {
                vm_id,
                used,
                limit,
                requested,
            } => write!(
                f,
                "VM {} frame quota exceeded: used={} requested={} limit={}",
                vm_id.0, used, requested, limit
            ),
        }
    }
}

/// Per-VM physical frame quota and usage counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmFrameQuota {
    pub limit_frames: usize,
    pub used_frames: usize,
}

impl Default for VmFrameQuota {
    fn default() -> Self {
        Self {
            limit_frames: usize::MAX,
            used_frames: 0,
        }
    }
}

enum BackingStore {
    Identity,
    HostArena(Vec<PageTable>),
}

/// Deterministic 4 KiB physical frame & contiguous buddy-style allocator.
///
/// Tracks every managed frame in a packed `u64` allocation bitset and a packed `u64`
/// `dirty_bitmap` (skipping redundant 4 KiB memsets on clean first-time frames while
/// zeroing dirty re-allocated frames to preserve strict cross-VM isolation), and uses
/// a flat `[VmFrameQuota; 32]` table for O(1) quota accounting.
pub struct PhysFrameAllocator {
    base_pa: PhysAddr,
    total_frames: usize,
    free_frames: usize,
    /// Packed bitset (`1` = allocated or out-of-range padding, `0` = free).
    allocated_bits: Vec<u64>,
    /// Packed bitset (`1` = frame was previously used and must be zeroed on next alloc).
    dirty_bitmap: Vec<u64>,
    /// Owning VM per allocated frame (`None` when free).
    owner_vm: Vec<Option<VmId>>,
    /// Flat O(1) quota lookup table for `vm_id < 32` (including `VmId::HYPERVISOR = 0`).
    fast_quotas: [VmFrameQuota; FAST_QUOTA_SLOTS],
    /// Bitmask tracking which `fast_quotas` slots have been configured or used.
    fast_quota_active: u32,
    /// Fallback quota map for `vm_id >= 32`.
    ext_quotas: BTreeMap<VmId, VmFrameQuota>,
    /// Next-fit cursor for O(1) amortized single-frame and contiguous allocation.
    next_cursor: usize,
    /// Count of double-free attempts caught via [`FrameAllocator::dealloc_frame`].
    double_free_events: u64,
    backing: BackingStore,
}

impl PhysFrameAllocator {
    /// Creates an allocator over bare-metal identity-mapped physical RAM `[base_pa, base_pa + num_frames * 4096)`.
    ///
    /// # Safety
    /// Caller must guarantee the physical range is valid, unused RAM mapped 1:1 in EL2 Stage-1
    /// (or with Stage-1 MMU disabled) and exclusively owned by this allocator.
    pub unsafe fn new_identity(base_pa: PhysAddr, num_frames: usize) -> Result<Self, MemoryError> {
        Self::validate_arena_bounds(base_pa, num_frames)?;
        // Bare-metal RAM is conservatively marked dirty initially and zeroed lazily on first alloc.
        Ok(Self::build_with_backing(
            base_pa,
            num_frames,
            BackingStore::Identity,
            true,
        ))
    }

    /// Creates a safe heap-backed frame pool for host unit tests and simulation.
    pub fn new_host_arena(base_pa: PhysAddr, num_frames: usize) -> Result<Self, MemoryError> {
        Self::validate_arena_bounds(base_pa, num_frames)?;
        // `vec![PageTable::new(); num_frames]` is already zero-initialized -> all frames start clean.
        Ok(Self::build_with_backing(
            base_pa,
            num_frames,
            BackingStore::HostArena(vec![PageTable::new(); num_frames]),
            false,
        ))
    }

    #[inline]
    fn validate_arena_bounds(base_pa: PhysAddr, num_frames: usize) -> Result<(), MemoryError> {
        if !base_pa.is_page_aligned() || num_frames == 0 {
            return Err(MemoryError::InvalidRequest);
        }
        let total_bytes = (num_frames as u64)
            .checked_mul(taichu_arch::PAGE_SIZE as u64)
            .ok_or(MemoryError::InvalidRequest)?;
        base_pa
            .as_u64()
            .checked_add(total_bytes)
            .ok_or(MemoryError::InvalidRequest)?;
        Ok(())
    }

    fn build_with_backing(
        base_pa: PhysAddr,
        num_frames: usize,
        backing: BackingStore,
        initially_dirty: bool,
    ) -> Self {
        let num_words = num_frames.div_ceil(64);
        let mut allocated_bits = vec![0u64; num_words];
        let mut dirty_bitmap = vec![if initially_dirty { u64::MAX } else { 0u64 }; num_words];
        let rem = num_frames % 64;
        if rem != 0 {
            let valid_mask = (1u64 << rem) - 1;
            // Mark unused trailing bits in the last word as allocated (`1`) so
            // `(!word).trailing_zeros()` never returns an index >= `total_frames`.
            allocated_bits[num_words - 1] = !valid_mask;
            dirty_bitmap[num_words - 1] &= valid_mask;
        }
        Self {
            base_pa,
            total_frames: num_frames,
            free_frames: num_frames,
            allocated_bits,
            dirty_bitmap,
            owner_vm: vec![None; num_frames],
            fast_quotas: [VmFrameQuota::default(); FAST_QUOTA_SLOTS],
            fast_quota_active: 1, // VmId::HYPERVISOR (0) active by default
            ext_quotas: BTreeMap::new(),
            next_cursor: 0,
            double_free_events: 0,
            backing,
        }
    }

    /// Returns the managed base physical address.
    #[inline]
    pub const fn base_pa(&self) -> PhysAddr {
        self.base_pa
    }

    /// Returns total managed 4 KiB frames.
    #[inline]
    pub const fn total_frames(&self) -> usize {
        self.total_frames
    }

    /// Returns currently free 4 KiB frames.
    #[inline]
    pub const fn free_frames(&self) -> usize {
        self.free_frames
    }

    /// Returns currently allocated 4 KiB frames.
    #[inline]
    pub const fn used_frames(&self) -> usize {
        self.total_frames - self.free_frames
    }

    /// Returns the number of double-free attempts caught and blocked.
    #[inline]
    pub const fn double_free_events(&self) -> u64 {
        self.double_free_events
    }

    /// Configures a hard frame quota limit for `vm_id`.
    pub fn set_vm_quota(&mut self, vm_id: VmId, limit_frames: usize) {
        let id = vm_id.as_usize();
        if id < FAST_QUOTA_SLOTS {
            self.fast_quotas[id].limit_frames = limit_frames;
            self.fast_quota_active |= 1u32 << id;
        } else {
            let entry = self.ext_quotas.entry(vm_id).or_default();
            entry.limit_frames = limit_frames;
        }
    }

    /// Returns current `(used_frames, limit_frames)` for `vm_id`, if configured or active.
    #[inline]
    pub fn vm_usage(&self, vm_id: VmId) -> Option<VmFrameQuota> {
        let id = vm_id.as_usize();
        if id < FAST_QUOTA_SLOTS {
            if (self.fast_quota_active & (1u32 << id)) != 0 {
                Some(self.fast_quotas[id])
            } else {
                None
            }
        } else {
            self.ext_quotas.get(&vm_id).copied()
        }
    }

    #[inline(always)]
    fn is_allocated(&self, idx: usize) -> bool {
        (self.allocated_bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline(always)]
    fn clear_allocated(&mut self, idx: usize) {
        self.allocated_bits[idx >> 6] &= !(1u64 << (idx & 63));
    }

    #[inline(always)]
    fn mark_dirty(&mut self, idx: usize) {
        self.dirty_bitmap[idx >> 6] |= 1u64 << (idx & 63);
    }

    /// Computes the bitmask for `chunk` bits starting at `bit_off` (`1 <= chunk <= 64 - bit_off`).
    #[inline(always)]
    const fn word_mask(bit_off: usize, chunk: usize) -> u64 {
        if chunk == 64 {
            u64::MAX
        } else {
            ((1u64 << chunk) - 1) << bit_off
        }
    }

    /// Zeroes only the frames marked dirty in `[start_idx, start_idx + count)`, merging
    /// contiguous dirty bit runs (including across 64-bit word boundaries) into minimal
    /// `write_bytes` calls while clearing the corresponding `dirty_bitmap` bits.
    #[inline]
    fn clear_and_zero_dirty_range(&mut self, start_idx: usize, count: usize) {
        let mut offset = 0usize;
        let mut pending_run_start = 0usize;
        let mut pending_run_len = 0usize;

        while offset < count {
            let cur = start_idx + offset;
            let w = cur >> 6;
            let boff = cur & 63;
            let chunk = (count - offset).min(64 - boff);
            let mask = Self::word_mask(boff, chunk);
            let mut dirty = self.dirty_bitmap[w] & mask;

            if dirty == 0 {
                if pending_run_len != 0 {
                    self.zero_contiguous_frames(pending_run_start, pending_run_len);
                    pending_run_len = 0;
                }
            } else {
                self.dirty_bitmap[w] &= !dirty;
                if dirty == mask {
                    // Entire slice in this word is dirty: extend or start a contiguous run.
                    if pending_run_len == 0 {
                        pending_run_start = cur;
                    }
                    pending_run_len += chunk;
                } else {
                    // Partial dirty bits inside this word: flush dirty runs cleanly.
                    while dirty != 0 {
                        let bit_start = dirty.trailing_zeros() as usize;
                        let run_len = (dirty >> bit_start).trailing_ones() as usize;
                        let run_idx = (w << 6) + bit_start;
                        if pending_run_len != 0 && pending_run_start + pending_run_len == run_idx {
                            pending_run_len += run_len;
                        } else {
                            if pending_run_len != 0 {
                                self.zero_contiguous_frames(pending_run_start, pending_run_len);
                            }
                            pending_run_start = run_idx;
                            pending_run_len = run_len;
                        }
                        if bit_start + run_len >= 64 {
                            dirty = 0;
                        } else {
                            dirty &= !(((1u64 << run_len) - 1) << bit_start);
                        }
                    }
                }
            }
            offset += chunk;
        }

        if pending_run_len != 0 {
            self.zero_contiguous_frames(pending_run_start, pending_run_len);
        }
    }

    #[inline(always)]
    fn check_quota(&self, vm_id: VmId, count: usize) -> Result<(), MemoryError> {
        let id = vm_id.as_usize();
        if id < FAST_QUOTA_SLOTS {
            let q = self.fast_quotas[id];
            if q.used_frames.saturating_add(count) > q.limit_frames {
                return Err(MemoryError::QuotaExceeded {
                    vm_id,
                    used: q.used_frames,
                    limit: q.limit_frames,
                    requested: count,
                });
            }
            return Ok(());
        }
        self.check_ext_quota(vm_id, count)
    }

    #[cold]
    fn check_ext_quota(&self, vm_id: VmId, count: usize) -> Result<(), MemoryError> {
        if let Some(q) = self.ext_quotas.get(&vm_id) {
            if q.used_frames.saturating_add(count) > q.limit_frames {
                return Err(MemoryError::QuotaExceeded {
                    vm_id,
                    used: q.used_frames,
                    limit: q.limit_frames,
                    requested: count,
                });
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn charge_quota_unchecked(&mut self, vm_id: VmId, count: usize) {
        let id = vm_id.as_usize();
        if id < FAST_QUOTA_SLOTS {
            self.fast_quotas[id].used_frames += count;
            self.fast_quota_active |= 1u32 << id;
        } else {
            self.charge_ext_quota(vm_id, count);
        }
    }

    #[cold]
    fn charge_ext_quota(&mut self, vm_id: VmId, count: usize) {
        let entry = self.ext_quotas.entry(vm_id).or_default();
        entry.used_frames += count;
    }

    #[inline(always)]
    fn uncharge_quota(&mut self, vm_id: VmId, count: usize) {
        let id = vm_id.as_usize();
        if id < FAST_QUOTA_SLOTS {
            self.fast_quotas[id].used_frames =
                self.fast_quotas[id].used_frames.saturating_sub(count);
        } else if let Some(q) = self.ext_quotas.get_mut(&vm_id) {
            q.used_frames = q.used_frames.saturating_sub(count);
        }
    }

    #[inline]
    fn find_contiguous_in_range(
        &self,
        range_start: usize,
        range_end: usize,
        count: usize,
        align_frames: usize,
        base_frame_pfn: usize,
    ) -> Option<usize> {
        let align_mask = align_frames - 1;
        let mut start = range_start;

        while count <= range_end.saturating_sub(start) {
            let pfn = base_frame_pfn.wrapping_add(start);
            let rem = pfn & align_mask;
            if rem != 0 {
                let advance = align_frames - rem;
                start = start.checked_add(advance)?;
                continue;
            }

            let word_idx = start >> 6;
            let bit_off = start & 63;
            let word = self.allocated_bits[word_idx];
            if bit_off == 0 && word == u64::MAX {
                start = start.checked_add(64)?;
                continue;
            }

            if count <= 64 {
                if bit_off + count <= 64 {
                    let mask = Self::word_mask(bit_off, count);
                    let hit = word & mask;
                    if hit == 0 {
                        return Some(start);
                    }
                    let conflict = hit >> bit_off;
                    let highest_bit = 63 - conflict.leading_zeros() as usize;
                    start = start.checked_add(highest_bit + 1)?;
                    continue;
                } else {
                    // Spans 2 adjacent 64-bit words: check low and high word masks directly.
                    let lo_bits = 64 - bit_off;
                    let hi_bits = count - lo_bits;
                    let lo_mask = u64::MAX << bit_off;
                    let hi_mask = (1u64 << hi_bits) - 1;
                    let hi_hit = self.allocated_bits[word_idx + 1] & hi_mask;
                    if hi_hit != 0 {
                        let highest_hi = 63 - hi_hit.leading_zeros() as usize;
                        start = start.checked_add(lo_bits + highest_hi + 1)?;
                        continue;
                    }
                    let lo_hit = word & lo_mask;
                    if lo_hit != 0 {
                        let conflict = lo_hit >> bit_off;
                        let highest_lo = 63 - conflict.leading_zeros() as usize;
                        start = start.checked_add(highest_lo + 1)?;
                        continue;
                    }
                    return Some(start);
                }
            }

            // General multi-word span check using 64-bit masks.
            let mut offset = 0usize;
            let mut collision_at: Option<usize> = None;
            while offset < count {
                let cur = start + offset;
                let widx = cur >> 6;
                let boff = cur & 63;
                let chunk = (count - offset).min(64 - boff);
                let mask = Self::word_mask(boff, chunk);
                let bits = self.allocated_bits[widx] & mask;
                if bits != 0 {
                    let highest_in_word = 63 - bits.leading_zeros() as usize;
                    collision_at = Some(offset + (highest_in_word - boff));
                    break;
                }
                offset += chunk;
            }
            if let Some(rel) = collision_at {
                start = start.checked_add(rel + 1)?;
                continue;
            }
            return Some(start);
        }
        None
    }

    /// Allocates `count` contiguous 4 KiB frames aligned to `align_frames` (power of two, >= 1)
    /// and charges them to `vm_id`, starting from `next_cursor` with wrap-around.
    pub fn alloc_contiguous_for_vm(
        &mut self,
        vm_id: VmId,
        count: usize,
        align_frames: usize,
    ) -> Result<PhysAddr, MemoryError> {
        if count == 0 || !align_frames.is_power_of_two() {
            return Err(MemoryError::InvalidRequest);
        }
        if count > self.free_frames {
            return Err(MemoryError::OutOfMemory);
        }
        self.check_quota(vm_id, count)?;

        let base_frame_pfn = self.base_pa.page_number() as usize;
        let cursor = self.next_cursor;
        let found = self
            .find_contiguous_in_range(
                cursor,
                self.total_frames,
                count,
                align_frames,
                base_frame_pfn,
            )
            .or_else(|| {
                if cursor == 0 {
                    None
                } else {
                    let wrap_end = cursor.saturating_add(count - 1).min(self.total_frames);
                    self.find_contiguous_in_range(0, wrap_end, count, align_frames, base_frame_pfn)
                }
            });

        let start_idx = found.ok_or(MemoryError::OutOfMemory)?;

        // Mark allocated in 64-bit word chunks.
        let mut offset = 0usize;
        while offset < count {
            let cur = start_idx + offset;
            let w = cur >> 6;
            let boff = cur & 63;
            let chunk = (count - offset).min(64 - boff);
            self.allocated_bits[w] |= Self::word_mask(boff, chunk);
            offset += chunk;
        }
        self.owner_vm[start_idx..start_idx + count].fill(Some(vm_id));
        self.clear_and_zero_dirty_range(start_idx, count);

        self.free_frames -= count;
        let next = start_idx + count;
        self.next_cursor = if next >= self.total_frames { 0 } else { next };
        self.charge_quota_unchecked(vm_id, count);

        Ok(self.index_to_pa(start_idx))
    }

    /// Allocates a buddy block of `1 << order` contiguous, `2^order`-frame-aligned frames.
    pub fn alloc_buddy_order(&mut self, vm_id: VmId, order: u32) -> Result<PhysAddr, MemoryError> {
        if order >= 20 {
            return Err(MemoryError::InvalidRequest);
        }
        let count = 1usize << order;
        self.alloc_contiguous_for_vm(vm_id, count, count)
    }

    /// Allocates one zeroed 4 KiB frame charged to `vm_id` in O(1) amortized time.
    #[inline]
    pub fn alloc_frame_for_vm(&mut self, vm_id: VmId) -> Result<PhysAddr, MemoryError> {
        if self.free_frames == 0 {
            return Err(MemoryError::OutOfMemory);
        }
        self.check_quota(vm_id, 1)?;

        let start_word = self.next_cursor >> 6;
        let start_bit = self.next_cursor & 63;

        // 1. Fast path: check remaining bits in `start_word` from `start_bit`.
        let first_free_bits = (!self.allocated_bits[start_word]) >> start_bit;
        let (word_idx, bit_pos) = if first_free_bits != 0 {
            (
                start_word,
                start_bit + (first_free_bits.trailing_zeros() as usize),
            )
        } else {
            // 2. Wrap-around word scan without modulo division.
            let mut chosen = None;
            for (w, &word) in self.allocated_bits.iter().enumerate().skip(start_word + 1) {
                let free_bits = !word;
                if free_bits != 0 {
                    chosen = Some((w, free_bits.trailing_zeros() as usize));
                    break;
                }
            }
            if chosen.is_none() {
                for (w, &word) in self.allocated_bits[..=start_word].iter().enumerate() {
                    let free_bits = !word;
                    if free_bits != 0 {
                        chosen = Some((w, free_bits.trailing_zeros() as usize));
                        break;
                    }
                }
            }
            chosen.ok_or(MemoryError::OutOfMemory)?
        };

        let found_idx = (word_idx << 6) + bit_pos;
        let bit = 1u64 << bit_pos;
        self.allocated_bits[word_idx] |= bit;
        self.owner_vm[found_idx] = Some(vm_id);
        self.free_frames -= 1;
        let next = found_idx + 1;
        self.next_cursor = if next >= self.total_frames { 0 } else { next };
        if (self.dirty_bitmap[word_idx] & bit) != 0 {
            self.dirty_bitmap[word_idx] &= !bit;
            self.zero_frame_idx(found_idx);
        }
        self.charge_quota_unchecked(vm_id, 1);
        Ok(self.index_to_pa(found_idx))
    }

    /// Frees `count` contiguous 4 KiB frames starting at `pa`, catching double-frees and
    /// out-of-bounds addresses deterministically.
    pub fn try_dealloc_contiguous(
        &mut self,
        pa: PhysAddr,
        count: usize,
    ) -> Result<(), MemoryError> {
        if count == 0 {
            return Err(MemoryError::InvalidRequest);
        }
        let start_idx = self.pa_to_index(pa)?;
        let end_idx = start_idx
            .checked_add(count)
            .ok_or(MemoryError::InvalidAddress)?;
        if end_idx > self.total_frames {
            return Err(MemoryError::InvalidAddress);
        }

        // 1. Validate all frames are currently allocated using 64-bit word masks before mutating.
        let mut offset = 0usize;
        while offset < count {
            let cur = start_idx + offset;
            let w = cur >> 6;
            let boff = cur & 63;
            let chunk = (count - offset).min(64 - boff);
            let mask = Self::word_mask(boff, chunk);
            if (self.allocated_bits[w] & mask) != mask {
                self.double_free_events = self.double_free_events.saturating_add(1);
                return Err(MemoryError::DoubleFree);
            }
            offset += chunk;
        }

        // 2. Clear allocated bits and mark dirty in 64-bit word chunks.
        let mut offset = 0usize;
        while offset < count {
            let cur = start_idx + offset;
            let w = cur >> 6;
            let boff = cur & 63;
            let chunk = (count - offset).min(64 - boff);
            let mask = Self::word_mask(boff, chunk);
            self.allocated_bits[w] &= !mask;
            self.dirty_bitmap[w] |= mask;
            offset += chunk;
        }

        // 3. Batch-uncharge VM quotas across contiguous owner runs.
        let mut run_vm: Option<VmId> = None;
        let mut run_count = 0usize;
        for idx in start_idx..end_idx {
            if let Some(vm) = self.owner_vm[idx].take() {
                if run_vm == Some(vm) {
                    run_count += 1;
                } else {
                    if let Some(prev_vm) = run_vm {
                        self.uncharge_quota(prev_vm, run_count);
                    }
                    run_vm = Some(vm);
                    run_count = 1;
                }
            }
        }
        if let Some(prev_vm) = run_vm {
            self.uncharge_quota(prev_vm, run_count);
        }

        self.free_frames += count;
        Ok(())
    }

    /// Frees a single 4 KiB frame with strict double-free detection.
    #[inline]
    pub fn try_dealloc_frame(&mut self, pa: PhysAddr) -> Result<(), MemoryError> {
        let idx = self.pa_to_index(pa)?;
        let w = idx >> 6;
        let bit = 1u64 << (idx & 63);
        if (self.allocated_bits[w] & bit) == 0 {
            self.double_free_events = self.double_free_events.saturating_add(1);
            return Err(MemoryError::DoubleFree);
        }
        self.allocated_bits[w] &= !bit;
        self.dirty_bitmap[w] |= bit;
        if let Some(vm) = self.owner_vm[idx].take() {
            self.uncharge_quota(vm, 1);
        }
        self.free_frames += 1;
        if idx < self.next_cursor {
            self.next_cursor = idx;
        }
        Ok(())
    }

    /// Frees all frames currently attributed to `vm_id` (used during VM teardown/reclaim).
    pub fn reclaim_vm_frames(&mut self, vm_id: VmId) -> usize {
        let mut reclaimed = 0usize;
        let mut first_reclaimed: Option<usize> = None;
        for idx in 0..self.total_frames {
            if self.is_allocated(idx) && self.owner_vm[idx] == Some(vm_id) {
                self.clear_allocated(idx);
                self.mark_dirty(idx);
                self.owner_vm[idx] = None;
                if first_reclaimed.is_none() {
                    first_reclaimed = Some(idx);
                }
                reclaimed += 1;
            }
        }
        self.free_frames += reclaimed;
        self.uncharge_quota(vm_id, reclaimed);
        if let Some(first) = first_reclaimed {
            if first < self.next_cursor {
                self.next_cursor = first;
            }
        }
        reclaimed
    }

    #[inline(always)]
    fn pa_to_index(&self, pa: PhysAddr) -> Result<usize, MemoryError> {
        if !pa.is_page_aligned() {
            return Err(MemoryError::InvalidAddress);
        }
        let offset = pa
            .checked_offset_from(self.base_pa)
            .ok_or(MemoryError::InvalidAddress)?;
        let idx = usize::try_from(offset >> 12).map_err(|_| MemoryError::InvalidAddress)?;
        if idx >= self.total_frames {
            return Err(MemoryError::InvalidAddress);
        }
        Ok(idx)
    }

    #[inline(always)]
    fn index_to_pa(&self, idx: usize) -> PhysAddr {
        PhysAddr::new(self.base_pa.as_u64() + ((idx as u64) << 12))
    }

    #[inline(always)]
    fn zero_contiguous_frames(&mut self, start_idx: usize, count: usize) {
        match &mut self.backing {
            BackingStore::Identity => {
                let ptr = self.index_to_pa(start_idx).as_u64() as usize as *mut PageTable;
                // SAFETY: `start_idx..start_idx+count` is valid, exclusive, identity-mapped RAM.
                unsafe { core::ptr::write_bytes(ptr, 0, count) };
            }
            BackingStore::HostArena(tables) => {
                let ptr = tables[start_idx..start_idx + count].as_mut_ptr();
                // SAFETY: `tables[start_idx..start_idx+count]` is a valid contiguous `PageTable` slice.
                unsafe { core::ptr::write_bytes(ptr, 0, count) };
            }
        }
    }

    #[inline(always)]
    fn zero_frame_idx(&mut self, idx: usize) {
        self.zero_contiguous_frames(idx, 1);
    }
}

impl FrameAllocator for PhysFrameAllocator {
    #[inline]
    fn alloc_frame(&mut self) -> Option<PhysAddr> {
        self.alloc_frame_for_vm(VmId::HYPERVISOR).ok()
    }

    #[inline]
    unsafe fn dealloc_frame(&mut self, pa: PhysAddr) {
        let _ = self.try_dealloc_frame(pa);
    }

    #[inline]
    fn table_ref(&self, table_pa: PhysAddr) -> &PageTable {
        let idx = self
            .pa_to_index(table_pa)
            .expect("table_ref called with invalid physical address");
        match &self.backing {
            BackingStore::Identity => {
                // SAFETY: `pa_to_index` verified alignment and bounds in EL2 identity-mapped RAM.
                unsafe { identity_table_ref(table_pa) }
            }
            BackingStore::HostArena(tables) => &tables[idx],
        }
    }

    #[inline]
    fn table_mut(&mut self, table_pa: PhysAddr) -> &mut PageTable {
        let idx = self
            .pa_to_index(table_pa)
            .expect("table_mut called with invalid physical address");
        match &mut self.backing {
            BackingStore::Identity => {
                // SAFETY: `pa_to_index` verified alignment and exclusive `&mut self` access.
                unsafe { identity_table_mut(table_pa) }
            }
            BackingStore::HostArena(tables) => &mut tables[idx],
        }
    }
}

#[cfg(test)]
mod tests;
