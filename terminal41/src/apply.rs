use config41::EmojiCompatibilityMode;
use vtepp::Action;

use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::dispatch;
use crate::graphics;
use crate::mode::PrivateMode;
use crate::osc::SplitOscRevisions;
use crate::osc::shell_integration;
use crate::osc::shell_integration::VscodeMetadataRevision;
use crate::parser::BorrowedParams;
use crate::parser::CsiPreparation;
use crate::parser::DecExtension;
use crate::parser::ModeAction;
use crate::parser::ParsedCsiAction;
use crate::parser::ScreenEdit;
use crate::parser::csi_preparation;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::snapshot_dirty;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;
#[cfg(test)]
use crate::test_support::TestTerm;

pub(crate) fn define_macro(
    terminal: &mut Terminal,
    params: vtepp::Params,
    payload: &[u8],
) {
    crate::dec::r#macro::define_macro(
        terminal.macro_feature_enabled(),
        &mut terminal.protocol.macros,
        params,
        payload,
        terminal.protocol.limits,
    );
}

pub(crate) fn define_udk(
    terminal: &mut Terminal,
    params: vtepp::Params,
    payload: &[u8],
) {
    if terminal.protocol.udk_feature_enabled() {
        terminal
            .protocol
            .udks
            .define(params, payload, terminal.protocol.limits.udk_storage_bytes);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmojiPolicy {
    Combine,
    Shell,
    Legacy,
}

pub(crate) fn emoji_policy(terminal: &Terminal) -> EmojiPolicy {
    match terminal.emoji_compatibility_mode {
        EmojiCompatibilityMode::Legacy => EmojiPolicy::Legacy,
        EmojiCompatibilityMode::On => EmojiPolicy::Shell,
        EmojiCompatibilityMode::Auto
            if terminal.metadata.shell_integration_phase == ShellIntegrationPhase::Command =>
        {
            EmojiPolicy::Shell
        }
        _ => EmojiPolicy::Combine,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollbackPreparation {
    Unchanged,
    Preserve,
    Resize,
    Archive,
    Graphics,
}

struct ActionPlan {
    csi: CsiPreparation,
    scrollback: ScrollbackPreparation,
    snapshot: SnapshotDirtyScope,
    search: SearchDirtyScope,
    check_geometry: bool,
    clear_history: bool,
    preserve_grapheme: bool,
    check_directory: bool,
}

fn private_modes_preserve_search(params: &crate::parser::BorrowedParams<'_>) -> bool {
    params.iter().all(|group| {
        group
            .first()
            .and_then(|&value| PrivateMode::try_from(value).ok())
            .is_none_or(|mode| {
                matches!(
                    mode,
                    PrivateMode::Dectcem
                        | PrivateMode::Att610Blink
                        | PrivateMode::SaveCursor
                        | PrivateMode::SynchronizedUpdate
                        | PrivateMode::Decawm
                        | PrivateMode::Decckm
                        | PrivateMode::Decom
                        | PrivateMode::Decnkm
                        | PrivateMode::Decarm
                        | PrivateMode::Decscnm
                        | PrivateMode::Decsclm
                        | PrivateMode::BracketedPaste
                        | PrivateMode::FocusReporting
                        | PrivateMode::X10Mouse
                        | PrivateMode::NormalMouse
                        | PrivateMode::ButtonEventMouse
                        | PrivateMode::AnyEventMouse
                        | PrivateMode::Utf8Mouse
                        | PrivateMode::SgrMouse
                        | PrivateMode::UrxvtMouse
                        | PrivateMode::SgrPixelsMouse
                )
            })
    })
}

fn action_plan(
    action: &dispatch::TerminalAction<'_>,
    screen: &crate::Screen,
    viewport: &crate::Viewport,
) -> ActionPlan {
    use SnapshotDirtyScope::All;
    use SnapshotDirtyScope::CursorRows;
    use dispatch::BasicAction;
    use dispatch::OscAction;
    use dispatch::TerminalAction;
    let mut plan = ActionPlan {
        csi: CsiPreparation::None,
        scrollback: ScrollbackPreparation::Preserve,
        snapshot: All,
        search: SearchDirtyScope::Snapshot,
        check_geometry: false,
        clear_history: false,
        preserve_grapheme: false,
        check_directory: false,
    };
    let status = screen::status_line_selected(screen);
    let whole_view = screen.scroll_top == 0
        && screen.scroll_bottom == viewport.rows - 1
        && screen.left_margin == 0
        && screen.right_margin == viewport.cols - 1
        && !screen::page_memory_active(screen);
    let search_rows = if whole_view {
        SearchDirtyScope::CursorRows
    } else {
        SearchDirtyScope::Snapshot
    };
    match action {
        TerminalAction::Ignore => {
            plan.snapshot = SnapshotDirtyScope::None;
            plan.search = SearchDirtyScope::None;
        }
        TerminalAction::Basic(action) => {
            plan.preserve_grapheme = true;
            plan.search = search_rows;
            plan.snapshot = CursorRows;
            let advance = match action {
                BasicAction::PrintAscii(run) => run.len(),
                BasicAction::PrintText(run) => run.len(),
                BasicAction::Print(text) => text.len(),
                BasicAction::Print8Bit(_) => 1,
                BasicAction::Execute(b'\n' | b'\x0b' | b'\x0c') => {
                    if !status && screen.cursor.row == screen.scroll_bottom {
                        plan.snapshot = All;
                    }
                    return plan;
                }
                BasicAction::Execute(_) => {
                    plan.search = SearchDirtyScope::None;
                    return plan;
                }
            };
            if !status {
                let view = screen::screen_viewport(screen, viewport);
                let cols = screen::main_print_cols(screen, &view);
                // Byte length bounds the cursor advance even for split UTF-8.
                if (screen.cursor.col as usize).saturating_add(advance) > cols as usize {
                    plan.snapshot = All;
                }
            }
        }
        TerminalAction::Vt52(action) => {
            plan.snapshot = match action {
                dispatch::Vt52Action::AwaitCursorColumn => SnapshotDirtyScope::None,
                dispatch::Vt52Action::CursorPosition {
                    trailing_ascii: [], ..
                } => CursorRows,
                _ => All,
            };
        }
        TerminalAction::Csi(action) => {
            plan.check_geometry = true;
            plan.csi = csi_preparation(action);
            if plan.csi == CsiPreparation::Resize {
                plan.scrollback = ScrollbackPreparation::Resize;
            }
            match action {
                ParsedCsiAction::Screen(ScreenEdit::SetGraphicsRendition { .. }) => {
                    plan.preserve_grapheme = true;
                    plan.snapshot = SnapshotDirtyScope::None;
                    plan.search = SearchDirtyScope::None;
                }
                ParsedCsiAction::Unsupported
                | ParsedCsiAction::Query(_)
                | ParsedCsiAction::Extension(DecExtension::ColorStack(
                    crate::dynamic_color::StackAction::Report,
                )) => {
                    plan.snapshot = SnapshotDirtyScope::None;
                    plan.search = SearchDirtyScope::None;
                }
                action if status && crate::parser::status::targets_status(action) => {
                    plan.snapshot = CursorRows;
                    plan.search = SearchDirtyScope::None;
                }
                ParsedCsiAction::Screen(ScreenEdit::EraseInDisplay { mode: 3 }) => {
                    plan.clear_history =
                        !screen.is_alternate() && !screen::page_memory_active(screen);
                }
                ParsedCsiAction::Screen(ScreenEdit::RepeatLastChar { .. }) => {
                    plan.search = search_rows
                }
                ParsedCsiAction::Screen(
                    ScreenEdit::EraseInLine { .. }
                    | ScreenEdit::SelectiveEraseLine { .. }
                    | ScreenEdit::EraseChars { .. }
                    | ScreenEdit::DeleteChars { .. }
                    | ScreenEdit::InsertChars { .. },
                ) => {
                    plan.search = SearchDirtyScope::CursorRows;
                }
                ParsedCsiAction::Cursor(
                    crate::parser::CursorAction::MoveCursor(_)
                    | crate::parser::CursorAction::SaveCursor
                    | crate::parser::CursorAction::RestoreCursor
                    | crate::parser::CursorAction::TabClear { .. }
                    | crate::parser::CursorAction::SetCursorStyle { .. },
                ) => {
                    plan.search = SearchDirtyScope::None;
                }
                ParsedCsiAction::Mode(
                    crate::parser::ModeAction::SetPrivateModes { modes, .. }
                    | crate::parser::ModeAction::SavePrivateModes { modes }
                    | crate::parser::ModeAction::RestorePrivateModes { modes },
                ) if private_modes_preserve_search(modes) => {
                    plan.search = SearchDirtyScope::None;
                }
                _ => {}
            }
        }
        TerminalAction::Esc(dispatch::EscAction::Parsed(action)) => {
            plan.check_geometry = true;
            match action {
                crate::parser::ParsedEscAction::Index
                | crate::parser::ParsedEscAction::NextLine => {
                    plan.search = search_rows;
                }
                crate::parser::ParsedEscAction::SaveCursor
                | crate::parser::ParsedEscAction::RestoreCursor
                | crate::parser::ParsedEscAction::SetTabStop
                | crate::parser::ParsedEscAction::EnableApplicationKeypad
                | crate::parser::ParsedEscAction::DisableApplicationKeypad
                | crate::parser::ParsedEscAction::DesignateCharset { .. }
                | crate::parser::ParsedEscAction::UseSevenBitC1Controls
                | crate::parser::ParsedEscAction::UseEightBitC1Controls
                | crate::parser::ParsedEscAction::SingleShiftG2
                | crate::parser::ParsedEscAction::SingleShiftG3
                | crate::parser::ParsedEscAction::LockingShiftG2ToGl
                | crate::parser::ParsedEscAction::LockingShiftG3ToGl
                | crate::parser::ParsedEscAction::LockingShiftG1ToGr
                | crate::parser::ParsedEscAction::LockingShiftG2ToGr
                | crate::parser::ParsedEscAction::LockingShiftG3ToGr => {
                    plan.search = SearchDirtyScope::None;
                }
                _ => {}
            }
        }
        TerminalAction::Osc(action) => {
            plan.check_directory = true;
            match action {
                OscAction::ItermGraphics(_) => plan.scrollback = ScrollbackPreparation::Graphics,
                OscAction::TextSizing(_) => plan.preserve_grapheme = true,
                OscAction::Standard(data, _) => {
                    // A bookmark can create the row it marks.
                    let bookmark = data
                        .strip_suffix(b";SetMark")
                        .and_then(crate::osc::osc_number)
                        == Some(1337);
                    if !bookmark {
                        plan.scrollback = ScrollbackPreparation::Unchanged;
                    }
                }
                OscAction::Shell(_) => {}
            }
        }
        TerminalAction::Apc(dispatch::ApcAction::Glyph(_)) => {}
        TerminalAction::Apc(_) => plan.scrollback = ScrollbackPreparation::Graphics,
    }
    plan
}

impl Terminal {
    /// Echo accepted keyboard text in ANSI half duplex mode. Never interpret
    /// a key sequence as application output or allow it to issue requests.
    pub fn echo_keyboard_input(
        &mut self,
        bytes: &[u8],
    ) -> bool {
        if !self.modes.local_echo
            || bytes.is_empty()
            || self.vt52_cursor_addr != crate::Vt52CursorAddr::Idle
        {
            return false;
        }
        let mut access = TerminalAccess::Exclusive(self);
        let mut effects = TerminalEffects::default();
        match bytes {
            b"\r" | b"\n" | b"\r\n" | b"\x08" | b"\t" => {
                for &byte in bytes {
                    let _ = apply(&mut access, Action::Execute(byte), &mut effects, None);
                }
            }
            _ => {
                let Ok(text) = std::str::from_utf8(bytes) else {
                    return false;
                };
                if text.chars().any(char::is_control) {
                    return false;
                }
                let _ = apply(&mut access, Action::PrintText(text), &mut effects, None);
            }
        }
        self.settle_scrollback();
        true
    }
}

/// Apply a single parsed VTE action to the terminal state.
///
/// Hook/Put/Unhook (DCS accumulation) are handled by the terminal thread
/// directly and should not be passed here.
#[must_use]
pub(crate) fn apply(
    access: &mut TerminalAccess<'_, '_>,
    action: Action<'_>,
    effects: &mut TerminalEffects,
    split: Option<&SplitOscRevisions>,
) -> dispatch::PendingApplication {
    // UTF-8 encoded C1 scalars are neither printable nor raw C1 commands.
    // Filter both contiguous text and scalars split across reads.
    let is_c1 = |ch: char| ('\u{80}'..='\u{9f}').contains(&ch);
    match action {
        Action::PrintText(text) if text.contains(is_c1) => {
            for part in text.split(is_c1).filter(|part| !part.is_empty()) {
                let _ = apply_action(access, Action::PrintText(part), effects, None);
            }
            dispatch::PendingApplication::None
        }
        Action::Print(ref text) if text.contains(is_c1) => dispatch::PendingApplication::None,
        Action::CancelApc { identifier } if identifier != Some(b'G') => {
            dispatch::PendingApplication::None
        }
        _ => apply_action(access, action, effects, split),
    }
}

fn apply_action(
    access: &mut TerminalAccess<'_, '_>,
    mut action: Action<'_>,
    effects: &mut TerminalEffects,
    split: Option<&SplitOscRevisions>,
) -> dispatch::PendingApplication {
    let terminal = access.terminal();
    let trusted_prompt_before = terminal.trusted_shell_prompt();
    let action = dispatch::classify_action(
        &terminal.modes,
        &terminal.protocol.drcs,
        &mut terminal.vt52_cursor_addr,
        &mut action,
    );
    match &action {
        // Placement can release the lock and then capture the reading position.
        dispatch::TerminalAction::Osc(dispatch::OscAction::ItermGraphics(_)) => {
            terminal.settle_scrollback();
        }
        dispatch::TerminalAction::Apc(_) => {}
        _ => trace!("Classified action: {:?}", action),
    }

    use dispatch::TerminalAction::Csi;
    let (modes, restore) = match action {
        Csi(ParsedCsiAction::Mode(ModeAction::SetPrivateModes {
            enable: true,
            modes,
        })) => (modes, false),
        Csi(ParsedCsiAction::Mode(ModeAction::RestorePrivateModes { modes }))
            if terminal
                .saved_private_modes
                .get(&PrivateMode::SynchronizedUpdate)
                == Some(&true) =>
        {
            (modes, true)
        }
        _ => return apply_classified(access, action, effects, trusted_prompt_before, split),
    };
    let private_modes_action = |modes| {
        Csi(if restore {
            ParsedCsiAction::Mode(ModeAction::RestorePrivateModes { modes })
        } else {
            ParsedCsiAction::Mode(ModeAction::SetPrivateModes {
                enable: true,
                modes,
            })
        })
    };
    let mut remaining = modes;
    while let Some(index) = synchronized_update_index(remaining) {
        let (before, rest) = remaining.split_at(index);
        if !before.is_empty() {
            apply_classified(
                access,
                private_modes_action(before),
                effects,
                trusted_prompt_before,
                None,
            );
        }
        // The captured scene includes earlier modes in this CSI, after their
        // screen changes and snapshot invalidation have settled.
        crate::processing::prepare_synchronized_update(access.terminal());
        let (begin, after) = rest.split_at(1);
        apply_classified(
            access,
            private_modes_action(begin),
            effects,
            trusted_prompt_before,
            None,
        );
        if after.is_empty() {
            return dispatch::PendingApplication::None;
        }
        remaining = after;
    }
    apply_classified(
        access,
        private_modes_action(remaining),
        effects,
        trusted_prompt_before,
        None,
    )
}

fn synchronized_update_index(modes: BorrowedParams<'_>) -> Option<usize> {
    modes
        .iter()
        .position(|group| group.first() == Some(&(PrivateMode::SynchronizedUpdate as u16)))
}

pub(crate) fn apply_columns(
    access: &mut TerminalAccess<'_, '_>,
    cols: u16,
    effects: &mut TerminalEffects,
) -> bool {
    let terminal = access.terminal();
    let old_cols = terminal.viewport.cols;
    let trusted_prompt = terminal.trusted_shell_prompt();
    let action = ParsedCsiAction::Resize(crate::parser::ResizeAction::Columns(cols));
    apply_classified(
        access,
        dispatch::TerminalAction::Csi(action),
        effects,
        trusted_prompt,
        None,
    );
    let changed = access.terminal().viewport.cols != old_cols;
    effects.text_area_changed |= changed;
    changed
}

struct ActionBaseline {
    grid: Option<(u32, u32, bool)>,
    dirty: snapshot_dirty::SnapshotDirtyBaseline,
    dirty_scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
    input_context: snapshot_dirty::InputContextState,
    trusted_prompt_before: bool,
    directory: Option<(Option<std::path::PathBuf>, bool)>,
    reading_position: Option<snapshot_dirty::ReadingAnchor>,
    was_on_alt_screen: bool,
    old_cols: u32,
    had_selection_before_archive: bool,
}

fn begin_action(
    terminal: &mut Terminal,
    plan: &ActionPlan,
    trusted_prompt_before: bool,
) -> ActionBaseline {
    let grid = plan.check_geometry.then(|| terminal.grid_shape());
    let mut dirty = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let dirty_scope = plan.snapshot;
    let search_scope = plan.search;
    if dirty_scope == SnapshotDirtyScope::CursorRows {
        snapshot_dirty::capture_cursor_row(terminal, &mut dirty);
    }
    let input_context = snapshot_dirty::input_context_state(terminal);
    let directory = plan.check_directory.then(|| {
        (
            terminal.metadata.current_directory.clone(),
            terminal.metadata.current_directory_is_local_uri,
        )
    });
    let was_on_alt_screen = terminal.active.is_alternate;
    let old_cols = terminal.viewport.cols;
    let had_selection_before_archive =
        plan.scrollback == ScrollbackPreparation::Archive && terminal.selection.is_some();
    // Resize and image placement preserve the reading position themselves.
    let reading_position = if !was_on_alt_screen
        && terminal.viewport_offset() != 0
        && dirty_scope != SnapshotDirtyScope::None
        && matches!(
            plan.scrollback,
            ScrollbackPreparation::Preserve | ScrollbackPreparation::Archive
        ) {
        snapshot_dirty::ReadingAnchor::capture(terminal)
    } else {
        None
    };
    ActionBaseline {
        grid,
        dirty,
        dirty_scope,
        search_scope,
        input_context,
        trusted_prompt_before,
        directory,
        reading_position,
        was_on_alt_screen,
        old_cols,
        had_selection_before_archive,
    }
}

fn apply_classified(
    access: &mut TerminalAccess<'_, '_>,
    action: dispatch::TerminalAction<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    split: Option<&SplitOscRevisions>,
) -> dispatch::PendingApplication {
    let terminal = access.terminal();
    if let dispatch::TerminalAction::Osc(dispatch::OscAction::Shell(action)) = action {
        let split_shell = split.and_then(|split| split.shell.as_deref());
        match action {
            shell_integration::ShellAction::Ready(marker) => {
                if split_shell.is_some_and(|revision| !revision.accepts_marker(terminal, &marker)) {
                    return dispatch::PendingApplication::None;
                }
                apply_shell_action(terminal, marker, effects, trusted_prompt_before);
            }
            shell_integration::ShellAction::Decode(metadata) => {
                let captured;
                let revision = if let Some(revision) = split_shell {
                    revision
                } else {
                    captured = VscodeMetadataRevision::capture(terminal);
                    &captured
                };
                if !metadata.is_current(terminal, revision) {
                    return dispatch::PendingApplication::None;
                }
                let marker = access.without_lock(|| metadata.decode());
                apply_decoded_shell_action(access.terminal(), revision, marker, effects);
            }
        }
        return dispatch::PendingApplication::None;
    }
    let plan = action_plan(&action, &terminal.active, &terminal.viewport);
    if matches!(
        plan.scrollback,
        ScrollbackPreparation::Resize | ScrollbackPreparation::Archive
    ) {
        terminal.settle_scrollback();
    }
    let mut baseline = begin_action(terminal, &plan, trusted_prompt_before);
    if plan.clear_history {
        rebase_selection_before_clearing_blocks(terminal);
        screen::clear_command_history_blocks(&mut terminal.active, &terminal.viewport);
        terminal.watch_selected_rows();
        terminal.snapshot.mark_all();
        baseline.reading_position = None;
    }
    if !plan.preserve_grapheme {
        terminal.active.grapheme_continuation = false;
    }
    let pending = match action {
        dispatch::TerminalAction::Ignore => dispatch::PendingApplication::None,
        dispatch::TerminalAction::Basic(action) => {
            let preserve_top_origin_scrollback = !terminal.active.is_alternate;
            let legacy_emoji_compatibility = emoji_policy(terminal);
            dispatch::apply_basic_action(
                action,
                &mut terminal.active,
                &terminal.viewport,
                terminal.modes.insert_mode,
                terminal.modes.newline_mode,
                &mut effects.bell,
                preserve_top_origin_scrollback,
                legacy_emoji_compatibility,
                terminal.modes.grapheme_mode,
                terminal.ambiguous_width,
            );
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Vt52(action) => {
            let preserve_top_origin_scrollback = !terminal.active.is_alternate;
            dispatch::apply_vt52_action(
                action,
                &mut terminal.active,
                &terminal.viewport,
                terminal.modes.insert_mode,
                preserve_top_origin_scrollback,
            );
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Csi(action) => {
            let assigning_color = matches!(
                action,
                ParsedCsiAction::Extension(DecExtension::AssignDecColor { .. })
            );
            let text_before = terminal.colors.dec_color.text;
            let frame_before = terminal.colors.dec_color.window_frame;
            let pending = crate::parser::csi_apply(
                crate::control::ControlState::new(terminal),
                action,
                plan.csi,
                effects,
            );
            if assigning_color {
                baseline.search_scope = SearchDirtyScope::None;
                if terminal.colors.dec_color.text == text_before
                    && terminal.colors.dec_color.window_frame == frame_before
                {
                    baseline.dirty_scope = SnapshotDirtyScope::None;
                }
            }
            pending
        }
        dispatch::TerminalAction::Esc(action) => {
            let dispatch::EscAction::Parsed(action) = action;
            crate::control::apply_esc(terminal, action, effects)
        }
        dispatch::TerminalAction::Osc(dispatch::OscAction::ItermGraphics(data)) => {
            graphics::handle_iterm_graphics(data.payload(), access, effects);
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Osc(action) => {
            dispatch::apply_osc_action(action, access, effects, split);
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Apc(dispatch::ApcAction::Glyph(data)) => {
            let before = terminal.protocol.drcs.render_generation();
            crate::glyph::handle(&data[5..], terminal, &mut effects.host_bytes);
            if terminal.protocol.drcs.render_generation() == before {
                baseline.dirty_scope = SnapshotDirtyScope::None;
            }
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Apc(dispatch::ApcAction::KittyGraphics(data)) => {
            graphics::handle_kitty_graphics(data, access, effects);
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Apc(dispatch::ApcAction::Cancel) => {
            terminal.images.cancel_kitty_upload();
            dispatch::PendingApplication::None
        }
    };
    finish_action(access.terminal(), baseline, effects);
    pending
}

fn apply_decoded_shell_action(
    terminal: &mut Terminal,
    revision: &shell_integration::VscodeMetadataRevision,
    marker: shell_integration::ShellMarker<'static>,
    effects: &mut TerminalEffects,
) {
    if revision.accepts_marker(terminal, &marker) {
        let trusted_prompt_before = terminal.trusted_shell_prompt();
        apply_shell_action(terminal, marker, effects, trusted_prompt_before);
    }
}

fn apply_shell_action(
    terminal: &mut Terminal,
    marker: shell_integration::ShellMarker<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) {
    use shell_integration::ShellIntegrationAction;
    use shell_integration::ShellMarker;

    use crate::prompt::trust::MarkerObservation;

    let transition = shell_integration::advance(terminal, &marker);
    let archive = matches!(
        marker,
        ShellMarker::Lifecycle {
            action: ShellIntegrationAction::PromptStart,
            ..
        }
    ) && matches!(transition.observation, MarkerObservation::Apply);
    if archive {
        terminal.settle_scrollback();
    }
    let mut plan = ActionPlan {
        csi: CsiPreparation::None,
        scrollback: match marker {
            _ if archive => ScrollbackPreparation::Archive,
            ShellMarker::Lifecycle { .. } => ScrollbackPreparation::Preserve,
            _ => ScrollbackPreparation::Unchanged,
        },
        snapshot: SnapshotDirtyScope::All,
        search: SearchDirtyScope::Snapshot,
        check_geometry: false,
        clear_history: false,
        preserve_grapheme: false,
        check_directory: matches!(marker, ShellMarker::SetDirectory(_)),
    };
    if matches!(transition.observation, MarkerObservation::Ignore) {
        if transition.right_prompt.is_none() {
            return;
        }
        plan.snapshot = SnapshotDirtyScope::None;
        plan.search = SearchDirtyScope::None;
    }
    let mut baseline = begin_action(terminal, &plan, trusted_prompt_before);
    if !matches!(
        transition.observation,
        MarkerObservation::Ignore | MarkerObservation::ArchivedFinish { .. }
    ) {
        terminal.active.grapheme_continuation = false;
    }
    let hint = shell_integration::apply_transition(terminal, marker, transition, effects);
    baseline.dirty_scope = hint.snapshot;
    baseline.search_scope = hint.search;
    finish_action(terminal, baseline, effects);
}

fn finish_action(
    terminal: &mut Terminal,
    baseline: ActionBaseline,
    effects: &mut TerminalEffects,
) {
    // This action may release the lock before the batch ends.
    if baseline
        .grid
        .is_some_and(|before| terminal.grid_shape() != before)
    {
        terminal.on_geometry_changed(terminal.viewport.cols != baseline.old_cols);
    }
    if let Some(reading) = baseline.reading_position {
        reading.restore(terminal);
    }
    if std::mem::take(&mut terminal.active.switched_or_reset) {
        terminal.images.screen_epoch = terminal.images.screen_epoch.wrapping_add(1);
    }
    if terminal.active.is_alternate != baseline.was_on_alt_screen {
        crate::osc::pointer::select(&mut terminal.modes, terminal.active.is_alternate);
        terminal.clear_selection();
        terminal.shell_prompt_trust.reset_prompt_for_screen_switch();
        terminal.metadata.shell_revision += 1;
        terminal.metadata.right_prompt = Default::default();
    }
    if baseline.had_selection_before_archive {
        if terminal.selection.is_none() {
            terminal.selection_removed();
        } else {
            terminal.watch_selected_rows();
        }
    }
    snapshot_dirty::reconcile_after_action(
        terminal,
        baseline.dirty,
        baseline.dirty_scope,
        baseline.search_scope,
    );
    terminal
        .kitty_keyboard
        .set_alternate_screen(terminal.active.is_alternate);
    if snapshot_dirty::input_context_state(terminal) != baseline.input_context
        || terminal.trusted_shell_prompt() != baseline.trusted_prompt_before
        || baseline.directory.is_some_and(|(path, local_uri)| {
            path != terminal.metadata.current_directory
                || local_uri != terminal.metadata.current_directory_is_local_uri
        })
    {
        effects.input_context_changed = true;
    }
}

#[cfg(test)]
#[test]
fn stale_vscode_command_line_cannot_overwrite_a_new_prompt_or_command() {
    use shell_integration::ShellAction;
    use shell_integration::ShellMarker;

    let packet = format!("633;E;{}", "\\x61".repeat(1200));
    for (update, expected) in [
        (b"\x1b]633;A\x07\x1b]633;B\x07".as_slice(), None),
        (b"\x1bc\x1b]633;A\x07\x1b]633;B\x07".as_slice(), None),
        (
            b"\x1b]633;E;new command\x07".as_slice(),
            Some("new command"),
        ),
    ] {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]633;A\x07\x1b]633;B\x07");
        let Some(ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected command-line metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner);
        term.process(update);
        let decoded = metadata.decode();
        assert!(matches!(decoded, ShellMarker::SetCommandLine(_)));
        apply_decoded_shell_action(&mut term.inner, &revision, decoded, &mut term.effects);

        let prompt = term.metadata.current_prompt_row.unwrap();
        assert_eq!(
            term.metadata
                .command_metas
                .get(&prompt)
                .unwrap()
                .untrusted_command_line
                .as_deref(),
            expected
        );
    }
}

#[cfg(test)]
#[test]
fn stale_vscode_directory_cannot_overwrite_a_directory_after_reset_or_update() {
    use shell_integration::ShellAction;
    use shell_integration::ShellMarker;

    let root = if cfg!(windows) { "C:/tmp/" } else { "/tmp/" };
    let packet = format!("633;P;Cwd={root}{}", "\\x61".repeat(1200));
    let new_directory = format!(
        "\x1b]7;file://localhost/{}new\x07",
        root.trim_start_matches('/')
    );
    let initial = format!("\x1b]633;P;Cwd={root}initial\x07");
    for update in [
        b"\x1bc".as_slice(),
        b"\x1b]633;A\x07",
        new_directory.as_bytes(),
    ] {
        let mut term = TestTerm::new_80x24();
        term.process(initial.as_bytes());
        let Some(ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected directory metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner);
        term.process(update);
        let expected = term.metadata.current_directory.clone().unwrap();
        let local_uri = term.metadata.current_directory_is_local_uri;
        let decoded = metadata.decode();
        assert!(matches!(decoded, ShellMarker::SetDirectory(_)));
        apply_decoded_shell_action(&mut term.inner, &revision, decoded, &mut term.effects);

        assert_eq!(term.metadata.current_directory, Some(expected));
        assert_eq!(term.metadata.current_directory_is_local_uri, local_uri);
    }
}

#[test]
fn off_lock_vscode_directory_checks_the_metadata_instance_and_path() {
    let root = if cfg!(windows) { "C:/" } else { "/" };
    let new_directory = std::path::PathBuf::from(format!("{root}new"));
    let packet = format!("633;P;Cwd={root}{}", "\\x61".repeat(1200));
    for replace in [false, true] {
        let mut term = TestTerm::new_80x24();
        if replace {
            term.metadata.current_directory = Some(new_directory.clone());
        }
        let Some(shell_integration::ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected directory metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner);
        assert!(metadata.is_current(&term.inner, &revision));
        let decoded = metadata.decode();
        assert!(matches!(
            decoded,
            shell_integration::ShellMarker::SetDirectory(_)
        ));

        if replace {
            term.metadata = Default::default();
        }
        term.metadata.current_directory = Some(new_directory.clone());
        apply_decoded_shell_action(&mut term.inner, &revision, decoded, &mut term.effects);
        assert_eq!(
            term.metadata.current_directory.as_ref(),
            Some(&new_directory)
        );
    }
}

#[test]
fn off_lock_vscode_command_checks_the_metadata_instance_and_prompt_entry() {
    let packet = format!("633;E;{}", "\\x61".repeat(1200));
    for replace in [false, true] {
        let mut term = TestTerm::new_80x24();
        term.metadata.current_prompt_row = Some(0);
        let mut command = crate::CommandMeta::new();
        command.untrusted_command_line = Some(
            if replace {
                "new command"
            } else {
                "previous command"
            }
            .into(),
        );
        term.metadata.command_metas.insert(0, command.clone());
        let Some(shell_integration::ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected command-line metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner);
        assert!(metadata.is_current(&term.inner, &revision));
        let decoded = metadata.decode();
        assert!(matches!(
            decoded,
            shell_integration::ShellMarker::SetCommandLine(_)
        ));

        if replace {
            term.metadata = Default::default();
            term.metadata.current_prompt_row = Some(0);
        }
        command.untrusted_command_line = Some("new command".into());
        term.metadata.command_metas.insert(0, command);
        apply_decoded_shell_action(&mut term.inner, &revision, decoded, &mut term.effects);
        assert_eq!(
            term.metadata.command_metas[&0]
                .untrusted_command_line
                .as_deref(),
            Some("new command")
        );
    }
}

#[cfg(test)]
#[test]
fn iterm_graphics_settle_scrollback_before_the_batch_ends() {
    let mut term = TestTerm::new(10, 2, 0, 16, 8);
    term.process(b"\x1b]133;A\x07");
    let prompt = term.metadata.current_prompt_row.unwrap();
    let mut access = TerminalAccess::Exclusive(&mut term.inner);
    let mut effects = TerminalEffects::default();
    for _ in 0..2 {
        let _ = apply(&mut access, Action::Execute(b'\n'), &mut effects, None);
    }
    assert!(access.terminal().active.grid.total_popped as u64 > prompt);
    assert!(
        access
            .terminal()
            .metadata
            .command_metas
            .get(&prompt)
            .is_some()
    );

    let action = Action::OscDispatch(b"1337;File=:YQ==".to_vec(), vtepp::OscTerminator::Bell);
    let _ = apply(&mut access, action, &mut effects, None);
    assert!(
        access
            .terminal()
            .metadata
            .command_metas
            .get(&prompt)
            .is_none()
    );
    assert_eq!(effects.iterm_downloads[0].bytes, b"a");
}

#[cfg(test)]
#[test]
fn transfer_and_clipboard_actions_preserve_user_scrolling_with_an_image() {
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.process(&b"line\r\n".repeat(12));
    term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=9,C=1,q=2;/wAA/w==\x1b\\");
    assert!(term.active.images.has_placements());
    term.protocol.feature_permissions.clipboard.write = config41::PermissionPolicy::Allow;
    term.process(b"\x1b]5522;type=write\x07");

    for data in [
        b"5113;id=test;ac=send;q=2".as_slice(),
        b"5522;type=wdata:mime=dGV4dC9wbGFpbg==;YWJj",
        b"52;c;YWJj",
    ] {
        term.set_viewport_offset(2);
        let action = dispatch::OscAction::Standard(data, vtepp::OscTerminator::Bell);
        let action = dispatch::TerminalAction::Osc(action);
        let plan = action_plan(&action, &term.active, &term.viewport);
        let trusted = term.trusted_shell_prompt();
        let baseline = begin_action(&mut term, &plan, trusted);
        let dispatch::TerminalAction::Osc(osc) = action else {
            unreachable!()
        };
        let mut access = TerminalAccess::Exclusive(&mut term.inner);
        dispatch::apply_osc_action(osc, &mut access, &mut term.effects, None);

        // Model a scroll between capturing the baseline and reconciling the
        // action.
        term.set_viewport_offset(5);
        finish_action(&mut term.inner, baseline, &mut term.effects);
        assert_eq!(
            term.viewport_offset(),
            5,
            "{}",
            String::from_utf8_lossy(data)
        );
    }
}

#[cfg(test)]
#[test]
fn grapheme_continuation_survives_sgr_until_cursor_movement() {
    use crate::ColorSource;

    for (motion, expected) in [("", "e\u{0301}"), ("\x1b[2G", "e")] {
        let mut term = TestTerm::new_80x24();
        term.process(format!("\x1b[?2027he\x1b[31m{motion}\u{0301}X").as_bytes());

        let row = term.visible_row(0);
        assert_eq!(&row.cells()[..2], &[expected, "X"]);
        assert_eq!(row.meta[0].fg_index(), ColorSource::Default);
        assert_eq!(row.meta[1].fg_index(), ColorSource::Indexed(1));
    }
}

#[cfg(test)]
#[test]
fn status_line_grapheme_continuation_survives_sgr() {
    let mut term = TestTerm::new_80x24();
    term.process("\x1b[?2027h\x1b[2$~\x1b[1$}e\x1b[31m\u{0301}X".as_bytes());

    let status = term.active.status_line.as_ref().unwrap();
    assert_eq!(&status.row.cells()[..2], &["e\u{0301}", "X"]);
}

#[cfg(test)]
#[test]
fn working_directory_locality_changes_notify_input_context() {
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("local"));
    term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07");
    #[cfg(not(windows))]
    let (uri, cwd) = (
        b"\x1b]7;file://localhost/tmp/completion\x07".as_slice(),
        b"\x1b]633;P;Cwd=/tmp/completion\x07".as_slice(),
    );
    #[cfg(windows)]
    let (uri, cwd) = (
        b"\x1b]7;file://localhost/C:/completion\x07".as_slice(),
        b"\x1b]633;P;Cwd=C:/completion\x07".as_slice(),
    );

    term.process(uri);
    let local_path = term.local_reported_directory().unwrap().to_owned();
    term.effects.input_context_changed = false;
    term.process(cwd);
    assert_eq!(
        term.metadata.current_directory.as_deref(),
        Some(local_path.as_path())
    );
    assert_eq!(term.local_reported_directory(), None);
    assert!(term.effects.input_context_changed);

    term.effects.input_context_changed = false;
    term.process(cwd);
    assert!(!term.effects.input_context_changed);
    term.process(uri);
    assert!(term.effects.input_context_changed);
    assert_eq!(term.local_reported_directory(), Some(local_path.as_path()));
}

pub(crate) fn apply_repeat_slice(
    terminal: &mut Terminal,
    status_line: bool,
    count: u16,
    effects: &mut TerminalEffects,
) {
    use crate::parser::ParsedCsiAction;
    use crate::parser::ScreenEdit;
    let classified =
        dispatch::TerminalAction::Csi(ParsedCsiAction::Screen(ScreenEdit::RepeatLastChar {
            count,
        }));
    let plan = action_plan(&classified, &terminal.active, &terminal.viewport);
    let mut baseline = begin_action(terminal, &plan, terminal.trusted_shell_prompt());
    // A host settings change between slices can change which display is
    // selected. Keep repeating on the target captured by the original CSI.
    if status_line != screen::status_line_selected(&terminal.active) {
        baseline.dirty_scope = SnapshotDirtyScope::All;
        baseline.search_scope = SearchDirtyScope::Snapshot;
    }
    crate::parser::apply_repeat(
        crate::control::ControlState::new(terminal),
        status_line,
        count,
    );
    finish_action(terminal, baseline, effects);
}

fn rebase_selection_before_clearing_blocks(terminal: &mut Terminal) {
    let Some(selection) = terminal.selection.as_mut() else {
        return;
    };
    let completed_rows = screen::completed_block_rendered_rows_len(&terminal.active);
    let first_active_row = screen::active_block_document_base(&terminal.active);
    let grid_len = terminal.active.grid.rows.len();
    let first_visible =
        screen::screen_viewport(&terminal.active, &terminal.viewport).top_index(grid_len) as u64;
    if selection.ordered().0.row.min(selection.origin.row) < first_active_row + first_visible {
        terminal.clear_selection();
        return;
    }
    for point in [
        &mut selection.anchor,
        &mut selection.head,
        &mut selection.origin,
    ] {
        point.row -= completed_rows;
    }
    terminal
        .selected_text_baseline
        .rebase_rows(first_active_row, completed_rows);
    if let Some(cells) = &mut terminal.search_selection_cells {
        cells.rebase_rows(first_active_row, completed_rows);
    }
}
