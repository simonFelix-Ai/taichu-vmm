# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Replay the Windows measurement script's serial transcript without a board."""

from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import summarize_rk3588 as s


DIGEST = s.ZERO_SHA256 + "  -\n"


def cpu_stats(phase, edge, uptime, value, cpu0=None):
    row = f"{value} 0 0 {value} 0 0 0 0 0 0"
    return (f"RTSTAT_{phase}_{edge}_BEGIN\n{uptime}.00 8.00\ncpu0 {cpu0 or row}\ncpu1 {row}\n"
            f"0-1\nRTSTAT_{phase}_{edge}_END\n")


def transcript(mode):
    systems = s.RTOS[mode]
    tags = {"FreeRTOS": "RTLAT", "ThreadX": "TXLAT"}

    def status(tick, count):
        return "".join(f"[{name}] status: tick={tick} queue_msgs={count}\n" for name in systems)

    log = status(10, 1)
    for phase, start in (("idle", 10), ("load", 40)):
        if phase == "load":
            log += "RTLOAD_READY\n"
        log += cpu_stats(phase, "begin", start, 10)
        log += f"RTCASE {phase}_1\n"
        for name in systems:
            log += (f"[{tags[name]}] samples=2048 freq=24000000 overruns=0 early=0 rebases=0 "
                    "irq_p99=24 irq_max=48 dispatch_p99=48 dispatch_max=96 "
                    "jitter_p99=12 jitter_max=60\n")
        log += cpu_stats(phase, "end", start + 21, 20)
    log += "RTLOAD_ALIVE\nRTLOAD_STOPPED\nRTSHA_READY\n"
    for i in range(1, 4):
        log += ("/ # read TA _ </proc/uptime; RTSha & PA=$!; RTSha & PB=$!; ...\n"
                + DIGEST * 2 + f"RTSHA_{i} {60 + 10 * i}.00 {64 + 10 * i}.00\n")
    return log + status(9000, 18) + f"RTVERIFIED {'Triple' if mode == 'triple' else systems[0]}\n"


