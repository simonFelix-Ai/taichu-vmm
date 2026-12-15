/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */

/* U-Boot RAM application for the ATK-DLRK3588 UART2.
 * Receive a little-endian u32 address and size, then acknowledge each 4 KiB
 * block. Each byte has a one-second deadline at the board's 24 MHz counter.
 */
.text
.global _start
_start:
    mov x8, #0xfeb50000
    mov x6, #0x3600
    movk x6, #0x16e, lsl #16
    mov x5, x30
    mov w0, #5
    bl transmit
    mov x9, #0
    mov x10, #0
    mov x11, #0
read_header:
    bl receive
    tbnz w0, #31, fail
    lsl x0, x0, x10
    orr x9, x9, x0
    add x10, x10, #8
    cmp x10, #64
    b.ne read_header
    lsr x7, x9, #32
    cbz x7, fail
    mov w9, w9
    mov x4, #0x40200000
    cmp x9, x4
    b.lo fail
    add x0, x9, x7
    mov x4, #0x76000000
    cmp x0, x4
    b.hi fail
    mov w0, #6
    bl transmit
read_byte:
    bl receive
    tbnz w0, #31, fail
    strb w0, [x9], #1
    subs x7, x7, #1
    b.eq finish
    add x11, x11, #1
    tst x11, #4095
    b.ne read_byte
    mov w0, #6
    bl transmit
    b read_byte
finish:
    dsb sy
    mov w0, #6
    bl transmit
    mov w0, #0
    br x5
fail:
    mov w0, #21
    bl transmit
    mov w0, #1
    br x5
receive:
    mrs x2, cntpct_el0
poll:
    ldr w1, [x8, #0x14]
    tbnz w1, #0, get_byte
    mrs x3, cntpct_el0
    sub x3, x3, x2
    cmp x3, x6
    b.lo poll
    mov w0, #-1
    ret
get_byte:
    ldr w0, [x8]
    and w0, w0, #0xff
    ret
transmit:
    ldr w1, [x8, #0x14]
    tbz w1, #5, transmit
    str w0, [x8]
    ret
