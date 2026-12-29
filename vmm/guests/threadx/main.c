/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
#include <stdint.h>
#include <string.h>

#include "tx_api.h"

#include "../virt_mmio.h"

#define UART_BASE         0x09000000UL
#define UART_DR           (UART_BASE + 0x00)
#define UART_FR           (UART_BASE + 0x18)
#define UART_IMSC         (UART_BASE + 0x38)
#define UART_ICR          (UART_BASE + 0x44)
#define UART_RX_EMPTY     (1U << 4)
#define UART_TX_FULL      (1U << 5)
#define UART_INTERRUPT    33U
#define TIMER_INTERRUPT   27U
#define GICD_BASE         0x08000000UL
#define GICR_SGI_BASE     0x080b0000UL
#define LATENCY_SAMPLES   2048U
#define RX_SIZE           256U

extern unsigned char __system_stack_top[];
extern unsigned char __exception_stack_top[];
extern VOID *_tx_thread_system_stack_ptr;
extern VOID *_tx_initialize_unused_memory;
extern void _tx_timer_interrupt(void);

static TX_THREAD latency_thread, console_thread, heartbeat_thread, worker_thread;
static TX_SEMAPHORE latency_ready, console_ready;
static TX_QUEUE work;
static ULONG work_messages[8];
static _Alignas(16) uint8_t latency_stack[4096], console_stack[4096];
static _Alignas(16) uint8_t heartbeat_stack[4096], worker_stack[4096];

static uint64_t timer_freq, tick_period;
static volatile uint32_t samples_remaining, overruns, rebases;
static volatile uint64_t irq_time, irq_deadline;
static volatile unsigned sample_pending;
static unsigned defer_report;
static volatile unsigned report_ready;
static unsigned report_overruns, report_early, report_rebases;
static uint64_t irq_samples[LATENCY_SAMPLES], dispatch_samples[LATENCY_SAMPLES];
static uint64_t jitter_samples[LATENCY_SAMPLES - 1U];
static volatile unsigned rx_head, rx_tail;
static volatile uint8_t rx_buffer[RX_SIZE];
static unsigned verbose = 1;
static uint64_t queue_count;

void *memset(void *dst, int value, size_t len) {
    uint8_t *bytes = dst;
    for (size_t i = 0; i < len; i++) {
        bytes[i] = (uint8_t)value;
    }
    return dst;
}

void *memcpy(void *dst, const void *src, size_t len) {
    uint8_t *bytes = dst;
    const uint8_t *source = src;
    for (size_t i = 0; i < len; i++) {
        bytes[i] = source[i];
    }
    return dst;
}

static void uart_putc(char c) {
    if (c == '\n') {
        while (guest_mmio_read32(UART_FR) & UART_TX_FULL) {}
        guest_mmio_write32(UART_DR, '\r');
    }
    while (guest_mmio_read32(UART_FR) & UART_TX_FULL) {}
    guest_mmio_write32(UART_DR, (uint8_t)c);
}

static void uart_puts(const char *s) {
    while (*s) {
        uart_putc(*s++);
    }
}

static void uart_number(uint64_t value, unsigned base) {
    static const char digits[] = "0123456789abcdef";
    char buf[21];
    char *p = buf + sizeof(buf) - 1;
    *p = '\0';
    do {
        *--p = digits[value % base];
        value /= base;
    } while (value);
    uart_puts(p);
}

static void field(const char *name, uint64_t value) {
    uart_puts(name);
    uart_number(value, 10);
}

static uint64_t counter(void) {
    uint64_t value;
    __asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(value) :: "memory");
    return value;
}

static void set_deadline(uint64_t deadline) {
    __asm__ volatile("msr cntv_cval_el0, %0; isb" :: "r"(deadline) : "memory");
}

void _tx_initialize_low_level(void) {
    _tx_thread_system_stack_ptr = __system_stack_top;
    _tx_initialize_unused_memory = __exception_stack_top;

    guest_mmio_write32(GICD_BASE, (1U << 5) | (1U << 1));  /* ARE_NS, EnableGrp1NS */
    guest_mmio_write32(GICD_BASE + 0x104, 1U << (UART_INTERRUPT - 32));
    guest_mmio_write64(GICD_BASE + 0x6000 + UART_INTERRUPT * 8, 0);
    guest_mmio_write32(GICR_SGI_BASE + 0x100, 1U << TIMER_INTERRUPT);
    __asm__ volatile(
        "msr icc_sre_el1, %0; isb; msr icc_pmr_el1, %1; "
        "msr icc_bpr1_el1, xzr; msr icc_igrpen1_el1, %0; isb"
        :: "r"(1ULL), "r"(0xffULL) : "memory");

    guest_mmio_write32(UART_ICR, 0x7ff);
    guest_mmio_write32(UART_IMSC, (1U << 4) | (1U << 6));  /* RX and receive timeout */

    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(timer_freq));
    tick_period = timer_freq / TX_TIMER_TICKS_PER_SECOND;
    set_deadline(counter() + tick_period);
    __asm__ volatile("msr cntv_ctl_el0, %0; isb" :: "r"(1ULL) : "memory");
}

