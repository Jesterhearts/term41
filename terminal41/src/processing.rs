use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use parking_lot::MutexGuard;
use utils41::Instant;

use crate::ClientView;
use crate::MouseButton;
use crate::MouseEventKind;
use crate::MouseModifiers;
use crate::PaneCore;
use crate::PaneSession;
use crate::Terminal;
use crate::TerminalEffects;
use crate::apply;
use crate::dcs;
use crate::dispatch;
use crate::host;
use crate::io;

pub(crate) fn drain_host_reports(
    pane: &mut PaneCore,
    effects: &mut TerminalEffects,
) {
    let reply_start = effects.host_bytes.len();
    effects
        .host_bytes
        .append(&mut pane.host_reports.pending_host_replies);
    effects
        .host_bytes
        .append(&mut pane.host_reports.pending_resize_report);
    effects
        .host_bytes
        .append(&mut pane.host_reports.pending_color_scheme_reports);
    effects
        .host_bytes
        .append(&mut pane.host_reports.pending_visibility_reports);
    pane.pending_clipboard_read
        .defer_host_replies(effects, reply_start);
    crate::io::clipboard::drain_clipboard_read(
        &pane.clipboard,
        &mut pane.pending_clipboard_read,
        &pane.protocol.feature_permissions.clipboard,
        effects,
    );
}

/// Effects produced by host-originated input routed back toward the PTY.
#[derive(Debug, Default)]
pub struct HostInputEffects {
    /// Bytes to write to the foreground PTY.
    pub host_bytes: Vec<u8>,
    /// True when handling host input mutated state reflected in
    /// [`crate::InputMirror`] (for example, consuming one-shot DEC locator
    /// tracking or clearing a locator filter rectangle).
    pub input_mirror_changed: bool,
}

impl HostInputEffects {
    /// Return whether no host bytes or mirror changes were produced.
    pub fn is_empty(&self) -> bool {
        self.host_bytes.is_empty() && !self.input_mirror_changed
    }

    /// Append another effect batch.
    pub fn extend(
        &mut self,
        other: Self,
    ) {
        self.host_bytes.extend(other.host_bytes);
        self.input_mirror_changed |= other.input_mirror_changed;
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
    /// A user paste from a clipboard selection can trigger a MIME query.
    Clipboard(clip41::ClipboardKind),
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
    /// Pointer left the terminal window.
    PointerLeft,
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
    apply_host_input_to_pane(terminal.pane_mut(), input)
}

/// Apply one host-originated input event to a [`PaneSession`] and collect bytes
/// that should be written to the PTY.
pub fn apply_host_input_to_session(
    session: &mut PaneSession,
    input: HostInput<'_>,
) -> HostInputEffects {
    apply_host_input_to_pane(&mut session.pane, input)
}

/// Apply one host-originated input event directly to canonical [`PaneCore`]
/// state and collect bytes that should be written to the PTY.
pub fn apply_host_input_to_pane(
    pane: &mut PaneCore,
    input: HostInput<'_>,
) -> HostInputEffects {
    let mut effects = HostInputEffects::default();
    let tracking = pane.modes.mouse_tracking;
    let pointer = pane.modes.pointer;
    let locator = pane.modes.locator.mirror();

    match input {
        HostInput::PointerLeft => crate::locator::leave(&mut pane.modes, &mut effects.host_bytes),
        HostInput::FocusChanged { focused } => {
            if !focused {
                crate::locator::leave(&mut pane.modes, &mut effects.host_bytes);
            }
            host::report_focus_change(
                &mut effects.host_bytes,
                pane.modes.c1_mode,
                pane.modes.focus_reporting,
                focused,
            );
        }
        HostInput::Mouse(mouse)
            if matches!(
                pane.modes.mouse_tracking,
                crate::MouseTracking::Locator { .. }
            ) =>
        {
            crate::locator::mouse(
                &mut pane.modes,
                mouse,
                crate::report::current_page_number(&pane.active),
                &mut effects.host_bytes,
            );
        }
        HostInput::Mouse(mouse) => {
            host::mouse_report_with_origin(
                &mut effects.host_bytes,
                pane.modes.c1_mode,
                pane.modes.mouse_tracking,
                pane.modes.mouse_encoding,
                pane.sgr_pixel_origin,
                mouse,
            );
        }
        HostInput::PasteText { text, mode } => {
            if let PasteMode::Clipboard(kind) = mode
                && pane.paste_events_enabled()
            {
                effects.host_bytes = io::clipboard::paste_event(pane.modes.c1_mode, kind);
                return effects;
            }
            let bracketed_paste = match mode {
                PasteMode::Terminal | PasteMode::Clipboard(_) => pane.modes.bracketed_paste,
                PasteMode::Bracketed => true,
            };
            io::clipboard::paste(
                &mut effects.host_bytes,
                pane.modes.c1_mode,
                bracketed_paste,
                text,
            );
        }
    }

    // A single-shot DEC locator can stop tracking in response to host input.
    if tracking != pane.modes.mouse_tracking {
        crate::osc::pointer::select(&mut pane.modes, pane.active.is_alternate);
    }
    effects.input_mirror_changed = tracking != pane.modes.mouse_tracking
        || pointer != pane.modes.pointer
        || locator != pane.modes.locator.mirror();
    effects
}

pub(crate) const PAYLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

// Live parsing releases the terminal lock between slices without publishing
// a snapshot for each slice.
pub(crate) const PARSE_SLICE: usize = 4096;

static NEXT_PARTIAL_OSC_OWNER: AtomicU64 = AtomicU64::new(0);

struct ParserFrame {
    parser: vtepp::Parser,
    string_deadline: Option<Instant>,
    split_osc: Option<crate::osc::SplitOscRevisions>,
    dcs: dcs::HookAccumulator,
    reset_caller_encoding: bool,
}

impl ParserFrame {
    fn expire_payload(
        &mut self,
        pane: &mut PaneCore,
    ) {
        if let Some((vtepp::StringKind::Osc, payload)) = self.parser.pending_string()
            && let Some(split) = &mut self.split_osc
        {
            split.cancel_discarded_payload(
                payload,
                self.parser.osc_payload_complete(),
                &mut pane.protocol,
            );
        }
        self.discard_payload(pane);
    }

    fn discard_payload(
        &mut self,
        pane: &mut PaneCore,
    ) {
        self.parser.discard_string();
        self.dcs.discard_payload();
        self.string_deadline = None;
        if let Some(split) = &mut self.split_osc {
            split.abort_partial(&mut pane.protocol);
        }
    }

    fn new(mode: vte_mode41::TextMode) -> Self {
        Self {
            parser: vtepp::Parser::with_command_limit(mode, command_limit),
            string_deadline: None,
            split_osc: None,
            dcs: dcs::HookAccumulator::default(),
            reset_caller_encoding: false,
        }
    }
}

fn refresh_upload_deadline(
    images: &mut crate::TerminalImageState,
    kind: vtepp::StringKind,
    bytes: &[u8],
    deadline: Instant,
) {
    // A part can span many reads. Count those bytes as activity for its
    // upload so the accumulated prefix does not expire before dispatch.
    match kind {
        vtepp::StringKind::Apc
            if images.kitty_upload.deadline.is_some()
                && images.kitty_chunked.cmd.as_ref().is_some_and(|first| {
                    crate::graphics::receiving_kitty_continuation(bytes, first)
                }) =>
        {
            images.kitty_upload.deadline = Some(deadline);
        }
        vtepp::StringKind::Osc if images.iterm_upload.deadline.is_some() => {
            if matches!(
                dispatch::classify_iterm_graphics(bytes),
                Some(image41::iterm::FileCommand::Part(_) | image41::iterm::FileCommand::End)
            ) {
                images.iterm_upload.deadline = Some(deadline);
            }
        }
        _ => {}
    }
}

struct MacroInput {
    bytes: Vec<u8>,
    offset: usize,
}

fn command_limit(
    kind: vtepp::StringKind,
    prefix: &[u8],
) -> usize {
    if kind != vtepp::StringKind::Apc {
        return osc41::command_limit(prefix);
    }
    // Allow a 32 KiB glyph in base64 plus placement fields and error framing.
    if prefix.starts_with(b"25a1;r;") {
        return 64 * 1024;
    }
    if prefix.starts_with(b"G") && prefix.contains(&b';') {
        vtepp::MAX_OSC_LEN
    } else {
        vtepp::STRING_PREFIX_LEN
    }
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
    pub deadline: Instant,
    pub remaining_repeats: u16,
    pub pace_scroll: bool,
    #[cfg(test)]
    checks_before_deadline: std::cell::Cell<Option<usize>>,
}

impl BatchBudget {
    #[cfg(any(test, feature = "native-session"))]
    pub(crate) fn new(
        deadline: Instant,
        remaining_repeats: u16,
        pace_scroll: bool,
    ) -> Self {
        Self {
            deadline,
            remaining_repeats,
            pace_scroll,
            #[cfg(test)]
            checks_before_deadline: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_after_checks(
        &self,
        count: usize,
    ) {
        self.checks_before_deadline.set(Some(count));
    }

    fn deadline_reached(&self) -> bool {
        #[cfg(test)]
        if let Some(remaining) = self.checks_before_deadline.get() {
            self.checks_before_deadline
                .set(Some(remaining.saturating_sub(1)));
            return remaining == 0;
        }
        Instant::now() >= self.deadline
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.remaining_repeats == 0 || self.deadline_reached()
    }
}

pub(crate) enum TerminalAccess<'a, 'lock> {
    Exclusive(&'a mut Terminal),
    Shared(&'a mut MutexGuard<'lock, Terminal>),
    Session(&'a mut PaneSession),
}

impl TerminalAccess<'_, '_> {
    pub(crate) fn pane(&mut self) -> &mut PaneCore {
        match self {
            Self::Exclusive(terminal) => &mut terminal.pane,
            Self::Shared(guard) => &mut guard.pane,
            Self::Session(session) => &mut session.pane,
        }
    }

    pub(crate) fn parts(&mut self) -> (&mut PaneCore, &mut [ClientView]) {
        match self {
            Self::Exclusive(terminal) => terminal.split_mut(),
            Self::Shared(guard) => (**guard).split_mut(),
            Self::Session(session) => session.split_mut(),
        }
    }

    pub(crate) fn without_lock<T>(
        &mut self,
        work: impl FnOnce() -> T,
    ) -> T {
        match self {
            Self::Exclusive(_) | Self::Session(_) => work(),
            Self::Shared(guard) => MutexGuard::unlocked(guard, || {
                #[cfg(not(feature = "native-session"))]
                {
                    work()
                }
                // Let Tokio hand other tabs to another worker during image
                // decoding. Tests and embedders can use a single-thread
                // runtime.
                #[cfg(feature = "native-session")]
                if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
                    handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
                }) {
                    tokio::task::block_in_place(work)
                } else {
                    work()
                }
            }),
        }
    }
}

fn paced_ascii_len(
    pane: &PaneCore,
    len: usize,
) -> usize {
    if pane.vt52_cursor_addr != crate::Vt52CursorAddr::Idle {
        // Let the cursor address finish before using the new position.
        return 1;
    }
    crate::parser::write::paced_ascii_chunk_len(&pane.active, &pane.viewport, len)
}

fn paced_text_len(
    pane: &PaneCore,
    run: &str,
) -> usize {
    let scalar = run.chars().next().expect("nonempty print run");
    if !scalar.is_ascii() {
        // The writer determines the width and may combine this scalar with
        // its predecessor. Check for a scroll before applying another.
        return scalar.len_utf8();
    }
    run.as_bytes()[..paced_ascii_len(pane, run.len())]
        .iter()
        .take_while(|byte| byte.is_ascii())
        .count()
}

fn apply_paced_print(
    access: &mut TerminalAccess<'_, '_>,
    mut action: vtepp::Action<'_>,
    effects: &mut TerminalEffects,
    budget: &BatchBudget,
    scroll_before: u64,
) -> usize {
    use vtepp::Action;

    loop {
        let pane = access.pane();
        let (chunk, rest, rest_len) = match action {
            Action::PrintAscii(run) => {
                let (chunk, rest) = run.split_at(paced_ascii_len(pane, run.len()));
                (
                    Action::PrintAscii(chunk),
                    Action::PrintAscii(rest),
                    rest.len(),
                )
            }
            Action::PrintText(run) => {
                let (chunk, rest) = run.split_at(paced_text_len(pane, run));
                (
                    Action::PrintText(chunk),
                    Action::PrintText(rest),
                    rest.len(),
                )
            }
            _ => unreachable!("only print runs can be split"),
        };
        let _ = apply::apply(access, chunk, effects, None);
        if rest_len == 0
            || access.pane().pace_scroll_since(scroll_before)
            || budget.deadline_reached()
        {
            return rest_len;
        }
        action = rest;
    }
}

pub(super) fn prepare_synchronized_update(
    pane: &mut PaneCore,
    views: &mut [ClientView],
) {
    if host::synchronized_update_active(pane.modes.synchronized_update_since) {
        return;
    }

    pane.settle_scrollback_with_views(views);
    crate::snapshot::capture_synchronized_scene(pane, views);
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
            frames: vec![ParserFrame::new(vte_mode41::TextMode::Utf8)],
            macro_inputs: Vec::new(),
            remaining_macro_bytes: 1024 * 1024,
            remaining_macro_invocations: 256,
            repeat: None,
        }
    }

