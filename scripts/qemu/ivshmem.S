// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Load this EL1 probe in both VMs. A successful round trip requires delivery
// to a running peer, without any intervening MMIO traps on the receiving CPU.

    b start
    .org 56
    .ascii "ARMd"
    .org 64
init_cpu:
    msr daifset, #0xf
    ldr x20, =0x09000000           // PL011
    ldr x21, =0xb1000000           // IVSHMEM BAR0
    ldr x22, =0x70000000           // shared RAM
    mrs x23, cntfrq_el0
    lsl x23, x23, #1               // two seconds per wait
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
    bl init_cpu
    ldr x19, =0x08000000
    mov w0, #0x22
    str w0, [x19]                  // vGICD_CTLR
    mov w18, #(1 << 26)
    str w18, [x19, #0x108]         // enable SPI 90
    mov w26, #16                   // multiple round trips exercise IRQ retirement
    ldr w24, [x21, #8]             // peer ID
    cbnz w24, slot

    mov w5, #1
    bl wait_ready
send:
    mov w0, #18
    movk w0, #1, lsl #16
    str w0, [x21, #12]             // MMIO to peer 1, vector 18
    mov w25, #(1 << 31)
    bl receive
    subs w26, w26, #1
    b.ne send

    // A masked local vector must latch without asserting the IRQ. Unmasking
    // releases it even though no second doorbell write follows.
    mov w25, #(1 << 3)
    str w25, [x21]
    mov w0, #3
    str w0, [x21, #12]
    ldr w0, [x21, #4]
    adr x4, failed
    cmp w0, w25
    b.ne report
    mrs x3, icc_iar1_el1
    cmp x3, #1023
    b.ne report
    str wzr, [x21]
    bl receive

    // A doorbell pending before CPU_ON must reach vCPU 1 at first entry.
    str w18, [x19, #0x188]         // disable SPI 90 for the affinity change
    mov x0, #1
    str x0, [x19, #0x62d0]         // GICD_IROUTER[90] -> vCPU 1
    str w18, [x19, #0x108]
    mov w0, #5
    str w0, [x21, #12]
    mov x0, #3
    movk x0, #0xc400, lsl #16     // PSCI CPU_ON
    mov x1, #1
    adr x2, secondary
    mov x3, #0
    hvc #0
    adr x4, failed
    cbnz x0, report
    mov w5, #2
    bl wait_ready

    // Enabling an already pending SPI from vCPU 0 must also kick vCPU 1.
    str w18, [x19, #0x188]
    mov w0, #6
    str w0, [x21, #12]
    str w18, [x19, #0x108]
    b idle
secondary:
    bl init_cpu
    mov w25, #(1 << 5)
    bl receive
    mov w0, #2
    stlr w0, [x22]
    mov w25, #(1 << 6)
    bl receive
    adr x4, success
    b report
slot:
    mov w0, #1
    stlr w0, [x22]
    // A guest returning from PSCI standby must still receive remote kicks.
    // Even if the first SPI arrived before standby, later rounds need them.
    mov x0, #1
    movk x0, #0x8400, lsl #16     // PSCI CPU_SUSPEND (standby)
    mov x1, #0
    mov x2, #0
    mov x3, #0
    hvc #0
    adr x4, failed
    cbnz x0, report
reply:
    mov w25, #(1 << 18)
    bl receive
    mov x0, #2
    movk x0, #0x8600, lsl #16     // IVSHMEM_NOTIFY
    mov x1, #0                     // channel 0
    mov x2, #0                     // peer 0
    mov x3, #31
    hvc #0
    adr x4, failed
    cbnz x0, report
    subs w26, w26, #1
    b.ne reply
idle:
    wfi
    b idle
wait_ready:
    mrs x1, cntvct_el0
1:  ldar w0, [x22]
    cmp w0, w5
    b.eq 2f
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 1b
    adr x4, not_ready
    b report
2:  ret
receive:
    isb
    mrs x1, cntvct_el0
3:  mrs x3, icc_iar1_el1
    cmp x3, #90
    b.eq ack
    mrs x2, cntvct_el0
    sub x2, x2, x1
    cmp x2, x23
    b.lo 3b
    adr x4, lost
    b report
ack:
    ldr w0, [x21, #4]
    adr x4, failed
    cmp w0, w25
    b.ne report
    str w25, [x21, #4]             // W1C
    ldr w0, [x21, #4]
    cbnz w0, report
    msr icc_eoir1_el1, x3
    isb
    ret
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
not_ready: .asciz "IVSHMEM: receiving CPU not ready\r\n"
failed:    .asciz "IVSHMEM: vector or notification failed\r\n"
lost:      .asciz "IVSHMEM: peer interrupt lost\r\n"
success:   .asciz "IVSHMEM: MMIO and HVC delivered across VMs\r\n"
