// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
#ifndef RK3588_QUAL_IPC_H
#define RK3588_QUAL_IPC_H

#include <stdint.h>

#define QUAL_IPC_BASE UINT64_C(0x70000000)
#define QUAL_IPC_SIZE 0x200000U
#define QUAL_IPC_MAGIC UINT64_C(0x4859504552315156)
#define QUAL_REQ_COUNT 256U
#define QUAL_JOURNAL_COUNT 16384U
#define QUAL_WORDS 8U

enum qual_journal_mode {
    QUAL_JOURNAL_IDLE,
    QUAL_JOURNAL_WATCH,
    QUAL_JOURNAL_SNAPSHOT,
    QUAL_MEASURE_ACTIVE,
    QUAL_MEASURE_SNAPSHOT,
};

struct qual_control {
    uint64_t cycles;
    uint64_t missed;
    uint64_t irq_max;
    uint64_t irq_at;
};

/* Both guests use Device mappings. Only one peer writes each index. */
struct qual_ipc {
    uint64_t magic;
    uint64_t req_enabled;
    uint64_t req_prod;
    uint64_t req_ack;
    uint64_t req_errors;
    uint64_t journal_enabled;
    uint64_t journal_prod;
    uint64_t journal_ack;
    uint64_t journal_overflow;
    uint64_t journal_mode_ack;
    struct qual_control recovery;
    uint64_t request[QUAL_REQ_COUNT][QUAL_WORDS];
    uint64_t journal[QUAL_JOURNAL_COUNT];
};

_Static_assert(sizeof(struct qual_ipc) <= QUAL_IPC_SIZE, "shared RAM bounds");

static inline void qual_ipc_barrier(void) {
    __asm__ volatile("dmb sy" ::: "memory");
}

static inline uint64_t qual_ipc_word(uint64_t seq, unsigned word) {
    return seq ^ (UINT64_C(0x9e3779b97f4a7c15) * (word + 1U));
}

#endif
