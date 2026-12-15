// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Deterministic `#![no_std]` EL2 heap allocator using an O(1) segregated size-class
//! freelist (`32B..=4096B`, 8 power-of-two classes) backed by a 4 KiB-aligned static 4 MiB
//! `.bss` arena, with in-place same-class `realloc` and LIFO bump rewind for oversized blocks.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::null_mut;

use taichu_core::IrqSafeSpinLock;

const HEAP_SIZE: usize = 4 * 1024 * 1024;
const MIN_BLOCK_SHIFT: usize = 5; // 32 bytes
const MAX_BLOCK_SHIFT: usize = 12; // 4096 bytes
const NUM_CLASSES: usize = MAX_BLOCK_SHIFT - MIN_BLOCK_SHIFT + 1; // 8 classes: 32..=4096
const MIN_BLOCK_SIZE: usize = 1 << MIN_BLOCK_SHIFT;
const MAX_SLAB_BLOCK: usize = 1 << MAX_BLOCK_SHIFT;

#[repr(C)]
struct FreeNode {
    next: *mut FreeNode,
}

#[repr(C, align(4096))]
struct HeapArena {
    data: UnsafeCell<[u8; HEAP_SIZE]>,
}

// SAFETY: Access is serialized via `IrqSafeSpinLock<SegregatedAllocatorState>`.
unsafe impl Sync for HeapArena {}

static HEAP_ARENA: HeapArena = HeapArena {
    data: UnsafeCell::new([0u8; HEAP_SIZE]),
};

struct SegregatedAllocatorState {
    free_lists: [*mut FreeNode; NUM_CLASSES],
    bump_offset: usize,
    active_bytes: usize,
    total_allocs: usize,
    freelist_hits: usize,
    freelist_reclaims: usize,
}

// SAFETY: Pointers in `free_lists` refer exclusively to aligned blocks inside `HEAP_ARENA`
// and are accessed only while holding `ALLOC_LOCK`.
unsafe impl Send for SegregatedAllocatorState {}

impl SegregatedAllocatorState {
    const fn new() -> Self {
        Self {
            free_lists: [null_mut(); NUM_CLASSES],
            bump_offset: 0,
            active_bytes: 0,
            total_allocs: 0,
            freelist_hits: 0,
            freelist_reclaims: 0,
        }
    }

    #[inline(always)]
    fn size_class(size: usize, align: usize) -> Option<(usize, usize)> {
        let req = size.max(align).max(MIN_BLOCK_SIZE);
        if req > MAX_SLAB_BLOCK {
            return None;
        }
        let block_size = req.next_power_of_two();
        let cls = (block_size.trailing_zeros() as usize) - MIN_BLOCK_SHIFT;
        Some((cls, block_size))
    }

    #[inline(always)]
    fn bump_alloc(&mut self, size: usize, align: usize) -> *mut u8 {
        let base = HEAP_ARENA.data.get() as usize;
        let current = base + self.bump_offset;
        let eff_align = align.max(8);
        let Some(up) = current.checked_add(eff_align - 1) else {
            return null_mut();
        };
        let aligned = up & !(eff_align - 1);
        let Some(end) = aligned.checked_add(size) else {
            return null_mut();
        };
        let new_offset = end - base;
        if new_offset > HEAP_SIZE {
            return null_mut();
        }
        self.bump_offset = new_offset;
        aligned as *mut u8
    }
}

static ALLOC_LOCK: IrqSafeSpinLock<SegregatedAllocatorState> =
    IrqSafeSpinLock::new(SegregatedAllocatorState::new());

/// Deterministic O(1) segregated-freelist EL2 global allocator.
pub struct KernelAllocator;

#[global_allocator]
static GLOBAL_ALLOC: KernelAllocator = KernelAllocator;

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(1);
        let align = layout.align().max(8);
        let mut guard = ALLOC_LOCK.lock();

        if let Some((cls, block_size)) = SegregatedAllocatorState::size_class(size, align) {
            let head = guard.free_lists[cls];
            if !head.is_null() {
                // SAFETY: `head` was placed into `free_lists[cls]` on a prior `dealloc` of a valid
                // `block_size`-byte aligned block and is exclusively locked here.
                let next = unsafe { (*head).next };
                guard.free_lists[cls] = next;
                guard.freelist_hits += 1;
                guard.active_bytes += block_size;
                guard.total_allocs += 1;
                return head as *mut u8;
            }
            let ptr = guard.bump_alloc(block_size, block_size);
            if !ptr.is_null() {
                guard.active_bytes += block_size;
                guard.total_allocs += 1;
            }
            return ptr;
        }

        let ptr = guard.bump_alloc(size, align);
        if !ptr.is_null() {
            guard.active_bytes += size;
            guard.total_allocs += 1;
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        let base = HEAP_ARENA.data.get() as usize;
        let addr = ptr as usize;
        if addr < base || addr >= base + HEAP_SIZE {
            return;
        }
        let size = layout.size().max(1);
        let align = layout.align().max(8);
        let mut guard = ALLOC_LOCK.lock();

        if let Some((cls, block_size)) = SegregatedAllocatorState::size_class(size, align) {
            let node = ptr as *mut FreeNode;
            // SAFETY: `ptr` points to a previously allocated `block_size >= 32`-byte aligned block
            // inside `HEAP_ARENA`, which is large enough to hold `FreeNode`.
            unsafe {
                (*node).next = guard.free_lists[cls];
            }
            guard.free_lists[cls] = node;
            guard.active_bytes = guard.active_bytes.saturating_sub(block_size);
            guard.freelist_reclaims += 1;
        } else {
            // Reclaim oversized bump allocations LIFO when freed from the top of the bump frontier.
            if addr.checked_add(size) == Some(base + guard.bump_offset) {
                guard.bump_offset = addr - base;
                guard.freelist_reclaims += 1;
            }
            guard.active_bytes = guard.active_bytes.saturating_sub(size);
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size().max(1);
        let req_size = new_size.max(1);
        let align = layout.align().max(8);

        // Fast O(1) in-place realloc when old and new layouts fall in the exact same slab class.
        if let (Some((old_cls, _)), Some((new_cls, _))) = (
            SegregatedAllocatorState::size_class(old_size, align),
            SegregatedAllocatorState::size_class(req_size, align),
        ) {
            if old_cls == new_cls {
                return ptr;
            }
        }

        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return null_mut();
        };
        // SAFETY: Forwarding to `self.alloc`, `copy_nonoverlapping`, and `self.dealloc` with
        // valid disjoint pointers per the `GlobalAlloc::realloc` contract.
        unsafe {
            let new_ptr = self.alloc(new_layout);
            if !new_ptr.is_null() {
                core::ptr::copy_nonoverlapping(ptr, new_ptr, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
            new_ptr
        }
    }
}

/// Snapshot of kernel heap usage and O(1) freelist counters.
#[allow(dead_code)]
pub struct HeapStats {
    pub active_bytes: usize,
    pub total_bytes: usize,
    pub bump_bytes: usize,
    pub total_allocs: usize,
    pub freelist_hits: usize,
    pub freelist_reclaims: usize,
}

/// Returns current [`HeapStats`] for EL2 shutdown/telemetry reporting.
#[allow(dead_code)]
pub fn heap_stats() -> HeapStats {
    let guard = ALLOC_LOCK.lock();
    HeapStats {
        active_bytes: guard.active_bytes,
        total_bytes: HEAP_SIZE,
        bump_bytes: guard.bump_offset,
        total_allocs: guard.total_allocs,
        freelist_hits: guard.freelist_hits,
        freelist_reclaims: guard.freelist_reclaims,
    }
}
