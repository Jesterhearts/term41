# Feature Comparison

This document compares **term41** (v0.3.1) against seven other major virtual terminal emulators
(VTEs): **Ghostty**, **Kitty**, **iTerm2**, **WezTerm**, **Alacritty**, **Foot**, and **Windows
Terminal** (`WinTerm`).

Terminal emulators evolve quickly. Entries reflect current upstream behavior as of December 2026 and
term41's implementation in this repository. Notes below each table explain partial support, platform
limits, and security defaults.

## Legend

- `Yes`: Supported out of the box or through standard configuration.
- `Opt-in`: Supported, but off by default or gated behind a per-request prompt.
- `Partial`: Subset of the feature or protocol, or limited to certain platforms.
- `No`: Not supported.
- `N/A`: Not applicable to that terminal's design or platform.

## Platforms, Architecture, and Rendering

| Feature                                           | term41 | Ghostty | Kitty    | iTerm2      | WezTerm | Alacritty | Foot    | WinTerm |
| ------------------------------------------------- | ------ | ------- | -------- | ----------- | ------- | --------- | ------- | ------- |
| Primary language                                  | Rust   | Zig     | Python/C | Obj-C/Swift | Rust    | Rust      | C       | C++     |
| Linux (Wayland / X11)                             | Yes    | Yes     | Yes      | No          | Yes     | Yes       | Wayland | No      |
| macOS                                             | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | No      | No      |
| Windows                                           | Yes    | No      | No       | No          | Yes     | Yes       | No      | Yes     |
| GPU-accelerated rendering                         | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | No      | Yes     |
| Software rendering fallback                       | Yes    | No      | No       | Yes         | Yes     | No        | Yes     | Yes     |
| Font ligatures                                    | Yes    | Yes     | Yes      | Yes         | Yes     | No        | No      | Yes     |
| Fallback fonts and color emoji                    | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | Yes     | Yes     |
| Truecolor (24-bit RGB)                            | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | Yes     | Yes     |
| Underline styles (`SGR 4:x`) and color (`SGR 58`) | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | Yes     | Yes     |
| Window transparency                               | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | Yes     | Yes     |
| Background blur                                   | Yes    | Yes     | Yes      | Yes         | Partial | Partial   | Partial | Yes     |
| Static background image                           | Yes    | Yes     | Yes      | Yes         | Yes     | No        | No      | Yes     |
| Animated or video background                      | Yes    | No      | No       | No          | Partial | No        | No      | Partial |
| Custom GPU shaders                                | Yes    | Yes     | Yes      | No          | No      | No        | No      | Yes     |
| Input Method Editor (IME)                         | Yes    | Yes     | Yes      | Yes         | Yes     | Yes       | Yes     | Yes     |

### Notes

- **Windows support in Ghostty:** `libghostty-vt` compiles on Windows, but there is no official
  native Ghostty Windows app.
- **Software rendering:** term41 includes a built-in software renderer (`renderer-sw41`) as both a
  runtime fallback and a `--no-default-features` build option. Foot renders on the CPU by design
  using pixman and Wayland shared memory. Ghostty, Kitty, and Alacritty require GPU backends
  (external software OpenGL such as Mesa llvmpipe is not counted as built-in fallback).
- **Background blur:** Depends on OS and compositor support. term41 supports backdrop blur in both
  hardware and software rendering on Wayland (`ext-background-effect-v1` and KWin blur), X11
  (`_KDE_NET_WM_BLUR_BEHIND_REGION`), macOS (configurable radius), and Windows (Acrylic). WezTerm
  supports blur on macOS, Windows, and KDE; Alacritty supports blur on macOS; Foot supports blur on
  Wayland compositors that implement `ext-background-effect-v1`; Windows Terminal supports Acrylic
  and Mica.
- **Animated or video backgrounds:** term41 decodes animated GIF and video wallpapers in pure Rust
  via OxideAV. WezTerm and Windows Terminal support animated GIF backgrounds.