static void timer_irq(void) {
    unsigned capture = 0;
    if (samples_remaining != 0U) {
        if (sample_pending) {
            overruns++;
        } else {
            irq_time = counter();
            capture = 1;
        }
    }

    uint64_t now = capture ? irq_time : counter();
    uint64_t deadline;
    __asm__ volatile("mrs %0, cntv_cval_el0" : "=r"(deadline));
    uint64_t next = deadline + tick_period;
    if (next <= now) {
        next = now + tick_period;
        if (samples_remaining != 0U) {
            rebases++;
        }
    }
    set_deadline(next);

    if (capture) {
        irq_deadline = deadline;
        sample_pending = 1;
        tx_semaphore_put(&latency_ready);
    }
    _tx_timer_interrupt();
}

static void uart_irq(void) {
    while (!(guest_mmio_read32(UART_FR) & UART_RX_EMPTY)) {
        uint8_t c = (uint8_t)guest_mmio_read32(UART_DR);
        unsigned next = (rx_head + 1U) % RX_SIZE;
        if (next != rx_tail) {
            rx_buffer[rx_head] = c;
            rx_head = next;
        }
    }
    guest_mmio_write32(UART_ICR, 0x7ff);
    tx_semaphore_ceiling_put(&console_ready, 1);
}

void guest_irq(void) {
    uint64_t iar;
    __asm__ volatile("mrs %0, icc_iar1_el1" : "=r"(iar));
    unsigned id = (unsigned)iar & 0xffffffU;
    if (id == TIMER_INTERRUPT) {
        timer_irq();
    } else if (id == UART_INTERRUPT) {
        uart_irq();
    }
    if (id < 1020U) {
        __asm__ volatile("msr icc_eoir1_el1, %0; isb" :: "r"(iar) : "memory");
    }
}

void guest_fault(uint64_t esr, uint64_t elr) {
    uart_puts("[ThreadX] fault ESR=0x");
    uart_number(esr, 16);
    uart_puts(" ELR=0x");
    uart_number(elr, 16);
    uart_putc('\n');
}

static void latency_stats(const char *p99, const char *max, uint64_t *samples, unsigned count) {
    for (unsigned i = 1; i < count; i++) {
        uint64_t value = samples[i];
        unsigned pos = i;
        while (pos && samples[pos - 1U] > value) {
            samples[pos] = samples[pos - 1U];
            pos--;
        }
        samples[pos] = value;
    }
    field(p99, samples[(count * 99U + 99U) / 100U - 1U]);
    field(max, samples[count - 1U]);
}

static void print_report(void) {
    field("[TXLAT] samples=", LATENCY_SAMPLES);
    field(" freq=", timer_freq);
    field(" overruns=", report_overruns);
    field(" early=", report_early);
    field(" rebases=", report_rebases);
    latency_stats(" irq_p99=", " irq_max=", irq_samples, LATENCY_SAMPLES);
    latency_stats(" dispatch_p99=", " dispatch_max=", dispatch_samples, LATENCY_SAMPLES);
    latency_stats(" jitter_p99=", " jitter_max=", jitter_samples, LATENCY_SAMPLES - 1U);
    uart_putc('\n');
    report_ready = 0;
}

static void latency_entry(ULONG arg) {
    (void)arg;
    uint64_t previous = 0;
    unsigned early = 0;
    for (;;) {
        tx_semaphore_get(&latency_ready, TX_WAIT_FOREVER);
        uint64_t now = counter();

        UINT irq_state = tx_interrupt_control(TX_INT_DISABLE);
        uint64_t irq = irq_time;
        uint64_t deadline = irq_deadline;
        unsigned index = LATENCY_SAMPLES - samples_remaining;
        unsigned missed = overruns;
        unsigned rebased = rebases;
        sample_pending = 0;
        samples_remaining--;
        tx_interrupt_control(irq_state);

        early += irq < deadline;
        irq_samples[index] = irq >= deadline ? irq - deadline : 0;
        dispatch_samples[index] = now - irq;
        if (index != 0U) {
            uint64_t interval = now - previous;
            jitter_samples[index - 1U] = interval >= tick_period
                ? interval - tick_period : tick_period - interval;
        }
        previous = now;
        if (index + 1U == LATENCY_SAMPLES) {
            report_overruns = missed;
            report_early = early;
            report_rebases = rebased;
            report_ready = 1;
            if (!defer_report) {
                print_report();
            }
            early = 0;
        }
    }
}

