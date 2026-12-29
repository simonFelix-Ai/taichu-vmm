// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Embedded AArch64 EL1 Guest Payload exercising Stage-2 isolation, vPL011 MMIO traps,
//! virtual timer (`CNTVCT_EL0`), virtual PCIe ECAM (`Vpci`), and Taichu HVC hypercalls.

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    r#"
.section .rodata
.balign 16
.globl _guest_el1_start
_guest_el1_start:
    /* Use the top of the entry page at either IPA width. Check a stack
       round trip before reporting MMIO or hypercall success. */
    adr x0, _guest_el1_start
    add x0, x0, #1, lsl #12
    mov sp, x0
    str x0, [sp, #-16]!
    ldr x1, [sp], #16
    cmp x1, x0
    b.ne _guest_fail

    /* 1. Trapped vPL011 MMIO writes at 0x0900_0000 (Data Abort EC=0x24 -> Vpl011) */
    movz x1, #0x0900, lsl #16
    adr x2, 10f
1:
    ldrb w0, [x2], #1
    cbz w0, 2f
    strb w0, [x1]           /* Plain store (no writeback) ensures ESR_EL2.ISV=1 */
    b 1b
2:

    /* 2. Read virtual timer CNTVCT_EL0 & CNTFRQ_EL0, program CNTV_CTL_EL0 masked */
    mrs x10, cntvct_el0
    mov x9, #256
3:
    sub x9, x9, #1
    cbnz x9, 3b
    mrs x11, cntvct_el0
    mrs x12, cntfrq_el0
    cmp x11, x10
    b.lo _guest_fail
    mov x13, #4096
    msr cntv_tval_el0, x13
    mov x13, #3             /* ENABLE=1 | IMASK=1 */
    msr cntv_ctl_el0, x13
    isb

    /* 3. Probe Vpci ECAM for IVSHMEM BDF 00:02.0 (0xB000_0000 + (2 << 12) = 0xB000_2000 -> wait: 00:02.0 is dev 2 << 15 = 0x1_0000 -> 0xB001_0000) */
    movz x1, #0xB001, lsl #16
    ldr w0, [x1]
    movz x3, #0x1AF4
    movk x3, #0x1110, lsl #16
    cmp w0, w3
    b.ne _guest_fail

    /* 4. HVC GET_VERSION (0x8600_0000) -> expects 0x0001_0000 */
    movz x0, #0x8600, lsl #16
    hvc #0
    movz x3, #0x0001, lsl #16
    cmp x0, x3
    b.ne _guest_fail

    /* 5. HVC CONSOLE_PUTCHAR (0x8600_0001) message */
    adr x2, 11f
4:
    ldrb w1, [x2], #1
    cbz w1, 5f
    movz x0, #0x8600, lsl #16
    movk x0, #0x0001
    hvc #0
    b 4b
5:

    /* 6. HVC IVSHMEM_NOTIFY (0x8600_0002, ch=0, target=1, vec=0) */
    movz x0, #0x8600, lsl #16
    movk x0, #0x0002
    mov x1, #0
    mov x2, #1
    mov x3, #0
    hvc #0
    cbnz x0, _guest_fail

    /* 6a. Hardware Cycle Microbenchmark A: 256x HVC GET_VERSION timed with CNTVCT_EL0 */
    isb
    mrs x20, cntvct_el0
    mov x24, #256
    movz x25, #0x8600, lsl #16
6:
    mov x0, x25
    hvc #0
    sub x24, x24, #1
    cbnz x24, 6b
    isb
    mrs x21, cntvct_el0
    sub x20, x21, x20

    /* 6b. Hardware Cycle Microbenchmark B: 64x Vpci ECAM MMIO reads timed with CNTVCT_EL0 */
    movz x26, #0xB001, lsl #16
    isb
    mrs x22, cntvct_el0
    mov x24, #64
7:
    ldr w0, [x26]
    sub x24, x24, #1
    cbnz x24, 7b
    isb
    mrs x23, cntvct_el0
    sub x21, x23, x22

    /* 7. HVC VM_SHUTDOWN (0x8600_0004) passing x1=hvc_256_ticks, x2=mmio_64_ticks */
    movz x0, #0x8600, lsl #16
    movk x0, #0x0004
    mov x1, x20
    mov x2, x21
    hvc #0

_guest_fail:
    /* Should never reach here; spin in WFI if an assertion failed */
    wfi
    b _guest_fail

.balign 4
10:
    .asciz "[EL1-GUEST] Stage-2 MMIO -> vPL011 UART OK\n"
.balign 4
11:
    .asciz "[EL1-GUEST] CNTVCT_EL0 + Vpci(0x1AF4:0x1110) + HVC(GET_VERSION/PUTCHAR/IVSHMEM) OK\n"
.balign 16
.globl _guest_el1_end
_guest_el1_end:
"#
);