class SummaryTests(unittest.TestCase):
    def test_both_rtos_and_simultaneous_trial(self):
        for mode, systems in s.RTOS.items():
            with self.subTest(mode=mode):
                report = s.summarize(transcript(mode), mode, 1)
                self.assertEqual(report["linux_throughput"], {
                    "rounds": 3, "median_mib_s": 128.0, "verified_digests": 6, "expected_digests": 6,
                })
                for name in systems:
                    self.assertEqual(report["queue_counts"][name], [1, 18])
                    phase = report["phases"]["load"]
                    self.assertEqual(phase["cpu_percent"], [50.0, 50.0])
                    self.assertEqual(phase["results"][name]["irq"], {"p99_us": 1.0, "max_us": 2.0})

    def test_iowait_can_decrease_within_accumulated_idle_time(self):
        begin = cpu_stats("load", "begin", 40, 10, "100 0 20 1000 2 0 0 0 0 0")
        end = cpu_stats("load", "end", 42, 20, "250 0 30 1041 1 0 0 0 0 0")
        self.assertEqual(s.cpu_stats(begin + end, "load")["cpu_percent"], [80, 50])
        for counters in ("30 1000 1", "30 999 4", "19 1041 1"):
            with self.subTest(counters=counters), self.assertRaises(ValueError):
                s.cpu_stats(begin + end.replace("30 1041 1", counters), "load")

    def test_only_digests_after_the_ready_marker_belong_to_the_workers(self):
        log = transcript("triple")
        report = s.summarize(DIGEST + log, "triple", 1)
        self.assertEqual(report["linux_throughput"]["verified_digests"], 6)

    def test_windows_must_belong_to_the_measured_interval(self):
        log = transcript("triple")
        load = cpu_stats("load", "begin", 40, 10)
        end = cpu_stats("load", "end", 61, 20)
        last_status = "[FreeRTOS] status: tick=9000 queue_msgs=18\n"
        for index, invalid in enumerate((
            log.replace("RTLOAD_READY\n", ""),
            log.replace("RTLOAD_ALIVE\nRTLOAD_STOPPED", "RTLOAD_STOPPED\nRTLOAD_ALIVE"),
            log.replace(load, load + load),
            log.replace(load, "").replace(end, load + end),
            log.replace(end, "").replace("RTCASE load_1", end + "RTCASE load_1"),
            log.replace("40.00 8.00", "20.00 8.00"),
            log.replace("70.00 74.00", "58.00 62.00"),
            log.replace("freq=24000000", "freq=2400000", 1),
            log.replace("RTVERIFIED Triple\n", "") + "RTVERIFIED ThreadX\n",
            log.replace(last_status, "").replace("RTSHA_READY\n", "RTSHA_READY\n" + last_status),
            log + "[TXLAT] samples=2048 freq=24000000\n",
        )):
            with self.subTest(case=index), self.assertRaises(ValueError):
                s.summarize(invalid, "triple", 1)
        # PowerShell may print its own markers directly after a prompt.
        s.summarize(log.replace("RTCASE ", "/ # RTCASE ").replace("RTVERIFIED", "> RTVERIFIED"),
                    "triple", 1)

    def test_multi_window_serial_captures_with_status_details(self):
        for mode, systems in s.RTOS.items():
            log = transcript(mode)
            for phase in ("idle", "load"):
                marker = f"RTCASE {phase}_1"
                window = log[log.index(marker):log.index(f"RTSTAT_{phase}_end_BEGIN")]
                log = log.replace(window, "".join(
                    window.replace(marker, f"/ # RTCASE {phase}_{i}") for i in range(1, 6)))
            log = log.replace("queue_msgs=1\n", "queue_msgs=1 heap_free=64000 tasks=4\n")
            with self.subTest(mode=mode):
                report = s.summarize(log, mode, 5, throughput_trials=3)
                self.assertEqual(report["timer_frequency_hz"], 24000000)
                for phase in report["phases"].values():
                    for system in systems:
                        self.assertEqual(phase["results"][system]["samples"], 10240)

    def test_published_summary_stays_with_its_log_when_the_latest_run_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            latest = Path(tmp) / "latest-triple.json"
            runs = []
            for name in ("run.aaaaaaaa", "run.bbbbbbbb"):
                run = Path(tmp) / name
                run.mkdir()
                (run / "triple.log").write_text(transcript("triple"))
                args = ["summarize_rk3588.py", str(run), "triple", "1", "0", "COM3"]
                with patch("sys.argv", args):
                    s.main()
                self.assertIn(name, latest.read_text())
                runs.append((run, latest.read_bytes()))
            for run, report in runs:
                self.assertEqual((run / "report.json").read_bytes(), report)

    def test_entire_missing_last_round_does_not_replace_the_last_report(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp) / "run"
            run.mkdir()
            previous = run.parent / "latest-triple.json"
            previous.write_text("previous")
            log = transcript("triple").replace(DIGEST * 2 + "RTSHA_3 90.00 94.00\n", "")
            (run / "triple.log").write_text(log)
            args = ["summarize_rk3588.py", str(run), "triple", "1", "0", "COM3"]
            with patch("sys.argv", args + ["--throughput-trials", "3"]):
                with self.assertRaisesRegex(ValueError, "expected 3"):
                    s.main()
            self.assertEqual(previous.read_text(), "previous")
            # Custom captures can explicitly request just two rounds.
            summary = s.summarize(log, "triple", 1, throughput_trials=2)
            self.assertEqual(summary["linux_throughput"]["verified_digests"], 4)

    def test_each_timed_round_requires_two_correct_results(self):
        log = transcript("triple")
        for index, bad in enumerate((
            DIGEST + log.replace(DIGEST, "", 1),
            log.replace("RTSHA_READY", "/ # echo RTSHA_READY"),
            log.replace("RTSHA_READY", "RTSHA_READY\nRTSHA_READY"),
            log.replace(DIGEST, "", 1),
            log.replace(DIGEST, "0" * 64 + "  -\n", 1),
            log + DIGEST,
            log.replace("RTSHA_1 70.00 74.00", "RTSHA_1 74.00 74.00"),
            log.replace("RTSHA_2 80.00 84.00", "RTSHA_2 80.00 78.00"),
            log.replace("RTSHA_2 80.00 84.00", "RTSHA_2 72.00 84.00"),
            log.replace("RTSHA_2", "RTSHA_1"),
            log.replace(DIGEST + "RTSHA_1 70.00 74.00\n", "RTSHA_1 70.00 74.00\n" + DIGEST),
        )):
            with self.subTest(case=index), self.assertRaises(ValueError):
                s.summarize(bad, "triple", 1)

    def test_invalid_intervals_or_latency_do_not_publish_a_report(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp) / "run"
            run.mkdir()
            previous = run.parent / "latest-triple.json"
            previous.write_text("previous")
            for old, new in (
                ("10.00 8.00", "32.00 8.00"),
                ("cpu0 10 0 0 10 0 0 0 0 0 0", "cpu0 10 0 0 10 0"),
                ("irq_max=48", "irq_max=2"),
                ("dispatch_max=96", "dispatch_max=9"),
                ("jitter_max=60", "jitter_max=6"),
                ("jitter_max=60", "jitter_max=60 irq_max=48"),
                ("jitter_max=60", "jitter_max=60x"),
                (DIGEST, ""),
            ):
                log = transcript("triple").replace(old, new, 1)
                (run / "triple.log").write_bytes(log.replace("\n", "\r\n").encode())
                args = ["summarize_rk3588.py", str(run), "triple", "1", "0", "COM3"]
                with self.subTest(old=old), patch("sys.argv", args):
                    with self.assertRaises(ValueError):
                        s.main()
                    self.assertEqual(previous.read_text(), "previous")


if __name__ == "__main__":
    unittest.main()
