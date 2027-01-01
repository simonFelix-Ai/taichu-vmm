# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Host-only regression tests for the serial protocol and qualification verdict."""

import io
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import qualify_rk3588 as q


def observation(peak=1.0, missed=0):
    window = dict(irq_max_us=0.833, samples=2048, early=0, rebases=0, overruns=0)
    return dict(windows=[window], max_irq_us=peak, observed_cycles=2048, missed_periods=missed)


def latency_row(peak):
    return (b"[RTLAT] samples=2048 freq=24000000 overruns=0 early=0 rebases=0 "
            b"irq_p99=12 irq_max=%d dispatch_p99=12 dispatch_max=15 jitter_p99=12 jitter_max=15\r\n"
            % peak)


class TransferTests(unittest.TestCase):
    def test_boot_waits_for_the_complete_shared_page_count(self):
        board = q.Serial.__new__(q.Serial)
        board.fd, board.log, board.pending = 42, io.BytesIO(), b""
        board.line = Mock()
        board.uboot = Mock(return_value=b"U-Boot")
        chunks = [
            b"[TAICHU-EL2] DMA assignment disabled (no EL2 IOMMU domains)\r\n"
            b"[TAICHU-EL2] verified exclusive can1-pio mapping to freertos-vm1\r\n"
            b"[TAICHU-EL2] Stage-2 isolation verified private_pages=147456 shared_pages=5",
            b"12\r", b"\n[RKQUAL] ready cpus=0-1\r\n",
        ]
        checks = {}
        with patch.object(q, "boot_images", return_value={}), \
             patch.object(q.select, "select", return_value=([42], [], [])), \
             patch.object(q.os, "read", side_effect=chunks):
            args = Mock(studio_run=False, board_dtb=0x8300000)
            q.load(board, args, checks, staged=("test", {}))
        self.assertEqual(checks["ownership"]["shared_pages"], 512)
        self.assertEqual(board.log.getvalue(), b"".join(chunks))

    def test_tftp_failure_reports_uboot_prompt_to_studio(self):
        board = Mock()
        board.crc_matches.return_value = False
        board.uboot.side_effect = [b"U-Boot", b"", b"", b"ARP Retry count exceeded; starting again"]
        with tempfile.TemporaryDirectory() as root, patch("sys.stdout", new_callable=io.StringIO) as output:
            image = Path(root) / "freertos-test.bin"
            image.write_bytes(b"test")
            args = Mock(studio_run=True, tftp_root=root)
            with patch.object(q, "boot_images", return_value={image.name: (0x72000000, image)}):
                with self.assertRaisesRegex(RuntimeError, "ARP Retry"):
                    q.load(board, args, {})
            self.assertIn("STUDIO_BOARD uboot", output.getvalue().splitlines())
        board.line.assert_not_called()


