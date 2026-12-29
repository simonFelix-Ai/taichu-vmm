#include <stdint.h>
#include <stddef.h>

#include "FreeRTOS.h"
#include "task.h"
#include "queue.h"

#include "../virt_mmio.h"
#include "latency_stats.h"

enum { VIRTUAL_TIMER_IRQ = 27U, UART_IRQ = 33U };

#define UART0_BASE      0x09000000UL
#define UART_DR         (UART0_BASE + 0x00)
#define UART_FR         (UART0_BASE + 0x18)
#define UART_IMSC       (UART0_BASE + 0x38)
#define UART_ICR        (UART0_BASE + 0x44)
#define UART_FR_RXFE    (1U << 4)
#define UART_FR_TXFF    (1U << 5)

#define GICD_BASE       0x08000000UL
#define GICD_CTLR       (GICD_BASE + 0x0000)
#define GICD_ISENABLER1 (GICD_BASE + 0x0104)
#define GICD_IROUTER33  (GICD_BASE + 0x6000 + UART_IRQ * 8)

#define GICR_BASE       0x080A0000UL
#define GICR_SGI_BASE   (GICR_BASE + 0x10000UL)
#define GICR_ISENABLER0 (GICR_SGI_BASE + 0x0100)

void *memset(void *dst, int c, size_t n) {
    uint8_t *p = (uint8_t *)dst;
    for (size_t i = 0; i < n; i++) {
        p[i] = (uint8_t)c;
    }
    return dst;
}

void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
    return dst;
}

void *memmove(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    if (d < s) {
        for (size_t i = 0; i < n; i++) {
            d[i] = s[i];
        }
    } else if (d > s) {
        for (size_t i = n; i > 0; i--) {
            d[i - 1] = s[i - 1];
        }
    }
    return dst;
}

int memcmp(const void *a, const void *b, size_t n) {
    const uint8_t *pa = (const uint8_t *)a;
    const uint8_t *pb = (const uint8_t *)b;
    for (size_t i = 0; i < n; i++) {
        if (pa[i] != pb[i]) {
            return (int)pa[i] - (int)pb[i];
        }
    }
    return 0;
}

size_t strlen(const char *s) {
    size_t n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

int strcmp(const char *a, const char *b) {
    while (*a && (*a == *b)) {
        a++;
        b++;
    }
    return (int)(unsigned char)*a - (int)(unsigned char)*b;
}

char *strncpy(char *dst, const char *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i] != '\0'; i++) {
        dst[i] = src[i];
    }
    for (; i < n; i++) {
        dst[i] = '\0';
    }
    return dst;
}

static void uart_putc(char c) {
    if (c == '\n') {
        while (guest_mmio_read32(UART_FR) & UART_FR_TXFF) {}
        guest_mmio_write32(UART_DR, '\r');
    }
    while (guest_mmio_read32(UART_FR) & UART_FR_TXFF) {}
    guest_mmio_write32(UART_DR, (uint32_t)(unsigned char)c);
}

static void uart_puts(const char *s) {
    while (*s) {
        uart_putc(*s++);
    }
}

static void uart_put_u64(uint64_t val) {
    char buf[21];
    int i = 20;
    buf[i] = '\0';
    if (val == 0) {
        uart_putc('0');
        return;
    }
    while (val > 0 && i > 0) {
        buf[--i] = (char)('0' + (val % 10));
        val /= 10;
    }
    uart_puts(&buf[i]);
}

static void uart_put_hex(uint64_t val) {
    static const char hex[] = "0123456789abcdef";
    uart_puts("0x");
    int started = 0;
    for (int shift = 60; shift >= 0; shift -= 4) {
        uint8_t nib = (uint8_t)((val >> shift) & 0xF);
        if (nib != 0 || started || shift == 0) {
            started = 1;
            uart_putc(hex[nib]);
        }
    }
}

static uint64_t g_tick_reload = 625000;
static volatile uint64_t g_ipc_processed = 0;
static volatile int g_verbose_heartbeats = 1;
static QueueHandle_t g_work_queue = NULL;
static TaskHandle_t g_console_task = NULL;
static TaskHandle_t g_latency_task = NULL;

