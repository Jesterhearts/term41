# term41 Architecture

This document describes how `term41` is designed and built. It has two parts:

1. **Terminal architecture:** how the desktop application runs, schedules work across processes and
   threads, moves data between a PTY and the screen, renders frames, and enforces security
   boundaries.
1. **Crate architecture:** how the Cargo workspace divides the system into focused crates, how those
   crates depend on one another, and how Cargo features select build targets such as GPU desktop,
   software-only desktop, and WebAssembly.

______________________________________________________________________

## Part 1: Architecture of the Terminal

### 1. Design Goals

Four engineering goals shape the runtime design of `term41`:

- **Fast startup:** Target under 100 ms from launch to first paint. A new window paints immediately
  on the CPU with an embedded font while GPU initialization and system font discovery run in the
  background.
- **Responsive input under heavy output:** Target under one frame of latency even during high-volume
  output such as `cat bigfile`. PTY read-ahead is bounded, parsing runs in short time-budgeted
  batches that release the terminal lock fairly between small slices, snapshots publish through a
  lock-free triple buffer, and the PTY input queue reserves interrupt headroom for `Ctrl+C`.
- **Explicit isolation:** Blocking OS clipboard calls, untrusted Lua scripts, and explicit CLI
  commands are isolated in separate processes. Within the UI process, event handling, rendering, PTY
  I/O, and escape-sequence parsing run on distinct threads or executors.
- **Security by default:** Escape sequences from a PTY (including remote SSH sessions) are treated
  as untrusted input. Features that read local data, write outside standard terminal output, or
  change local behavior are denied or require per-request approval unless configured otherwise.

### 2. Process Model

A single `term41` binary serves multiple process roles based on its first command-line argument
(`term41::cli::FirstArg` in `src/lib.rs` and `src/main.rs`):

- **Shared desktop instance (default shell launches):** When launched with no command or with a
  `terminal://` URI, `src/instance.rs` runs an election using a per-version lock file and local
  authenticated TCP endpoint. If a matching `term41` version is already running, the new process
  forwards its launch request (working directory, environment snapshot, and Unix `umask`) to the
  existing master process and exits. If no matching instance exists, the process becomes the master.
  Only windows in the same process can transfer tabs between each other.
- **Dedicated desktop instance (explicit commands):** Launches with an explicit command
  (`term41 CMD ...` or `term41 --cmd COMMAND_STRING`) bypass the broker and run in their own
  independent process so external supervisors track the right process lifetime and exit status.
- **Clipboard worker (`--internal-clipboard-worker`):** Spawned on demand by `clip41` using
  `runtime41::worker_executable()` (`/proc/self/exe` on Linux so upgrades do not break running
  processes). Isolates blocking platform clipboard APIs behind bounded waits, with an in-memory
  fallback if the system clipboard is unavailable.
- **Lua script workers (`--internal-script-worker`):** Spawned by `scripting41`, one worker process
  per discovered `.lua` script (up to eight per window). Each worker runs Lua 5.4 inside a sandbox
  with a 16 MiB Lua heap cap, instruction limits, a 3-second response timeout, and per-script opt-in
  capabilities (`filesystem`, `shell`, `process_info`, `resource_usage`).
- **Windows GUI launcher (`term41-desktop.exe`, optional):** Built from `src/windows_launcher.rs`
  when `windows-desktop-launcher` is enabled. Starts the adjacent `term41.exe` without opening a
  console window and displays a dialog if startup fails without an attached `stderr`.

#### Memory Allocator Policy

`src/allocator.rs` selects a permanent global allocator before the first Rust heap allocation:

- Main `term41` processes use `mimalloc` to avoid multi-arena retention across window open and close
  cycles. `AppHost` schedules a 1-second debounced background purge when windows or tabs close, and
  retiring blocking worker threads call `reclaim_current_thread`.
- Internal clipboard and script workers -- and Linux processes running under a tight `RLIMIT_AS`
  ceiling -- select `std::alloc::System` so `mimalloc` arena reservations do not exhaust worker
  address-space budgets.

### 3. Concurrency and Threading Model

Inside a desktop `term41` process, work is divided across five thread groups (four in software-only
mode):

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ Main / UI Thread (winit EventLoop: AppHost + WindowHost per window)     │
│  - Owns native windows, WindowSession (TabSplits, FontSystem,           │
│    ScriptPresentation, wallpaper state), unified PaneSessions, modals,  │
│    input/IME routing, and command editor                                │
│  - Runs synchronous cross-window tab transfers and single-instance IPC  │
│  - Software mode: paints frames directly via StartupPresenter           │
│    (zero per-window render threads)                                     │
└───────────────┬─────────────────────────────────────────^───────────────┘
                │ RenderCommand (GpuCommandQueue)         │ AppEvent
                │ + Arc<Mutex<SharedPresentation>>        │ (WindowMessage,
                v                                         │  TabMessage,
┌───────────────────────────────────────────┐             │  WindowLifecycle)
│ Optional GPU Presenter Thread             │             │
│ (GpuPresenter, only while GPU is active)  ├─────────────┘
│  - Drives renderer_hw41 (wgpu) from       │      ┌──────────────────────────┐
│    PaneRenderHandles + SharedPresentation │<────>│ gpu-prepare thread(s)    │
│  - Wakes on RenderWake from commands or   │      │ (BoundedSlots(8),        │
│    published terminal snapshots           │      │  SharedGpu init/reuse)   │
└───────────────^───────────────────────────┘      └──────────────────────────┘
                │ TermSnapshotOutput
                │ (lock-free triple_buffer)
                │ + RenderWake
