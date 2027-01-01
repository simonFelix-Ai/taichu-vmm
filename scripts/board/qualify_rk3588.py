#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Run the Taichu RK3588 qualification image over a Linux serial port."""

import argparse
import base64
from contextlib import contextmanager, nullcontext
import fcntl
import hashlib
import http.server
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import select
import secrets
import shutil
import subprocess
import sys
import tempfile
import termios
import threading
import time
import zlib


UBOOT = rb"(?:^|\n)=> "
VENDOR = rb"root@ATK-DLRK3588:[^\r\n]+# "
LINUX = rb"^\[RKQUAL\] ready cpus=0-1\r?\n"
CONTROL = rb"\[RTCTRL\] hz=1000 cycles=(\d+) missed=(\d+) irq_max=(\d+)(?: irq_at=(\d+))?\r?\n"
JOURNAL = rb"^\[SHMJOURNAL\] first=(\d+) ack=(\d+) records=(\d+) overflow=(\d+)\r?\n"
CAN = rb"\[CANPIO\] tx_irqs=\d+ frames=\d+ rx_irqs=\d+ errors=\d+ ticks=\d+(?: fifo_count_mismatches=\d+)?\r?\n"
SNAPSHOT = 0x44000000
LINUX_PAYLOAD = 0x50200000
LINUX_PAYLOAD_END = 0x56000000
IMAGES = {
    "Image": 0x50200000,
    "linux-guest-test.dtb": 0x54000000,
    "initramfs-test.cpio.gz": 0x55000000,
    "freertos-test.bin": 0x72000000,
    "taichu-rk3588-qual.img": 0x40200000,
}
WORKLOAD_DIR = Path("out/rk3588/real-load")
WORKLOAD_RAM = 0x80000000
WORKLOAD_RAM_SIZE = 0x50000000
WORKLOAD_IMAGES = {
    "linux-workloads.dtb": 0x54000000,
    "initramfs-workloads.cpio": WORKLOAD_RAM,
    "taichu-rk3588-workloads.img": 0x40200000,
}


