# term41 Architecture

This document describes the durable architecture of `term41`: its runtime model, process and thread
boundaries, dataflow invariants, security model, and workspace layering.

It intentionally omits internal file paths, symbol names, tuning constants, and per-crate dependency
lists so routine refactorings do not invalidate it. For volatile reference details, see:

- `Cargo.toml` for the current workspace crates and Cargo features
- `README.md` for build commands and protocol compatibility tables
- `CONFIGURATION.md` for configuration keys and defaults

______________________________________________________________________

## Part 1: Runtime Architecture

### 1. Design Goals

Four goals shape how `term41` is designed:

- **Fast startup:** Target under 100 ms from launch to first paint. A new window paints immediately
  on the CPU with an embedded fallback font while GPU setup and system font discovery run in the
  background.
- **Responsive input under heavy output:** Target under one frame of latency even during sustained
  high-volume output. PTY read-ahead is bounded, each pane's parser task has sole ownership of its
  terminal state and parses in short time-budgeted slices, heavy image decoding and archive packing
  run off-thread on a bounded blocking pool, render snapshots and input-mode mirrors publish without
  locking the parser, and the PTY input queue reserves headroom for interactive interrupts such as
  `Ctrl+C`.
- **Explicit isolation:** Blocking OS clipboard calls, untrusted Lua scripts, and explicit command
  launches run in separate processes. Inside the desktop process, UI event handling, optional GPU
  presentation, PTY I/O, escape-sequence parsing, and persistent history storage run on distinct
  threads or executors.
- **Security by default:** Escape sequences from a PTY (including remote sessions) are treated as
  untrusted input. Operations that read local data, write outside standard terminal output, or alter
  host behavior are denied or require explicit user approval unless configured otherwise.

### 2. Process Model

A single desktop executable serves multiple process roles based on how it is started. Internal
worker processes re-execute the current executable; on Linux, resolving the running executable
through `/proc/self/exe` ensures upgrading the binary on disk does not break already running
instances.

- **Shared desktop instance (default launches):** Interactive launches without an explicit command
  (and URI launches) run a per-version instance election over a local authenticated IPC channel. If
  a matching version is already running, the new process forwards its launch context (such as
  working directory, environment, and Unix file-creation mask) to the running master process and
  exits. Otherwise, it becomes the master. Only windows hosted by the same process can transfer tabs
  between one another. Version scoping ensures a newly installed version does not attach to an older
  running process.
- **Dedicated desktop instance (explicit commands):** Launches with an explicit command bypass the
  shared-instance broker and run in their own process so external callers and supervisors can track
  the exact process lifetime and exit status.
- **Clipboard worker process:** Spawned on demand to isolate blocking OS clipboard APIs behind
  bounded waits. If the system clipboard is unavailable or unresponsive, the application falls back
  to an in-memory clipboard without stalling the UI.
- **Lua script worker processes:** Discovered user scripts run in isolated per-script worker
  processes using a sandboxed Lua runtime with strict memory, instruction, and response-time limits.
  Host capabilities (such as filesystem access, shell execution, process inspection, and resource
  usage) are opt-in per script.
- **Optional Windows GUI launcher:** On Windows, an optional GUI-subsystem wrapper launches the main
  executable without opening an extra console window and displays a graphical error if startup fails
  without an attached console. The main executable remains usable directly from shells and scripts.

#### Memory Allocator Policy

The global allocator is chosen once at startup before heap allocations begin:

- Main desktop processes use a custom general-purpose allocator to avoid multi-arena memory
  retention across repeated window and tab open/close cycles. Memory reclamation runs asynchronously
  on a debounced background schedule after windows or tabs close, and when blocking worker threads
  retire.
- Internal worker processes, as well as Linux processes running under tight virtual address-space
  limits, use the OS system allocator so allocator arena reservations do not exhaust address-space
  budgets.

### 3. Concurrency and Ownership Model