static int equal(const char *a, const char *b) {
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return *a == *b;
}

static void command(const char *line) {
    if (equal(line, "status")) {
        field("[ThreadX] status: tick=", tx_time_get());
        field(" queue_msgs=", queue_count);
        uart_putc('\n');
    } else if (equal(line, "latency") || equal(line, "latency hold")) {
        if (samples_remaining != 0U || report_ready) {
            uart_puts("[TXLAT] capture running or report pending\n");
            return;
        }
        uart_puts("[TXLAT] capture started\n");
        UINT irq_state = tx_interrupt_control(TX_INT_DISABLE);
        defer_report = equal(line, "latency hold");
        overruns = 0;
        rebases = 0;
        samples_remaining = LATENCY_SAMPLES;
        tx_interrupt_control(irq_state);
    } else if (equal(line, "report")) {
        if (report_ready) {
            print_report();
        } else {
            uart_puts("[TXLAT] no completed capture\n");
        }
    } else if (equal(line, "quiet")) {
        verbose = 0;
        uart_puts("[ThreadX] periodic heartbeat output muted\n");
    } else if (equal(line, "verbose")) {
        verbose = 1;
        uart_puts("[ThreadX] periodic heartbeat output enabled\n");
    } else if (*line) {
        uart_puts("[ThreadX] commands: status, latency, latency hold, report, quiet, verbose\n");
    }
}

static void console_entry(ULONG arg) {
    (void)arg;
    char line[64];
    unsigned len = 0;
    for (;;) {
        tx_semaphore_get(&console_ready, TX_TIMER_TICKS_PER_SECOND / 10U);
        while (rx_tail != rx_head) {
            char c = (char)rx_buffer[rx_tail];
            rx_tail = (rx_tail + 1U) % RX_SIZE;
            if (c == '\r' || c == '\n') {
                line[len] = '\0';
                command(line);
                len = 0;
            } else if ((c == '\b' || c == 127) && len != 0U) {
                len--;
            } else if (c >= ' ' && c < 127 && len + 1U < sizeof(line)) {
                line[len++] = c;
            }
        }
    }
}

static void heartbeat_entry(ULONG arg) {
    (void)arg;
    ULONG beat = 0;
    for (;;) {
        beat++;
        tx_queue_send(&work, &beat, TX_NO_WAIT);
        if (verbose || beat <= 3U) {
            UINT irq_state = tx_interrupt_control(TX_INT_DISABLE);
            field("[ThreadX] heartbeat #", beat);
            field(" tick=", tx_time_get());
            field(" queue_msgs=", queue_count);
            uart_putc('\n');
            tx_interrupt_control(irq_state);
        }
        tx_thread_sleep(TX_TIMER_TICKS_PER_SECOND);
    }
}

static void worker_entry(ULONG arg) {
    (void)arg;
    for (;;) {
        ULONG message;
        if (tx_queue_receive(&work, &message, TX_WAIT_FOREVER) == TX_SUCCESS) {
            queue_count++;
        }
    }
}

static void required(UINT result) {
    if (result != TX_SUCCESS) {
        field("[ThreadX] initialization failed code=", result);
        uart_putc('\n');
        for (;;) {
            __asm__ volatile("wfi");
        }
    }
}

void tx_application_define(VOID *available_memory) {
    (void)available_memory;
    required(tx_semaphore_create(&latency_ready, "latency ready", 0));
    required(tx_semaphore_create(&console_ready, "console ready", 0));
    required(tx_queue_create(&work, "heartbeat queue", TX_1_ULONG,
                             work_messages, sizeof(work_messages)));
    required(tx_thread_create(&latency_thread, "latency", latency_entry, 0,
                              latency_stack, sizeof(latency_stack), 1, 1, TX_NO_TIME_SLICE, TX_AUTO_START));
    required(tx_thread_create(&console_thread, "console", console_entry, 0,
                              console_stack, sizeof(console_stack), 2, 2, TX_NO_TIME_SLICE, TX_AUTO_START));
    required(tx_thread_create(&heartbeat_thread, "heartbeat", heartbeat_entry, 0,
                              heartbeat_stack, sizeof(heartbeat_stack), 3, 3, TX_NO_TIME_SLICE, TX_AUTO_START));
    required(tx_thread_create(&worker_thread, "worker", worker_entry, 0,
                              worker_stack, sizeof(worker_stack), 4, 4, TX_NO_TIME_SLICE, TX_AUTO_START));
}

void guest_main(void) {
    uart_puts("[ThreadX] Cortex-A55 AArch64 EL1 booted on Taichu\n");
    tx_kernel_enter();
}