- **Custom GPU shaders:** term41 supports built-in (`"crt"`) and chained Shadertoy-compatible GLSL
  post-processing shaders over the terminal area when hardware acceleration is active, leaving the
  tab bar and UI overlays unaffected.

## Window Management, UI, and Workflow

| Feature                                | term41  | Ghostty | Kitty   | iTerm2  | WezTerm | Alacritty | Foot    | WinTerm |
| -------------------------------------- | ------- | ------- | ------- | ------- | ------- | --------- | ------- | ------- |
| Built-in tabs                          | Yes     | Yes     | Yes     | Yes     | Yes     | Partial   | No      | Yes     |
| Move tabs between windows              | Yes     | Yes     | Yes     | Yes     | Yes     | Partial   | No      | Yes     |
| Split panes                            | Yes     | Yes     | Yes     | Yes     | Yes     | No        | No      | Yes     |
| Built-in multiplexer / remote sessions | No      | No      | Partial | Partial | Yes     | No        | No      | No      |
| Command palette                        | Yes     | Yes     | Yes     | Yes     | Yes     | No        | No      | Yes     |
| Scrollback search                      | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |
| Regex scrollback search                | Yes     | No      | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |
| Rectangular / block selection          | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |
| Clickable `OSC 8` hyperlinks           | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Partial | Yes     |
| Plain-text URL auto-detection          | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |
| Prompt-integrated command editor       | Yes     | No      | No      | Partial | No      | No        | No      | No      |
| Session output recording               | Yes     | No      | No      | Yes     | Yes     | No        | No      | No      |
| Live configuration reload              | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | No      | Yes     |
| Scripting / extensibility              | Partial | Partial | Yes     | Yes     | Yes     | No        | No      | No      |
| Single-process multi-window / daemon   | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |

### Notes

- **Tabs in Alacritty:** Alacritty supports native macOS window tabs (`Cmd+T` and macOS tab
  dragging) but does not implement built-in tabs on Linux or Windows.
- **Split panes:** term41 supports nested binary split trees per tab in both GPU and software
  renderers, with keyboard and mouse focus, divider dragging, pane zoom, size equalization,
  break-pane-to-tab, and multi-pane tab transfers between windows.
- **Multiplexer and remote sessions:** WezTerm includes a built-in multiplexer with SSH, TLS, and
  Unix domains. iTerm2 integrates with `tmux -CC` control mode. Kitty provides remote control and
  `kitten ssh`. Foot provides a local server/client daemon (`foot --server`) for fast window
  startup, not detached session multiplexing.
- **Scrollback search:** term41 performs live, incremental literal substring and regular expression
  search across wrapped lines and completed command blocks without blocking output. Press `Ctrl+R`
  (or `Alt+R` on layouts where it does not type a character) inside the search bar to switch between
  literal and regex mode, or invoke `OpenRegexSearch` from the command palette or a custom
  keybinding.
- **Hyperlinks (`OSC 8`):** Foot supports `OSC 8` hyperlinks through its keyboard-driven URL mode
  rather than mouse clicks.
- **Command editor:** term41 includes an optional prompt-integrated command editor with SQLite
  per-directory persistent history, command and path completions, multiline editing, and Vim mode.
  iTerm2 offers Composer and Autocomplete overlays.
- **Session output recording:** term41 records raw PTY output to bounded `.rec` files. iTerm2
  provides session logging and Instant Replay. WezTerm provides the `wezterm record` and
  `wezterm replay` CLI commands for asciicast recordings.
- **Scripting:** term41 runs sandboxed Lua scripts in separate worker processes to customize tab
  titles and the indicator status line, with per-script permissions. Ghostty exposes AppleScript
  automation on macOS. Kitty supports Python kittens, iTerm2 provides a Python API, and WezTerm uses
  Lua for both configuration and event scripting.

## Graphics and Inline Media Protocols