class TimingTests(unittest.TestCase):
    def test_budget_uses_timer_ticks_before_display_rounding(self):
        for window, continuous, budget, failed in (
            (122, 120, 5.083, True), (120, 122, 5.083, True),
            (121, 121, 5.0419, False), (120, 120, 5, False),
        ):
            with self.subTest(window=window, continuous=continuous, budget=budget):
                row = q.parse_window(latency_row(window))
                control = re.search(q.CONTROL, b"[RTCTRL] hz=1000 cycles=2048 missed=0 irq_max=%d\n"
                                    % continuous)
                with patch.object(q, "capture_intervals", return_value=([row], control)):
                    phase = q.observe_phase(Mock(batch_latency=True), 1)
                checks = {"interference": {"cached_load": phase}}
                self.assertEqual(bool(q.timing_failures(checks, budget)), failed)
                self.assertEqual(phase["max_irq_us"], round(continuous / 24, 3))
                if failed:
                    self.assertGreater(checks["irq_over_budget_us"]["cached_load"], budget)

    def test_model_and_recovery_use_the_same_timer_precision(self):
        board = Mock()
        control = b"[RTCTRL] hz=1000 cycles=2048 missed=0 irq_max=122\r\n"
        board.linux.return_value = control + b"[RKLLM] tokens=32 tokens_per_second=6.4\r\n"
        checks = {"model_workload": {}, "warm_reboot": []}
        q.measure_model(board, checks["model_workload"], Mock(trials=1), 24000000)

        board.linux.side_effect = [
            b"", b"[SHMJOURNAL] first=0 ack=0 records=0 overflow=0\r\n",
            b"[SHMJOURNAL] first=2048 ack=2050 records=2 overflow=0\r\n",
        ]
        replies = iter([
            b"[LINUX-RESET] generation=1 restore_us=100\r\n",
            b"[SHMJOURNAL] first=0 ack=2048 records=2048 overflow=0\r\n",
            control, b"[RKQUAL] ready cpus=0-1\r\n",
        ])
        board.expect.side_effect = lambda pattern, timeout: re.search(pattern, next(replies))
        q.recover(board, checks["warm_reboot"], 1, 24000000, warm_reboot=True)
        self.assertEqual(len(q.timing_failures(checks, 5.083)), 3)
        self.assertFalse(q.timing_failures(checks, 5.084))

    def test_window_rejects_p99_above_maximum(self):
        for metric in (b"irq", b"dispatch", b"jitter"):
            with self.subTest(metric=metric), self.assertRaises(RuntimeError):
                q.parse_window(latency_row(120).replace(metric + b"_p99=12", metric + b"_p99=144"))

    def test_legacy_idle_array_does_not_require_raw_control_ticks(self):
        checks = {"interference": {"uncached_idle": observation()["windows"]}}
        self.assertFalse(q.timing_failures(checks, 0.833))
        self.assertTrue(q.timing_failures(checks, 0.832))

    def test_continuous_spike_between_windows_fails_even_with_good_samples(self):
        checks = {"interference": {"cached_load": observation(5.833),
                                   "cached_limited_load": observation(5.583)}}
        self.assertEqual(len(q.timing_failures(checks, 5)), 2)
        self.assertEqual(checks["irq_over_budget_us"], {"cached_load": 5.833, "cached_limited_load": 5.583})
        self.assertFalse(q.timing_failures(checks, 5.833))
        self.assertNotIn("irq_over_budget_us", checks)

    def test_worst_of_window_and_continuous_peak(self):
        phase = observation()
        phase["windows"][0]["irq_max_us"] = 7.208
        checks = {"interference": {"cached_idle": phase, "ratios": {}}}
        self.assertTrue(q.timing_failures(checks, 5))
        self.assertEqual(checks["irq_over_budget_us"]["cached_idle"], 7.208)

    def test_missed_and_invalid_samples_fail_even_with_no_budget(self):
        for key in ("overruns", "rebases", "early"):
            phase = observation(missed=1)
            phase["windows"][0][key] = 1
            phase["observed_cycles"] = 2047
            self.assertEqual(len(q.timing_failures({"interference": {"uncached_load": phase}}, None)), 3)

    def test_both_model_groups_and_restarts_are_checked(self):
        checks = {"warm_reboot": [observation(5)], "recovery": [observation(5.042)],
                  "model_workload": {"unlimited": [observation(1, 1)], "cpu_limited": [observation(6)]}}
        self.assertEqual(len(q.timing_failures(checks, 5)), 3)
        self.assertEqual(set(checks["irq_over_budget_us"]), {"cpu_limited #1", "recovery #1"})

    def test_cpu_counters_require_two_complete_intervals(self):
        start = {0: [0] * 8, 1: [0] * 8}
        end = {0: [1, 0, 0, 3, 0, 0, 0, 0], 1: [1] * 8}
        self.assertEqual(q.cpu_percentages(start, end), {0: 25, 1: 75})
        with self.assertRaises(RuntimeError):
            q.cpu_percentages(start, {0: end[0]})
        start[0][3] = 4
        end[0][0] = 10
        with self.assertRaises(RuntimeError):
            q.cpu_percentages(start, end)

    def test_iowait_can_decrease_within_accumulated_idle_time(self):
        start = {core: [100, 0, 20, 1000, 2, 0, 0, 0] for core in (0, 1)}
        end = {core: [250, 0, 30, 1041, 1, 0, 0, 0] for core in (0, 1)}
        self.assertEqual(q.cpu_percentages(start, end), {0: 80, 1: 80})
        for counters in ((30, 1000, 1), (30, 999, 4), (19, 1041, 1)):
            end[0][2:5] = counters
            with self.subTest(counters=counters), self.assertRaises(RuntimeError):
                q.cpu_percentages(start, end)


