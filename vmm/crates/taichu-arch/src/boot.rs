// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! ARM64 EL2 Boot entry (`_start`), BSS initialization, per-CPU stack setup, and secondary CPU park/wake.
//!
//! All `aarch64` assembly is gated behind `#[cfg(target_arch = "aarch64")]` so the crate
//! compiles and unit-tests cleanly on `x86_64` hosts.
//!
//! Linker contract for bare-metal `taichu-kernel`:
//! - `__bss_start` and `__bss_end` (8-byte aligned BSS bounds)
//! - `extern "C" fn rust_main(dtb_pa: u64) -> !` (primary CPU entry)
//! - Optional `extern "C" fn rust_secondary_main(cpu_id: u64) -> !` (or default WFE parker)

use core::sync::atomic::{AtomicU64, Ordering};

use crate::types::PhysAddr;

/// Maximum number of physical CPUs supported by the static EL2 boot stack pool.
pub const MAX_BOOT_CPUS: usize = 16;

/// Per-CPU EL2 boot stack size (64 KiB).
pub const BOOT_STACK_SIZE: usize = 64 * 1024;

/// MPIDR affinity field used as the physical CPU index on the boot target.
pub const CPU_AFFINITY_SHIFT: u32 = if cfg!(feature = "rk3588") { 8 } else { 0 };

/// 16-byte aligned per-CPU EL2 stack storage in `.bss`.
#[repr(C, align(16))]
pub struct BootStackPool {
    /// Raw stack bytes for up to [`MAX_BOOT_CPUS`] cores.
    pub stacks: [[u8; BOOT_STACK_SIZE]; MAX_BOOT_CPUS],
}

/// Static EL2 stack pool shared by `_start` and `_secondary_entry`.
#[no_mangle]
pub static mut TAICHU_BOOT_STACKS: BootStackPool = BootStackPool {
    stacks: [[0u8; BOOT_STACK_SIZE]; MAX_BOOT_CPUS],
};

/// Sentinel stored in [`TAICHU_BSS_READY`] before primary CPU finishes clearing `.bss`.
/// Non-zero so the linker places [`TAICHU_BSS_READY`] in `.data` rather than `.bss`.
const BSS_NOT_READY: u64 = 1;
/// Sentinel stored in [`TAICHU_BSS_READY`] once primary CPU has zeroed `.bss` and executed `DSB`.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
const BSS_READY: u64 = 2;

/// `.data`-resident barrier preventing secondary CPUs from reading `.bss` before CPU 0 zeroes it.
#[no_mangle]
pub static TAICHU_BSS_READY: AtomicU64 = AtomicU64::new(BSS_NOT_READY);

/// Per-CPU secondary wake mailbox (`0` = parked, non-zero = target entry address / wake signal).
#[no_mangle]
pub static TAICHU_SECONDARY_WAKE: [AtomicU64; MAX_BOOT_CPUS] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Signals a secondary CPU parked in WFE to wake up and jump to `entry_fn`.
pub fn wake_secondary_cpu(cpu_id: usize, entry_fn: fn(u64) -> !) -> bool {
    if cpu_id == 0 || cpu_id >= MAX_BOOT_CPUS {
        return false;
    }
    let mailbox = &TAICHU_SECONDARY_WAKE[cpu_id];
    mailbox.store(entry_fn as usize as u64, Ordering::Release);
    // SAFETY: The mailbox is static normal RAM. PSCI entry reads it with the MMU off.
    unsafe { crate::sysreg::clean_data_to_poc(mailbox.as_ptr() as u64, size_of::<u64>()) };
    crate::sysreg::sev();
    true
}

/// Returns the physical/link address of `_secondary_entry` for PSCI `CPU_ON`.
pub fn secondary_entry_addr() -> PhysAddr {
    #[cfg(target_arch = "aarch64")]
    {
        extern "C" {
            static _secondary_entry: u8;
        }
        // SAFETY: Taking the address of an assembly entry symbol without dereferencing it.
        let addr = unsafe { &_secondary_entry as *const u8 as u64 };
        PhysAddr::new(addr)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        PhysAddr::ZERO
    }
}

/// Computes the EL2 stack top virtual/physical address for `cpu_id`.
pub fn stack_top_for_cpu(cpu_id: usize) -> Option<u64> {
    if cpu_id >= MAX_BOOT_CPUS {
        return None;
    }
    let base = core::ptr::addr_of!(TAICHU_BOOT_STACKS) as u64;
    Some(base + ((cpu_id + 1) * BOOT_STACK_SIZE) as u64)
}

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    r#"
.section .text.boot, "ax"
.globl _start
_start:
    /* Mask DAIF interrupts immediately on EL2 entry */
    msr daifset, #0xf

    /* Preserve DTB physical address (x0) in callee-saved x19 */
    mov x19, x0

    /* Verify we are executing at EL2 (CurrentEL[3:2] == 2) */
    mrs x1, CurrentEL
    lsr x1, x1, #2
    cmp x1, #2
    b.ne _boot_halt

    /* Extract full affinity (Aff3|Aff2|Aff1|Aff0) to distinguish primary CPU (0) from secondaries */
    mrs x20, mpidr_el1
    ubfx x21, x20, #32, #8
    and x22, x20, #0x00ffffff
    orr x20, x22, x21, lsl #24
    cbnz x20, _secondary_affinity

    /* Primary CPU: clear .bss using linker symbols __bss_start .. __bss_end */
    ldr x10, =__bss_start
    ldr x11, =__bss_end
