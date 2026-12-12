# Terminal Extensions Roadmap

This document tracks modern terminal extension families outside the DEC VT420/VT520/VT525
compatibility roadmap. It focuses on protocols implemented by widely used terminals such as Ghostty,
Alacritty, kitty, iTerm2, WezTerm, Windows Terminal, VS Code's integrated terminal, VTE-based
terminals, foot, mintty, Konsole, and xterm.

The goal is not to clone every terminal-specific feature. The goal is to choose extension families
that improve real terminal applications while preserving `term41`'s trust boundaries.

## Rules

- Keep terminal chrome, local files, local clipboard reads, focus stealing, notifications, uploads,
  and host-triggered UI actions behind explicit local policy.
- Treat host-provided metadata as untrusted. It may annotate terminal content, but it must not
  impersonate trusted `term41` UI.
- Bound all in-band binary payloads by per-message and total-session quotas.
- Advertise capabilities only after policy filtering. A disabled risky feature should not be
  reported as supported.

## Status Legend

- `Supported`: implemented in `term41`.
- `Watch`: promising, but either new, unstable, or not yet clearly adopted.
- `Not implemented`: a known gap with no roadmap decision recorded.
- `Explicitly not planned`: the compatibility value does not justify the security or complexity
  cost.

## Supported

### Alternate Scroll

[xterm private mode `?1007`][xterm] is off by default. When enabled, vertical wheel motion over the
alternate screen sends Up/Down keys to apps without mouse tracking. Mouse reporting, Shift-local
scrolling, and terminal UI controls take precedence. The primary screen still scrolls normally.

### iTerm2 and Kitty Downloads

`term41` receives [iTerm2 OSC 1337 downloads][iterm-files] from tools such as `it2dl`. It accepts
both `File` and multipart transfers. Downloads use the configured `inline_graphics_payload_bytes`
limit, including the sum of all encoded parts.

Kitty OSC 5113 `send` sessions accept regular files, optionally compressed with zlib. The same
limit applies to both encoded chunks in aggregate and decompressed bytes. Status replies acknowledge
receipt in memory, not a save to disk. Paths are filename suggestions only. Passwords cannot bypass
approval, and the terminal never applies remote permissions or timestamps.

Each completed transfer from the active tab needs approval. The permission popup shows a suggested
filename and the decoded byte count. Approving opens the system save dialog, where the user chooses
the destination. If that file already exists, `term41` keeps it and saves the download under a
numbered name such as `report (1).txt`. Closing or leaving the tab cancels a pending save. The
terminal output cannot choose a destination or grant permission for future downloads.

Completed downloads wait in memory for approval. Each window queues at most three permission
requests behind the current prompt or save.

## Watch

### Glyph Protocol

Status:

- `Watch`

Why:

