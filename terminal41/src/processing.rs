use clip41::ClipboardKind;
use parking_lot::MutexGuard;

use crate::MouseButton;
use crate::MouseEventKind;
use crate::MouseModifiers;
use crate::Terminal;
use crate::TerminalEffects;
use crate::apply;
use crate::dcs;
use crate::dispatch;
use crate::host;
use crate::io;
use crate::report::write_visibility_report;

pub(crate) fn drain_host_reports(
    terminal: &mut Terminal,
    out: &mut Vec<u8>,
) {
    out.append(&mut terminal.pending_resize_report);
    out.append(&mut terminal.pending_color_scheme_reports);
    out.append(&mut terminal.pending_visibility_reports);
    if terminal.protocol.feature_permissions.clipboard.read == config41::PermissionPolicy::Allow {
        crate::io::clipboard::drain_clipboard_read(&mut terminal.pending_clipboard_read, out);
    } else {
        terminal.pending_clipboard_read = None;
    }
}

impl Terminal {
    /// Update the session view's visibility. Use `false` when it may be visible
    /// or when the host cannot determine visibility. Returns whether a new
    /// report is pending so the host can wake the terminal thread.
    pub fn set_view_hidden(
        &mut self,
        hidden: bool,
    ) -> bool {
        if self.view_hidden == hidden {
            return false;
        }
        self.view_hidden = hidden;
        if !self.modes.visibility_reporting {
            return false;
        }
        write_visibility_report(
            &mut self.pending_visibility_reports,
            self.modes.c1_mode,
            hidden,
        );
        true
    }
}

/// Effects produced by host-originated input routed back toward the PTY.
#[derive(Debug, Default)]
pub struct HostInputEffects {
    /// Bytes to write to the foreground PTY.
    pub host_bytes: Vec<u8>,
}

impl HostInputEffects {
    /// Return whether no host bytes were produced.
    pub fn is_empty(&self) -> bool {
        self.host_bytes.is_empty()
    }

    /// Append another effect batch.
    pub fn extend(
        &mut self,
        other: Self,
    ) {
        self.host_bytes.extend(other.host_bytes);
    }
}

/// Host-originated mouse event to be encoded for the foreground program.
#[derive(Debug, Clone, Copy)]
pub struct HostMouse {
    /// Mouse event kind.
    pub kind: MouseEventKind,
    /// Button associated with the event.
    pub button: MouseButton,
    /// Zero-based terminal column.
    pub col: u32,
    /// Zero-based terminal row.
    pub row: u32,
    /// Zero-based terminal-content x coordinate in physical pixels.
    pub pixel_x: u32,
    /// Zero-based terminal-content y coordinate in physical pixels.
    pub pixel_y: u32,
    /// Keyboard modifiers active during the event.
    pub mods: MouseModifiers,
}

/// How host-provided text should be pasted into the foreground program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteMode {
    /// Follow the foreground program's negotiated mode 2004 state.
    Terminal,
    /// Always wrap the text in bracketed-paste markers.
    Bracketed,
}

/// Host-originated input routed through the terminal engine boundary.
#[derive(Debug, Clone, Copy)]
pub enum HostInput<'a> {
    /// Window focus changed.
    FocusChanged {
        /// Whether the terminal window gained focus.
        focused: bool,
    },
    /// Mouse event occurred inside the terminal grid.
    Mouse(HostMouse),
    /// Paste the provided text.
    PasteText {
        /// Text to paste.
        text: &'a str,
        /// Paste wrapping behavior.
        mode: PasteMode,
    },
    /// Paste text from the selected clipboard.
    PasteFromClipboard {
        /// Clipboard selection to read from.
        kind: ClipboardKind,
    },
}

