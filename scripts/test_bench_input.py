"""Test benchmark isolation and shutdown without a terminal or X11 server."""

import os
import select
import signal
import sys
import tempfile
import time
import unittest
from contextlib import contextmanager, nullcontext
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from scripts import bench_input, bench_native


class BenchmarkFreshnessTests(unittest.TestCase):
    def test_first_presentations_exclude_generations_at_or_below_the_baseline(self):
        before = (
            b"snapshot presented generation=9 age_us=200\n"
            b"snapshot presented generation=10 age_us=300\n"
        )
        during = (
            b"snapshot presented generation=10 age_us=500\n"
            b"snapshot presented generation=9 age_us=800\n"
            b"\x1b[32msnapshot presented\x1b[0m generation=11 age_us=1000\n"
            b"snapshot presented generation=11 age_us=2000\n"
            b"snapshot presented generation=12 age_us=3000\n"
        )
        self.assertEqual(
            bench_input.fresh_presentations(before, during), ({11: 1.0, 12: 3.0}, 3)
        )

    def test_first_presentation_counts_without_a_baseline(self):
        during = b"snapshot presented generation=1 age_us=200\n"
        self.assertEqual(bench_input.fresh_presentations(b"", during), ({1: 0.2}, 1))


class BenchmarkFloodTests(unittest.TestCase):
    def test_readiness_requires_progress_after_the_first_nonempty_count(self):
        warmup = bench_input.FLOOD_WARMUP_BYTES
        proc = mock.Mock(poll=lambda: None)
        progress = Path("events.bytes")
        with (
            mock.patch.object(
                bench_input,
                "flood_progress",
                side_effect=[0, warmup, warmup, warmup + 1],
            ) as read,
            mock.patch.object(bench_input.time, "sleep"),
        ):
            bench_input.wait_for_flood(proc, progress)
        self.assertEqual(read.call_args_list, [mock.call(progress)] * 4)

    def test_readiness_times_out_when_output_stops(self):
        with tempfile.TemporaryDirectory() as home:
            progress = Path(home) / "events.bytes"
            progress.write_bytes(bench_input.FLOOD_WARMUP_BYTES.to_bytes(8, "little"))
            proc = mock.Mock(poll=lambda: None)
            with self.assertRaisesRegex(TimeoutError, "sustained progress"):
                bench_input.wait_for_flood(proc, progress, timeout=0.03)

    def test_resumed_writer_still_invalidates_trial_and_reports_slow_sample(self):
        progress = bench_input.FloodProgress(500, 100)
        progress.observe(500, 100.24)
        progress.observe(1000, 100.26)
        args = SimpleNamespace(samples=1, hz=60)
        with (
            mock.patch.object(
                bench_input, "monitor_flood", return_value=nullcontext(progress)
            ),
            mock.patch.object(bench_input.time, "sleep"),
            mock.patch.object(bench_input.time, "perf_counter_ns", return_value=0),
            mock.patch.object(bench_input, "receive", return_value=498_958_000),
            mock.patch("builtins.print") as printed,
            self.assertRaisesRegex(RuntimeError, "delayed sampling can overstate"),
        ):
            bench_input.measure_input_trial(
                args, object(), Path("events.bytes"), mock.Mock(), "interrupt", "c"
            )
        summary, rejection = (call.args[0] for call in printed.call_args_list)
        self.assertIn("max 498.958", summary)
        self.assertIn("gap in observed writer progress 260.0 ms", rejection)
        self.assertIn("latency samples ms (1/1): 498.958", rejection)

    def test_receive_waits_for_complete_record_without_losing_next_event(self):
        events = mock.Mock()
        events.readline.side_effect = [b"inter", b"rupt 498", b"958\n", b"key 500000\n"]
        with mock.patch.object(bench_input.time, "sleep"):
            self.assertEqual(bench_input.receive(events, "interrupt"), 498958)
            self.assertEqual(bench_input.receive(events, "key"), 500000)

    def test_trial_ignores_queued_duplicates_from_earlier_submissions(self):
        events = BytesIO(
            b"key 999999\nkey 1000000\nkey 1000000\nkey 2000000\n"
            b"interrupt 2999999\nkey 5000000\n"
        )
        progress = bench_input.FloodProgress(500, 100)
        progress.observe(1000, 100.1)
        args = SimpleNamespace(samples=2, hz=60)
        with (
            mock.patch.object(
                bench_input, "monitor_flood", return_value=nullcontext(progress)
            ),
            mock.patch.object(bench_input.time, "sleep"),
            mock.patch.object(
                bench_input.time,
                "perf_counter_ns",
                side_effect=[1_000_000, 3_000_000],
            ),
            mock.patch("builtins.print") as printed,
        ):
            bench_input.measure_input_trial(
                args, events, Path("events.bytes"), mock.Mock(), "key", "a"
            )
        self.assertEqual(events.read(), b"")
        self.assertIn(
            "key ms: median 1.000, p95 2.000, max 2.000;", printed.call_args.args[0]
        )

    def test_receive_keeps_one_deadline_while_discarding_stale_records(self):
        events = BytesIO(b"key 5\nkey 5\nkey 10\n")
        with (
            mock.patch.object(bench_input.time, "monotonic", side_effect=[0, 1, 2, 3]),
            self.assertRaisesRegex(TimeoutError, "Missing complete key event"),
        ):
            bench_input.receive(events, "key", not_before_ns=10)
        self.assertEqual(events.read(), b"key 10\n")

    def test_receive_rejects_unexpected_input_even_before_current_sample(self):
        events = BytesIO(b"unexpected-input 5\nkey 10\n")
        with self.assertRaisesRegex(RuntimeError, "Unexpected input"):
            bench_input.receive(events, "key", not_before_ns=10)
        self.assertEqual(events.read(), b"key 10\n")

    def test_receive_rejects_overlong_incomplete_record(self):
        events = mock.Mock()
        events.readline.return_value = b"x" * (bench_input.EVENT_MAX_BYTES + 1)
        with self.assertRaisesRegex(RuntimeError, "Oversized"):
            bench_input.receive(events, "key")
        events.readline.assert_called_once_with(bench_input.EVENT_MAX_BYTES + 1)


