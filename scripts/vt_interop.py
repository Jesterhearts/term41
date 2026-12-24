"""Check a trusted vt_diff transcript against xterm conventions and ncurses."""

import argparse
import curses
import json
import re
from pathlib import Path

PIXEL_EVENTS = {
    9: {"PRESS"},
    1000: {"PRESS", "RELEASE"},
    # vt_cases.mjs supplies a drag with the left button held in both modes.
    1002: {"PRESS", "MOTION", "RELEASE"},
    1003: {"PRESS", "MOTION", "RELEASE"},
}


def check(label, actual, expected):
    if actual != expected:
        raise ValueError(f"{label}: got {actual!r}, expected {expected!r}")


def check_pixels(records):
    count = 0
    for record in records:
        probe = record["probe"]
        if probe["group"] != "mouse":
            continue
        enabled = {
            int(mode)
            for step in probe["steps"]
            if isinstance(step, str)
            for modes in re.findall(r"\x1b\[\?([0-9;]+)h", step)
            for mode in modes.split(";")
        }
        if 1016 not in enabled:
            continue
        name = probe["name"]
        tracking = enabled & PIXEL_EVENTS.keys()
        if len(tracking) != 1:
            raise ValueError(
                f"{name}: expected one mouse tracking mode, got {tracking}"
            )
        mode = tracking.pop()
        required = PIXEL_EVENTS[mode]
        steps = [
            step
            for step in probe["steps"]
            if isinstance(step, dict) and "mouse" in step
        ]
        for step, event in zip(steps, record["term41"]["events"], strict=True):
            kind = step["mouse"]
            if kind not in required:
                if event:
                    raise ValueError(f"{name}: unexpected {kind.lower()}")
                continue
            if not event:
                raise ValueError(f"{name}: missing {kind.lower()}")
            label = f"{name} {kind.lower()}"
            report = re.fullmatch(rb"\x1b\[<(\d+);(\d+;\d+)([Mm])", bytes(event))
            if report is None:
                raise ValueError(f"{label}: invalid SGR pixel report {bytes(event)!r}")
            buttons, coordinates, suffix = report.groups()
            # The probes always use the left button (code 0). X10 omits modifiers.
            mods = step["mods"] if mode != 9 else 0
            shift = 4 if mods & 1 else 0
            control = 16 if mods & 2 else 0
            alt = 8 if mods & 4 else 0
            motion = 32 if kind == "MOTION" else 0
            check(f"{label} button field", int(buttons), shift | control | alt | motion)
            check(f"{label} suffix", suffix, b"m" if kind == "RELEASE" else b"M")
            x, y = step["position"]
            # xterm's EmitMousePosition adds one for both SGR modes.
            check(label, coordinates, f"{x + 1};{y + 1}".encode())
            count += 1
    if not count:
        raise ValueError("missing pixel probes")
    print(f"{count} pixel events use xterm coordinates")


def check_capabilities(records):
    caps = {
        record["probe"]["name"]: record["term41"]["value"]
        for record in records
        if record["probe"]["group"] == "cap"
    }
    curses.setupterm("xterm-256color")

    def expand(name, *args):
        program = caps.get(name)
        if not isinstance(program, str):
            raise TypeError(f"{name}: expected a terminfo program, got {program!r}")
        return curses.tparm(program.encode("latin1"), *args)

    # These capabilities have the same wire format in xterm-256color.
    for name in [
        "csr",
        "cub",
        "cud",
        "cuf",
        "cup",
        "cuu",
        "dch",
        "dl",
        "ech",
        "hpa",
        "ich",
        "il",
        "indn",
        "rin",
        "vpa",
    ]:
        program = curses.tigetstr(name)
        if program is None:
            raise ValueError(f"xterm-256color lacks {name}")
        for args in [(1, 2), (9, 17), (80, 120)]:
            check(name, expand(name, *args), curses.tparm(program, *args))

    # Check extended capabilities and alternate encodings directly. Passing
    # source escapes such as literal backslash-E to tparm would print them.
    for name, args, expected in [
        ("Cmg", (2, 8), b"\x1b[3;9s"),
        ("Smulx", (3,), b"\x1b[4:3m"),
        ("Setulc", (0x1234AB,), b"\x1b[58:2::18:52:171m"),
        ("Ss", (5,), b"\x1b[5 q"),
        ("initc", (7, 1000, 0, 500), b"\x1b]4;7;rgb:FF/00/7F\x07"),
        ("rep", (65, 1), b"A"),
        ("rep", (65, 4), b"A\x1b[3b"),
        ("setrgbf", (1, 2, 3), b"\x1b[38:2:1:2:3m"),
        ("setrgbb", (1, 2, 3), b"\x1b[48:2:1:2:3m"),
        ("sgr", (0, 1, 0, 0, 0, 1, 0, 0, 0), b"\x1b(B\x1b[0;1;4m"),
    ]:
        check(name, expand(name, *args), expected)
    for color in [0, 7, 8, 15, 16, 255]:
        for name, prefix in [("setaf", 38), ("setab", 48)]:
            check(name, expand(name, color), f"\x1b[{prefix};5;{color}m".encode())
    for enabled, suffix in [(0, b"l"), (1, b"h")]:
        check("Sync", expand("Sync", enabled), b"\x1b[?2026" + suffix)
        check("XM", expand("XM", enabled), b"\x1b[?1006;1000" + suffix)

    mouse = next(
        r
        for r in records
        if r["probe"]["group"] == "mouse" and r["probe"]["name"] == "1000/1006/0"
    )
    press, _, release = mouse["term41"]["events"]
    check("xm press", expand("xm", 3, 2, 0, 1), bytes(press))
    check("xm release", expand("xm", 3, 2, 0, 0), bytes(release))
    print("Terminfo cursor, editing, style, color, sync and mouse checks passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("transcript", type=Path)
    records = json.loads(parser.parse_args().transcript.read_bytes())
    check_pixels(records)
    check_capabilities(records)


if __name__ == "__main__":
    main()