    /// Advance idle protocol work. Take a snapshot after a wake to release
    /// synchronized output when its watchdog has expired.
    /// Native clipboard replies may carry foreground guards. Use
    /// `enqueue_reply` for a PTY or `into_unguarded` for a local consumer.
    pub fn tick(
        &mut self,
        terminal: &mut Terminal,
        now: Instant,
    ) -> (TerminalEffects, Option<Instant>) {
        self.tick_pane(terminal.pane_mut(), now)
    }

    /// Session-level version of [`Self::tick`].
    ///
    /// When no views are attached, no view can take a snapshot to release an
    /// overdue `DECSET 2026` synchronized update, so the watchdog expires here
    /// rather than retaining its frozen scene indefinitely.
    pub fn tick_session(
        &mut self,
        session: &mut PaneSession,
        now: Instant,
    ) -> (TerminalEffects, Option<Instant>) {
        if session.views.is_empty() {
            session
                .pane
                .expire_synchronized_update_with_views(&mut [], now);
        }
        self.tick_pane(&mut session.pane, now)
    }

    /// Pane-level version of [`Self::tick`].
    pub fn tick_pane(
        &mut self,
        pane: &mut PaneCore,
        now: Instant,
    ) -> (TerminalEffects, Option<Instant>) {
        self.expire_payloads_pane(pane, now);
        let mut effects = TerminalEffects::default();
        drain_host_reports(pane, &mut effects);
        let next = self.protocol_deadline_pane(pane, Some(now));
        (effects, next)
    }

    /// When the caller will sample a snapshot at `snapshot_at`, that snapshot
    /// handles any watchdog already due then. A worker that already published
    /// must keep a still-pending watchdog even if its deadline has just passed.
    #[cfg(any(test, feature = "native-session"))]
    pub(crate) fn protocol_deadline(
        &self,
        terminal: &Terminal,
        snapshot_at: Option<Instant>,
    ) -> Option<Instant> {
        self.protocol_deadline_pane(terminal.pane(), snapshot_at)
    }

    pub(crate) fn protocol_deadline_pane(
        &self,
        pane: &PaneCore,
        snapshot_at: Option<Instant>,
    ) -> Option<Instant> {
        let watchdog = pane
            .modes
            .synchronized_update_since
            .map(|start| start + crate::SYNCHRONIZED_UPDATE_TIMEOUT)
            .filter(|end| snapshot_at.is_none_or(|now| *end > now));
        self.payload_deadline_pane(pane)
            .into_iter()
            .chain(pane.pending_clipboard_read.deadline())
            .chain(watchdog)
            .min()
    }

    /// Next time an unfinished payload needs attention, even on an idle PTY.
    pub fn payload_deadline(
        &self,
        terminal: &Terminal,
    ) -> Option<Instant> {
        self.payload_deadline_pane(terminal.pane())
    }

    /// Session-level version of [`Self::payload_deadline`].
    pub fn payload_deadline_session(
        &self,
        session: &PaneSession,
    ) -> Option<Instant> {
        self.payload_deadline_pane(session.pane())
    }

    /// Pane-level version of [`Self::payload_deadline`].
    pub fn payload_deadline_pane(
        &self,
        pane: &PaneCore,
    ) -> Option<Instant> {
        self.frames
            .iter()
            .filter_map(|frame| frame.string_deadline)
            .chain(pane.images.kitty_upload.deadline)
            .chain(pane.images.iterm_upload.deadline)
            .chain(pane.protocol.kitty_transfers.deadline())
            .chain(
                pane.protocol
                    .notifications
                    .values()
                    .map(|(deadline, _)| *deadline),
            )
            .chain(
                pane.protocol
                    .paste_grant
                    .as_ref()
                    .map(|grant| grant.deadline),
            )
            .chain(pane.protocol.kitty_clipboard.deadline())
            .min()
    }

    /// Release inactive payloads. Call at the deadline when no input arrives.
    pub fn expire_payloads(
        &mut self,
        terminal: &mut Terminal,
        now: Instant,
    ) {
        self.expire_payloads_pane(terminal.pane_mut(), now);
    }

    /// Session-level version of [`Self::expire_payloads`].
    pub fn expire_payloads_session(
        &mut self,
        session: &mut PaneSession,
        now: Instant,
    ) {
        self.expire_payloads_pane(&mut session.pane, now);
    }

    /// Pane-level version of [`Self::expire_payloads`].
    pub fn expire_payloads_pane(
        &mut self,
        pane: &mut PaneCore,
        now: Instant,
    ) {
        for frame in &mut self.frames {
            if frame
                .string_deadline
                .is_some_and(|deadline| deadline <= now)
            {
                frame.expire_payload(pane);
            }
        }
        pane.images.expire_uploads(now);
        pane.protocol.kitty_transfers.expire(now);
        pane.protocol
            .notifications
            .retain(|_, (deadline, _)| *deadline > now);
        pane.protocol
            .paste_grant
            .take_if(|grant| grant.deadline <= now);
        if pane
            .protocol
            .kitty_clipboard
            .deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            pane.protocol.kitty_clipboard.cancel();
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

    /// Process a byte slice from the PTY into a multi-view [`PaneSession`] and
    /// push updates synchronously to all attached views.
    pub fn process_bytes_into_session(
        &mut self,
        session: &mut PaneSession,
        data: &[u8],
    ) -> TerminalEffects {
        self.process(TerminalAccess::Session(session), data, None).1
    }

    /// Finish the PTY output stream and apply any trailing legacy graphic
    /// bytes. Call this at EOF, after passing all available bytes to
    /// [`Self::process_bytes`].
    pub fn finish_input(
        &mut self,
        terminal: &mut Terminal,
    ) -> TerminalEffects {
        self.finish_input_with_access(TerminalAccess::Exclusive(terminal))
    }

    /// Session-level version of [`Self::finish_input`].
    pub fn finish_input_into_session(
        &mut self,
        session: &mut PaneSession,
    ) -> TerminalEffects {
        self.finish_input_with_access(TerminalAccess::Session(session))
    }

    pub(crate) fn process(
        &mut self,
        access: TerminalAccess<'_, '_>,
        data: &[u8],
        budget: Option<&mut BatchBudget>,
    ) -> (usize, TerminalEffects) {
        let mut effects = TerminalEffects::default();
        let consumed = self.process_into(access, data, budget, &mut effects);
        (consumed, effects)
    }

    pub(crate) fn process_into(
        &mut self,
        mut access: TerminalAccess<'_, '_>,
        data: &[u8],
        mut budget: Option<&mut BatchBudget>,
        effects: &mut TerminalEffects,
    ) -> usize {
        let standalone = matches!(
            access,
            TerminalAccess::Exclusive(_) | TerminalAccess::Session(_)
        );
        let (pane, views) = access.parts();
        if self.payload_deadline_pane(pane).is_some() {
            self.expire_payloads_pane(pane, Instant::now());
        }
        let baseline = BatchBaseline {
            standalone,
            viewport: (pane.viewport.cols, pane.viewport.rows),
            pointer: pane.modes.pointer,
            input_context: crate::InputMirror::capture_pane(pane),
            view_input: crate::snapshot_dirty::ViewInputContextBaseline::capture(pane, views),
            scroll: pane.scroll_generation(),
            pace_scroll: budget.as_ref().is_some_and(|budget| budget.pace_scroll),
        };
        // Keep committed host replies and earlier slices ahead of this slice.
        // Commands write directly to an empty reply stream, since an earlier
        // guarded reply or pending encoding must not affect their dispatch.
        let mut earlier_replies = take_pty_replies(effects);
        let mut host_effects = TerminalEffects::default();
        drain_host_reports(pane, &mut host_effects);
        if standalone {
            host_effects.encode_clipboard_replies();
        }
        earlier_replies.extend(take_pty_replies(&mut host_effects));
        effects.extend_in_pty_order(host_effects, &mut pane.pending_clipboard_read);
        let earlier_resize = std::mem::take(&mut effects.text_area_changed);
        let mut root_offset = 0;

        while !budget.as_ref().is_some_and(|budget| budget.exhausted()) {
            if self.repeat.is_some() {
                let (pane, views) = access.parts();
                self.run_repeat_slice(
                    pane,
                    views,
                    budget.as_deref_mut(),
                    effects,
                    baseline.pace_scroll,
                );
                if baseline.pace_scroll && access.pane().pace_scroll_since(baseline.scroll) {
                    break;
                }
                continue;
            }
            let frame = self.frames.last_mut().expect("parser frame");
            let (bytes, offset, is_macro) = match self.macro_inputs.last_mut() {
                Some(input) => (input.bytes.as_slice(), &mut input.offset, true),
                None => (data, &mut root_offset, false),
            };
            let remaining = &bytes[*offset..];
            let slice = if is_macro && budget.is_some() {
                &remaining[..remaining.len().min(PARSE_SLICE)]
            } else {
                remaining
            };
            let outcome = parse_frame_slice(
                frame,
                &mut access,
                slice,
                budget.as_deref(),
                effects,
                &baseline,
            );
            *offset += outcome.consumed;
            let input_finished = *offset == bytes.len();
            if outcome.yielded
                || !self.apply_pending_application(access.pane(), outcome.pending, input_finished)
            {
                break;
            }
        }
        let (pane, views) = access.parts();
        finalize_batch(pane, views, effects, baseline);
        effects.text_area_changed |= earlier_resize;
        earlier_replies.extend(take_pty_replies(effects));
        effects.host_bytes = earlier_replies.host_bytes;
        effects.clipboard_replies = earlier_replies.clipboard_replies;
        root_offset
    }

    fn run_repeat_slice(
        &mut self,
        pane: &mut PaneCore,
        views: &mut [ClientView],
        budget: Option<&mut BatchBudget>,
        effects: &mut TerminalEffects,
        pace_scroll: bool,
    ) {
        let (status_line, remaining) = self.repeat.take().expect("pending repeat");
        let limit = if pace_scroll && pane.modes.smooth_scroll && !status_line {
            pane.viewport.cols.clamp(1, 256) as u16
        } else {
            256
        };
        let count = budget.map_or(remaining, |budget| {
            let count = remaining.min(limit).min(budget.remaining_repeats);
            budget.remaining_repeats -= count;
            count
        });
        if count > 0 {
            apply::apply_repeat_slice(pane, views, status_line, count, effects);
        }
        self.repeat = (count < remaining).then_some((status_line, remaining - count));
    }

    fn apply_pending_application(
        &mut self,
        pane: &mut PaneCore,
        pending: dispatch::PendingApplication,
        input_finished: bool,
    ) -> bool {
        let stack_depth = self.frames.len();
        let frame = self.frames.last_mut().expect("parser frame");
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
                let protocol = &pane.protocol;
                if self.remaining_macro_invocations > 0
                    && protocol.can_use_macros()
                    && stack_depth <= protocol.limits.macro_invocation_depth.min(32)
                    && let Some(bytes) = protocol.macros.get(id)
                    && bytes.len() <= self.remaining_macro_bytes
                {
                    self.remaining_macro_invocations -= 1;
                    self.remaining_macro_bytes -= bytes.len();
                    let text_mode = frame.parser.text_mode();
                    self.frames.push(ParserFrame::new(text_mode));
                    self.macro_inputs.push(MacroInput {
                        bytes: bytes.to_owned(),
                        offset: 0,
                    });
                }
            }
            dispatch::PendingApplication::None if stack_depth == 1 || !input_finished => {
                return false;
            }
            // Macro input is finite. Drain any trailing legacy bytes
            // through the usual action path before returning to the caller.
            dispatch::PendingApplication::None if frame.parser.finish_input() => {}
            dispatch::PendingApplication::None => {
                let mut finished = self.frames.pop().unwrap();
                finished.discard_payload(pane);
                let reset = finished.reset_caller_encoding;
                if reset {
                    let caller = self.frames.last_mut().unwrap();
                    caller.parser.parse(&[]).reset_text_encoding();
                    caller.reset_caller_encoding = true;
                }
                self.macro_inputs.pop();
            }
        }
        true
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        self.repeat.is_some()
            || !self.macro_inputs.is_empty()
            || self.frames[0].parser.has_buffered_work()
    }

