"""Input event records and PID-scoped key delivery on macOS and Windows."""

import os
import sys
import threading
import time

BENCHMARK_KEY = "a"
STOP_KEY = "q"
UNEXPECTED_INPUT = "unexpected-input"


def write_event(events, kind):
    # The reader expects an ASCII record with an untranslated LF.
    record = f"{kind} {time.perf_counter_ns()}\n".encode("ascii")
    os.write(events.fileno(), record)


def sender(proc):
    if sys.platform == "darwin":
        import Quartz

        def submit(symbol, control=False):
            if proc.poll() is not None:
                raise RuntimeError("Benchmark process exited")
            key = {"a": 0, "c": 8, "q": 12}[symbol]
            for down in (True, False):
                event = Quartz.CGEventCreateKeyboardEvent(None, key, down)
                Quartz.CGEventSetFlags(
                    event, Quartz.kCGEventFlagMaskControl if control else 0
                )
                Quartz.CGEventPostToPid(proc.pid, event)

        return submit
    if sys.platform != "win32":
        raise RuntimeError("Expected Windows, macOS or Linux with X11")

    import ctypes
    from ctypes import wintypes

    user = ctypes.WinDLL("user32", use_last_error=True)
    callback = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    user.EnumWindows.argtypes = [callback, wintypes.LPARAM]
    user.IsWindowVisible.argtypes = [wintypes.HWND]
    user.GetWindowThreadProcessId.argtypes = [
        wintypes.HWND,
        ctypes.POINTER(wintypes.DWORD),
    ]
    user.PostMessageW.argtypes = [
        wintypes.HWND,
        wintypes.UINT,
        wintypes.WPARAM,
        wintypes.LPARAM,
    ]
    windows = []

    def owned(handle):
        owner = wintypes.DWORD()
        user.GetWindowThreadProcessId(handle, ctypes.byref(owner))
        return owner.value == proc.pid

    @callback
    def visit(handle, _):
        if owned(handle) and user.IsWindowVisible(handle):
            windows.append(handle)
        return True

    deadline = time.monotonic() + 5
    while not windows:
        user.EnumWindows(visit, 0)
        if windows or proc.poll() is not None or time.monotonic() >= deadline:
            break
        time.sleep(0.01)
    if len(windows) != 1:
        raise RuntimeError(f"Expected one visible benchmark window for PID {proc.pid}")
    window = windows[0]

    def submit(symbol, control=False):
        if control:
            raise ValueError("Posted keys cannot set the global Ctrl state")
        code = ord(symbol.upper())
        scan = user.MapVirtualKeyW(code, 0)
        for message, flags in ((0x100, 0), (0x101, 0xC0000000)):
            if proc.poll() is not None or not owned(window):
                raise RuntimeError("Benchmark window closed")
            if not user.PostMessageW(window, message, code, flags | scan << 16 | 1):
                raise ctypes.WinError(ctypes.get_last_error())

    return submit


def windows_flood(path):
    import msvcrt

    stopped = threading.Event()

    def write():
        block = (b"0123456789abcdef" * 7 + b"\n") * 512
        total = 0
        with open(path + ".bytes", "wb", buffering=0) as progress:
            while not stopped.is_set():
                total += os.write(1, block)
                progress.seek(0)
                progress.write(total.to_bytes(8, "little"))

    with open(path, "wb", buffering=0) as events:
        writer = threading.Thread(target=write, daemon=True)
        writer.start()
        try:
            while (key := msvcrt.getwch()) != STOP_KEY:
                # A special key starts with a prefix. Stop before its scan
                # code can be read as the benchmark or stop key.
                if key != BENCHMARK_KEY:
                    write_event(events, UNEXPECTED_INPUT)
                    break
                write_event(events, "key")
        finally:
            stopped.set()
            writer.join(timeout=1)
