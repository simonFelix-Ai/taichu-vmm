// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
/* Latency task and reporting. Read the IRQ sample before clearing its pending flag. */
#ifndef TAICHU_LATENCY_CAPTURE_H
#define TAICHU_LATENCY_CAPTURE_H

struct latency_window {
    uint32_t overruns, early, rebases;
    struct latency_stats irq, dispatch, jitter;
};

#ifdef RK3588_QUALIFY
#define MAX_WINDOWS 20U
static struct latency_window batch[MAX_WINDOWS];
static volatile uint32_t batch_size;
static uint32_t batch_done;
#endif

static void print_latency_stats(const char *metric, struct latency_stats stats) {
    uart_puts(" ");
    uart_puts(metric);
    uart_puts("_p99=");
    uart_put_u64(stats.p99);
    uart_puts(" ");
    uart_puts(metric);
    uart_puts("_max=");
    uart_put_u64(stats.max);
}

static void print_window(const struct latency_window *window) {
    uint64_t freq;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(freq));
    uart_puts("[RTLAT] samples=");
    uart_put_u64(LATENCY_SAMPLES);
    uart_puts(" freq=");
    uart_put_u64(freq);
    uart_puts(" overruns=");
    uart_put_u64(window->overruns);
    uart_puts(" early=");
    uart_put_u64(window->early);
    uart_puts(" rebases=");
    uart_put_u64(window->rebases);
    print_latency_stats("irq", window->irq);
    print_latency_stats("dispatch", window->dispatch);
    print_latency_stats("jitter", window->jitter);
    uart_puts("\n");
}

static void start_window(int reset_observation) {
    taskENTER_CRITICAL();
#ifdef RK3588_QUALIFY
    if (reset_observation) {
        qual_cycles = qual_missed = qual_irq_max = qual_irq_max_at = 0;
    }
#else
    (void)reset_observation;
#endif
    g_latency_overruns = 0;
    g_latency_rebases = 0;
    g_latency_remaining = LATENCY_SAMPLES;
    taskEXIT_CRITICAL();
}

static void vLatencyTask(void *arg) {
    (void)arg;
    uint64_t previous = 0;
    uint32_t early = 0;
    for (;;) {
        (void)ulTaskNotifyTake(pdTRUE, portMAX_DELAY);
        uint64_t now = read_counter();
        taskENTER_CRITICAL();
        uint64_t irq = g_latency_irq_time;
        uint64_t deadline = g_latency_deadline;
        uint32_t index = LATENCY_SAMPLES - g_latency_remaining;
        uint32_t overruns = g_latency_overruns;
        uint32_t rebases = g_latency_rebases;
        g_latency_pending = 0;
        g_latency_remaining--;
        taskEXIT_CRITICAL();

        early += irq < deadline;
        g_irq_latency[index] = irq >= deadline ? irq - deadline : 0;
        g_dispatch_latency[index] = now - irq;
        if (index != 0U) {
            uint64_t interval = now - previous;
            g_schedule_jitter[index - 1U] = interval >= g_tick_reload
                ? interval - g_tick_reload : g_tick_reload - interval;
        }
        previous = now;
        if (index + 1U == LATENCY_SAMPLES) {
            struct latency_window window = {
                .overruns = overruns, .early = early, .rebases = rebases,
                .irq = latency_stats(g_irq_latency, LATENCY_SAMPLES),
                .dispatch = latency_stats(g_dispatch_latency, LATENCY_SAMPLES),
                .jitter = latency_stats(g_schedule_jitter, LATENCY_SAMPLES - 1U),
            };
            early = 0;
#ifdef RK3588_QUALIFY
            if (batch_size != 0) {
                batch[batch_done++] = window;
                if (batch_done < batch_size) {
                    start_window(0);
                    continue;
                }
                /* The continuous counter includes the time between windows.
                 * Snapshot it before serializing any of the measurements. */
                qual_report();
                for (uint32_t i = 0; i < batch_size; i++) {
                    print_window(&batch[i]);
                }
                batch_size = 0;
                continue;
            }
#endif
            print_window(&window);
        }
    }
}

#endif