/// Apply one host-originated input event to terminal state and collect bytes
/// that should be written to the PTY.
pub fn apply_host_input(
    terminal: &mut Terminal,
    input: HostInput<'_>,
) -> HostInputEffects {
    let mut effects = HostInputEffects::default();

    match input {
        HostInput::FocusChanged { focused } => host::report_focus_change(
            &mut effects.host_bytes,
            terminal.modes.c1_mode,
            terminal.modes.focus_reporting,
            focused,
        ),
        HostInput::Mouse(mouse) => {
            host::mouse_report(
                &mut effects.host_bytes,
                terminal.modes.c1_mode,
                terminal.modes.mouse_tracking,
                terminal.modes.mouse_encoding,
                mouse.kind,
                mouse.button,
                mouse.col,
                mouse.row,
                mouse.pixel_x,
                mouse.pixel_y,
                mouse.mods,
            );
        }
        HostInput::PasteText { text, mode } => {
            let bracketed_paste = match mode {
                PasteMode::Terminal => terminal.modes.bracketed_paste,
                PasteMode::Bracketed => true,
            };
            io::clipboard::paste(
                &mut effects.host_bytes,
                terminal.modes.c1_mode,
                bracketed_paste,
                text,
            );
        }
        HostInput::PasteFromClipboard { kind } => io::clipboard::paste_from_clipboard(
            &mut terminal.clipboard,
            &mut effects.host_bytes,
            terminal.modes.c1_mode,
            terminal.modes.bracketed_paste,
            kind,
        ),
    }

    effects
}

struct ParserFrame {
    parser: vtepp::Parser,
    dcs: dcs::HookAccumulator,
}

impl Default for ParserFrame {
    fn default() -> Self {
        Self {
            parser: vtepp::Parser::new(),
            dcs: dcs::HookAccumulator::default(),
        }
    }
}

enum FrameInput<'a> {
    Borrowed { bytes: &'a [u8], offset: usize },
    Owned { bytes: Vec<u8>, offset: usize },
}

impl<'a> FrameInput<'a> {
    fn remaining(&self) -> &[u8] {
        match self {
            Self::Borrowed { bytes, offset } => &bytes[*offset..],
            Self::Owned { bytes, offset } => &bytes[*offset..],
        }
    }

    fn advance(
        &mut self,
        amount: usize,
    ) {
        match self {
            Self::Borrowed { offset, .. } | Self::Owned { offset, .. } => *offset += amount,
        }
    }
}

/// Stateful parser/dispatcher for PTY output bytes.
pub struct TerminalProcessor {
    frames: Vec<ParserFrame>,
}

pub(crate) enum TerminalAccess<'a, 'lock> {
    Exclusive(&'a mut Terminal),
    Shared {
        guard: &'a mut MutexGuard<'lock, Terminal>,
        host_popped_rows: usize,
    },
}

impl TerminalAccess<'_, '_> {
    pub(crate) fn terminal(&mut self) -> &mut Terminal {
        match self {
            Self::Exclusive(terminal) => terminal,
            Self::Shared { guard, .. } => guard,
        }
    }

    pub(crate) fn without_lock<T>(
        &mut self,
        work: impl FnOnce() -> T,
    ) -> T {
        match self {
            Self::Exclusive(_) => work(),
            Self::Shared {
                guard,
                host_popped_rows,
            } => {
                flush_deferred_palette_rows(guard);
                let before = guard.active.grid.total_popped;
                let result = MutexGuard::unlocked(guard, work);
                *host_popped_rows += guard.active.grid.total_popped.saturating_sub(before);
                guard.active.defer_palette_rows = true;
                guard.stash.defer_palette_rows = true;
                result
            }
        }
    }
}

fn flush_deferred_palette_rows(terminal: &mut Terminal) {
    for screen in [&mut terminal.active, &mut terminal.stash] {
        crate::screen::palette_sync::flush_palette_rows(
            screen,
            &terminal.palette,
            &terminal.dec_color,
        );
    }
}

impl Default for TerminalProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalProcessor {
    /// Create a processor with one parser frame.
    pub fn new() -> Self {
        Self {
            frames: vec![ParserFrame::default()],
        }
    }

