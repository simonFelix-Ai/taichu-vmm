// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

/*
 * Taichu ARMv8-A EL2 Exception Vector Table & Trap Context Save/Restore
 *
 * TrapFrame layout (total size = 304 = 0x130 bytes, 16-byte aligned):
 *   0x000..0x0F0 : x0..x29
 *   0x0F0        : x30 (LR)
 *   0x0F8        : sp_el0
 *   0x100        : sp_el1
 *   0x108        : elr_el2
 *   0x110        : spsr_el2
 *   0x118        : esr_el2
 *   0x120        : far_el2
 *   0x128        : hpfar_el2
 */

.macro vec_entry id
.balign 128
    sub sp, sp, #304
    stp x0, x1, [sp, #0]
    mov x1, #\id
    b _el2_trap_common
.endm

.section .text.vectors, "ax"
.balign 2048
.globl _el2_vectors
_el2_vectors:
    /* Current EL with SP_EL0 (EL2t): indices 0..3 */
    vec_entry 0
    vec_entry 1
    vec_entry 2
    vec_entry 3

    /* Current EL with SP_ELx (EL2h): indices 4..7 */
    vec_entry 4
    vec_entry 5
    vec_entry 6
    vec_entry 7

    /* Lower EL using AArch64: indices 8..11 */
    vec_entry 8
    vec_entry 9
    vec_entry 10
    vec_entry 11

    /* Lower EL using AArch32: indices 12..15 */
    vec_entry 12
    vec_entry 13
    vec_entry 14
    vec_entry 15

_el2_trap_common:
    /* x0 and x1 are already saved at [sp, #0]; x1 holds vector_id (0..15). */
    stp x2, x3,   [sp, #0x10]
    stp x4, x5,   [sp, #0x20]
    stp x6, x7,   [sp, #0x30]
    stp x8, x9,   [sp, #0x40]
    stp x10, x11, [sp, #0x50]
    stp x12, x13, [sp, #0x60]
    stp x14, x15, [sp, #0x70]
    stp x16, x17, [sp, #0x80]
    stp x18, x19, [sp, #0x90]
    stp x20, x21, [sp, #0xA0]
    stp x22, x23, [sp, #0xB0]
    stp x24, x25, [sp, #0xC0]
    stp x26, x27, [sp, #0xD0]
    stp x28, x29, [sp, #0xE0]

    mrs x19, sp_el0
    stp x30, x19, [sp, #0xF0]

    mrs x20, sp_el1
    mrs x4, elr_el2
    stp x20, x4,  [sp, #0x100]

    mrs x5, spsr_el2
    mrs x6, esr_el2
    stp x5, x6,   [sp, #0x110]

    /* Only read FAR_EL2 / HPFAR_EL2 for synchronous abort/fault classes (EC >= 0x20) */
    tst x1, #3
    b.ne 1f
    ubfx x7, x6, #26, #6
    cmp x7, #0x20
    b.lo 1f
    mrs x7, far_el2
    mrs x8, hpfar_el2
    stp x7, x8,   [sp, #0x120]
    b 2f
1:
    stp xzr, xzr, [sp, #0x120]
2:

    /* Call Rust dispatcher: taichu_el2_trap_dispatch(frame: *mut TrapFrame, vector_id: u64)
     * AAPCS64 preserves callee-saved x19 (saved sp_el0) and x20 (saved sp_el1). */
    mov x0, sp
    /* x1 already holds vector_id */
    bl taichu_el2_trap_dispatch

    /* Restore exception return state from TrapFrame (skip unchanged sp_el0/sp_el1 msr) */
    ldp x3, x4,   [sp, #0x100]
    cmp x3, x20
    b.eq 3f
    msr sp_el1, x3
3:
    msr elr_el2, x4

    ldr x5,       [sp, #0x110]
    msr spsr_el2, x5

    ldp x30, x2,  [sp, #0xF0]
    cmp x2, x19
    b.eq 4f
    msr sp_el0, x2
4:

    ldp x28, x29, [sp, #0xE0]
    ldp x26, x27, [sp, #0xD0]
    ldp x24, x25, [sp, #0xC0]
    ldp x22, x23, [sp, #0xB0]
    ldp x20, x21, [sp, #0xA0]
    ldp x18, x19, [sp, #0x90]
    ldp x16, x17, [sp, #0x80]
    ldp x14, x15, [sp, #0x70]
    ldp x12, x13, [sp, #0x60]
    ldp x10, x11, [sp, #0x50]
    ldp x8, x9,   [sp, #0x40]
    ldp x6, x7,   [sp, #0x30]
    ldp x4, x5,   [sp, #0x20]
    ldp x2, x3,   [sp, #0x10]
    ldp x0, x1,   [sp, #0x00]

    add sp, sp, #304
    eret

/*
 * Enter guest or resume a TrapFrame directly without popping from SP_EL2.
 * void el2_restore_and_eret(const TrapFrame *frame)
 * x0 = pointer to TrapFrame
 */
.globl el2_restore_and_eret
el2_restore_and_eret:
    ldp x3, x4,   [x0, #0x100]
    msr sp_el1, x3
    msr elr_el2, x4

    ldr x5,       [x0, #0x110]
    msr spsr_el2, x5

    ldp x30, x2,  [x0, #0xF0]
    msr sp_el0, x2

    ldp x28, x29, [x0, #0xE0]
    ldp x26, x27, [x0, #0xD0]
    ldp x24, x25, [x0, #0xC0]
    ldp x22, x23, [x0, #0xB0]
    ldp x20, x21, [x0, #0xA0]
    ldp x18, x19, [x0, #0x90]
    ldp x16, x17, [x0, #0x80]
    ldp x14, x15, [x0, #0x70]
    ldp x12, x13, [x0, #0x60]
    ldp x10, x11, [x0, #0x50]
    ldp x8, x9,   [x0, #0x40]
    ldp x6, x7,   [x0, #0x30]
    ldp x4, x5,   [x0, #0x20]
    ldp x2, x3,   [x0, #0x10]
    ldp x0, x1,   [x0, #0x00]
    eret
