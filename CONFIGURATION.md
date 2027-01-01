# Configure term41

Edit `config.toml` to change how term41 looks and works. Every setting is optional. You can start
with one change and leave everything else at its default.

## Make your first change

1. Find the file for your operating system. Create the `term41` folder and `config.toml` if they do
   not exist.

   | System  | File                                                                                                   |
   | ------- | ------------------------------------------------------------------------------------------------------ |
   | Linux   | `~/.config/term41/config.toml` or, if you set `XDG_CONFIG_HOME`, `$XDG_CONFIG_HOME/term41/config.toml` |
   | macOS   | `~/Library/Application Support/term41/config.toml`                                                     |
   | Windows | `%APPDATA%\term41\config.toml`                                                                         |

1. Open the file in a text editor. For a larger window and a steady vertical cursor, put these lines
   at the top. If a setting already exists, edit it in place.

   ```toml
   dimensions = "120x40"
   cursor_shape = "beam"
   cursor_blink = false
   ```

1. Save the file. term41 reloads most settings when you save. Open a new window to check this
   example. You should see 120 columns, 40 rows and a cursor that does not blink.

To restore a default, remove the setting and save again.

**Where to put settings:** In TOML, a heading such as `[colors.primary]` starts a section. Every
setting below it belongs to that section until the next heading. Put all settings without a heading
before the first section. If an example uses a heading you already have, add its settings under the
existing heading.

## Find a setting