#define LATENCY_SAMPLES 2048U
static volatile uint32_t g_latency_remaining;
static volatile uint32_t g_latency_pending;
static volatile uint32_t g_latency_overruns;
static volatile uint32_t g_latency_rebases;
static volatile uint64_t g_latency_deadline;
static volatile uint64_t g_latency_irq_time;
static uint64_t g_irq_latency[LATENCY_SAMPLES];
static uint64_t g_dispatch_latency[LATENCY_SAMPLES];
static uint64_t g_schedule_jitter[LATENCY_SAMPLES - 1U];

static uint64_t read_counter(void) {
    uint64_t counter;
    __asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(counter) :: "memory");
    return counter;
}

#define RX_BUF_SIZE 256
static volatile uint8_t g_rx_buf[RX_BUF_SIZE];
static volatile uint32_t g_rx_head = 0;
static volatile uint32_t g_rx_tail = 0;

static int rx_pop(uint8_t *out) {
    uint32_t tail = g_rx_tail;
    if (tail == g_rx_head) {
        return 0;
    }
    *out = g_rx_buf[tail];
    g_rx_tail = (tail + 1U) % RX_BUF_SIZE;
    return 1;
}

static void gicv3_guest_init(void) {
    guest_mmio_write32(GICD_CTLR, (1U << 5) | (1U << 1)); /* ARE_NS | EnableGrp1NS */
    guest_mmio_write32(GICD_ISENABLER1, (1U << (UART_IRQ - 32U)));       /* SPI 33: vPL011 */
    guest_mmio_write64(GICD_IROUTER33, 0);                /* Route SPI 33 to vCPU 0 */
    guest_mmio_write32(GICR_ISENABLER0, (1U << VIRTUAL_TIMER_IRQ));      /* PPI 27: Virtual Timer */

    uint64_t val = 1;
    __asm__ volatile("msr icc_sre_el1, %0" :: "r"(val));
    val = 0xFF;
    __asm__ volatile("msr icc_pmr_el1, %0" :: "r"(val));
    val = 0;
    __asm__ volatile("msr icc_bpr1_el1, %0" :: "r"(val));
    val = 1;
    __asm__ volatile("msr icc_igrpen1_el1, %0" :: "r"(val));
    __asm__ volatile("isb");

    guest_mmio_write32(UART_ICR, 0x7FF);
    guest_mmio_write32(UART_IMSC, (1U << 4) | (1U << 6)); /* RXIM | RTIM */
}

#ifdef RK3588_QUALIFY
#include "rk3588_qual.h"
#include "rk3588_can.h"
#endif

void vConfigureTickInterrupt(void) {
    uint64_t cntfrq = 0;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(cntfrq));
    if (cntfrq == 0) {
        cntfrq = 62500000ULL;
    }
    g_tick_reload = cntfrq / configTICK_RATE_HZ;
    uint64_t deadline = read_counter() + g_tick_reload;
    __asm__ volatile("msr cntv_cval_el0, %0" :: "r"(deadline));
    uint64_t ctl = 1; /* ENABLE=1, IMASK=0 */
    __asm__ volatile("msr cntv_ctl_el0, %0" :: "r"(ctl));
    __asm__ volatile("isb");
}

/* Capture the entry timestamp before rearming the timer. Only one sample
 * may be pending until the latency task consumes it. */
void vApplicationIRQHandler(uint32_t ulICCIAR) {
    uint32_t intid = ulICCIAR & 0x3FFU;
    if (intid == VIRTUAL_TIMER_IRQ) {
        int capture = 0;
        if (g_latency_remaining != 0U) {
            if (g_latency_pending != 0U) {
                g_latency_overruns++;
            } else {
                g_latency_irq_time = read_counter();
                capture = 1;
            }
        }

        uint64_t now = capture ? g_latency_irq_time : read_counter();
        uint64_t deadline;
        __asm__ volatile("mrs %0, cntv_cval_el0" : "=r"(deadline));
        uint64_t next = deadline + g_tick_reload;
        if (next <= now) {
            // Recover from a late interrupt without immediately retriggering the timer.
            next = now + g_tick_reload;
            if (g_latency_remaining != 0U) {
                g_latency_rebases++;
            }
        }
        __asm__ volatile("msr cntv_cval_el0, %0; isb" :: "r"(next) : "memory");

#ifdef RK3588_QUALIFY
        qual_tick(now, deadline, g_tick_reload);
#endif
        BaseType_t woken = pdFALSE;
        if (capture) {
            g_latency_deadline = deadline;
            g_latency_pending = 1;
            vTaskNotifyGiveFromISR(g_latency_task, &woken);
        }
        FreeRTOS_Tick_Handler();
        portYIELD_FROM_ISR(woken);
#ifdef RK3588_QUALIFY
    } else if (intid == QUAL_CAN_IRQ) {
        qual_can_irq();
#endif
    } else if (intid == UART_IRQ) {
        BaseType_t woken = pdFALSE;
        while ((guest_mmio_read32(UART_FR) & UART_FR_RXFE) == 0U) {
            uint8_t ch = (uint8_t)(guest_mmio_read32(UART_DR) & 0xFFU);
            uint32_t next = (g_rx_head + 1U) % RX_BUF_SIZE;
            if (next != g_rx_tail) {
                g_rx_buf[g_rx_head] = ch;
                g_rx_head = next;
            }
        }
        guest_mmio_write32(UART_ICR, 0x7FF);
        if (g_console_task != NULL) {
            vTaskNotifyGiveFromISR(g_console_task, &woken);
            portYIELD_FROM_ISR(woken);
        }
    }
}

