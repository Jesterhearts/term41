<p align="center">
  <img src="resources/icon.svg" alt="term41 icon" width="160" />
</p>

# term41

<p align="center">
  <video src="https://github.com/user-attachments/assets/13ff206f-2e1a-4c82-b629-9257f3d9cf4d">
  </video>
</p>

A GPU-accelerated terminal emulator written in Rust. It features fast startup times (target \<100ms
TTFP on my machine) and responsive handling (target \<1 frame of delay even under heavy load).

> **Note:** This project uses a decent amount of LLM-assisted coding. VTEs have a huge feature
> surface, and implementing it in a reasonable time frame is only possible thanks to LLM assistance.

## Why?

I've been enjoying coding apps I never had the time for in the past with the assistance of LLMs, and
term41 is the product of one such experiment. I know there are many other terminal emulators and
this one is nothing special, but I've always wanted to write my own, with the features I prefer.

## Do **You** Use This?

Yes, it is my primary shell. I use it for quite a large portion of the day every day.

## Possible Objections

1. You use AI.
   - Fair enough.
1. It doesn't support `$feature` from the VT feature set.
   - I probably haven't implemented it yet, or it has security concerns and I'm leery of
     implementing it.
1. It lies about being iTerm, and breaks my app because you don't support `$extension`.
   - I'd like to add `$extension` so your app isn't broken. Please file a bug :)
   - I lie about being iTerm because testing for e.g. iTerm's image support feature in terminals is
     hardcoded by terminal host name sometimes, and it seemed like the most reasonable choice to lie
     about so they use the iTerm image API.

## Overview

The desktop app in this checkout supports:

- GPU and software rendering, Unicode shaping, fallback fonts, and color emoji
- Tabs that you can move between windows in the same process, scrollback search, bookmarks,
  hyperlinks, and output recording
- Shell integration with prompt navigation, command status, and completion notifications
- An optional command editor with history, completions, and Vim bindings
- Sixel, Kitty graphics, and iTerm2 inline images, plus image and video wallpapers
- DEC/VT screen controls, status lines, downloadable fonts, and opt-in macros and user-defined keys
- A command palette, live configuration reloads, and Lua scripts for titles and status lines

See the [changelog](CHANGELOG.md) for features in each release. The separate [browser demo](web41/)
runs local examples and supports mouse selection and copying.

<details>
<summary><strong>Protocol and Spec Compatibility</strong></summary>

### DEC / VT Compatibility

| Area                                       | Status    | Notes                                                                                                                   |
| ------------------------------------------ | --------- | ----------------------------------------------------------------------------------------------------------------------- |
| VT100/VT220-style screen control           | Supported | Primary/alternate screen, cursor movement, erase/edit operations, scroll regions, tab stops, SGR, DA/DSR-style reports. |
| VT420 conformance and 7-bit/8-bit controls | Supported | `DECSCL`, `S7C1T`, `S8C1T`, and VT100/VT200/VT400 switching behavior.                                                   |
| DEC status lines                           | Supported | Host-writable status-line routing with visually distinct terminal rendering.                                            |
| DEC character-set engine                   | Supported | NRC sets, DEC Technical, DEC Supplemental, 94/96 designation, GL/GR invocation, UTF-8 and raw 8-bit modes.              |
| DRCS downloadable soft fonts               | Supported | `DECDLD` with bounded storage and render-path support.                                                                  |
| VT420 pages and tab stops                  | Supported | Page navigation, page reports, and tab-stop reports.                                                                    |
| Host resize requests                       | Opt-in    | `DECSNLS`, `DECSLPP`, `DECSCPP`, and `CSI 8 ; rows ; columns t` require `security.features.host_resize`.                |
| VT420 rectangular-area controls            | Supported | `DECERA`, `DECFRA`, `DECCRA`, `DECSERA`, `DECSACE`, `DECCARA`, and `DECRARA`.                                           |
| VT420 reset, test, and state reports       | Supported | `DECTST`, `DECSR`/`DECSRC`, `DECRPM`, `DECRQSS`, `DECRQPSR`/`DECCIR`, `DECRQTSR`/`DECRSTS`, and `DECRSPS`.              |
| Rectangular checksums (`DECRQCRA`)         | Opt-in    | `security.features.screen_checksums` lets programs query screen contents down to a single cell.                         |
| DEC user-defined keys                      | Opt-in    | `security.features.udks` also controls local function keys and Shift and Ctrl reports.                                  |
| DEC downloaded macros                      | Opt-in    | `security.features.macros` enables `DECDMAC` and `DECINVM` within storage and nesting limits.                           |
| DEC Backspace mode (`?67`, `DECBKM`)       | Supported | In legacy keyboard mode, set to send BS and reset to send DEL (the default).                                            |
| ANSI keyboard lock and local echo          | Supported | `CSI 2 h` locks session input. `CSI 12 l` enables local echo.                                                           |
| DEC locator                                | Supported | Cell or pixel coordinates, position requests, button events, and one-shot rectangle filters.                            |
| DEC smooth scrolling (`?4`, `DECSCLM`)     | Supported | Paces live output one line at a time. Skips delays during synchronized updates and large bursts.                        |
| VT52 cursor/erase/identify subset          | Supported | VT52 compatibility is focused on common cursor, erase, and identify behavior.                                           |
| Answerback / auto-answerback               | Unplanned | Legacy terminal-originated string surface with low modern value.                                                        |
| DEC keyboard type and usage controls       | Unplanned | `DECKBUM` and `DECEKBD`.                                                                                                |
| Printer and media-copy controls            | Unplanned | Printer controller, autoprint, print-screen/page/line, and printer-session controls.                                    |
| Host-routed session / multi-port behavior  | Unplanned | Covered better by local tabs/windows and multiplexers.                                                                  |
| VT52 printer controls                      | Unplanned | Same external-I/O risk as DEC printer controls.                                                                         |
| VT500 bidi/Hebrew features                 | Unplanned | Requires large text-layout and input work for little current app demand.                                                |
| VT500 desktop/session/setup surfaces       | Unplanned | Host-manageable local UI/setup surfaces do not fit the trust model.                                                     |

### Kitty Protocols

