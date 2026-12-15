// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
/* CAN1 PIO interrupt and the single-frame loopback protocol. */
#ifndef TAICHU_RK3588_CAN_H
#define TAICHU_RK3588_CAN_H

static volatile uint32_t can_rx_irqs, can_tx_irqs;
#define QUAL_CAN_IRQ 374U
#define QUAL_CAN_BASE UINT64_C(0xfea60000)
enum {
    CAN_MODE_WORK = 1U << 0,
    CAN_MODE_SELF_TEST = 1U << 2,
    CAN_MODE_LOOPBACK = 1U << 4,
    CAN_MODE_RXSTX = 1U << 5,
    CAN_MODE_FDOE = 1U << 15,
    CAN_RX_FIFO_COUNT_MASK = 7U << 5,
};

static void qual_can_write(unsigned offset, uint32_t value) {
    guest_mmio_write32(QUAL_CAN_BASE + offset, value);
}

static uint32_t qual_can_read(unsigned offset) {
    return guest_mmio_read32(QUAL_CAN_BASE + offset);
}

static void qual_can_irq(void) {
    uint32_t status = qual_can_read(0x0c);
    qual_can_write(0x0c, status);
    if ((status & 1U) != 0) {
        can_rx_irqs++;
    }
    if ((status & 2U) != 0) {
        can_tx_irqs++;
    }
}

/* One frame in flight. Require the interrupt, then check the header
 * independently: RK3588 RX_FIFO_CNT can disagree with the FIFO (erratum 5).
 * Never consume the payload or advance to another frame on an empty header. */
static int qual_can_receive(uint32_t expected_id, uint32_t expected_len, uint32_t pattern,
                            uint32_t rx_before, uint32_t *count_mismatches) {
    const uint64_t deadline = read_counter() + 2U * g_tick_reload;
    while (can_rx_irqs == rx_before && read_counter() < deadline) {
        __asm__ volatile("yield");
    }
    if (can_rx_irqs != rx_before + 1U) {
        uart_puts("[CANPIO] missing or duplicate RX interrupt\n");
        return 0;
    }
    if ((qual_can_read(0x118) & CAN_RX_FIFO_COUNT_MASK) == 0) {
        (*count_mismatches)++;
    }
    const uint32_t info = qual_can_read(0x400);
    const uint32_t id = qual_can_read(0x400);
    const uint32_t timestamp = qual_can_read(0x400);
    if (info == id && id == timestamp) {
        uart_puts("[CANPIO] empty FIFO header after RX interrupt\n");
        return 0;
    }
    const uint32_t first = qual_can_read(0x400);
    const uint32_t second = qual_can_read(0x400);
    for (unsigned word = 2; word < 16; word++) {
        (void)qual_can_read(0x400);
    }
    if ((info & 0xfU) != expected_len || (id & 0x7ffU) != expected_id ||
        first != pattern || second != ~pattern) {
        uart_puts("[CANPIO] unexpected header or payload: id=");
        uart_put_hex(id);
        uart_puts(" first=");
        uart_put_hex(first);
        uart_puts(" second=");
        uart_put_hex(second);
        uart_puts("\n");
        return 0;
    }
    return 1;
}

static void qual_can_loopback(void) {
    enum { FRAMES = 256, FRAME_ID = 0x123, FRAME_LEN = 8 };
    uint32_t submitted = 0, received = 0, errors = 0, count_mismatches = 0;
    uint64_t start = read_counter();
    can_rx_irqs = 0;
    can_tx_irqs = 0;
    qual_can_write(0x00, 0);
    qual_can_write(0x0c, 0x7fff);
    qual_can_write(0x10, 0x7ffc); /* Unmask TX and RX completion. */
    /* RXSTX routes the controller's own transmission through the real RX
     * filter and FIFO. The internal loopback test uses one exact frame ID. */
    qual_can_write(0x3c, FRAME_ID);
    qual_can_write(0x40, 0);
    for (unsigned filter = 0x124; filter <= 0x144; filter += 8) {
        qual_can_write(filter, 0x1fffffff);
    }
    qual_can_write(0x118, 1); /* Enable the PIO receive FIFO. */
    const uint32_t loopback = CAN_MODE_FDOE | CAN_MODE_LOOPBACK |
                              CAN_MODE_RXSTX | CAN_MODE_SELF_TEST;
    qual_can_write(0x00, loopback);
    qual_can_write(0x100, (12U << 8) | 84U); /* 99 MHz / (2 * 99) = 500 kbit/s. */
    guest_mmio_write32(0x08000100U + (QUAL_CAN_IRQ / 32U) * 4,
                       1U << (QUAL_CAN_IRQ % 32U));
    const uint32_t running = loopback | CAN_MODE_WORK;
    qual_can_write(0x00, running);

    for (; submitted < FRAMES; submitted++) {
        const uint32_t rx_before = can_rx_irqs;
        uint32_t pattern = UINT32_C(0xa5a50000) | submitted;
        qual_can_write(0x200, FRAME_LEN);
        qual_can_write(0x204, FRAME_ID);
        qual_can_write(0x208, pattern);
        qual_can_write(0x20c, ~pattern);
        qual_can_write(0x04, 1);
        uint64_t deadline = read_counter() + 25U * g_tick_reload;
        while (can_tx_irqs == submitted && read_counter() < deadline) {
            __asm__ volatile("yield");
        }
        if (can_tx_irqs == submitted) {
            uart_puts("[CANPIO] timeout mode=");
            uart_put_hex(qual_can_read(0x00));
            uart_puts(" state=");
            uart_put_hex(qual_can_read(0x08));
            uart_puts(" cmd=");
            uart_put_hex(qual_can_read(0x04));
            uart_puts(" isr=");
            uart_put_hex(qual_can_read(0x0c));
            uart_puts(" rx_fifo=");
            uart_put_hex(qual_can_read(0x118));
            uart_puts(" err=");
            uart_put_hex(qual_can_read(0x2c));
            uart_puts("\n");
            errors++;
            break;
        }
        if (!qual_can_receive(FRAME_ID, FRAME_LEN, pattern, rx_before, &count_mismatches)) {
            errors++;
            break;
        }
        received++;
    }
    uint64_t elapsed = read_counter() - start;
    qual_can_write(0x10, 0x7fff);
    qual_can_write(0x00, 0);
    qual_can_write(0x0c, 0x7fff);
    guest_mmio_write32(0x08000180U + (QUAL_CAN_IRQ / 32U) * 4,
                       1U << (QUAL_CAN_IRQ % 32U));
    uart_puts("[CANPIO] tx_irqs=");
    uart_put_u64(can_tx_irqs);
    uart_puts(" frames=");
    uart_put_u64(received);
    uart_puts(" rx_irqs=");
    uart_put_u64(can_rx_irqs);
    uart_puts(" errors=");
    uart_put_u64(errors);
    uart_puts(" ticks=");
    uart_put_u64(elapsed);
    uart_puts(" fifo_count_mismatches=");
    uart_put_u64(count_mismatches);
    uart_puts("\n");
}

#endif