| Feature                                       | term41  | Ghostty | Kitty | iTerm2  | WezTerm | Alacritty | Foot    | WinTerm |
| --------------------------------------------- | ------- | ------- | ----- | ------- | ------- | --------- | ------- | ------- |
| Sixel graphics                                | Yes     | No      | No    | Yes     | Yes     | No        | Yes     | Yes     |
| Kitty graphics (static images)                | Yes     | Yes     | Yes   | Yes     | Yes     | No        | No      | No      |
| Kitty graphics Unicode placeholders (`U=1`)   | Yes     | Yes     | Yes   | Yes     | No      | No        | No      | No      |
| Kitty graphics animations (`a=f`/`a=a`/`a=c`) | Yes     | Yes     | Yes   | No      | Partial | No        | No      | No      |
| Kitty graphics file/temp/shm (`t=f/t/s`)      | Opt-in  | Yes     | Yes   | Partial | Yes     | No        | No      | No      |
| iTerm2 inline images (`OSC 1337`)             | Yes     | No      | No    | Yes     | Yes     | No        | No      | No      |
| Kitty text sizing (`OSC 66`)                  | Yes     | Partial | Yes   | No      | No      | No        | Partial | No      |
| Glyph Protocol (`APC 25a1`)                   | Partial | Partial | No    | No      | No      | No        | No      | No      |

### Notes

- **Kitty graphics media sources:** term41 asks before reading local files (`t=f`) and disables
  temporary-file (`t=t`) and shared-memory (`t=s`) transfers by default.
- **Kitty animations in WezTerm:** Frame transmission and composition are partially implemented,
  with some multi-chunk and animation edge cases tracked upstream.
- **Kitty text sizing (`OSC 66`):** term41 renders explicit widths, integer and fractional scales,
  and alignment on the main display. Ghostty parses `OSC 66` while rendering support evolves. Foot
  supports explicit widths (`OSC 66` width control) without text scaling.
- **Glyph Protocol (`APC 25a1`):** term41 supports negotiation, queries, registration, and clearing
  for `glyf`, `colrv0`, and `colrv1` glyphs within a configurable storage budget. Ghostty 1.4 parses
  and replies to Glyph Protocol requests but does not render registered glyphs.

## Input, Mouse, and Clipboard Protocols

| Feature                                  | term41  | Ghostty | Kitty   | iTerm2  | WezTerm | Alacritty | Foot | WinTerm |
| ---------------------------------------- | ------- | ------- | ------- | ------- | ------- | --------- | ---- | ------- |
| Kitty keyboard protocol                  | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes  | Yes     |
| xterm `modifyOtherKeys`                  | Yes     | Yes     | Yes     | Yes     | Yes     | No        | Yes  | No      |
| Bracketed paste (`DECSET 2004`)          | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes  | Yes     |
| Focus reporting (`DECSET 1004`)          | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes  | Yes     |
| xterm mouse & SGR (`1006`)               | Yes     | Yes     | Yes     | Yes     | Yes     | Yes       | Yes  | Yes     |
| SGR-Pixels mouse (`1016`)                | Yes     | Yes     | Yes     | Yes     | Yes     | No        | Yes  | No      |
| Shift-modified mouse (`XTSHIFTESCAPE`)   | Yes     | Yes     | Yes     | No      | No      | No        | No   | No      |
| Mouse pointer shapes (`OSC 22`)          | Yes     | Yes     | Yes     | Partial | No      | No        | Yes  | No      |
| Clipboard access (`OSC 52`)              | Opt-in  | Partial | Partial | Opt-in  | Partial | Partial   | Yes  | Partial |
| Rich MIME clipboard & paste (`OSC 5522`) | Partial | Yes     | Yes     | No      | No      | No        | No   | No      |
| Kitty drag and drop (`OSC 72`, DnD)      | No      | Partial | Yes     | Yes     | No      | No        | No   | No      |

### Notes

- **Mouse pointer shapes (`OSC 22`):** term41, Ghostty, Kitty, and Foot implement the Kitty
  pointer-shape protocol. iTerm2 supports a subset of xterm pointer names.