Inside a desktop process, work is divided across five thread groups (four in software-only mode):

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ Main / UI Thread (native windowing event loop)                          │
│  - Owns windows, tabs, split layouts, pane sessions, font/theme state,  │
│    modals, input/IME routing, and the optional command editor           │
│  - Runs synchronous cross-window tab transfers and single-instance IPC  │
│  - Software mode: paints frames directly on this thread (zero render    │
│    threads)                                                             │
└───────────────┬─────────────────────────────────────────^───────────────┘
                │ Presentation commands                   │ UI / session
                │ + shared UI overlay state               │ events & wakes
                v                                         │
┌───────────────────────────────────────────┐             │
│ Optional GPU Presenter Thread             │             │
│ (one per actively GPU-rendered window)    ├─────────────┘
│  - Pure presentation loop driving the     │      ┌──────────────────────────┐
│    GPU renderer from snapshots and        │<────>│ Background GPU init      │
│    shared UI overlay state                │      │ (shared device creation  │
│  - Wakes on UI commands or new snapshots  │      │  and reuse)              │
└───────────────^───────────────────────────┘      └──────────────────────────┘
                │ Lock-free triple-buffered snapshots
                │ + coalesced render wakeups
┌───────────────┴─────────────────────────────────────────────────────────┐
│ Bounded Terminal Parser Pool (+ bounded blocking pool for media work)   │
│  - One async task per terminal pane (sole owner of terminal state)      │
│  - Drains bounded PTY read buffer and typed host-command queue in       │
│    short, time-budgeted slices                                          │
│  - Offloads heavy image decoding and archive work to its blocking pool  │
│  - Parses escape sequences, updates terminal state, emits effects, and  │
│    publishes immutable snapshots + wait-free input-mode mirrors         │
└───────────────^─────────────────────────────────────────┬───────────────┘
                │ Bounded PTY read ring                   │ Bounded PTY input
                │ + coalesced wakeups                     │ + reply queue
┌───────────────┴─────────────────────────────────────────v───────────────┐
│ Shared I/O Reactor                                                      │
│  - Async PTY byte pumps (or OS pipe threads where required, such as     │
│    Windows ConPTY), child exit watchers, instance IPC, notifications    │
│ Shared Bounded Blocking Pool                                            │
│  - Finite blocking work (font/config I/O, history import, file saves)   │
│ Dedicated Persistent History Thread (started lazily on demand)          │
│  - Sole owner of the SQLite history database behind a bounded queue     │
└─────────────────────────────────────────────────────────────────────────┘
```

#### Ownership Invariants

- **The UI thread owns window and session lifecycles:** The UI thread owns every window, tab, split
  tree, pane session, PTY handle, output recorder, modal/overlay state, and per-window presentation
  state. Closing a pane stops its parser task before closing the PTY. Because all pane sessions live
  on the UI thread, cross-window operations do not require coordinating ownership across per-window
  worker threads.
- **The GPU presenter thread is optional and purely presentational:** A GPU presenter thread exists
  only while a window is actively GPU-rendered. It does not own PTYs, terminal state, or session
  lifecycles; it only renders frames from published terminal snapshots, presentation commands, and
  shared UI overlay state. Closing a pane stops its parser even before the presenter processes the
  next scene update. Software-only builds and fallback windows spawn zero render threads.
- **Each parser task has sole ownership of its terminal state:** Once a pane starts, its parser task
  is the only owner of that pane's terminal emulator state; no terminal mutex is shared across UI,
  rendering, or parsing threads. Commands queued before the worker starts drain synchronously during
  startup so the first frame and immediate input observe reconciled settings, permissions, and
  geometry before any PTY bytes are parsed. After startup, UI-originated terminal mutations (such as
  resizes, configuration updates, search, scrolling, selection, and gutter popups) travel through a
  typed host-command queue with coalescing and an atomic pending flag, while ordinary keyboard,
  mouse, and shell-editing input reads a wait-free published input-mode mirror. Heavy image
  decoding, animation frame rendering, and file-transfer archive packing offload onto the parser
  pool's bounded blocking threads so slow media work does not stall other tabs or non-media host
  commands.
- **Lock-free snapshot handoff supports dynamic backend switching:** Each parser task publishes
  immutable snapshots through a lock-free triple buffer so rendering and parsing never block each
  other. The consumer side of the snapshot stream transfers cleanly between the UI-thread software
  presenter and the optional GPU presenter thread.
- **Shared I/O and blocking pools outlive windows:** Process-wide async I/O and bounded blocking
  pools outlive individual windows so PTY exit drains, IPC replies, and background saves finish
  cleanly as windows open and close. On platforms whose PTY pipes do not integrate with async
  readiness polling (such as Windows ConPTY), dedicated OS pipe threads bridge blocking pipe I/O
  into the same bounded buffers.
- **Persistent history owns SQLite on a dedicated thread:** Started lazily on first persistent
  history use, a single dedicated thread owns the SQLite database behind a bounded queue and polls
  for external changes while watching is active. This keeps disk I/O and WAL checkpoints off the UI
  thread and drains pending writes up to a bounded grace deadline on shutdown.
- **Parser concurrency is bounded:** Running terminal parsing on its own bounded worker pool keeps
  heavy escape-sequence parsing off the I/O reactor and prevents many streaming tabs from saturating
  the machine.

### 4. End-to-End Dataflow

Data moves through two decoupled paths: output from a child process to pixels, and input from the
user to a child process.

```text
OUTPUT PATH (PTY -> Screen)
===========================
Child PTY -> Bounded PTY read ring (coalesced wakeups)
          -> Terminal parser task (sole owner, time-budgeted slices)
               ├── tee raw bytes -> optional output recorder
               ├── typed host-command queue (coalesced settings/resize/view/selection ops)
               ├── escape-sequence & OSC parsers -> canonical state + view state
               ├── bounded blocking pool -> off-thread image decoding & archive packing
               ├── wait-free input-mode mirror -> UI thread
               ├── side effects -> PTY protocol replies + UI events
               └── immutable snapshot -> triple buffer -> host reports -> render wakeup
          -> Optional GPU presenter OR UI-thread software presenter -> Window