- [Glyph Protocol](https://rioterm.com/docs/features/glyph-protocol) uses `APC 25a1` to register
  session-local glyphs at Unicode Private Use Area codepoints and query glyph coverage. It lets
  applications supply glyphs without requiring a patched font.
- It is a good conceptual fit for `term41`: the renderer already has font shaping, glyph
  rasterization, fallback, and session-local DRCS-style custom glyph experience.

Potential scope:

- Implement support/query first: `s` support and `q` coverage replies.
- Then implement `r` registration for the simple `glyf` payload subset.
- Enforce PUA-only codepoints.
- Keep the cell buffer authoritative: copy, search, selection, hyperlinks, and shell history must
  expose the emitted codepoint, not the rendered outline.
- Keep registrations session-local and clear them on hard reset/session end.
- Bound registrations with a small quota and FIFO eviction.
- Defer `colrv0` / `colrv1` until the protocol and application ecosystem stabilize.

Security:

- `LOW` to `MEDIUM` if PUA-only and session-local
- `HIGH` if generalized beyond PUA, because arbitrary glyph replacement can spoof ordinary text,
  URLs, commands, and filenames.

Decision:

- Rio has a reference implementation.
  [Ghostty 1.4](https://ghostty.org/docs/install/release-notes/1-4-0) parses and answers requests
  experimentally, but does not render registered glyphs. Contour has a
  [draft implementation](https://github.com/contour-terminal/contour/pull/2409).
- Keep watching for stable rendering support beyond Rio and use by applications.

### Light/Dark Mode Notifications

Status: `Supported`

`term41` implements Contour's [palette-preference protocol][color-scheme]. `CSI ? 996 n` reports
dark (`CSI ? 997 ; 1 n`) or light (`CSI ? 997 ; 2 n`) based on the configured background color.

Apps can send `CSI ? 2031 h` to receive the same report when a config reload changes the palette,
even if the preference stays the same. `CSI ? 2031 l` turns off those reports. App-issued color
overrides leave the preference unchanged.

### Kitty Text Sizing Protocol

OSC 66 supports explicit and natural widths, integer scaling, and fractional scaling with alignment.
It shares text geometry with DEC double-width and double-height rows. Selection and hyperlink hits
resolve to the block's text, and cursor movement still uses grid cells.

Text sizing is available on the main display of either screen buffer. It does not mix with DEC
double-width or double-height rows. On resize, each text block reflows as a unit. Blocks that are
wider or taller than the new viewport are cleared.

### Mouse Pointer Shapes

Status:

- `Watch`

Why:

- kitty includes a mouse-pointer-shape extension, and GUI terminals can use it to improve app
  affordances.

Decision:

- Reasonable to implement if applications use it.
- Keep it scoped to the pointer over terminal content; it must not affect trusted chrome or window
  controls.

Security:

- `LOW`

### Kitty / Ghostty Color Protocols

Status:

- `Watch`

Why:

- kitty documents additional color-control extensions, and Ghostty documents support for OSC 21 as
  the kitty color protocol.
- `term41` already has mutable OSC 4 / OSC 10 / OSC 11 / OSC 12 colors, xterm resets, and a
  substantial VT525 color-control implementation. Kitty OSC 21 and the Kitty color stack would add
  another color namespace.

Decision:

- Watch for real application use before implementing more color namespaces.
- Any implementation should integrate with the existing color table and theme reload model rather
  than adding a parallel palette path.

Security:

- `LOW` to `MEDIUM`

### Kitty Drag And Drop

Status:

- `Watch`

Why:

- Kitty 0.47 introduced OSC 72 for negotiating inbound and outbound drag and drop operations,
  including MIME data and remote files.
- The complete protocol needs native MIME negotiation, drag-source support, cancellation, and
  remote-data transfer. Basic path-oriented window drop events are not enough for conformance.

Decision:

- Do not advertise partial OSC 72 support as the full protocol.
- Revisit only if the windowing layer gains suitable cross-platform MIME and drag-source APIs and
  real terminal applications adopt the protocol.

Security:

- `HIGH`
- Drag and drop can disclose local files or broker remote content, so it needs explicit local
  policy, strict quotas, and clear directionality.

## Known Gaps Without A Roadmap Decision

The following protocols are not implemented. Listing them here does not commit the project to
supporting them.

### Private Modes

- [`?2028` reflow][reflow] lets apps control which lines can rewrap on resize.
- [`?2029` passive mouse tracking][passive-mouse] reports mouse activity while retaining local
  selection. [`?2030` text selection tracking][selection] reports selected ranges to the app.

### Status, Context, And Capture

- [`OSC 3008` hierarchical context signalling][context] marks nested contexts such as shells,
  commands, containers, VMs, and privilege changes. Systemd tools emit these markers.
- [`?2034` / `SBQUERY`][semantic-blocks] lets apps request structured command blocks.
  [`XTCAPTURE`][capture] provides text-buffer capture. [`OSC 533`][screenshot] is a separate
  screen-region capture proposal.
- iTerm2's [`OSC 21337` session status][session-status] sets session status text and indicator
  colors. [`OSC 9;4` progress][progress] and [`OSC 7501` program status][program-status] are already
  supported in tab headers.
- [`OSC 7577` program resume][program-resume] and [`OSC 88` terminal resume][terminal-resume] are
  separate proposals for apps to report how to relaunch them after a restart. The `OSC 7577` draft
  was published in November 2026.

### Other Compatibility Gaps

- [xterm input and screen controls][xterm]: `modifyOtherKeys`, highlight mouse tracking (`?1001`),
  and the alternate-screen inhibit switch (`?1046`).
- [xterm sixel extensions][xterm]: private palette mode (`?1070`), cursor placement to the right of
  a sixel image (`?8452`), and graphics attribute queries and controls (`XTSMGRAPHICS`).

## Explicitly Not Planned

### Host-Triggered File Transfer And Uploads

Status:

- `Explicitly not planned`

Includes:

- Kitty uploads, directory and link creation, and silent file placement
- iTerm2 `RequestUpload`
- silent file placement from iTerm2 escape sequences
- local file reads from image or graphics protocols without a permission policy

Kitty graphics file reads (`t=f`) follow the `[security.kitty_graphics]` file access policy.
Temporary-file transfers (`t=t`) return `ENOTSUP` and leave the file untouched.

Why:

- These cross from terminal rendering into local filesystem brokerage.
- Local file access should be initiated by the user through local UI or shell tools, not by an
  untrusted PTY stream.

Security:

- `HIGH`

### Shared-Memory Graphics Transport

Status:

- `Explicitly not planned`

Includes:

- kitty graphics shared-memory transmission (`t=s`)

Why:

- It creates a local cross-process data channel for untrusted PTY output.
- The existing direct and file Kitty graphics transports are enough for current consumers.
- Keeping it unsupported avoids designing local policy, lifetime, and mutation-race semantics for a
  transport that is not needed.

Security:

- `HIGH`

### Host-Controlled Terminal Chrome And Attention

Status:

- `Explicitly not planned`

Includes:

- iTerm2 `StealFocus`
- iTerm2 profile switching
- iTerm2 background-image setting
- iTerm2 cursor guide toggles
- iTerm2 fireworks/attention effects
- host-triggered desktop notifications unless a future local policy gate makes them clearly useful
- terminal-owned tab/window/pane manipulation through escape sequences

Why:

- These let host output manipulate trusted UI or user attention.
- `term41` should keep tabs, windows, panes, focus, and visible trusted chrome under local control.

Security:

- `MEDIUM` to `HIGH`

### Interactive Host-Defined Buttons

Status:

- `Explicitly not planned`

Includes:

- iTerm2 custom buttons that send escape sequences back to the app
- host-defined interactive chrome outside normal terminal content

Why:

- A host-defined button that later emits input is the same basic risk class as macros and
  user-defined keys, but visually harder for the user to reason about.

Security:

- `HIGH`

### Terminal-Side Desktop Session Management

Status:

- `Explicitly not planned`

Includes:

- host-driven tab/window/session manipulation through terminal-control streams
- DEC/VT500-like host-routable session/window controls
- host-driven pane splitting or session switching

Why:

- This overlaps with local tabs/windows and with multiplexers such as `tmux` and `zellij`.
- Host output should not decide where local input goes.

Security:

- `HIGH`

### Arbitrary Region Styling Extensions

Status:

- `Explicitly not planned`

Includes:

- kitty arbitrary region style/color mutation beyond normal terminal content drawing
- extensions that mutate old screen regions without passing through the normal cell-write model

Why:

- `term41` already implements standard rectangular operations where they belong in the terminal
  model.
- New region styling extensions create surprising retroactive visual changes and make spoofing
  analysis harder.

Security:

- `MEDIUM`

### Kitty Multiple Terminal Cursors

Status:

- `Explicitly not planned`

Why:

- Kitty 0.43 introduced a protocol for screen-fixed extra cursor locations, cursor shapes, colors,
  and queries.
- Multiple cursors are an editor/application concept, not a terminal transport concept.
- The terminal should keep one protocol cursor and let applications render any additional cursors as
  ordinary content.

Security:

- `LOW` to `MEDIUM`

### Rich Clipboard Data Types

Status:

- `Explicitly not planned`

Includes:

- [Kitty MIME clipboard (`OSC 5522`)](https://sw.kovidgoyal.net/kitty/clipboard/)
- host-provided clipboard payloads beyond text

The related `?5522` paste-event mode is also not implemented. It lets an application handle a
user-initiated paste by requesting one of the available MIME types. The existing bracketed paste
mode (`?2004`) and text clipboard protocol (`OSC 52`) use separate sequences.

Why:

- Non-text clipboard formats increase parser and local-integration surface.
- Local copy/paste of images or files should stay user-initiated.

Security:

- `HIGH`

[capture]: https://contour-terminal.org/vt-extensions/buffer-capture/
[color-scheme]: https://contour-terminal.org/vt-extensions/color-palette-update-notifications/
[context]: https://uapi-group.org/specifications/specs/osc_context/
[iterm-files]: https://iterm2.com/documentation-images.html
[passive-mouse]: https://github.com/contour-terminal/vt-extensions/blob/master/passive-mouse-tracking.md
[program-resume]: https://www.superlogical.com/rex/docs/build/program-resume
[program-status]: https://www.superlogical.com/rex/docs/build/program-status
[progress]: https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences
[reflow]: https://control-codes.page/modes/reflow/
[screenshot]: https://github.com/contour-terminal/contour/issues/161
[selection]: https://github.com/contour-terminal/vt-extensions/blob/master/text-selection-tracking.md
[semantic-blocks]: https://contour-terminal.org/vt-extensions/semantic-block-query/
[session-status]: https://iterm2.com/documentation-session-status.html
[terminal-resume]: https://github.com/otty-sh/osc-88
[xterm]: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
