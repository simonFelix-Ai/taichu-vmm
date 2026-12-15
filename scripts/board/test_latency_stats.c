/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
/* Host test: compare the guest's bounded selection with full sorting. */
#include <assert.h>
#include <stdlib.h>
#include <string.h>

#include "../../vmm/guests/freertos/latency_stats.h"

static int ascending(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

int main(void) {
    uint64_t samples[2048], sorted[2048];
    const unsigned counts[] = {1, 99, 100, 101, 2047, 2048};
    srand(3588);
    for (unsigned n = 0; n < sizeof(counts) / sizeof(counts[0]); n++) {
        unsigned count = counts[n];
        for (unsigned trial = 0; trial < 100; trial++) {
            for (unsigned i = 0; i < count; i++) {
                switch (trial) {
                case 0: samples[i] = 0; break;
                case 1: samples[i] = i; break;
                case 2: samples[i] = UINT64_MAX - i; break;
                case 3: samples[i] = i == count - 1 ? UINT64_MAX : 1; break;
                default: samples[i] = (unsigned)rand() % (trial % 2 ? 13U : 65536U);
                }
            }
            memcpy(sorted, samples, count * sizeof(*samples));
            qsort(sorted, count, sizeof(*sorted), ascending);
            struct latency_stats result = latency_stats(samples, count);
            assert(result.max == sorted[count - 1]);
            assert(result.p99 == sorted[count - 1 - count / 100]);
        }
    }
    return 0;
}
