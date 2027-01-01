<p align="center">
  <img src="resources/icon.svg" alt="term41 icon" width="160" />
</p>

# term41

<p align="center">
  <img src="resources/demo.png" alt="term41 demo image" />
</p>

A GPU-accelerated terminal emulator written in Rust. It features fast startup times (target \<100ms
TTFP on my machine) and responsive handling (target \<1 frame of delay even under heavy load).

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

The desktop app supports:

- GPU and software rendering, Unicode shaping, fallback fonts, and color emoji
- Tabs and split panes that you can move between windows in the same process, literal and regex
  scrollback search, bookmarks, hyperlinks, and output recording
- Shell integration with prompt navigation, command status, and completion notifications
- An optional command editor with history, completions, and Vim bindings
- Sixel, Kitty graphics, and iTerm2 inline images, plus image and video wallpapers
- DEC/VT screen controls, status lines, downloadable fonts, and opt-in macros and user-defined keys
- A command palette, live configuration reloads, and Lua scripts for titles and status lines

See the [changelog](CHANGELOG.md) for features in each release and the
[feature comparison](COMPARISON.md) for how term41 compares to other major terminal emulators. The
separate [browser demo](web41/) runs local examples and supports mouse selection and copying.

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

| Area                                           | Status      | Notes                                                                                                                        |
| ---------------------------------------------- | ----------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Kitty file transfer (OSC 5113)                 | Partial     | Regular files and directory archives use the iTerm2 approval and save dialog. No uploads or automatic extraction.            |
| Kitty keyboard protocol                        | Supported   | Per-screen mode stacks, alternate keys, press/repeat/release events, associated text, IME commits, and 7-bit/8-bit controls. |
| Kitty graphics direct payloads                 | Supported   | RGB, RGBA, PNG, zlib compression, chunking, transmit, transmit-and-display, and placement.                                   |
| Kitty graphics file payloads (`t=f`)           | Supported   | File media with byte range support, subject to the file access policy.                                                       |
| Kitty graphics placement model                 | Supported   | Image IDs, image numbers, placement IDs, relative placements, cell offsets, z-index, and expanded delete selectors.          |
| Kitty graphics Unicode placeholders            | Supported   | `U=1` virtual placements render from `U+10EEEE` placeholder cells with row/column/image-id combining marks.                  |
| Kitty graphics animation actions               | Supported   | Frame upload/editing, composition, deletion, client-driven selection, and timed playback with loading mode and loop limits.  |
| Kitty text sizing protocol                     | Supported   | OSC 66 on the main display: explicit widths, integer and fractional scales, and alignment.                                   |
| Kitty graphics shared memory (`t=s`)           | Opt-in      | POSIX shared memory on Linux and macOS, named mappings on Windows.                                                           |
| Kitty graphics temporary-file payloads (`t=t`) | Opt-in      | Requires a file in a temporary directory with `tty-graphics-protocol` in its name.                                           |
| Kitty clipboard (OSC 5522)                     | Partial     | MIME queries, multiple formats, chunked transfers and paste events. Uses the OSC 52 permissions.                             |
| Kitty mouse pointer shapes                     | Supported   | OSC 22 supports assignment, push, pop and queries. Each screen holds up to 16 shapes.                                        |
| Kitty color control (OSC 21)                   | Supported   | Ordered queries, updates, resets, named colors, alpha, visual bell, and seven background opacity rules.                      |
| Kitty color stack (OSC 30001/30101)            | Supported   | Shares ten slots with xterm push, pop, and report (CSI # P/Q/R).                                                             |
| Kitty drag and drop (OSC 72, DnD)              | Unsupported | Bidirectional `OSC 72` drag-and-drop protocol for files, text, and binary data in terminal apps.                             |

OSC 21 accepts up to 64 KiB and processes the first 1024 fields in order. For example,
`printf '\e]21;transparent_background_color1=#ff0000@0.5\e\\'` makes red cell backgrounds half
transparent. On opaque windows they blend with the wallpaper or black. On translucent windows (both
GPU and software) the compositor sees the requested alpha instead, falling back to opaque colors
when the surface cannot preserve alpha. Omit `@0.5` to use window opacity, reported as `@-1`. Send
the key without `=` to clear the rule. Term41 also honors and reports alpha on indexed colors, text,
selections, cursors, and the visual bell.

The color stack preserves runtime overrides so inherited colors follow theme reloads. A push at
depth ten drops the oldest entry. A hard reset clears the stack. `CSI # R` replies with
`CSI ? index;depth # Q`, using xterm's private prefix and kitty's zero-based index.

For a directory download, send the root directory first and finish the session to receive a single
`.tar` file. Include the parent directories. The archive supports up to 128 entries under one root,
with paths of up to 100 bytes. Hard links can reference regular files in the archive. Relative
symbolic links can reference a regular file in the same directory by file ID. External targets,
absolute links and incomplete transfers are rejected. The download limit includes archive padding.
The archive uses private permissions and discards remote ownership and timestamps.

For Kitty clipboard (OSC 5522), Wayland data control and the in-memory clipboard support arbitrary
MIME formats. The system clipboard on Linux, macOS, and Windows also supports mixed writes and MIME
target discovery, though native applications may use platform-specific names that term41 cannot map.
On X11, mixed writes with custom data or images use the display's `BIG-REQUESTS` limit for
representations above 240 KiB; writes that cannot fit in one request fall back to HTML with optional
text, then PNG, then plain text, and a custom-only write above that limit fails. On Windows, mixed
image writes include both the original PNG with transparency and a legacy bitmap (`CF_DIB`) without
transparency. The primary selection reads additional X11 targets directly over X11 and keeps the
text, HTML, or PNG write fallback.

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

| Area                                            | Status      | Notes                                                                                                           |
| ----------------------------------------------- | ----------- | --------------------------------------------------------------------------------------------------------------- |
| OSC 0 / OSC 1 / OSC 2 titles                    | Supported   | OSC 1 stores the icon name, OSC 2 sets the window title, and OSC 0 sets both.                                   |
| OSC 4 / OSC 10 / OSC 11 / OSC 12 colors         | Supported   | Indexed, default, and cursor color queries, updates, and xterm-compatible resets.                               |
| OSC 7 current directory                         | Supported   | Stored as untrusted metadata.                                                                                   |
| OSC 8 hyperlinks                                | Supported   | Hyperlinks attach to terminal cells.                                                                            |
| OSC 52 clipboard                                | Supported   | Read/write requests are policy-gated and default to asking.                                                     |
| Bracketed paste                                 | Supported   | xterm-compatible paste wrapping.                                                                                |
| Focus reporting                                 | Supported   | Standard focus in/out reporting.                                                                                |
| Visibility reports                              | Supported   | `CSI ? 998 n` queries tab visibility; mode `?2033` subscribes to changes.                                       |
| xterm mouse protocols                           | Supported   | Legacy, UTF-8, SGR, URXVT, and SGR-Pixels (`?1016`) encodings.                                                  |
| Shift-modified mouse events (`XTSHIFTESCAPE`)   | Supported   | `CSI > 1 s` requests Shift clicks, drags, and wheel events when `allow_shift_escape` permits it.                |
| xterm `modifyOtherKeys`                         | Supported   | Levels 0, 1, and 2 in legacy keyboard mode. Kitty encoding takes priority.                                      |
| Reverse wrap (`?45`, `?1045`)                   | Supported   | With autowrap on, `?45` crosses soft breaks. `?1045` also crosses hard breaks.                                  |
| Window and cell size reports                    | Supported   | `CSI 18 t` reports the grid. `CSI 19 t` reports monitor capacity in cells when available.                       |
| XTVERSION-style reports                         | Supported   | Coarse terminal version reporting.                                                                              |
| Synchronized output (`DECSET 2026`)             | Supported   | Buffered painting during synchronized update windows.                                                           |
| Grapheme mode (`DECSET 2027`)                   | Supported   | Apps can opt into Unicode grapheme clustering with deterministic cell widths.                                   |
| In-band resize (`DECSET 2048`)                  | Supported   | Reports the main text area in cells and pixels on enable and resize.                                            |
| OSC 133 shell integration                       | Supported   | Prompt, command, output, and exit-status marks.                                                                 |
| OSC 633 shell integration                       | Supported   | VS Code-compatible safe subset mapped into the prompt model.                                                    |
| Policy-filtered capability reporting            | Supported   | XTGETTCAP reports implemented special-key, color, styling, and coarse terminal-name capabilities.               |
| Light/dark mode reports                         | Supported   | `CSI ? 996 n` queries the preference; mode `?2031` subscribes to configured palette changes.                    |
| Progress and program status                     | Supported   | `OSC 9;4` progress and `OSC 7501` program status appear in each tab header.                                     |
| Host-triggered desktop notifications            | Opt-in      | OSC 9, 99 and 777 require `security.features.notifications = true`.                                             |
| Host-driven tabs/windows/panes/session routing  | Unplanned   | Local UI and input routing are not controlled by escape sequences.                                              |
| Arbitrary region styling extensions             | Unplanned   | Retroactive host styling makes spoofing and text ownership harder to reason about.                              |
| Rich non-text clipboard data                    | Partial     | Multiple MIME types, subject to native clipboard limits.                                                        |
| Hierarchical context signalling (OSC 3008, HCS) | Unsupported | `UAPI.15` (`OSC 3008`) nested shell, privilege, container, and remote context markers emitted by systemd tools. |
| Program resume (OSC 7577)                       | Unsupported | `OSC 7577` lets programs register token-authenticated (`OSC7577_TOKEN`) resume commands for terminal restarts.  |
| Cell alternative text (OSC 3120, CAT)           | Unsupported | Draft `OSC 3120` accessibility protocol for attaching UTF-8 alt text to cells for graphics and diagrams.        |
| Glyph Protocol                                  | Partial     | APC `25a1`: negotiate, query, register and clear `glyf`, `colrv0` and `colrv1` glyphs.                          |

[Visibility reports](https://rockorager.dev/misc/visibility-reports/) use `CSI ? 999 ; 2 n` for a
hidden tab and `CSI ? 999 ; 1 n` for a potentially visible tab. Background tabs are hidden. The
selected tab is potentially visible unless the window system reports that the window is hidden,
minimized, or fully covered. On Wayland, winit does not expose that window state, so reports track
tab selection only. On X11, minimizing an already unfocused window may go undetected until another
window event arrives.

[Grapheme mode](https://github.com/contour-terminal/terminal-unicode-core) is off by default. Apps
can query it with `CSI ? 2027 $ p`, enable it with `CSI ? 2027 h`, and restore the usual text
handling with `CSI ? 2027 l`. While enabled, it takes precedence over the `[compatibility].emoji`
setting. Cell widths use deterministic Unicode rules and do not depend on the selected font. East
Asian Ambiguous characters, box-drawing and block characters, and Kitty Unicode placeholders occupy
one cell so cursor tracking and terminal artwork stay aligned. East Asian Wide and Fullwidth
characters and wide emoji clusters occupy two cells.

Tab headers show a spinner while work is running and a small bar when a percentage is available.
Paused, blocked, done, and error states have their own icons. Hover over a tab to see its reported
status and any message. A new `OSC 9;4` progress report can replace an earlier `OSC 7501` completion
or error in the tab. A later completion or error can still appear if the program leaves progress
set. On the main screen, term41 clears unfinished `OSC 9;4` progress when shell integration reports
a new prompt (`OSC 133;A` or `OSC 633;A`). Once the shell hook authenticates a prompt start, only a
fresh authenticated prompt clears unfinished activity. Redraws and ordinary nested shell prompts
preserve it.

</details>

### Installing

Releases are source-only. To build and install from the GitHub tag into your Cargo binary directory:

```sh
cargo install --git https://github.com/Jesterhearts/term41.git --tag 0.3.1 --locked term41
```

The default install enables OxideAV-backed GIF/video decoding, Vulkan rendering, and Wayland
data-control clipboard support. For software rendering without `renderer-hw41`, `wgpu`, or the other
default features, use:

```sh
cargo install --git https://github.com/Jesterhearts/term41.git --tag 0.3.1 --locked --no-default-features term41
```

New versions match only running term41 processes of the same version when opening additional
windows. After upgrading while an older version is still open, launching the new version starts a
separate process for the new version instead of opening a window in the older process. If term41
cannot locate a matching launcher, it opens an individual window.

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

For a Windows Start menu shortcut and a per-user `terminal://` handler, run
`.\scripts\install_desktop_assets.ps1` in PowerShell. Use `-Launcher PATH` to select
`term41-desktop.exe` or `-Uninstall` to remove the registration and shortcut.

On macOS, run `sh scripts/install_macos.sh` with Xcode command line tools installed. It builds a
local app in `~/Applications`, copies the installed `term41` binary and registers `terminal://`.
Pass an executable path to select a build. Run the script again after upgrades or use `--uninstall`
to remove the app.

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

## Command Line

`term41 [--] [COMMAND [ARG ...]]` starts a shell by default or launches a program with the specified
arguments. Use `--` to stop term41 from interpreting the first argument as an option.

`term41 --about` prints a terminal feature summary (with inline icon, scaled title, embedded APC
`25a1` row icons, and color swatches on interactive terminals that support term41's protocols and
are wide enough for the layout, or plain text when redirected, narrow, non-VT, or `NO_COLOR` is
set). On terminals that do not implement APC `25a1`, the four row icons will not render.

When you specify a command, term41 displays it once before the first output or prompt. For example,
`term41 sleep 3` displays `sleep 3` while the program waits. Arguments are visible in scrollback, so
avoid passing secrets on the command line. Starting the default shell adds no command line.

Each explicit command runs in a dedicated term41 process, with or without `--`. Default shell
launches can still share a process. You can move tabs only between windows in the same process.

`term41 terminal:///tmp/my%20project` opens the default shell in `/tmp/my project`. Use an absolute
local directory with an empty host or `localhost`. On Windows, use `terminal:///C:/Projects`.
`terminal://` alone opens the shell in the usual working directory. A URI cannot specify a command,
query, fragment, or extra arguments. Use `--` before a command whose name starts with `terminal:`.

On Windows, direct launches with a bare program name (such as `tool.exe`) search only `PATH`. The
current directory is not searched implicitly. To run an executable from the directory you invoked
term41 from, use an explicit relative path: `term41 .\tool.exe`.

`term41 --cmd COMMAND_STRING` runs one nonempty shell command in a dedicated term41 process. On
Linux and macOS, it uses `/bin/sh -c`. For example, `term41 --cmd 'pwd && ls'`. Only use trusted
command strings. Use `term41 -- PROGRAM ARG ...` for literal arguments.

On Windows, it runs the command string using the system `cmd.exe` with `/D /S /C`. Supply the whole
string as one nonempty CLI argument, preserving the quotes cmd should see. For example, from
PowerShell 7.3 or later in its default argument-passing mode:

```powershell
term41 --cmd 'type "source file.txt" > "copied file.txt"'
```

`--cmd` enables cmd shell syntax; pass only command strings you trust. Ordinary arguments are not
converted into a shell command string, and `.bat` and `.cmd` files cannot be launched directly. Use
`--cmd` with an explicit command string to run a batch file.

## Windows and Tabs

- Running `term41` with no command opens a new window in the running term41 process, using the
  launcher's working directory and environment. To switch to a newly installed version, close all
  existing term41 windows before launching it again.
- Press `Ctrl+Shift+N` or choose `Open new window` in the command palette (`Ctrl+Shift+P`) to open a
  new shell window. Closing a window closes only its tabs; term41 exits after the last window closes
  unless another launch is waiting to open one.
- Choose `Quit application` in the command palette to close all windows in the current process after
  a confirmation prompt. Windows running in separate processes stay open.
- Drag a tab along the tab bar to reorder it, drop it on another term41 window's tab bar to move it
  there, or drag it outside a window to open a new window. Moving a tab keeps its running sessions
  (including all split panes in the tab) and closes the source window if it was the last tab. On
  Wayland, dropping outside term41 windows opens a new window once the compositor starts the drag;
  compositors that handle Escape without sending it to term41 may treat canceling that way as
  dropping outside a window. You can also use `Move Tab to New Window` or `Move Tab to Window` from
  the tab context menu or command palette.
- Split the active pane side by side with `Ctrl+Shift+O` or top to bottom with `Ctrl+Shift+E`. Move
  focus between panes with `Ctrl+Alt+Left`/`Right`/`Up`/`Down` or by clicking a pane, resize with
  `Ctrl+Alt+Shift+Left`/`Right`/`Up`/`Down` or by dragging a divider, toggle pane zoom with
  `Ctrl+Shift+Z`, and close a single pane with `Alt+Shift+W`. You can also equalize pane sizes or
  move a pane into its own tab from the command palette (`Ctrl+Shift+P`). Each split pane keeps its
  own scrollback, gutter, and status line, and you can scroll an unfocused pane with the mouse wheel
  without moving keyboard focus.

## Security Model

Programs writing to a terminal, including remote programs over SSH, can send escape sequences that
go beyond drawing text. Without limits, those sequences can spoof output, inject input, fingerprint
your system, or read local data.

Because of this, term41 defaults to denying features that let a program either:

1. Place target-controlled content outside standard terminal text output.
1. Change emulator behavior or access local resources.

A sensitive feature stays off unless you enable it in `config.toml` or approve each request in a
terminal-owned dialog.

| Feature                                               | Default                  | Configuration key                             |
| ----------------------------------------------------- | ------------------------ | --------------------------------------------- |
| Clipboard read and write (OSC 52, 5522, 1337 `Copy`)  | Ask each time            | `[security.clipboard]` (`read`, `write`)      |
| Kitty graphics local files (`t=f`)                    | Ask each time            | `security.kitty_graphics.files`               |
| Kitty graphics temp files and shared memory (`t=t/s`) | Denied                   | `security.kitty_graphics.temporary_media`     |
| File downloads (iTerm2, Kitty OSC 5113)               | Ask and choose save path | Always requires approval                      |
| VT420 macros (`DECDMAC`, `DECINVM`)                   | Denied                   | `security.features.macros`                    |
| DEC user-defined keys (UDKs)                          | Denied                   | `security.features.udks`                      |
| Host window resize requests                           | Denied                   | `security.features.host_resize`               |
| Host desktop notifications (OSC 9, 99, 777)           | Denied                   | `security.features.notifications`             |
| Command text in completion notifications              | Off                      | `security.notifications.display_command_text` |
| Screen content checksums (`DECRQCRA`)                 | Denied                   | `security.features.screen_checksums`          |
| Lua script capabilities                               | Denied per script        | `[security.scripts.<name>]`                   |

### Opt-in protocol features

VT420 macros and DEC user-defined keys stay denied unless you set them to `"all"` under
`[security.features]`. This is a binary toggle between denying everything and allowing everything.
There is no reliable way to verify which process produced a given set of bytes on a PTY, so term41
cannot safely distinguish a trusted process from an untrusted one. If a reliable mechanism becomes
available, a per-process allowlist may be added.

Host window resize requests, host-triggered desktop notifications, and rectangular screen checksums
(`DECRQCRA`) are also off by default under `[security.features]`.

Host-controlled UI and external I/O surfaces are intentionally not implemented. This includes
printer and media-copy controls, profile switching, focus stealing, host-defined buttons, silent
file uploads or downloads, and host-driven tabs or windows.

### Clipboard access

OSC 52, OSC 5522, and OSC 1337 `Copy` all share the `[security.clipboard]` policy, which defaults to
`"ask"` for both reads and writes:

- **Single-request approval:** Approving a prompt authorizes only the single request that triggered
  it. Listing available formats in OSC 5522 does not prompt.
- **Foreground verification for reads:** Read approvals require a foreground process group that
  term41 can verify. If the platform or session cannot provide one, term41 cancels the read.
- **Size limits:** Limits apply even when access is set to `"allow"`. OSC 52 accepts up to 1 MiB of
  base64 text on writes (including whitespace) and 1 MiB of clipboard text before encoding on reads;
  larger writes are ignored, and larger reads return an empty reply and ring the bell. OSC 5522
  accepts up to 64 MiB of decoded data across up to 32 formats (including aliases).
- **Paste events (`CSI ? 5522 h`):** While active, a user paste sends a MIME list instead of the
  pasted text, even when bracketed paste is on. When term41 can verify the foreground process group
  and capture data, it includes a one-time password in the `OK` packet. For 10 seconds, the program
  can use that password with a nonempty `name` to read the captured data from the same selection.
  The default policy captures plain text only; explicitly allowing reads also captures rich text and
  binary formats. Later reads follow the normal read policy, term41 never stores reusable passwords,
  and if clipboard reads are denied, user pastes keep their normal behavior.

### File access and downloads

- **Kitty graphics local files (`t=f`):** Default to `"ask"`. The prompt shows the requested file
  path before term41 reads it.
- **Kitty temporary files (`t=t`) and shared memory (`t=s`):** Disabled by default
  (`security.kitty_graphics.temporary_media = false`). Enabling this option extends the `files`
  policy to temporary images and shared memory, including queries. A successful decode removes the
  temporary file or unlinks the POSIX shared memory name (on Windows, term41 closes its view of the
  named mapping); if decoding fails, the sender must clean up the source. Keep `files = "ask"` to
  review each request. Temporary files must be directly in the system temporary directory with
  `tty-graphics-protocol` in the filename, symlinks are rejected, and on Unix the file must belong
  to the current user with one link. Another process running as the same user can still replace a
  name between the final check and removal.
- **Downloads:** iTerm2 and Kitty OSC 5113 downloads always require user approval and a destination
  chosen in the system save dialog. Terminal output cannot read local files for upload or save a
  download silently.

### Lua scripts

Lua scripts placed in `scripts/*.lua` next to `config.toml` run in separate worker processes,
isolated from the main terminal process. By default, a script gets only basic Lua standard libraries
(`string`, `table`, `math`, `utf8`) plus `require("terminal")`.

Optional capabilities (`filesystem`, `shell`, `process_info`, and `resource_usage`) are off by
default and granted per script under `[security.scripts.<name>]`. Each worker enforces a Lua
instruction limit, a memory cap (see [Lua script limits](scripting41/README.md)), and a 3-second
response timeout that also stops blocked native calls.

### Parser bounds and stream safety

- **Input size limits:** Titles, directory reports, hyperlinks, and text sizing commands are capped
  at 16 KiB. Most other OSC metadata is capped at 128 KiB. Bulk image data uses the 32 MiB parser
  ceiling, and all unfinished Kitty downloads in a tab share `inline_graphics_payload_bytes` (32 MiB
  by default) for decoded file data. You can tune per-feature storage and payload budgets under
  `[security.limits]`.
- **Inactivity timeouts:** Unfinished OSC, APC, and DCS payloads are discarded after 30 seconds of
  inactivity. term41 still tracks the sequence terminator so leftover payload bytes cannot appear as
  ordinary text. Stalled Kitty file transfers also expire after 30 seconds.
- **Strict termination:** Only a complete string terminator commits a DCS operation. `CAN`, `SUB`,
  or an interrupting escape sequence discards the pending command without a reply. Canceling a known
  OSC command leaves unrelated multipart transfers intact.

## Configuration

Every setting in `config.toml` is optional. See [Configure term41](CONFIGURATION.md) for the full
setup guide, examples, and troubleshooting.

| Platform | Configuration file                                                                                       |
| -------- | -------------------------------------------------------------------------------------------------------- |
| Linux    | `$XDG_CONFIG_HOME/term41/config.toml`, or `~/.config/term41/config.toml` if `XDG_CONFIG_HOME` is not set |
| macOS    | `~/Library/Application Support/term41/config.toml`                                                       |
| Windows  | `%APPDATA%\term41\config.toml`                                                                           |

For example, put top-level settings above the first `[section]` heading:

```toml
dimensions = "120x40"
fonts = "JetBrains Mono, monospace"
font_size = 20.0
cursor_shape = "beam"

[shell_integration]
hooks = true
```

### How configuration works

- **Live reload and fallback:** Most settings reload automatically when you save `config.toml`. At
  startup, a missing or unreadable file falls back to built-in defaults. On reload, a read or parse
  error is logged and term41 keeps the last valid configuration until a later save succeeds. Run
  with `warn` logging to inspect ignored or invalid individual values.
- **History and scrollback protection:** Lowering `scrollback_lines`,
  `[command_editor].max_history`, or `[command_editor].max_persistent_history_per_dir` never trims
  existing tabs or saved history automatically on live reloads. Review and confirm pending limits
  with `Apply history limits` in the command palette.
- **Keybindings:** Setting `keybindings` replaces the default shortcuts by default. Set
  `merge_keybindings = true` to merge your entries with the defaults, and use `action = "None"` (or
  `"Unbind"`) to disable individual defaults. Unbound actions remain accessible from the command
  palette (`Ctrl+Shift+P`).
- **Lua scripts:** Put `.lua` files in a `scripts` directory next to `config.toml` to customize tab
  titles and the indicator status line with `require("terminal")`. Each window runs its own script
  workers; see [Lua script limits](scripting41/README.md) for resource caps.

### Configuration topics

- [Window size, fonts, and display](CONFIGURATION.md#window-size-fonts-and-display)
- [Split panes](CONFIGURATION.md#split-panes)
- [Colors and background images](CONFIGURATION.md#colors-and-background-images)
- [Cursor, bell, and mouse](CONFIGURATION.md#cursor-bell-and-mouse)
- [Keyboard shortcuts](CONFIGURATION.md#keyboard-shortcuts)
- [Shell prompts and notifications](CONFIGURATION.md#shell-prompts-and-notifications)
- [Command editing and completions](CONFIGURATION.md#command-editing-and-completions)
- [Scrollback and command history](CONFIGURATION.md#scrollback-and-command-history)
- [Permissions for programs and scripts](CONFIGURATION.md#permissions-for-programs-and-scripts)
- [Compatibility with other programs](CONFIGURATION.md#compatibility-with-other-programs)
- [Troubleshooting](CONFIGURATION.md#if-a-change-has-no-effect)

## License

term41 is released into the public domain under [The Unlicense](LICENSE).

The embedded Fairfax HD font is distributed under the SIL Open Font License; see
[`resources/fonts/FairfaxHD-OFL.txt`](font41/resources/fonts/FairfaxHD-OFL.txt).
