"""Measure first paint and key delivery under continuous PTY output.

Run after cargo build --release, with no builds or tests running:
    uv run --with python-xlib scripts/bench_input.py target/release/term41

Uses events addressed only to the benchmark PID. Latency includes event
dispatch, the terminal and the foreground process. It excludes physical
keyboard and display latency. Windows measures ordinary keys only.
On Windows, use a term41 build that supports TERM41_PROFILE_DIR.
On X11 use --visual for a separate five-second snapshot and window pixel check.
The trace measures live frames from ordinary output without synchronized updates.
Latency trials reject gaps of 250 ms or longer between PTY progress observations.
Delayed sampling can make the observed gap longer than the actual writer stall.
"""

import argparse
import os
import re
import select
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager, nullcontext
from pathlib import Path

X11 = sys.platform.startswith("linux")
FLOOD_WARMUP_BYTES = 256 * 1024
FLOOD_POLL_SECONDS = 0.01
FLOOD_STALL_SECONDS = 0.25
EVENT_MAX_BYTES = 64
if __package__:
    from . import bench_native
else:
    import bench_native

if X11:
    from Xlib import X, display, error, protocol


def write_posix_flood(path, block):
    # Reopen the slave so O_NONBLOCK applies only to the writer. The inherited
    # stdin and stdout can share a description and must keep their flags.
    output = os.open(os.ttyname(1), os.O_WRONLY | os.O_NONBLOCK | os.O_NOCTTY)
    try:
        with open(path + ".bytes", "wb", buffering=0) as progress:
            data = memoryview(block)
            total = 0
            while True:
                try:
                    written = os.write(output, data[total % len(data) :])
                except BlockingIOError:
                    written = 0
                if written:
                    total += written
                    os.pwrite(progress.fileno(), total.to_bytes(8, "little"), 0)
                else:
                    # Retry even if SIGINT flushing left no writable wakeup.
                    select.select([], [output], [], FLOOD_POLL_SECONDS)
    finally:
        os.close(output)


def flood(path, visual):
    if sys.platform == "win32":
        return bench_native.windows_flood(path)
    import tty

    # Keep the TTY's normal SIGINT processing and queue flushing.
    tty.setcbreak(0)
    with open(path, "wb", buffering=0) as events:

        def report(kind):
            bench_native.write_event(events, kind)

        signal.signal(signal.SIGINT, lambda *_: report("interrupt"))
        writer = os.fork()
        if not writer:
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            block = (b"0123456789abcdef" * 7 + b"\n") * 512
            if visual:
                block = b"".join(
                    (f"{line:04d} " + "0123456789abcdef" * 6 + "\n").encode()
                    for line in range(512)
                )
            return write_posix_flood(path, block)
        try:
            benchmark_key = bench_native.BENCHMARK_KEY.encode("ascii")
            stop_key = bench_native.STOP_KEY.encode("ascii")
            while (key := os.read(0, 1)) and key != stop_key:
                if key != benchmark_key:
                    report(bench_native.UNEXPECTED_INPUT)
                    break
                report("key")
        finally:
            os.kill(writer, signal.SIGTERM)
            os.waitpid(writer, 0)


@contextmanager
def launch(binary, home, *args, output=subprocess.PIPE, log="info"):
    home = str(Path(home).resolve())
    env = dict(os.environ, RUST_LOG=log, HOME=home, XDG_RUNTIME_DIR=home)
    for name in (
        "TERM41_PROFILE_DIR",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ):
        env.pop(name, None)
    env.setdefault("XAUTHORITY", str(Path.home() / ".Xauthority"))
    if sys.platform == "win32":
        env.update(USERPROFILE=home, TERM41_PROFILE_DIR=home)
        # Older builds ignore the override. Check before they can touch the
        # Known Folders for the actual Windows profile.
        help_output = subprocess.check_output(
            [binary, "--help"], env=env, stderr=subprocess.STDOUT, timeout=5
        )
        if b"TERM41_PROFILE_DIR" not in help_output:
            raise RuntimeError("Windows benchmark requires TERM41_PROFILE_DIR support")
    proc = subprocess.Popen(
        [binary, *args], env=env, stderr=subprocess.STDOUT, stdout=output
    )
    # Popen's context manager waits without a timeout, even on error.
    try:
        yield proc
    finally:
        try:
            if proc.poll() is None:
                kill_and_reap(proc)
        finally:
            if proc.stdout is not None:
                proc.stdout.close()


