// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use super::*;
use taichu_arch::mmu::{Stage2Attr, Stage2PageTable, TableLevels};
use taichu_arch::{GuestPhysAddr, PAGE_SIZE};

#[test]
fn allocator_double_free_quota_and_buddy() {
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 64).unwrap();
    let vm1 = VmId::new(1);
    alloc.set_vm_quota(vm1, 6);

    let f1 = alloc.alloc_frame_for_vm(vm1).unwrap();
    assert_eq!(alloc.vm_usage(vm1).unwrap().used_frames, 1);

    // Buddy order-2 = 4 frames aligned to 16 KiB
    let b4 = alloc.alloc_buddy_order(vm1, 2).unwrap();
    assert!(b4.is_aligned(4 * PAGE_SIZE as u64));
    assert_eq!(alloc.vm_usage(vm1).unwrap().used_frames, 5);

    // Quota exceeded on order-1 (2 frames -> 5 + 2 > 6)
    assert!(matches!(
        alloc.alloc_buddy_order(vm1, 1),
        Err(MemoryError::QuotaExceeded { .. })
    ));

    // Double free detection
    alloc.try_dealloc_frame(f1).unwrap();
    assert_eq!(alloc.try_dealloc_frame(f1), Err(MemoryError::DoubleFree));
    assert_eq!(alloc.double_free_events(), 1);

    // Free buddy block & reclaim
    alloc.try_dealloc_contiguous(b4, 4).unwrap();
    assert_eq!(alloc.free_frames(), 64);
}

#[test]
fn allocator_dirty_frame_zero_leak_security() {
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 16).unwrap();
    let vm1 = VmId::new(1);
    let vm2 = VmId::new(2);

    let pa = alloc.alloc_frame_for_vm(vm1).unwrap();
    alloc.table_mut(pa).entries.fill(0xDEAD_BEEF_CAFE_BABE);
    alloc.try_dealloc_frame(pa).unwrap();

    // Re-allocated frame for another VM MUST be zeroed!
    let pa2 = alloc.alloc_frame_for_vm(vm2).unwrap();
    assert_eq!(pa2, pa);
    assert!(alloc.table_ref(pa2).entries.iter().all(|&e| e == 0));

    // Contiguous wrap-around allocation & dirty zeroing
    let c1 = alloc.alloc_contiguous_for_vm(vm2, 8, 8).unwrap();
    alloc.table_mut(c1).entries[0] = 0x1234_5678;
    alloc.try_dealloc_contiguous(c1, 8).unwrap();
    let c2 = alloc.alloc_contiguous_for_vm(vm1, 8, 8).unwrap();
    assert_eq!(alloc.table_ref(c2).entries[0], 0);
}

#[test]
fn allocator_non_multiple_of_64_exhausts_cleanly() {
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 67).unwrap();
    let mut frames = Vec::new();
    for _ in 0..67 {
        frames.push(alloc.alloc_frame().unwrap());
    }
    assert!(alloc.alloc_frame().is_none());
    for pa in frames {
        alloc.try_dealloc_frame(pa).unwrap();
    }
    assert_eq!(alloc.free_frames(), 67);
}

#[test]
fn allocator_works_with_stage2_page_table() {
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 128).unwrap();
    let mut s2 =
        Stage2PageTable::try_new(VmId::DOM0, TableLevels::Level3_39Bit, &mut alloc).unwrap();
    s2.map_region(
        GuestPhysAddr::new(0x5000_0000),
        PhysAddr::new(0x5000_0000),
        0x20_0000,
        Stage2Attr::GUEST_RAM_RWX,
        &mut alloc,
    )
    .unwrap();
    let (pa, attr) = s2
        .translate(GuestPhysAddr::new(0x5000_1234), &alloc)
        .expect("must translate");
    assert_eq!(pa, PhysAddr::new(0x5000_1234));
    assert_eq!(attr, Stage2Attr::GUEST_RAM_RWX);
}

