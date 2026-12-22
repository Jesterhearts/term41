"""Check a trusted vt_diff transcript against xterm conventions and ncurses."""

import argparse
import curses
import json
import re
from pathlib import Path


def check(label, actual, expected):
    if actual != expected:
        raise ValueError(f"{label}: got {actual!r}, expected {expected!r}")


def check_pixels(records):
    count = 0
    for record in records:
        probe = record["probe"]
        if probe["group"] != "mouse" or not any(
            "1016" in modes.split(";")
            for step in probe["steps"]
            if isinstance(step, str)
            for modes in re.findall(r"\x1b\[\?([0-9;]+)h", step)
        ):
            continue
        steps = [step for step in probe["steps"] if isinstance(step, dict)]
        for step, event in zip(steps, record["term41"]["events"], strict=True):
            if not event:
                if step["mouse"] == "PRESS":
                    raise ValueError(f"{probe['name']}: missing press")
                continue
            x, y = step["position"]
            # xterm's EmitMousePosition adds one for both SGR modes.
            coordinates = bytes(event).split(b";", 1)[1][:-1]
            check(probe["name"], coordinates, f"{x + 1};{y + 1}".encode())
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