class Serial:
    def __init__(self, port, log):
        self.fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        self.log = log
        self.batch_latency = False
        self.pending = b""

    def __enter__(self):
        try:
            fcntl.flock(self.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.original = termios.tcgetattr(self.fd)
            raw = self.original[:]
            raw[:4] = [0, 0, termios.CREAD | termios.CLOCAL | termios.CS8, 0]
            raw[4] = raw[5] = termios.B1500000
            termios.tcsetattr(self.fd, termios.TCSANOW, raw)
        except BaseException:
            os.close(self.fd)
            raise
        return self

    def __exit__(self, exc_type, exc, traceback):
        try:
            termios.tcsetattr(self.fd, termios.TCSANOW, self.original)
        except termios.error:
            # A disconnected USB adapter cannot restore its attributes. Keep
            # the original failure and any cleanup diagnostics in the report.
            if exc is None:
                raise
        finally:
            os.close(self.fd)

    def send(self, data):
        for offset in range(0, len(data), 16):
            chunk = data[offset:offset + 16]
            if not select.select([], [self.fd], [], 2)[1]:
                raise TimeoutError("serial write")
            if os.write(self.fd, chunk) != len(chunk):
                raise OSError("short serial write")
            # Leave time for the firmware UART and emulated PL011 FIFOs.
            time.sleep(0.003)

    def line(self, command):
        self.send(command.encode("ascii") + b"\r")

    def uboot(self, command, timeout=8):
        self.line(command)
        self.expect(re.escape(command.encode("ascii")) + rb"(?=\r?\n)", 5)
        return self.expect(rb"\A((?s:.*?))\n=> ", timeout)[1]

    def crc_matches(self, address, size, checksum):
        result = self.uboot(f"crc32 {address:x} {size:x}", 25)
        crc = re.search(rb"==>\s+([0-9a-fA-F]{8})", result)
        if not crc:
            raise RuntimeError(f"U-Boot did not return a checksum for {address:#x}")
        return int(crc[1], 16) == checksum

    def expect(self, pattern, timeout):
        end = time.monotonic() + timeout
        while True:
            match = re.search(pattern, self.pending, re.MULTILINE)
            if match is not None:
                self.pending = self.pending[match.end():]
                return match
            left = end - time.monotonic()
            if left <= 0:
                tail = self.pending[-600:].decode(errors="replace")
                raise TimeoutError(f"{pattern!r}: {tail}")
            if select.select([self.fd], [], [], left)[0]:
                data = os.read(self.fd, 65536)
                if not data:
                    raise OSError("serial port disconnected")
                self.log.write(data)
                self.pending = (self.pending + data)[-262144:]

    def linux(self, command, timeout=15, label=None):
        self.line(command + '; rc=$?; printf "\\n[RKCMD] %s\\n" "$rc"')
        return self.linux_result(label or command, timeout)

    def run_staging_script(self, command, timeout):
        # USB consoles can truncate long input while echoing it. Acknowledge
        # each short assignment and verify the full string before executing.
        encoded = base64.b64encode(command.encode("ascii")).decode("ascii")
        digest = hashlib.sha256(encoded.encode("ascii")).hexdigest()
        for offset in range(0, len(encoded), 320):
            prefix = "${rk_stage}" if offset else ""
            self.linux(f"rk_stage={prefix}{encoded[offset:offset + 320]}",
                       timeout=5, label="send staging script")
        self.linux(
            'test "$(printf %s "$rk_stage" | sha256sum | cut -d" " -f1)" = '
            f'{digest} && printf %s "$rk_stage" | base64 -d | sh',
            timeout, label="verify and stage qualification bundle",
        )

    def linux_script(self, file, timeout):
        self.line('sh <<\'RKQUAL_END\'; rc=$?; printf "\\n[RKCMD] %s\\n" "$rc"')
        for line in file.read_text().splitlines():
            self.line(line)
        self.line("RKQUAL_END")
        return self.linux_result(file.name, timeout)

    def linux_result(self, command, timeout):
        try:
            line = self.expect(rb"\A((?s:.*?))\[RKCMD\] ([0-9]+)\r?\n", timeout)
        except TimeoutError as exc:
            raise TimeoutError(f"Linux serial response timed out: {command[:100]}") from exc
        if line[2] != b"0":
            raise RuntimeError(f"Linux command failed ({line[2].decode()}): {command}: {line[1][-500:]!r}")
        return line[1]

    def focus(self, rtos):
        self.send(b"\x1d")
        self.expect(rb"Input focus -> " + (rb"guest slot 2" if rtos else rb"VM0"), 4)

    def rtos(self, command, pattern, timeout=10, started=None):
        self.focus(True)
        try:
            self.line(command)
            # A separate newline flushes the vPL011 receive FIFO even when its
            # receiver is handling another IRQ as the command arrives.
            time.sleep(0.025)
            self.send(b"\r")
            if started:
                self.expect(started, 4)
            return self.expect(pattern, timeout)
        finally:
            self.focus(False)


def fields(data):
    return {
        name.decode(): int(value)
        for name, value in re.findall(rb"(\w+)=(\d+)", data)
    }


WINDOW = (rb"\[RTLAT\] samples=2048 freq=\d+ overruns=\d+ early=\d+ rebases=\d+ "
          rb"irq_p99=\d+ irq_max=\d+ dispatch_p99=\d+ dispatch_max=\d+ jitter_p99=\d+ jitter_max=\d+\r?\n")


def parse_window(line):
    data = fields(line)
    if not data["freq"]:
        raise RuntimeError("RTOS timer frequency is zero")
    for metric in ("irq", "dispatch", "jitter"):
        if data[metric + "_p99"] > data[metric + "_max"]:
            raise RuntimeError(f"RTOS {metric} P99 exceeds its maximum")
        for key in (metric + "_p99", metric + "_max"):
            data[key + "_us"] = round(data[key] * 1_000_000 / data["freq"], 3)
    return data


def control_peak(control, freq):
    # Keep the raw RTCTRL counters just as RTLAT does for each window.
    ticks = int(control[3])
    return {"freq": freq, "irq_max": ticks, "max_irq_us": round(ticks * 1_000_000 / freq, 3)}


def capture(board, trials):
    return [parse_window(board.rtos("latency", WINDOW, started=rb"\[RTLAT\] capture started")[0])
            for _ in range(trials)]


def capture_intervals(board, trials):
    if not board.batch_latency:
        board.rtos("observe", rb"\[RTCTRL\] observing")
        windows = capture(board, trials)
        return windows, board.rtos("observe report", CONTROL)

    # One command, continuous IRQ monitoring, then a single readout. A second
    # newline is only needed when a pending UART FIFO has not woken the guest.
    board.focus(True)
    try:
        board.line(f"b {trials}")
        started = rb"\[RTLAT\] batch started"
        try:
            board.expect(started, 0.3)
        except TimeoutError:
            board.send(b"\r")
            board.expect(started, 3)
        control = board.expect(CONTROL, trials * 4 + 5)
        windows = [parse_window(board.expect(WINDOW, 3)[0]) for _ in range(trials)]
        return windows, control
    finally:
        board.focus(False)


def prepare_cpu_quota(board):
    cgroup = "/tmp/qual-cgroup/work"
    board.linux("mkdir -p /tmp/qual-cgroup && "
                "{ grep -q ' /tmp/qual-cgroup ' /proc/mounts || "
                "mount -t cgroup2 none /tmp/qual-cgroup; } && "
                "echo +cpu > /tmp/qual-cgroup/cgroup.subtree_control && "
                f"mkdir -p {cgroup} && echo '60000 100000' > {cgroup}/cpu.max && "
                f"test \"$(cat {cgroup}/cpu.max)\" = '60000 100000'")
    return cgroup


def observe_phase(board, trials):
    windows, control = capture_intervals(board, trials)
    freq = windows[0]["freq"]
    if any(w["freq"] != freq for w in windows):
        raise RuntimeError("RTOS frequency changed between windows")
    return {
        "windows": windows,
        "capture_mode": "rtos_batch" if board.batch_latency else "serial_windows",
        "window_max_irq_us": max(w["irq_max_us"] for w in windows),
        "observed_cycles": int(control[1]),
        "missed_periods": int(control[2]),
        **control_peak(control, freq),
    }


def cpu_counters(board):
    stats = board.linux("grep -E '^cpu[01] ' /proc/stat")
    return {
        int(row.split()[0][-1:]): [int(x) for x in row.split()[1:9]]
        for row in re.findall(rb"^cpu[01] [0-9 ]+", stats, re.MULTILINE)
    }


def cpu_percentages(start, finish):
    busy = {}
    for core in (0, 1):
        if len(start.get(core, [])) != 8 or len(finish.get(core, [])) != 8:
            raise RuntimeError(f"incomplete /proc/stat counters for CPU {core}")
        usage = [new - old for old, new in zip(start[core], finish[core])]
        total = sum(usage)
        # Linux can revise per-CPU iowait downwards (proc_stat(5)).
        idle_and_iowait = usage[3] + usage[4]
        if total <= 0 or idle_and_iowait < 0 or min(usage[:4] + usage[5:]) < 0:
            raise RuntimeError(f"invalid /proc/stat interval for CPU {core}")
        busy[core] = round(100 * (total - idle_and_iowait) / total, 2)
    return busy


def load_case(board, trials, limited=False):
    seconds = trials * 4 + 8
    command = (f"stress-ng --cpu 2 --stream 2 --stream-l3-size 4M "
               f"--timeout {seconds}s --metrics-brief")
    if limited:
        cgroup = prepare_cpu_quota(board)
        command = f"sh -c 'echo $$ > {cgroup}/cgroup.procs && exec {command}'"
    board.linux(f"{command} >/tmp/qual-stress.log 2>&1 & LOAD=$!; sleep 1; kill -0 \"$LOAD\"")
    try:
        start = cpu_counters(board)
        observation = observe_phase(board, trials)
        board.linux('kill -0 "$LOAD"', label="confirm STREAM covered the complete capture")
        busy = cpu_percentages(start, cpu_counters(board))
        output = board.linux('wait "$LOAD"; rc=$?; cat /tmp/qual-stress.log; test "$rc" = 0', seconds + 10)
    except BaseException:
        board.linux('kill "$LOAD" 2>/dev/null; wait "$LOAD" 2>/dev/null; true')
        raise
    return {**observation, "cpu_busy_pct": busy, **stream_metrics(output)}


def stream_metrics(output):
    """Keep wall-clock bandwidth and worker CPU time distinct under quota."""
    number = rb"(\d+(?:\.\d+)?)"
    rates = re.findall(rb"memory rate: " + number + rb" MB read/sec, " + number + rb" MB write/sec", output)
    if len(rates) != 2 or any(not math.isfinite(float(rate)) or float(rate) <= 0
                              for pair in rates for rate in pair):
        raise RuntimeError("stress-ng did not report rates for both STREAM workers")
    metrics = {
        "stream_read_mib_s": round(sum(float(read) for read, _ in rates), 2),
        "stream_write_mib_s": round(sum(float(write) for _, write in rates), 2),
    }
    # stress-ng 0.19.05 metrics-brief columns: bogo ops, real, user, system.
    times = re.search(rb"metrc:\s+\[\s*\d+\]\s+stream\s+\d+\s+" + number +
                      rb"\s+" + number + rb"\s+" + number + rb"\s", output)
    if times:
        metrics["stream_wall_s"] = float(times[1])
        metrics["stream_cpu_s"] = round(float(times[2]) + float(times[3]), 2)
    return metrics


def worst_metric(phase, metric):
    peak = max(w[metric] for w in phase["windows"])
    return max(peak, phase["max_irq_us"]) if metric == "irq_max_us" else peak


def measure_interference(board, result, trials):
    quiet = board.rtos("quiet", rb"periodic heartbeat output muted")
    board.batch_latency = b"[RTLAT] batch=20" in quiet.string[:quiet.start()]
    result["uncached_idle"] = observe_phase(board, trials)
    result["uncached_load"] = load_case(board, trials)
    board.rtos("cache", rb"\[RTCTRL\] private cache enabled")
    result["cached_idle"] = observe_phase(board, trials)
    result["cached_load"] = load_case(board, trials)
    result["cached_limited_load"] = load_case(board, trials, limited=True)
    for metric in ("irq_p99_us", "irq_max_us", "jitter_p99_us", "jitter_max_us"):
        idle = worst_metric(result["uncached_idle"], metric)
        loaded = worst_metric(result["uncached_load"], metric)
        cached = worst_metric(result["cached_load"], metric)
        limited = worst_metric(result["cached_limited_load"], metric)
        result.setdefault("ratios", {})[metric] = {
            "uncached_load_over_idle": round(loaded / idle, 3) if idle else None,
            "cached_over_uncached_load": round(cached / loaded, 3) if loaded else None,
            "limited_over_uncapped_cached_load": round(limited / cached, 3) if cached else None,
        }


def measure_ipc(board):
    rows = re.findall(rb"^\[SHM\] ([^\r\n]*)\r?$", board.linux("ringcheck bench", 25), re.MULTILINE)
    if len(rows) != 1:
        raise RuntimeError("expected one IPC benchmark result")
    tokens = rows[0].split()
    data = fields(rows[0])
    if len(data) != len(tokens) or not all(re.fullmatch(rb"\w+=\d+", token) for token in tokens):
        raise RuntimeError("invalid or repeated IPC benchmark field")
    required = {"samples", "rtt_p50_ns", "rtt_p99_ns", "rtt_max_ns", "bytes", "duration_ns", "errors"}
    # Match the fixed workload in rk3588_ringcheck.c. Truncated numeric
    # fields must not look like a faster, smaller successful benchmark.
    if (not required <= data.keys() or data["samples"] != 2048 or data["bytes"] != 16 * 1024**2
            or data["duration_ns"] <= 0
            or not 0 < data["rtt_p50_ns"] <= data["rtt_p99_ns"] <= data["rtt_max_ns"]):
        raise RuntimeError("incomplete or inconsistent shared memory benchmark counters")
    if data["errors"]:
        raise RuntimeError(f"shared memory payload errors: {data['errors']}")
    data["mb_s"] = round(data["bytes"] * 1000 / data["duration_ns"], 3)
    return data


def measure_can(board, result, freq):
    match = board.rtos("can loopback", CAN)
    result.update(fields(match[0]))
    diagnostics = re.findall(rb"\[CANPIO\] ([^\r\n]+)", match.string[:match.start()])
    if diagnostics:
        result["first_error"] = diagnostics[0].decode(errors="replace")
    if not result["ticks"] or not freq:
        raise RuntimeError("CAN1 loopback has no timer measurement")
    result["loopback_frames_per_second"] = round(result["frames"] * freq / result["ticks"], 1)
    if (result["tx_irqs"], result["frames"], result["rx_irqs"], result["errors"]) != (256, 256, 256, 0):
        raise RuntimeError(f"CAN1 loopback check failed: {result}")


def can_series(board, result, freq, count):
    """Repeat the fixed 256-frame workload, keeping the first failed round."""
    if count == 1:
        measure_can(board, result, freq)
        return
    rounds = result["rounds"] = []
    result.update(requested_rounds=count, passed_rounds=0)
    for index in range(1, count + 1):
        sample = {}
        rounds.append(sample)
        try:
            measure_can(board, sample, freq)
        except (OSError, RuntimeError) as exc:
            result["failed_round"] = index
            result["first_error"] = sample.get("first_error", str(exc))
            raise RuntimeError(f"round {index}/{count}: {exc}") from exc
        else:
            result["passed_rounds"] = index
        finally:
            for key in ("tx_irqs", "rx_irqs", "frames", "errors", "ticks", "fifo_count_mismatches"):
                if key in sample:
                    result[key] = result.get(key, 0) + sample[key]
    # Use controller ticks, excluding the UART commands between rounds.
    result["loopback_frames_per_second"] = round(result["frames"] * freq / result["ticks"], 1)


def recover(board, runs, attempts, freq, warm_reboot=False):
    for _ in range(attempts):
        # Require the qualification image with its restartable initramfs.
        board.linux('test "$(hostname)" = taichu-linux && grep -qw panic=1 /proc/cmdline')
        before = re.search(JOURNAL, board.linux("ringcheck arm"), re.MULTILINE)
        if before is None or int(before[4]) != 0:
            raise RuntimeError("could not arm the lossless journal")
        now = time.monotonic()
        panic = None
        if warm_reboot:
            # PID 1 is a shell. BusyBox reboot -f invokes the reboot syscall directly.
            board.line("sync; reboot -f")
        else:
            board.line("echo c > /proc/sysrq-trigger")
            board.expect(rb"Kernel panic - not syncing:", 8)
            panic = time.monotonic()
        reset = board.expect(
            rb"\[LINUX-RESET\] generation=(\d+) restore_us=(\d+)"
            rb"(?: begin=(\d+) stopped=(\d+) restored=(\d+) ready=(\d+))?\r?\n", 9
        )
        after = board.expect(JOURNAL, 12)
        control = board.expect(CONTROL, 8)
        board.expect(LINUX, 8)
        ready = time.monotonic()
        stopped = re.search(JOURNAL, board.linux("ringcheck stop"), re.MULTILINE)
        if stopped is None or int(stopped[1]) != int(after[2]) or int(stopped[4]) != 0:
            raise RuntimeError("journal continuity check after reconnect failed")
        run = {
            "generation": int(reset[1]), "restore_us": int(reset[2]),
            "trigger_to_ready_s": round(ready - now, 3),
            "replayed": int(after[3]), "journal_overflow": int(after[4]),
            "drained_after_ready": int(stopped[3]),
            "control_cycles": int(control[1]), "missed_periods": int(control[2]),
            **control_peak(control, freq),
        }
        if panic is not None:
            run["panic_to_ready_s"] = round(ready - panic, 3)
        if reset[3] is not None and control[4] is not None:
            begin, stopped_cpu, restored, resumed = (int(reset[i]) for i in range(3, 7))
            peak = int(control[4])
            run["phase_us"] = {
                "quiesce": round((stopped_cpu - begin) * 1_000_000 / freq, 3),
                "restore_payload": round((restored - stopped_cpu) * 1_000_000 / freq, 3),
                "partition_rebuild": round((resumed - restored) * 1_000_000 / freq, 3),
            }
            run["irq_peak_phase"] = next(
                name for limit, name in (
                    (begin, "before_reset"), (stopped_cpu, "quiesce"),
                    (restored, "restore_payload"), (resumed, "partition_rebuild"),
                    (float("inf"), "after_reset"),
                ) if peak < limit
            )
        runs.append(run)
        if (int(before[2]) != int(after[1]) or int(after[3]) == 0
                or int(after[2]) - int(after[1]) != int(after[3])
                or int(stopped[2]) - int(stopped[1]) != int(stopped[3])
                or int(after[4]) != 0 or int(control[1]) < (1 if warm_reboot else 1000)
                or int(control[2]) != 0):
            raise RuntimeError(f"recovery failed continuity check: {runs[-1]}")


def qualify(board, checks, args):
    board.linux('test "$(hostname)" = taichu-linux && test -x /bin/ringcheck && '
                'test "$(cat /sys/devices/system/cpu/online)" = 0-1')
    selected = {args.check} if args.check != "all" else {"interference", "can", "shared", "recovery"}
    if not args.panic_attempts:
        selected.discard("recovery")
    interference = {}
    failures = []
    if "interference" in selected:
        progress(args, "check_interference")
        checks["interference"] = interference
        try:
            board.linux("stress-ng --version")
            measure_interference(board, interference, args.trials)
        except (RuntimeError, TimeoutError) as exc:
            failures.append(f"interference: {exc}")
    freq = interference["uncached_idle"]["windows"][0]["freq"] if "uncached_idle" in interference else None
    if not freq and selected.intersection({"can", "recovery", "warm_reboot"}):
        progress(args, "check_timer")
        try:
            board.rtos("quiet", rb"periodic heartbeat output muted")
            if "warm_reboot" in selected:
                board.rtos("cache", rb"\[RTCTRL\] private cache enabled")
            freq = capture(board, 1)[0]["freq"]
        except (RuntimeError, TimeoutError) as exc:
            failures.append(f"RTOS timer: {exc}")
    if "can" in selected:
        progress(args, "check_can")
        try:
            can_series(board, checks.setdefault("can_pio", {}), freq or 0, args.can_rounds)
        except (RuntimeError, TimeoutError) as exc:
            failures.append(f"CAN PIO: {exc}")
    if "shared" in selected:
        progress(args, "check_shared")
        try:
            checks["shared_memory"] = measure_ipc(board)
        except (RuntimeError, TimeoutError) as exc:
            failures.append(f"shared memory: {exc}")
    for check, attempts in (("recovery", args.panic_attempts), ("warm_reboot", 1)):
        if check not in selected:
            continue
        progress(args, f"check_{check}")
        try:
            if not freq:
                raise RuntimeError("RTOS timer frequency not available")
            recover(board, checks.setdefault(check, []), attempts, freq, warm_reboot=check == "warm_reboot")
        except (RuntimeError, TimeoutError) as exc:
            failures.append(f"{check}: {exc}")
    if failures:
        raise RuntimeError("; ".join(failures))


def timing_failures(checks, budget):
    """Apply one rule to standalone, combined, and model qualification runs."""
    failures = []
    peaks = {}
    checks.pop("irq_over_budget_us", None)

    def peak_us(sample):
        # The displayed three decimals can round an over-budget tick down
        # to the limit. Older reports only have the converted fields.
        if "irq_max" in sample and sample.get("freq"):
            return sample["irq_max"] * 1_000_000 / sample["freq"]
        return sample["max_irq_us"] if "max_irq_us" in sample else sample["irq_max_us"]

    def record(name, peak, missed):
        if missed:
            failures.append(f"{name}: missed {missed} control periods")
        if budget is not None and peak > budget:
            failures.append(f"{name}: IRQ peak {peak} us exceeded {budget} us")
            peaks[name] = peak

    for phase, values in checks.get("interference", {}).items():
        if phase == "ratios":
            continue
        windows = values if isinstance(values, list) else values["windows"]
        if not windows:
            failures.append(f"{phase}: no latency windows")
            continue
        if any(w["early"] or w["rebases"] or w["overruns"] for w in windows):
            failures.append(f"{phase}: invalid, rebased or overrun samples")
        peak = max(map(peak_us, windows))
        if isinstance(values, list):
            record(phase, peak, 0)
        else:
            if values["observed_cycles"] < sum(w["samples"] for w in windows):
                failures.append(f"{phase}: continuous observation did not cover all samples")
            record(phase, max(peak, peak_us(values)), values["missed_periods"])

    for phase in ("unlimited", "cpu_limited"):
        for index, sample in enumerate(checks.get("model_workload", {}).get(phase, []), 1):
            record(f"{phase} #{index}", peak_us(sample), sample["missed_periods"])
    for phase in ("warm_reboot", "recovery"):
        for index, sample in enumerate(checks.get(phase, []), 1):
            record(f"{phase} #{index}", peak_us(sample), sample["missed_periods"])
    if peaks:
        checks["irq_over_budget_us"] = peaks
    return failures


def expect_vendor(board):
    board.send(b"\r")
    try:
        board.expect(VENDOR, 5)
    except TimeoutError:
        # Kernel messages can split the first shell prompt after a reboot.
        # Request one redraw only when the vendor prompt suffix was seen.
        if not re.search(rb"DLRK3588:[^\r\n]+# ", board.pending):
            raise
        board.send(b"\r")
        board.expect(VENDOR, 5)


def audit_vendor(board):
    expect_vendor(board)
    dt = board.linux(
        "cd /sys/firmware/devicetree/base && "
        "for node in npu@* rknpu@* rkisp@* isp@* iommu@fc* iommu@fdab* iommu@fdc* pcie@* ethernet@* dma-controller@* can@*; do "
        'test -d "$node" || continue; '
        'for key in compatible status interrupts iommus iommu-map dmas; do '
        'test -f "$node/$key" || continue; printf "[DT] %s %s " "$node" "$key"; '
        'case "$key" in compatible|status) tr "\\000" " " < "$node/$key"; echo;; '
        '*) od -An -v -tx1 "$node/$key" | tr -d " \\n"; echo;; esac; done; done'
    )
    nodes = {}
    for node, key, value in re.findall(rb"(?:^|[\r\n])\[DT\] ([\w@-]+) ([\w-]+) ([^\r\n]+)", dt):
        nodes.setdefault(node.decode(), {})[key.decode()] = value.decode().strip()
    if "npu@fdab0000" not in nodes:
        raise RuntimeError("board device tree inventory is incomplete")
    linux = board.linux(
        "printf '[VENDOR] %s\\n' \"$(uname -r)\"; "
        "for dev in /sys/bus/pci/devices/*; do "
        'test ! -e "$dev" || printf "[PCI] %s\\n" "${dev##*/}"; done; '
        "for group in /sys/kernel/iommu_groups/*; do "
        'for dev in "$group"/devices/*; do test ! -e "$dev" || '
        'printf "[GROUP] %s %s\\n" "${group##*/}" "${dev##*/}"; done; done'
    )
    version = re.search(rb"(?:^|[\r\n])\[VENDOR\] ([^\r\n]+)", linux)
    if version is None:
        raise RuntimeError("vendor kernel version missing")
    return {
        "kernel": version[1].decode(), "device_tree": nodes,
        "pci_devices": [dev.decode() for dev in re.findall(rb"^\[PCI\] (\S+)", linux, re.MULTILINE)],
        "iommu_groups": {
            dev.decode(): int(group)
            for group, dev in re.findall(rb"^\[GROUP\] (\d+) (\S+)", linux, re.MULTILINE)
        },
    }


def audit_vendor_workloads(board, result):
    result["isp"] = {"status": "unavailable"}
    board.linux("test \"$(hostname)\" = ATK-DLRK3588")
    # Node registration alone does not demonstrate a sensor or ISP output.
    probe = board.linux(
        "capture=$(mktemp) && { LC_ALL=C timeout 5 v4l2-ctl -d /dev/video-camera0 --stream-mmap "
        "--stream-count=3 --stream-to=\"$capture\"; rc=$?; "
        "printf '[RKISP] rc=%s bytes=%s\\n' \"$rc\" \"$(wc -c < \"$capture\")\"; rm -f -- \"$capture\"; }", 8
    )
    status = re.search(rb"^\[RKISP\] rc=(\d+) bytes=(\d+)\r?$", probe, re.MULTILINE)
    if not status:
        raise RuntimeError("camera preflight did not return an exit code")
    topology = board.linux(
        "printf '[RKISPNODE] %s\\n' \"$(readlink -f /dev/video-camera0)\"; "
        "for media in /dev/media*; do LC_ALL=C media-ctl -d \"$media\" -p 2>/dev/null; done | "
        "sed -nE 's/^- entity [0-9]+: (m[0-9]+_[bf]_[^(]+) \\(.*/[RKISPSENSOR] \\1/p'; "
        "dmesg | grep -Ei '(imx(335|415)|ov13850).*unexpected sensor id|rkisp.*get remote sensor' | tail -12 | sed 's/^/[RKISPLOG] /'",
    )
    node = re.search(rb"(?:^|[\r\n])\[RKISPNODE\] ([^\r\n]+)", topology)
    result["isp"] = {
        "status": "captured" if status[1] == b"0" and int(status[2]) > 0 else "unavailable",
        "exit_code": int(status[1]),
        "bytes": int(status[2]),
        "output": probe[:status.start()].decode(errors="replace").strip()[-400:],
        "node": node[1].decode() if node else None,
        "sensor_entities": [row.decode() for row in re.findall(rb"^\[RKISPSENSOR\] ([^\r\n]+)", topology, re.MULTILINE)],
        "diagnostics": [row.decode(errors="replace") for row in re.findall(rb"^\[RKISPLOG\] ([^\r\n]+)", topology, re.MULTILINE)],
    }
    qos = result.setdefault("npu_qos", {"scope": "vendor_linux", "model": "MobileNet V1"})
    output = board.linux_script(Path(__file__).with_name("rk3588_vendor_npu_qos.sh"), 55)
    for name, read, write in re.findall(
            rb"^\[RKQOS\] (baseline|shaped|restored) read=(0x[\da-f]+) write=(0x[\da-f]+)\r?$",
            output, re.MULTILINE):
        qos.setdefault(name.decode(), {})["shaper"] = {"read": read.decode(), "write": write.decode()}
    for name, frames, fps, before, after in re.findall(
            rb"^\[RKQOS\] (baseline|shaped|restored) frames=(\d+) fps=([\d.]+) "
            rb"dmc_start_hz=(\d+) dmc_end_hz=(\d+)\r?$", output, re.MULTILINE):
        qos.setdefault(name.decode(), {}).update(frames=int(frames), fps=float(fps),
                                                dmc_start_hz=int(before), dmc_end_hz=int(after))
    if any(not {"shaper", "fps"} <= qos.get(name, {}).keys() for name in ("baseline", "shaped", "restored")):
        raise RuntimeError("NPU QoS comparison did not capture all three windows")


def file_crc32(file):
    checksum = 0
    with file.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum = zlib.crc32(block, checksum)
    return checksum


def boot_images(args, model):
    images = {name: (address, args.images / name) for name, address in IMAGES.items()}
    if model:
        images = {name: images[name] for name in ("Image", "freertos-test.bin")}
        images.update({name: (address, WORKLOAD_DIR / name) for name, address in WORKLOAD_IMAGES.items()})
    return images


def load(board, args, checks, staged=None, model=False):
    # A vendor Linux boot can stage all assets over HTTP. An existing U-Boot
    # session can still load a standard qualification image over TFTP.
    directory_context = (nullcontext(None) if staged else
                         tempfile.TemporaryDirectory(prefix="taichu-qual-", dir=args.tftp_root))
    with directory_context as directory:
        images = boot_images(args, model)
        if not staged:
            stage = Path(directory)
            stage.chmod(0o755)
            for name, (_, source) in images.items():
                file = stage / name
                shutil.copyfile(source, file)
                file.chmod(0o644)
        if b"U-Boot" not in board.uboot("version"):
            raise RuntimeError("serial console is not at the U-Boot prompt")
        if model:
            info = board.uboot("bdinfo")
            banks = re.findall(rb"-> start\s*= (0x[\dA-Fa-f]+)\s+-> size\s*= (0x[\dA-Fa-f]+)", info)
            if not any(int(base, 16) <= WORKLOAD_RAM and WORKLOAD_RAM + WORKLOAD_RAM_SIZE <=
                       int(base, 16) + int(size, 16) for base, size in banks):
                raise RuntimeError("U-Boot does not report a RAM bank covering the guest model area")
            if (WORKLOAD_DIR / "initramfs-workloads.cpio").stat().st_size >= WORKLOAD_RAM_SIZE // 2:
                raise RuntimeError("workload initramfs is too large to unpack in guest RAM")
            board.uboot(f"mw.l {WORKLOAD_RAM:x} 0 {WORKLOAD_RAM_SIZE // 4:x}", 45)
        if not staged:
            for key, value in (("ipaddr", args.board_ip), ("serverip", args.server_ip)):
                board.uboot(f"setenv {key} {value}")
        transfers = {}
        for name, (address, file) in images.items():
            if args.studio_run:
                print(f"RAM {name}", flush=True)
            if not staged:
                file = stage / name
            size = file.stat().st_size
            checksum = file_crc32(file)
            if board.crc_matches(address, size, checksum):
                transfers[name] = "verified in RAM"
                continue
            if LINUX_PAYLOAD <= address and address + size <= LINUX_PAYLOAD_END:
                saved = SNAPSHOT + address - LINUX_PAYLOAD
                if board.crc_matches(saved, size, checksum):
                    board.uboot(f"cp.b {saved:x} {address:x} {size:x}", 25)
                    if board.crc_matches(address, size, checksum):
                        transfers[name] = "restored from verified snapshot"
                        continue
            try:
                if staged:
                    bundle, offsets = staged
                    result = board.uboot(f"ext4load mmc 0:8 {address:x} /{bundle} {size:x} {offsets[name]:x}", 90)
                    complete = rb"\b" + str(size).encode() + rb" bytes read\b"
                    method = "HTTP to vendor staging, ext4load to RAM"
                else:
                    result = board.uboot(f"tftp {address:#x} {stage.name}/{name}", args.tftp_timeout)
                    complete = rb"Bytes transferred = " + str(size).encode() + rb"\b"
                    method = "TFTP"
            except TimeoutError:
                board.send(b"\x03")
                raise
            if not re.search(complete, result):
                # uboot() consumed the next prompt. A TFTP failure leaves the
                # board there, while HTTP staging has its own cleanup boot.
                if not staged and args.studio_run:
                    print("STUDIO_BOARD uboot", flush=True)
                raise RuntimeError(f"{method} did not transfer all {size} bytes of {name}: {result[-500:]!r}")
            if not board.crc_matches(address, size, checksum):
                raise RuntimeError(f"{method} checksum mismatch for {name}")
            transfers[name] = method
        checks["transfer"] = transfers
        board.line(f"booti 0x40200000 - {args.board_dtb:#x}")
        isolation = board.expect(
            rb"\A((?s:.*?))Stage-2 isolation verified private_pages=(\d+) shared_pages=(\d+)\r?\n", 15
        )
        checks["ownership"] = {
            "private_pages": int(isolation[2]), "shared_pages": int(isolation[3]),
            "can1_exclusive_rtos": b"verified exclusive can1-pio mapping to freertos-vm1" in isolation[1],
            "dma_assignment_disabled": b"DMA assignment disabled" in isolation[1],
        }
        guest_ready = board.expect(rb"\A((?s:.*?))" + LINUX, 60)
        if not all(checks["ownership"].values()):
            raise RuntimeError("missing Stage-2, exclusive CAN1 or DMA assignment verification")
        clock = re.search(rb"\bCNTFRQ=(\d+) Hz", isolation[1])
        if clock:
            checks["timer_frequency_hz"] = int(clock[1])
        checks["mpam"] = {
            int(cpu): {"major": int(major), "minor": int(minor)}
            for cpu, major, minor in re.findall(
                rb"pCPU (\d+) MPAM major=(\d+) minor=(\d+)", isolation[1] + guest_ready[1]
            )
        }
        checks["dsu"] = {
            int(cpu): {"id": id_value.decode(), "partition": partition.decode(), "scheme": scheme.decode()}
            for cpu, id_value, partition, scheme in re.findall(
                rb"\[RKQUAL-DSU\] cpu=(\d+) id=(0x[\da-f]+) partition=(0x[\da-f]+) scheme=(0x[\da-f]+)",
                isolation[1] + guest_ready[1]
            )
        }


class VendorBootStarted(RuntimeError):
    """The stop window closed. Wait for vendor Linux before removing staging."""


VENDOR_BOOT = rb"^Starting kernel \.\.\.|^\[\s*\d+\.\d+\] Linux version "
EARLY_BOOT = rb"^DDR [0-9a-f]+ |U-Boot SPL (?:board init|20\d\d)"


def enter_uboot(board, source):
    if source == "vendor":
        board.send(b"\r")
        board.expect(VENDOR, 5)
        board.line("sync; reboot")
    else:
        board.send(b"\x1c")
        board.expect(rb"\[TAICHU-GUEST\] OK console", 4)
        board.line("reboot-board")
    # The bridge can lose the entire SPL banner. DDR initialization starts
    # earlier and the installed image can be booting in less than two seconds.
    end = time.monotonic() + 75
    missed = "U-Boot missed the stop key and booted the installed Linux image"
    try:
        banner = board.expect(EARLY_BOOT + b"|" + VENDOR_BOOT, 1)
        if re.match(VENDOR_BOOT, banner[0]):
            raise VendorBootStarted(missed)
    except TimeoutError:
        pass
    while time.monotonic() < end:
        board.send(b"\x03\r")
        try:
            prompt = board.expect(UBOOT + b"|" + VENDOR_BOOT, 0.2)
        except TimeoutError:
            continue
        if b"=> " not in prompt[0]:
            raise VendorBootStarted(missed)
        boot_log = prompt.string[:prompt.start()]
        firmware = re.search(rb"NOTICE:\s+BL31: ([^\r\n]+)", boot_log)
        partition = re.search(rb"l3 cache partition (cfg-\d+)", boot_log)
        return {"bl31": firmware[1].decode(errors="replace") if firmware else None,
                "l3_partition_config": partition[1].decode() if partition else None}
    raise TimeoutError("U-Boot did not stop at its prompt")


def progress(args, phase):
    if args.studio_run:
        print(f"STUDIO_PHASE {phase}", flush=True)


class BootBundle:
    """A virtual file with the 512-byte aligned offsets used by U-Boot ext4load."""

    def __init__(self, images):
        self.offsets = {}
        self.size = 0
        self.parts = []
        for name, (_, source) in images.items():
            size = source.stat().st_size
            if not size:
                raise RuntimeError(f"empty boot image: {name}")
            start = (self.size + 511) & ~511
            self.offsets[name] = start
            self.parts.append((start, source, size))
            self.size = start + size

    def send(self, connection, offset):
        """Resume inside any image or gap without a second on-disk copy."""
        for start, source, size in self.parts:
            end = start + size
            if offset >= end:
                continue
            if offset < start:
                connection.sendall(bytes(start - offset))
                offset = start
            with source.open("rb") as payload:
                sent = connection.sendfile(payload, offset=offset - start, count=end - offset)
                if sent != end - offset:
                    raise OSError(f"short read from {source.name}")
            offset = end


def resume_offset(header, size):
    if header is None:
        return 0
    match = re.fullmatch(r"bytes=([0-9]{1,20})-", header)
    if not match or int(match[1]) >= size:
        raise ValueError("expected an open-ended range within the image bundle")
    return int(match[1])


@contextmanager
def serve_bundle(args, name, bundle, requests):
    size = bundle.size

    class BundleDownload(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.client_address[0] != str(args.board_ip) or self.path != f"/{name}":
                self.send_error(404)
                return
            self.connection.settimeout(40)
            header = self.headers.get("Range")
            try:
                offset = resume_offset(header, size)
            except ValueError:
                self.send_error(416)
                return
            request = {"offset": offset, "status": 206 if header else 200, "completed": False}
            requests.append(request)
            self.send_response(request["status"])
            self.send_header("Content-Length", str(size - offset))
            self.send_header("Accept-Ranges", "bytes")
            if header:
                self.send_header("Content-Range", f"bytes {offset}-{size - 1}/{size}")
            self.end_headers()
            try:
                bundle.send(self.connection, offset)
            except OSError as error:
                request["error"] = str(error)
                return  # The board can resume with Range on its next attempt.
            request["completed"] = True

    try:
        server = http.server.ThreadingHTTPServer((str(args.server_ip), 0), BundleDownload)
    except OSError as exc:
        raise RuntimeError(f"Cannot serve images on {args.server_ip}. "
                           f"Check the Studio host's direct Ethernet IPv4 address: {exc}") from exc
    with server:
        serving = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        serving.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            serving.join()


# Keep the POSIX script in the verified runner so a portable package only
# needs one executable input. The six arguments are generated or typed here.
STAGE_SCRIPT = r"""
set -e
dst=$1
src=$2
name=$3
target=/userdata/$name
url=http://$dst:$4/$name
size=$5
limit=$6
test ! -e "$target"
test ! -e "$target.part"

dev=
addr=
route=
profile=
cleanup() {
    rm -f -- "$target.part"
    if [ -n "$profile" ]; then nmcli -w 10 connection delete id "$profile" >/dev/null; fi
    if [ -n "$route" ]; then ip route del "$dst/32" dev "$dev"; fi
    if [ -n "$addr" ]; then ip addr del "$src/32" dev "$dev"; fi
}
trap cleanup EXIT
# The vendor shell can become ready before PHY negotiation finishes.
for attempt in 1 2 3 4 5 6 7 8 9 10; do
    for link in /sys/class/net/eth*/carrier; do
        if [ "$(cat "$link" 2>/dev/null)" = 1 ]; then
            dev=$(basename "$(dirname "$link")")
            break 2
        fi
    done
    sleep 1
done
if [ -z "$dev" ]; then
    echo 'No Ethernet carrier on the board. Check the direct cable.' >&2
    exit 1
fi

if [ "$(LC_ALL=C nmcli -g GENERAL.NM-MANAGED device show "$dev" 2>/dev/null)" = yes ]; then
    nmcli -w 10 connection add save no type ethernet ifname "$dev" con-name "$name" \
        connection.autoconnect no ipv4.method manual ipv4.addresses "$src/32" \
        ipv4.routes "$dst/32" ipv4.never-default yes ipv6.method disabled >/dev/null
    profile=$name
    nmcli -w 20 connection up id "$profile" ifname "$dev" >/dev/null
else
    if ! ip -o -4 addr show dev "$dev" | grep -qF " $src/"; then
        ip addr add "$src/32" dev "$dev"
        addr=1
    fi
    if ! ip -4 route get "$dst" from "$src" 2>/dev/null | grep -v ' via ' | grep -qF " dev $dev "; then
        ip route add "$dst/32" dev "$dev" src "$src"
        route=1
    fi
fi

for attempt in 1 2 3; do
    if command -v curl >/dev/null; then
        curl -fSs --noproxy '*' --connect-timeout 10 --max-time "$limit" \
            --speed-time 15 --speed-limit 1024 --continue-at - --interface "$src" "$url" -o "$target.part" && break
    else
        timeout "$limit" wget -cq --no-proxy --bind-address="$src" -O "$target.part" "$url" && break
    fi
    if [ "$(stat -c%s "$target.part" 2>/dev/null)" = "$size" ]; then break; fi
done
test "$(stat -c%s "$target.part")" = "$size"
mv "$target.part" "$target"
sync -f "$target"
"""


def upload_boot_bundle(board, args, name, staging, bundle):
    size = bundle.size
    # Larger bundles take several minutes over some VM-hosted USB NICs.
    # Keep the stall timeout short while allowing a slow, active transfer.
    attempt_timeout = max(70, math.ceil(size / (2 * 1024 * 1024)))

    requests = staging["http_requests"] = []
    staging["bytes"] = size

    with serve_bundle(args, name, bundle, requests) as port:
        board.linux('test "$(findmnt -n -o SOURCE /userdata)" = /dev/mmcblk0p8 && '
                    'test "$(findmnt -n -o FSTYPE /userdata)" = ext4 && '
                    '{ command -v curl || command -v wget; }')
        params = f"set -- {args.server_ip} {args.board_ip} {name} {port} {size} {attempt_timeout}\n"
        board.run_staging_script(params + STAGE_SCRIPT, 3 * attempt_timeout + 55)
    staging["downloaded"] = True


def remove_bundle(board, staging, name):
    path = f"/userdata/{name}"
    board.linux(f"rm -f -- {path} {path}.part && test ! -e {path} && test ! -e {path}.part")
    staging["removed"] = True


def stage_boot_images(board, args, staging, model):
    bundle = BootBundle(boot_images(args, model))
    name = f".taichu-model-{secrets.token_hex(8)}"
    staging.update(path=f"/userdata/{name}", removed=False)
    try:
        upload_boot_bundle(board, args, name, staging, bundle)
    except (OSError, RuntimeError):
        try:
            board.send(b"\x03")
            expect_vendor(board)
            remove_bundle(board, staging, name)
        except (OSError, RuntimeError) as cleanup:
            staging["cleanup_error"] = str(cleanup)
        raise
    return name, bundle.offsets


def return_to_vendor(board):
    board.send(b"\x03\r")
    try:
        prompt = board.expect(UBOOT + b"|" + VENDOR, 1)[0]
        if b"=> " not in prompt:
            return
    except TimeoutError:
        try:
            enter_uboot(board, "qualification")
        except VendorBootStarted:
            # The board is already returning to Linux on its own.
            board.expect(VENDOR, 100)
            return
    board.line("boot")
    board.expect(VENDOR, 100)


def clean_staged_images(board, args, staging, name, *, vendor_booting=False):
    progress(args, "clean_model")
    if vendor_booting:
        board.expect(VENDOR, 100)
    else:
        return_to_vendor(board)
    remove_bundle(board, staging, name)
    if args.studio_run:
        print("STUDIO_BOARD vendor", flush=True)


@contextmanager
def staged_images(board, args, checks, *, model=False, key="image_staging"):
    """Pair every completed upload with cleanup, preserving both errors."""
    progress(args, "stage_model")
    staging = checks[key] = {}
    staged = stage_boot_images(board, args, staging, model)
    try:
        yield staged
    finally:
        failure = sys.exc_info()[1]
        try:
            clean_staged_images(board, args, staging, staged[0],
                                vendor_booting=isinstance(failure, VendorBootStarted))
        except (OSError, RuntimeError, TimeoutError) as error:
            staging["cleanup_error"] = str(error)
            if failure is None:
                raise


def deploy(board, args, checks, staged, *, model=False):
    source = "vendor" if staged else args.reboot_from
    if source:
        progress(args, "check_firmware")
        checks["firmware"] = enter_uboot(board, source)
    progress(args, "check_boot")
    load(board, args, checks, staged=staged, model=model)
    if args.studio_run:
        print("STUDIO_BOARD qualification", flush=True)


def run_standard(board, checks, args):
    vendor = args.reboot_from == "vendor"
    if args.mode == "audit" or (vendor and not args.vendor_http):
        progress(args, "check_audit")
        checks["vendor_iommu"] = audit_vendor(board)
    elif args.vendor_http:
        expect_vendor(board)
    upload = args.mode == "all" and vendor and (args.vendor_http or args.check == "warm_reboot")
    with staged_images(board, args, checks) if upload else nullcontext() as staged:
        if args.mode in ("boot", "all"):
            deploy(board, args, checks, staged)
        if args.mode in ("run", "all"):
            qualify(board, checks, args)


def measure_model(board, result, args, freq):
    board.linux("command -v qwenbench && test -s /opt/rk-workloads/qwen.gguf")
    prepare_cpu_quota(board)
    result["model"] = "Qwen2.5-0.5B-Instruct Q4_K_M"
    result["generated_tokens_per_trial"] = 32
    result["linux_cpus"] = 2
    result["llama_bench_threads"] = 2
    result["cpu_max"] = {"unlimited": "max 100000", "cpu_limited": "60000 100000"}
    for phase, command in (("unlimited", "qwenbench"), ("cpu_limited", "qwenbench limited")):
        windows = result.setdefault(phase, [])
        for _ in range(args.trials):
            output = board.linux(command, 156)
            control = re.search(CONTROL, output)
            payload = re.search(rb"^\[RKLLM\] tokens=32 tokens_per_second=(\d+(?:\.\d+)?)\r?$", output, re.MULTILINE)
            if payload is None or control is None:
                raise RuntimeError("llama-bench or the RTOS returned no benchmark result")
            rate, cycles = float(payload[1]), int(control[1])
            if not math.isfinite(rate) or rate <= 0 or not cycles:
                raise RuntimeError("model throughput and RTOS sample count must be positive")
            windows.append({"tokens_per_second": rate, "observed_cycles": cycles,
                            "missed_periods": int(control[2]),
                            **control_peak(control, freq)})


def isolate_workloads(board, checks, args, model_error):
    progress(args, "check_vendor_workloads")
    if args.reboot_from != "vendor":
        if args.reboot_from == "qualification":
            enter_uboot(board, "qualification")
        else:
            # A bare Enter repeats the last U-Boot command, including a failed
            # TFTP transfer. Wait for a fresh command echo and prompt instead.
            if b"U-Boot" not in board.uboot("version"):
                raise RuntimeError("serial console is not at the U-Boot prompt")
        board.line("boot")
        board.expect(VENDOR, 100)
    # The vendor prompt also prevents the native benchmark from running in a VM.
    checks["vendor_iommu"] = audit_vendor(board)
    vendor = checks.setdefault("vendor_workloads", {})
    failures = []
    try:
        audit_vendor_workloads(board, vendor)
    except (RuntimeError, TimeoutError) as exc:
        failures.append(f"vendor workload: {exc}")
    model = model_error is None
    try:
        with staged_images(board, args, checks, model=model, key="model_staging") as staged:
            deploy(board, args, checks, staged, model=model)
            measure_workloads_guest(board, checks, args, model_error, failures)
    except (OSError, RuntimeError, TimeoutError) as exc:
        failures.append(str(exc))
    if failures:
        raise RuntimeError("; ".join(failures))


def measure_workloads_guest(board, checks, args, model_error, failures):
    progress(args, "check_interference")
    checks["interference"] = interference = {}
    try:
        measure_interference(board, interference, args.trials)
    except (RuntimeError, TimeoutError) as exc:
        failures.append(f"interference: {exc}")
    if model_error is None:
        progress(args, "check_model")
        try:
            freq = checks.get("timer_frequency_hz")
            if not freq:
                raise RuntimeError("RTOS timer frequency is unavailable")
            if "cached_idle" not in interference:
                board.rtos("cache", rb"\[RTCTRL\] private cache enabled")
            measure_model(board, checks.setdefault("model_workload", {}), args, freq)
        except (ValueError, RuntimeError, TimeoutError) as exc:
            failures.append(f"guest LLM: {exc}")
    else:
        failures.append(model_error)
    if set(checks["dsu"]) != {0, 1, 2, 3} or any(
            "0xffffffffffffffff" in row.values() for row in checks["dsu"].values()):
        failures.append("failed to read the DSU state from EL2")
    else:
        failures.append("DSU partition writes require a verified EL3 firmware handoff")
    if checks["ownership"]["dma_assignment_disabled"]:
        failures.append("Linux guest has no EL2-owned NPU or ISP DMA domain")
    if checks.get("vendor_workloads", {}).get("isp", {}).get("status") != "captured":
        failures.append("vendor ISP produced no frames; see the camera node, media graph sensors and kernel diagnostics")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("audit", "boot", "run", "all"))
    parser.add_argument("--port", default="/dev/ttyACM0")
    parser.add_argument("--images", type=Path, default=Path("out/rk3588/qualification"))
    parser.add_argument("--tftp-root", type=Path, default=Path("/srv/tftp"))
    parser.add_argument("--tftp-timeout", type=int, default=420, metavar="SECONDS")
    parser.add_argument("--server-ip", type=ipaddress.IPv4Address, default="192.0.2.1")
    parser.add_argument("--board-ip", type=ipaddress.IPv4Address, default="192.0.2.2")
    parser.add_argument("--board-dtb", type=lambda value: int(value, 0), default=0x08300000)
    parser.add_argument("--reboot-from", choices=("vendor", "qualification"),
                        help="reboot the board into U-Boot before uploading a new RAM image")
    parser.add_argument("--results", type=Path)
    parser.add_argument("--vendor-http", action="store_true",
                        help="stage the standard images over HTTP from vendor Linux for deploy and run")
    parser.add_argument("--bundle-release")
    parser.add_argument("--bundle-manifest-sha256")
    parser.add_argument("--trials", type=int, choices=range(1, 21), default=3, metavar="1..20")
    parser.add_argument("--can-rounds", type=int, choices=range(1, 101), default=1, metavar="1..100",
                        help="consecutive 256-frame batches for the standalone CAN1 check")
    parser.add_argument("--panic-attempts", type=int, choices=range(0, 6), default=0, metavar="0..5")
    parser.add_argument("--irq-budget-us", type=float,
                        help="check the IRQ peak of every measured load and recovery phase")
    parser.add_argument("--check", choices=("all", "interference", "can", "shared", "recovery", "warm_reboot", "workloads"),
                        default="all")
    parser.add_argument("--studio-run", action="store_true",
                        help="create a Studio run directory and stream progress")
    args = parser.parse_args()
    if args.reboot_from and args.mode not in ("boot", "all"):
        parser.error("--reboot-from requires boot or all")
    if args.irq_budget_us is not None and (not math.isfinite(args.irq_budget_us) or args.irq_budget_us <= 0):
        parser.error("--irq-budget-us must be finite and positive")
    if args.check == "recovery" and not args.panic_attempts:
        parser.error("recovery requires at least one intentional panic")
    if args.can_rounds != 1 and (args.check != "can" or args.mode not in ("all", "run")):
        parser.error("--can-rounds requires the standalone CAN1 check")
    if args.check == "workloads" and args.mode != "all":
        parser.error("model and vision isolation requires a fresh RAM boot")
    if args.vendor_http and (args.mode != "all" or args.reboot_from != "vendor" or args.check == "workloads"):
        parser.error("--vendor-http requires a standard check and all --reboot-from vendor")
    if args.mode in ("boot", "all") and (
            args.server_ip == args.board_ip or any(
                ip.is_loopback or not 1 <= ip.packed[0] <= 223 for ip in (args.server_ip, args.board_ip))):
        parser.error("use distinct unicast IPv4 addresses for the board and Studio host")
    if args.studio_run:
        parent = args.results or Path("out/rk3588/studio")
        parent.mkdir(parents=True, exist_ok=True)
        args.results = Path(tempfile.mkdtemp(prefix="qualification.", dir=parent))
        print(f"STUDIO_PORT {args.port}", flush=True)
    else:
        args.results = args.results or Path("out/rk3588/qualification/results")
        args.results.mkdir(parents=True, exist_ok=True)
    result = {
        "schema": 2, "checks": {}, "mode": args.mode, "check": args.check, "port": args.port,
        "irq_budget_us": args.irq_budget_us, "trials": args.trials, "panic_attempts": args.panic_attempts,
    }
    if args.bundle_release and args.bundle_manifest_sha256:
        result["portable_bundle"] = {"release": args.bundle_release, "manifest_sha256": args.bundle_manifest_sha256}
    model_error = None
    if args.check == "workloads":
        progress(args, "build_model")
        try:
            completed = subprocess.run(["bash", "scripts/build/build_rk3588_workloads.sh"], timeout=1800)
            if completed.returncode:
                model_error = f"guest LLM image build failed ({completed.returncode})"
        except (OSError, subprocess.TimeoutExpired) as exc:
            model_error = f"guest LLM image build failed: {exc}"
    try:
        with (args.results / "serial.log").open("wb", buffering=0) as log, Serial(args.port, log) as board:
            if args.check == "workloads":
                isolate_workloads(board, result["checks"], args, model_error)
            else:
                run_standard(board, result["checks"], args)
    except (OSError, RuntimeError, termios.error) as error:
        result["error"] = str(error)
    failures = timing_failures(result["checks"], args.irq_budget_us)
    if failures:
        result["error"] = "; ".join(filter(None, [result.get("error"), *failures]))
    report = args.results / "report.json"
    temporary = report.with_suffix(".tmp")
    temporary.write_text(json.dumps(result, indent=2) + "\n")
    temporary.replace(report)
    if args.studio_run:
        print(f"STUDIO_REPORT {args.results.name}", flush=True)
        if "error" in result:
            print(result["error"], file=sys.stderr, flush=True)
    else:
        print(json.dumps(result, indent=2), file=sys.stderr if "error" in result else sys.stdout)
    return int("error" in result)


if __name__ == "__main__":
    sys.exit(main())
