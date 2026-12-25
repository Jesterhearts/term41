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
mixed writes with custom data or images use the display's BIG-REQUESTS limit for representations
above 240 KiB. Writes that cannot fit in one request fall back to HTML with optional text, then PNG,
then plain text. A custom-only write above that limit fails. On Windows, mixed image writes include
both the original PNG with transparency and a legacy bitmap (`CF_DIB`) without transparency. The
primary selection uses `xclip` for additional X11 read targets and retains the text, HTML or PNG
write fallback. Listing formats does not prompt for access.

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
<summary><strong>Configuration</strong></summary>

See [Configure term41](CONFIGURATION.md) for setup instructions, examples and troubleshooting.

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

To apply unconfirmed limits manually, choose `Apply history limits` (`ApplyHistoryLimits`) in the
command palette. Review the values from the last successfully loaded file. Enter discards older
history and Escape cancels. Approval applies to this process and can trim the shared history
database. On macOS you may need to repeat this after restarting.

Choose `Clear history entries...` in the command palette to delete individual commands from
persistent history. The picker starts with the 4,000 newest distinct command and directory pairs.
Type a filter to search all retained entries, including older ones. The picker shows up to 4,000 of
the best matches. Narrow the filter or repeat the deletion if more matches remain. Enter opens a
confirmation for the listed results. Confirming removes all saved occurrences of each listed command
in its exact directory. Matches outside the list and the shell's own history remain unchanged.

Relative `background_image` and `command_editor.completion_files` paths are resolved from the first
launcher's working directory. Use absolute or home-relative paths to make them work from desktop
shortcuts as well.

A completion catalog keeps its last valid entries if it cannot be read or parsed. To remove those
entries, remove the file from `completion_files` or replace its contents with `[]`.

Some individual settings accept invalid values by using their field defaults. Run with `warn` level
logging to see parsing issues.

### Shortcuts and window behavior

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

- Choose `Quit application` in the command palette to close all windows in the current process. You
  can cancel during review before term41 closes the windows. The keybinding action is
  `QuitApplication`. Windows running in separate processes stay open.

- Drag a tab along its tab bar to reorder it, or drop it on another term41 window's tab bar to move
  it there. The receiving tab bar opens a gap where the tab will land. Elsewhere, a thumbnail
  follows the pointer while you drag the tab out into a new window. On Wayland, dropping outside
  term41 windows opens a new window once the compositor starts the drag; compositors that handle
  Escape without sending the key to term41 may treat that cancellation the same as dropping outside
  a window. You can also choose `Move Tab to New Window` from the tab context menu or command
  palette, or choose `Move Tab to Window` from the palette to pick a destination with the arrow keys
  and Enter, or by clicking a window. Moving a tab keeps its running session and closes the source
  window if it was the last tab.

### Status line and permissions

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

### Shell integration and command editing

  If the system `zshenv` unconditionally changes `ZDOTDIR`, Zsh can skip term41's startup wrapper.
  Add this to the end of the `.zshrc` that Zsh loads in that directory:

  ```zsh
  if [[ -n ${TERM41_ZSH_HOOK:-} ]]; then
    builtin source -- "$TERM41_ZSH_HOOK"
  fi
  ```

</details>

## License

term41 is released into the public domain under [The Unlicense](LICENSE).

The embedded Fairfax HD font is distributed under the SIL Open Font License; see
[`resources/fonts/FairfaxHD-OFL.txt`](font41/resources/fonts/FairfaxHD-OFL.txt).