class BundleTests(unittest.TestCase):
    class Receiver(io.BytesIO):
        def sendfile(self, stream, offset, count):
            stream.seek(offset)
            return self.write(stream.read(count))

        def sendall(self, data):
            self.write(data)

    def test_resume_anywhere_in_payload_and_alignment_padding(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / str(n) for n in range(3)]
            for path, data in zip(paths, (b"first", b"b" * 512, b"tail")):
                path.write_bytes(data)
            bundle = q.BootBundle({p.name: (0, p) for p in paths})
            expected = b"first".ljust(512, b"\0") + b"b" * 512 + b"tail"
            self.assertEqual(bundle.offsets, {"0": 0, "1": 512, "2": 1024})
            self.assertEqual(bundle.size, len(expected))
            for offset in (0, 1, 5, 12, 511, 512, 513, 1023, 1024, 1027):
                conn = self.Receiver()
                bundle.send(conn, offset)
                self.assertEqual(conn.getvalue(), expected[offset:])
            paths[-1].write_bytes(b"cut")
            with self.assertRaises(OSError):
                bundle.send(self.Receiver(), 1024)

    def test_range_header(self):
        self.assertEqual(q.resume_offset(None, 10), 0)
        self.assertEqual(q.resume_offset("bytes=9-", 10), 9)
        for value in ("bytes=10-", "bytes=0-1", "items=1-", "bytes=-1", "", "bytes=" + "9" * 5000 + "-"):
            with self.assertRaises(ValueError):
                q.resume_offset(value, 10)


class BootRecoveryTests(unittest.TestCase):
    def test_missed_autoboot_waits_for_linux_without_sending_vmm_commands(self):
        board = Mock()
        checks = {}
        with patch.object(q, "stage_boot_images", return_value=("test", {})):
            with self.assertRaisesRegex(q.VendorBootStarted, "missed"):
                with q.staged_images(board, Mock(studio_run=False), checks):
                    raise q.VendorBootStarted("missed autoboot")
        board.expect.assert_called_once_with(q.VENDOR, 100)
        board.send.assert_not_called()
        board.line.assert_not_called()
        self.assertTrue(checks["image_staging"]["removed"])
        self.assertIn("test ! -e /userdata/test.part", board.linux.call_args.args[0])

    def test_missed_stop_during_cleanup_accepts_vendor_boot(self):
        board = Mock()
        board.expect.side_effect = [TimeoutError(), None]
        staging = {}
        with patch.object(q, "enter_uboot", side_effect=q.VendorBootStarted()):
            q.clean_staged_images(board, Mock(studio_run=False), staging, "test")
        board.expect.assert_called_with(q.VENDOR, 100)
        board.line.assert_not_called()
        self.assertTrue(staging["removed"])

    def test_miss_is_detected_in_early_boot_log(self):
        board = Mock()
        def expect(pattern, timeout):
            return q.re.search(pattern, b"Starting kernel ...\r\n", q.re.MULTILINE)
        board.expect.side_effect = expect
        with self.assertRaises(q.VendorBootStarted):
            q.enter_uboot(board, "qualification")


