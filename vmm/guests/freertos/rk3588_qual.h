// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
/* Included by the qualification build of main.c. */
#include "../rk3588_qual_ipc.h"

static volatile struct qual_ipc *const ipc = (void *)QUAL_IPC_BASE;
static uint64_t qual_table_root[512] __attribute__((aligned(4096)));
static uint64_t qual_table_l2[512] __attribute__((aligned(4096)));
static volatile uint64_t qual_cycles, qual_missed, qual_irq_max, qual_irq_max_at;
static uint64_t recovery_mode;
static struct qual_control recovery_control;

/* 39-bit, 4 KiB translation. Cache the guest's private RAM only.
 * The virtual GIC, UART and IPC retain Device attributes.
 */
static void qual_enable_cache(void) {
    const uint64_t valid = 1, table = 3, af = 1U << 10, inner = 3U << 8;
    const uint64_t xn = (UINT64_C(1) << 53) | (UINT64_C(1) << 54);
    const uint64_t normal = 1U << 2;
    uint64_t sctlr;
    __asm__ volatile("mrs %0, sctlr_el1" : "=r"(sctlr));
    if ((sctlr & 1U) != 0) {
        return;
    }

    taskENTER_CRITICAL();
    qual_table_root[0] = valid | af | xn;
    qual_table_root[1] = (uintptr_t)qual_table_l2 | table;
    qual_table_root[3] = UINT64_C(0xc0000000) | valid | af | xn;
    qual_table_l2[(QUAL_IPC_BASE - 0x40000000U) >> 21] = QUAL_IPC_BASE | valid | af | xn;
    for (uint64_t addr = 0x72000000U; addr < 0x76000000U; addr += 0x200000U) {
        qual_table_l2[(addr - 0x40000000U) >> 21] = addr | valid | af | inner | normal;
    }

    /* 39-bit VA, 40-bit PA, inner-shareable WBWA walks, and TTBR1 disabled. */
    const uint64_t tcr = (UINT64_C(2) << 32) | (1U << 23) | (3U << 12)
                         | (1U << 10) | (1U << 8) | 25U;
    __asm__ volatile(
        "dsb sy; msr mair_el1, %0; msr tcr_el1, %1; msr ttbr0_el1, %2;"
        "isb; tlbi vmalle1; dsb sy; ic iallu; dsb sy; isb;"
        "msr sctlr_el1, %3; isb"
        :: "r"(UINT64_C(0xff00)), "r"(tcr), "r"((uintptr_t)qual_table_root),
           "r"(sctlr | 1U | (1U << 2) | (1U << 12)) : "memory"
    );
    taskEXIT_CRITICAL();
}

static void qual_tick(uint64_t now, uint64_t deadline, uint64_t period) {
    uint64_t late = now >= deadline ? now - deadline : 0;
    uint64_t missed = late >= period ? late / period : 0;
    qual_cycles++;
    qual_missed += missed;
    uint64_t mode = ipc->journal_enabled;
    if ((mode == QUAL_JOURNAL_WATCH || mode == QUAL_MEASURE_ACTIVE) && recovery_mode != mode) {
        recovery_control = (struct qual_control){0};
    }
    int watching = mode == QUAL_JOURNAL_WATCH || mode == QUAL_MEASURE_ACTIVE ||
                   recovery_mode == QUAL_JOURNAL_WATCH || recovery_mode == QUAL_MEASURE_ACTIVE;
    if (late > qual_irq_max || (watching && late > recovery_control.irq_max)) {
        uint64_t physical;
        __asm__ volatile("mrs %0, cntpct_el0" : "=r"(physical));
        if (late > qual_irq_max) {
            qual_irq_max = late;
            qual_irq_max_at = physical;
        }
        if (watching && late > recovery_control.irq_max) {
            recovery_control.irq_max = late;
            recovery_control.irq_at = physical;
        }
    }
    if (watching) {
        recovery_control.cycles++;
        recovery_control.missed += missed;
    }
    /* Publish this period's record before acknowledging the IRQ snapshot.
     * Keep journaling during reconnect until Linux explicitly stops it. */
    if (mode == QUAL_JOURNAL_WATCH || mode == QUAL_JOURNAL_SNAPSHOT) {
        uint64_t seq = ipc->journal_prod;
        uint64_t ack = ipc->journal_ack;
        if (ack <= seq && seq - ack < QUAL_JOURNAL_COUNT) {
            ipc->journal[seq % QUAL_JOURNAL_COUNT] = seq + 1;
            qual_ipc_barrier();
            ipc->journal_prod = seq + 1;
        } else {
            ipc->journal_overflow++;
        }
    }
    if (mode != recovery_mode) {
        if (mode == QUAL_JOURNAL_SNAPSHOT || mode == QUAL_MEASURE_SNAPSHOT) {
            ipc->recovery.cycles = recovery_control.cycles;
            ipc->recovery.missed = recovery_control.missed;
            ipc->recovery.irq_max = recovery_control.irq_max;
            ipc->recovery.irq_at = recovery_control.irq_at;
        }
        recovery_mode = mode;
        qual_ipc_barrier();
        ipc->journal_mode_ack = mode;
    }
}

void vApplicationIdleHook(void) {
    if (ipc->req_enabled == 0) {
        return;
    }

    uint64_t ack = ipc->req_ack;
    uint64_t prod = ipc->req_prod;
    if (prod <= ack || prod - ack > QUAL_REQ_COUNT) {
        return;
    }
    qual_ipc_barrier();
    // The producer publishes a complete batch before waiting for its ACK.
    // Consume that bounded snapshot with interrupts enabled.
    for (; ack < prod; ack++) {
        for (unsigned word = 0; word < QUAL_WORDS; word++) {
            if (ipc->request[ack % QUAL_REQ_COUNT][word] != qual_ipc_word(ack + 1, word)) {
                ipc->req_errors++;
            }
        }
    }
    qual_ipc_barrier();
    ipc->req_ack = prod;
}

static void qual_report(void) {
    uint64_t cycles, missed, max, at;
    taskENTER_CRITICAL();
    cycles = qual_cycles;
    missed = qual_missed;
    max = qual_irq_max;
    at = qual_irq_max_at;
    taskEXIT_CRITICAL();
    uart_puts("[RTCTRL] hz=1000 cycles=");
    uart_put_u64(cycles);
    uart_puts(" missed=");
    uart_put_u64(missed);
    uart_puts(" irq_max=");
    uart_put_u64(max);
    uart_puts(" irq_at=");
    uart_put_u64(at);
    uart_puts("\n");
}