/// Copies the embedded AArch64 EL1 guest binary into guest physical memory at `dest_pa`
/// and returns its size in bytes.
///
/// # Safety
/// `dest_pa` must identify a complete, page-aligned writable page inside both
/// the EL2 identity map and the target guest's Stage-2 RAM region.
pub unsafe fn install_embedded_guest(dest_pa: u64) -> usize {
    extern "C" {
        static _guest_el1_start: u8;
        static _guest_el1_end: u8;
    }
    let start = core::ptr::addr_of!(_guest_el1_start) as usize;
    let end = core::ptr::addr_of!(_guest_el1_end) as usize;
    let len = end - start;
    // The last 16 bytes are the smoke guest's stack.
    assert!((1..=taichu_arch::PAGE_SIZE - 16).contains(&len));
    // SAFETY: Caller guarantees `dest_pa` is valid writable RAM and does not overlap `_guest_el1_*`.
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, dest_pa as usize as *mut u8, len);
        taichu_arch::sysreg::sync_guest_code(dest_pa, len);
    }
    len
}

/// Exercise an installed four-level walk before the QEMU test guest starts.
/// No other CPU can use this VM yet. Restore the entry block before ERET.
#[cfg(all(feature = "qemu-ipa48", not(feature = "rk3588")))]
pub fn verify_installed_walk(
    stage2: &mut taichu_arch::mmu::Stage2PageTable,
    alloc: &mut taichu_core::PhysFrameAllocator,
    entry: u64,
) {
    use taichu_arch::mmu::{HardwareTlbInvalidator, SIZE_2M, SIZE_4K};
    use taichu_arch::GuestPhysAddr;

    fn probe(ipa: GuestPhysAddr) -> Option<u64> {
        let par: u64;
        // SAFETY: EL2 before guest entry, with EL1 Stage-1 off. Preserve
        // the guest's PAR_EL1 across the translation request.
        unsafe {
            core::arch::asm!(
                "mrs {saved}, par_el1",
                "at s12e1r, {ipa}",
                "isb",
                "mrs {result}, par_el1",
                "msr par_el1, {saved}",
                ipa = in(reg) ipa.as_u64(), result = out(reg) par, saved = out(reg) _,
                options(nostack),
            );
        }
        (par & 1 == 0).then_some(par & 0x0000_ffff_ffff_f000)
    }

    let mut tlb = HardwareTlbInvalidator;
    let base = GuestPhysAddr::new(entry & !(SIZE_2M - 1));
    let page = base.checked_add(SIZE_4K).unwrap();
    let (pa, attr) = stage2.translate(base, alloc).unwrap();
    let original = pa.checked_add(SIZE_4K).unwrap();
    let frames = alloc.used_frames();
    assert_eq!(probe(page), Some(original.as_u64()));
    for _ in 0..8 {
        stage2.unmap_region(page, SIZE_4K, alloc, &mut tlb).unwrap();
        assert_eq!(probe(page), None);
        assert_eq!(probe(base), Some(pa.as_u64()));
        stage2.map_region(page, pa, SIZE_4K, attr, alloc).unwrap();
        assert_eq!(probe(page), Some(pa.as_u64()));
        stage2.unmap_region(base, SIZE_2M, alloc, &mut tlb).unwrap();
        assert_eq!(probe(page), None);
        assert_eq!(alloc.used_frames(), frames);
        stage2.map_region(base, pa, SIZE_2M, attr, alloc).unwrap();
        assert_eq!(probe(page), Some(original.as_u64()));
        assert_eq!(alloc.double_free_events(), 0);
    }
    crate::kprintln!("[TAICHU-EL2] AT S12E1R verified Stage-2 split, remap and reclamation");
}