class ProtocolTests(unittest.TestCase):
    def test_can_series_retains_failed_batch_and_stops_at_first_error(self):
        board = Mock()
        valid = b"[CANPIO] tx_irqs=256 frames=256 rx_irqs=256 errors=0 ticks=1419432 fifo_count_mismatches=2\n"
        bad = (b"[CANPIO] missing or duplicate RX interrupt\n" +
               valid.replace(b"frames=256", b"frames=182").replace(b"errors=0", b"errors=1"))
        board.rtos.side_effect = [q.re.search(q.CAN, line) for line in (valid, bad, valid)]
        result = {}
        with self.assertRaisesRegex(RuntimeError, "round 2/3"):
            q.can_series(board, result, 24000000, 3)
        self.assertEqual(board.rtos.call_count, 2)
        self.assertEqual(result["first_error"], "missing or duplicate RX interrupt")
        self.assertEqual(result["passed_rounds"], 1)
        self.assertEqual(result["failed_round"], 2)
        self.assertEqual(result["frames"], 438)
        self.assertEqual(result["errors"], 1)
        self.assertEqual(result["rounds"][1]["frames"], 182)
        self.assertNotIn("loopback_frames_per_second", result)

    def test_can_series_combines_ticks_instead_of_averaging_rates(self):
        board = Mock()
        template = b"[CANPIO] tx_irqs=256 frames=256 rx_irqs=256 errors=0 ticks=%d\n"
        board.rtos.side_effect = [q.re.search(q.CAN, template % ticks) for ticks in (2400000, 4800000)]
        result = {}
        q.can_series(board, result, 24000000, 2)
        self.assertEqual(result["loopback_frames_per_second"], 1706.7)
        self.assertEqual(result["passed_rounds"], 2)
        self.assertEqual(result["tx_irqs"], 512)
        self.assertNotIn("fifo_count_mismatches", result)

    def test_unplug_does_not_hide_first_error(self):
        serial = Mock(fd=12)
        with patch.object(q.termios, "tcsetattr", side_effect=q.termios.error("unplugged")), \
             patch.object(q.os, "close") as close:
            self.assertIsNone(q.Serial.__exit__(serial, OSError, OSError("unplugged"), None))
            close.assert_called_once_with(12)
            with self.assertRaises(q.termios.error):
                q.Serial.__exit__(serial, None, None, None)

    def test_posix_staging_script_syntax(self):
        subprocess.run(["sh", "-n"], text=True, input=q.STAGE_SCRIPT, check=True)

    def test_stream_cpu_seconds_do_not_rescale_wall_clock_rates(self):
        one = b"stream: memory rate: 354.33 MB read/sec, 236.22 MB write/sec, 30.96 Mflops\n"
        two = b"stream: memory rate: 373.76 MB read/sec, 249.17 MB write/sec, 32.66 Mflops\n"
        totals = b"stress-ng: metrc: [361] stream   300  20.02   3.94   0.05    14.99   75.22\n"
        self.assertEqual(q.stream_metrics(one + two + totals), {
            "stream_read_mib_s": 728.09, "stream_write_mib_s": 485.39,
            "stream_wall_s": 20.02, "stream_cpu_s": 3.99})
        with self.assertRaises(RuntimeError):
            q.stream_metrics(one + totals)

    def test_shm_checks_full_payload_and_counter_order(self):
        board = Mock()
        valid = (b"[SHM] samples=2048 rtt_p50_ns=1000 rtt_p99_ns=2200 rtt_max_ns=3000 "
                 b"bytes=16777216 duration_ns=500000000 errors=0\r\n")
        board.linux.return_value = valid
        self.assertEqual(q.measure_ipc(board)["mb_s"], 33.554)
        for invalid in (valid[:40], valid.replace(b"16777216", b"16777"),
                        valid.replace(b"2200", b"3200"), valid.replace(b"errors=0", b"errors=1"),
                        valid.replace(b"500000000", b"500x00000"),
                        valid.replace(b"errors=0", b"errors=1 errors=0"), valid + valid):
            board.linux.return_value = invalid
            with self.assertRaises(RuntimeError):
                q.measure_ipc(board)

    def test_staging_roundtrip_and_damaged_assignment(self):
        commands = []
        q.Serial.run_staging_script(Mock(linux=lambda cmd, *a, **kw: commands.append(cmd)),
                                    "printf '%s' " + "a" * 800, 10)
        self.assertGreater(len(commands), 3)
        self.assertTrue(all(len(c) < 360 for c in commands))
        def run():
            return subprocess.run(["sh", "-c", "\n".join(commands)], capture_output=True)
        self.assertEqual(run().stdout, b"a" * 800)
        commands[1] = commands[1][:-1]
        broken = run()
        self.assertNotEqual(broken.returncode, 0)
        self.assertFalse(broken.stdout)

    def test_cleanup_failure_preserves_original_error(self):
        checks = {}
        with patch.object(q, "stage_boot_images", return_value=("test", {})), \
             patch.object(q, "clean_staged_images", side_effect=RuntimeError("cleanup failed")):
            with self.assertRaisesRegex(RuntimeError, "boot failed"):
                with q.staged_images(Mock(), Mock(studio_run=False), checks):
                    raise RuntimeError("boot failed")
        self.assertEqual(checks["image_staging"]["cleanup_error"], "cleanup failed")

    def test_can_new_and_legacy_records_and_fail_closed(self):
        board = Mock()
        base = b"[CANPIO] tx_irqs=256 frames=256 rx_irqs=256 errors=0 ticks=1419432"
        for extra in (b"", b" fifo_count_mismatches=1"):
            board.rtos.return_value = q.re.search(q.CAN, base + extra + b"\r\n")
            q.measure_can(board, {}, 24000000)
        self.assertIsNone(q.re.search(q.CAN, base[:-1]))
        board.rtos.return_value = q.re.search(q.CAN, base.replace(b"frames=256", b"frames=182") + b"\n")
        with self.assertRaises(RuntimeError):
            q.measure_can(board, {}, 24000000)


if __name__ == "__main__":
    unittest.main()