#include "latency_capture.h"

static uint64_t taichu_get_version(void) {
    register uint64_t x0 __asm__("x0") = 0x86000000ULL;
    __asm__ volatile("hvc #0" : "+r"(x0) :: "x1", "x2", "x3", "memory");
    return x0;
}

static void vWorkerTask(void *pvParameters) {
    (void)pvParameters;
    uint64_t seq = 0;
    for (;;) {
        if (xQueueReceive(g_work_queue, &seq, portMAX_DELAY) == pdPASS) {
            g_ipc_processed++;
        }
    }
}

static void vHeartbeatTask(void *pvParameters) {
    (void)pvParameters;
    uint64_t beat = 0;
    for (;;) {
        beat++;
        (void)xQueueSend(g_work_queue, &beat, 0);
        /* The host may mute us before tick 800, during the first sample window. */
        if (g_verbose_heartbeats) {
            taskENTER_CRITICAL();
            uart_puts("[FreeRTOS] heartbeat #");
            uart_put_u64(beat);
            uart_puts(" tick=");
            uart_put_u64((uint64_t)xTaskGetTickCount());
            uart_puts(" queue_msgs=");
            uart_put_u64(g_ipc_processed);
            uart_puts(" heap_free=");
            uart_put_u64((uint64_t)xPortGetFreeHeapSize());
            uart_puts("B tasks=");
            uart_put_u64((uint64_t)uxTaskGetNumberOfTasks());
            uart_puts(" (EL1 RTOS alive)\n");
            taskEXIT_CRITICAL();
        }
        vTaskDelay(pdMS_TO_TICKS(beat < 3 ? 400 : 5000));
    }
}

static void print_rtos_prompt(void) {
    uart_puts("freertos> ");
}