┌───────────────┴─────────────────────────────────────────────────────────┐
│ Terminal Parser Runtime (terminal41::thread, 2-4 "term-parser" threads) │
│  - One async task per terminal session                                  │
│  - Drains PtyReader in 4 KiB slices / 4 ms batches (fair unlock)        │
│  - Runs vtepp + osc41 + TerminalProcessor -> publishes TermSnapshot     │
└───────────────^─────────────────────────────────────────┬───────────────┘
                │ Bounded 128 KiB ring (PtyReader)        │ PtyReplyWriter /
                │ + coalesced Notify                      │ PtyWriter (bounded)
┌───────────────┴─────────────────────────────────────────v───────────────┐
│ Shared I/O Reactor (runtime41::io_runtime, 2 "term-io" threads)         │
│  - Unix async PTY pump (Windows ConPTY uses dedicated OS pipe threads), │
│    child exit watchers, instance IPC broker, desktop notifications      │
│ Shared Blocking Pool (runtime41::spawn_blocking, bounded workers)       │
│  - Finite blocking work (font/config I/O, shell history, file saves)    │
│ Dedicated History Thread ("history-writer", started lazily on demand)   │
│  - Owns the HistoryStore (SQLite) directly behind a bounded queue       │
└─────────────────────────────────────────────────────────────────────────┘
```

#### Key Ownership Rules

- **UI thread (`AppHost` and `WindowHost`):** Owns the `winit` event loop, the `WindowTable`
  (mapping native `WindowId` to generation-stamped `WindowAddress`), and one `WindowHost` per open
  window. Each `WindowHost` owns its `WindowSession` (`TabSplits`, `FontSystem`,
  `ScriptPresentation`, wallpaper state, config reloads), modal and overlay state, and all
  `PaneSession`s in a single `ViewId -> PaneSession` map (`InputRuntime::endpoints`). Each
  `PaneSession` owns one `TerminalThread` (declared before `Pty` and `PtyWriter` so closing a pane
  stops the parser task before closing the PTY), `Pty`, `PtyWriter`, foreground process-group
  handles, output recorder, `CommandEditor`, and shared `Arc<Mutex<Terminal>>`,
  `Arc<Mutex<TermSnapshotOutput>>`, and `Arc<SessionRoute>` handles.
- **Optional GPU presenter thread (`GpuPresenter` in `src/renderer/hardware.rs`):** Exists only
  while a window is actively GPU-rendered (`GpuState::Active`). It is a pure presentation loop
  driving `renderer_hw41::Renderer` from `RenderCommand`s sent over `GpuCommandQueue`,
  `PaneRenderHandle`s (holding `Weak<TerminalThread>` so closing a pane stops its parser even before
  the presenter drains the scene update), and `Arc<Mutex<SharedPresentation>>` (UI-only overlay,
  hover, toast, and command-editor presentation state). Software-only builds and fallback windows
  spawn zero render threads.
- **Shared snapshot output handoff:** While `triple_buffer` is lock-free between the parser task and
  the consumer side, wrapping `TermSnapshotOutput` in `Arc<Mutex<TermSnapshotOutput>>` lets
  `StartupPresenter` on the UI thread read snapshots during software presentation and hand
  presentation cleanly to `GpuPresenter` in GPU mode.
- **Shared I/O and blocking pools (`runtime41`):** Outlive individual windows so PTY exit drains and
  IPC replies finish cleanly even as windows open and close. On Unix, PTY read and write pumps run
  asynchronously on `io_runtime` (`AsyncFd`); on Windows, ConPTY uses dedicated OS threads for
  blocking pipe I/O.
- **Dedicated history thread (`src/history_runtime.rs`):** Started lazily on first persistent
  history use, owns the SQLite `HistoryStore` directly behind a bounded queue and condvar wakeup,
  and polls for external database changes while watching is enabled. On shutdown, `HistoryWriter`
  drains queued jobs up to a bounded grace deadline and drops the SQLite connection on that thread
  so WAL checkpoints stay off the UI thread.
- **Bounded parser pool (`terminal41::thread`):** Keeps heavy terminal parsing off the 2-thread I/O
  reactor and limits parser concurrency to 2-4 worker threads so many streaming tabs cannot saturate
  the machine.

### 4. End-to-End Dataflow

Data flows through two decoupled paths: the output path (child process to pixels) and the input path
(user input to child process).

```text
OUTPUT PATH (PTY -> Screen)
===========================
Child PTY -> pty-pipe41 (64 KiB read -> 128 KiB ring)
          -> terminal41 task (4 KiB slices, 4 ms budget, fair unlock)
               ├── tee bytes -> output_recording (if active)
               ├── vtepp + osc41 -> TerminalProcessor -> PaneCore + ClientView
               ├── TerminalEffects -> PtyReplyWriter (replies) + AppEvent::Tab (UI)
               └── Arc<TermSnapshot> -> triple_buffer -> host reports -> RenderWake
          -> frame_prep (collect snapshots + SharedPresentation)
          -> GpuPresenter (renderer-hw41) OR UI-thread StartupPresenter (renderer-sw41) -> Window

INPUT PATH (User -> PTY)
========================
winit event -> AppHost -> WindowHost
               ├── ModalInput (permissions, confirms, palette, picker, history, recording)
               ├── Menu overlay (TabContextMenu, GutterPopup)
               ├── Tab-local (Find search -> CommandEditor)
               └── Terminal pane -> capture InputMirror under fair Terminal lock
                                 -> input-encoding41 / terminal41::host
                                 -> PtyWriter (bounded queue + interrupt headroom) -> Child PTY
