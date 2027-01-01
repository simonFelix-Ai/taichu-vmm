// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Keep IRQ exceptions masked. ICC_IAR1_EL1 polls do not exit to EL2, so
// delivery to a remote PE requires the hypervisor to send a real wakeup.
    b start
    .org 56
    .ascii "ARMd"
    .org 64
init:
    msr daifset, #0xf
    ldr x20, =0x09000000           // PL011
    ldr x21, =0x08000000           // GICD
    ldr x22, =0x080b0000           // vCPU 0 GICR SGI frame
    ldr x24, =0x080d0000           // vCPU 1 GICR SGI frame
    ldr x25, =0x50300000           // mailbox in Linux guest RAM
    mrs x23, cntfrq_el0
    lsl x23, x23, #1               // two seconds per wait
    mov x26, #(1 << 27)            // SPI 91 or PPI 27
    mov x27, #(1 << 23)            // software PPI 23
    mov x0, #1
    msr icc_sre_el1, x0
    isb
    mov x0, #0xff
    msr icc_pmr_el1, x0
    mov x0, #1
    msr icc_igrpen1_el1, x0
    isb
    ret

start:
    bl init
    str wzr, [x25]
    mov w0, #0x22
    str w0, [x21]

    // Two writes before ack coalesce. A cleared, unacknowledged SGI
    // must be withdrawn from the hardware LR as well as the bitmap.
    adr x4, sgi
    mov x28, #1
    movk x28, #0x700, lsl #16      // SGI 7 -> vCPU 0
    msr icc_sgi1r_el1, x28
    isb
    mov w0, #(1 << 7)
    str w0, [x22, #0x280]
    bl expect_none
    msr icc_sgi1r_el1, x28
    isb
    msr icc_sgi1r_el1, x28
    mov x5, #7
    bl receive
    msr icc_eoir1_el1, x3
    isb
    ldr w0, [x22, #0x300]
    tbnz w0, #7, report
    bl expect_none

    adr x4, spi
    str w26, [x21, #0x108]         // enable SPI 91
    str w26, [x21, #0x308]         // mark active before requesting delivery
    str w26, [x21, #0x208]
    bl expect_none
    str w26, [x21, #0x388]         // clearing active releases the occurrence
    mov x5, #91
    bl receive
    msr icc_eoir1_el1, x3
    isb
    bl expect_none
    str w26, [x21, #0x208]
    ldr w0, [x21, #0x208]
    tbz w0, #27, report
    str w26, [x21, #0x288]
    bl expect_none
    str w26, [x21, #0x208]
    str w26, [x21, #0x188]         // disable preserves the pending occurrence
    bl expect_none
    str wzr, [x21]
    str w26, [x21, #0x108]
    bl expect_none
    mov w0, #0x22
    str w0, [x21]
    str w26, [x21, #0x208]         // still only one pending occurrence
    mov x5, #91
    bl receive
    ldr w0, [x21, #0x308]          // first MMIO after ack sees active
    tbz w0, #27, report
    ldr w0, [x21, #0x208]
    tbnz w0, #27, report
    str w26, [x21, #0x208]         // a new occurrence *during* active survives
    msr icc_eoir1_el1, x3
    isb
    bl receive
    msr icc_eoir1_el1, x3
    isb
    ldr w0, [x21, #0x308]
    tbnz w0, #27, report
    bl expect_none

    // The emulated UART is idle. Lowering its input line on every MMIO
    // exit must not discard an explicit pending write for the same SPI.
    adr x4, uart
    mov w0, #2
    str w0, [x21, #0x104]
    str w0, [x21, #0x204]
    ldr w0, [x21, #0x204]
    tbz w0, #1, report
    mov w5, #33
    bl receive
    msr icc_eoir1_el1, x3
    isb
    bl expect_none

    // Cancel a real timer PPI after withdrawing its LR. The next physical
    // interrupt must still fire even though the guest never EOI'd the first.
    adr x4, timer
    str w26, [x22, #0x100]
    msr cntv_tval_el0, xzr
    mov x0, #1
    msr cntv_ctl_el0, x0
    isb
    mrs x1, cntvct_el0
1:  ldr w0, [x22, #0x200]
    tbnz w0, #27, 2f
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 1b
    b report
2:  msr cntv_ctl_el0, xzr
    isb
    str w26, [x22, #0x180]
    str w26, [x22, #0x280]
    str w26, [x22, #0x100]
    bl expect_none
    msr cntv_tval_el0, xzr
    mov x0, #1
    msr cntv_ctl_el0, x0
    mov x5, #27
    bl receive
    msr cntv_ctl_el0, xzr
    isb
    // Re-pend a real timer while its hardware LR is active. Polling
    // IAR after EOI does not itself give EL2 a chance to refill the LR.
    adr x4, repend
    str w26, [x22, #0x200]
    msr icc_eoir1_el1, x3
    isb
    bl receive
    msr icc_eoir1_el1, x3
    isb
    bl expect_none
    // The original physical interrupt must have been deactivated once.
    // Canceling a further software occurrence must not retire the active one.
    msr cntv_tval_el0, xzr
    mov x0, #1
    msr cntv_ctl_el0, x0
    bl receive
    msr cntv_ctl_el0, xzr
    isb
    str w26, [x22, #0x200]
    str w26, [x22, #0x280]
    ldr w0, [x22, #0x300]
    tbz w0, #27, report
    msr icc_eoir1_el1, x3
    isb
    bl expect_none

    // Reverse the order. Give the physical timer time to reach EL2 while
    // the software occurrence is still pending, before the first IAR.
    adr x4, coalesce
    str w26, [x22, #0x200]
    msr cntv_tval_el0, xzr
    mov x0, #1
    msr cntv_ctl_el0, x0
    isb
    mrs x1, cntvct_el0
1:  mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23, lsr #6
    b.lo 1b
    mov x5, #27
    bl receive
    msr cntv_ctl_el0, xzr
    isb
    msr icc_eoir1_el1, x3
    isb
    ldr w0, [x22, #0x200]
    tbnz w0, #27, report
    bl expect_none

    adr x4, remote
    mov x0, #3
    movk x0, #0xc400, lsl #16      // PSCI CPU_ON
    mov x1, #1
    adr x2, secondary
    mov x3, #0
    hvc #0
    cbnz x0, report
    mov w5, #1
    bl wait_peer
    str w27, [x24, #0x200]         // pending before remote enable
    str w27, [x24, #0x100]
    mov w5, #2
    bl wait_peer
    str w27, [x24, #0x200]         // re-pend during remote active
    mov w0, #3
    stlr w0, [x25]

    // Transfer a resident SPI in both directions. In the second case
    // vCPU 0 must wait for the old owner to relinquish its hardware LR.
    adr x4, route
    mov w5, #4
    bl wait_peer
    str w26, [x21, #0x208]
    mov x0, #1
    str x0, [x21, #0x62d8]         // IROUTER[91] -> vCPU 1
    bl expect_none
    mov w5, #5
    bl wait_peer
    str w26, [x21, #0x208]         // re-pend during remote active
    mov w0, #6
    stlr w0, [x25]
    mov w5, #7
    bl wait_peer
    str xzr, [x21, #0x62d8]        // IROUTER[91] -> vCPU 0
    mov x5, #91
    bl receive
    msr icc_eoir1_el1, x3
    isb
    // An unacknowledged shared interrupt must survive the LR reset
    // when its target powers off. Start that CPU again after OFF.
    adr x4, hotplug
    mov w0, #8
    stlr w0, [x25]
    mrs x8, cntvct_el0
1:  mov x0, #4
    movk x0, #0xc400, lsl #16      // PSCI AFFINITY_INFO
    mov x1, #1
    mov x2, #0
    hvc #0
    cmp x0, #1
    b.eq 2f
    mrs x9, cntvct_el0
    sub x9, x9, x8
    cmp x9, x23
    b.lo 1b
    b report
2:  mov x0, #3
    movk x0, #0xc400, lsl #16      // PSCI CPU_ON
    mov x1, #1
    adr x2, restarted
    mov x3, #0
    hvc #0
    cbnz x0, report
    adr x4, priority
    mov w5, #9
    bl wait_peer
    mov w0, #0x10
    strb w0, [x24, #0x417]         // raise vCPU 1's PPI 23 above its PMR
    mov w5, #10
    bl wait_peer
    mov w0, #0x10
    strb w0, [x21, #0x45b]         // raise SPI 91, also routed to vCPU 1
    b .
secondary:
    bl init
    adr x4, remote
    mov w0, #1
    stlr w0, [x25]
    mov x5, #23
    bl receive
    // No trap after IAR. The other CPU's last snapshot of this LR can
    // still say Pending, although this CPU has already acknowledged it.
    mov w0, #2
    stlr w0, [x25]
    mov w5, #3
    bl wait_peer
    msr icc_eoir1_el1, x3
    isb
    mov x5, #23
    bl receive
    msr icc_eoir1_el1, x3
    isb
    adr x4, route
    mov w0, #4
    stlr w0, [x25]
    mov x5, #91
    bl receive
    mov w0, #5
    stlr w0, [x25]
    mov w5, #6
    bl wait_peer
    msr icc_eoir1_el1, x3
    isb
    mov x5, #91
    bl receive
    msr icc_eoir1_el1, x3
    isb
    str w26, [x21, #0x208]
    mov w0, #7
    stlr w0, [x25]
    mov w5, #8
    bl wait_peer
    adr x4, hotplug
    mov x0, #1
    str x0, [x21, #0x62d8]
    str w26, [x21, #0x208]
    mov x0, #2
    movk x0, #0x8400, lsl #16      // PSCI CPU_OFF
    hvc #0
    b report
restarted:
    bl init
    adr x4, hotplug
    mov x5, #91
    bl receive
    msr icc_eoir1_el1, x3
    isb
    bl expect_none

    // All 16 SGIs are masked by PMR but fill the available LRs. A remote
    // priority write must wake us even when the affected IRQ has no LR.
    adr x4, priority
    mov w0, #0x40
    msr icc_pmr_el1, x0
    isb
    mov w0, #0xffff
    str w0, [x24, #0x200]
    str w27, [x24, #0x100]
    str w27, [x24, #0x200]
    mov w0, #9
    stlr w0, [x25]
    mov w5, #23
    bl receive
    msr icc_eoir1_el1, x3
    isb
    str w26, [x21, #0x208]
    mov w0, #10
    stlr w0, [x25]
    mov w5, #91
    bl receive
    msr icc_eoir1_el1, x3
    isb
    mov w0, #0xffff
    str w0, [x24, #0x280]
    bl expect_none
    adr x4, success
    b report
wait_peer:
    mrs x1, cntvct_el0
1:  ldar w0, [x25]
    cmp w0, w5
    b.eq 2f
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 1b
    b report
2:  ret
expect_none:
    isb
    mrs x3, icc_iar1_el1
    cmp x3, #1023
    b.ne report
    ret
receive:
    isb
    mrs x1, cntvct_el0
1:  mrs x3, icc_iar1_el1
    cmp x3, x5
    b.eq 2f
    cmp x3, #1023
    b.ne report
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 1b
    b report
2:  ret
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
sgi:     .asciz "VGIC: SGI cancel or coalescing failed\r\n"
spi:     .asciz "VGIC: SPI state mismatch\r\n"
uart:    .asciz "VGIC: idle UART cleared software pending SPI\r\n"
timer:   .asciz "VGIC: timer cancel or rearm failed\r\n"
repend:  .asciz "VGIC: timer re-pend during active service failed\r\n"
coalesce: .asciz "VGIC: software and timer pending did not coalesce\r\n"
remote:  .asciz "VGIC: remote PPI delivery failed\r\n"
route:   .asciz "VGIC: SPI handoff failed\r\n"
hotplug: .asciz "VGIC: SPI lost across CPU_OFF/CPU_ON\r\n"
priority: .asciz "VGIC: remote priority change did not release a queued IRQ\r\n"
success: .asciz "VGIC: SGI, timer, remote PPI, SPI handoff and CPU hotplug passed\r\n"
