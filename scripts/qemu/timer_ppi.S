// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// EL1 probe for test_timer_ppi.py. Arm CNTV before virtual PPI 27 is enabled.
// First cancel an expired timer. Then test two local enables and one remote
// enable from vCPU 1, without reprogramming the timer after it expires.

    b start
    .org 56
    .ascii "ARMd"
    .org 64
start:
    msr daifset, #0xf
    ldr x20, =0x09000000           // PL011
    ldr x21, =0x080b0100           // vGICR_ISENABLER0 for vCPU 0
    mov x22, #(1 << 27)
    mov x0, #1
    msr icc_sre_el1, x0
    isb
    mov x0, #0xff
    msr icc_pmr_el1, x0
    mov x0, #1
    msr icc_igrpen1_el1, x0
    isb
    ldr x1, =0x08000000
    mov w0, #0x22
    str w0, [x1]                   // vGICD_CTLR
    mrs x23, cntfrq_el0
    mov x0, #100
    udiv x23, x23, x0             // ten milliseconds
    mov x24, #4
repeat:
    str w22, [x21, #0x80]          // disable virtual PPI 27
    msr cntv_tval_el0, xzr
    mov x0, #1
    msr cntv_ctl_el0, x0          // already expired, guest IMASK clear
    isb
    bl settle
    mrs x3, cntv_ctl_el0
    adr x4, masked
    and x3, x3, #7
    cmp x3, #5                    // ISTATUS and ENABLE, no IMASK
    b.ne report
    mrs x3, icc_iar1_el1
    adr x4, early
    cmp x3, #1023
    b.ne report
    .ifdef MANAGED_SLOT
    // Leave the PPI deferred across the managed slot's shutdown.
    adr x4, retiring
    b report
    .endif
    cmp x24, #4
    b.ne deliver
    msr cntv_ctl_el0, xzr          // cancel while the PPI is deferred
    isb
    str w22, [x21]
    bl settle
    mrs x3, icc_iar1_el1
    adr x4, stale
    cmp x3, #1023
    b.ne report
    sub x24, x24, #1
    b repeat
deliver:
    cmp x24, #1
    b.eq remote
    str w22, [x21]                 // re-enable without reprogramming CNTV
    b poll
remote:
    // Start vCPU 1 to enable vCPU 0's PPI via its redistributor.
    mov x0, #3
    movk x0, #0xc400, lsl #16     // PSCI CPU_ON
    mov x1, #1
    adr x2, secondary
    mov x3, #0
    hvc #0
    adr x4, failed
    cbnz x0, report
    mrs x23, cntfrq_el0           // allow a second for secondary startup
poll:
    isb
    mrs x1, cntvct_el0
2:  mrs x3, icc_iar1_el1
    cmp x3, #27
    b.eq ack
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 2b
    adr x4, lost
    b report
ack:
    msr cntv_ctl_el0, xzr
    isb
    msr icc_eoir1_el1, x3
    isb
    subs x24, x24, #1
    b.ne repeat
    adr x4, success
report:
    ldrb w0, [x4], #1
    cbz w0, shutdown
    str w0, [x20]
    b report
shutdown:
    mov x0, #8
    movk x0, #0x8400, lsl #16
    hvc #0                         // PSCI SYSTEM_OFF
    b .
secondary:
    ldr x21, =0x080b0100
    mov x22, #(1 << 27)
    str w22, [x21]
3:  wfi
    b 3b
settle:
    mrs x1, cntvct_el0
1:  mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 1b
    ret
stale:  .asciz "TIMER: canceled interrupt delivered\r\n"
retiring: .asciz "TIMER: slot exiting with deferred interrupt\r\n"
failed: .asciz "TIMER: secondary startup failed\r\n"
masked: .asciz "TIMER: guest CNTV_CTL changed\r\n"
early:  .asciz "TIMER: interrupt delivered while disabled\r\n"
lost:   .asciz "TIMER: interrupt lost after enable\r\n"
success:.asciz "TIMER: three deferred interrupts delivered\r\n"