#[test]
fn allocator_overflow_unaligned_and_oob_rejections() {
    // Overflowing arena end address must be rejected.
    assert_eq!(
        PhysFrameAllocator::new_host_arena(PhysAddr::new(u64::MAX - 0xFFF), 2).err(),
        Some(MemoryError::InvalidRequest)
    );
    // Unaligned base or zero frames rejected.
    assert_eq!(
        PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0001), 4).err(),
        Some(MemoryError::InvalidRequest)
    );
    assert_eq!(
        PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 0).err(),
        Some(MemoryError::InvalidRequest)
    );

    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 32).unwrap();
    let vm = VmId::new(1);
    let pa = alloc.alloc_contiguous_for_vm(vm, 4, 1).unwrap();

    // Out-of-arena, underflow, unaligned, and usize::MAX overflow deallocs must fail cleanly.
    assert_eq!(
        alloc.try_dealloc_frame(PhysAddr::new(0x3FFF_F000)),
        Err(MemoryError::InvalidAddress)
    );
    assert_eq!(
        alloc.try_dealloc_frame(PhysAddr::new(0x4000_0004)),
        Err(MemoryError::InvalidAddress)
    );
    assert_eq!(
        alloc.try_dealloc_frame(PhysAddr::new(0x4000_0000 + 32 * PAGE_SIZE as u64)),
        Err(MemoryError::InvalidAddress)
    );
    assert_eq!(
        alloc.try_dealloc_contiguous(pa, usize::MAX),
        Err(MemoryError::InvalidAddress)
    );

    // Partial double-free must be atomic (no state or quota corruption).
    let f_mid = PhysAddr::new(pa.as_u64() + PAGE_SIZE as u64);
    alloc.try_dealloc_frame(f_mid).unwrap();
    assert_eq!(
        alloc.try_dealloc_contiguous(pa, 4),
        Err(MemoryError::DoubleFree)
    );
    assert_eq!(alloc.vm_usage(vm).unwrap().used_frames, 3);
    assert_eq!(alloc.free_frames(), 29);

    // Failed OOM allocation must not charge VM quota.
    assert_eq!(
        alloc.alloc_contiguous_for_vm(vm, 64, 1),
        Err(MemoryError::OutOfMemory)
    );
    assert_eq!(alloc.vm_usage(vm).unwrap().used_frames, 3);

    // Huge alignment must not overflow pfn + align_frames.
    assert_eq!(
        alloc.alloc_contiguous_for_vm(vm, 1, 1usize << 62),
        Err(MemoryError::OutOfMemory)
    );
}

#[test]
fn allocator_contiguous_selective_dirty_zeroing_and_cross_vm_isolation() {
    // Pool of 128 frames spanning two 64-bit bitmap words.
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4000_0000), 128).unwrap();
    let vm1 = VmId::new(1);
    let vm2 = VmId::new(40); // exercises ext_quotas (>= 32)
    alloc.set_vm_quota(vm2, 32);

    // Allocate frames 0..60 to advance cursor near word boundary (64).
    let prefix = alloc.alloc_contiguous_for_vm(vm1, 60, 1).unwrap();
    // Allocate 16 frames spanning word boundary [60..76], poison select frames, and free.
    let span = alloc.alloc_contiguous_for_vm(vm1, 16, 1).unwrap();
    for rel in [0u64, 3, 4, 5, 15] {
        let p = PhysAddr::new(span.as_u64() + rel * PAGE_SIZE as u64);
        alloc.table_mut(p).entries.fill(0xCAFE_BABE_1234_5678);
    }
    alloc.try_dealloc_contiguous(span, 16).unwrap();

    // Fill remaining frames [76..128] so next 16-frame alloc wraps back to [60..76].
    let suffix = alloc.alloc_contiguous_for_vm(vm1, 52, 1).unwrap();
    let span2 = alloc.alloc_contiguous_for_vm(vm2, 16, 1).unwrap();
    assert_eq!(span2, span);
    assert_eq!(alloc.vm_usage(vm2).unwrap().used_frames, 16);

    // Every frame across the word-boundary dirty span MUST be strictly zeroed for vm2!
    for rel in 0..16u64 {
        let p = PhysAddr::new(span2.as_u64() + rel * PAGE_SIZE as u64);
        assert!(
            alloc.table_ref(p).entries.iter().all(|&e| e == 0),
            "frame {} leaked non-zero bytes across VMs",
            rel
        );
    }

    // Reclaim all vm1 frames and verify quota + cursor update.
    let reclaimed = alloc.reclaim_vm_frames(vm1);
    assert_eq!(reclaimed, 112);
    assert_eq!(alloc.vm_usage(vm1).unwrap().used_frames, 0);
    assert_eq!(alloc.free_frames(), 112);
    let _ = (prefix, suffix);
}
