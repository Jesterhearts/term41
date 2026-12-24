# Compare term41 with libghostty-vt

Run these commands from the repository root. Use Node 22 or later and the project's Rust toolchain.
The suite uses the real terminal and input encoders. It does not start a shell or a window.

## Replay an existing transcript

```sh
node scripts/vt_diff.mjs --replay new.json baseline.json
```

Use a trusted transcript from this suite. Replay uses the saved Ghostty results and capability
names. It regenerates the cases, runs term41 twice and checks both runs against the saved results.
The output path must be new. A changed case, adapter error, chunking difference or changed baseline
result exits with an error. A difference between engines can be intentional.

## Verify pixel coordinates and terminfo

Run `python3 scripts/vt_interop.py new.json` on a trusted transcript produced by the runner. This
requires Python 3.10 or later with curses and the `xterm-256color` terminfo entry. The script passes
term41's decoded XTGETTCAP programs to ncurses `tparm`. It compares cursor and editing commands with
the installed xterm entry, checks selected extended capabilities against wire bytes, and compares
the `xm` expansion with actual SGR mouse reports. It does not evaluate string arguments or response
patterns.

Mode 1016 uses one-based pixels by default in term41. This follows `EmitMousePosition` in
[xterm](https://github.com/ThomasDickey/xterm-snapshots/blob/master/button.c).
[Kitty](https://github.com/kovidgoyal/kitty/blob/master/kitty/mouse.c) rounds the pixel position
without adding one. The pinned Ghostty adapter also sends zero at the origin. The script checks the
xterm convention, including the first and last pixels in the probes. The desktop setting
`compatibility.sgr_pixel_origin = "zero-based"` selects the other convention. The script also checks
which press, drag and release reports each pixel tracking mode sends.

## Check additional capability names

Compile Kitty's `terminfo/kitty.terminfo` with `tic -x -o DB kitty.terminfo`. Copy iTerm2's
`Resources/terminfo/78/xterm-256color` into `DB/x/xterm-256color`. Run
`python3 scripts/vt_capabilities.py new.json DB`. This combines positive Ghostty probes with both
compiled entries and queries the local terminal twice per name. It checks framing, string programs
and reply patterns. Missing names include unsupported hardware and modes. An entry describes what
applications may request, not what a live peer actually implements.

## Run both engines

The following Linux setup uses Zig 0.17.0 and a C compiler. It builds native libghostty-vt for
graphics because Ghostty disables graphics on freestanding targets. The other cases use the
control-codes.page WASM and host adapter. The runner checks the SHA-256 hashes of those files and
the terminfo source before loading them. Keep the assets for future comparisons. The site URLs can
change.

```sh
assets=$(mktemp -d)
rev=90c60853de95b1131cb560f443e429b22950bf1f
curl -fsSL "https://codeload.github.com/ghostty-org/ghostty/tar.gz/$rev" -o "$assets/source.tar.gz"
tar xzf "$assets/source.tar.gz" -C "$assets"
cp "$assets/ghostty-$rev/src/terminfo/ghostty.zig" "$assets/"
curl -fsSL https://control-codes.page/vt.js -o "$assets/vt.js"
curl -fsSL https://control-codes.page/ghostty-vt.wasm -o "$assets/ghostty-vt.wasm"
(
  cd "$assets/ghostty-$rev" || exit 1
  zig build -Demit-lib-vt -Doptimize=ReleaseFast -Dstrip -p "$assets/vt-native"
)
cc -Wall -Wextra -Werror -I"$assets/vt-native/include" scripts/vt_graphics.c \
  "$assets/vt-native/lib/libghostty-vt.a" -o "$assets/vt_graphics_static"
node scripts/vt_diff.mjs "$assets" baseline.json
node scripts/vt_diff.mjs "$assets" new.json baseline.json
```

Without a baseline, the runner reports differences and checks representative results on both
engines. With a baseline it also checks every recorded field and the hash of the native helper,
which links Ghostty statically. Keep that executable for live comparisons across toolchain upgrades.
The extended host advertises `xterm-ghostty` and registers a program status callback so Ghostty can
answer `TN` and OSC 7501. To list differing probes:

```sh
jq -r '.[] | select(.differences | length > 0) | [.probe.group, .probe.name, (.differences | join(","))] | @tsv' new.json
```

## Reading the results

Each record contains the probe, differing fields, `term41` and `reference`. Each engine starts
fresh. Strings are UTF-8 writes, repeated in a second run one byte at a time. Objects describe
resizes or synthetic input. Modifiers use Shift = 1, Control = 2 and Alt = 4. The mouse sequence
uses the left button and a drag at the same position. Each Ghostty event uses a fresh encoder. There
is no desktop shortcut handling or event coalescing.

To test a different policy, send a probe object directly to `cargo run --example vt_probe` as one
line of JSON. Add a `compatibility` object with `emoji`, `sgr_pixel_origin` or
`kitty_cursor_movement` using the same values as the desktop settings. The replay runner uses the
defaults so results stay comparable across machines. To include OSC observations in a direct
request, add `observations` with any of `title`, `pointer` and `atPrompt`. The runner supplies these
fields from its case definitions; the recorded probe objects keep their existing format.

- `reply` and `events` contain bytes. For XTGETTCAP, compare the decoded `value`: `true` is a flag,
  `false` means a negative reply, `null` means silence and a string preserves the decoded bytes one
  for one. Terminfo expressions are not evaluated.
- `cursor` is zero-based `[column, row]` with pending wrap clamped to the last column. `history`
  runs oldest first. `screen` and `history` retain trailing cells. A space represents a blank, and
  an empty string marks a wide character's second cell. The adapter reads up to 12 scalars per
  cluster and fails on overflow. Colors are RGB or `null` for defaults. `link` records presence
  only. These are cell attributes before rasterization.
- `atPrompt` compares term41's prompt or command phase with Ghostty's cursor-at-prompt flag. The two
  APIs can differ on the same row. `pointer` records the reported shape.
- Graphics probes use image ID 1, a 12 by 6 grid and 6 by 13 pixel cells. They compare the selected
  RGBA frame, placement count, replies and cursor. All test placements fit on screen. They do not
  measure animation timing or compositing.