    pub(crate) fn finish_input_with_access(
        &mut self,
        mut access: TerminalAccess<'_, '_>,
    ) -> TerminalEffects {
        debug_assert!(!self.has_pending_work());
        let pane = access.pane();
        self.frames[0].discard_payload(pane);
        pane.images.cancel_kitty_upload();
        pane.images.cancel_iterm_upload();
        pane.protocol.kitty_transfers.clear();
        pane.protocol.notifications.clear();
        pane.protocol.kitty_clipboard.cancel();
        pane.protocol.paste_grant = None;
        if !self.frames[0].parser.finish_input() {
            return TerminalEffects::default();
        }
        self.process(access, &[], None).1
    }
}

struct BatchBaseline {
    standalone: bool,
    viewport: (u32, u32),
    pointer: cursor_icon::CursorIcon,
    input_context: crate::InputMirror,
    view_input: crate::snapshot_dirty::ViewInputContextBaseline,
    scroll: u64,
    pace_scroll: bool,
}

struct SliceOutcome {
    pending: dispatch::PendingApplication,
    yielded: bool,
    consumed: usize,
}

fn take_pty_replies(effects: &mut TerminalEffects) -> TerminalEffects {
    TerminalEffects {
        host_bytes: std::mem::take(&mut effects.host_bytes),
        clipboard_replies: std::mem::take(&mut effects.clipboard_replies),
        ..TerminalEffects::default()
    }
}

fn parse_frame_slice(
    frame: &mut ParserFrame,
    access: &mut TerminalAccess<'_, '_>,
    slice: &[u8],
    budget: Option<&BatchBudget>,
    effects: &mut TerminalEffects,
    baseline: &BatchBaseline,
) -> SliceOutcome {
    let protocol = &access.pane().protocol;
    let mut hook_limits = protocol.limits;
    if !protocol.macro_feature_enabled() {
        hook_limits.macro_storage_bytes = 0;
    }
    frame.dcs.set_limits(hook_limits);
    let mut previous_osc_len = match frame.parser.pending_string() {
        Some((vtepp::StringKind::Osc, bytes)) => bytes.len(),
        _ => 0,
    };
    let mut osc_was_discarded = frame.parser.discarded_osc_prefix().is_some();
    let mut parser = frame.parser.parse(slice);
    let mut pending = dispatch::PendingApplication::None;
    let mut actions = 0_u8;
    let mut yielded = false;
    let mut column_run_start = None;
    let mut check_deadline = false;
    let mut unapplied_print_bytes = 0;

    loop {
        // Limit how many slow actions can run past the batch deadline
        // while still sharing each clock read across several actions.
        if actions == 8 || check_deadline {
            actions = 0;
            check_deadline = false;
            if budget.is_some_and(|budget| budget.deadline_reached()) {
                yielded = true;
                break;
            }
        }
        parser.set_accept_c1(access.pane().modes.c1_mode == vte_mode41::C1Mode::EightBit);
        let Some(action) = parser.next() else {
            break;
        };
        actions += 1;
        let pane = access.pane();
        if pane.protocol.feature_permissions.host_resize
            && let Some(cols) = crate::parser::requested_columns(&action, &pane.modes)
        {
            let (initial_cols, prior_request) =
                *column_run_start.get_or_insert((pane.viewport.cols, effects.resize_request));
            check_deadline = apply::apply_columns(access, cols, effects);
            // Each width affects the screen. Only drop the host
            // request when adjacent commands return to their initial
            // width.
            if u32::from(cols) == initial_cols {
                effects.resize_request = prior_request;
            }
            continue;
        }
        column_run_start = None;
        let reply_start = effects.host_bytes.len();
        match frame.dcs.consume(action) {
            dcs::HookAccumulation::Pending => {}
            dcs::HookAccumulation::Complete(hook) => {
                check_deadline = true;
                let (pane, views) = access.parts();
                pane.settle_scrollback_with_views(views);
                dcs::dispatch_hook(hook, access, effects);
            }
            dcs::HookAccumulation::NotDcs(action) => {
                use vtepp::Action;
                check_deadline |= match &action {
                    Action::OscDispatch(..) | Action::ApcDispatch(_) => true,
                    Action::PrintAscii(run) => run.len() >= 1024,
                    Action::PrintText(run) => run.len() >= 256,
                    Action::CsiDispatch { action, .. } => matches!(
                        action,
                        'J' | 'S' | 'T' | 'L' | 'M' | 'h' | 'l' | 't' | 'x' | 'v' | 'z'
                    ),
                    _ => false,
                };
                if matches!(&action, Action::ApcDispatch(data) if data.starts_with(b"G")) {
                    let (pane, views) = access.parts();
                    pane.settle_scrollback_with_views(views);
                }
                let can_resize = matches!(
                    &action,
                    Action::CsiDispatch { .. } | Action::EscDispatch { .. }
                );
                let mut split_osc =
                    if matches!(action, Action::OscDispatch(..) | Action::CancelOsc { .. }) {
                        previous_osc_len = 0;
                        osc_was_discarded = false;
                        frame.split_osc.take()
                    } else {
                        None
                    };
                if matches!(action, Action::OscDispatch(..))
                    && let Some(split) = &mut split_osc
                {
                    split.release_transfer_claim(&mut access.pane().protocol);
                }
                if let Action::CancelOsc {
                    prefix,
                    interrupted,
                    payload_complete,
                } = action
                {
                    crate::osc::cancel(
                        access.pane(),
                        &prefix,
                        interrupted,
                        payload_complete,
                        split_osc.as_mut(),
                    );
                    if let Some(split) = &mut split_osc {
                        split.abort_partial(&mut access.pane().protocol);
                    }
                } else if let (Some(revisions), Action::OscDispatch(data, _)) =
                    (&mut split_osc, &action)
                    && !revisions.accepts_protocol_packet(data, &access.pane().protocol)
                {
                    revisions.abort_partial(&mut access.pane().protocol);
                    continue;
                } else if baseline.pace_scroll
                    && matches!(action, Action::PrintAscii(_) | Action::PrintText(_))
                    && access.pane().smooth_scroll_pacing()
                    && let Some(budget) = budget
                {
                    unapplied_print_bytes =
                        apply_paced_print(access, action, effects, budget, baseline.scroll);
                    if unapplied_print_bytes != 0 {
                        yielded = true;
                        break;
                    }
                } else {
                    pending = apply::apply(access, action, effects, split_osc.as_ref());
                }
                if can_resize && !effects.text_area_changed {
                    let viewport = &access.pane().viewport;
                    effects.text_area_changed = baseline.viewport != (viewport.cols, viewport.rows);
                }
                if matches!(pending, dispatch::PendingApplication::ResetTextEncoding) {
                    parser.reset_text_encoding();
                    frame.reset_caller_encoding = true;
                    pending = dispatch::PendingApplication::None;
                }
            }
        }
        // Keep bytes from earlier actions in this batch eligible for
        // delivery when the current action starts a clipboard read.
        if effects.host_bytes.len() != reply_start {
            access
                .pane()
                .pending_clipboard_read
                .defer_host_replies(effects, reply_start);
        }
        if effects
            .clipboard_replies
            .last()
            .is_some_and(io::clipboard::ClipboardReply::needs_encoding)
        {
            // Later actions write directly to host_bytes. Encode
            // before resuming so they cannot overtake this reply.
            if baseline.standalone {
                effects.encode_clipboard_replies();
            } else {
                yielded = true;
                break;
            }
        }
        if !matches!(pending, dispatch::PendingApplication::None) {
            break;
        }
        let pane = access.pane();
        if baseline.pace_scroll && pane.pace_scroll_since(baseline.scroll) {
            yielded = true;
            break;
        }
    }
    // Both print runs borrow ground-state input and leave the parser
    // in ground state. An unapplied tail starts on a character
    // boundary.
    let consumed = parser.tell() - unapplied_print_bytes;
    // Keep the first slice's revisions even if the payload times out. The
    // parser still emits a cancellation when it reaches the end of that OSC.
    let pending_string = frame.parser.pending_string();
    if frame.split_osc.is_none() && frame.parser.has_pending_osc() {
        let payload = pending_string.map(|(_, bytes)| bytes);
        let owner = payload.map(|_| NEXT_PARTIAL_OSC_OWNER.fetch_add(1, Relaxed));
        frame.split_osc = Some(crate::osc::SplitOscRevisions::capture(
            access.pane(),
            payload,
            owner,
        ));
    }
    if pending_string.is_none() && !frame.dcs.receiving_payload() {
        frame.string_deadline = None;
        // Overflow can discard the buffer before the parser emits CancelOsc.
        if let Some(split) = &mut frame.split_osc {
            let protocol = &mut access.pane().protocol;
            if !osc_was_discarded && let Some(prefix) = frame.parser.discarded_osc_prefix() {
                split.cancel_discarded_payload(prefix, false, protocol);
            }
            split.abort_partial(protocol);
        }
    } else if consumed != 0 {
        let deadline = Instant::now() + PAYLOAD_IDLE_TIMEOUT;
        frame.string_deadline = Some(deadline);
        if let Some((kind, bytes)) = pending_string {
            let pane = access.pane();
            refresh_upload_deadline(&mut pane.images, kind, bytes, deadline);
            if kind == vtepp::StringKind::Osc
                && let Some(revisions) = &mut frame.split_osc
            {
                let payload_complete = frame.parser.osc_payload_complete();
                // A parser waiting for the backslash leaves that state on the
                // next byte. This slice consumed ESC if it ends in that state.
                if payload_complete || bytes.len() > previous_osc_len {
                    revisions.refresh_deadline(
                        bytes,
                        payload_complete,
                        &mut pane.protocol,
                        deadline,
                    );
                }
            }
        }
    }
    SliceOutcome {
        pending,
        yielded,
        consumed,
    }
}

