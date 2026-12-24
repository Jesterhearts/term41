"""Test benchmark shutdown without a terminal or X11 server."""

import os
import signal
import sys
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from scripts import bench_input, bench_native


class NativeInputTests(unittest.TestCase):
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
    def test_launch_keeps_logs_out_of_inherited_state_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "home"
            home.mkdir()
            inherited_state = Path(directory) / "inherited-state"
            inherited_state.mkdir()
            write_log = """
import os
from pathlib import Path

state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
log = state / "term41/logs/benchmark.log"
log.parent.mkdir(parents=True)
log.write_text("benchmark", encoding="ascii")
"""
            with (
                mock.patch.dict(os.environ, XDG_STATE_HOME=str(inherited_state)),
                bench_input.launch(sys.executable, home, "-c", write_log) as proc,
            ):
                output = proc.communicate(timeout=5)[0]
                self.assertEqual(proc.returncode, 0, output)

            self.assertEqual(list(inherited_state.iterdir()), [])
            log = home / ".local/state/term41/logs/benchmark.log"
            self.assertEqual(log.read_text(encoding="ascii"), "benchmark")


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
            mock.patch.object(
                bench_input, "receive", side_effect=TimeoutError("ready")
            ),
            self.assertRaisesRegex(TimeoutError, "ready"),
        ):
            bench_input.measure(args, self.home)

        self.assertEqual(self.proc.returncode, -signal.SIGKILL)
        display.return_value.close.assert_called_once_with()