INPUT PATH (User -> PTY)
========================
Native input/IME event -> UI thread
               ├── Modal dialogs (permissions, confirmations, palette, pickers)
               ├── Menu overlays (context menus, popups)
               ├── Tab-local owners (scrollback search, optional command editor)
               └── Focused terminal pane -> read wait-free input-mode mirror
                                         -> keyboard/mouse/IME protocol encoder
                                            (or typed host-command queue for terminal-state ops)
                                         -> Bounded PTY input queue (with interrupt headroom)
                                         -> Child PTY
```

#### Output Path Properties

1. **Bounded PTY backpressure:** The PTY reader transfers bytes into a small bounded ring buffer and
   coalesces wakeups to the parser task. Keeping read-ahead small prevents interactive signals such
   as `Ctrl+C` from waiting behind megabytes of buffered output. When a child exits, a bounded drain
   phase flushes trailing output before closing the stream.
1. **Time-budgeted parsing and exclusive ownership:** Each pane's parser task exclusively owns its
   terminal state, draining small slices of PTY bytes and queued host commands within a short batch
   time budget and yielding cooperatively so busy tabs share CPU time. Host-command bursts are
   bounded per slice so sustained UI mutations cannot starve PTY output, and coalesceable updates
   (such as rapid window resizes) collapse before execution. Heavy inline image decodes, animation
   frame renders, and archive builds run off-thread on the parser pool's bounded blocking threads
   while non-media host commands and snapshot publishes continue without waiting for the decode to
   finish. Smooth scrolling paces small live bursts line by line and skips pacing during large
   bursts or synchronized updates.
1. **Pull-based parsing with bounded payloads:** Escape-sequence parsing scans printable ASCII runs
   with runtime SIMD acceleration when available and enforces command-specific payload size limits
   and inactivity timeouts on OSC and APC strings. Even oversized or discarded strings scan to their
   terminator so leftover payload bytes cannot leak onto the screen as ordinary text.
1. **Canonical state and synchronous view updates:** Parsed actions mutate the canonical terminal
   state (primary and alternate screens, scrollback, command blocks, page memory, status line,
   inline graphics, hyperlinks, and color/mode state) and synchronously push row-generation,
   selection, and incremental search invalidations to attached viewer state so views never drift out
   of sync.
1. **Ordered batch side effects, mirrors, snapshots, and wakeups:** The parser publishes the
   wait-free input-mode mirror after every parse slice and host command so UI input sees mode and
   prompt transitions promptly and before batch effects wake the UI thread. At the end of each
   batch, the parser delivers protocol replies back to the PTY and forwards host-facing events
   (bells, clipboard or file requests, downloads, notifications) to the UI thread. It then flushes
   palette updates, publishes an immutable snapshot carrying per-row monotonic change generations
   and hyperlink metadata so renderers skip unchanged rows and resolve links without locking the
   terminal, delivers pending host reports (such as resize, color-scheme, or visibility reports),
   and signals a render wakeup. When GPU rendering is active, changes to window title or tab
   activity metadata also wake the UI thread so native window chrome updates directly.
1. **Synchronized output:** While synchronized output mode is active, the renderer holds the last
   complete presented scene until the application ends the synchronized update or a safety timeout
   expires.

#### Input Path Properties

1. **Layered input ownership:** The UI thread routes keyboard, mouse, paste, and IME events through
   a strict three-tier hierarchy:
   - **Modal dialogs:** permission prompts, confirmations, command palette, pickers, history
     deletion, and recording prompts.
   - **Menu overlays:** tab context menus and gutter popups.
   - **Tab-local owners:** scrollback search first, then the optional command editor, and finally
     the focused terminal pane.
1. **Wait-free input-mode reads and queued host mutations:** For terminal-bound events, the UI
   thread reads the wait-free published input-mode mirror (keyboard protocols, mouse tracking and
   encoding modes, DEC locator state, user-defined keys, active geometry, selection presence, and
   shell integration phase) without blocking on the parser task. Ordinary keystrokes, `Ctrl+C`, IME
   commits, and xterm mouse events encode directly from that mirror and write straight to the PTY
   input queue. Operations that mutate or query live terminal state (such as search, viewport
   scrolling, selection drags, gutter command-block lookups, DEC locator state transitions, ANSI
   local echo, and guarded pastes) submit typed commands to the parser task's host-command queue and
   signal it with an atomic pending flag.
1. **Protocol encoding and protected PTY writes:** Key presses, repeats, releases, and IME commits
   are encoded under the active keyboard protocol (such as Kitty keyboard protocol, xterm modified
   keys, legacy modes, VT52, or user-defined keys). Mouse and DEC locator events are encoded against
   the displayed row geometry. User input and terminal protocol replies share a bounded PTY write
   queue with reserved interrupt headroom so `Ctrl+C` still gets through during large pastes or
   reply bursts. Reply channels do not keep PTY input open once the user input handle drops, and
   guarded replies re-verify the foreground process group before each OS write.
1. **Single-seat desktop input:** The desktop frontend targets single-user, single-seat sessions and
   intentionally does not support multi-seat workflows. Platform integrations that bind Wayland
   seats (such as drag-and-drop and window activation) track one active seat at a time and rebind
   only if that seat is removed.

### 5. Windows, Tabs, Split Panes, and View Separation

#### Four-Level Identity Hierarchy

`term41` separates four identity levels so tabs and panes can move, split, and close safely:

- **Window identity:** Pairs the native OS window identifier with a monotonic generation number so
  stale messages from background tasks for a closed window are dropped even if the OS reuses window
  IDs.
- **Tab identity:** Identifies a single tab-bar entry.
- **Pane / view identity:** Identifies one terminal pane session across splits and windows.
  Asynchronous worker events are addressed by pane identity rather than by window so in-flight
  replies follow a session if its tab moves to another window.
- **Split tree:** Each tab owns a non-empty binary tree of pane leaves and horizontal or vertical
  split nodes with tracked focus and zoom state. A single layout pass computes exact pane rectangles
  and divider geometry for both hit-testing and rendering.

#### Canonical State vs. Per-Viewer State

Inside the terminal emulator core, canonical per-pane emulation state (screens, scrollback, modes,
graphics, hyperlinks, and palettes) is separated from per-viewer state (scrollback offset,
selection, incremental search, per-row snapshot generations, and client grid size).

- Standard desktop and browser sessions compose one canonical pane with one embedded view.
- The underlying separation pushes every canonical mutation synchronously to zero or more attached
  views, supporting multi-view or replicated frontends without state drift.

#### Cross-Window Tab Transfers and Grid Synchronization

- **Synchronous tab transfers:** Moving a tab between windows in the same process transfers its
  split tree and live pane sessions synchronously on the UI thread without restarting any PTY.
  Target windows must present their first frame before accepting dropped tabs, and unpresented
  windows reject per-tab and per-pane topology mutations so a failed or closed transfer window can
  synchronously restore its tab to the source window. Each pane tracks a monotonic presenter owner
  generation so stale frames from a prior presenter cannot commit onto a detached or moved pane,
  while preserving the last complete presented scene and pending permission queues.
- **Grid and PTY synchronization:** A dedicated view synchronization layer derives cell pitch,
  gutter width, and grid dimensions from font metrics and pane rectangles, synchronizing emulator
  and OS PTY dimensions with retry handling during rapid resizes.

### 6. Rendering Pipeline

`term41` uses a dual-backend rendering architecture that shares layout, text shaping, row caching,
text decorations, cursor timing, and UI overlay models across both CPU and GPU backends.

#### Fast Software Startup, GPU Handoff, and Fallback

1. **Immediate software startup:** When a window opens, the UI thread renders immediately using the
   software backend and an embedded fallback font so system font discovery and GPU setup never block
   first paint. Before the first frame is presented, user input events (keyboard, pointer buttons,
   scroll wheel, and IME preedit or commit) are dropped and early IME compositions are canceled so
   typing cannot target an unpainted surface. Only the latest window-manager state per category
   (focus, modifiers, cursor position, occlusion, IME availability, and window size or scale) is
   coalesced and applied locally without sending terminal reports to the PTY.
1. **Background preparation and shared GPU reuse:** In parallel, system fonts load off-thread and,
   when GPU acceleration is enabled, GPU preparation runs in the background. GPU device state
   (adapter, device, queue, and shared resource layouts) is shared process-wide per power preference
   so additional windows reuse the existing GPU device and open faster. Render pipelines compile
   lazily per surface format and are cached on the shared GPU state.
1. **Seamless handoff:** Once GPU preparation completes and no closing dialog blocks transition, the
   UI thread releases the software presenter, starts the per-window GPU presenter thread, and
   synchronizes the active scene, fonts, and wallpaper state.
1. **Software-only builds and runtime fallback:** When GPU acceleration is omitted at build time, or
   if GPU initialization, surface creation, or device health fails at runtime, the window runs or
   falls back to UI-thread software rendering with zero render threads and without closing any
   session.

#### Backend Responsibilities

- **Software backend:** Renders into an in-memory pixel buffer using per-row paint caches and a
  glyph bitmap cache. Opaque windows use standard window buffer presentation, while translucent
  windows use platform-specific alpha-preserving paths so premultiplied alpha reaches the compositor
  intact. The same pure-Rust painter drives the WebAssembly browser demo without windowing
  dependencies.
- **GPU backend:** Built on `wgpu`, targeting Metal on macOS, DirectX 12 on Windows (with
  DirectComposition for translucent alpha), and Vulkan (with on-disk pipeline caching) or OpenGL on
  Linux. Maintains packed glyph and image texture atlases, per-pane cached row geometry, dedicated
  render passes for terminal layers and wallpapers, and an optional multi-pass post-processing
  shader chain.
- **Backdrop blur:** Applies OS or compositor backdrop blur behind translucent windows through a
  cross-platform native abstraction where supported.

### 7. Configuration, Shell Features, and Security Boundaries

- **Live configuration:** Active configuration is published for lock-free reads and reloaded with
  debouncing when configuration files, completion catalogs, or user scripts change on disk. Invalid
  edits are logged and leave the last valid configuration active. Lowering scrollback or persistent
  history limits does not discard stored data until the user explicitly confirms the trim. Wallpaper
  discovery runs off-thread during window preparation while config reloads read from a non-blocking
  in-memory cache so startup and reload paths do not block on disk I/O.
- **Shell integration:** Optional startup hooks integrate supported shells to report prompt
  boundaries, working directories, and command status. Where supported by the shell, hooks use a
  per-session prompt authentication token so the emulator can distinguish hook-emitted prompt
  markers from ordinary program output. Because other processes running under the same user account
  can read that token, it protects against remote or unauthenticated output rather than local
  same-account processes.
- **Command editor and persistent history:** An optional terminal-agnostic command editor provides
  structured editing, syntax highlighting, undo/redo, fuzzy history navigation, and completions.
  Persistent per-directory and global history is stored in SQLite through the dedicated history
  thread, with on-demand import from existing shell history files.
- **Output recording:** Raw PTY output bytes can be teed directly from the parser task to disk under
  size and retention quotas, flushing buffered output cleanly on close.
- **Security enforcement:** Untrusted protocol requests never execute inside the emulator core
  without host policy checks, and interactive approvals serialize through a bounded per-window
  permission queue:
  - **Clipboard access:** Protocol clipboard reads and writes are policy-gated and require user
    approval by default. Prompted reads and paste-event captures require a verifiable foreground
    process group and cancel if it is missing or changes. Automatic reads (when explicitly allowed
    by policy) skip the foreground check while still enforcing size limits.
  - **Local and temporary media:** Protocol requests targeting local files require user approval by
    default, and temporary-file or shared-memory media transfers are disabled by default.
  - **Downloads, links, and raw pastes:** Protocol file downloads always require user approval and a
    native save dialog. Opening hyperlinks and pasting control characters when bracketed paste is
    inactive also route through confirmation prompts.
  - **Opt-in protocol features vs. local notifications:** High-risk or host-intrusive protocol
    features (such as macros, user-defined keys, host window resizes, screen checksums,
    host-triggered protocol notifications, and Lua script host capabilities) default to denied. By
    contrast, local emulator-originated notifications for finished commands in unfocused windows are
    local UI behavior and enabled by default.

______________________________________________________________________

## Part 2: Workspace Architecture

### 1. Layering Principles

Four structural rules govern the Cargo workspace:

1. **Strict acyclic layering (DAG):** Workspace crates are organized into five dependency layers
   from bottom to top. Every normal workspace dependency points downward to a lower layer or to a
   sibling within the same layer; no crate may depend on a higher layer.
1. **Portable pure-Rust core with opt-in platform features:** Core crates (escape-sequence parsing,
   input encoding, configuration schema, font shaping, image decoding, terminal emulation, view
   geometry, shared rendering layout, and the CPU painter) compile in pure Rust without OS, PTY,
   windowing, or GPU dependencies. Desktop integrations (file-backed config watching, system font
   discovery, OS clipboard workers, native PTYs, local/shared-memory media access, window surfaces,
   and GPU rendering) are enabled through Cargo features. This boundary lets the browser demo run
   the exact same parser, emulator, font shaper, and software painter on WebAssembly.
1. **Quarantined `unsafe` and platform FFI:** Most pure data, domain, and shared layout crates
   forbid `unsafe` code, while other crates restrict `unsafe` to narrow, explicitly scoped blocks
   such as hot-path parsing or FFI boundaries. Low-level OS APIs, native window-handle borrowing,
   and platform memory operations are isolated in small dedicated platform-boundary crates rather
   than spread across high-level terminal or rendering logic.
1. **Shared verification fixtures:** Protocol test payloads and terminal reply parsers live in a
   reusable library shared by the standalone terminal self-test tool and the browser demo, keeping
   protocol verification decoupled from the desktop application.

### 2. Dependency Layers

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 5: Frontends and Verification Tools                                    │
│   Desktop application | WebAssembly browser demo | Interactive self-test     │
│   Shared protocol test payloads and reply parsers                            │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 4: Rendering Stack                                                     │
│   GPU backend (wgpu)      CPU backend (pure-Rust painter + window surfaces)  │
│              └──> Shared rendering core (layout, overlays, row caches) <──┘  │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 3: Terminal Emulation and View Synchronization                         │
│   View identity & grid-to-PTY sync ──> Terminal emulator core                │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2: Protocols, Media, Configuration, PTY, and Host Subsystems           │
│   VTE & OSC parsers | Input encoding | Fonts & inline media                  │
│   Configuration | Shell hooks | Command editor & history                     │
│   Cross-platform PTY | Foreground inspection | Clipboard | Lua scripting     │
│   Desktop notifications | Compositor backdrop blur                           │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1: Foundation, Shared Data Types, and Platform Boundaries              │
│   Async/blocking runtime primitives | Shared leaf utilities                  │
│   Cycle-breaking shared data types (terminal modes, command/history views)   │
│   Narrow OS FFI boundaries (native window handles, shared-memory media I/O)  │
└──────────────────────────────────────────────────────────────────────────────┘
```

