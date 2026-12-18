"""Test benchmark shutdown without a terminal or X11 server."""

import signal
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from scripts import bench_input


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