fn finalize_batch(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    effects: &mut TerminalEffects,
    baseline: BatchBaseline,
) {
    pane.settle_scrollback_with_views(views);
    if baseline.standalone {
        pane.flush_palette_rows();
    }
    let resized = baseline.viewport != (pane.viewport.cols, pane.viewport.rows);
    crate::osc::pointer::select(&mut pane.modes, pane.active.is_alternate);
    effects.pointer_changed |= baseline.pointer != pane.modes.pointer;
    // Resizing back to the original dimensions can still change the
    // placement of content captured by an older snapshot.
    if resized || effects.text_area_changed {
        pane.invalidate_geometry_stamp();
        let scrolled_rows = std::mem::take(&mut pane.active.grid.edits.scrolled_rows);
        pane.active.grid.edits.damaged_rows.clear();
        let mut any_selection_cleared = false;
        for view in views.iter_mut() {
            any_selection_cleared |= view.invalidate_scrolled_selection(pane, &scrolled_rows);
            view.snapshot.invalidate_grid();
        }
        if any_selection_cleared {
            pane.sync_view_tracking(views);
        }
    }
    let pane_mirror_changed = baseline.input_context != crate::InputMirror::capture_pane(pane);
    effects.pane_input_mirror_changed |= pane_mirror_changed;
    effects.input_context_changed |= pane_mirror_changed;
    effects.view_input_mirror_changed |= baseline.view_input.changed(pane, views);
    // A VT command can change the text area even if the host cannot
    // honor the accompanying window-size request.
    // Mode 2048 may also have reported an intermediate size even if the
    // final viewport matches the one at the start of the batch.
    effects.text_area_changed =
        resized || (effects.text_area_changed && pane.unreported_text_area_size().is_some());
    // A live session publishes mode 2048 only after the PTY confirms
    // the new size. Standalone parser users have no PTY to synchronize.
    if effects.text_area_changed
        && baseline.standalone
        && let Some(size) = pane.record_text_area_resize()
    {
        let reply_start = effects.host_bytes.len();
        size.write_resize_report(pane.modes.c1_mode, &mut effects.host_bytes);
        pane.pending_clipboard_read
            .defer_host_replies(effects, reply_start);
    }
}

#[cfg(test)]
mod osc_tests;

#[cfg(test)]
mod tests {
    use config41::ProgramAllowlist;
    use parking_lot::Mutex;

    use super::*;
    use crate::snapshot::snapshot_terminal;
    use crate::test_support::TestTerm;

    fn process_shared_slice(
        processor: &mut TerminalProcessor,
        terminal: &Mutex<Terminal>,
        bytes: &[u8],
    ) -> TerminalEffects {
        let (consumed, effects) =
            processor.process(TerminalAccess::Shared(&mut terminal.lock()), bytes, None);
        assert_eq!(consumed, bytes.len());
        effects
    }

    #[test]
    fn split_kitty_file_packet_cannot_complete_or_cancel_a_replacement() {
        const BEGIN: &[u8] =
            b"\x1b]5113;id=t;ac=send;q=2\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07";
        const FINISH: &[u8] = b"\x1b]5113;id=t;ac=end_data;fid=f;d=Qg==\x07";
        for terminator in *b"\x07\x18" {
            let terminal = Mutex::new(TestTerm::new_80x24().inner);
            let mut processor = TerminalProcessor::new();
            let mut replacement = TerminalProcessor::new();
            process_shared_slice(&mut processor, &terminal, BEGIN);
            let mut packet = b"\x1b]5113;id=t;ac=end_data;fid=f;d=".to_vec();
            packet.extend("QUFB".repeat(1100).bytes());
            packet.push(terminator);
            let (first, tail) = packet.split_at(PARSE_SLICE);
            process_shared_slice(&mut processor, &terminal, first);

            process_shared_slice(&mut replacement, &terminal, b"\x1b]5113;id=t;ac=cancel\x07");
            process_shared_slice(&mut replacement, &terminal, BEGIN);
            let stale = process_shared_slice(&mut processor, &terminal, tail);
            assert!(stale.iterm_downloads.is_empty());
            let fresh = process_shared_slice(&mut processor, &terminal, FINISH);
            assert_eq!(fresh.iterm_downloads.len(), 1);
            assert_eq!(fresh.iterm_downloads[0].bytes, b"B");
        }
    }

