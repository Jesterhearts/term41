"""Query term41 for the union of Ghostty and compiled terminfo inventories."""

import argparse
import json
import re
import subprocess
from pathlib import Path


def inventory(database, entry):
    source = subprocess.check_output(
        ["infocmp", "-A", database, "-1", "-x", entry], text=True
    )
    names = set(re.findall(r"^\t([^\s=#,@]+)(?=[=#,])", source, re.MULTILINE))
    if not names:
        raise ValueError(f"Empty terminfo inventory for {entry}")
    return names


def query(names):
    cases = []
    for name in names:
        code = name.encode("ascii").hex()
        for split in (False, True):
            cases.append(
                {
                    "group": "cap",
                    "name": name,
                    "rows": 6,
                    "cols": 12,
                    "grid": False,
                    "split": split,
                    "steps": [f"\x1bP+q{code}\x1b\\"],
                }
            )
    output = subprocess.run(
        ["cargo", "run", "--locked", "--quiet", "--example", "vt_probe"],
        input="".join(json.dumps(case) + "\n" for case in cases),
        text=True,
        capture_output=False,
        stdout=subprocess.PIPE,
        check=True,
    )
    replies = [bytes(json.loads(line)["reply"]) for line in output.stdout.splitlines()]
    values = {}
    for name, whole, split in zip(names, replies[::2], replies[1::2], strict=True):
        if whole != split:
            raise ValueError(f"{name}: different replies for split input")
        if whole == b"\x1bP0+r\x1b\\":
            continue
        prefix = b"\x1bP1+r" + name.encode().hex().encode()
        if not whole.startswith(prefix) or not whole.endswith(b"\x1b\\"):
            raise ValueError(f"{name}: malformed reply {whole!r}")
        value = whole[len(prefix) : -2]
        if value and not value.startswith(b"="):
            raise ValueError(f"{name}: malformed value {value!r}")
        values[name] = bytes.fromhex(value[1:].decode())
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("transcript", type=Path)
    parser.add_argument("database", type=Path)
    args = parser.parse_args()
    groups = {
        "Ghostty": {
            r["probe"]["name"]
            for r in json.loads(args.transcript.read_bytes())
            if r["probe"]["group"] == "cap"
            and r["reference"].get("value") not in (False, None)
        }
    }
    for entry in ("xterm-kitty", "xterm-256color"):
        groups[entry] = inventory(args.database, entry)
    names = set.union(*groups.values())
    values = query(sorted(names))
    for label, group in [*groups.items(), ("Union", names)]:
        missing = sorted(group - values.keys())
        print(
            f"{label}: {len(group) - len(missing)}/{len(group)}; missing: {' '.join(missing)}"
        )
    for key, expected in {
        "Cs": b"\x1b]12;%p1%s\x07",
        "Cr": b"\x1b]112\x07",
        "Ms": b"\x1b]52;%p1%s;%p2%s\x07",
    }.items():
        if values.get(key) != expected:
            raise ValueError(f"{key}: unexpected program {values.get(key)!r}")
    for key, response in [("rv", b"\x1b[>41;0;0c"), ("xr", b"\x1bP>|term41\x1b\\")]:
        if not re.fullmatch(values[key], response):
            raise ValueError(f"{key}: cannot match {response!r}")


if __name__ == "__main__":
    main()
