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
    return {"duration_seconds": round(end - begin, 2), "cpu_percent": use,
            "uptime_start_seconds": begin, "uptime_end_seconds": end}


def linux_throughput(worker_log, previous_end):
    # Each RTSHA_n follows both workers. Check their two 256 MiB results
    # before attributing 512 MiB to this interval.
    rates = []
    digests = []
    verified = 0
    for line in worker_log.splitlines():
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


def measurement_markers(log, mode, trials):
    # The guest prints its markers on separate lines. PowerShell can write
    # RTCASE and RTVERIFIED immediately after a prompt without a newline.
    markers = list(re.finditer(
        r"(^RTSTAT_(?:idle|load)_(?:begin|end)_(?:BEGIN|END)|^RTLOAD_\w+|^RTSHA_READY"
        r"|RTCASE [^\n]+|RTVERIFIED [^\n]+)\n", log, re.M))
    expected = []
    for phase in ("idle", "load"):
        if phase == "load":
            expected.append("RTLOAD_READY")
        expected.extend([f"RTSTAT_{phase}_begin_BEGIN", f"RTSTAT_{phase}_begin_END"])
        expected.extend(f"RTCASE {phase}_{i}" for i in range(1, trials + 1))
        expected.extend([f"RTSTAT_{phase}_end_BEGIN", f"RTSTAT_{phase}_end_END"])
    title = "Triple" if mode == "triple" else RTOS[mode][0]
    expected.extend(["RTLOAD_ALIVE", "RTLOAD_STOPPED", "RTSHA_READY", f"RTVERIFIED {title}"])
    if [marker[1] for marker in markers] != expected:
        raise ValueError(f"Missing, repeated or out-of-order {mode} measurement markers")
    return markers


def summarize(log, mode, trials, throughput_trials=None):
    if not 1 <= trials <= 100:
        raise ValueError("Expected 1 to 100 RTOS measurement windows")
    systems = RTOS[mode]
    markers = measurement_markers(log, mode, trials)
    if len(re.findall(r"\[(?:RTLAT|TXLAT)\] samples=", log)) != 2 * trials * len(systems):
        raise ValueError("Missing or unexpected RTOS measurement windows")
    phases = {}
    for phase in ("idle", "load"):
        phases[phase] = cpu_stats(log, phase)
        phases[phase]["results"] = {name: [] for name in systems}
    if phases["idle"]["uptime_end_seconds"] > phases["load"]["uptime_start_seconds"]:
        raise ValueError("Linux uptime went backwards between idle and load")
    frequencies = set()
    for marker, following in zip(markers, markers[1:]):
        if not marker[1].startswith("RTCASE "):
            continue
        phase = marker[1].removeprefix("RTCASE ").split("_")[0]
        data = phases[phase]["results"]
        names = set()
        for row in re.finditer(r"\[(RTLAT|TXLAT)\] (samples=[^\n]*)\n", log[marker.end():following.start()]):
            values = {key: int(value) for key, value in re.findall(r"(?<!\S)(\w+)=(\d+)(?!\S)", row[2])}
            name = TAG_NAMES[row[1]]
            if (name not in data or name in names or len(values) != len(row[2].split())
                    or not WINDOW_FIELDS <= values.keys() or not values["freq"] or values["samples"] != 2048):
                raise ValueError("Unexpected or duplicated RTOS measurement")
            frequencies.add(values["freq"])
            if any(values[f"{metric}_p99"] > values[f"{metric}_max"] for metric in METRICS):
                raise ValueError(f"{name} P99 exceeds its maximum")
            data[name].append(values)
            names.add(name)
        if names != set(systems):
            raise ValueError("Missing RTOS measurement")
    if len(frequencies) != 1:
        raise ValueError("RTOS timer frequency changed during measurement")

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
    workers_begin = markers[-2].end()  # RTSHA_READY
    workers_end = markers[-1].start()
    for name in systems:
        status = list(re.finditer(rf"\[{name}\] status: tick=\d+ queue_msgs=(\d+)(?=\s)", log))
        if (len(status) != 2 or status[0].start() >= markers[0].start()
                or not workers_begin <= status[1].start() < markers[-1].start()):
            raise ValueError(f"Missing or misplaced {name} status checks")
        workers_end = min(workers_end, status[1].start())
        queues[name] = [int(row[1]) for row in status]
    throughput = linux_throughput(log[workers_begin:workers_end], phases["load"]["uptime_end_seconds"])
    if re.search(r"^[a-f0-9]{64}  -$|^RTSHA_\d", log[workers_end:], re.M):
        raise ValueError("Linux throughput result after final status check")
    if throughput_trials is not None and throughput["rounds"] != throughput_trials:
        raise ValueError(f"Got {throughput['rounds']} Linux throughput rounds, expected {throughput_trials}")
    return {
        "mode": mode,
        "timer_frequency_hz": next(iter(frequencies)),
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
    # Keep a completed snapshot beside the logs. A later run on another
    # port can replace the latest pointer while the first page is still open.
    content = json.dumps(report, indent=2) + "\n"
    temporary = args.run / "report.tmp"
    temporary.write_text(content, encoding="utf-8")
    temporary.replace(args.run / "report.json")
    temporary.write_text(content, encoding="utf-8")
    temporary.replace(target)
    print(f"STUDIO_REPORT {args.kind}")


if __name__ == "__main__":
    main()