    #[test]
    fn split_kitty_file_cancellation_keeps_newer_files() {
        for (header, ending, identifies_session) in [
            ("id=t;ac=data;fid=1;d=", "\x18", true),
            ("id=t;ac=data;fid=1;d=", ";broken\x07", true),
            ("ac=data;fid=1;d=", "\x18", false),
            ("ac=data;fid=1;d=", ";broken\x07", false),
        ] {
            let terminal = Mutex::new(TestTerm::new_80x24().inner);
            let mut processor = TerminalProcessor::new();
            let mut other = TerminalProcessor::new();
            process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=t;ac=send;q=2\x07\x1b]5113;id=t;ac=file;fid=1;n=YQ==\x07\
                  \x1b]5113;id=t;ac=data;fid=1;d=QQ==\x07\
                  \x1b]5113;id=u;ac=send;q=2\x07\x1b]5113;id=u;ac=file;fid=1;n=Yg==\x07",
            );
            let packet = format!("\x1b]5113;{header}{}{ending}", "QkJC".repeat(1100));
            let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
            process_shared_slice(&mut processor, &terminal, first);
            process_shared_slice(
                &mut other,
                &terminal,
                b"\x1b]5113;id=t;ac=file;fid=2;n=Yw==\x07\x1b]5113;id=t;ac=data;fid=2;d=RA==\x07",
            );
            process_shared_slice(&mut processor, &terminal, tail);
            let stale = process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=t;ac=end_data;fid=1;d=Qw==\x07",
            );
            assert!(stale.iterm_downloads.is_empty());
            let fresh = process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=t;ac=end_data;fid=2;d=RQ==\x07",
            );
            assert_eq!(fresh.iterm_downloads.len(), 1);
            assert_eq!(fresh.iterm_downloads[0].bytes, b"DE");
            let unrelated = process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=u;ac=end_data;fid=1;d=Rg==\x07",
            );
            assert_eq!(
                unrelated.iterm_downloads.len(),
                usize::from(identifies_session)
            );
        }
    }

    #[test]
    fn split_vscode_command_keeps_the_command_started_after_reset() {
        let terminal = Mutex::new(TestTerm::new_80x24().inner);
        let mut processor = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        process_shared_slice(&mut processor, &terminal, b"\x1b]633;A\x07\x1b]633;B\x07");
        let packet = format!("\x1b]633;E;{}\x07", "\\x61".repeat(1200));
        let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
        process_shared_slice(&mut processor, &terminal, first);
        process_shared_slice(
            &mut other,
            &terminal,
            b"\x1bc\x1b]633;A\x07\x1b]633;B\x07\x1b]633;E;new command\x07",
        );
        process_shared_slice(&mut processor, &terminal, tail);
        let terminal = terminal.lock();
        let prompt = terminal.pane.metadata.current_prompt_row.unwrap();
        assert_eq!(
            terminal.pane.metadata.command_metas[&prompt]
                .untrusted_command_line
                .as_deref(),
            Some("new command")
        );
    }

    #[test]
    fn split_vscode_directory_keeps_a_newer_osc_7_directory() {
        let terminal = Mutex::new(TestTerm::new_80x24().inner);
        let mut processor = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        let root = if cfg!(windows) { "C:/tmp/" } else { "/tmp/" };
        let packet = format!("\x1b]633;P;Cwd={root}{}\x07", "\\x61".repeat(1200));
        let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
        process_shared_slice(&mut processor, &terminal, first);
        let update = format!(
            "\x1b]7;file://localhost/{}new\x07",
            root.trim_start_matches('/')
        );
        process_shared_slice(&mut other, &terminal, update.as_bytes());
        process_shared_slice(&mut processor, &terminal, tail);
        let terminal = terminal.lock();
        assert_eq!(
            terminal.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new(&format!("{root}new")))
        );
        assert!(terminal.pane.metadata.current_directory_is_local_uri);
    }

    #[test]
    fn replacing_protocol_state_rejects_an_old_split_kitty_file_packet() {
        const BEGIN: &[u8] =
            b"\x1b]5113;id=t;ac=send;q=2\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07";
        for terminator in *b"\x07\x18" {
            let terminal = Mutex::new(TestTerm::new_80x24().inner);
            let mut processor = TerminalProcessor::new();
            let mut other = TerminalProcessor::new();
            process_shared_slice(&mut processor, &terminal, BEGIN);
            let mut packet = b"\x1b]5113;id=t;ac=end_data;fid=f;d=".to_vec();
            packet.extend("QUFB".repeat(1200).bytes());
            packet.push(terminator);
            let (first, tail) = packet.split_at(PARSE_SLICE);
            process_shared_slice(&mut processor, &terminal, first);

            terminal.lock().pane.protocol = Default::default();
            process_shared_slice(&mut other, &terminal, BEGIN);
            let deadline = terminal.lock().pane.protocol.kitty_transfers.deadline();
            let (more, tail) = tail.split_at(4);
            process_shared_slice(&mut processor, &terminal, more);
            assert_eq!(
                terminal.lock().pane.protocol.kitty_transfers.deadline(),
                deadline
            );
            let stale = process_shared_slice(&mut processor, &terminal, tail);
            assert!(stale.iterm_downloads.is_empty());
            let fresh = process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=t;ac=end_data;fid=f;d=Qg==\x07",
            );
            assert_eq!(fresh.iterm_downloads.len(), 1);
            assert_eq!(fresh.iterm_downloads[0].bytes, b"B");
        }
    }

    #[test]
    fn split_kitty_clipboard_packet_cannot_append_to_or_cancel_a_replacement() {
        for terminator in *b"\x07\x18" {
            let mut term = TestTerm::new_80x24();
            term.pane.clipboard = clip41::Clipboard::in_memory();
            term.pane.protocol.feature_permissions.clipboard.write =
                config41::PermissionPolicy::Allow;
            let terminal = Mutex::new(term.inner);
            let mut processor = TerminalProcessor::new();
            let mut replacement = TerminalProcessor::new();
            process_shared_slice(&mut processor, &terminal, b"\x1b]5522;type=write:id=w\x07");
            let mut packet = b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;".to_vec();
            packet.extend("QUFB".repeat(1100).bytes());
            packet.push(terminator);
            let (first, tail) = packet.split_at(PARSE_SLICE);
            process_shared_slice(&mut processor, &terminal, first);

            process_shared_slice(
                &mut replacement,
                &terminal,
                b"\x1bc\x1b]5522;type=write:id=w\x07",
            );
            let stale = process_shared_slice(&mut processor, &terminal, tail);
            assert!(stale.host_bytes.is_empty());
            let fresh = process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Qg==\x07\x1b]5522;type=wdata\x07",
            );
            assert_eq!(
                fresh.host_bytes,
                b"\x1b]5522;type=write:status=DONE:id=w\x1b\\"
            );
            assert_eq!(
                terminal
                    .lock()
                    .pane
                    .clipboard
                    .get(clip41::ClipboardKind::Clipboard)
                    .as_deref(),
                Some("B")
            );
        }
    }

    #[test]
    fn replacing_protocol_state_rejects_an_old_split_clipboard_packet() {
        const BEGIN: &[u8] = b"\x1b]5522;type=write:id=w\x07";
        let mut term = TestTerm::new_80x24();
        term.pane.clipboard = clip41::Clipboard::in_memory();
        term.pane.protocol.feature_permissions.clipboard.write = config41::PermissionPolicy::Allow;
        let terminal = Mutex::new(term.inner);
        let mut processor = TerminalProcessor::new();
        let mut other = TerminalProcessor::new();
        process_shared_slice(&mut processor, &terminal, BEGIN);
        let packet = format!(
            "\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;{}\x07",
            "QUFB".repeat(1200)
        );
        let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
        process_shared_slice(&mut processor, &terminal, first);
        {
            let mut terminal = terminal.lock();
            terminal.pane.protocol = Default::default();
            terminal.pane.protocol.feature_permissions.clipboard.write =
                config41::PermissionPolicy::Allow;
        }
        process_shared_slice(&mut other, &terminal, BEGIN);
        let deadline = terminal.lock().pane.protocol.kitty_clipboard.deadline();
        let (more, tail) = tail.split_at(4);
        process_shared_slice(&mut processor, &terminal, more);
        assert_eq!(
            terminal.lock().pane.protocol.kitty_clipboard.deadline(),
            deadline
        );
        process_shared_slice(&mut processor, &terminal, tail);
        process_shared_slice(
            &mut processor,
            &terminal,
            b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Qg==\x07\x1b]5522;type=wdata\x07",
        );
        assert_eq!(
            terminal
                .lock()
                .pane
                .clipboard
                .get(clip41::ClipboardKind::Clipboard)
                .as_deref(),
            Some("B")
        );
    }

    #[test]
    fn split_kitty_file_activity_prevents_idle_expiration() {
        for active in [false, true] {
            let terminal = Mutex::new(TestTerm::new_80x24().inner);
            let mut processor = TerminalProcessor::new();
            process_shared_slice(
                &mut processor,
                &terminal,
                b"\x1b]5113;id=t;ac=send;q=2\x07\x1b]5113;id=t;ac=file;fid=f;n=YQ==\x07",
            );
            let original = terminal
                .lock()
                .pane
                .protocol
                .kitty_transfers
                .deadline()
                .unwrap();
            let packet = format!(
                "\x1b]5113;id=t;ac=end_data;fid=f;d={}\x07",
                "QUFB".repeat(1200)
            );
            let tail = if active {
                let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
                process_shared_slice(&mut processor, &terminal, first);
                tail
            } else {
                packet.as_bytes()
            };
            processor.expire_payloads(&mut terminal.lock(), original);
            let effects = process_shared_slice(&mut processor, &terminal, tail);
            assert_eq!(effects.iterm_downloads.len(), usize::from(active));
            if active {
                assert_eq!(effects.iterm_downloads[0].bytes, vec![b'A'; 3600]);
            }
        }
    }

    #[test]
    fn split_kitty_clipboard_activity_prevents_idle_expiration() {
        for active in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.pane.clipboard = clip41::Clipboard::in_memory();
            term.pane
                .clipboard
                .set(clip41::ClipboardKind::Clipboard, "original");
            term.pane.protocol.feature_permissions.clipboard.write =
                config41::PermissionPolicy::Allow;
            let terminal = Mutex::new(term.inner);
            let mut processor = TerminalProcessor::new();
            process_shared_slice(&mut processor, &terminal, b"\x1b]5522;type=write:id=w\x07");
            let original = terminal
                .lock()
                .pane
                .protocol
                .kitty_clipboard
                .deadline()
                .unwrap();
            let packet = format!(
                "\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;{}\x07\x1b]5522;type=wdata\x07",
                "QUFB".repeat(1200),
            );
            let tail = if active {
                let (first, tail) = packet.as_bytes().split_at(PARSE_SLICE);
                process_shared_slice(&mut processor, &terminal, first);
                tail
            } else {
                packet.as_bytes()
            };
            processor.expire_payloads(&mut terminal.lock(), original);
            process_shared_slice(&mut processor, &terminal, tail);
            assert_eq!(
                terminal
                    .lock()
                    .pane
                    .clipboard
                    .get(clip41::ClipboardKind::Clipboard),
                Some(if active {
                    "A".repeat(3600)
                } else {
                    "original".into()
                })
            );
        }
    }

    #[test]
    fn idle_tick_schedules_synchronized_output_release() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut term.inner, b"\x1b[?2026hA");
        let now = Instant::now();
        let (_, wake) = processor.tick(&mut term.inner, now);
        assert!(crate::snapshot_at(&mut term.inner, now).synchronized_update_active);
        let end = wake.unwrap();
        assert_eq!(
            processor
                .tick(&mut term.inner, end - Duration::from_nanos(1))
                .1,
            Some(end)
        );
        assert!(processor.tick(&mut term.inner, end).1.is_none());
        // A worker that published just before the deadline must wake again.
        assert_eq!(processor.protocol_deadline(&term.inner, None), Some(end));
        let snapshot = crate::snapshot_at(&mut term.inner, end);
        assert!(!snapshot.synchronized_update_active);
        assert_eq!(snapshot.rows[0].cells[0], "A");
        assert!(processor.protocol_deadline(&term.inner, None).is_none());
    }

    #[test]
    fn unfinished_notifications_expire_before_another_client_can_complete_them() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.feature_permissions.notifications = true;
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut term.inner, b"\x1b]99;i=1:d=0;old\x07");
        let deadline = processor.payload_deadline(&term.inner).unwrap();
        processor.expire_payloads(&mut term.inner, deadline);
        assert!(processor.payload_deadline(&term.inner).is_none());
        assert!(
            processor
                .process_bytes(&mut term.inner, b"\x1b]99;i=1;\x07")
                .kitty_notifications
                .is_empty()
        );
    }

    #[test]
    fn idle_kitty_clipboard_transfer_cannot_be_completed_by_a_later_client() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut term.inner,
            b"\x1b]5522;type=write\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QQ==\x07",
        );
        let deadline = processor.payload_deadline(&term.inner).unwrap();
        processor.expire_payloads(&mut term.inner, deadline);
        assert!(processor.payload_deadline(&term.inner).is_none());
        assert!(
            processor
                .process_bytes(&mut term.inner, b"\x1b]5522;type=wdata\x07")
                .is_empty()
        );
    }

    #[test]
    fn idle_image_uploads_expire_independently_and_cannot_be_resumed() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut term.inner,
            b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\\
              \x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=Y\x07",
        );

        let early = Instant::now() + Duration::from_secs(1);
        term.inner.pane.images.kitty_upload.deadline = Some(early);
        term.inner.pane.images.iterm_upload.deadline = Some(early);
        processor.process_bytes(&mut term.inner, b"\x1b]1337;FilePart=Q==\x07");
        assert_eq!(processor.payload_deadline(&term.inner), Some(early));
        let (_, next) = processor.tick(&mut term.inner, early);
        assert!(next.is_some_and(|deadline| deadline > early));
        assert!(term.inner.pane.images.kitty_chunked.cmd.is_none());
        assert!(term.inner.pane.images.kitty_chunked.payload.is_empty());
        assert_eq!(
            term.inner.pane.images.iterm_chunked.pending_payload_len(),
            Some(4)
        );

        assert!(processor.tick(&mut term.inner, next.unwrap()).1.is_none());
        let mut later_client = TerminalProcessor::new();
        let effects = later_client.process_bytes(
            &mut term.inner,
            b"\x1b_Gm=0;/w==\x1b\\\x1b]1337;FilePart=Yg==\x07\x1b]1337;FileEnd\x07",
        );
        assert!(effects.host_bytes.is_empty());
        assert!(effects.iterm_downloads.is_empty());
        assert!(term.kitty_images().get(7).is_none());

        let effects = later_client.process_bytes(
            &mut term.inner,
            b"\x1b_Ga=t,f=32,s=1,v=1,i=8,m=1;AP8A\x1b\\\x1b_Gm=0;/w==\x1b\\\
              \x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=Yw==\x07\x1b]1337;FileEnd\x07",
        );
        assert_eq!(effects.host_bytes, b"\x1b_Gi=8;OK\x1b\\");
        assert_eq!(effects.iterm_downloads[0].bytes, b"c");
        assert!(later_client.payload_deadline(&term.inner).is_none());
    }

    #[test]
    fn bytes_in_an_unfinished_image_part_refresh_only_its_upload() {
        for (prefix, tail, kitty) in [
            (b"\x1b_Gm=0;/w".as_slice(), b"==\x1b\\".as_slice(), true),
            (
                b"\x1b]1337;FilePart=Q",
                b"==\x07\x1b]1337;FileEnd\x07",
                false,
            ),
        ] {
            for stalled in [false, true] {
                let mut term = TestTerm::new_80x24();
                let mut processor = TerminalProcessor::new();
                processor.process_bytes(
                    &mut term.inner,
                    b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\\
                      \x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=Y\x07",
                );
                let original_deadline = Instant::now() + Duration::from_secs(1);
                term.inner.pane.images.kitty_upload.deadline = Some(original_deadline);
                term.inner.pane.images.iterm_upload.deadline = Some(original_deadline);
                processor.process_bytes(&mut term.inner, prefix);

                let (_, next) = processor.tick(&mut term.inner, original_deadline);
                let continued = next.unwrap();
                assert!(continued > original_deadline);
                let images = &term.inner.pane.images;
                assert_eq!(images.kitty_chunked.cmd.is_some(), kitty);
                assert_ne!(images.iterm_chunked.pending_payload_len().is_some(), kitty);

                processor.process_bytes(&mut term.inner, b"");
                assert_eq!(processor.payload_deadline(&term.inner), Some(continued));
                if stalled {
                    assert!(processor.tick(&mut term.inner, continued).1.is_none());
                }
                let effects = processor.process_bytes(&mut term.inner, tail);
                if stalled {
                    assert!(effects.host_bytes.is_empty());
                    assert!(effects.iterm_downloads.is_empty());
                    assert!(term.kitty_images().get(7).is_none());
                } else if kitty {
                    assert_eq!(effects.host_bytes, b"\x1b_Gi=7;OK\x1b\\");
                    assert!(term.kitty_images().get(7).is_some());
                } else {
                    assert_eq!(effects.iterm_downloads.len(), 1);
                    assert_eq!(effects.iterm_downloads[0].bytes, b"a");
                }
                assert!(processor.payload_deadline(&term.inner).is_none());
            }
        }
    }

    #[test]
    fn unrelated_graphics_strings_do_not_refresh_image_uploads() {
        for unrelated in [
            b"\x1b_Ga=q,e=T,i=13;AAAA".as_slice(),
            b"\x1b]1337;File=:YQ==",
            b"\x1b]01337;FilePart=AAAA",
        ] {
            let mut term = TestTerm::new_80x24();
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(
                &mut term.inner,
                b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\\
                  \x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07",
            );
            let original_deadline = Instant::now() + Duration::from_secs(1);
            term.inner.pane.images.kitty_upload.deadline = Some(original_deadline);
            term.inner.pane.images.iterm_upload.deadline = Some(original_deadline);
            processor.process_bytes(&mut term.inner, unrelated);
            assert!(
                processor
                    .tick(&mut term.inner, original_deadline)
                    .1
                    .is_some()
            );
            assert!(term.inner.pane.images.kitty_chunked.cmd.is_none());
            assert_eq!(
                term.inner.pane.images.iterm_chunked.pending_payload_len(),
                None
            );
        }
    }

    #[test]
    fn large_multipart_appends_publish_in_pty_order() {
        let terminal = Mutex::new(TestTerm::new_80x24().inner);
        let mut terminal = terminal.lock();
        let mut processor = TerminalProcessor::new();
        let chunk = "AAAA".repeat(PARSE_SLICE / 4 + 1);
        let width = chunk.len() / 2;
        let input = format!(
            "\x1b_Ga=t,f=24,s={width},v=1,i=7,m=1;{chunk}\x1b\\\x1b_Gm=0;{chunk}\x1b\\\x1b_Ga=d,\
             d=I,i=7\x1b\\\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart={chunk}\x07\x1b]1337;\
             FilePart={chunk}\x07\x1b]1337;FileEnd\x07\x1b]1337;File=:YQ==\x07",
        );

        let (consumed, effects) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            input.as_bytes(),
            None,
        );
        assert_eq!(consumed, input.len());
        assert_eq!(effects.host_bytes, b"\x1b_Gi=7;OK\x1b\\");
        assert!(terminal.kitty_images().get(7).is_none());
        assert_eq!(effects.iterm_downloads.len(), 2);
        assert_eq!(effects.iterm_downloads[0].bytes, vec![0; width * 3]);
        assert_eq!(effects.iterm_downloads[1].bytes, b"a");
        assert!(processor.payload_deadline(&terminal).is_none());
    }

    #[test]
    fn idle_strings_expire_without_dispatching_their_tail() {
        for (start, tail) in [
            (b"\x1b]2;title".as_slice(), b"hidden\x07X".as_slice()),
            (b"\x1b_Ga=t;", b"hidden\x1b\\X"),
            (b"\x1bP$q", b"m\x1b\\X"),
            (b"\x1bP+q524742\x1b", b"\\X"),
        ] {
            let mut term = TestTerm::new_80x24();
            let mut processor = TerminalProcessor::new();
            processor.process_bytes(&mut term.inner, start);
            let deadline = processor.payload_deadline(&term.inner).unwrap();
            processor.process_bytes(&mut term.inner, b"");
            assert_eq!(processor.payload_deadline(&term.inner), Some(deadline));
            processor.expire_payloads(&mut term.inner, deadline - Duration::from_nanos(1));
            assert_eq!(processor.payload_deadline(&term.inner), Some(deadline));
            processor.expire_payloads(&mut term.inner, deadline);
            assert_eq!(processor.payload_deadline(&term.inner), None);
            let effects = processor.process_bytes(&mut term.inner, tail);
            assert!(effects.host_bytes.is_empty());
            assert!(term.pane.metadata.current_title.is_none());
            assert_eq!(term.row_text(0).trim_end(), "X");
        }
    }

    #[test]
    fn expired_dcs_cannot_replace_a_key_or_consume_the_next_query() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.feature_permissions.udks = ProgramAllowlist::AllowAll;
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(&mut term.inner, b"\x1bP0;1|17/41\x1b\\\x1bP0;1|17/42");
        let deadline = processor.payload_deadline(&term.inner).unwrap();
        let (_, next) = processor.tick(&mut term.inner, deadline);
        assert!(next.is_none());
        let effects = processor.process_bytes(&mut term.inner, b"43\x1b\\\x1bP$qm\x1b\\");
        assert_eq!(term.user_defined_key(17), Some(b"A".to_vec()));
        assert_eq!(effects.host_bytes, b"\x1bP1$r0m\x1b\\");
    }

    #[test]
    fn eof_discards_unfinished_images_downloads_and_queries() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes(
            &mut term.inner,
            b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\",
        );
        processor.process_bytes(
            &mut term.inner,
            b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07\x1bP$qm",
        );
        assert!(
            processor
                .finish_input(&mut term.inner)
                .host_bytes
                .is_empty()
        );
        assert!(processor.payload_deadline(&term.inner).is_none());
        let tail = processor.process_bytes(&mut term.inner, b"\x1b\\\x1b]1337;FileEnd\x07");
        assert!(tail.host_bytes.is_empty());
        assert!(tail.iterm_downloads.is_empty());
        processor.process_bytes(&mut term.inner, b"\x1b_Gm=0;/w==\x1b\\");
        assert!(term.kitty_images().get(7).is_none());
    }

    #[test]
    fn discarded_metadata_preserves_transfers_and_closes_invalid_links() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(
            b"\x1b]5113;id=test;ac=send;q=2\x07\x1b]5113;id=test;ac=file;fid=1;n=YQ==\x07",
        );
        term.process(b"\x1b]8;;https://example.com\x07");
        for code in ["2", "8"] {
            term.process(format!("\x1b]{code};;").as_bytes());
            term.process(&vec![b'x'; vtepp::STRING_PREFIX_LEN]);
            term.process(b"\x07");
            assert_eq!(term.pane.active.current_hyperlink.is_some(), code == "2");
        }
        term.process(b"\x1b]1337;FileEnd\x07\x1b]5113;id=test;ac=end_data;fid=1;d=Yg==\x07");
        assert_eq!(term.effects.iterm_downloads.len(), 2);
        assert_eq!(term.effects.iterm_downloads[0].bytes, b"a");
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"b");
    }

    #[test]
    fn interrupted_iterm_subcommands_only_cancel_multipart_downloads_they_could_affect() {
        for (command, preserves_download) in [
            (b"CurrentDir=/tmp/work".as_slice(), true),
            (b"File=:Yg==", true),
            (b"FilePart=Yg==", false),
            (b"FilePa", false),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
            term.process(b"\x1b]1337;");
            for byte in command.chunks(1) {
                term.process(byte);
            }
            term.process(b"\x18");
            term.process(b"\x1b]1337;FileEnd\x07");
            let download = term.effects.iterm_downloads.first();
            assert_eq!(
                download.map(|download| download.bytes.as_slice()),
                preserves_download.then_some(b"a".as_slice())
            );
        }
    }

    #[test]
    fn discarded_kitty_transfer_packet_only_cancels_the_identified_session() {
        for overflow in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.process(
                b"\x1b]5113;id=one;ac=send;q=2\x07\x1b]5113;id=one;ac=file;fid=1;n=YQ==\x07\
                  \x1b]5113;id=two;ac=send;q=2\x07\x1b]5113;id=two;ac=file;fid=1;n=Yg==\x07",
            );
            term.process(b"\x1b]5113;ac=data;i");
            term.process(b"d=on");
            term.process(b"e;fid=1;d=YQ==");
            if overflow {
                term.process(&vec![b'A'; vtepp::STRING_PREFIX_LEN]);
                term.process(b"\x07");
            } else {
                term.process(b"\x18");
            }
            term.process(
                b"\x1b]5113;id=one;ac=end_data;fid=1;d=YQ==\x07\
                  \x1b]5113;id=two;ac=end_data;fid=1;d=Yg==\x07",
            );
            assert_eq!(term.effects.iterm_downloads.len(), 1);
            assert_eq!(term.effects.iterm_downloads[0].bytes, b"b");
        }
    }

    #[test]
    fn processor_limits_metadata_before_the_terminator_and_preserves_bulk_commands() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        let payload = vec![b'a'; vtepp::STRING_PREFIX_LEN];
        for (prefix, retained) in [
            (b"\x1b]2;".as_slice(), false),
            (b"\x1b_X", false),
            (b"\x1b_G", false),
            (b"\x1b_Ga=t;", true),
            (b"\x1b]1337;FilePart=", true),
            (b"\x1b]1337;File=", true),
            (b"\x1b]52;c;", true),
        ] {
            processor.process_bytes(&mut term.inner, prefix);
            processor.process_bytes(&mut term.inner, &payload);
            assert_eq!(processor.payload_deadline(&term.inner).is_some(), retained);
            processor.process_bytes(&mut term.inner, b"\x18");
        }
        processor.process_bytes(&mut term.inner, b"\x1b]0052;cccccccccccccccc;");
        processor.process_bytes(&mut term.inner, &vec![b'A'; 1024 * 1024]);
        assert!(processor.payload_deadline(&term.inner).is_some());
        processor.process_bytes(&mut term.inner, b"A");
        assert!(processor.payload_deadline(&term.inner).is_none());
    }

    #[test]
    fn expensive_actions_check_deadline_before_consuming_more_input() {
        for prefix in [
            b"\x1b]2;title\x07".as_slice(),
            b"\x1b_Ga=q;\x1b\\",
            b"\x1bPq\x1b\\",
            b"\x1b[2J",
        ] {
            let terminal = Mutex::new(TestTerm::new_80x24().inner);
            let mut terminal = terminal.lock();
            let mut processor = TerminalProcessor::new();
            let mut budget = BatchBudget::new(Instant::now(), 1024, false);
            budget.expire_after_checks(1);
            let input = [prefix, b"X"].concat();
            let (consumed, _) = processor.process(
                TerminalAccess::Shared(&mut terminal),
                &input,
                Some(&mut budget),
            );
            assert_eq!(consumed, prefix.len());
        }
    }

    #[test]
    fn sixel_unlocks_and_parser_slices_leave_palette_work_for_batch_end() {
        let mut term = TestTerm::new(4, 2, 1024, 16, 8);
        term.process(b"\x1b[38;5;196mA");
        term.process(&b"\r\nA".repeat(1025));
        let shared = Mutex::new(term.inner);
        let mut terminal = shared.lock();
        let mut processor = TerminalProcessor::new();
        let original = terminal.pane.active.grid.rows[0].meta[0].fg;
        let live_top = terminal.pane.active.grid.rows.len() - 2;
        assert_eq!(live_top, 1024);
        for input in [
            b"\x1b]4;196;#123456\x07\x1bPq\x1b\\",
            b"\x1b]4;196;#abcdef\x07\x1bPq\x1b\\",
        ] {
            processor.process(TerminalAccess::Shared(&mut terminal), input, None);
            assert_eq!(
                terminal.pane.active.grid.rows[live_top].meta[0].fg,
                original
            );
            let current = terminal.pane.colors.palette.indexed_color(196);
            let row = crate::view::visible_row(
                &terminal.pane.active,
                &terminal.pane.viewport,
                terminal.viewport_offset(),
                0,
            )
            .unwrap();
            assert_eq!(row.meta[0].fg, current);
            assert_eq!(snapshot_terminal(&mut terminal).rows[0].fg[0], current);
        }
        terminal.pane.flush_palette_rows();
        assert_eq!(
            terminal.pane.active.grid.rows[live_top].meta[0].fg,
            palette::Srgb::new(0xab, 0xcd, 0xef)
        );
        assert!(
            terminal
                .pane
                .active
                .grid
                .rows
                .range(..live_top)
                .all(|row| row.meta[0].fg == original)
        );
    }

    #[test]
    fn identical_dec_colors_keep_the_row_palette_generation() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP2$p1;2;10;20;30/2;2;10;20;30\x1b\\\x1b[1;1;0,|");
        let generation = term.pane.active.palette_generation;
        let before = snapshot_terminal(&mut term.inner);
        term.process(b"\x1b[1;1;0,|\x1bP2$p1;2;10;20;30\x1b\\");
        let after = snapshot_terminal(&mut term.inner);
        assert!(std::sync::Arc::ptr_eq(&before.rows[0], &after.rows[0]));
        term.process(b"\x1b[1;2;0,|");
        assert_eq!(term.pane.colors.dec_color.text.fg, 2);
        assert_eq!(term.pane.active.palette_generation, generation);
        term.process(b"\x1bP2$p1;2;30;20;10\x1b\\");
        assert_ne!(term.pane.active.palette_generation, generation);
    }

    #[test]
    fn cursor_position_report_keeps_snapshot_rows_and_search_results() {
        let mut term = TestTerm::new_80x24();
        term.process(b"needle");
        term.update_search(crate::view::SearchAction::Open);
        term.update_search(crate::view::SearchAction::Append("needle"));
        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        let before = snapshot_terminal(&mut term.inner);

        term.process(b"\x1b[6n");

        assert_eq!(term.effects.host_bytes, b"\x1b[1;7R");
        assert!(!term.view.search.scan_pending());
        let after = snapshot_terminal(&mut term.inner);
        assert_eq!(before.rows.len(), after.rows.len());
        for (old, new) in before.rows.iter().zip(&after.rows) {
            assert!(std::sync::Arc::ptr_eq(old, new));
        }
    }

    #[test]
    fn synchronized_scene_resolves_the_palette_at_capture_time() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[31mA\x1b]4;1;#123456\x07\x1b[?2026h\x1b]4;1;#abcdef\x07");
        let snapshot = snapshot_terminal(&mut term.inner);
        let captured = &snapshot.synchronized_scene.as_ref().unwrap().snapshot;
        assert_eq!(captured.rows[0].fg[0], palette::Srgb::new(0x12, 0x34, 0x56));
        assert_eq!(snapshot.rows[0].fg[0], palette::Srgb::new(0xab, 0xcd, 0xef));
    }

    #[test]
    fn synchronized_update_captures_private_modes_in_parameter_order() {
        for final_byte in ['h', 'r'] {
            for reverse_before_sync in [false, true] {
                let (first, second) = if reverse_before_sync {
                    (5, 2026)
                } else {
                    (2026, 5)
                };
                let combined = format!("\x1b[?{first};{second}{final_byte}N");
                let separate = format!("\x1b[?{first}{final_byte}\x1b[?{second}{final_byte}N");
                for input in [combined, separate] {
                    let mut term = TestTerm::new_80x24();
                    if final_byte == 'r' {
                        term.process(b"\x1b[?5;2026h\x1b[?5;2026s\x1b[?5;2026l");
                    }
                    term.process(b"old\r");
                    term.process(input.as_bytes());
                    let snapshot = snapshot_terminal(&mut term.inner);
                    let captured = &snapshot.synchronized_scene.as_ref().unwrap().snapshot;
                    assert_eq!(&captured.rows[0].cells[..3], &["o", "l", "d"], "{input:?}");
                    assert_eq!(captured.screen_reverse, reverse_before_sync, "{input:?}");
                    assert_eq!(&snapshot.rows[0].cells[..3], &["N", "l", "d"], "{input:?}");
                    assert!(snapshot.screen_reverse, "{input:?}");
                }
            }
        }
    }

    #[test]
    fn synchronized_update_captures_the_alternate_screen_after_switching() {
        for input in [
            b"\x1b[?1049;2026hnew".as_slice(),
            b"\x1b[?1049h\x1b[?2026hnew",
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"old");
            let initial = snapshot_terminal(&mut term.inner);
            assert_eq!(&initial.rows[0].cells[..3], &["o", "l", "d"]);

            term.process(input);
            let snapshot = snapshot_terminal(&mut term.inner);
            let captured = &snapshot.synchronized_scene.as_ref().unwrap().snapshot;
            assert!(captured.on_alt_screen, "{input:?}");
            assert_eq!(&captured.rows[0].cells[3..6], &[" ", " ", " "], "{input:?}");
            assert_eq!(&snapshot.rows[0].cells[3..6], &["n", "e", "w"], "{input:?}");
        }
    }

    #[test]
    fn in_band_resize_reports_final_size_after_a_round_trip_in_one_batch() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b[1$~\x1b[?2048h\x1b[0$~");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[48;23;80;368;640t\x1b[48;24;80;384;640t"
        );

        term.process(b"\x1b[1$~\x1b[0$~");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn adjacent_column_requests_coalesce_only_host_resize() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[5;20r");
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        term.process(b"\x1b[132$|\x1b[80$|");
        assert!(snapshot.visuals.resized());
        assert_eq!(term.take_pending_host_resize(), None);
        assert_eq!(term.pane.viewport.cols, 80);

        term.process(b"\x1b[8;30;100t\x1b[132$|\x1b[80$|");
        assert_eq!(term.take_pending_host_resize(), Some((100, 30)));
    }

    #[test]
    fn column_round_trip_preserves_state_across_every_input_split() {
        let shrink = b"\x1b[80$|";
        let resize = b"\x1b[80$|\x1b[132$|";
        let setup = || {
            let mut term = TestTerm::new(132, 24, 100, 16, 8);
            term.allow_host_resize();
            // Disable wrapping, clear the default tabs and set a custom
            // tab stop at column 120, where the text and cursor are.
            term.process(b"\x1b[?7l\x1b[3g\x1b[1;120HX\x1b[1;120H\x1bH");
            assert_eq!(term.cell_char(0, 119), 'X');
            assert_eq!(term.pane.active.cursor.col, 119);
            assert!(term.pane.active.tab_stops[119]);
            term
        };

        let mut separate = setup();
        separate.process(shrink);
        separate.process(&resize[shrink.len()..]);
        assert_eq!(separate.cell_char(0, 119), ' ');
        assert_eq!(separate.pane.active.cursor.col, 79);
        assert!(!separate.pane.active.tab_stops[119]);
        assert!(separate.pane.active.tab_stops[120]);

        for split in 0..=resize.len() {
            let mut term = setup();
            term.process(&resize[..split]);
            term.process(&resize[split..]);
            assert_eq!(term.pane.viewport.cols, 132, "split {split}");
            assert_eq!(term.row_text(0), separate.row_text(0), "split {split}");
            assert_eq!(
                term.pane.active.cursor.col, separate.pane.active.cursor.col,
                "split {split}"
            );
            assert_eq!(
                term.pane.active.cursor.row, separate.pane.active.cursor.row,
                "split {split}"
            );
            assert_eq!(
                term.pane.active.tab_stops, separate.pane.active.tab_stops,
                "split {split}"
            );
            let expected_resize = if (shrink.len()..resize.len()).contains(&split) {
                Some((132, 24))
            } else {
                None
            };
            assert_eq!(
                term.take_pending_host_resize(),
                expected_resize,
                "split {split}"
            );
        }
    }

    #[test]
    fn adjacent_and_split_column_requests_reset_the_same_margins() {
        for (start_cols, first, second, wide) in [
            (80, b"\x1b[132$|".as_slice(), b"\x1b[80$|".as_slice(), false),
            (132, b"\x1b[80$|".as_slice(), b"\x1b[132$|".as_slice(), true),
        ] {
            for split in [false, true] {
                let mut term = TestTerm::new(start_cols, 24, 100, 16, 8);
                term.allow_host_resize();
                term.process(b"\x1b[?40h\x1b[5;20r\x1b[?69h\x1b[5;60s");
                assert_eq!(
                    (term.pane.active.scroll_top, term.pane.active.scroll_bottom),
                    (4, 19)
                );
                assert_eq!(
                    (term.pane.active.left_margin, term.pane.active.right_margin),
                    (4, 59)
                );
                if split {
                    term.process(first);
                    term.process(second);
                } else {
                    term.process(&[first, second].concat());
                    assert_eq!(term.take_pending_host_resize(), None);
                }
                assert_eq!(term.pane.viewport.cols, start_cols);
                assert_eq!(
                    (term.pane.active.scroll_top, term.pane.active.scroll_bottom),
                    (0, 23)
                );
                assert_eq!(
                    (term.pane.active.left_margin, term.pane.active.right_margin),
                    (0, start_cols - 1)
                );
                assert_eq!(term.pane.modes.deccolm_saved_cols, wide.then_some(80));
            }
        }
    }

    #[test]
    fn macro_column_change_reports_the_return_to_the_original_width() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.pane.protocol.feature_permissions.macros = config41::ProgramAllowlist::AllowAll;
        // Macro 1 ends with CSI 132 $ |.
        term.process(b"\x1bP1;1;1!z1B5B313332247C\x1b\\");
        term.process(b"\x1b[1*z\x1b[?2048h\x1b[80$|");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[48;24;132;384;1056t\x1b[48;24;80;384;640t"
        );
    }

    #[test]
    fn coalesced_columns_preserve_mode_reset_and_command_order() {
        let mut term = TestTerm::new(100, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[?40h\x1b[132$|\x1b[80$|\x1b[132$|\x1b[1;120H\x1b[6n\x1b[?3l");
        assert_eq!(term.take_pending_output(), b"\x1b[1;120R");
        assert_eq!(term.pane.viewport.cols, 80);
        assert_eq!(term.take_pending_host_resize(), Some((80, 24)));
    }

    #[test]
    fn deadline_flushes_only_the_consumed_column_requests() {
        check_column_yield(b"\x1b[132$|", 132, b"\x1b[80$|", 80);
    }

    #[test]
    fn column_reflow_checks_the_deadline_before_another_run() {
        check_column_yield(b"\x1b[132$|", 132, b"X\x1b[80$|", 80);
    }

    fn check_column_yield(
        prefix: &[u8],
        first_cols: u32,
        suffix: &[u8],
        final_cols: u32,
    ) {
        let mut term = TestTerm::new(100, 24, 100, 16, 8);
        term.allow_host_resize();
        let terminal = Mutex::new(term.inner);
        let mut terminal = terminal.lock();
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget::new(Instant::now(), 1024, false);
        budget.expire_after_checks(1);
        let data = [prefix, suffix].concat();
        let (consumed, effects) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            &data,
            Some(&mut budget),
        );
        assert_eq!(consumed, prefix.len());
        assert_eq!(effects.resize_request, Some((first_cols, 24)));
        assert!(effects.text_area_changed);
        let effects = processor.process_bytes(&mut terminal, &data[consumed..]);
        assert_eq!(effects.resize_request, Some((final_cols, 24)));
    }

    #[test]
    fn status_repeat_keeps_its_target_after_a_settings_change() {
        let mut term = TestTerm::new_80x24();
        let mut processor = TerminalProcessor::new();
        let bytes = b"M\x1b[2$~\x1b[1$}S\x1b[6b";
        let now = Instant::now();
        let mut budget = BatchBudget::new(now + std::time::Duration::from_secs(1), 2, false);
        let (consumed, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            bytes,
            Some(&mut budget),
        );
        assert_eq!(consumed, bytes.len());
        assert!(processor.has_pending_work());
        assert_eq!(term.pane.active.status_line.as_ref().unwrap().cursor.col, 3);

        let terminal = &mut term.inner;
        crate::metadata::set_default_status_display(
            &mut terminal.pane.active,
            &mut terminal.pane.stash,
            &mut terminal.pane.viewport,
            &terminal.pane.colors.palette,
            &mut terminal.pane.default_status_display,
            crate::StatusDisplayKind::Indicator,
            None,
            std::slice::from_mut(&mut terminal.view),
        );
        processor.process_bytes(terminal, b"");
        assert!(!processor.has_pending_work());
        assert_eq!(&term.visible_row(0).cells()[..3], ["M", " ", " "]);
    }

    #[test]
    fn batch_checks_the_deadline_after_eight_actions_and_resumes() {
        let terminal = Mutex::new(TestTerm::new_80x24().inner);
        let mut terminal = terminal.lock();
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget::new(Instant::now(), 1024, false);
        budget.expire_after_checks(1);

        let right = b"\x1b[C";
        let data = right.repeat(9);
        let (consumed, _) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            &data,
            Some(&mut budget),
        );
        assert_eq!(consumed, 8 * right.len());
        assert_eq!(terminal.pane.active.cursor.col, 8);

        budget.expire_after_checks(1);
        let (resumed, _) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            &data[consumed..],
            Some(&mut budget),
        );
        assert_eq!(consumed + resumed, data.len());
        assert_eq!(terminal.pane.active.cursor.col, 9);
    }

    #[test]
    fn in_band_resize_waits_for_pty_confirmation_after_a_round_trip_in_one_batch() {
        let terminal = Mutex::new(TestTerm::new_80x24().inner);
        let mut terminal = terminal.lock();
        let mut processor = TerminalProcessor::new();
        let start = Instant::now();
        let mut budget = BatchBudget::new(start + std::time::Duration::from_secs(1), 1024, false);

        let data = b"\x1b[1$~\x1b[?2048h\x1b[0$~";
        let (consumed, effects) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            data,
            Some(&mut budget),
        );
        assert_eq!(consumed, data.len());
        assert!(effects.text_area_changed);
        assert_eq!(effects.host_bytes, b"\x1b[48;23;80;368;640t");

        let (_, effects) = processor.process(
            TerminalAccess::Shared(&mut terminal),
            b"x",
            Some(&mut budget),
        );
        assert!(!effects.text_area_changed);
        assert!(effects.host_bytes.is_empty());

        terminal.queue_resize_report();
        let mut effects = TerminalEffects::default();
        drain_host_reports(&mut terminal.pane, &mut effects);
        assert_eq!(effects.host_bytes, b"\x1b[48;24;80;384;640t");
    }

    #[test]
    fn in_band_resize_reports_both_sizes_during_private_mode_restore() {
        for input in [
            b"\x1b[?47;2048;1047r".as_slice(),
            b"\x1b[?47r\x1b[?2048r\x1b[?1047r",
        ] {
            let mut term = setup_resize_mode_restore();

            term.process(input);

            assert!(!term.on_alt_screen());
            assert_eq!(term.pane.viewport.rows, 23);
            assert_eq!(
                term.take_pending_output(),
                b"\x1b[48;24;80;384;640t\x1b[48;23;80;368;640t"
            );
        }
    }

    #[test]
    fn in_band_resize_confirms_final_size_after_private_mode_restore() {
        for input in [
            b"\x1b[?47;2048;1047r".as_slice(),
            b"\x1b[?47r\x1b[?2048r\x1b[?1047r",
        ] {
            let terminal = Mutex::new(setup_resize_mode_restore().inner);
            let mut terminal = terminal.lock();
            let mut processor = TerminalProcessor::new();

            let (consumed, effects) =
                processor.process(TerminalAccess::Shared(&mut terminal), input, None);

            assert_eq!(consumed, input.len());
            assert!(effects.text_area_changed);
            assert_eq!(effects.host_bytes, b"\x1b[48;24;80;384;640t");
            assert!(!terminal.pane.active.is_alternate);
            assert_eq!(terminal.pane.viewport.rows, 23);

            terminal.queue_resize_report();
            let mut effects = TerminalEffects::default();
            drain_host_reports(&mut terminal.pane, &mut effects);
            assert_eq!(effects.host_bytes, b"\x1b[48;23;80;368;640t");
        }
    }

    fn setup_resize_mode_restore() -> TestTerm {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1$~\x1b[?1047s\x1b[?47;2048h\x1b[?47;2048s\x1b[?47;2048l");
        assert_eq!(term.take_pending_output(), b"\x1b[48;24;80;384;640t");
        term
    }

    #[test]
    fn macro_drains_incomplete_utf8_before_resuming_its_caller() {
        let mut direct = TestTerm::new_80x24();
        direct.process(b"\xe1\xa0A");
        assert_eq!(direct.cell_char(0, 2), 'A');

        let mut replay = TestTerm::new_80x24();
        replay.pane.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
        replay.process(b"\x1bP1;0;1!zE1A0\x1b\\");
        replay.process(b"\x1b[1*zA");
        assert_eq!(replay.row_text(0), direct.row_text(0));
    }

    #[test]
    fn live_macro_replay_yields_between_printable_slices() {
        use std::fmt::Write;

        let mut body = vec![b'A'; PARSE_SLICE - 1];
        body.extend_from_slice("\u{e9}".as_bytes());
        body.resize(PARSE_SLICE + 1024, b'B');
        let mut definition = String::from("\x1bP1;0;1!z");
        for byte in &body {
            write!(definition, "{byte:02X}").unwrap();
        }
        definition.push_str("\x1b\\");

        let mut direct = TestTerm::new(80, 65, 0, 16, 8);
        direct.process(&body);
        direct.process(b"Z");
        let mut replay = TestTerm::new(80, 65, 0, 16, 8);
        replay.pane.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
        replay.process(definition.as_bytes());

        let mut processor = TerminalProcessor::new();
        let input = b"\x1b[1*zZ";
        let start = Instant::now();
        let mut budget = BatchBudget::new(start + Duration::from_secs(1), 4096, false);
        let (offset, _) = processor.process(
            TerminalAccess::Exclusive(&mut replay.inner),
            input,
            Some(&mut budget),
        );
        assert_eq!(&input[offset..], b"Z");
        assert!(processor.has_pending_work());
        assert_eq!(processor.macro_inputs.last().unwrap().offset, PARSE_SLICE);

        let (consumed, _) = processor.process(
            TerminalAccess::Exclusive(&mut replay.inner),
            &input[offset..],
            Some(&mut budget),
        );
        assert_eq!(offset + consumed, input.len());
        assert!(!processor.has_pending_work());
        for row in 0..65 {
            assert_eq!(replay.row_text(row), direct.row_text(row), "row {row}");
        }
    }

    #[test]
    fn standalone_eof_flushes_a_trailing_legacy_byte_once() {
        let mut processor = TerminalProcessor::new();
        let mut term = TestTerm::new_80x24();
        let mut legacy = TestTerm::new_80x24();
        legacy.process(b"\xe9\n");
        assert_ne!(legacy.cell_char(0, 0), ' ');

        processor.process_bytes(&mut term.inner, b"\xe9");
        assert_eq!(term.cell_char(0, 0), ' ');
        processor.finish_input(&mut term.inner);
        processor.finish_input(&mut term.inner);

        assert_eq!(term.row_text(0), legacy.row_text(0));
    }

    #[test]
    fn malformed_osc_yields_at_deadline_and_resumes_at_next_command() {
        let mut processor = TerminalProcessor::new();
        let mut term = TestTerm::new_80x24();
        let malformed = b"\x1b]66;s=0;ignored\x07";
        let input = [malformed.as_slice(), b"\x1b]2;resumed\x07"].concat();
        let mut budget = BatchBudget::new(Instant::now(), 1024, false);
        budget.expire_after_checks(1);
        let (consumed, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            &input,
            Some(&mut budget),
        );
        assert_eq!(consumed, malformed.len());
        assert!(term.pane.metadata.current_title.is_none());
        processor.process_bytes(&mut term.inner, &input[consumed..]);
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("resumed"));
        assert_eq!(term.cell_char(0, 0), ' ');
    }

    #[test]
    fn a_batch_with_no_unread_bytes_can_still_have_parser_work() {
        let mut processor = TerminalProcessor::new();
        let mut term = TestTerm::new_80x24();
        let data = b"\xe1X";

        // Model a batch that yielded after consuming the last byte.
        let mut parser = processor.frames[0].parser.parse(data);
        assert!(matches!(
            parser.next(),
            Some(vtepp::Action::Print8Bit(0xe1))
        ));
        assert_eq!(parser.tell(), data.len());

        assert!(processor.has_pending_work());
        processor.process_bytes(&mut term.inner, &[]);
        assert_eq!(term.cell_char(0, 0), 'X');
        assert!(!processor.has_pending_work());

        // A partial UTF-8 sequence needs another read or EOF, not another
        // batch.
        processor.process_bytes(&mut term.inner, b"\xe1");
        assert!(!processor.has_pending_work());
    }

    #[test]
    fn canceled_non_kitty_apc_preserves_a_combining_accent() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?2027he\x1b_X\x1b[31m\u{0301}z".as_bytes());
        assert_eq!(term.visible_row(0).cells()[..2], ["e\u{0301}", "z"]);
    }

    #[test]
    fn canceled_non_kitty_apc_preserves_a_regional_indicator_pair() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?2027h\u{1F1FA}\x1b_X\x1b[31m\u{1F1F8}z".as_bytes());
        assert_eq!(
            term.visible_row(0).cells()[..3],
            ["\u{1F1FA}\u{1F1F8}", "", "z"]
        );
    }
}