    /// Process a byte slice from the PTY and apply resulting actions.
    pub fn process_bytes(
        &mut self,
        terminal: &mut Terminal,
        data: &[u8],
    ) -> TerminalEffects {
        self.process(TerminalAccess::Exclusive(terminal), data)
    }

    pub(crate) fn process(
        &mut self,
        mut access: TerminalAccess<'_, '_>,
        data: &[u8],
    ) -> TerminalEffects {
        let terminal = access.terminal();
        let popped_before = terminal.active.grid.total_popped;
        let viewport_before = (terminal.viewport.cols, terminal.viewport.rows);
        let mut effects = TerminalEffects::default();
        // Committed host changes precede the commands in this PTY batch,
        // including commands that disable future reports.
        drain_host_reports(terminal, &mut effects.host_bytes);
        let mut inputs = vec![FrameInput::Borrowed {
            bytes: data,
            offset: 0,
        }];
        let mut remaining_macro_bytes = 1024 * 1024;
        let mut remaining_macro_invocations = 256;
        terminal.active.defer_palette_rows = true;
        terminal.stash.defer_palette_rows = true;

        loop {
            let terminal = access.terminal();
            let stack_depth = self.frames.len();
            let frame = self.frames.last_mut().expect("parser frame");
            let mut hook_limits = terminal.protocol.limits;
            if !crate::feature::macro_feature_enabled(&terminal.protocol.feature_permissions) {
                hook_limits.macro_storage_bytes = 0;
            }
            frame.dcs.set_limits(hook_limits);
            let input = inputs.last_mut().expect("frame input");
            let mut parser = frame.parser.parse(input.remaining());
            let mut pushed_frame = false;

            loop {
                parser
                    .set_accept_c1(access.terminal().modes.c1_mode == vte_mode41::C1Mode::EightBit);
                let Some(action) = parser.next() else {
                    break;
                };
                match frame.dcs.consume(action) {
                    dcs::HookAccumulation::Pending => {}
                    dcs::HookAccumulation::Complete(hook) => {
                        dcs::dispatch_hook(hook, &mut access, &mut effects);
                    }
                    dcs::HookAccumulation::NotDcs(action) => {
                        match apply::apply(&mut access, action, &mut effects) {
                            dispatch::PendingApplication::None => {}
                            dispatch::PendingApplication::Macro(id) => {
                                let protocol = &access.terminal().protocol;
                                if remaining_macro_invocations == 0
                                    || stack_depth > protocol.limits.macro_invocation_depth.min(32)
                                {
                                    continue;
                                }
                                let Some(bytes) = protocol.macros.get(id) else {
                                    continue;
                                };
                                if bytes.len() > remaining_macro_bytes {
                                    continue;
                                }
                                remaining_macro_invocations -= 1;
                                remaining_macro_bytes -= bytes.len();
                                let bytes = bytes.to_owned();
                                input.advance(parser.tell());
                                self.frames.push(ParserFrame::default());
                                inputs.push(FrameInput::Owned { bytes, offset: 0 });
                                pushed_frame = true;
                                break;
                            }
                        }
                    }
                }
            }

            if pushed_frame {
                continue;
            }

            if stack_depth == 1 {
                break;
            }

            self.frames.pop();
            inputs.pop();
        }

        let popped_before = match &access {
            TerminalAccess::Shared {
                host_popped_rows, ..
            } => popped_before.saturating_add(*host_popped_rows),
            TerminalAccess::Exclusive(_) => popped_before,
        };
        let terminal = access.terminal();
        flush_deferred_palette_rows(terminal);
        terminal.track_scroll(popped_before);
        // A VT command can change the text area even if the host cannot
        // honor the accompanying window-size request.
        if viewport_before != (terminal.viewport.cols, terminal.viewport.rows)
            && let Some(size) = terminal.record_text_area_resize()
        {
            size.write_resize_report(terminal.modes.c1_mode, &mut effects.host_bytes);
        }
        effects
    }
}
