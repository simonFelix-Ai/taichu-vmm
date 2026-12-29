#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
set -eu
if [ "${1:-}" = limited ]; then
    echo $$ > /tmp/qual-cgroup/work/cgroup.procs
fi

output=$(mktemp)
trap 'rm -f -- "$output"' EXIT
ringcheck observe
status=0
timeout 150 /opt/rk-workloads/llama-bench -m /opt/rk-workloads/qwen.gguf \
    -p 0 -n 32 -ngl 0 -t 2 -r 1 -o json >"$output" || status=$?
ringcheck sample
test "$status" = 0 || exit "$status"
# Publish two fields over the UART after the benchmark has completed.
LC_ALL=C awk '
    /"n_gen":/ { gen = $2 + 0; ++counts }
    /"avg_ts":/ { rate = $2 + 0; ++rates }
    END {
        if (counts != 1 || rates != 1 || gen != 32 || rate <= 0) exit 1
        printf "[RKLLM] tokens=%d tokens_per_second=%.6f\n", gen, rate
    }' "$output"
