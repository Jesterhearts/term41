"""Measure first paint and X11 key delivery under continuous PTY output.

Run after cargo build --release, with no builds or tests running:
    uv run --with python-xlib scripts/bench_input.py target/release/term41

Uses an isolated home and X11 events addressed only to the benchmark PID.
Latency includes X11 dispatch, the terminal and the foreground process.
It excludes physical keyboard and display latency. Requires Linux and X11.
"""

import argparse
import os
import re
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import tty
from pathlib import Path

from Xlib import X, display, protocol


def flood(path):
    tty.setcbreak(0)
    with open(path, "w", buffering=1) as events:

        def report(kind):
            print(kind, time.monotonic_ns(), file=events)

        signal.signal(signal.SIGINT, lambda *_: report("interrupt"))
        writer = os.fork()
        if not writer:
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            block = (b"0123456789abcdef" * 7 + b"\n") * 512
            total = 0
            with open(path + ".bytes", "wb") as progress:
                while True:
                    total += os.write(1, block)
                    os.pwrite(progress.fileno(), total.to_bytes(8, "little"), 0)
        try:
            report("ready")
            while (key := os.read(0, 1)) and key != b"q":
                report("key")
        finally:
            os.kill(writer, signal.SIGTERM)
            os.waitpid(writer, 0)


def launch(binary, home, *args):
    env = dict(os.environ, RUST_LOG="info", HOME=home, XDG_RUNTIME_DIR=home)
    for name in (
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ):
        env.pop(name, None)
    env.setdefault("XAUTHORITY", str(Path.home() / ".Xauthority"))
    return subprocess.Popen(
        [binary, *args], env=env, stderr=subprocess.STDOUT, stdout=subprocess.PIPE
    )


def first_paint(binary, home):
    with launch(binary, home, "/bin/sh", "-c", "echo ready; sleep 0.15") as proc:
        try:
            log = proc.communicate(timeout=1)[0]
        except subprocess.TimeoutExpired:
            proc.terminate()
            log = proc.communicate(timeout=5)[0]
        match = re.search(rb"TTFP: (\d+) ms", log)
        if not match:
            raise RuntimeError(f"No first paint: {log[-500:]!r}")
        return int(match[1])


def find_window(server, pid):
    root = server.screen().root
    clients = root.get_full_property(
        server.intern_atom("_NET_CLIENT_LIST"), X.AnyPropertyType
    )
    windows = (
        [server.create_resource_object("window", x) for x in clients.value]
        if clients
        else root.query_tree().children
    )
    atom = server.intern_atom("_NET_WM_PID")
    for window in windows:
        owner = window.get_full_property(atom, X.AnyPropertyType)
        if owner and owner.value[0] == pid:
            return window
    raise RuntimeError(f"No X11 window for PID {pid}")


def send(server, window, symbol, control=False):
    def event(key, pressed, state):
        kind = protocol.event.KeyPress if pressed else protocol.event.KeyRelease
        window.send_event(
            kind(
                time=X.CurrentTime,
                root=server.screen().root,
                window=window,
                child=X.NONE,
                root_x=1,
                root_y=1,
                event_x=1,
                event_y=1,
                state=state,
                same_screen=1,
                detail=server.keysym_to_keycode(key),
            ),
            event_mask=X.KeyPressMask if pressed else X.KeyReleaseMask,
        )

    if control:
        event(0xFFE3, True, 0)
    for pressed in (True, False):
        event(ord(symbol), pressed, X.ControlMask if control else 0)
    if control:
        event(0xFFE3, False, X.ControlMask)
    server.flush()


def receive(events, expected):
    deadline = time.monotonic() + 3
    while not (line := events.readline()):
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Missing {expected} event")
        time.sleep(0.0003)
    kind, timestamp = line.split()
    if kind != expected:
        raise RuntimeError(f"Expected {expected}, received {kind}")
    return int(timestamp)


def measure(args, home):
    server = display.Display()
    with (
        tempfile.NamedTemporaryFile("r", dir=home) as events,
        launch(
            args.binary,
            home,
            sys.executable,
            os.path.abspath(__file__),
            "--flood",
            events.name,
        ) as proc,
    ):
        try:
            time.sleep(2.5)
            receive(events, "ready")
            window = find_window(server, proc.pid)
            progress = Path(events.name + ".bytes")
            for kind, symbol in (("key", "a"), ("interrupt", "c")):
                values = []
                initial = int.from_bytes(progress.read_bytes(), "little")
                began = time.monotonic()
                for _ in range(args.samples):
                    time.sleep(0.037)
                    start = time.monotonic_ns()
                    send(server, window, symbol, kind == "interrupt")
                    values.append((receive(events, kind) - start) / 1e6)
                p95 = sorted(values)[(95 * len(values) - 1) // 100]
                late = sum(v >= 1000 / args.hz for v in values)
                written = int.from_bytes(progress.read_bytes(), "little") - initial
                if written <= 0:
                    raise RuntimeError("PTY output stopped during measurement")
                rate = written / (time.monotonic() - began) / 1024**2
                print(
                    f"{kind} ms: median {statistics.median(values):.3f}, p95 {p95:.3f}, max {max(values):.3f}; "
                    f"{late}/{len(values)} at least one frame at {args.hz} Hz; PTY writes {rate:.1f} MiB/s"
                )
            send(server, window, "q")
        finally:
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.terminate()
            server.close()


if __name__ == "__main__":
    if sys.argv[1:2] == ["--flood"]:
        flood(sys.argv[2])
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("binary")
        parser.add_argument("--samples", type=int, default=100)
        parser.add_argument("--hz", type=float, default=60)
        args = parser.parse_args()
        if args.samples < 1 or args.hz <= 0:
            parser.error("samples and hz must be positive")
        with tempfile.TemporaryDirectory() as home:
            print(
                "First paint ms:",
                [first_paint(args.binary, home) for _ in range(10)],
                flush=True,
            )
            measure(args, home)