def kill_and_reap(proc):
    proc.kill()
    proc.wait(timeout=2)


def wait_for_process(proc, timeout):
    if proc.stdout is not None:
        return proc.communicate(timeout=timeout)[0]
    proc.wait(timeout=timeout)


def finish_process(proc, exit_timeout, terminate_timeout):
    try:
        return wait_for_process(proc, exit_timeout)
    except subprocess.TimeoutExpired:
        proc.terminate()

    try:
        return wait_for_process(proc, terminate_timeout)
    except subprocess.TimeoutExpired:
        kill_and_reap(proc)
        # A descendant may still hold the log pipe open after the child dies.
        if proc.stdout is not None:
            return wait_for_process(proc, 2)


def first_paint(binary, home):
    command = ["/bin/sh", "-c", "echo ready; sleep 0.15"]
    if sys.platform == "win32":
        command = [sys.executable, "-c", "import time; print('ready'); time.sleep(.15)"]
    with launch(binary, home, *command) as proc:
        log = finish_process(proc, exit_timeout=1, terminate_timeout=5)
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
        try:
            owner = window.get_full_property(atom, X.AnyPropertyType)
            if (
                owner
                and owner.value[0] == pid
                and window.get_attributes().map_state == X.IsViewable
            ):
                return window
        except error.BadWindow:
            # A client can close between listing windows and checking ownership.
            continue


def wait_for_window(server, proc):
    deadline = time.monotonic() + 5
    while (window := find_window(server, proc.pid)) is None:
        if proc.poll() is not None:
            raise RuntimeError("Benchmark process exited before opening its X11 window")
        if time.monotonic() >= deadline:
            raise TimeoutError(f"No visible X11 window for PID {proc.pid}")
        time.sleep(0.01)
    return window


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


def receive(events, expected, not_before_ns=0):
    deadline = time.monotonic() + 3
    line = bytearray()
    while time.monotonic() < deadline:
        line.extend(events.readline(EVENT_MAX_BYTES + 1 - len(line)))
        if len(line) > EVENT_MAX_BYTES:
            raise RuntimeError(f"Oversized {expected} event record")
        if not line.endswith(b"\n"):
            time.sleep(0.0003)
            continue
        kind, separator, timestamp = line.rstrip(b"\n").partition(b" ")
        if not separator or not timestamp.isdigit():
            raise RuntimeError(f"Invalid {expected} event record: {bytes(line)!r}")
        if kind == bench_native.UNEXPECTED_INPUT.encode("ascii"):
            raise RuntimeError("Unexpected input during benchmark")
        recorded_ns = int(timestamp)
        # A previous submission can leave duplicate records queued.
        if recorded_ns < not_before_ns:
            line.clear()
            continue
        if kind != expected.encode("ascii"):
            raise RuntimeError(f"Expected {expected}, received {bytes(kind)!r}")
        return recorded_ns
    raise TimeoutError(f"Missing complete {expected} event")


def flood_progress(path):
    try:
        count = path.read_bytes()
    except FileNotFoundError:
        return 0
    return int.from_bytes(count, "little") if len(count) == 8 else 0


def wait_for_flood(proc, progress, timeout=5):
    deadline = time.monotonic() + timeout
    previous = 0
    while proc.poll() is None:
        written = flood_progress(progress)
        # Require multiple observations and enough data to fill the PTY.
        if previous > 0 and written > previous and written >= FLOOD_WARMUP_BYTES:
            return
        previous = max(previous, written)
        if time.monotonic() >= deadline:
            raise TimeoutError("PTY output did not reach sustained progress")
        time.sleep(0.01)
    raise RuntimeError("Benchmark process exited before the PTY flood was ready")