@unittest.skipUnless(os.name == "posix", "requires POSIX terminal I/O")
class PosixFloodTests(unittest.TestCase):
    def test_flood_rejects_unrelated_keys_and_escape_sequences(self):
        import tty

        for unrelated in (b"x", b"\x1b"):
            with (
                self.subTest(unrelated=unrelated),
                tempfile.TemporaryDirectory() as home,
                mock.patch.object(tty, "setcbreak"),
                mock.patch.object(signal, "signal"),
                mock.patch.object(os, "fork", return_value=123),
                mock.patch.object(
                    os, "read", side_effect=[b"a", unrelated, b"a", b"q"]
                ) as read,
                mock.patch.object(os, "kill") as kill,
                mock.patch.object(os, "waitpid") as wait,
            ):
                path = Path(home) / "events"
                bench_input.flood(str(path), visual=False)
                with path.open("rb") as events:
                    bench_input.receive(events, "key")
                    with self.assertRaisesRegex(RuntimeError, "Unexpected input"):
                        bench_input.receive(events, "key")
                    self.assertEqual(events.read(), b"")
                self.assertEqual(read.call_count, 2)
                kill.assert_called_once_with(123, signal.SIGTERM)
                wait.assert_called_once_with(123, 0)

    def test_partial_writes_keep_order_and_retry_after_readiness_timeout(self):
        writes = []
        replies = iter([2, BlockingIOError(), 0, 3, 1, BrokenPipeError()])

        def write(fd, data):
            writes.append((fd, bytes(data)))
            reply = next(replies)
            if isinstance(reply, OSError):
                raise reply
            return reply

        with (
            tempfile.TemporaryDirectory() as home,
            mock.patch.object(os, "ttyname", return_value="/dev/tty") as ttyname,
            mock.patch.object(os, "open", return_value=17) as open_tty,
            mock.patch.object(os, "close") as close_tty,
            mock.patch.object(os, "write", side_effect=write),
            mock.patch.object(os, "pwrite", wraps=os.pwrite) as progress,
            mock.patch.object(select, "select", return_value=([], [], [])) as wait,
            self.assertRaises(BrokenPipeError),
        ):
            bench_input.write_posix_flood(str(Path(home) / "events"), b"01234")
        ttyname.assert_called_once_with(1)
        open_tty.assert_called_once_with(
            "/dev/tty", os.O_WRONLY | os.O_NONBLOCK | os.O_NOCTTY
        )
        close_tty.assert_called_once_with(17)
        self.assertEqual(
            writes,
            [
                (17, data)
                for data in [b"01234", b"234", b"234", b"234", b"01234", b"1234"]
            ],
        )
        self.assertEqual(
            [
                int.from_bytes(call.args[1], "little")
                for call in progress.call_args_list
            ],
            [2, 5, 6],
        )
        self.assertEqual(
            wait.call_args_list,
            [mock.call([], [17], [], bench_input.FLOOD_POLL_SECONDS)] * 2,
        )

    def test_flood_keeps_writing_after_repeated_terminal_interrupts(self):
        import pty
        import termios

        with tempfile.TemporaryDirectory() as home:
            events_path = Path(home) / "events"
            progress = Path(home) / "events.bytes"
            pid, master = pty.fork()
            if pid == 0:
                try:
                    os.execv(
                        sys.executable,
                        [
                            sys.executable,
                            bench_input.__file__,
                            "--visual-flood",
                            str(events_path),
                        ],
                    )
                finally:
                    os._exit(127)

            def drain_to(target):
                deadline = time.monotonic() + 3
                while bench_input.flood_progress(progress) < target:
                    remaining = deadline - time.monotonic()
                    self.assertGreater(remaining, 0, "PTY writer did not make progress")
                    if select.select([master], [], [], min(remaining, 0.01))[0]:
                        os.read(master, 65536)

            try:
                drain_to(bench_input.FLOOD_WARMUP_BYTES)
                flags = termios.tcgetattr(master)[3]
                self.assertTrue(flags & termios.ISIG)
                self.assertFalse(flags & termios.NOFLSH)
                with events_path.open("rb") as events:
                    for _ in range(12):
                        # Let the writer fill the PTY before Ctrl-C flushes it.
                        time.sleep(0.02)
                        before = bench_input.flood_progress(progress)
                        os.write(master, b"\x03")
                        bench_input.receive(events, "interrupt")
                        drain_to(before + bench_input.FLOOD_WARMUP_BYTES)
                os.write(master, b"q")
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    reaped, status = os.waitpid(pid, os.WNOHANG)
                    if reaped:
                        pid = None
                        self.assertEqual(os.waitstatus_to_exitcode(status), 0)
                        break
                    time.sleep(0.01)
                self.assertIsNone(pid, "flood did not exit after q")
            finally:
                os.close(master)
                if pid is not None:
                    try:
                        os.killpg(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    os.waitpid(pid, 0)


class NativeInputTests(unittest.TestCase):
    def test_windows_flood_rejects_unrelated_keys_and_extended_key_prefixes(self):
        for unrelated in ("x", "\x00", "\xe0"):
            console = mock.Mock()
            console.getwch.side_effect = ["a", unrelated, "a", "q"]
            with (
                self.subTest(unrelated=unrelated),
                tempfile.TemporaryDirectory() as home,
                mock.patch.dict(sys.modules, msvcrt=console),
                mock.patch.object(bench_native.threading, "Thread"),
            ):
                path = Path(home) / "events"
                bench_native.windows_flood(str(path))
                with path.open("rb") as events:
                    bench_input.receive(events, "key")
                    with self.assertRaisesRegex(RuntimeError, "Unexpected input"):
                        bench_input.receive(events, "key")
                    self.assertEqual(events.read(), b"")
                self.assertEqual(console.getwch.call_count, 2)

    def test_windows_flood_writes_a_record_the_reader_can_parse(self):
        def windows_open(path, mode, **kwargs):
            if "b" not in mode:
                kwargs["newline"] = "\r\n"
            return open(path, mode, **kwargs)

        with tempfile.TemporaryDirectory() as home:
            path = Path(home) / "events"

            def get_key():
                yield "a"
                # Check that a reader can see the record before flood exits.
                with path.open("rb") as events:
                    self.assertEqual(bench_input.receive(events, "key"), 498958)
                yield "q"

            keys = get_key()
            console = SimpleNamespace(getwch=lambda: next(keys))
            with (
                mock.patch.dict(sys.modules, msvcrt=console),
                mock.patch.object(bench_native, "open", windows_open, create=True),
                mock.patch.object(bench_native.threading, "Thread"),
                mock.patch.object(
                    bench_native.time, "perf_counter_ns", return_value=498958
                ),
            ):
                bench_native.windows_flood(str(path))
            self.assertEqual(path.read_bytes(), b"key 498958\n")

    def test_mac_keys_only_target_the_live_benchmark(self):
        quartz = mock.Mock(kCGEventFlagMaskControl=1)
        quartz.CGEventCreateKeyboardEvent.side_effect = ["down", "up"]
        proc = mock.Mock(pid=123)
        proc.poll.side_effect = [None, 0]
        with (
            mock.patch.object(sys, "platform", "darwin"),
            mock.patch.dict(sys.modules, Quartz=quartz),
        ):
            submit = bench_native.sender(proc)
            submit("c", control=True)
            with self.assertRaises(RuntimeError):
                submit("q")
        self.assertEqual(
            quartz.CGEventPostToPid.call_args_list,
            [mock.call(123, "down"), mock.call(123, "up")],
        )
        self.assertEqual(
            quartz.CGEventSetFlags.call_args_list,
            [mock.call("down", 1), mock.call("up", 1)],
        )


class BenchmarkIsolationTests(unittest.TestCase):
    @unittest.skipIf(sys.platform == "win32", "requires XDG state directory")
    def test_launch_keeps_logs_out_of_inherited_state_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "home"
            home.mkdir()
            inherited_state = Path(directory) / "inherited-state"
            inherited_state.mkdir()
            write_log = """
import os
from pathlib import Path

assert "TERM41_PROFILE_DIR" not in os.environ
state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
log = state / "term41/logs/benchmark.log"
log.parent.mkdir(parents=True)
log.write_text("benchmark", encoding="ascii")
"""
            with (
                mock.patch.dict(
                    os.environ,
                    XDG_STATE_HOME=str(inherited_state),
                    TERM41_PROFILE_DIR=str(inherited_state),
                ),
                bench_input.launch(sys.executable, home, "-c", write_log) as proc,
            ):
                output = proc.communicate(timeout=5)[0]
                self.assertEqual(proc.returncode, 0, output)

            self.assertEqual(list(inherited_state.iterdir()), [])
            log = home / ".local/state/term41/logs/benchmark.log"
            self.assertEqual(log.read_text(encoding="ascii"), "benchmark")

    def test_windows_launch_replaces_the_inherited_profile(self):
        run_benchmark = """
import os
from pathlib import Path

profile = Path(os.environ["TERM41_PROFILE_DIR"])
(profile / "data/startup_background_.png").unlink()
(profile / "logs/benchmark.log").write_text("benchmark", encoding="ascii")
"""
        with tempfile.TemporaryDirectory() as directory:
            inherited = Path(directory) / "inherited"
            home = Path(directory) / "benchmark"
            for profile in (inherited, home):
                (profile / "data").mkdir(parents=True)
                (profile / "logs").mkdir()
                (profile / "data/startup_background_.png").write_bytes(b"wallpaper")
            with (
                mock.patch.object(sys, "platform", "win32"),
                mock.patch.dict(os.environ, TERM41_PROFILE_DIR=str(inherited)),
                mock.patch.object(
                    bench_input.subprocess,
                    "check_output",
                    return_value=b"TERM41_PROFILE_DIR",
                ) as probe,
                bench_input.launch(sys.executable, home, "-c", run_benchmark) as proc,
            ):
                output = proc.communicate(timeout=5)[0]
                self.assertEqual(proc.returncode, 0, output)

            self.assertEqual(probe.call_args.args, ([sys.executable, "--help"],))
            self.assertEqual(
                probe.call_args.kwargs["env"]["TERM41_PROFILE_DIR"], str(home.resolve())
            )
            self.assertFalse((home / "data/startup_background_.png").exists())
            self.assertEqual(
                (home / "logs/benchmark.log").read_text(encoding="ascii"), "benchmark"
            )
            self.assertEqual(
                (inherited / "data/startup_background_.png").read_bytes(), b"wallpaper"
            )
            self.assertEqual(list((inherited / "logs").iterdir()), [])

    def test_windows_rejects_unisolated_binaries_before_launch(self):
        with (
            tempfile.TemporaryDirectory() as home,
            mock.patch.object(sys, "platform", "win32"),
            mock.patch.object(
                bench_input.subprocess, "check_output", return_value=b"--help"
            ),
            mock.patch.object(bench_input.subprocess, "Popen") as popen,
            self.assertRaisesRegex(RuntimeError, "requires TERM41_PROFILE_DIR support"),
            bench_input.launch("old-term41.exe", home, "cmd.exe"),
        ):
            self.fail("launched an old build under the real Windows profile")
        popen.assert_not_called()


@unittest.skipUnless(bench_input.X11, "requires X11 mocks and POSIX signals")
class BenchmarkShutdownTests(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.home = home.name
        self.binary = Path(self.home) / "ignore-term"
        self.binary.write_text(
            "#!/bin/sh\ntrap '' TERM\nprintf 'TTFP: 17 ms\\n'\nexec sleep 20\n",
            encoding="ascii",
        )
        self.binary.chmod(0o700)
        launch = bench_input.launch

        @contextmanager
        def record_process(*args, **kwargs):
            with launch(*args, **kwargs) as proc:
                self.proc = proc
                yield proc

        patch = mock.patch.object(bench_input, "launch", record_process)
        patch.start()
        self.addCleanup(patch.stop)

    def test_first_paint_keeps_log_after_killing_child(self):
        self.assertEqual(bench_input.first_paint(self.binary, self.home), 17)
        self.assertEqual(self.proc.returncode, -signal.SIGKILL)
        self.assertTrue(self.proc.stdout.closed)

    def test_measure_reaps_child_after_readiness_timeout(self):
        args = SimpleNamespace(binary=self.binary, visual=False)
        with (
            mock.patch.object(bench_input.display, "Display") as display,
            mock.patch.object(bench_input, "wait_for_window"),
            mock.patch.object(
                bench_input, "wait_for_flood", side_effect=TimeoutError("ready")
            ),
            self.assertRaisesRegex(TimeoutError, "ready"),
        ):
            bench_input.measure(args, self.home)

        self.assertEqual(self.proc.returncode, -signal.SIGKILL)
        display.return_value.close.assert_called_once_with()
