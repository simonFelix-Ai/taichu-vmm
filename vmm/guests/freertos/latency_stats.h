/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
#ifndef TAICHU_LATENCY_STATS_H
#define TAICHU_LATENCY_STATS_H

#include <stdint.h>

struct latency_stats {
    uint64_t p99, max;
};

/* Input is a nonempty, disposable window of raw timer ticks. */
static struct latency_stats latency_stats(uint64_t *samples, uint32_t count) {
    /* Only the largest 1% and the nearest-rank P99 are needed. Keep them
     * in descending order in the consumed prefix, without extra stack. */
    const uint32_t last = count - (count * 99U + 99U) / 100U;
    for (uint32_t i = 1; i < count; i++) {
        uint64_t value = samples[i];
        if (i > last && value <= samples[last]) {
            continue;
        }
        uint32_t pos = i < last ? i : last;
        while (pos != 0U && samples[pos - 1U] < value) {
            samples[pos] = samples[pos - 1U];
            pos--;
        }
        samples[pos] = value;
    }
    return (struct latency_stats){samples[last], samples[0]};
}

#endif