```

#### Output Path Details

1. **Bounded PTY buffering (`pty-pipe41`):** The PTY reader pumps chunks up to 64 KiB into a 128 KiB
   bounded ring buffer and coalesces wakeups to the terminal task. Keeping read-ahead small prevents
   interactive signals such as `Ctrl+C` from waiting behind megabytes of buffered output. When a
   child exits, a bounded exit-drain window flushes trailing output before closing the stream.
1. **Budgeted parsing and fair locking (`terminal41`):** Each session's async task wakes, drains the
   ring in 4 KiB slices within a 4 ms batch budget, and yields cooperatively so busy tabs share CPU
   time. Between slices, the worker releases `Arc<Mutex<Terminal>>` with
   `parking_lot::MutexGuard::unlock_fair` so a waiting UI thread can read input modes after at most
   one slice instead of waiting for an entire batch. When DEC smooth scrolling (`DECSCLM`, mode
   `?4`) is enabled on small bursts, the loop paces scrolling line by line; during synchronized
   updates (`DECSET 2026`) or large bursts, pacing is skipped.
1. **Pull parsing and bounded strings (`vtepp`, `osc41`):** `vtepp` scans contiguous printable ASCII
   runs in its ground state with runtime SIMD dispatch (`pulp`: AVX2, SSE2, or scalar). OSC and APC
   strings use command-specific byte limits (16 KiB for titles, directories, hyperlinks, and text
   sizing; 128 KiB for general OSC metadata; 32 MiB ceiling for bulk graphics and transfers) and
   30-second inactivity timeouts. Even discarded strings scan to their terminator so leftover
   payload bytes cannot leak onto the screen as ordinary text.
1. **Canonical state and push view updates (`terminal41`):** `TerminalProcessor` applies actions to
   `PaneCore` (primary and alternate `Screen` buffers, scrollback rows, `CommandArchive` command
   blocks, VT420 page memory, status line, inline graphics, hyperlinks, and palette/mode state).
   Every mutation synchronously pushes row-generation, selection, and incremental search
   invalidations to all attached `ClientView`s.
1. **Effects, snapshots, titles, and render wake:** At the end of each batch, the worker first
   delivers the batch's `TerminalEffects` -- writing protocol replies (such as DA/DSR/DECRPM/color
   queries) back to the PTY via `PtyReplyWriter`, and forwarding bell, clipboard/file requests,
   downloads, and host notifications to the UI thread. It then flushes palette updates, builds an
   `Arc<TermSnapshot>` (carrying per-row monotonic generation counters so renderers skip unchanged
   rows) and publishes it into `triple_buffer`, drains and delivers any pending host reports (such
   as resize, color-scheme, or visibility reports), and finally wakes the render thread via
   `RenderWake` through `SessionRoute`. In software mode, snapshot wakes notify the UI thread's
   `host_wake`; in GPU mode, snapshot wakes notify `gpu_wake` directly and also notify `host_wake`
   whenever active window title or tab activity metadata changes so `WindowHost` and
   `ScriptPresentation` update the native window title directly on the UI thread.
1. **Synchronized output (`DECSET 2026`):** While synchronized output is active, the renderer holds
   the previously presented scene until the application ends the synchronized update or the safety
   timeout expires.

#### Input Path Details

1. **Layered ownership (`src/window_host/state.rs`, `src/window_host/input.rs`):** `WindowHost`
   routes keyboard, mouse, paste, and IME events in three tiers:
   - **Modal dialogs (`ModalInput`):** permission prompts, confirmations, close-recording prompts,
     command palette and window picker, history deletion, and active recording modals.
   - **Menu overlays (`InputOverlay`):** tab context menu and gutter popup.
   - **Tab-local owners (`LocalKeyOwner`):** scrollback search (`Find`), then the optional
     `commands41` command editor, and finally the focused terminal pane.
1. **Input mode snapshot (`terminal41::InputMirror`):** For terminal-bound events,
   `PaneSession::input_mirror()` captures an `InputMirror` snapshot (keyboard protocol modes, mouse
   tracking/encoding modes, DEC UDK tables, and shell integration phase) by briefly locking
   `Arc<Mutex<Terminal>>`. Because the parser task unlocks fairly after every 4 KiB slice, UI input
   handling does not stall behind long parse batches.
1. **Protocol encoding and bounded PTY input (`input-encoding41`, `terminal41::host`,
   `pty-pipe41`):** Key presses, repeats, releases, and IME commits are encoded under Kitty keyboard
   protocol, xterm `modifyOtherKeys`, legacy keyboard modes, VT52 mode, or DEC UDKs. Mouse events
   and DEC locator events are encoded against the displayed `HostMouseRowMap`. User input goes
   through `PtyWriter` and terminal replies go through `PtyReplyWriter` (which does not keep PTY
   input open once `PtyWriter` drops); both share a bounded input queue with reserved interrupt
   headroom so `Ctrl+C` still gets through during large pastes or reply bursts, and guarded replies
   re-verify the foreground process group before each native write.

### 5. Windows, Tabs, Split Panes, and View Identity

`term41` separates four levels of identity so tabs and panes can move, split, and close safely:

- **`WindowAddress` (`src/app_events.rs`):** Pairs a native `winit::window::WindowId` with a
  monotonic generation number. Stale messages from background tasks for a closed window are dropped
  even if the OS reuses the numeric window ID.
- **`TabId` (`renderer41`):** Identifies one tab-bar entry.
- **`ViewId` (`view41`):** Identifies one terminal pane session (one unified `PaneSession` owning
  `Pty`, `PtyWriter`, `Terminal`, `TerminalThread`, `SessionRoute`, `CommandEditor`, and output
  recorder). Worker replies (`AppEvent::Tab(ViewId, TabMessage)`) are addressed by `ViewId`, and
  `AppHost` routes them through `WindowTable::tab_owner_mut` so in-flight replies follow a session
  if its tab moves to another window.
- **`SplitTree` (`src/split.rs`):** Each tab owns a non-empty binary tree of `ViewId` leaves and
  `SplitNodeId` branches (`Horizontal` or `Vertical`, clamped ratio in `[0.1, 0.9]`), plus tracked
  focus and zoom state. A layout pass produces exact `ViewRect` rectangles and divider geometry for
  both hit-testing and rendering.

#### Single-View and Multi-View Terminal State

Inside `terminal41`, canonical per-pane emulation state lives in `PaneCore`, while per-viewer state
(scrollback offset, selection, incremental search, per-row snapshot generations, and client grid
size) lives in `ClientView`.

- `Terminal` composes one `PaneCore` with one embedded `ClientView`; this is what both the desktop
  application and `web41` currently instantiate per session.
- `PaneSession` and `InputMirror` change-tracking exist in `terminal41` as library abstractions for
  multi-view sessions or replicated frontends, pushing every mutation synchronously to zero or more
  attached `ClientView`s so no view can drift out of sync.

#### Cross-Window Tab Transfer and Grid Synchronization

- **Tab transfers (`src/app/tab_move.rs`, `src/session/tab.rs`):** Dragging a tab onto another
  window's tab bar, dropping it outside a window, or using `Move Tab to Window` packs the tab's
  `SplitTab` and all its `PaneSession`s into a `TabGroup`. Because `WindowHost` owns every pane on
  the UI thread, moving a tab into a presented existing window executes synchronously on the UI
  thread without restarting any PTY or coordinating background render threads. Existing windows must
  present their first frame (`is_launch_presented()`) before accepting dropped tabs, and unpresented
  windows reject per-tab/pane topology mutations until first presentation so a closing or failed
  transfer window can synchronously restore its `TabGroup` to the source window. `SessionRoute`
  tracks a monotonic `PresenterId` owner so stale frames from a prior presenter cannot commit onto a
  detached or moved pane, while preserving the last complete presented scene and pending permission
  queues across the move.
- **Grid and PTY sync (`view41::sync`):** `view41` computes cell pitch, gutter width, and grid
  dimensions `(cols, rows)` from font metrics and pane `ViewRect`s, and synchronizes `Terminal` and
  OS PTY sizes with retry handling when resizes occur rapidly.

### 6. Rendering Pipeline

`term41` uses a dual-backend rendering design that shares layout, text shaping, row caching, and UI
overlay models (`renderer41` + `font41`) across both CPU (`renderer-sw41`) and GPU (`renderer-hw41`)
backends.

#### Fast Software Startup and GPU Handoff

1. **Immediate software presentation:** When a window opens, `AppHost` creates a software
   `StartupPresenter` (`renderer-sw41`) using the embedded Fairfax HD font (so font discovery never
   blocks first paint) and paints immediately on the UI thread. Before the first frame is presented,
   `StartupInput` and `WindowHost` intentionally drop user input (`KeyboardInput`, `MouseInput`,
   `MouseWheel`, and `Ime::Preedit`/`Ime::Commit`) and cancel any IME composition started before
   first paint so pre-presentation typing cannot target an unpainted surface. Only the latest
   window-manager state per category (focus, modifiers, cursor position, occlusion, IME enabled
   state, and session-setup resize/scale changes) is coalesced and applied without sending terminal
   reports to the PTY.
1. **Background initialization and process-wide `SharedGpu`:** Simultaneously, `font41` discovers
   configured system fonts on a background thread, and (when `hardware-accelerated` is enabled)
   `WindowHost` starts `Renderer::prepare` on a `gpu-prepare` thread bounded by `BoundedSlots(8)`.
   `Renderer::prepare` initializes or reuses a process-wide `SharedGpu` (instance, adapter, device,
   queue, samplers, bind-group layouts, and shared resources) keyed by `PowerPreference`, so
   additional windows in the same process reuse the existing GPU device and open faster. Render
   pipelines are compiled lazily per surface `TextureFormat` when a window surface attaches and
   cached on `SharedGpu`.
1. **Seamless handoff:** Once `SharedGpu` preparation completes and no closing modal blocks handoff,
   the UI thread releases `StartupPresenter` and spawns the per-window `GpuPresenter` thread driving
   `renderer_hw41::Renderer`, synchronizing the active scene, fonts, and wallpaper state over
   `GpuCommandQueue`.
1. **Software-only builds and fallback:** When compiled with `--no-default-features` (no
   `hardware-accelerated`), or if GPU initialization, surface creation, or device health fails at
   runtime, the window runs or falls back to software rendering with zero render threads and without
   closing any session. `WindowHost` processes session work, config reloads, and script updates
   directly on the UI thread and paints frames via `StartupPresenter`.

#### Backend Details

- **Software backend (`renderer-sw41`):** Renders into a `Vec<u32>` pixel buffer using `Painter`,
  per-row paint caches, a glyph bitmap cache, and `softbuffer` for opaque windows and X11
  transparent visuals. Translucent windows on Wayland, macOS, and Windows use dedicated
  alpha-preserving presenters (`WaylandAlphaSurface`, CoreGraphics/Quartz, and Win32 GDI) so
  premultiplied `0xAARRGGBB` buffers reach the compositor intact. The same pure-Rust `Painter`
  powers the browser demo (`web41`) without any windowing dependencies.
- **GPU backend (`renderer-hw41`):** Built on `wgpu`, selecting Metal on macOS, DX12 on Windows
  (using DirectComposition for translucent alpha), and Vulkan (default, with on-disk pipeline
  caching) or OpenGL on Linux. It maintains a shelf-packed `GlyphAtlas` and `ImageAtlas`, per-pane
  row geometry caches, dedicated WGSL pipelines for backgrounds, foreground glyphs, inline images,
  wallpapers, and composited layers, and an optional ping-pong post-processing chain that compiles
  Shadertoy-style GLSL shaders via `naga`.
- **Backdrop blur (`blur41`):** Applies OS/compositor backdrop blur behind translucent windows
  (Wayland `ext-background-effect-v1` and KDE KWin blur, X11, macOS AppKit, Windows DWM).

### 7. Configuration, Shell Features, and Security Boundaries

- **Live configuration (`config41`):** Stores the active `Config` in a lock-free `ArcSwap` and
  watches `config.toml`, completion catalogs, and `scripts/*.lua` via `notify` with debounced
  reloads. Invalid saves are logged and leave the last valid configuration active. Lowering
  `scrollback_lines` or persistent history limits trims stored data only after explicit approval via
  `Apply history limits` in the command palette. Config reloads read the non-blocking in-memory
  wallpaper cache (`CACHED_WALLPAPER`) while wallpaper discovery runs off-thread during window
  preparation so reloads and launch critical paths do not block on disk I/O.
- **Shell integration (`hooks41`):** Optionally installs startup hooks for bash (when not using
  native POSIX startup), zsh, fish, nushell, and PowerShell. For bash, zsh, fish, and PowerShell,
  `hooks41` generates a per-session prompt authentication token so `terminal41` can distinguish
  hook-emitted prompt markers from ordinary program output; Nushell hooks do not use a prompt token.
  Because other processes running under the same user account can read that token, it protects
  against unauthenticated or remote output rather than local same-account processes.
- **Command editor and history (`commands41`, `history41`, `shellhist41`,
  `src/history_runtime.rs`):** Provides an optional terminal-agnostic command editor with Vim/Emacs
  editing, syntax highlighting, undo, and path/subcommand completions. Persistent per-directory and
  global history is stored in SQLite (`history41`) through an asynchronous `HistoryWriter` worker;
  existing shell history files can be imported on demand via `shellhist41`.
- **Output recording (`src/output_recording.rs`):** Tees raw PTY output chunks from the terminal
  task to disk under size and retention quotas, draining buffered prefixes cleanly on close.
- **Security enforcement and `PermissionQueue`:** Untrusted protocol requests do not execute inside
  `terminal41` without policy checks, and interactive approvals serialize through a bounded
  per-window `PermissionQueue` (`src/window_host/permissions.rs`):
  - **Clipboard (OSC 52, OSC 5522, OSC 1337 `Copy`):** Governed by `[security.clipboard]` (defaults
    to `"ask"` for reads and writes). Prompted reads and OSC 5522 paste-event captures require a
    verifiable foreground process group (`foreground41`) and cancel if it is missing or changes,
    whereas automatic reads under `read = "allow"` skip the foreground check (while still enforcing
    size limits).
  - **Kitty file media (`image41`, `media-io41`):** `security.kitty_graphics.files` defaults to
    `"ask"` for local files (`t=f`), and `security.kitty_graphics.temporary_media` defaults to
    `false` for temporary files (`t=t`) and shared memory (`t=s`).
  - **Downloads, links, and raw pastes:** iTerm2 and Kitty OSC 5113 downloads always require user
    approval and a system save dialog (`src/window_host/downloads.rs`). Opening hyperlinks and
    pasting control characters when bracketed paste is off also route through `PermissionQueue`
    confirmation prompts.
  - **Opt-in protocol features and notifications:** VT420 macros, DEC UDKs, host window resizes,
    screen checksums (`DECRQCRA`), host-triggered protocol notifications (OSC 9, 99, 777 via
    `security.features.notifications`), and Lua script capabilities (`scripting41`) all default to
    denied. By contrast, local command-completion desktop notifications for unfocused windows
    (`shell_integration.notify_on_finish`, delivered through `notify41`) are emulator-originated and
    enabled by default.

______________________________________________________________________

## Part 2: Crate Architecture

### 1. Workspace Overview and Layering Principles

The repository is a Cargo workspace of **31 crates**: the root `term41` crate (which builds the
`term41` library, the `term41` desktop binary, and the optional `term41-desktop` Windows launcher)
plus **30 member crates**.

Four structural principles govern the workspace layout:

1. **Acyclic, layered dependencies:** Leaf crates hold shared data types, platform handles, and
   low-level utilities. Higher layers compose protocol parsers, host subsystems, emulation state,
   rendering primitives, rendering backends, and finally application frontends.
1. **Feature-gated portability (including WebAssembly):** Core crates default to or support pure
   Rust without OS/PTY/GPU dependencies (`config41`, `font41`, `image41`, `clip41`, `terminal41`,
   `view41`, `renderer41`, `renderer-sw41`, `input-encoding41`). Desktop capabilities are enabled
   through explicit features (`file-config`, `system-fonts`, `system-clipboard`, `native-session`,
   `file-media`, `wallpaper`, `window`, `pty`, `hardware-accelerated`). This lets `web41` run the
   exact same parser, emulator, font shaper, and software renderer in a browser on
   `wasm32-unknown-unknown`.
1. **Quarantined `unsafe` code:** Pure logic and data crates (such as `command-data41`,
   `commands41`, `demos41`, `font41`, `history41`, `image41`, `renderer41`, `selftest41`, `view41`,
   `vte-mode41`, and `web41`) enforce `#![forbid(unsafe_code)]`, while other platform-aware library
   crates enforce `#![deny(unsafe_code)]` with narrowly scoped FFI opt-ins. Low-level OS integration
   is isolated into small dedicated crates (`linux-handles41`, `media-io41`, `foreground41`,
   `blur41`, `notify41`, `pty-pipe41`).
1. **Reusable verification and demo crates:** VT test sequences and reply parsers live in `demos41`,
   shared by the interactive terminal self-test binary (`selftest41`) and the browser demo
   (`web41`).

### 2. Dependency Layer Diagram

The workspace forms a directed acyclic graph (DAG). The diagram below groups the 31 crates into five
dependency layers from bottom to top. Every normal workspace dependency points within the same layer
(shown with arrows) or to a lower layer; no crate depends on a higher layer.

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 5: Applications, Demos, and Self-Testing                               │
│   term41 (desktop app + term41-desktop)   web41 (WASM)   selftest41          │
│                                                  └──> demos41 <──┘           │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 4: Rendering Stack                                                     │
│   renderer-hw41 (wgpu)      renderer-sw41 (CPU / softbuffer)                 │
│                        └──> renderer41 (shared layout, overlays, row cache)  │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 3: Terminal Emulation and View Synchronization                         │
│   view41  ──>  terminal41                                                    │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2: Protocols, Media, Configuration, PTY, and Host Subsystems           │
│   osc41 ──> image41 ──> vtepp       pty-pipe41 ──> foreground41, hooks41     │
│     └──> config41   input-encoding41   font41   clip41                       │
│   commands41   history41   shellhist41   scripting41   notify41   blur41     │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1: Foundation, Shared Data, and Platform Boundaries                    │
│   runtime41 ──> utils41   vte-mode41   command-data41                        │
│   linux-handles41         media-io41                                         │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 3. Crate Reference by Layer

Workspace dependencies listed below are normal (non-dev) dependencies between crates in this
workspace. A `?` suffix marks an optional feature-gated dependency, and target qualifiers (such as
`(Linux)`, `(Windows)`, `(macOS/Windows)`, or `(wasm32)`) mark target-conditional dependencies.

#### Layer 1: Foundation, Shared Data, and Platform Boundaries

| Crate             | Workspace Dependencies | Responsibility and Notable Features                                                                                                                                                                                                                                                                |
| ----------------- | ---------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `utils41`         | (none)                 | Shared leaf helpers: environment lookup, allocator env scrubbing, file stamps and regular-file checks, shell path detection, PNG/base64/palette helpers, `web-time` wrapper, and worker process helpers. Feature-gated (`base64`, `palette`, `png`, `regular-file`, `web-time`, `worker-process`). |
| `runtime41`       | `utils41`              | Process-wide async I/O runtime (`io_runtime`, 2 `term-io` threads), bounded blocking worker pool (`spawn_blocking` with retire hook), `RenderWake` / `Redraw` signaling, `BoundedSlots` concurrency limiters, and `worker_executable()`.                                                           |
| `vte-mode41`      | (none)                 | Shared terminal mode types (`ConformanceLevel`, `C1Mode`, `TextMode`, `KeyboardModes`, `KittyFlags`, `KittyKeys`, `LegacyKeys`, `ModifyOtherKeys`, UDK selectors) used by `vtepp`, `input-encoding41`, and `terminal41` without creating circular dependencies.                                    |
| `command-data41`  | (none)                 | Pure data types shared across `config41`, `commands41`, `history41`, `shellhist41`, and `renderer*`: `CommandLineView`, `EditorSelection`, `HighlightSpan`, completion structs, and history replay retention rules.                                                                                |
| `linux-handles41` | (none)                 | Linux-only (`wayland`, `x11` features) non-owning wrappers for borrowing raw X11 and Wayland handles from `winit` (`raw-window-handle`) safely across `blur41`, `renderer-sw41`, and `term41`.                                                                                                     |
| `media-io41`      | (none)                 | macOS and Windows native operations for safely snapshotting client-owned graphics buffers (shared memory and temporary files) for Kitty graphics `t=t` and `t=s` payloads.                                                                                                                         |

#### Layer 2: Protocols, Media, Configuration, PTY, and Host Subsystems

| Crate              | Workspace Dependencies                                           | Responsibility and Notable Features                                                                                                                                                                                                                                                                                                |
| ------------------ | ---------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `vtepp`            | `vte-mode41`                                                     | Pull-based VTE escape-sequence state machine (`Parser::parse`) with runtime SIMD ASCII ground-state scanning (`pulp`), UTF-8 boundary handling, and caller-selected OSC/APC payload length limits up to 32 MiB.                                                                                                                    |
| `input-encoding41` | `vte-mode41`                                                     | Encodes keyboard events and IME commits into terminal byte streams for Kitty keyboard protocol, xterm `modifyOtherKeys`, legacy modes, keypad modes, and VT52. Optional `winit` feature maps `winit` key events.                                                                                                                   |
| `config41`         | `command-data41`, `runtime41?`, `utils41`                        | Full TOML configuration schema, deserialization with unknown-key warnings, color palettes, keybindings, pane settings, security policies, and limits. Optional `file-config` feature adds `ArcSwap` global storage and debounced `notify` live reloads; optional `winit` feature binds key types.                                  |
| `font41`           | `utils41`                                                        | Font discovery (`fontdb`, behind `system-fonts` feature), ordered fallback chains ending in embedded Fairfax HD, HarfBuzz text shaping (`harfrust`), and glyph rasterization (outlines, COLR v0/v1, SVG via `resvg`, bitmap emoji, DRCS soft fonts).                                                                               |
| `image41`          | `media-io41?` (macOS/Windows), `runtime41?`, `utils41`, `vtepp?` | Image decoding (PNG, JPEG, optional GIF/video via pure-Rust `oxideav`), Sixel decoder, Kitty graphics protocol and placement index, iTerm2 inline image framing (`iterm-framing`), and animated wallpaper playback (`wallpaper`). Optional `file-media` enables local/temp/shm reads. Includes fuzz target (`image41/fuzz`).       |
| `osc41`            | `config41`, `image41`, `vtepp`                                   | Stateless OSC payload parsers (titles, OSC 4/10/11/12/21 colors, OSC 7 directories, OSC 8 hyperlinks, OSC 66 Kitty sized text, OSC 1337 iTerm2 metadata/queries) and per-command byte limit lookup (`command_limit`). Includes benchmarks and fuzz target (`osc41/fuzz`).                                                          |
| `clip41`           | `utils41`                                                        | Clipboard gateway with bounded waits, multi-MIME support (for OSC 52 and Kitty OSC 5522), and graceful in-memory fallback. Feature `system-clipboard` adds OS backends (`arboard`, X11, macOS AppKit, Windows) and re-exec worker process support; `wayland-data-control` adds `wl-clipboard-rs` / `zwlr_data_control_manager_v1`. |
| `foreground41`     | `runtime41` (Windows)                                            | Best-effort foreground process-group and working-directory inspection (Unix process groups; Windows child-process monitoring via `JobMonitor`). Used for new-tab CWD inheritance, idle job notifications, and prompted clipboard read verification.                                                                                |
| `hooks41`          | `utils41`                                                        | Detects user shells (`bash`, `zsh`, `fish`, `nushell`, `powershell`) and prepares opt-in shell integration scripts, temporary hook directories, and per-session prompt authentication tokens (all supported shells except Nushell).                                                                                                |
| `pty-pipe41`       | `foreground41`, `hooks41`, `runtime41`, `utils41` (Windows)      | Cross-platform PTY spawning (`pty-process` on Unix, ConPTY on Windows), `PtyReader` (64 KiB read chunks, 128 KiB bounded ring buffer, exit-drain windows), `PtyWriter` / `PtyReplyWriter` (bounded input queue with interrupt headroom), resize/foreground control, and `test-support` feature.                                    |
| `commands41`       | `command-data41`, `utils41`                                      | Terminal-agnostic command line editor (`CommandEditor`) with shell lexing, syntax highlighting, Vim/Emacs modes, undo/redo, fuzzy history navigation (`nucleo-matcher`), and path/subcommand completion.                                                                                                                           |
| `history41`        | `command-data41`, `utils41`                                      | Synchronous SQLite (`rusqlite`, bundled) store for persistent per-directory and global command history, with retention trimming, recovery, paged queries, and targeted deletion.                                                                                                                                                   |
| `shellhist41`      | `command-data41`, `utils41`                                      | Reads existing shell history from disk or bounded shell provider subprocesses (bash, zsh, fish, etc.) with size limits and timeouts.                                                                                                                                                                                               |
| `scripting41`      | `runtime41`, `utils41`                                           | Discovers up to eight `scripts/*.lua` files per runtime and supervises isolated `--internal-script-worker` processes running vendored Lua 5.4 (`mlua`) with memory/instruction/time limits and per-script capability gating.                                                                                                       |
| `notify41`         | `runtime41` (macOS/Windows), `utils41` (macOS/Windows)           | Native desktop notification service (D-Bus via `zbus` on Linux, `UNUserNotificationCenter` / `notify-rust` on macOS, WinRT Toast notifications on Windows, plus a no-op fallback).                                                                                                                                                 |
| `blur41`           | `linux-handles41` (Linux)                                        | Cross-platform OS/compositor backdrop blur facade (Wayland `ext-background-effect-v1` and KDE KWin blur, X11, macOS AppKit visual effects, Windows DWM).                                                                                                                                                                           |

#### Layer 3: Terminal Emulation and View Synchronization

| Crate        | Workspace Dependencies                                                                              | Responsibility and Notable Features                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ------------ | --------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `terminal41` | `clip41`, `config41`, `font41`, `image41`, `osc41`, `pty-pipe41?`, `utils41`, `vte-mode41`, `vtepp` | Core terminal emulator: `PaneCore`, `ClientView`, `Terminal`, `PaneSession`, primary/alternate `Screen` buffers, scrollback and command-block archive, VT420 page memory/rectangular ops/macros/UDKs/status lines, Kitty/iTerm2/xterm/Glyph protocols, selection and incremental regex search, `InputMirror`, and `triple_buffer` `TermSnapshot` publishing. Optional `native-session` adds `TerminalThread` and the Tokio parser runtime; `file-media` forwards to `image41/file-media`. |
| `view41`     | `font41`, `pty-pipe41?`, `terminal41`                                                               | Single terminal view identity (`ViewId`), viewport and gutter geometry (`ViewRect`, `ViewMetrics`, `ViewViewport`), and grid-to-PTY size synchronization (`sync_view_grid`, `retry_view_pty_size` under the `pty` feature).                                                                                                                                                                                                                                                               |

#### Layer 4: Rendering Stack

| Crate           | Workspace Dependencies                                                                                                         | Responsibility and Notable Features                                                                                                                                                                                                                                                                                                         |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `renderer41`    | `command-data41`, `config41`, `font41`, `terminal41`, `utils41`, `view41`                                                      | Backend-independent rendering logic: `SplitFrame`, `PaneFrame`, `TabBarLayout`, gutter popups, consent and permission modal cards, sticky prompt layout, row shaping caches, text decorations, and cursor/blink timing.                                                                                                                     |
| `renderer-sw41` | `command-data41`, `config41`, `font41`, `image41`, `linux-handles41?` (Linux), `renderer41`, `terminal41`, `utils41`, `view41` | Pure-Rust CPU `Painter` (used directly by `web41` and for tab drag preview images) plus optional `window` feature providing `StartupPresenter`, `ImeCursorTracker`, `softbuffer`, and alpha-preserving Wayland/macOS/Windows presenters. Optional `oxideav` forwards to `image41`.                                                          |
| `renderer-hw41` | `command-data41`, `config41`, `font41`, `image41`, `renderer41`, `terminal41`, `view41`                                        | GPU renderer built on `wgpu` (Metal on macOS, DX12 on Windows, Vulkan or OpenGL on Linux), process-wide `SharedGpu` reuse, shelf-packed `GlyphAtlas` and `ImageAtlas`, per-pane cached geometry uploads, animated wallpaper textures, and GLSL/Shadertoy post-processing via `naga`. Features: `vulkan` (with pipeline caching), `oxideav`. |

#### Layer 5: Applications, Demos, and Self-Testing

| Crate           | Workspace Dependencies                                                                                                                                                                                          | Responsibility and Notable Features                                                                                                                                                                                         |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `term41` (root) | Direct dependencies across Layers 1-4 (all Layer 1-4 crates except `command-data41`, `foreground41`, `media-io41`, and `vte-mode41`, which are indirect; `linux-handles41` on Linux; `renderer-hw41?` optional) | Main desktop application binary (`term41`), public helper library (`src/lib.rs`: `cli`, `split`, `about`), optional Windows launcher binary (`term41-desktop`), and Criterion VTE parse benchmark (`benches/vte_parse.rs`). |
| `demos41`       | `vtepp`                                                                                                                                                                                                         | Fixed VT/Sixel/SGR/protocol test payloads and terminal reply parsers shared by `selftest41` and `web41`.                                                                                                                    |
| `selftest41`    | `demos41`, `vtepp`                                                                                                                                                                                              | Interactive TUI (`ratatui` + `crossterm`) binary (`cargo run -p selftest41`) for probing terminal capabilities and manually or automatically verifying VT, Kitty, iTerm2, mouse, keyboard, and inline media behavior.       |
| `web41`         | `clip41`, `config41`, `demos41`, `font41`, `input-encoding41` (wasm32), `renderer-sw41`, `terminal41`, `utils41`                                                                                                | WebAssembly (`wasm32-unknown-unknown`) browser demo rendering `terminal41` onto an HTML `<canvas>` using `renderer-sw41::Painter` and `clip41::Clipboard::in_memory()`.                                                     |

### 4. Feature Flags and Build Profiles

Cargo features at the workspace root and member crates control which backends and platform
integrations are compiled:

| Build Target          | Command / Features                                                                            | Active Backends and Omitted Components                                                                                                                                                                                                    |
| --------------------- | --------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Default desktop       | `cargo build --release` (`hardware-accelerated`, `oxideav`, `vulkan`, `wayland-data-control`) | GPU (`renderer-hw41`, Vulkan on Linux / Metal / DX12) with software startup and fallback (`renderer-sw41`), GIF/video decode (`oxideav`), Wayland data-control clipboard.                                                                 |
| GPU (OpenGL on Linux) | `--no-default-features --features hardware-accelerated`                                       | GPU via OpenGL on Linux (Metal/DX12 unchanged), no Vulkan pipeline cache, no `oxideav`, no Wayland data-control.                                                                                                                          |
| Software-only desktop | `--no-default-features`                                                                       | Drops `renderer-hw41` and `wgpu` entirely; renders via `renderer-sw41`. Add `--features oxideav` to keep GIF/video decoding.                                                                                                              |
| Windows GUI launcher  | `--features windows-desktop-launcher`                                                         | Adds the `term41-desktop.exe` GUI-subsystem wrapper binary alongside `term41.exe`.                                                                                                                                                        |
| Browser demo (WASM)   | `web41` (`wasm32-unknown-unknown`)                                                            | Pure-Rust `vtepp`, `osc41`, `terminal41`, `font41` (embedded Fairfax HD), `renderer41`, `renderer-sw41::Painter`, `input-encoding41`, and in-memory `clip41`. Excludes PTYs, `wgpu`, `winit`, SQLite, and OS workers.                     |
| Self-test suite       | `cargo run -p selftest41`                                                                     | Standalone TUI binary using workspace crates `demos41` and `vtepp` (plus external TUI/encoding crates such as `ratatui`, `crossterm`, `base64`, `unicode-width`, and Unix input helpers), without the desktop emulator or renderer stack. |
