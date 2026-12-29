#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Publish completed Studio measurements from the serial transcript."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import re
from statistics import median

METRICS = ("irq", "dispatch", "jitter")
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
    use = []
    for first, last in zip(before, after):
        delta = [b - a for a, b in zip(first, last)]
        total = sum(delta)
        if total <= 0 or min(delta) < 0:
            raise ValueError("Invalid Linux CPU counter delta")
        use.append(round(100 * (total - delta[3] - delta[4]) / total, 2))
    return {"duration_seconds": round(end - begin, 2), "cpu_percent": use}


def linux_throughput(log):
    timings = re.findall(r"(?m)^RTSHA_[1-9][0-9]* (\d+\.\d+) (\d+\.\d+)$", log)
    if not timings:
        raise ValueError("Missing Linux SHA-256 timing")
    rates = [512 / (float(end) - float(begin)) for begin, end in timings]
    digests = re.findall(r"(?m)^([a-f0-9]{64})  -$", log)
    return {
        "rounds": len(rates),
        "median_mib_s": round(median(rates), 2),
        "verified_digests": sum(value == ZERO_SHA256 for value in digests),
        "expected_digests": 2 * len(rates),
    }


def summarize(log, mode, trials):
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
            values = {name: int(value) for name, value in re.findall(r"(\w+)=(\d+)", row[2])}
            name = TAG_NAMES[row[1]]
            if name not in data or name in names or values.get("freq", 0) <= 0:
                raise ValueError("Unexpected or duplicated RTOS measurement")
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
    return {
        "mode": mode,
        "phases": phases,
        "linux_throughput": linux_throughput(log),
        "queue_counts": queues,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("kind", choices=("triple", "compare"))
    parser.add_argument("trials", type=int)
    parser.add_argument("stress", type=int)
    parser.add_argument("port")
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
            summarize((args.run / f"{mode}.log").read_text(encoding="utf-8", errors="replace"), mode, args.trials)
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