class FloodProgress:
    def __init__(self, count, now):
        self.initial = self.count = count
        self.began = self.last_progress = self.now = now
        self.longest_gap = 0.0

    def observe(self, count, now):
        self.now = now
        # Include the full interval up to recovery. The writer could have
        # resumed at any point since the previous check.
        self.longest_gap = max(self.longest_gap, now - self.last_progress)
        if count > self.count:
            self.count = count
            self.last_progress = now

    def rate(self):
        return (self.count - self.initial) / (self.now - self.began) / 1024**2


@contextmanager
def monitor_flood(path):
    progress = FloodProgress(flood_progress(path), time.monotonic())
    done = threading.Event()

    def observe():
        while not done.wait(FLOOD_POLL_SECONDS):
            progress.observe(flood_progress(path), time.monotonic())

    # Observe even while an input event is outstanding, without adding a
    # progress-file read to the timed path.
    with ThreadPoolExecutor(max_workers=1) as pool:
        task = pool.submit(observe)
        try:
            yield progress
        finally:
            done.set()
            task.result()
            progress.observe(flood_progress(path), time.monotonic())


def measure_input_trial(args, events, progress, submit, kind, symbol):
    values = []
    failure = None
    with monitor_flood(progress) as output:
        try:
            for _ in range(args.samples):
                time.sleep(0.037)
                start = time.perf_counter_ns()
                submit(symbol, kind == "interrupt")
                recorded = receive(events, kind, not_before_ns=start)
                values.append((recorded - start) / 1e6)
        except (OSError, RuntimeError) as error:
            failure = error

    written = output.count - output.initial
    stalled = output.longest_gap >= FLOOD_STALL_SECONDS
    status = f"PTY writes {output.rate():.1f} MiB/s; "
    status += (
        f"longest gap in observed writer progress {output.longest_gap * 1000:.1f} ms"
    )
    if values:
        p95 = sorted(values)[(95 * len(values) - 1) // 100]
        late = sum(v >= 1000 / args.hz for v in values)
        print(
            f"{kind} ms: median {statistics.median(values):.3f}, "
            f"p95 {p95:.3f}, max {max(values):.3f}; "
            f"{late}/{len(values)} at least one frame at {args.hz} Hz; {status}",
            flush=True,
        )
    if stalled or not written or failure:
        print(
            f"Invalid {kind} trial: {status}; "
            f"latency samples ms ({len(values)}/{args.samples}): "
            + ", ".join(f"{value:.3f}" for value in values),
            flush=True,
        )
        if failure:
            raise failure
        raise RuntimeError(
            f"PTY writer progress was insufficient during the {kind} trial; "
            "delayed sampling can overstate a stall"
        )


def presented_frames(raw):
    plain = re.sub(rb"\x1b\[[\d;]*m", b"", raw)
    return [
        (int(generation), int(age))
        for generation, age in re.findall(
            rb"snapshot presented generation=(\d+) age_us=(\d+)", plain
        )
    ]


def fresh_presentations(before, during):
    # A generation already presented before sampling can be presented again
    # during sampling. Its first-presentation age is outside the measurement.
    baseline = max(
        (generation for generation, _ in presented_frames(before)), default=-1
    )
    first = {}
    count = 0
    for generation, age in presented_frames(during):
        if generation > baseline:
            first.setdefault(generation, age / 1000)
            count += 1
    return first, count


def measure_freshness(window, progress, log):
    # Sample only the benchmark window. Keep the numbered rows in view and
    # avoid counting the title bar or a blinking cursor on the last row.
    geometry = window.get_geometry()
    width = min(420, geometry.width)
    height = min(160, geometry.height // 3)
    if width < 100 or height < 40:
        raise RuntimeError("Benchmark window is too small to sample")
    initial = flood_progress(progress)
    offset = log.tell()
    start = time.monotonic()
    previous = None
    last_change = start
    longest_gap = 0
    samples = changes = 0
    while time.monotonic() - start < 5:
        pixels = window.get_image(
            0, geometry.height // 3, width, height, X.ZPixmap, 0xFFFFFFFF
        ).data
        if previous is not None and previous != pixels:
            now = time.monotonic()
            longest_gap = max(longest_gap, now - last_change)
            last_change = now
            changes += 1
        previous = pixels
        samples += 1
        time.sleep(0.018)
    end = time.monotonic()
    end_offset = log.tell()
    elapsed = end - start
    longest_gap = max(longest_gap, end - last_change)
    written = flood_progress(progress) - initial
    if written <= 0:
        raise RuntimeError("PTY output stopped during measurement")
    # pread leaves the shared file position alone while term41 logs more frames.
    before = os.pread(log.fileno(), offset, 0)
    during = os.pread(log.fileno(), end_offset - offset, offset)
    first, presentations = fresh_presentations(before, during)
    print(
        f"Visual: {changes}/{samples - 1} pixel samples changed; "
        f"longest sampled gap {longest_gap * 1000:.1f} ms; "
        f"{len(first)} fresh generations in {presentations} live presentations; "
        f"PTY writes {written / elapsed / 1024**2:.1f} MiB/s",
        flush=True,
    )
    if changes == 0 or len(first) < 2:
        raise RuntimeError("No visible progress or missing term41_freshness trace")
    ages = sorted(first.values())
    print(
        f"Publication to first presentation ms: median {statistics.median(ages):.3f}, "
        f"p95 {ages[(95 * len(ages) - 1) // 100]:.3f}, max {ages[-1]:.3f}"
    )


def measure(args, home):
    with (
        closing(display.Display()) if X11 else nullcontext() as server,
        open(Path(home) / "events", "w+b") as events,
        tempfile.TemporaryFile(dir=home) as log,
        launch(
            args.binary,
            home,
            sys.executable,
            os.path.abspath(__file__),
            "--visual-flood" if args.visual else "--flood",
            events.name,
            output=log,
            log="term41_freshness=trace" if args.visual else "info",
        ) as proc,
    ):
        try:
            if X11:
                window = wait_for_window(server, proc)

                def submit(symbol, control=False):
                    send(server, window, symbol, control)
            else:
                submit = bench_native.sender(proc)
            progress = Path(events.name + ".bytes")
            wait_for_flood(proc, progress)
            if args.visual:
                measure_freshness(window, progress, log)
                submit(bench_native.STOP_KEY)
                return
            trials = [("key", bench_native.BENCHMARK_KEY)]
            if sys.platform != "win32":
                trials.append(("interrupt", "c"))
            for kind, symbol in trials:
                measure_input_trial(args, events, progress, submit, kind, symbol)
            submit(bench_native.STOP_KEY)
        finally:
            finish_process(proc, exit_timeout=2, terminate_timeout=2)


if __name__ == "__main__":
    if sys.argv[1:2] in (["--flood"], ["--visual-flood"]):
        flood(sys.argv[2], sys.argv[1] == "--visual-flood")
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("binary")
        parser.add_argument(
            "--visual",
            action="store_true",
            help="measure snapshot age and visible progress separately",
        )
        parser.add_argument("--samples", type=int, default=100)
        parser.add_argument("--hz", type=float, default=60)
        args = parser.parse_args()
        if args.visual and not X11:
            parser.error("--visual requires X11")
        if args.samples < 1 or args.hz <= 0:
            parser.error("samples and hz must be positive")
        with tempfile.TemporaryDirectory() as home:
            if not args.visual:
                print(
                    "First paint ms:",
                    [first_paint(args.binary, home) for _ in range(10)],
                    flush=True,
                )
            measure(args, home)