- [Window size, fonts and display](#window-size-fonts-and-display)
- [Workspace layouts](#workspace-layouts)
- [Split panes](#split-panes)
- [Post-processing shaders](#post-processing-shaders)
- [Colors and background images](#colors-and-background-images)
- [Cursor, bell and mouse](#cursor-bell-and-mouse)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Shell prompts and notifications](#shell-prompts-and-notifications)
- [Command editing and completions](#command-editing-and-completions)
- [Scrollback and command history](#scrollback-and-command-history)
- [Permissions for programs and scripts](#permissions-for-programs-and-scripts)
- [Compatibility with other programs](#compatibility-with-other-programs)
- [If a change has no effect](#if-a-change-has-no-effect)

## Window size, fonts and display

Put these settings at the top of the file. Open a new window after changing `dimensions`,
`fullscreen`, `dpi_scale`, `opacity`, `power_preference` or `vsync`. Existing windows keep their
original values for these settings.

- `dimensions` sets the number of columns and rows. The default is `"80x24"`. Each number can range
  from 1 to 512.
- `fullscreen = true` starts the window maximized. Choose **Restore** to use the size you set in
  `dimensions`. The default is `false`.
- `new_tab_text = "+"` changes the label on the new tab button.

To choose a font, list installed font families in order of preference. Use one quoted string with
commas between names. term41 uses your configured families in order, followed by a default monospace
font (checking standard platform monospace families first, then the OS monospace alias), an
installed Nerd Font symbol fallback, an auto-detected color emoji font, and the embedded Fairfax HD
font as a last resort. Because `"monospace"` checks standard platform monospace families ahead of
the OS alias (including Fontconfig aliases on Linux), list your preferred family by name in `fonts`
when you want a specific font. Emoji presentation prefers color fonts (configured color fonts first,
then the auto-detected color emoji font) over monochrome fonts, and private-use icons prefer the
Nerd Font symbol fallback when one is available. Include a font for any extra script (such as CJK,
Arabic, or Devanagari) or Nerd Font icons you want to display.

```toml
fonts = "JetBrains Mono, monospace"
font_size = 20.0
```

- `font_size` ranges from `1.0` to `256.0`. The default is `24.0`.
- `font_supersampling` ranges from `1` to `8`. Higher values can smooth letter edges but use more
  processing time and memory. The default is `4`.
- `dpi_scale` overrides your system's display scale. Use `1.0` to turn scaling off, or choose a
  value from `0.25` to `4.0`. Omit it to follow the system.
- `opacity` controls window transparency in both hardware and software rendering. `0.0` is
  transparent and `1.0` (the default) is opaque.
- `background_blur` blurs content behind translucent windows (`opacity` below `1.0`). Set it to
  `false` (the default) to turn blur off, `true` to turn it on with the default radius (`20`), or an
  integer from `0` to `100` (`0` turns blur off). Changes apply immediately to open translucent
  windows. Support depends on your OS and compositor (Wayland compositors with
  `ext-background-effect-v1` or KWin blur, X11 compositors that read
  `_KDE_NET_WM_BLUR_BEHIND_REGION`, macOS with configurable radius, and Windows Acrylic).

```toml
opacity = 0.85
background_blur = true
```

With hardware acceleration, you can also adjust these settings:

- `power_preference` tells term41 which graphics processor to prefer. Choose `"auto"` (default),
  `"low-power"` or `"high-performance"`.
- `vsync` controls when term41 displays each frame. Use `"auto"` (default) to let the system choose,
  `"on"` to wait for the screen to refresh or `"fast"` to reduce the wait where supported. `"off"`
  can cause parts of different frames to appear together.

## Workspace layouts

You can save all open windows, tabs, split panes (with their ratios, focus, and zoom state), window
dimensions, and working directories to a default slot or to named slots. term41 never auto-saves
layouts; layouts are only updated when you run a save command.

- `Save workspace layout` (`SaveWorkspaceLayout`) saves the current workspace to the `default` slot.
- `Save workspace layout as:` (`SaveWorkspaceLayoutAs`) saves the current workspace to a named slot.
- `Restore workspace layout` (`RestoreWorkspaceLayout`) restores the latest saved layout. You can
  also run `Restore workspace layout: <name>` from the command palette to restore a specific slot.
- `Restore workspace layout from slot...` (`RestoreWorkspaceLayoutFromSlot`) opens a picker listing
  all saved slots (including `default`).
- `Delete saved workspace layout...` (`DeleteWorkspaceLayout`) opens a picker to delete a saved
  slot.

Restoring a workspace opens its saved windows in addition to your current windows. Saving captures a
best-effort snapshot of the currently open windows at the moment you run the command (windows that
have not finished spawning yet are not included). If a workspace restore is still launching windows,
saving shows a notice instead of writing a partial layout; run the save command again once restore
finishes.

To restore the latest saved workspace layout automatically when starting term41 without an explicit
command or directory URI, put this setting at the top of `config.toml`:

```toml
restore_workspace_on_startup = true
```

`restore_workspace_on_startup` defaults to `false`.

## Split panes

Each tab can hold a tree of split panes. Put these settings under `[panes]` to adjust how dividers
and unfocused panes look. Changes reload immediately for open windows.

```toml
[panes]
divider_width = 2
inactive_dim = 0.15
```

- `divider_width` sets the width (for vertical dividers) or height (for horizontal dividers) between
  split panes, in physical pixels. Values range from `1` to `8`. The default is `2`.
- `inactive_dim` darkens unfocused panes when a tab has more than one pane. Set it to `0.0` to turn
  dimming off, or up to `0.85`. The default is `0.15`.

New split panes inherit the focused pane's working directory when reported by the shell. Each pane
keeps its own prompt gutter and status line. While a tab has more than one pane, host window resize
requests (`security.features.host_resize`) are suppressed so one pane cannot resize the window out
from under its siblings.

## Post-processing shaders

With hardware acceleration, `shaders` applies one or more post-processing shaders to the terminal
area. The tab bar, search bar, menus, tooltips, toasts, and dialogs stay sharp and unaffected.
Software rendering ignores `shaders`.

Put `shaders` at the top of `config.toml` as a list of built-in names or paths to
Shadertoy-compatible GLSL files. Shaders run in order, with each pass receiving the previous pass's
output in `iChannel0`.

```toml
shaders = ["crt"]
```

Or chain a custom shader with the built-in CRT effect:

```toml
shaders = ["~/shaders/bloom.glsl", "crt"]
```

- Built-in shaders: `"crt"` applies screen curvature, scanlines, phosphor ghosting, a VGA shadow
  mask, and rounded corners.
- Custom shaders: write a Shadertoy GLSL fragment shader defining
  `void mainImage(out vec4 fragColor, in vec2 fragCoord)`. Use an absolute path, `~/`, or
  environment variables such as `"${HOME}/shaders/retro.glsl"`.
- Live reload: saving `config.toml` reloads the shader list and re-reads custom shader files from
  disk. If a shader fails to load or compile, term41 logs the error, shows a toast, and skips only
  the broken pass.
- Coordinates and uniforms: `fragCoord` and `iChannel0` use Shadertoy's bottom-left origin over the
  terminal viewport. Available uniforms include `iResolution`, `iTime`, `iTimeDelta`, `iFrameRate`,
  `iFrame`, `iChannelTime`, `iChannelResolution`, `iMouse`, `iDate`, `iSampleRate`, `iChannel0`,
  `iCurrentCursor`, `iPreviousCursor`, `iCurrentCursorColor`, `iPreviousCursorColor`,
  `iTimeCursorChange`, `iFocus`, `iTimeFocus`, `iPalette`, `iBackgroundColor`, `iForegroundColor`,
  and `iOpacity`. Shaders that do not read time or date uniforms only redraw when the terminal
  changes.

## Colors and background images

To put an image behind the text, add these lines at the top of the file. Replace the example path
with the path to your image.

```toml
background_image = "~/Pictures/wallpaper.png"
background_opacity = 0.3
```

`background_opacity` dims the image. It ranges from `0.0` to `1.0` (full brightness, the default).
Programs that set their own background colors can cover the image.

Use an absolute path or start with `~/` for your home folder. term41 looks up relative paths from
the folder where you first launched it. This also applies to `completion_files`. You can use
environment variables in paths, such as `"${HOME}/Pictures/wallpaper.png"`.

To change colors, use quoted `"#RRGGBB"` values. Each pair of digits sets the amount of red, green
or blue. You can change just one color.

```toml
[colors.primary]
foreground = "#d8dee9"
background = "#2e3440"

[colors.cursor]
cursor = "#88c0d0"
text = "#2e3440"

[colors.selection]
background = "#434c5e"
text = "#ffffff"

[colors.status_line]
foreground = "#ffffff"
background = "#3b4252"
```

By default, the status line uses the program's text color. Its background blends 75% of the
program's background color with 25% of the status line text color.

To change the colors programs use for standard terminal text, set `black`, `red`, `green`, `yellow`,
`blue`, `magenta`, `cyan` or `white` under `[colors.normal]`. Use the same names under
`[colors.bright]` for the bright versions.

## Cursor, bell and mouse

Put these settings at the top of the file.

- `cursor_shape` accepts `"block"` (default), `"beam"` or `"underline"`.
- `cursor_blink` defaults to `true`. Set it to `false` for a steady cursor.
- `bell` defaults to `"off"`. Choose `"visual"` to flash the screen or `"urgent"` to request
  attention when the window is in the background.
- `allow_shift_escape` defaults to `true`. Programs that track the mouse can ask to receive
  Shift-clicks, Shift-drags and Shift-wheel events. Set it to `false` to keep Shift available for
  selecting text and scrolling in term41.
- `detect_urls` defaults to `true`. Hold `Ctrl` and hover over an ASCII plain-text `http://` or
  `https://` URL (including wrapped lines) to underline it, and `Ctrl+click` to open it after
  confirmation. Set it to `false` to disable plain-text URL detection while keeping explicit `OSC 8`
  hyperlinks enabled.

Use `Ctrl+click` on a link to review and open it in your browser. When a program tracks the mouse,
hold `Ctrl+Shift` to highlight and click links locally (when the program has not claimed Shift via
`XTSHIFTESCAPE`).

Hold `Alt` (or `Ctrl+Alt`) and drag with the left mouse button to select a rectangular block of
cells. When a program tracks the mouse, hold `Shift+Alt` (or `Ctrl+Alt+Shift`) to bypass mouse
reporting and select a rectangle. `Shift+click` keeps an existing rectangular selection rectangular,
and `Shift+Alt+click` converts an existing selection into a rectangle.

## Keyboard shortcuts

**By default, a `keybindings` list replaces all default bindings.** Include every shortcut you want
to keep. For example, this list keeps copy, paste and the command palette, and assigns `Ctrl+Alt+F`
to the previous failed command. Put it before the first section.

```toml
keybindings = [
  { keys = "Ctrl+Shift+C", action = "Copy" },
  { keys = "Ctrl+Shift+V", action = "Paste" },
  { keys = "Ctrl+Shift+P", action = "OpenCommandPalette" },
  { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
]
```

To keep the default shortcuts and change only a few, set `merge_keybindings = true` before the first
section. Your entries add new shortcuts and replace any default that uses the same key combination.
Use `action = "None"` (or `"Unbind"`) to disable a default shortcut.

```toml
merge_keybindings = true
keybindings = [
  { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
  { keys = "Ctrl+Shift+W", action = "None" },
]
```

Join the keys with `+` and put the main key last. If two entries use the same shortcut, the first
match wins.

Use `keybindings = []` (with `merge_keybindings = false`, the default) to clear all shortcuts.
Remove `keybindings` to restore the defaults. The shortcuts below assume you use the defaults.

Unbound actions can still be added to `keybindings` and are available from the command palette.
Examples include `OpenRegexSearch`, `FocusNextPane`, `FocusPrevPane`, `EqualizePanes`,
`BreakPaneToTab`, `JumpToPreviousFailed`, `JumpToPreviousCommand`, `JumpToPreviousSuccessful`,
`QuitApplication`, `ApplyHistoryLimits`, `SaveWorkspaceLayout`, `SaveWorkspaceLayoutAs`,
`RestoreWorkspaceLayout`, `RestoreWorkspaceLayoutFromSlot`, and `DeleteWorkspaceLayout`. Existing
configs using `OpenNewWindow` continue to work as an alias for `OpenWindow`.

Inside the scrollback search bar, press `Enter` for the next match, `Shift+Enter` for the previous
match, `Ctrl+R` to toggle regular expression mode while keeping your query, and `Escape` to close
search and select the active match. `Alt+R` also toggles regular expression mode on layouts where
`Alt+R` does not produce text (on macOS layouts such as US where `Option+R` types a character, use
`Ctrl+R`).

### Default shortcuts

| Shortcut               | Action                    |
| ---------------------- | ------------------------- |
| `Ctrl+Shift+P`         | `OpenCommandPalette`      |
| `Ctrl+Shift+C`         | `Copy`                    |
| `Ctrl+Shift+V`         | `Paste`                   |
| `Ctrl+Shift+F`         | `OpenSearch`              |
| `Ctrl+Shift+N`         | `OpenWindow`              |
| `Ctrl+Shift+T`         | `NewTab`                  |
| `Ctrl+Shift+O`         | `SplitRight`              |
| `Ctrl+Shift+E`         | `SplitDown`               |
| `Alt+Shift+W`          | `ClosePane`               |
| `Ctrl+Alt+Left`        | `FocusPaneLeft`           |
| `Ctrl+Alt+Right`       | `FocusPaneRight`          |
| `Ctrl+Alt+Up`          | `FocusPaneUp`             |
| `Ctrl+Alt+Down`        | `FocusPaneDown`           |
| `Ctrl+Alt+Shift+Left`  | `ResizePaneLeft`          |
| `Ctrl+Alt+Shift+Right` | `ResizePaneRight`         |
| `Ctrl+Alt+Shift+Up`    | `ResizePaneUp`            |
| `Ctrl+Alt+Shift+Down`  | `ResizePaneDown`          |
| `Ctrl+Shift+Z`         | `TogglePaneZoom`          |
| `Ctrl+Shift+W`         | `CloseActiveTab`          |
| `Ctrl+PageUp`          | `PrevTab`                 |
| `Ctrl+PageDown`        | `NextTab`                 |
| `Shift+PageUp`         | `ScrollPageUp`            |
| `Shift+PageDown`       | `ScrollPageDown`          |
| `Ctrl+Shift+Up`        | `ScrollPrevPrompt`        |
| `Ctrl+Shift+Down`      | `ScrollNextPrompt`        |
| `Ctrl+Shift+B`         | `PasteAsBackground`       |
| `Ctrl+Shift+Backspace` | `ClearPastedBackground`   |
| `Ctrl+Shift+D`         | `ToggleCommandEditor`     |
| `Alt+Shift+R`          | `ToggleOutputRecording`   |
| `Alt+Shift+L`          | `CycleEmojiCompatibility` |

## Shell prompts and notifications

To mark commands that succeeded or failed, let term41 set up your shell when it starts. Open a new
tab with your default shell after saving.

```toml
gutter = true
status_line = "indicator"

[shell_integration]
hooks = true
notify_on_finish = false
```

- `gutter` shows a colored dot beside each prompt when the shell reports command results. It
  defaults to `true`. The standalone `status_line` setting shows an extra row of status information
  when set to `"indicator"` (including UDK status and programmed key badges such as `[F6]` when UDKs
  are enabled). Its default is `"off"`.
- `hooks` defaults to `false`. Set it to `true` for Bash, Zsh, Fish, PowerShell or Nushell. In
  Nushell, also enable `osc133` and `osc7` under `$env.config.shell_integration`.
- `notify_on_finish` defaults to `true`. term41 sends a desktop notification when it detects that a
  command finished while another window had focus. By default, the notification reports only the
  completion status; set `security.notifications.display_command_text = true` to include verified
  command text. Switching tabs in the same window does not trigger it. The example turns these
  notifications off.

If the system `zshenv` unconditionally changes `ZDOTDIR`, Zsh can skip term41's startup wrapper. Add
this to the end of the `.zshrc` that Zsh loads in that directory:

```zsh
if [[ -n ${TERM41_ZSH_HOOK:-} ]]; then
  builtin source -- "$TERM41_ZSH_HOOK"
fi
```

## Command editing and completions

To edit commands at the prompt with term41's shortcuts and suggestions, add this section and open a
new default shell. The editor supports Bash, Zsh, Fish and PowerShell.

```toml
[command_editor]
enabled = true
completions = ["cargo", "git", "rg"]
```

The editor is off by default. Enabling it also sets up shell hooks. Start at an empty prompt. Press
`Ctrl+Shift+D` to turn editing on or off for the session without changing the file.

term41 uses a token to recognize your shell's prompt. Other processes running under your account can
read the token, so it cannot protect you from those processes.

Add any of these settings under `[command_editor]`:

- `vim_mode = true` enables term41's Vim keys. Keep your shell in its normal insertion or Emacs mode
  so it can apply the edits.
- `completions` adds words to suggest as you type.
- `completion_files` loads suggestions for specific commands. For example, save
  [cargo.json](resources/completions/cargo.json) in your home folder and set
  `completion_files = ["~/cargo.json"]`.
- `binary_dirs = ["~/project/bin"]` adds folders to search for commands. Set
  `merge_extra_dirs = false` to replace the default list of extra folders.
- `deep_history_integration = true` lets term41 read your shell's history for suggestions. It leaves
  the shell's history files unchanged.

## Scrollback and command history

**Lower limits can discard older output or saved commands.** Save anything you need before reducing
a limit.

- To control how much output you can scroll back through, put `scrollback_lines` at the top of the
  file. The default is `10000` lines. Use `0` to turn scrollback off or set a limit up to `1000000`.
- To control how many commands the editor loads for recall, set `max_history` under
  `[command_editor]`. The default is `200`.
- To control how many commands the editor saves per working directory, set
  `max_persistent_history_per_dir` under `[command_editor]`. The default is `200`. Both editor
  limits have a minimum of `1`. Recall can also show older commands from global history.

On all platforms, live config reloads do not automatically discard existing scrollback in open tabs
or trim saved command history. A lower `scrollback_lines` limit applies only to new tabs until
confirmed, and lower command history limits stay deferred.

To apply pending limits, choose `Apply history limits` in the command palette. Check the displayed
values before pressing Enter. This can delete older saved commands from every directory. Escape
cancels. Approval lasts for this process.

When `config.toml` exists at startup, term41 keeps all saved commands rather than pruning persistent
history automatically, so run `Apply history limits` after restarting if you want to enforce a
configured `max_persistent_history_per_dir` cap. On Windows, if another writer holds the file open
at startup, term41 launches without waiting and retries in the background.

To delete individual commands from persistent history, choose `Clear history entries...` in the
command palette. The picker starts with the 4,000 newest distinct command and directory pairs. Type
a filter to search all retained entries, including older ones; the picker displays up to 4,000 of
the best matches. Narrow the filter or repeat the deletion if more matches remain. Press Enter to
confirm removing all saved occurrences of each listed command in its exact directory. Matches
outside the list and your shell's own history stay unchanged.

## Permissions for programs and scripts

Programs running over SSH can also send requests to term41. Grant access only if you trust the
programs that can write to your terminal.

### Clipboard and image files

By default, term41 asks before a program can read or write the clipboard or load a local image
through the Kitty graphics protocol. Use `"deny"` to block a request, `"ask"` to review it or
`"allow"` to approve it without a prompt.

```toml
[security.clipboard]
read = "deny"
write = "ask"

[security.kitty_graphics]
files = "ask"
temporary_media = false
```

Keep `temporary_media` off unless you trust the sender. Setting it to `true` extends the `files`
policy to temporary files (`t=t`) and shared memory (`t=s`), including queries. After decoding an
image, term41 removes the temporary file or POSIX shared memory name (Windows closes its view of a
named mapping). If decoding fails, the sender must clean up the source. Keep `files = "ask"` to
review each request.

Shared memory requests must use a single name with no directory components, and Windows requires an
explicit byte length (`S`) for compressed or encoded mappings. Temporary files must contain
`tty-graphics-protocol` in the filename and live directly in `/tmp` on Linux, the system temporary
directory on Windows (using the same spelling and case as `std::env::temp_dir()` in term41), or
either directory on macOS. Symlinks are rejected. On Unix, temporary files must belong to the
current user and have one link; another process running as the same user can still replace a name
between the final check and removal.

### Desktop notifications

By default, command completion notifications report only whether the command succeeded or failed.
Command lines can contain sensitive arguments that desktop notification services may show on lock
screens or keep in notification history.

```toml
[security.notifications]
display_command_text = false
```

Set `display_command_text = true` to include the command in completion notifications when term41 can
verify it (from an authenticated shell prompt or an explicit launch command). Unverified commands
still report only their completion status.

### Other program requests

These features are off by default. Put any you need under `[security.features]`.

- `notifications = true` lets programs send desktop messages. This is separate from term41's own
  command completion notifications.
- `host_resize = true` lets programs request a different window size.
- `screen_checksums = true` lets programs infer screen contents one character at a time.
- `macros = "all"` lets programs define terminal macros. `udks = "all"` lets them program function
  keys.

### Limits on data from programs

Use `[security.limits]` to control how much data term41 accepts or stores. For example, set
`glyph_storage_bytes = 0` to block programs from registering custom characters.

These are the defaults. Include only the limits you want to change. `macro_invocation_depth` counts
nested macro calls. All other limits are in bytes.

```toml
[security.limits]
macro_storage_bytes = 6144
macro_invocation_depth = 32
udk_storage_bytes = 256
decudk_payload_bytes = 2048
drcs_payload_bytes = 65536
xtgettcap_payload_bytes = 4096
drcs_storage_bytes = 262144
glyph_storage_bytes = 8388608
kitty_graphics_payload_bytes = 33554432
kitty_graphics_storage_bytes = 134217728
inline_graphics_payload_bytes = 33554432
inline_graphics_decoded_bytes = 134217728
```

### Lua scripts

Put Lua files in a `scripts` folder beside `config.toml`. Each script runs in its own worker process
per window and can call `require("terminal")` to read the active tab title and working directory and
set the tab title or indicator status text. By default, a script gets only basic `string`, `table`,
`math`, and `utf8` libraries plus `require("terminal")`. Workers enforce instruction limits, a
3-second response timeout (including blocked native calls), and the memory and slot caps described
in [Lua script limits](scripting41/README.md).

Each script has its own permissions. For `scripts/status.lua`, use the following section. All four
permissions start off.

```toml
[security.scripts.status]
filesystem = false
shell = false
process_info = false
resource_usage = false
```

Change only the permissions the script needs. For example, `shell = true` lets it run commands.

## Compatibility with other programs

Use `[compatibility]` if a program places the cursor, text or mouse pointer incorrectly.

- `default_pointer = "text"` shows a text pointer. `grabbed_pointer = "crosshair"` shows a crosshair
  when a program tracks the mouse. Both default to `"default"`.
- `emoji` defaults to `"auto"`, which adjusts emoji widths during shell editing. Use `"off"` for
  normal widths, `"on"` for shell editing widths everywhere or `"legacy"` for programs that count
  each half of a flag as two cells. Try `Alt+Shift+L` to cycle through `"auto"`, `"off"` and `"on"`
  for the session.
- `kitty_cursor_movement` defaults to `"kitty"`, which keeps the cursor on the last row of an image.
  Choose `"spec"` to move it one row farther down.
- `sgr_pixel_origin` sets the top left pixel for mouse reports. Choose `"one-based"` (default) for
  `(1,1)` or `"zero-based"` for `(0,0)`.
- `s8c1t` defaults to `"auto"`, so the program chooses how to send control codes. Choose `"off"` for
  seven-bit codes or `"on"` for eight-bit codes. VT100 mode always uses seven bits.

## If a change has no effect

1. Check the file path, spelling and section heading. Look for duplicate settings or headings.
1. Check the [term41 logs](README.md#logging). Put `log_level = "warn"` at the top of the file to
   see warnings and errors. Other levels are `"off"`, `"error"`, `"info"`, `"debug"` and `"trace"`.
   The `RUST_LOG` environment variable takes priority.
1. Correct the problem and save again. If term41 cannot read or parse the file at startup, it uses
   the defaults. If this happens during a reload, it keeps the last working configuration. It can
   also ignore an unknown setting or use a default for an invalid value.
1. Open a new window for changes to
   [window size or display settings](#window-size-fonts-and-display). Open a new default shell for
   hooks.
1. If a completion file has errors, term41 keeps its last working suggestions. To clear them, remove
   the path from `completion_files` or replace the JSON file's contents with `[]`.