#### Layer Responsibilities

- **Layer 1 (Foundation, shared data types, and platform boundaries):** Holds process-wide runtime
  primitives (async I/O reactor, bounded blocking pool, wakeup signaling, concurrency limiters),
  dependency-free leaf helpers, small shared data-type crates that break circular dependencies
  between Layers 2 and 3, and narrow OS FFI wrappers for native window handles and safe client-owned
  media buffer snapshots.
- **Layer 2 (Protocols, media, configuration, PTY, and host subsystems):** Implements focused domain
  subsystems with clean boundaries: pull-based VTE and stateless OSC parsers, keyboard and IME
  encoders, font discovery/shaping/rasterization, inline image/video/Sixel/Kitty/iTerm2 media,
  configuration schema and live reloading, shell integration hooks, the terminal-agnostic command
  editor and SQLite/shell history subsystems, cross-platform PTY transport, foreground process
  inspection, the clipboard gateway, sandboxed Lua script supervision, desktop notifications, and
  compositor backdrop blur.
- **Layer 3 (Terminal emulation and view synchronization):** Composes parsers, media, fonts,
  configuration, and optional native PTY/runtime integration into the canonical terminal state
  machine, snapshot publisher, and viewport/grid-to-PTY synchronization layer.
- **Layer 4 (Rendering stack):** Divides rendering into one backend-independent core (split and pane
  frames, tab bar, modal cards, popups, row shaping caches, text decorations, and cursor timing) and
  two interchangeable backends: a pure-Rust CPU backend (used for instant startup, runtime GPU
  fallback, software-only builds, and WebAssembly) and an optional `wgpu`-based GPU backend.