- **Clipboard (`OSC 52`):** term41 defaults to asking per request for both reads and writes and
  verifies the foreground process group on reads. Ghostty and Kitty ask on read and allow write by
  default. Alacritty allows write and disables read by default. iTerm2 disables `OSC 52` access by
  default. WezTerm and Windows Terminal support `OSC 52` writes only (clipboard reads are not
  implemented).
- **Kitty clipboard (`OSC 5522`):** term41 supports MIME target queries, multi-format reads and
  writes, and `CSI ? 5522 h` paste events under its `OSC 52` security policy, subject to native
  platform clipboard limits.
- **Drag and drop (`OSC 72`, DnD):** Kitty and iTerm2 implement the Kitty drag-and-drop protocol for
  incoming drops and outgoing drags in terminal apps, including in-band transfers over SSH. Ghostty
  1.4 parses `OSC 72` in its VT layer without implementing native drag-and-drop handling.

## Shell Integration, Status, and Modern Extensions

| Feature                                           | term41  | Ghostty | Kitty  | iTerm2  | WezTerm | Alacritty | Foot    | WinTerm |
| ------------------------------------------------- | ------- | ------- | ------ | ------- | ------- | --------- | ------- | ------- |
| Semantic prompts (`OSC 133`)                      | Yes     | Yes     | Yes    | Yes     | Yes     | No        | Yes     | Yes     |
| VS Code shell integration (`OSC 633`)             | Partial | No      | No     | No      | No      | No        | No      | Yes     |
| Automatic shell hook injection                    | Opt-in  | Yes     | Yes    | Opt-in  | No      | No        | No      | No      |
| Prompt exit-status gutter / marks                 | Yes     | No      | No     | Yes     | No      | No        | No      | Yes     |
| Command finish notifications                      | Yes     | Opt-in  | Opt-in | Yes     | No      | No        | No      | No      |
| Current working directory (`OSC 7`)               | Yes     | Yes     | Yes    | Yes     | Yes     | No        | Yes     | Yes     |
| Hierarchical context signalling (`OSC 3008`, HCS) | No      | Partial | No     | No      | No      | No        | No      | No      |
| Synchronized output (`DECSET 2026`)               | Yes     | Yes     | Yes    | Yes     | Yes     | Yes       | Yes     | Yes     |
| Grapheme cluster mode (`DECSET 2027`)             | Yes     | Yes     | No     | No      | Yes     | No        | Yes     | Yes     |
| Color scheme reports (`DECSET 2031`)              | Yes     | Yes     | Yes    | Yes     | No      | No        | Yes     | No      |
| In-band resize (`DECSET 2048`)                    | Yes     | Yes     | Yes    | Yes     | No      | No        | Yes     | No      |
| Terminal visibility reports (`DECSET 2033`)       | Yes     | Yes     | No     | No      | No      | No        | Yes     | No      |
| Progress indicators (`OSC 9;4`)                   | Yes     | Yes     | Yes    | Yes     | Yes     | No        | No      | Yes     |
| Program status (`OSC 7501`)                       | Yes     | No      | No     | No      | No      | No        | No      | No      |
| Program resume (`OSC 7577`)                       | No      | No      | No     | No      | No      | No        | No      | No      |
| Host desktop notifications (`OSC 9/99/777`)       | Opt-in  | Yes     | Yes    | Yes     | Yes     | No        | Yes     | Opt-in  |
| Dynamic colors (`OSC 4/10/11/12`)                 | Yes     | Yes     | Yes    | Yes     | Yes     | Yes       | Yes     | Yes     |
| Kitty color protocol (`OSC 21`)                   | Yes     | Yes     | Yes    | No      | No      | No        | No      | No      |
| Color stack (`OSC 30001/30101` / `CSI # P/Q`)     | Yes     | No      | Yes    | Partial | No      | No        | Partial | No      |
| File transfers (`OSC 1337` / `OSC 5113`)          | Partial | No      | Yes    | Yes     | No      | No        | No      | No      |
| Bookmarks (`SetMark`) & user vars (`OSC 1337`)    | Yes     | No      | No     | Yes     | Partial | No        | No      | No      |
| `XTGETTCAP` capability queries                    | Yes     | Yes     | Yes    | Yes     | Yes     | No        | Yes     | No      |
| Cell alternative text (`OSC 3120`, CAT)           | No      | No      | No     | No      | No      | No        | No      | No      |

