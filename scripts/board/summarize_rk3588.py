#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Publish completed Studio measurements from the serial transcript."""

import argparse
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import re
from statistics import median

METRICS = ("irq", "dispatch", "jitter")
WINDOW_FIELDS = {"samples", "freq", "overruns", "early", "rebases"} | {
    f"{metric}_{stat}" for metric in METRICS for stat in ("p99", "max")
}
RTOS = {"freertos": ("FreeRTOS",), "threadx": ("ThreadX",), "triple": ("FreeRTOS", "ThreadX")}
TAG_NAMES = {"RTLAT": "FreeRTOS", "TXLAT": "ThreadX"}
ZERO_SHA256 = "a6d72ac7690f53be6ae46ba88506bd97302a093f7108472bd9efc3cefda06484"


def cpu_stats(log, phase):
    edges = []
    for edge in ("begin", "end"):
        entry = re.search(
            rf"^RTSTAT_{phase}_{edge}_BEGIN\n(\d+\.\d+) \d+\.\d+\n"
            rf"(cpu0 [0-9 ]+)\n(cpu1 [0-9 ]+)\n0-1\nRTSTAT_{phase}_{edge}_END$",
            log, re.M,
        )
        if not entry:
            raise ValueError(f"Missing {phase} {edge} Linux CPU statistics")
        edges.append((float(entry[1]), [list(map(int, row.split()[1:9])) for row in entry.groups()[1:]]))
    (begin, before), (end, after) = edges
    if not math.isfinite(end) or end <= begin:
        raise ValueError(f"Invalid {phase} Linux CPU time interval")
    use = []
    for first, last in zip(before, after):
        if len(first) != 8 or len(last) != 8:
            raise ValueError("Incomplete Linux CPU counters")
        delta = [b - a for a, b in zip(first, last)]
        total = sum(delta)
        # Linux can revise per-CPU iowait downwards (proc_stat(5)).
        idle_and_iowait = delta[3] + delta[4]
        if total <= 0 or idle_and_iowait < 0 or min(delta[:4] + delta[5:]) < 0:
            raise ValueError("Invalid Linux CPU counter delta")
        use.append(round(100 * (total - idle_and_iowait) / total, 2))
    return {"duration_seconds": round(end - begin, 2), "cpu_percent": use}


def linux_throughput(log):
    sections = re.split(r"^RTSHA_READY\r?\n", log, flags=re.M)
    if len(sections) != 2:
        raise ValueError("Missing or duplicated Linux SHA-256 start marker")
    # Each RTSHA_n follows both workers. Check their two 256 MiB results
    # before attributing 512 MiB to this interval.
    rates = []
    digests = []
    verified = 0
    previous_end = 0
    for line in sections[1].splitlines():
        if re.fullmatch(r"[a-f0-9]{64}  -", line):
            digests.append(line[:64])
        elif re.match(r"RTSHA_\d", line):
            timing = re.fullmatch(r"RTSHA_([1-9][0-9]*) (\d+\.\d+) (\d+\.\d+)", line)
            if not timing or int(timing[1]) != len(rates) + 1:
                raise ValueError("Invalid Linux SHA-256 round sequence")
            if digests != [ZERO_SHA256, ZERO_SHA256]:
                raise ValueError(f"Missing or incorrect Linux SHA-256 results in round {timing[1]}")
            begin, end = float(timing[2]), float(timing[3])
            if not math.isfinite(end) or begin < previous_end or end <= begin:
                raise ValueError("Invalid Linux SHA-256 timing")
            rates.append(512 / (end - begin))
            previous_end = end
            verified += len(digests)
            digests.clear()
    if not rates or digests:
        raise ValueError("Incomplete Linux SHA-256 timing")
    return {
        "rounds": len(rates),
        "median_mib_s": round(median(rates), 2),
        "verified_digests": verified,
        "expected_digests": 2 * len(rates),
    }