- **Layer 5 (Frontends and verification tools):** Assembles lower layers into runnable targets: the
  desktop application (and optional Windows GUI launcher), the WebAssembly browser demo, and the
  standalone interactive terminal self-test tool backed by shared protocol test fixtures.

### 3. Architectural Build Targets

Cargo feature boundaries support four distinct build targets from the same workspace (see
`README.md` and `Cargo.toml` for exact build commands and feature flags):

- **GPU-accelerated desktop (default):** Builds both the `wgpu` GPU backend (Metal, DirectX 12,
  Vulkan, or OpenGL) and the software backend for fast startup and automatic fallback, alongside
  full OS integrations (PTYs, clipboard worker, system fonts, notifications, backdrop blur, SQLite
  history, and Lua script workers).
- **Software-only desktop:** Drops the GPU backend and `wgpu` completely, rendering every window on
  the UI thread via the software backend with zero render threads. Optional desktop capabilities
  such as animated media decoding and compositor-specific clipboard backends remain independently
  selectable via Cargo features.
- **WebAssembly browser demo:** Compiles the pure-Rust core (parsers, terminal emulator,
  embedded-font shaping, shared rendering layout, CPU painter, input encoding, and in-memory
  clipboard) to `wasm32`, omitting PTYs, native windowing, `wgpu`, SQLite, and OS worker processes.
- **Standalone terminal self-test:** Builds an interactive capability-probing TUI using only the VTE
  parser and shared protocol test fixtures, independent of the desktop emulator and rendering stack.