### Notes

- **VS Code shell integration (`OSC 633`):** term41 maps the safe prompt/command/exit-status subset
  into its `OSC 133` prompt model.
- **Automatic shell hooks:** term41 injects hooks for Bash, Zsh, Fish, PowerShell, and Nushell when
  `shell_integration.hooks = true`. Ghostty and Kitty inject hooks automatically for supported
  shells. iTerm2 provides an opt-in shell integration installer.
- **Command finish notifications:** term41 notifies when a command finishes in an unfocused window
  (using `OSC 133`/`633` markers). Ghostty (`notify-on-command-finish`) and Kitty
  (`notify_on_cmd_finish`) support opt-in notifications with shell integration. iTerm2 supports
  command completion alerts through its shell integration.
- **Host desktop notifications:** term41 supports `OSC 9`, `OSC 99`, and `OSC 777`, all disabled
  until `security.features.notifications = true`. Other terminals support subsets: Ghostty (`OSC 9`
  and `OSC 777`), Kitty (`OSC 99` and `OSC 9`), iTerm2 (`OSC 9`), WezTerm (`OSC 9` and `OSC 777`),
  Foot (`OSC 99` and `OSC 777`), and Windows Terminal (`OSC 777`, opt-in via
  `compatibility.allowOSC777`).
- **Visibility reports (`DECSET 2033`):** term41, Ghostty, and Foot support visibility queries
  (`CSI ? 998 n`) and subscriptions (`DECSET 2033`), with window-visibility accuracy on Wayland
  depending on compositor support.
- **Color stack:** term41 and Kitty support both Kitty (`OSC 30001`/`30101`) and xterm
  (`CSI # P/Q/R`) color stacks. iTerm2 and Foot support the xterm color stack.
- **File transfers:** term41 supports user-approved downloads for iTerm2 `OSC 1337` and Kitty
  `OSC 5113` (regular files and directory `.tar` archives) via the system save dialog, and
  intentionally omits host-initiated uploads and silent saves. Kitty supports full `OSC 5113`
  transfers; iTerm2 supports `OSC 1337` uploads and downloads.
- **Bookmarks and user vars:** WezTerm supports `OSC 1337;SetUserVar` but not `SetMark`.
- **Hierarchical context signalling (`OSC 3008`, HCS):** UAPI.15 context markers emitted by systemd
  tools for nested shells, privilege elevation, containers, and remote sessions. Ghostty parses
  `OSC 3008` in its VT layer without app-level UI integration. Kitty explicitly ignores `OSC 3008`.
- **Program resume (`OSC 7577`):** Lets interactive programs register token-authenticated
  (`OSC7577_TOKEN`) resume commands so a terminal can relaunch them after a restart. None of the
  compared terminals implement it yet; Ghostty explicitly strips inherited `OSC7577_TOKEN` variables
  from child environments so programs do not assume support.
- **Cell alternative text (`OSC 3120`, CAT):** Draft accessibility protocol for attaching UTF-8
  alternative text to terminal cells (for graphics, inline images, and text diagrams) so screen
  readers can describe them. None of the compared terminals implement it yet.

## DEC / VT Compatibility

Most modern GPU terminals target VT100/VT220 plus modern xterm/Kitty extensions. term41 also
implements a deep VT420 feature set typically found only in xterm, Windows Terminal, or specialized
emulators.