static void handle_console_cmd(const char *cmd) {
    if (strlen(cmd) == 0) {
        return;
    }
    if (strcmp(cmd, "help") == 0) {
        uart_puts("[FreeRTOS] commands: help, status, tasks, hvc, quiet, verbose, latency (Ctrl+] returns to Linux)\n");
    } else if (strcmp(cmd, "status") == 0) {
        uart_puts("[FreeRTOS] status: tick=");
        uart_put_u64((uint64_t)xTaskGetTickCount());
        uart_puts(" queue_msgs=");
        uart_put_u64(g_ipc_processed);
        uart_puts(" heap_free=");
        uart_put_u64((uint64_t)xPortGetFreeHeapSize());
        uart_puts("B tasks=");
        uart_put_u64((uint64_t)uxTaskGetNumberOfTasks());
        uart_puts("\n");
    } else if (strcmp(cmd, "tasks") == 0) {
        uart_puts("[FreeRTOS] active_tasks=");
        uart_put_u64((uint64_t)uxTaskGetNumberOfTasks());
        uart_puts(" (worker, heartbeat, console, latency, IDLE)\n");
    } else if (strcmp(cmd, "hvc") == 0) {
        uint64_t ver = taichu_get_version();
        uart_puts("[FreeRTOS] Taichu HVC GET_VERSION = ");
        uart_put_hex(ver);
        uart_puts("\n");
    } else if (strcmp(cmd, "quiet") == 0) {
        g_verbose_heartbeats = 0;
#ifdef RK3588_QUALIFY
        uart_puts("[RTLAT] batch=");
        uart_put_u64(MAX_WINDOWS);
        uart_puts("\n");
#endif
        uart_puts("[FreeRTOS] periodic heartbeat output muted\n");
    } else if (strcmp(cmd, "verbose") == 0) {
        g_verbose_heartbeats = 1;
        uart_puts("[FreeRTOS] periodic heartbeat output enabled\n");
#ifdef RK3588_QUALIFY
    } else if (strcmp(cmd, "cache") == 0) {
        qual_enable_cache();
        uart_puts("[RTCTRL] private cache enabled\n");
    } else if (cmd[0] == 'b' && cmd[1] == ' ' && cmd[2] >= '0' && cmd[2] <= '9') {
        uint32_t count = cmd[2] - '0';
        const char *end = cmd + 3;
        if (*end >= '0' && *end <= '9') {
            count = count * 10 + (*end++ - '0');
        }
        if (*end || !count || count > MAX_WINDOWS || !g_latency_task || g_latency_remaining) {
            uart_puts("[RTLAT] invalid or busy batch\n");
            return;
        }
        batch_done = 0;
        batch_size = count;
        uart_puts("[RTLAT] batch started\n");
        start_window(1);
    } else if (strcmp(cmd, "observe") == 0) {
        taskENTER_CRITICAL();
        qual_cycles = qual_missed = qual_irq_max = qual_irq_max_at = 0;
        taskEXIT_CRITICAL();
        uart_puts("[RTCTRL] observing\n");
    } else if (strcmp(cmd, "observe report") == 0) {
        qual_report();
    } else if (strcmp(cmd, "can loopback") == 0) {
        qual_can_loopback();
#endif
    } else if (strcmp(cmd, "latency") == 0) {
        if (g_latency_task == NULL || g_latency_remaining != 0U) {
            uart_puts("[RTLAT] unavailable or already running\n");
        } else {
            uart_puts("[RTLAT] capture started\n");
            start_window(0);
        }
    } else {
        uart_puts("[FreeRTOS] unknown command: ");
        uart_puts(cmd);
        uart_puts(" (try 'help')\n");
    }
}

static void vConsoleTask(void *pvParameters) {
    (void)pvParameters;
    char line[64];
    size_t len = 0;
    for (;;) {
        (void)ulTaskNotifyTake(pdTRUE, pdMS_TO_TICKS(100));
        uint8_t ch = 0;
        while (rx_pop(&ch)) {
            if (ch == '\r' || ch == '\n') {
                uart_puts("\n");
                line[len] = '\0';
                handle_console_cmd(line);
                len = 0;
#ifdef RK3588_QUALIFY
                if (batch_size != 0) {
                    continue;
                }
#endif
                print_rtos_prompt();
            } else if ((ch == 0x7f || ch == '\b') && len > 0) {
                len--;
                uart_puts("\b \b");
            } else if (ch >= 0x20 && ch < 0x7f && len + 1 < sizeof(line)) {
                line[len++] = (char)ch;
                uart_putc((char)ch);
            }
        }
    }
}

int main(void) {
#ifdef RK3588_QUALIFY
    /* EL2 clears shared memory on cold boot. Keep all indices across Linux restart. */
    qual_ipc_barrier();
    ipc->magic = QUAL_IPC_MAGIC;
#endif
    uart_puts("[FreeRTOS] FreeRTOS Kernel V11.1.0 (ARM_AARCH64_SRE EL1) booted on Taichu!\n");
    gicv3_guest_init();

    g_work_queue = xQueueCreate(8, sizeof(uint64_t));
    xTaskCreate(vWorkerTask, "worker", configMINIMAL_STACK_SIZE, NULL, 1, NULL);
    xTaskCreate(vHeartbeatTask, "heartbeat", configMINIMAL_STACK_SIZE, NULL, 2, NULL);
    xTaskCreate(vConsoleTask, "console", configMINIMAL_STACK_SIZE, NULL, 3, &g_console_task);
    xTaskCreate(vLatencyTask, "latency", configMINIMAL_STACK_SIZE, NULL, 4, &g_latency_task);

    vTaskStartScheduler();
    for (;;) {
        __asm__ volatile("wfi");
    }
    return 0;
}
