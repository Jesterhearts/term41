use std::time::Instant;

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
    effects: &mut TerminalEffects,
) {
    effects
        .host_bytes
        .append(&mut terminal.pending_resize_report);
    effects
        .host_bytes
        .append(&mut terminal.pending_color_scheme_reports);
    effects
        .host_bytes
        .append(&mut terminal.pending_visibility_reports);
    crate::io::clipboard::drain_clipboard_read(
        &mut terminal.clipboard,
        &mut terminal.pending_clipboard_read,
        terminal.protocol.feature_permissions.clipboard.read,
        effects,
    );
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
    }

    effects
}

struct ParserFrame {
    parser: vtepp::Parser,
    dcs: dcs::HookAccumulator,
    reset_caller_encoding: bool,
}

impl Default for ParserFrame {
    fn default() -> Self {
        Self {
            parser: vtepp::Parser::new(),
            dcs: dcs::HookAccumulator::default(),
            reset_caller_encoding: false,
        }
    }
}

struct MacroInput {
    bytes: Vec<u8>,
    offset: usize,
}

/// Stateful parser/dispatcher for PTY output bytes.
pub struct TerminalProcessor {
    frames: Vec<ParserFrame>,
    macro_inputs: Vec<MacroInput>,
    remaining_macro_bytes: usize,
    remaining_macro_invocations: usize,
    repeat: Option<(bool, u16)>,
}

pub(crate) struct BatchBudget {
    pub start: Instant,
    pub remaining_repeats: u16,
}

pub(crate) enum TerminalAccess<'a, 'lock> {
    Exclusive(&'a mut Terminal),
    Shared {
        guard: &'a mut MutexGuard<'lock, Terminal>,
        host_popped_rows: [usize; 2],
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
                let before = popped_rows(guard);
                let result = MutexGuard::unlocked(guard, work);
                for ((host, before), after) in host_popped_rows
                    .iter_mut()
                    .zip(before)
                    .zip(popped_rows(guard))
                {
                    *host += after.saturating_sub(before);
                }
                guard.active.defer_palette_rows = true;
                guard.stash.defer_palette_rows = true;
                result
            }
        }
    }

    pub(crate) fn finish_scroll(
        &mut self,
        mut before: [usize; 2],
    ) -> [usize; 2] {
        if let Self::Shared {
            host_popped_rows, ..
        } = self
        {
            for (before, host) in before.iter_mut().zip(std::mem::take(host_popped_rows)) {
                *before = before.saturating_add(host);
            }
        }
        let terminal = self.terminal();
        terminal.track_buffer_scroll(before);
        popped_rows(terminal)
    }
}