| Feature                                             | term41 | Ghostty | Kitty   | iTerm2  | WezTerm | Alacritty | Foot    | WinTerm |
| --------------------------------------------------- | ------ | ------- | ------- | ------- | ------- | --------- | ------- | ------- |
| VT100/VT220 screen, scroll regions, tabs            | Yes    | Yes     | Yes     | Yes     | Yes     | Yes       | Yes     | Yes     |
| Left/right margins (`DECSLRM` / `DECLRMM`)          | Yes    | Yes     | No      | Yes     | Yes     | No        | No      | Yes     |
| Double-width / double-height (`DECDWL`/`DECDHL`)    | Yes    | No      | No      | Yes     | Yes     | No        | No      | Yes     |
| VT420 rectangular ops (`DECERA`/`DECCRA`/etc.)      | Yes    | No      | Partial | Partial | No      | No        | Yes     | Yes     |
| DEC status line (`DECSSDT` / `DECSASD`)             | Yes    | No      | No      | No      | No      | No        | No      | No      |
| DRCS downloadable soft fonts (`DECDLD`)             | Yes    | No      | No      | No      | No      | No        | No      | Yes     |
| VT420 pages & state reports (`DECRQPSR`/`DECRQTSR`) | Yes    | No      | No      | Partial | No      | No        | No      | Yes     |
| DEC character sets (NRC, Technical, 8-bit C1)       | Yes    | Partial | Partial | Partial | Partial | Partial   | Partial | Partial |
| DEC locator mouse (`DECELR`)                        | Yes    | No      | No      | No      | No      | No        | No      | No      |
| DEC smooth scrolling (`DECSCLM`)                    | Yes    | No      | No      | No      | No      | No        | No      | No      |
| VT52 compatibility subset                           | Yes    | No      | No      | No      | No      | No        | No      | Yes     |
| DEC user-defined keys (`DECUDK`)                    | Opt-in | No      | No      | No      | No      | No        | No      | No      |
| DEC downloaded macros (`DECDMAC` / `DECINVM`)       | Opt-in | No      | No      | No      | No      | No        | No      | Yes     |
| Rectangular screen checksums (`DECRQCRA`)           | Opt-in | Opt-in  | No      | Opt-in  | No      | No        | No      | Opt-in  |

### Notes

- **DEC character sets:** Most modern terminals support DEC Special Graphics (`ESC ( 0`) for line
  drawing. term41 also implements full NRC sets, DEC Technical, DEC Supplemental, 94/96 designation,
  GL/GR invocation, and `DECSCL`/`S7C1T`/`S8C1T` 7-bit/8-bit control negotiation.
- **Rectangular ops:** term41 and Windows Terminal implement the full VT420 rectangular suite
  (`DECERA`, `DECFRA`, `DECCRA`, `DECSERA`, `DECSACE`, `DECCARA`, and `DECRARA`). Foot supports
  `DECERA`/`DECCRA`/`DECFRA`/`DECSERA`. Kitty supports `DECCARA` rectangular attribute and color
  changes. iTerm2 supports a subset such as `DECCRA`.
- **VT420 pages and state reports:** term41 and Windows Terminal support VT paging along with
  `DECRQPSR` and `DECRQTSR` reports. iTerm2 supports `DECRQPSR`.
- **Opt-in DEC features:** term41 disables `DECDMAC`/`DECINVM`, `DECUDK`, `DECRQCRA`, and host
  resize sequences by default under `[security.features]`. Ghostty 1.4 gates `DECRQCRA` behind
  `vt-xt-checksum-report`, iTerm2 prompts for user permission, and Windows Terminal gates it behind
  `compatibility.allowDECRQCRA`.

## Security Model and Hardening

term41 treats PTY output (including remote SSH sessions) as untrusted by default and blocks or
prompts before features that write outside the text grid, read local data, or manipulate terminal
chrome.