| Area                                           | Status    | Notes                                                                                                                        |
| ---------------------------------------------- | --------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Kitty file transfer (OSC 5113)                 | Partial   | Regular files and directory archives use the iTerm2 approval and save dialog. No uploads or automatic extraction.            |
| Kitty keyboard protocol                        | Supported | Per-screen mode stacks, alternate keys, press/repeat/release events, associated text, IME commits, and 7-bit/8-bit controls. |
| Kitty graphics direct payloads                 | Supported | RGB, RGBA, PNG, zlib compression, chunking, transmit, transmit-and-display, and placement.                                   |
| Kitty graphics file payloads (`t=f`)           | Supported | File media with byte range support, subject to the file access policy.                                                       |
| Kitty graphics placement model                 | Supported | Image IDs, image numbers, placement IDs, relative placements, cell offsets, z-index, and expanded delete selectors.          |
| Kitty graphics Unicode placeholders            | Supported | `U=1` virtual placements render from `U+10EEEE` placeholder cells with row/column/image-id combining marks.                  |
| Kitty graphics animation actions               | Supported | Frame upload/editing, composition, deletion, client-driven selection, and timed playback with loading mode and loop limits.  |
| Kitty text sizing protocol                     | Supported | OSC 66 on the main display: explicit widths, integer and fractional scales, and alignment.                                   |
| Kitty graphics shared memory (`t=s`)           | Opt-in    | POSIX shared memory on Linux and macOS, named mappings on Windows.                                                           |
| Kitty graphics temporary-file payloads (`t=t`) | Opt-in    | Requires a file in a temporary directory with `tty-graphics-protocol` in its name.                                           |
| Kitty clipboard (OSC 5522)                     | Partial   | MIME queries, multiple formats, chunked transfers and paste events. Uses the OSC 52 permissions.                             |
| Kitty mouse pointer shapes                     | Supported | OSC 22 supports assignment, push, pop and queries. Each screen holds up to 16 shapes.                                        |
| Kitty color control (OSC 21)                   | Supported | Ordered queries, updates, resets, named colors, alpha, visual bell, and seven background opacity rules.                      |
| Kitty color stack (OSC 30001/30101)            | Supported | Shares ten slots with xterm push, pop, and report (CSI # P/Q/R).                                                             |

OSC 21 accepts up to 64 KiB and processes the first 1024 fields in order. For example,
`printf '\e]21;transparent_background_color1=#ff0000@0.5\e\\'` makes red cell backgrounds half
transparent. On opaque windows they blend with the wallpaper or black. On transparent GPU windows
the compositor sees the requested alpha instead. The software presenter uses an opaque surface. Omit
`@0.5` to use window opacity, reported as `@-1`. Send the key without `=` to clear the rule. Term41
also honors and reports alpha on indexed colors, text, selections, cursors, and the visual bell.

The color stack preserves runtime overrides so inherited colors follow theme reloads. A push at
depth ten drops the oldest entry. A hard reset clears the stack. `CSI # R` replies with
`CSI ? index;depth # Q`, using xterm's private prefix and kitty's zero-based index.

For a directory download, send the root directory first and finish the session to receive a single
`.tar` file. Include the parent directories. The archive supports up to 128 entries under one root,
with paths of up to 100 bytes. Hard links can reference regular files in the archive. Relative
symbolic links can reference a regular file in the same directory by file ID. External targets,
absolute links and incomplete transfers are rejected. The download limit includes archive padding.
The archive uses private permissions and discards remote ownership and timestamps.

### iTerm2 / OSC 1337

`OSC 1337;SetMark ST` bookmarks the current main-screen row. Use "Scroll to previous mark" and
"Scroll to next mark" in the command palette, or bind `ScrollPrevMark` and `ScrollNextMark`. Marks
follow rows through reflow and disappear when those rows leave scrollback.

| Area                                                 | Status    | Notes                                                                                                     |
| ---------------------------------------------------- | --------- | --------------------------------------------------------------------------------------------------------- |
| OSC 1337 inline images                               | Supported | Includes multipart image payloads.                                                                        |
| OSC 1337 `SetMark`                                   | Supported | Bookmarks a main-screen row independently of shell prompts.                                               |
| OSC 1337 `CursorShape`                               | Supported | Block, bar and underline preserve the current blink setting.                                              |
| OSC 1337 `Notification`                              | Partial   | Title, subtitle and message use the notification policy. Local attachments are ignored.                   |
| OSC 1337 `SetColors`                                 | Partial   | RGB and sRGB hex values for foreground, background, cursor, selection and the 16 ANSI colors.             |
| OSC 1337 `Copy`                                      | Supported | Copies base64-encoded text under the OSC 52 clipboard write policy.                                       |
| OSC 1337 `ReportCellSize`                            | Supported | Used by image-aware tools to size output.                                                                 |
| OSC 1337 `Capabilities` / `TERM_FEATURES`            | Supported | iTerm2 Terminal Feature Reporting with policy-filtered clipboard-write advertisement.                     |
| iTerm2 downloads                                     | Supported | Each file needs approval and a destination chosen in the system save dialog.                              |
| OSC 1337 current-directory / user-var style metadata | Supported | `CurrentDir` and `SetUserVar` record untrusted session metadata.                                          |
| iTerm2 upload / silent file placement                | Unplanned | Terminal output cannot read local files for upload or choose where to save a download.                    |
| iTerm2 terminal chrome controls                      | Unplanned | Profile switching, focus stealing, cursor guides, attention effects, and similar trusted-UI manipulation. |
| iTerm2 custom buttons                                | Unplanned | Host-defined UI that later emits input is too easy to confuse with trusted terminal controls.             |

On Linux, the download save dialog requires a working XDG Desktop Portal with a file chooser backend
for your desktop, or `zenity` on the app's `PATH` as a fallback. If neither is available, term41
shows a notification and does not save the file to a default location.

Closing the last window cancels any download that has not started its final save. If the destination
stops responding, term41 exits after a short grace period. A file named `.term41-download-*` may
remain in the chosen folder if the drive did not respond in time for cleanup.

`OSC 1337;CurrentDir=<path>` updates the same directory metadata as OSC 7. It accepts an absolute
path or a `file://` URI; an empty value clears the report.

`OSC 1337;SetUserVar=<name>=<base64>` sets or replaces a user variable with a UTF-8 value.
`OSC 1337;SetUserVar=<name>` removes it. An empty encoded value sets an empty string. Invalid base64
(including embedded whitespace) or invalid UTF-8 leaves the previous value in place. Each session
can store up to 256 user variables, with up to 256 bytes per name and 4096 bytes per decoded value.
The values are available through `TerminalMetadata::user_vars` and survive a terminal reset within
the same session.

### Other Modern Extensions

| Area                                           | Status      | Notes                                                                                             |
| ---------------------------------------------- | ----------- | ------------------------------------------------------------------------------------------------- |
| OSC 0 / OSC 1 / OSC 2 titles                   | Supported   | OSC 1 stores the icon name, OSC 2 sets the window title, and OSC 0 sets both.                     |
| OSC 4 / OSC 10 / OSC 11 / OSC 12 colors        | Supported   | Indexed, default, and cursor color queries, updates, and xterm-compatible resets.                 |
| OSC 7 current directory                        | Supported   | Stored as untrusted metadata.                                                                     |
| OSC 8 hyperlinks                               | Supported   | Hyperlinks attach to terminal cells.                                                              |
| OSC 52 clipboard                               | Supported   | Read/write requests are policy-gated and default to asking.                                       |
| Bracketed paste                                | Supported   | xterm-compatible paste wrapping.                                                                  |
| Focus reporting                                | Supported   | Standard focus in/out reporting.                                                                  |
| Visibility reports                             | Supported   | `CSI ? 998 n` queries tab visibility; mode `?2033` subscribes to changes.                         |
| xterm mouse protocols                          | Supported   | Legacy, UTF-8, SGR, URXVT, and SGR-Pixels (`?1016`) encodings.                                    |
| Shift-modified mouse events (`XTSHIFTESCAPE`)  | Supported   | `CSI > 1 s` requests Shift clicks, drags, and wheel events when `allow_shift_escape` permits it.  |
| xterm `modifyOtherKeys`                        | Supported   | Levels 0, 1, and 2 in legacy keyboard mode. Kitty encoding takes priority.                        |
| Reverse wrap (`?45`, `?1045`)                  | Supported   | With autowrap on, `?45` crosses soft breaks. `?1045` also crosses hard breaks.                    |
| Window and cell size reports                   | Supported   | `CSI 18 t` reports the grid. `CSI 19 t` reports monitor capacity in cells when available.         |
| XTVERSION-style reports                        | Supported   | Coarse terminal version reporting.                                                                |
| Synchronized output (`DECSET 2026`)            | Supported   | Buffered painting during synchronized update windows.                                             |
| Grapheme mode (`DECSET 2027`)                  | Supported   | Apps can opt into Unicode grapheme clustering and font-based widths for ambiguous characters.     |
| In-band resize (`DECSET 2048`)                 | Supported   | Reports the main text area in cells and pixels on enable and resize.                              |
| OSC 133 shell integration                      | Supported   | Prompt, command, output, and exit-status marks.                                                   |
| OSC 633 shell integration                      | Supported   | VS Code-compatible safe subset mapped into the prompt model.                                      |
| Policy-filtered capability reporting           | Supported   | XTGETTCAP reports implemented special-key, color, styling, and coarse terminal-name capabilities. |
| Light/dark mode reports                        | Supported   | `CSI ? 996 n` queries the preference; mode `?2031` subscribes to configured palette changes.      |
| Progress and program status                    | Supported   | `OSC 9;4` progress and `OSC 7501` program status appear in each tab header.                       |
| Host-triggered desktop notifications           | Opt-in      | OSC 9, 99 and 777 require `security.features.notifications = true`.                               |
| Host-driven tabs/windows/panes/session routing | Unplanned   | Local UI and input routing are not controlled by escape sequences.                                |
| Arbitrary region styling extensions            | Unplanned   | Retroactive host styling makes spoofing and text ownership harder to reason about.                |
| Rich non-text clipboard data                   | Partial     | Multiple MIME types, subject to native clipboard limits.                                          |
| Hierarchical context signalling                | Unsupported | `OSC 3008` context markers emitted by systemd tools.                                              |
| Glyph Protocol                                 | Partial     | APC `25a1`: negotiate, query, register and clear `glyf`, `colrv0` and `colrv1` glyphs.            |

[Visibility reports](https://rockorager.dev/misc/visibility-reports/) use `CSI ? 999 ; 2 n` for a
hidden tab and `CSI ? 999 ; 1 n` for a potentially visible tab. Background tabs are hidden. The
selected tab is potentially visible unless the window system reports that the window is hidden,
minimized, or fully covered. On Wayland, winit does not expose that window state, so reports track
tab selection only. On X11, minimizing an already unfocused window may go undetected until another
window event arrives.

[Grapheme mode](https://github.com/contour-terminal/terminal-unicode-core) is off by default. Apps
can query it with `CSI ? 2027 $ p`, enable it with `CSI ? 2027 h`, and restore the usual text
handling with `CSI ? 2027 l`. While enabled, it takes precedence over the legacy shell emoji
setting. East Asian Ambiguous characters use one or two cells based on the selected font's advance.
Box-drawing and block characters still occupy one cell so terminal artwork stays aligned.

</details>

Tab headers show a spinner while work is running and a small bar when a percentage is available.
Paused, blocked, done, and error states have their own icons. Hover over a tab to see its reported
status and any message. A new `OSC 9;4` progress report can replace an earlier `OSC 7501` completion
or error in the tab. A later completion or error can still appear if the program leaves progress
set. On the main screen, term41 clears unfinished `OSC 9;4` progress when shell integration reports
a new prompt (`OSC 133;A` or `OSC 633;A`). Once the shell hook authenticates a prompt start, only a
fresh authenticated prompt clears unfinished activity. Redraws and ordinary nested shell prompts
preserve it.

## Building

To build and run term41 from source, use Rust 1.95.0 or newer:

```sh
cargo build --release
cargo run --release
```

### Installing

Releases are source-only. To build and install from the GitLab tag into your Cargo binary directory:

```sh
cargo install --git https://gitlab.com/Jesterhearts/term41.git --tag 0.3.1 --locked term41
```

The default install enables OxideAV-backed GIF/video decoding, Vulkan rendering, and Wayland
data-control clipboard support. For software rendering without `renderer-hw41`, `wgpu`, or the other
default features, use:

```sh
cargo install --git https://gitlab.com/Jesterhearts/term41.git --tag 0.3.1 --locked --no-default-features term41
```

After upgrading, close all term41 windows before launching the new version. Otherwise, the running
process may open the new window.

From a local checkout, use:

```sh
cargo install --path . --locked
```

`--no-default-features` selects software rendering. To keep GPU acceleration without the other
default features, install with
`cargo install --path . --locked --no-default-features --features hardware-accelerated`.

On Windows, install both executables from a current checkout with:

```powershell
cargo install --path . --locked --features windows-desktop-launcher
```

Open `term41-desktop.exe` from File Explorer or make it the target of your desktop or Start menu
shortcut. It starts the adjacent `term41.exe` without a console window. Keep the two executables in
the same directory, and continue using `term41.exe` from shells and scripts for normal console I/O
and exit status. For a local build instead of an install, use
`cargo build --release --features windows-desktop-launcher`.

On Linux, install the desktop launcher and icon assets for the current user with:

```sh
scripts/install_desktop_assets.sh
```

The installer writes the absolute path to `term41` in the launcher. It searches `PATH`, Cargo's
installation directories, and `target/release`. If it cannot find the binary, it stops with an
error. To specify a binary, including a path that contains spaces:

```sh
scripts/install_desktop_assets.sh --exec-path "$HOME/.cargo/bin/term41"
```

Use `--exec` to supply a complete Desktop Entry command with arguments or a wrapper, for example
`scripts/install_desktop_assets.sh --exec 'env RUST_LOG=warn term41 --terminal-uri %u'`. The default
installer and `--exec-path` include `--terminal-uri %u` automatically. Rerun the installer to update
existing launchers.

### Cargo Features

| Feature                    | Default | Description                                                                                     |
| -------------------------- | ------- | ----------------------------------------------------------------------------------------------- |
| `oxideav`                  | on      | Enables GIF/video decode for inline images and animated backgrounds. Uses pure Rust codecs.     |
| `hardware-accelerated`     | on      | Uses the GPU renderer. When disabled, rendering stays in software.                              |
| `vulkan`                   | on      | Enables the Vulkan backend for hardware-accelerated rendering.                                  |
| `wayland-data-control`     | on      | Enables `zwlr_data_control_manager_v1` clipboard access on Wayland compositors that support it. |
| `windows-desktop-launcher` | off     | Builds `term41-desktop.exe` to launch term41 without a console window on Windows.               |

To use software rendering and disable the other default features:

```sh
cargo build --release --no-default-features
```

This build does not include `renderer-hw41` or `wgpu`. To enable GIF and video decoding in software,
add `--features oxideav`. To use OpenGL acceleration with the other defaults disabled, add
`--features hardware-accelerated` instead.

### Logging

By default, term41 logs warnings and errors to the console and to `term41.YYYY-MM-DD.log` in:

- Linux: `$XDG_STATE_HOME/term41/logs/` (default: `~/.local/state/term41/logs/`)
- macOS: `~/Library/Logs/term41/`
- Windows: `%LOCALAPPDATA%\term41\logs\`

Logs rotate daily at midnight UTC. term41 keeps up to seven log files. If it cannot open the log
file, it continues with console logging. The file log does not capture clipboard or script worker
output. If the disk cannot keep up and the log queue fills, term41 drops new file entries to keep
the terminal responsive.

Set `log_level` at the top of `config.toml`, before any table headings. Choose `off`, `error`,
`warn` (default), `info`, `debug`, or `trace`. Changes apply to both outputs while term41 runs.

```toml
log_level = "info"
```

Press `Ctrl+Shift+P`, search for `log level`, and choose a level to override the filter for all
windows in this process. This does not edit the file. Choose `Restore default log level`, change
`log_level` in the file, or restart term41 to clear the override.

`RUST_LOG` takes precedence over the file setting. For example:

```sh
RUST_LOG=info cargo run --release
```

### Startup and input latency

Unix tabs share Tokio workers for PTY reads, writes, and child exit. Windows keeps dedicated workers
for blocking ConPTY reads and writes. Terminal parsing runs on a separate Tokio runtime so a flood
of output cannot occupy the workers that deliver input. Each tab processes bytes in order and
releases the terminal lock between slices. Window events, rendering, and surface acquisition keep
their own threads.

The parser publishes rows, sticky prompts, and image placements together. A newer parser batch can
run while the renderer paints the last complete snapshot. When an offscreen frame is waiting for a
surface, further terminal updates can share one redraw. After presenting a frame, each GPU window
waits for its own redraw event before drawing again. On Wayland, the compositor can delay this event
for a covered window without holding up other windows that share the GPU queue. Session events and
close requests still run while the window waits.

On Linux with X11 or XWayland, measure startup and input latency with a release build. Finish any
builds and tests before timing. The benchmark opens temporary windows with a separate configuration.

```sh
cargo build --release --bin term41
uv run --with python-xlib scripts/bench_input.py target/release/term41 --hz 60
uv run --with python-xlib scripts/bench_input.py target/release/term41 --visual
```

Set `--hz` to your display refresh rate. The script records ten first paints, then sends keys and
Ctrl+C while another process continuously writes to the same PTY. It reports the write rate and the
time from X11 event submission to the foreground process reading a byte or handling SIGINT. Display
scanout and physical keyboard latency are outside this measurement.

Run `--visual` separately with the benchmark window visible. It writes numbered lines for five
seconds and compares successive pixel samples from the window. It also enables
`term41_freshness=trace` to measure time from snapshot publication to the first successful
presentation of each observed generation. Skipped generations have no latency sample. Check the
generation count and pixel changes alongside the timings: a fast presentation can still show old
content. These timings stop at the application's presentation call, before display scanout.

## Command Line

`term41 [--] [COMMAND [ARG ...]]` starts a shell by default or launches a program with the specified
arguments. Use `--` to stop term41 from interpreting the first argument as an option.

When you specify a command, term41 displays it once before the first output or prompt. For example,
`term41 sleep 3` displays `sleep 3` while the program waits. Arguments are visible in scrollback, so
avoid passing secrets on the command line. Starting the default shell adds no command line.

Each explicit command runs in a dedicated term41 process, with or without `--`. Default shell
launches can still share a process. You can move tabs only between windows in the same process.

On Unix, `timeout 12 term41 -- python3 script.py` closes the command window after 12 seconds even if
another term41 instance is running. Programs that ignore the terminal hangup can keep running.

`term41 terminal:///tmp/my%20project` opens the default shell in `/tmp/my project`. Use an absolute
local directory with an empty host or `localhost`. On Windows, use `terminal:///C:/Projects`.
`terminal://` alone opens the shell in the usual working directory. A URI cannot specify a command,
query, fragment, or extra arguments. Use `--` before a command whose name starts with `terminal:`.

On Windows, direct launches with a bare program name (such as `tool.exe`) search only `PATH`. The
current directory is not searched implicitly. To run an executable from the directory you invoked
term41 from, use an explicit relative path: `term41 .\tool.exe`.

On Windows, `term41 --cmd COMMAND_STRING` also uses a dedicated term41 process. It runs the command
string using the system `cmd.exe` with `/D /S /C`. Supply the whole string as one nonempty CLI
argument, preserving the quotes cmd should see. For example, from PowerShell 7.3 or later in its
default argument-passing mode:

```powershell
term41 --cmd 'type "source file.txt" > "copied file.txt"'
```

`--cmd` enables cmd shell syntax; pass only command strings you trust. Ordinary arguments are not
converted into a shell command string, and `.bat` and `.cmd` files cannot be launched directly. Use
`--cmd` with an explicit command string to run a batch file.

## Security Model

While there is a broad feature set implemented, certain features carry security considerations
because they go beyond ordinary terminal text output and could potentially be used for spoofing,
injection, system fingerprinting, or data exfiltration.

In practice, extensions that allow either of these should be default-deny:

1. Target-controlled content outside standard text output
1. Target-controlled emulator behavior

So the default is: do nothing unless the user explicitly opted in, or the feature has a real
authorization path.

VT420 macros and DEC user-defined keys stay denied unless you explicitly allow them. This is
currently a binary toggle between None/All processes. As far as I know, there's no reliable way to
say "these bytes in the pty came from this process", so there's no safe way to authenticate that
some set of bytes in the input is from `good` vs `evil`. If such a way becomes available, I'm open
to adding a per-process allowlist.

OSC 52 clipboard reads and writes default to asking for each request. Allowing from the confirmation
modal applies only to the single clipboard request that triggered the prompt. Read approvals require
a foreground process group the terminal can verify. If the platform or session does not provide one,
the read is canceled. OSC 52 writes accept up to 1 MiB of base64 text, including whitespace. Reads
accept up to 1 MiB of clipboard text before encoding. Larger writes are ignored. Larger reads return
an empty reply and ring the bell. These limits also apply when you allow access without a prompt.

OSC 5522 uses the same permissions. It accepts up to 64 MiB of decoded data across 32 formats
(including aliases). Wayland data control and the in-memory clipboard support arbitrary MIME
formats. The system clipboard on Linux, macOS and Windows also supports mixed writes and discovery
of MIME targets. Native applications may use platform-specific names that term41 cannot map. On X11
mixed writes with custom data or images support up to 240 KiB per representation. Larger writes fall
back to HTML with optional text, then PNG, then plain text. A custom-only write above that limit
fails. On Windows, mixed images use the registered PNG format; applications that require DIB should
receive a PNG-only write. The primary selection uses `xclip` for additional X11 read targets and
retains the text, HTML or PNG write fallback. Listing formats does not prompt for access.

When `CSI ? 5522 h` is active, a terminal paste sends a MIME list instead of the text, even if
bracketed paste is active. When the desktop can verify the foreground process group and capture
data, it includes a one-time password in the `OK` packet. For ten seconds, the recipient can use the
password and a nonempty `name` to request the captured data from the same selection. The default
policy captures only plain text. Explicitly allowing reads also captures rich text and binary
formats. Later reads follow the normal read policy. term41 does not store reusable passwords. Use
`CSI ? 5522 l` to restore normal pasting. If clipboard reads are denied, user pastes keep their
normal behavior.

The terminal limits titles, directory reports, hyperlinks, and text sizing commands to 16 KiB. Most
other OSC metadata has a 128 KiB limit. Bulk image data retains the 32 MiB parser ceiling. The
terminal discards unfinished OSC, APC and DCS payloads after 30 seconds of inactivity. It still
recognizes the end of the sequence so the remaining payload cannot appear as ordinary text. Kitty
file transfers also expire after 30 seconds without progress. All unfinished Kitty downloads in a
tab share `inline_graphics_payload_bytes` (32 MiB by default) for decoded file data.

Only a complete string terminator commits a DCS operation. CAN, SUB or an interrupting escape
sequence discards the pending command without a reply. Canceling a known OSC command leaves
unrelated multipart transfers intact.

<details>
<summary><strong>Feature Set</strong></summary>

### Rendering and UI

[`renderer-hw41`](renderer-hw41/) draws terminal snapshots with wgpu.
[`renderer-sw41`](renderer-sw41/) draws the same snapshots in software at startup and when GPU
rendering is unavailable. Both support the status line, Lua status and title output, and interactive
overlays. They use [`renderer41`](renderer41/) for shared layout, text shaping, and UI types. The
`term41` app coordinates the window, input, and renderer handoff.

- GPU text/background rendering via `wgpu`
- configurable VSync, GPU power preference, and window opacity with the GPU renderer
- startup software paint path for low time-to-first-paint
- tabs, multiple windows, and background images

The font loader skips files larger than 128 MiB and files that change length while it reads them.

Window opacity requires a graphics surface that supports alpha compositing. On opaque-only surfaces,
term41 draws at full opacity to preserve the configured colors.

### Text, Fonts, and Drawing

- Unicode shaping with fallback fonts (`harfrust` + `fontdb`)
- embedded Fairfax HD fallback font
- TrueType outlines and supported color glyph tables; monochrome CFF outlines are skipped
- bold, italic, underline styles, strikethrough, overline, truecolor, 256-color
- color emoji and custom rasterisation for block/braille/box/legacy shapes
- wide characters, grapheme clusters, ZWJ sequences, variation selectors

### Terminal Emulation

- primary and alternate screens
- scroll regions, hardware tab stops, DECSCUSR cursor styles
- DA1/DA2, DSR, DECRQSS, window-size queries
- OSC 0/1/2 titles and icon names, OSC 7 directory tracking, OSC 8 hyperlinks, OSC 52/5522 clipboard
- DEC character-set engine including NRC sets, GL/GR invocation, UTF-8 and 8-bit text modes
- VT420 page/geometry controls, rectangular-area controls, and DEC status lines
- VT420 macros and DEC user-defined keys with allowlist-based gating

With autowrap enabled, `CSI ? 45 h` lets Backspace and cursor backward (`CSI Ps D`) cross soft line
breaks. They stop at a hard break or the top margin. `CSI ? 1045 h` also crosses hard breaks and
wraps from the top margin to the bottom margin. It takes precedence over mode 45. Reset each mode
independently with `CSI ? 1045 l` or `CSI ? 45 l`. Both start disabled.

DA1 reports the terminal's capabilities under the current permissions and resource limits. DEC
status queries report unavailable user-defined keys as locked and unavailable macro storage as
empty. `CSI ? 62 n` reports free space in 16-byte units. `CSI ? 63 ; Pid n` returns the request ID
and a four-digit hexadecimal checksum (the negative sum of decoded macro bytes modulo 65536).

`CSI ? 55 n` reports the DEC locator as ready (`CSI ? 50 n`). Enable it with `CSI 1 ' z` for
character cells or `CSI 1 ; 1 ' z` for pixels. Use `2` as the first parameter for a single report or
`0` to disable reporting. DEC locator and xterm mouse tracking replace each other.

`CSI ' |` requests the last position received while tracking. If tracking is disabled or no position
is available, the locator returns `CSI 0 & w`. `CSI 1 ; 3 ' {` selects presses and releases of the
left, middle and right buttons. `CSI top ; left ; bottom ; right ' w` requests one report when the
pointer is outside the rectangle. Omitted edges use the current position. With no position
available, omit all edges to report the next entry. Reports use one-based rows, columns and page
numbers.

XTGETTCAP sends a separate reply for each recognized, permitted name in request order. If none of
the requested names resolve, it returns `DCS 0+r ST`. `RGB` reports 8 bits per color component and
`Co` reports 256 indexed colors.

XTGETTCAP also reports editing, cursor movement, styling, input modes and modified key sequences.
Names `kf13` through `kf63` describe modified function keys. Boolean capabilities return the name
alone. The `cols` and `lines` values are terminfo defaults. Use `CSI 18 t` for the current size.

Set `compatibility.s8c1t` to `"on"` to accept raw C1 controls and send eight-bit replies, or `"off"`
to keep seven-bit replies and ignore requests for eight-bit controls. The default `"auto"` starts in
seven-bit mode and lets applications choose with S7C1T, S8C1T or DECSCL. Changing the policy takes
effect on reload and survives a terminal reset. VT100 conformance always uses seven-bit controls.
This setting does not change the text encoding.

The `[compatibility]` section also accepts these settings:

- `default_pointer = "text"` selects a text cursor when the application has not set an OSC 22 shape.
  `grabbed_pointer = "crosshair"` applies while mouse tracking is active. Both accept OSC 22 shape
  names and default to `"default"`.
- `kitty_cursor_movement = "kitty"` (default) leaves the cursor beside the last row of a Kitty
  image. `"spec"` moves it one row farther down. `C=1` preserves the cursor in both modes.
- `sgr_pixel_origin = "one-based"` (default) reports the top left pixel as `(1,1)` in mode 1016. Use
  `"zero-based"` for `(0,0)`. Cell coordinates and DEC locator reports are unchanged.
- `emoji = "legacy"` counts flag halves and skin tone modifiers as two cells each. It preserves
  emoji joiners and presentation selectors without changing cell widths. `"on"` keeps the shell
  editing convention of one cell per flag half. `"auto"` (default) uses that convention during shell
  command editing, and `"off"` keeps normal handling. Explicit grapheme mode (`CSI ? 2027 h`) takes
  precedence. `Alt+Shift+L` overrides the setting for the session. From `"legacy"` it switches to
  `"auto"` and continues the usual `"auto"`, `"off"`, `"on"` cycle. Start a new session to use the
  configured value again.

On the alternate screen, wheel events send arrow keys by default when mouse tracking is off.
`CSI ? 1007 l` disables this behavior and `CSI ? 1007 h` restores it.

### Images and Media

- sixel graphics
- Kitty graphics protocol, including Unicode placeholder placements and animation frames
- OSC 1337 inline images
- PNG and JPEG always available
- GIF and video in MP4, MOV, WebM, MKV, and AVI containers with the `oxideav` feature. Playback
  depends on the codec inside the container; tested combinations include H.264 in MP4 and MOV, VP8
  in WebM, VP9 in MKV, and Motion JPEG in AVI.

Kitty graphics control fields have a combined limit of 4 KiB per command. Compressed uploads must
contain one complete zlib stream. For raw RGB and RGBA, its output must exactly match the declared
pixel dimensions.

Kitty animation commands (`a=f`, `a=a`, `a=c`, and `a=d,d=f/F`) work without OxideAV. Frames share
one clock across physical and Unicode placeholder placements. Each frame is stored as a full RGBA
canvas and counts toward `kitty_graphics_storage_bytes` (128 MiB by default); each image can have at
most 4096 frames. New frames that exceed either limit return `ENOSPC` without changing the image.
Each screen can retain up to 256 placements descended from virtual Kitty placements, including
placements hidden while their parent has no placeholder cells. Each terminal can retain up to 4,096
physical placements across Kitty, Sixel, and iTerm2, with up to 16 direct placements at the same
cell. Each physical placement's metadata counts toward `inline_graphics_decoded_bytes`.

Kitty frame edits and Sixel renders share a separate budget for temporary output buffers in each
terminal. Before rendering, the terminal reserves the full output size, even for a one-pixel patch.
The total reserved must fit `kitty_graphics_storage_bytes` when starting a Kitty edit or
`inline_graphics_decoded_bytes` when starting a Sixel render. Both default to 128 MiB. If there is
too little space, Kitty returns `ENOSPC` and Sixel skips the update. The terminal releases the
reservation when it stores or discards the result.

While an encoded Kitty file placement (`t=f`, `f=100`) awaits approval, the terminal keeps up to 32
distinct spatial delete checks for that placement. On approval, a matching check returns `ENOENT`.
If more checks were needed and none of the saved checks match, the terminal rejects the placement
with `ENOSPC`.

To try terminal-driven playback, run `python3 examples/kitty_animation.py`. The program exits after
uploading the frames, and the terminal plays three loops.

Sixel and iTerm2 transfers default to a 32 MiB payload limit, including all parts of a multipart
transfer. Each tab retains up to 128 MiB of placement metadata and decoded pixels by default. Pixels
count for Sixel, iTerm2, and Kitty images without an ID, including all animation frames and images
in scrollback. The terminal refuses new placements that would exceed this limit. Set these limits in
`[security.limits]`. Inline animations can contain at most 4,096 frames, and placements are limited
to 4,096 cells and 32,768 pixels per axis. Hover over a named iTerm2 inline image to see its `name`
in a tooltip. term41 does not use the name as a local path.

### Input, Selection, and Shell Integration

- Kitty keyboard protocol, with Caps Lock and Num Lock reporting on Windows, X11, and Wayland. macOS
  reports Caps Lock and does not expose a Num Lock state.
- xterm `modifyOtherKeys` levels 0, 1 and 2 (`CSI > 4 ; level m`, query `CSI ? 4 m`) in legacy
  keyboard mode. Kitty encoding takes priority. `?67` selects BS instead of DEL. `?1035` controls
  the Num Lock override for the application keypad. Alt uses the Meta escape setting (`?1036`) until
  an application sets or resets `?1039` explicitly.
- ANSI keyboard lock (`CSI 2 h`) blocks typing into the session while keeping local shortcuts
  available. Resetting send/receive mode (`CSI 12 l`) echoes keyboard text, BS, Tab, CR and LF
  locally. The default Backspace sends DEL, which is not echoed. Use local echo only when the remote
  side does not echo.
- OSC 22 selects a pointer such as `text` or `pointer`. An empty name resets it. Use `>wait` to
  push, `<` to pop, and `?__current__` to query the current shape.
- OSC 9, Kitty OSC 99 and `OSC 777;notify;title;message` can request desktop notifications when
  enabled. OSC 99 supports plain or base64 text, multipart titles and bodies, focus conditions and
  capability queries. Linux also supports urgency, per-tab replacement and closing by ID, theme
  icons or PNG and JPEG data, and up to eight buttons with `a=report`. The desktop service decides
  which controls to show. Activation and close reports (`c=1`) require a matching foreground process
  group. The worker tracks up to 128 banners. Each terminal buffers up to eight unfinished messages
  with up to 8 KiB per text field and 256 KiB of image data per icon (1 MiB decoded). The first
  valid theme icon name takes precedence over image data. Unfinished messages expire after 30
  seconds of inactivity. Titles are limited to 512 bytes for display.
- iTerm2 `OSC 1337;Copy=:base64` uses the clipboard write policy.
- With xterm mouse tracking modes 1000, 1002, or 1003, `CSI > 1 s` lets apps receive Shift-modified
  mouse events. `CSI > 0 s` restores local selection and scrolling with Shift. Set
  `allow_shift_escape = false` to keep Shift local.
- scrollback search highlights and navigates the first 8,192 matches in document order. A `+` after
  the count means more matches exist. Narrow the query to reach them.
- OSC 133 / OSC 633 shell integration with prompt navigation and gutter status markers
- Optional shell hooks for Bash, Zsh, Fish, PowerShell, and Nushell. The command editor uses the
  Bash, Zsh, Fish, or PowerShell hooks for history, completions, and editing at the prompt.
- Desktop notifications when a command finishes while its window is unfocused
- copy/paste, primary selection, hyperlink opening, and image paste as wallpaper
- closing a window with multiple live sessions requires confirmation

Modes `?47` and `?1047` carry the visible cursor position across screen switches in both directions.
Mode `?1049` starts at the primary cursor position and restores the saved position on return. Use
`CSI H` to start at the top left. With autowrap disabled, narrowing the window clips live rows while
scrollback still reflows.

Smooth scroll mode (`?4`) paces live output at scroll boundaries. It skips delays during
synchronized updates and large output bursts. It does not interpolate pixel positions.

`CSI 19 t` reports the monitor size in whole cells when available. `CSI 8 ; rows ; columns t`
requests a window resize. A zero dimension uses the monitor capacity on that axis. Requests require
`security.features.host_resize` and are limited to 2,048 columns, 1,024 rows and 524,288 cells. The
window manager decides the final size. `CSI 18 t` reports the current grid.

Each tab reserves 64 KiB of its 128 MiB input queue for interactive input. Terminal replies and bulk
pastes cannot use that space. An interrupt and its key release can use another 128 bytes even when
the queue is full. When you send an interrupt, term41 cancels pending pastes and discards unsent
reply batches already in the writer queue. If a batch has started writing, term41 finishes it to
avoid splitting an escape sequence. A blocked PTY can still delay the interrupt.

Pasting a wallpaper updates the current window and the saved wallpaper used by new windows. Clearing
the saved wallpaper restores the configured background in all open windows.

For a configured video wallpaper, term41 saves a preview of the first frame in the user cache. On
later launches, it shows that frame while the video starts. If the file changes or the preview is
missing, the window opens without waiting for the decoder. The last preview stays in the user cache
until another video replaces it or you delete `term41/startup-v1.rgba`.

To check for video stalls, close existing term41 windows so the new process handles the launch. Run
`RUST_LOG=term41_pacing=trace term41 > pacing.log` with a release build. `publish_late_us` shows how
long playback waited for a decoded frame after the buffer ran out. `skipped` counts frames a reader
passed over. Compare `late_us` (how late the reader picked up the current frame) with `budget_us`
(its intended duration). `late_us` can exceed `budget_us` if the reader picks up a frame after its
scheduled end. Hardware iterations also report time spent on session work, background updates, and
rendering, in microseconds. These measure work on the render thread, not when the display showed the
frame. Use `term41_pacing=debug` for buffer stalls alone.

To locate a slow render call, run
`RUST_LOG=term41_pacing=trace,term41_render=trace term41 > render.log`. Match `thread` and `frame`
on a slow `hardware iteration` to the spans for that redraw. Compare `time.busy` for scene setup,
background updates, geometry preparation and upload, command encoding, submission, and presentation.
This time includes blocking waits and nested spans. The `render_frame` span includes the wallpaper
update in `advance_background`, while `render_us` excludes `background_us`.

`acquire_frame` starts a request for a surface image and selects one of two offscreen textures. Look
for `get_current_texture` on the acquisition thread. Its wait can overlap several redraws. The
renderer keeps updating the wallpaper and drawing offscreen during that wait. Once an image is
available, the renderer copies the newest redraw to it and calls `present`. If the image arrives
late, look for `present_pending` outside `hardware_frame`. This copies the prepared texture without
another render iteration unless new work or an animation deadline requires a fresh frame. After a
timeout, animation pauses until the surface responds to a retry. Detailed tracing adds overhead, so
capture short runs.

When a wallpaper paste uses native clipboard image conversion, term41 accepts up to 128 MiB of RGBA
pixels. The clipboard helper also caps its memory use during conversion on Linux and Windows. On
macOS, the size check applies to the pixels returned by the converter.

term41 shows a notification when output recording starts. Saved recordings use the term41 cache
directory. A recording stops at 128 MiB or when the storage cannot keep up with terminal output.
When you stop a recording, it includes output already buffered when the terminal worker handles the
stop request. Output received after that cutoff is excluded. term41 indicates whether the recording
finished, reached the limit, or contains only partial output. Starting a recording removes the
oldest completed recordings as needed to keep retained recordings within 1 GiB and 64 files. Active
recordings reserve up to 128 MiB each and are never removed by this cleanup. If a retired file
cannot be deleted, it can temporarily use disk space beyond the retention budget. The next recording
start retries the deletion.

</details>

<details>
<summary><strong>Configuration</strong></summary>

| Platform | Configuration file                                                                                       |
| -------- | -------------------------------------------------------------------------------------------------------- |
| Linux    | `$XDG_CONFIG_HOME/term41/config.toml`, or `~/.config/term41/config.toml` if `XDG_CONFIG_HOME` is not set |
| macOS    | `~/Library/Application Support/term41/config.toml`                                                       |
| Windows  | `%APPDATA%\term41\config.toml`                                                                           |

Everything is optional. At startup, a missing or unparseable file uses built-in defaults. Most
settings live-reload on save. If a reload cannot read or parse the file, term41 logs the error and
keeps the last valid configuration until a later save succeeds.

A lower `scrollback_lines` limit applies to existing tabs only when the configuration watcher can
confirm a completed save. On macOS and Windows, an in-place save may only update the limit for new
tabs.

Term41 applies a lower `[command_editor].max_persistent_history_per_dir` only after confirming the
save. While running, it keeps the previous limit if it cannot confirm a reduction. On Linux and
Windows, term41 can usually confirm the configuration at launch. If a writer is still active, term41
launches without waiting and retries in the background. On Windows, an in-place save while term41 is
running may require quitting and relaunching after the save has finished.

On macOS, term41 cannot rule out a writer, even after an atomic replacement. If `config.toml` exists
at launch, term41 keeps all persistent history, including when it saves new commands. Restarting
does not apply the configured limit. The same protection applies on Linux when the filesystem or
file permissions make a read lease unavailable. On Linux, a later save can apply the limit once
term41 can acquire a read lease. When there is no `config.toml` at launch, the built-in retention
limit applies.

Relative `background_image` and `command_editor.completion_files` paths are resolved from the first
launcher's working directory. Use absolute or home-relative paths to make them work from desktop
shortcuts as well.

A completion catalog keeps its last valid entries if it cannot be read or parsed. To remove those
entries, remove the file from `completion_files` or replace its contents with `[]`.

Some individual settings accept invalid values by using their field defaults. Run with `warning`
level logging to see parsing issues.

Private-use characters have no standard meaning. Term41 uses downloaded glyphs, Nerd Font symbols,
the families listed in `fonts`, and the embedded Fairfax HD font for these characters. Term41
searches for an installed Nerd Font only if it could not load one from `fonts`. If none of these
sources provides a glyph, Term41 shows a box instead of searching unrelated system fonts.

The [Glyph Protocol](https://github.com/raphamorim/rio/blob/main/specs/glyph-protocol.md) lets
applications register simple, unhinted TrueType outlines for U+100000 through U+1003FF. Each session
has its own glossary. Replacing or clearing a glyph affects existing text, including scrollback.
Copy and search use the original characters. A full reset clears the glossary. Queries accept a
single codepoint and can return `unknown` when font coverage is unavailable. The embedded Fairfax HD
font covers some of these codepoints. A registered glyph takes precedence. Term41 accepts `upm`,
`aw` and `lh` from 1 to 65535 and `ymin` from -32768 to 32767.

`colrv0` draws ordered layers from the first CPAL palette. `colrv1` supports solid colors, linear,
radial and sweep gradients, affine transforms, clip boxes, glyph references and source-over
compositing. Both formats can use the cell foreground. `colrv1` can omit CPAL when all colors use
the foreground. Term41 rejects variable paints and other composite modes. It does not support `vg`.

When no extent is declared, Term41 uses the base clip box or the base outline. If both are empty, it
uses the combined bounds of the transformed layers. A fill without a clip covers the render span.

Term41 limits each registration to 32 KiB after base64 decoding and 5,461 points across up to 1,024
outlines. It discards registration APCs larger than 64 KiB. The session budget charges 256 bytes per
glyph plus 12 bytes per point, with additional charges for extra outlines, layers, clips and
gradient stops. Failed registrations leave previous glyphs in place. Set `glyph_storage_bytes` to
zero to reject registrations. Rendering skips spans larger than 1024 pixels on either axis,
coordinates outside +/-8192 pixels, and paths whose control polygons exceed 131072 pixels in
Manhattan length or 512 edges in one pixel row.

Color glyphs can draw up to 256 layers with 65,536 total points including repeated clips. Each
gradient can have up to 64 stops, with 1,024 stops per registration. Term41 rejects cycles, paint
graphs deeper than 32 nodes and graphs requiring more than 1,024 paint visits. It skips color
rasters when the pixel count times the number of fills and clips exceeds 4,194,304.

`font_supersampling` controls how many samples per axis are used for outline glyphs and COLR or SVG
color glyphs, including vector emoji. Bitmap emoji use the images embedded in the font and average
source pixels when scaled down.

Example:

```toml
# ~/.config/term41/config.toml

log_level = "warn"
# These settings apply to new windows only.
fullscreen = false # Set to true to start maximized. Click Restore to return to the configured size.
dimensions = "80x24" # Columns x rows, each from 1 to 512. Try "120x40" for a larger window.

opacity = 1.0
fonts = "JetBrains Mono, monospace"
font_size = 24.0
font_supersampling = 4
scrollback_lines = 10000

cursor_shape = "block"
cursor_blink = true
bell = "off"

# Alternate screens share the gutter space across the existing columns.
gutter = true

# With mouse tracking mode 1000, 1002 or 1003, applications can request
# Shift-click, Shift-drag and Shift-wheel events with XTSHIFTESCAPE (CSI > 1 s).
# Shift stays local until requested. CSI > 0 s or a soft or full terminal
# reset clears the request. Set false to keep Shift for selection and scrolling.
allow_shift_escape = true

status_line = "indicator" # "off" or "indicator"

vsync = "auto"
# power_preference = "low-power"

# background_image = "/path/to/wallpaper.png"
# background_opacity = 0.3

keybindings = [
  { keys = "Shift+PageUp", action = "ScrollPageUp" },
  { keys = "Shift+PageDown", action = "ScrollPageDown" },
  { keys = "Ctrl+Shift+C", action = "Copy" },
  { keys = "Ctrl+Shift+V", action = "Paste" },
  { keys = "Ctrl+Shift+D", action = "ToggleCommandEditor" },
  { keys = "Ctrl+Shift+P", action = "OpenCommandPalette" },
  { keys = "Alt+Shift+L", action = "CycleEmojiCompatibility" },
]

[security.features]
# Set screen_checksums = true only for trusted programs. DECRQCRA can read
# screen contents one cell at a time. It is disabled by default.
# Set notifications = true to let programs send desktop messages (OSC 9, 99 and 777).
# This includes programs running over SSH. A full queue can drop messages.
# Set host_resize = true to allow programs to request window grid sizes.
# Only turn this on if you need it.
# macros = "all"
# udks = "all"

[security.clipboard]
# read/write accept "ask", "all", "*", "allow", "deny", "no", or "none".
# read = "ask"
# write = "ask"

[security.kitty_graphics]
# files accepts "ask", "all", "*", "allow", "deny", "no", or "none".
# It also controls temporary media when enabled below.
# files = "ask"
# temporary_media = false

[security.limits]
# Byte counts and nesting limits for terminal-owned protocol state.
# macro_storage_bytes = 6144
# macro_invocation_depth = 32
# udk_storage_bytes = 256
# decudk_payload_bytes = 2048
# drcs_payload_bytes = 65536
# xtgettcap_payload_bytes = 4096
# drcs_storage_bytes = 262144
# glyph_storage_bytes = 8388608
# kitty_graphics_payload_bytes = 33554432
# kitty_graphics_storage_bytes = 134217728
# inline_graphics_payload_bytes = 33554432
# inline_graphics_decoded_bytes = 134217728

[security.scripts.status]
# Scripts live in ~/.config/term41/scripts/<name>.lua.
# All permissions default to false.
# filesystem = true
# shell = false
# process_info = false
# resource_usage = false

[shell_integration]
# Off by default. When enabled, term41 sets up prompt and command markers
# (OSC 133) and working directory updates (OSC 7) in new default-shell sessions.
# Supports Bash, Zsh, Fish, PowerShell, and Nushell. The Nushell hook requires
# the osc133 and osc7 settings under $env.config.shell_integration.
# Shell startup files load as usual.
# hooks = false
# Notify when a command finishes while this window is unfocused.
# notify_on_finish = true

[command_editor]
# Edit directly at the shell prompt using term41's editing keys and completions.
# Off by default. Enabling this installs token-based prompt hooks for Bash,
# Zsh, Fish, and PowerShell in new default-shell sessions. Other prompt markers
# can still drive shell integration but cannot enable the command editor.
# The token helps identify the configured shell's prompt. It is readable by
# other processes running as the same user and does not isolate those processes.
# The shell must use its normal insertion/Emacs bindings for arrows and Delete.
# enabled = true
# Vim bindings are handled by term41; keep the shell's own Vi mode disabled.
# vim_mode = false
# completions = ["cargo", "git", "rg"]
# JSON files with command-specific subcommand and argument completions.
# Example files live in resources/completions.
# completion_files = ["~/.config/term41/completions/cargo.json"]
# Extra binary directories to scan for command-name completion. By default,
# these are merged with term41's platform/user tool directory list.
# binary_dirs = ["~/project/bin"]
# Set merge_extra_dirs = false to replace the default binary_dirs list instead.
# merge_extra_dirs = true
# Opt in to read-only shell history discovery through shellhist41.
# deep_history_integration = false
# Maximum entries loaded into the command editor history list.
# max_history = 200
# Maximum persisted command-editor entries retained per working directory.
# Recall can fill remaining slots from global history, including older
# commands from the current directory.
# max_persistent_history_per_dir = 200

[colors.status_line]
# By default, the foreground follows the application's foreground. The background
# blends 75% of the application's background with 25% of the status foreground.
# Set either color to keep it fixed.
# foreground = "#d8dee9"
# background = "#3b4252"

# Either form is accepted:
# [colors]
# cursor = "#88c0d0"
#
# [colors.cursor]
# cursor = "#88c0d0"
# text = "#2e3440"

```

Notes:

- `keybindings` replaces the default binding set rather than merging with it.

- Unbound actions can still be listed in `keybindings` and appear in the command palette.
  Shell-integration jump actions include `JumpToPreviousFailed`, `JumpToPreviousCommand`, and
  `JumpToPreviousSuccessful`.

- Running `term41` again opens a window in the running term41 process. The shell or command in that
  window uses the launcher's working directory and environment. The launcher returns once the master
  opens the window. To start using a newly installed version, close all existing term41 windows and
  then launch it again.

- Use `Ctrl+Shift+N` or choose `Open new window` in the command palette to start a new shell in a
  separate window. Closing a window closes only its tabs. Term41 exits after the last window closes
  unless another launch is already waiting to open a window. The keybinding action is `OpenWindow`;
  `OpenNewWindow` still works in existing configs.

- Drag a tab along its tab bar to reorder it, or drop it on another term41 window's tab bar to move
  it there. The receiving tab bar opens a gap where the tab will land. Elsewhere, a thumbnail
  follows the pointer while you drag the tab out into a new window. On Wayland, the compositor must
  confirm the drop. You can also choose `Move Tab to New Window` from the tab context menu or
  command palette, or choose `Move Tab to Window` from the palette to pick a destination with the
  arrow keys and Enter, or by clicking a window. Moving a tab keeps its running session and closes
  the source window if it was the last tab.

- `status_line = "indicator"` enables the emulator-owned DEC indicator line by default; when UDKs
  are enabled, it also shows UDK status and programmed key badges such as `[F6]`.

- `security.features.macros` and `security.features.udks` can be `"all"` or omitted/default-denied.

- `security.clipboard.read` and `security.clipboard.write` default to `"ask"`;
  `"allow"`/`"all"`/`"*"` skips the prompt, while `"deny"`/`"no"`/`"none"` blocks OSC 52 and OSC
  5522 access.

- `security.kitty_graphics.files` defaults to `"ask"` for Kitty graphics `t=f` local-file payload
  reads. Ask mode shows the requested path in the trusted permission modal; deny mode rejects the
  image request.

- `security.kitty_graphics.temporary_media` defaults to `false`. Set it to `true` only for trusted
  programs. It extends the `files` policy to temporary images (`t=t`) and shared memory (`t=s`),
  including queries. Successful decoding removes the temporary file or POSIX shared memory name.
  Windows closes its view of a named mapping. If decoding fails, the sender must clean up the
  source. Keep `files = "ask"` to review each request.

  Use a single shared memory name with no directory components. Windows needs an explicit byte
  length (`S`) for compressed or encoded mappings. Temporary files must contain
  `tty-graphics-protocol` in the filename and be directly in `/tmp` on Linux, the system temporary
  directory on Windows, or either directory on macOS. On Windows, use the same directory spelling
  and case as `std::env::temp_dir()` in term41. Symlinks are rejected. On Unix, temporary files must
  belong to the current user and have one link. Another process running as the same user can replace
  a name between the final check and removal.

- `[security.limits]` settings live-reload for new protocol actions. They control how much
  macro/UDK/DRCS/kitty graphics state term41 accepts or retains.

- Lua scripts are discovered from `scripts/*.lua` next to `config.toml`. Each script runs in a
  separate process and can `require("terminal")` to read the active tab title/cwd and set the
  current tab title or indicator status text. Limits apply per script. Each window starts its own
  workers for the installed scripts.

- `[security.scripts.<script_name>]` controls which optional libraries a script receives. The
  default sandbox has only basic string/table/math/utf8 support plus `require("terminal")`. The Lua
  instruction limit applies to interpreted Lua code. The terminal stops a script worker if it does
  not respond within three seconds, including when a native call blocks.

- `[shell_integration] notify_on_finish = true` sends a desktop notification when a command finishes
  while its window is unfocused. Switching tabs in the same window does not count. Notifications
  omit command text and include the exit status when available. Set `notify_on_finish = false` to
  turn them off.

  term41 detects commands launched directly and commands reported by its Bash, Zsh, Fish, and
  PowerShell hooks. Hooks report when the shell returns to the prompt, even if a job continues in
  the background. If one batch of output reports several completions, only the last one triggers a
  notification. On Unix without these hooks, term41 checks every half second while the window is
  unfocused. It notifies when the shell regains the foreground from a job. This can miss short jobs
  and shell builtins, and suspending a job can also trigger a notification. On Windows, enable the
  PowerShell hook for interactive commands.

- `[shell_integration] hooks = true` opts in to runtime shell hooks for the default spawned shell.
  The hooks emit OSC 133 `A`, `B`, `C`, and `D` markers for prompt start, command start, output
  start, and output end, plus OSC 7 current-directory updates before each prompt. The install is
  per-child-process and temporary; term41 logs a warning when it cannot identify the shell or has no
  hook implementation for it.

  For a prompt authenticated by the hook, jumps to successful or failed commands use the same
  verified exit status as the gutter. Without a verified finish, the result stays unknown. Jumps
  still use ordinary shell integration exit reports for other prompts.

  Once the hook reports that execution has started, extra command, output, or finish markers from
  other integrations cannot change the command's timing or output boundaries. A nested shell can
  start a separate block with its own prompt. If another integration reports a finish followed by a
  prompt before the hook runs, term41 can still match the hook's finish to the previous command
  until the new command starts.

  On Windows, PowerShell loads the term41 hook as a `.ps1` file. An effective execution policy of
  `Restricted` blocks it. PowerShell still opens an interactive prompt, but term41's hooks and
  command editor are unavailable in that session. Term41 does not change the policy. To check it,
  run `Get-ExecutionPolicy` (effective policy) or `Get-ExecutionPolicy -List` (all scopes). To stop
  term41 from attempting to load the hook, set both `[shell_integration] hooks = false` and
  `[command_editor] enabled = false`, then open a new session. This does not affect any separate
  errors PowerShell reports for its own profile scripts.

  If the system `zshenv` unconditionally changes `ZDOTDIR`, Zsh can skip term41's startup wrapper.
  Add this to the end of the `.zshrc` that Zsh loads in that directory:

  ```zsh
  if [[ -n ${TERM41_ZSH_HOOK:-} ]]; then
    builtin source -- "$TERM41_ZSH_HOOK"
  fi
  ```

- `[command_editor]` enables inline shell editing. It uses ordinary Left/Right and Backspace keys,
  text input, and bracketed paste. The shell holds and draws the live command line. There is no
  editor box or reserved editor area. `Ctrl+Shift+D` toggles term41's editing for the runtime
  session without rewriting the config file.

  Editing starts at an empty prompt identified by OSC 133 / OSC 633 markers. Enabling
  `command_editor` in the config also enables the existing basic lifecycle hooks for newly spawned
  default shells. No shell-specific buffer replacement or query hooks are installed. If a prompt
  already contains input when you enable editing, term41 waits for the next empty prompt. Disabling
  it leaves the current command in the shell.

  Use the shell's normal insertion/Emacs keymap with standard arrows and Backspace. Set
  `vim_mode = true` for term41's Vim bindings rather than enabling the shell's own Vi mode. Custom
  bindings for the generated keys can change how the shell interprets edits. An unhandled key that
  reaches the shell hands editing back to it until the next empty prompt; `Ctrl+L` can redraw
  without ending term41 editing. The editor can insert Unicode text and use bracketed paste for
  multiline input. When term41 cannot safely replay an edit, it passes standard navigation and
  editing keys, such as arrows, Backspace, and Tab, to the shell. It rejects local-only edits, such
  as term41 Vim commands, if it cannot replay them. If an edit queued during a clipboard read needs
  a handoff, term41 normally cancels that edit and the remaining queued edits. If Escape cancels a
  draft through the shell, only the remaining queued edits are dropped. Term41 does not save a local
  history entry after handing off a line. Running commands and alternate-screen applications receive
  normal terminal input.

  When Bash has a nonempty `HISTIGNORE`, term41 skips all new editor history entries, both in memory
  and on disk, even if Bash saves some of those commands. Term41 also skips recording when Bash
  cannot report this setting at execution time (for example, with `promptvars` disabled).

  For Zsh, term41 skips all new editor history entries if it detects `HIST_IGNORE_SPACE`,
  `HIST_NO_FUNCTIONS`, or `HIST_NO_STORE` at the prompt or before the command executes. The same
  applies to a nonempty `HISTORY_IGNORE`, a `zshaddhistory` function, or a nonempty
  `zshaddhistory_functions` list. Zsh applies its options, patterns, and hooks as usual. Term41
  cannot tell which commands Zsh rejected or kept only in memory, so it skips recording when it
  cannot confirm that recording is allowed.

  For PowerShell, term41 does not record new editor history entries, even for ordinary commands.
  PSReadLine does not report a per-command history decision to the integration hook, so term41
  cannot tell whether its built-in sensitive-data filter or a custom `AddToHistoryHandler` rejected
  a command or kept it in memory only. The hook does not call or replace the handler. This also
  applies if PSReadLine is unavailable.

  These restrictions do not change the shell's history, optional read-only history discovery, or
  previously recorded term41 entries.

  When Bash or Zsh sets `HISTFILE` to `/dev/null`, a symlink to it, or another path that resolves to
  the same file, term41 disables editor history recording and discovery for that shell, even if an
  Atuin session is active.

  It keeps keyboard handling unchanged while disabled, uses Up/Down for its own command history
  while active, and completes prefixes from recent history, configured words, executable commands
  discovered from the window's launch `PATH` plus `[command_editor]` `binary_dirs`, JSON command
  completion files, and paths relative to the shell's current directory. When the prompt reports
  both its logical and physical directory, term41 uses the physical directory for filesystem lookups
  and keeps the logical path for display. JSON completion files are configured with
  `completion_files = ["~/.config/term41/completions/cargo.json"]` and may contain one command
  object, a list of command objects, or `{ "commands": [...] }`. Each command object uses `command`
  and `subcommands`; subcommands may be an array like
  `{ "name": "build", "arguments": ["--release"] }` or a map like `{ "build": ["--release"] }`. The
  default binary-dir list is platform-based and includes common user tool directories such as
  `~/.cargo/bin` and the `dirs` crate's per-user executable directory, usually `~/.local/bin` on
  Linux. User-supplied `binary_dirs` are merged into that list by default; set
  `merge_extra_dirs = false` to make `binary_dirs` replace the default list. Each executable scan
  checks a 750 ms deadline between filesystem operations and allows 100,000 directories and entries
  combined and 4 MiB of names, paths, and comparison keys. If a scan runs out of time or space, only
  fully scanned directories contribute suggestions. A single filesystem call can take longer. A
  consistently slow directory can prevent later directories from appearing in completions.

  Set `deep_history_integration = true` to let `shellhist41` attempt read-only discovery of the
  active shell history and merge those entries into editor history navigation and completion. For
  Up/Down recall, term41 reserves up to half of `max_history` (rounded down) for the most recent
  eligible commands found only in shell history. In-session commands still come first, followed by
  persistent history for the current directory, persistent global fallback, and then shell-only
  commands. Duplicate commands appear once, and either source can fill slots the other leaves
  unused. Shell history discovery supports Bash, Zsh, Fish, PowerShell/PowerShell Core, and active
  Atuin sessions. Bash, Zsh, and PowerShell hooks report their current history file and whether
  native history is disabled. Bash writes timestamps before commands, not after them. In a shared
  history file, unstamped commands and continuation lines can look identical; the current shell's
  settings do not tell term41 how other shells wrote the file. Term41 uses the next timestamp as the
  record boundary; it cannot recover any missing boundaries between two timestamps. After the last
  timestamp, it skips a multiline tail rather than guessing where commands end. This can omit a
  genuine final multiline entry. A newline-terminated, single-line tail is still eligible when the
  shell reports timestamped or line-based history. When Bash's `HISTTIMEFORMAT` is unset, term41
  skips unstamped history but can still import older records bounded by two timestamps. In
  timestamped and unframed Bash files, term41 tracks here-documents and shell quotes so lines in
  their contents that look like timestamps do not split a record. Term41 only offers entries from
  the last 4 MiB. To recover context at the first full line of that tail, it scans up to 64 MiB from
  the start of the file. It skips the file when reaching that line would exceed the scan limit or
  the scan encounters a line longer than 8 MiB. Set `HISTTIMEFORMAT` in every Bash session that
  writes to the file for consistent timestamp boundaries.

  Discovered commands are offered only where a shell command can start, so they do not pollute
  normal argument completion. For history completions, Tab accepts the next whitespace-delimited
  token or path element, while Right accepts the full visible history item. When a filesystem path
  has multiple matches, Tab cycles the ghost candidate and Right accepts the active one; ambiguous
  completions show up to five ranked matches near the shell cursor, and Up/Down rotates the active
  match while the list is visible. Command-name and whole-command history candidates also include
  fuzzy matches after prefix matches; fuzzy matches never create ghost text and require explicit
  Up/Down selection before Tab or Right accepts them. Suggestions appear at the live shell cursor.
  The shell handles wrapping, multi-line layout, and any shell syntax highlighting. Up/Down move
  between input lines when possible. In hooked Bash 5.2 or newer, term41 can also cycle past
  multiline history entries and restore the draft at its original cursor. This requires bracketed
  paste and the standard Readline Emacs bindings for `Ctrl+A`, `Ctrl+K`, `Ctrl+X Ctrl+X`, and
  `Ctrl+L`. The hook checks these at each prompt without rebinding any keys. If the check fails,
  term41 omits multiline and tabbed Bash entries from inline history and completion. An unsupported
  Up/Down edit leaves the live multiline draft unchanged; use the shell's history search (`Ctrl+R`)
  or toggle off inline editing for native history. Bindings changed by custom widgets while the same
  prompt is active are not rechecked until the next prompt.

  In Fish, drafts unrelated to literal abbreviations keep inline editing and history. When a draft
  may match an abbreviation and you type a separator that can expand it, Fish takes over editing and
  completion until the next prompt. For example, with `ll` configured, `echo hi` stays in the
  editor, while typing `ll` then Space hands the draft to Fish. Term41 checks for possible literal
  names throughout the draft without parsing Fish syntax, so it can hand off even if Fish would not
  expand the name at that cursor position. The hook reports a bounded list of supported ASCII
  trigger names, without their expansions. Regex abbreviations, unsupported definitions, or an
  oversized list make Term41 treat any draft as a possible match. When Fish history is enabled, Fish
  records commands that may expand on submission in its native history. They can be recalled through
  deep history integration. The hook checks definitions at each new prompt and recognizes Fish's
  standard abbreviation-expanding bindings.

  Mouse drag uses normal terminal selection, including command text. Copy and right-click copy the
  selected terminal text. Paste, middle-click primary selection paste, and right-click paste apply
  through term41 while inline editing is active. Path completion understands single- and
  double-quoted arguments and escapes spaces for unquoted paths.

  A paste into the editor may leave at most 64 KiB in the draft. The limit counts the draft bytes
  that remain after replacing any selection, plus the pasted bytes before newline normalization. If
  the paste is too large, the draft stays as it was and queued input, including Enter to submit the
  command, is canceled.

  The command palette supports argument-bearing commands whose labels end in `:`. Text after the
  colon is treated as the argument; for example, `Open new window in dir: Documents` launches a new
  window with `Documents` resolved relative to the active session's current directory, and
  `Open new tab in dir: Documents` does the same for a new tab in the current window. Both use the
  local foreground process directory when available, then the physical directory captured by the
  shell hook. Older hooks can supply a local directory URI at an authenticated prompt. If these
  paths are unavailable, term41 tries the session's launch directory and then the home directory.
  Tab fills the currently highlighted palette row into the palette input, and Enter on an
  argument-bearing row without an argument fills the `: ` prompt instead of running an empty
  argument.

  It supports common readline-style editing keys: `Ctrl+A/E`, `Ctrl+D`, `Alt+B/F`, `Ctrl+W`,
  `Alt+Backspace`, `Alt+D`, `Ctrl+K/U`, and `Ctrl+Y`; `Ctrl+Left/Right` and `Ctrl+Backspace/Delete`
  are also accepted. In the default editing mode, `Ctrl+_` undoes, `Ctrl+Shift+Z` redoes, and
  `Ctrl+R` goes to the shell's history search. Escape clears the current input. For multiline or
  non-ASCII drafts, Escape uses the shell's `Ctrl+C` cancellation and hands back control until the
  next empty prompt; it does not submit the draft. Multiline paste, `Shift+Enter` to insert a
  newline, and literal tabs require the shell to enable bracketed paste. Without it, the editor
  rejects these edits because the shell can treat a newline as Enter. Plain Enter submits the
  command already in the shell. `Ctrl+C` cancels the shell input, and `Ctrl+D` at an empty non-Vim
  prompt sends EOF. Set `vim_mode = true` to start in normal mode with mostly-vim emulation. I've
  probably missed just enough commands you use to annoy you, but it's everything I use so I don't
  know it. File a bug if you want more emulation!

- In Lua scripts, `terminal.set_status_text(text)` replaces the status line text.
  `terminal.append_status_text(text)` adds text in the available space without removing built-in
  information. Pass `nil` to either function to clear that script's status text. See
  `examples/sys_info.lua` for an example that appends Linux CPU and memory usage.

</details>

## License

term41 is released into the public domain under [The Unlicense](LICENSE).

The embedded Fairfax HD font is distributed under the SIL Open Font License; see
[`resources/fonts/FairfaxHD-OFL.txt`](font41/resources/fonts/FairfaxHD-OFL.txt).
