/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
.section .text.boot, "ax"
.global _start
_start:
    msr daifset, #0xf
    msr spsel, #0
    ldr x0, =__system_stack_top
    mov sp, x0
    msr spsel, #1
    ldr x0, =__exception_stack_top
    mov sp, x0
    msr spsel, #0

    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    ldr x0, =vectors
    msr vbar_el1, x0
    isb

    ldr x0, =__bss_start
    ldr x1, =__bss_end
1:
    cmp x0, x1
    b.hs 2f
    str xzr, [x0], #8
    b 1b
2:
    bl guest_main
    b fatal

.macro vector handler
    .balign 128
    b \handler
.endm

.section .text.vectors, "ax"
.balign 2048
vectors:
    /* ThreadX runs in EL1t, using SP_EL0 for both thread and system stacks. */
    vector fatal
    vector irq
    vector fatal
    vector fatal

    /* Current EL with SP_EL1 */
    vector fatal
    vector fatal
    vector fatal
    vector fatal

    /* Lower EL AArch64 */
    vector fatal
    vector fatal
    vector fatal
    vector fatal

    /* Lower EL AArch32 */
    vector fatal
    vector fatal
    vector fatal
    vector fatal

.section .text.irq, "ax"
irq:
    msr spsel, #0
    stp x29, x30, [sp, #-16]!
    bl _tx_thread_context_save
    bl guest_irq
    b _tx_thread_context_restore

fatal:
    msr daifset, #0xf
    msr spsel, #1
    mrs x0, esr_el1
    mrs x1, elr_el1
    bl guest_fault
1:
    wfi
    b 1b