| Feature                                          | term41 | Ghostty | Kitty   | iTerm2  | WezTerm | Alacritty | Foot    | WinTerm |
| ------------------------------------------------ | ------ | ------- | ------- | ------- | ------- | --------- | ------- | ------- |
| Default-ask/deny clipboard reads and writes      | Yes    | Partial | Partial | Yes     | Partial | Partial   | No      | Partial |
| Confirmation dialog before opening `OSC 8` links | Yes    | Partial | Opt-in  | No      | No      | No        | No      | No      |
| Default-deny host notifications & window resize  | Yes    | Partial | Partial | Partial | Partial | Yes       | Partial | Yes     |
| User-approved file downloads (no silent uploads) | Yes    | N/A     | Partial | Partial | N/A     | N/A       | N/A     | N/A     |
| Process-isolated, capability-gated scripting     | Yes    | No      | No      | No      | No      | N/A       | N/A     | N/A     |
| Unbracketed paste control-character warning      | Yes    | Yes     | Yes     | Yes     | No      | No        | No      | Yes     |
| Configurable per-feature parser & storage quotas | Yes    | Partial | Partial | Partial | Partial | Partial   | Partial | Partial |

### Notes

- **Clipboard defaults:** term41 asks for confirmation on every read and write by default. Ghostty
  and Kitty ask on reads but allow writes by default. Alacritty allows writes and blocks reads by
  default. WezTerm and Windows Terminal allow writes by default and do not implement `OSC 52` reads.
  iTerm2 blocks `OSC 52` by default.
- **Link confirmation:** term41 always prompts before opening an `OSC 8` hyperlink or a detected
  plain-text URL. Ghostty 1.4 prompts on macOS before opening custom URL schemes, including `OSC 8`
  links. Kitty supports an optional confirmation prompt via `allow_hyperlinks ask`.
- **Host notifications and resize:** Most terminals disable host window resize by default (or omit
  it) while enabling desktop notifications by default. term41 disables both by default. Windows
  Terminal also gates `OSC 777` notifications off by default and ignores host resize requests.
  Alacritty implements neither.
- **Script isolation:** term41 runs each Lua script in an isolated worker process with memory,
  instruction, and timeout caps, and denies filesystem, shell, process-info, and resource-usage
  access unless granted per script in `config.toml`. Ghostty's macOS AppleScript support relies on
  macOS automation permissions rather than per-script isolated workers.

## Summary of Trade-Offs

### Where term41 stands out

- **Breadth of graphics and modern protocols:** Supports Sixel, Kitty graphics (including animations
  and Unicode placeholders), iTerm2 inline images, Kitty text sizing (`OSC 66`), `OSC 21`/`22`,
  `OSC 5522`, `DECSET 2026`/`2027`/`2031`/`2033`/`2048`, and `OSC 9;4`/`7501` in one cross-platform
  binary.
- **Deep VT420 fidelity:** Implements DEC status lines, DRCS soft fonts, VT420 pages, rectangular
  area edits, double-width/double-height lines, DEC locator, and opt-in UDKs and macros.
- **Security-first defaults:** Prompts or denies by default for clipboard reads/writes, hyperlink
  and plain-text URL clicks, local image files, downloads, host notifications, host resizes, macros,
  UDKs, and Lua script capabilities.
- **Built-in shell workflow features:** Combines shell integration hooks, sticky prompts, command
  exit-status gutters, completion notifications, output recording, and an optional prompt-integrated
  command editor with persistent per-directory SQLite history and Vim bindings.
- **Built-in software fallback:** Runs with GPU acceleration by default and falls back cleanly to a
  pure-Rust software renderer (or builds without GPU dependencies at all).

### Where other terminals offer more today

- **Multiplexing and remote sessions:** WezTerm includes a built-in multiplexer with SSH, TLS, and
  Unix domains, Kitty provides remote control and `kitten ssh`, and iTerm2 integrates with
  `tmux -CC`. term41 provides local windows, tabs, and split panes and leaves detached or remote
  session multiplexing to tools such as `tmux` or `zellij`.
- **Full-lifecycle scripting and remote control:** Kitty, iTerm2, and WezTerm expose broader
  scripting and remote-control APIs for driving windows, panes, and sessions, whereas term41
  intentionally limits Lua scripting to isolated title and status-line customization.