def summarize(log, mode, trials, throughput_trials=None):
    systems = RTOS[mode]
    if f"RTVERIFIED {mode.title() if mode == 'triple' else systems[0]}\n" not in log:
        raise ValueError(f"{mode} measurement did not finish")
    if "RTLOAD_ALIVE\n" not in log or "RTLOAD_STOPPED\n" not in log:
        raise ValueError("Missing Linux load or cleanup confirmation")

    cases = list(re.finditer(r"RTCASE (idle|load)_([1-9][0-9]*)\n", log))
    expected = [(phase, str(i)) for phase in ("idle", "load") for i in range(1, trials + 1)]
    if [marker.groups() for marker in cases] != expected:
        raise ValueError(f"Missing or duplicated {mode} measurement windows")

    phases = {}
    for phase in ("idle", "load"):
        phases[phase] = cpu_stats(log, phase)
        phases[phase]["results"] = {name: [] for name in systems}
    for index, marker in enumerate(cases):
        end = cases[index + 1].start() if index + 1 < len(cases) else len(log)
        data = phases[marker[1]]["results"]
        names = set()
        for row in re.finditer(r"\[(RTLAT|TXLAT)\] (samples=2048 [^\n]+)\n", log[marker.end():end]):
            values = {key: int(value) for key, value in re.findall(r"(?<!\S)(\w+)=(\d+)(?!\S)", row[2])}
            name = TAG_NAMES[row[1]]
            if (name not in data or name in names or len(values) != len(row[2].split())
                    or not WINDOW_FIELDS <= values.keys() or not values["freq"]):
                raise ValueError("Unexpected or duplicated RTOS measurement")
            if any(values[f"{metric}_p99"] > values[f"{metric}_max"] for metric in METRICS):
                raise ValueError(f"{name} P99 exceeds its maximum")
            data[name].append(values)
            names.add(name)
        if names != set(systems):
            raise ValueError("Missing RTOS measurement")

    for phase in phases.values():
        for name, windows in phase["results"].items():
            metrics = {}
            for metric in METRICS:
                metrics[metric] = {
                    statistic + "_us": round(max(w[f"{metric}_{statistic}"] * 1e6 / w["freq"] for w in windows), 2)
                    for statistic in ("p99", "max")
                }
            phase["results"][name] = {
                "samples": sum(w["samples"] for w in windows),
                "anomalies": {key: sum(w[key] for w in windows) for key in ("overruns", "early", "rebases")},
                **metrics,
            }

    queues = {}
    for name in systems:
        status = re.findall(rf"\[{name}\] status: tick=(\d+) queue_msgs=(\d+)", log)
        if len(status) != 2:
            raise ValueError(f"Missing {name} status checks")
        queues[name] = list(map(int, (status[0][1], status[1][1])))
    throughput = linux_throughput(log)
    if throughput_trials is not None and throughput["rounds"] != throughput_trials:
        raise ValueError(f"Got {throughput['rounds']} Linux throughput rounds, expected {throughput_trials}")
    return {
        "mode": mode,
        "phases": phases,
        "linux_throughput": throughput,
        "queue_counts": queues,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("kind", choices=("triple", "compare"))
    parser.add_argument("trials", type=int)
    parser.add_argument("stress", type=int)
    parser.add_argument("port")
    parser.add_argument("--throughput-trials", type=int, choices=range(1, 31),
                        help="Expected number of paired Linux worker measurements")
    args = parser.parse_args()

    modes = ("triple",) if args.kind == "triple" else ("freertos", "threadx")
    report = {
        "run_id": args.run.name,
        "kind": args.kind,
        "port": args.port,
        "measured_at": datetime.now(timezone.utc).isoformat(),
        "requested_stress_seconds": args.stress,
        "trials": args.trials,
        "runs": [
            summarize((args.run / f"{mode}.log").read_text(encoding="utf-8", errors="replace"),
                      mode, args.trials, args.throughput_trials)
            for mode in modes
        ],
    }
    target = args.run.parent / f"latest-{args.kind}.json"
    temporary = args.run / "report.json"
    temporary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    temporary.replace(target)
    print(f"STUDIO_REPORT {args.kind}")


if __name__ == "__main__":
    main()