1:
    cmp x10, x11
    b.hs 2f
    str xzr, [x10], #8
    b 1b
2:
    dsb ish

    /* Publish BSS initialization completion to parked secondary CPUs */
    ldr x10, =TAICHU_BSS_READY
    mov x11, #{bss_ready}
    stlr x11, [x10]
    dsb sy
    sev

    /* Set primary CPU EL2 stack pointer: TAICHU_BOOT_STACKS + 64 KiB */
    ldr x10, =TAICHU_BOOT_STACKS
    mov x11, #{stack_size}
    add x10, x10, x11
    mov sp, x10

    /* Install EL2 exception vector table */
    ldr x10, =_el2_vectors
    msr vbar_el2, x10
    isb

    /* Jump to rust_main(dtb_pa: u64) -> ! */
    mov x0, x19
    bl rust_main
    b _boot_halt

_secondary_affinity:
    /* QEMU virt indexes Aff0, while RK3588 indexes Aff1. Reject other affinities. */
    bic x21, x20, #{cpu_affinity_mask}
    cbnz x21, _boot_halt
    lsr x20, x20, #{cpu_affinity_shift}

_secondary_park:
    /* Secondary CPUs reject out-of-range affinity / CPU IDs before touching shared pools */
    cmp x20, #{max_cpus}
    b.hs _boot_halt

    /* Wait until primary CPU finishes zeroing .bss before reading TAICHU_SECONDARY_WAKE */
    ldr x9, =TAICHU_BSS_READY
    sevl
4:
    wfe
    ldar x12, [x9]
    cmp x12, #{bss_ready}
    b.ne 4b

    /* Secondary CPUs wait on TAICHU_SECONDARY_WAKE[cpu_id] (SEVL avoids missed SEV) */
    ldr x10, =TAICHU_SECONDARY_WAKE
    lsl x11, x20, #3
    add x10, x10, x11
    sevl
3:
    wfe
    ldar x12, [x10]
    cbz x12, 3b

    /* Setup per-CPU EL2 stack: TAICHU_BOOT_STACKS + (cpu_id + 1) * stack_size */
    ldr x13, =TAICHU_BOOT_STACKS
    add x14, x20, #1
    mov x15, #{stack_size}
    mul x14, x14, x15
    add x13, x13, x14
    mov sp, x13

    /* Install EL2 vectors */
    ldr x13, =_el2_vectors
    msr vbar_el2, x13
    isb

    /* Call entry_fn(cpu_id) */
    mov x0, x20
    blr x12
    b _boot_halt

/* Entry point for PSCI CPU_ON(target_cpu, _secondary_entry, context_id_cpu_id) */
.globl _secondary_entry
_secondary_entry:
    msr daifset, #0xf
    /* Verify EL2 execution level */
    mrs x1, CurrentEL
    lsr x1, x1, #2
    cmp x1, #2
    b.ne _boot_halt

    mov x20, x0
    /* Reject primary CPU 0 and out-of-range IDs */
    cbz x20, _boot_halt
    cmp x20, #{max_cpus}
    b.hs _boot_halt

    ldr x13, =TAICHU_BOOT_STACKS
    add x14, x20, #1
    mov x15, #{stack_size}
    mul x14, x14, x15
    add x13, x13, x14
    mov sp, x13

    ldr x13, =_el2_vectors
    msr vbar_el2, x13
    isb

    ldr x10, =TAICHU_SECONDARY_WAKE
    lsl x11, x20, #3
    add x10, x10, x11
    ldar x12, [x10]
    cbz x12, _boot_halt
    mov x0, x20
    blr x12

_boot_halt:
    wfe
    b _boot_halt
"#,
    stack_size = const BOOT_STACK_SIZE,
    max_cpus = const MAX_BOOT_CPUS,
    bss_ready = const BSS_READY,
    cpu_affinity_shift = const CPU_AFFINITY_SHIFT,
    cpu_affinity_mask = const (0xffu64 << CPU_AFFINITY_SHIFT),
);

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_secondary(_cpu: u64) -> ! {
        unreachable!("dummy_secondary is never invoked on host")
    }

    #[test]
    fn stack_pool_and_secondary_wake_bounds() {
        let top0 = stack_top_for_cpu(0).unwrap();
        let top1 = stack_top_for_cpu(1).unwrap();
        assert_eq!(top1 - top0, BOOT_STACK_SIZE as u64);
        assert_eq!(top0 % 16, 0);
        assert!(stack_top_for_cpu(MAX_BOOT_CPUS).is_none());

        assert!(!wake_secondary_cpu(0, dummy_secondary));
        assert!(!wake_secondary_cpu(MAX_BOOT_CPUS, dummy_secondary));
        assert!(wake_secondary_cpu(1, dummy_secondary));
        assert_ne!(TAICHU_SECONDARY_WAKE[1].load(Ordering::Acquire), 0);
        // TAICHU_BSS_READY must start non-zero so it is placed in .data instead of .bss.
        assert_eq!(TAICHU_BSS_READY.load(Ordering::Acquire), BSS_NOT_READY);
    }
}
