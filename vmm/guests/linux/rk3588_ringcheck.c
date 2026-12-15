// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
#define _FILE_OFFSET_BITS 64
#define _POSIX_C_SOURCE 200809L

#include "../rk3588_qual_ipc.h"
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

enum { SAMPLES = 2048, BATCH = 128, TOTAL = 262144 };

static uint64_t now_ns(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &now) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)now.tv_sec * 1000000000U + (uint64_t)now.tv_nsec;
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static int send_batch(volatile struct qual_ipc *ipc, uint64_t *seq, unsigned batch) {
    for (unsigned item = 0; item < batch; item++) {
        uint64_t index = (*seq + item) % QUAL_REQ_COUNT;
        for (unsigned word = 0; word < QUAL_WORDS; word++) {
            ipc->request[index][word] = qual_ipc_word(*seq + item + 1, word);
        }
    }
    qual_ipc_barrier();
    *seq += batch;
    ipc->req_prod = *seq;
    uint64_t limit = now_ns() + 2000000000U;
    while (ipc->req_ack != *seq) {
        if (now_ns() >= limit) {
            fprintf(stderr, "request acknowledgement timed out\n");
            return 1;
        }
    }
    qual_ipc_barrier();
    return 0;
}

static int measure(volatile struct qual_ipc *ipc) {
    uint64_t seq = ipc->req_prod;
    uint64_t old_errors = ipc->req_errors;
    uint64_t rtt[SAMPLES];
    if (ipc->req_ack != seq) {
        fprintf(stderr, "previous benchmark still has outstanding requests\n");
        return 1;
    }
    ipc->req_enabled = 1;
    qual_ipc_barrier();
    for (unsigned i = 0; i < SAMPLES; i++) {
        uint64_t start = now_ns();
        if (send_batch(ipc, &seq, 1) != 0) {
            ipc->req_enabled = 0;
            return 1;
        }
        rtt[i] = now_ns() - start;
    }
    uint64_t start = now_ns();
    for (unsigned i = 0; i < TOTAL; i += BATCH) {
        if (send_batch(ipc, &seq, BATCH) != 0) {
            ipc->req_enabled = 0;
            return 1;
        }
    }
    uint64_t elapsed = now_ns() - start;
    ipc->req_enabled = 0;
    qsort(rtt, SAMPLES, sizeof(rtt[0]), cmp_u64);
    printf("[SHM] samples=%u rtt_p50_ns=%" PRIu64 " rtt_p99_ns=%" PRIu64
           " rtt_max_ns=%" PRIu64 " bytes=%zu duration_ns=%" PRIu64
           " errors=%" PRIu64 "\n",
           SAMPLES, rtt[SAMPLES / 2], rtt[(SAMPLES * 99 + 99) / 100 - 1],
           rtt[SAMPLES - 1], TOTAL * QUAL_WORDS * sizeof(uint64_t),
           elapsed, ipc->req_errors - old_errors);
    return ipc->req_errors != old_errors;
}

static int drain(volatile struct qual_ipc *ipc) {
    uint64_t first = ipc->journal_ack;
    uint64_t end = ipc->journal_prod;
    qual_ipc_barrier();
    if (end < first || end - first > QUAL_JOURNAL_COUNT) {
        fprintf(stderr, "journal indices invalid\n");
        return 1;
    }
    for (uint64_t seq = first; seq < end; seq++) {
        if (ipc->journal[seq % QUAL_JOURNAL_COUNT] != seq + 1) {
            fprintf(stderr, "journal sequence gap at %" PRIu64 "\n", seq + 1);
            return 1;
        }
    }
    qual_ipc_barrier();
    ipc->journal_ack = end;
    printf("[SHMJOURNAL] first=%" PRIu64 " ack=%" PRIu64 " records=%" PRIu64
           " overflow=%" PRIu64 "\n", first, end, end - first, ipc->journal_overflow);
    return ipc->journal_overflow != 0;
}

static int set_journal_mode(volatile struct qual_ipc *ipc, enum qual_journal_mode mode) {
    ipc->journal_enabled = mode;
    uint64_t limit = now_ns() + 1000000000U;
    while (ipc->journal_mode_ack != (uint64_t)mode) {
        if (now_ns() >= limit) {
            fprintf(stderr, "RTOS journal mode acknowledgement timed out\n");
            return 1;
        }
        const struct timespec delay = {.tv_nsec = 100000};
        nanosleep(&delay, NULL);
    }
    qual_ipc_barrier();
    return 0;
}

static void print_control(volatile struct qual_ipc *ipc) {
    printf("[RTCTRL] hz=1000 cycles=%" PRIu64 " missed=%" PRIu64
           " irq_max=%" PRIu64 " irq_at=%" PRIu64 "\n",
           ipc->recovery.cycles, ipc->recovery.missed,
           ipc->recovery.irq_max, ipc->recovery.irq_at);
}

static int recover_journal(volatile struct qual_ipc *ipc) {
    if (ipc->journal_enabled == QUAL_JOURNAL_IDLE) {
        return 0;
    }
    if (set_journal_mode(ipc, QUAL_JOURNAL_SNAPSHOT) || drain(ipc)) {
        return 1;
    }
    print_control(ipc);
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: ringcheck bench|arm|recover|stop|observe|sample\n");
        return 2;
    }
    int fd = open("/dev/mem", O_RDWR | O_SYNC);
    if (fd < 0) {
        perror("/dev/mem");
        return 1;
    }
    void *mapping = mmap(NULL, QUAL_IPC_SIZE, PROT_READ | PROT_WRITE,
                         MAP_SHARED, fd, QUAL_IPC_BASE);
    close(fd);
    if (mapping == MAP_FAILED) {
        perror("shared IPC mmap");
        return 1;
    }

    volatile struct qual_ipc *ipc = mapping;
    int status = 0;
    uint64_t limit = now_ns() + 2000000000U;
    while (ipc->magic != QUAL_IPC_MAGIC && now_ns() < limit) {
        struct timespec delay = {.tv_nsec = 1000000};
        nanosleep(&delay, NULL);
    }
    if (ipc->magic != QUAL_IPC_MAGIC) {
        fprintf(stderr, "RTOS IPC unavailable\n");
        status = 1;
    } else if (!strcmp(argv[1], "bench")) {
        status = measure(ipc);
    } else if (!strcmp(argv[1], "arm")) {
        status = set_journal_mode(ipc, QUAL_JOURNAL_IDLE) || drain(ipc) ||
                 set_journal_mode(ipc, QUAL_JOURNAL_WATCH);
    } else if (!strcmp(argv[1], "recover")) {
        status = recover_journal(ipc);
    } else if (!strcmp(argv[1], "stop")) {
        status = set_journal_mode(ipc, QUAL_JOURNAL_IDLE) || drain(ipc);
    } else if (!strcmp(argv[1], "observe")) {
        status = ipc->journal_enabled != QUAL_JOURNAL_IDLE || set_journal_mode(ipc, QUAL_MEASURE_ACTIVE);
    } else if (!strcmp(argv[1], "sample")) {
        status = ipc->journal_enabled != QUAL_MEASURE_ACTIVE || set_journal_mode(ipc, QUAL_MEASURE_SNAPSHOT);
        if (!status) {
            print_control(ipc);
            status = set_journal_mode(ipc, QUAL_JOURNAL_IDLE);
        }
    } else {
        status = 2;
    }
    munmap(mapping, QUAL_IPC_SIZE);
    return status;
}