pub(crate) fn popped_rows(terminal: &Terminal) -> [usize; 2] {
    let mut rows = [
        terminal.active.grid.total_popped,
        terminal.stash.grid.total_popped,
    ];
    if terminal.on_alt_screen {
        rows.swap(0, 1);
    }
    rows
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
            macro_inputs: Vec::new(),
            remaining_macro_bytes: 1024 * 1024,
            remaining_macro_invocations: 256,
            repeat: None,
        }
    }

    /// Process a byte slice from the PTY and apply resulting actions.
    pub fn process_bytes(
        &mut self,
        terminal: &mut Terminal,
        data: &[u8],
    ) -> TerminalEffects {
        self.process(TerminalAccess::Exclusive(terminal), data, None)
            .1
    }

    pub(crate) fn process(
        &mut self,
        mut access: TerminalAccess<'_, '_>,
        data: &[u8],
        mut budget: Option<&mut BatchBudget>,
    ) -> (usize, TerminalEffects) {
        let terminal = access.terminal();
        let mut popped_before = popped_rows(terminal);
        let viewport_before = (terminal.viewport.cols, terminal.viewport.rows);
        let mut effects = TerminalEffects::default();
        // Committed host changes precede the commands in this PTY batch,
        // including commands that disable future reports.
        drain_host_reports(terminal, &mut effects);
        let mut root_offset = 0;
        terminal.active.defer_palette_rows = true;
        terminal.stash.defer_palette_rows = true;

        loop {
            if budget.as_ref().is_some_and(|budget| {
                budget.remaining_repeats == 0
                    || crate::runtime::terminal_batch_budget_exhausted(budget.start)
            }) {
                break;
            }
            if let Some((status_line, remaining)) = self.repeat.take() {
                let count = budget.as_ref().map_or(remaining, |budget| {
                    remaining.min(256).min(budget.remaining_repeats)
                });
                if count > 0 {
                    apply::apply_repeat_slice(access.terminal(), status_line, count, &mut effects);
                }
                if let Some(budget) = &mut budget {
                    budget.remaining_repeats -= count;
                }
                if count < remaining {
                    self.repeat = Some((status_line, remaining - count));
                }
                continue;
            }
            let terminal = access.terminal();
            let stack_depth = self.frames.len();
            let frame = self.frames.last_mut().expect("parser frame");
            let mut hook_limits = terminal.protocol.limits;
            if !crate::feature::macro_feature_enabled(&terminal.protocol.feature_permissions) {
                hook_limits.macro_storage_bytes = 0;
            }
            frame.dcs.set_limits(hook_limits);
            let (bytes, offset) = match self.macro_inputs.last_mut() {
                Some(input) => (input.bytes.as_slice(), &mut input.offset),
                None => (data, &mut root_offset),
            };
            let mut parser = frame.parser.parse(&bytes[*offset..]);
            let mut pending = dispatch::PendingApplication::None;
            let mut actions = 0_u8;
            let mut yielded = false;

            loop {
                if actions == 64 {
                    actions = 0;
                    if budget.as_ref().is_some_and(|budget| {
                        crate::runtime::terminal_batch_budget_exhausted(budget.start)
                    }) {
                        yielded = true;
                        break;
                    }
                }
                parser
                    .set_accept_c1(access.terminal().modes.c1_mode == vte_mode41::C1Mode::EightBit);
                let Some(action) = parser.next() else {
                    break;
                };
                actions += 1;
                match frame.dcs.consume(action) {
                    dcs::HookAccumulation::Pending => {}
                    dcs::HookAccumulation::Complete(hook) => {
                        // New image anchors are relative to the
                        // already-scrolled grid.
                        popped_before = access.finish_scroll(popped_before);
                        dcs::dispatch_hook(hook, &mut access, &mut effects);
                    }
                    dcs::HookAccumulation::NotDcs(action) => {
                        use vtepp::Action;
                        if matches!(&action, Action::CsiDispatch { params, intermediates, action: mode @ ('h' | 'r') }
                            if intermediates.as_slice() == b"?"
                                && params.iter().any(|p| p.first() == Some(&2026))
                                && (*mode == 'h' || access.terminal().saved_private_modes.get(&crate::mode::PrivateMode::SynchronizedUpdate) == Some(&true)))
                            && !host::synchronized_update_active(
                                access.terminal().modes.synchronized_update_since,
                            )
                        {
                            // A completed frame can be followed by another
                            // synchronized update in the same PTY read.
                            popped_before = access.finish_scroll(popped_before);
                            let terminal = access.terminal();
                            flush_deferred_palette_rows(terminal);
                            crate::snapshot::capture_synchronized_scene(terminal);
                            terminal.active.defer_palette_rows = true;
                            terminal.stash.defer_palette_rows = true;
                        }
                        if matches!(&action, Action::ApcDispatch(_))
                            || matches!(&action, Action::OscDispatch(data, _) if data
                                .strip_prefix(b"1337;")
                                .is_some_and(crate::graphics::is_iterm_image_cmd))
                        {
                            popped_before = access.finish_scroll(popped_before);
                        }
                        pending =
                            apply::apply(&mut access, action, &mut effects, &mut popped_before);
                        match pending {
                            dispatch::PendingApplication::ResetTextEncoding => {
                                parser.reset_text_encoding();
                                frame.reset_caller_encoding = true;
                                pending = dispatch::PendingApplication::None;
                            }
                            dispatch::PendingApplication::None => {}
                            _ => break,
                        }
                    }
                }
            }
            *offset += parser.tell();
            if yielded {
                break;
            }
            match pending {
                dispatch::PendingApplication::ResetTextEncoding => unreachable!(),
                dispatch::PendingApplication::Repeat {
                    status_line,
                    remaining,
                } => {
                    self.repeat = Some((status_line, remaining));
                }
                dispatch::PendingApplication::Macro(id) => {
                    if stack_depth == 1 {
                        self.remaining_macro_bytes = 1024 * 1024;
                        self.remaining_macro_invocations = 256;
                    }
                    let protocol = &access.terminal().protocol;
                    if self.remaining_macro_invocations > 0
                        && stack_depth <= protocol.limits.macro_invocation_depth.min(32)
                        && let Some(bytes) = protocol.macros.get(id)
                        && bytes.len() <= self.remaining_macro_bytes
                    {
                        self.remaining_macro_invocations -= 1;
                        self.remaining_macro_bytes -= bytes.len();
                        let text_mode = frame.parser.text_mode();
                        self.frames.push(ParserFrame {
                            parser: vtepp::Parser::with_text_mode(text_mode),
                            dcs: dcs::HookAccumulator::default(),
                            reset_caller_encoding: false,
                        });
                        self.macro_inputs.push(MacroInput {
                            bytes: bytes.to_owned(),
                            offset: 0,
                        });
                    }
                }
                dispatch::PendingApplication::None if stack_depth == 1 => break,
                dispatch::PendingApplication::None => {
                    let reset = self.frames.pop().unwrap().reset_caller_encoding;
                    if reset {
                        let caller = self.frames.last_mut().unwrap();
                        caller.parser.parse(&[]).reset_text_encoding();
                        caller.reset_caller_encoding = true;
                    }
                    self.macro_inputs.pop();
                }
            }
        }
        flush_deferred_palette_rows(access.terminal());
        access.finish_scroll(popped_before);
        let terminal = access.terminal();
        // A VT command can change the text area even if the host cannot
        // honor the accompanying window-size request.
        if viewport_before != (terminal.viewport.cols, terminal.viewport.rows) {
            effects.text_area_changed = true;
            // A live session publishes mode 2048 only after the PTY confirms
            // the new size. Standalone parser users have no PTY to synchronize.
            if budget.is_none()
                && let Some(size) = terminal.record_text_area_resize()
            {
                size.write_resize_report(terminal.modes.c1_mode, &mut effects.host_bytes);
            }
        }
        (root_offset, effects)
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        self.repeat.is_some() || !self.macro_inputs.is_empty()
    }

    pub(crate) fn finish_input(
        &mut self,
        access: TerminalAccess<'_, '_>,
    ) -> TerminalEffects {
        debug_assert!(!self.has_pending_work());
        if !self.frames[0].parser.finish_input() {
            return TerminalEffects::default();
        }
        self.process(access, &[], None).1
    }
}
