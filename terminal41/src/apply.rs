use config41::EmojiCompatibilityMode;
use vtepp::Action;

use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::dec::color::restore_color_table;
use crate::dispatch;
use crate::dynamic_color::effective_runtime_palette;
use crate::dynamic_color::sync_effective_palette;
use crate::graphics;
use crate::mode::PrivateMode;
use crate::osc::shell_integration;
use crate::parser::BorrowedParams;
use crate::parser::CsiPreparation;
use crate::parser::MainCsiAction;
use crate::parser::ParsedCsiAction;
use crate::parser::csi_preparation;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::snapshot_dirty;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;
#[cfg(test)]
use crate::test_support::TestTerm;

pub(crate) fn restore_dec_color_table(
    terminal: &mut Terminal,
    payload: &[u8],
) -> bool {
    let old_table = terminal.colors.dec_color.table;
    if !restore_color_table(
        std::sync::Arc::make_mut(&mut terminal.colors.dec_color),
        payload,
    ) {
        return false;
    }
    if old_table == terminal.colors.dec_color.table {
        return true;
    }
    let palette = effective_runtime_palette(
        &terminal.colors.base_palette,
        &terminal.colors.runtime_colors,
        &terminal.colors.dec_color,
    );
    sync_effective_palette(
        [&mut terminal.active, &mut terminal.stash],
        &mut terminal.colors.palette,
        &terminal.colors.dec_color,
        palette,
        true,
    );
    terminal.snapshot.mark_all();
    true
}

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
            use ParsedCsiAction::Main;
            match action {
                Main(MainCsiAction::SetGraphicsRendition { .. }) => {
                    plan.preserve_grapheme = true;
                    plan.snapshot = SnapshotDirtyScope::None;
                    plan.search = SearchDirtyScope::None;
                }
                ParsedCsiAction::Unsupported
                | ParsedCsiAction::ReportTerminalState
                | ParsedCsiAction::ReportColorTable(_)
                | ParsedCsiAction::ColorStack(crate::dynamic_color::StackAction::Report)
                | ParsedCsiAction::PrivateDeviceStatusReport { .. }
                | ParsedCsiAction::ReportStatus { .. }
                | ParsedCsiAction::QueryPrivateMode { .. }
                | ParsedCsiAction::QueryAnsiMode { .. }
                | ParsedCsiAction::RectangleChecksum(_)
                | ParsedCsiAction::ReportUserPreferredSupplementalSet
                | ParsedCsiAction::ReportXtVersion
                | ParsedCsiAction::ReportSecondaryDeviceAttrs
                | ParsedCsiAction::ReportTertiaryDeviceAttrs
                | Main(
                    MainCsiAction::ReportPrimaryDeviceAttrs
                    | MainCsiAction::DeviceStatusReport { .. }
                    | MainCsiAction::ReportPixelSize
                    | MainCsiAction::ReportCellSize
                    | MainCsiAction::ReportTextSize
                    | MainCsiAction::ReportScreenSize,
                ) => {
                    plan.snapshot = SnapshotDirtyScope::None;
                    plan.search = SearchDirtyScope::None;
                }
                Main(_) if status => {
                    plan.snapshot = CursorRows;
                    plan.search = SearchDirtyScope::None;
                }
                Main(MainCsiAction::EraseInDisplay { mode: 3 }) => {
                    plan.clear_history =
                        !screen.is_alternate() && !screen::page_memory_active(screen);
                }
                Main(MainCsiAction::RepeatLastChar { .. }) => plan.search = search_rows,
                _ => {}
            }
        }
        TerminalAction::Esc(dispatch::EscAction::Parsed(action)) => {
            plan.check_geometry = true;
            if matches!(
                action,
                crate::parser::ParsedEscAction::Index | crate::parser::ParsedEscAction::NextLine
            ) {
                plan.search = search_rows;
            }
        }
        TerminalAction::Osc(action) => {
            plan.check_directory = true;
            match action {
                OscAction::Standard(bytes, _)
                    if shell_integration::is_prompt_start_marker(bytes) =>
                {
                    plan.scrollback = ScrollbackPreparation::Archive;
                }
                OscAction::ItermGraphics(_) => plan.scrollback = ScrollbackPreparation::Graphics,
                OscAction::TextSizing(_) => plan.preserve_grapheme = true,
                OscAction::Standard(..) => {}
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
                    let _ = apply(&mut access, Action::Execute(byte), &mut effects);
                }
            }
            _ => {
                let Ok(text) = std::str::from_utf8(bytes) else {
                    return false;
                };
                if text.chars().any(char::is_control) {
                    return false;
                }
                let _ = apply(&mut access, Action::PrintText(text), &mut effects);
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
) -> dispatch::PendingApplication {
    // UTF-8 encoded C1 scalars are neither printable nor raw C1 commands.
    // Filter both contiguous text and scalars split across reads.
    let is_c1 = |ch: char| ('\u{80}'..='\u{9f}').contains(&ch);
    match action {
        Action::PrintText(text) if text.contains(is_c1) => {
            for part in text.split(is_c1).filter(|part| !part.is_empty()) {
                let _ = apply_action(access, Action::PrintText(part), effects);
            }
            dispatch::PendingApplication::None
        }
        Action::Print(ref text) if text.contains(is_c1) => dispatch::PendingApplication::None,
        Action::CancelApc { identifier } if identifier != Some(b'G') => {
            dispatch::PendingApplication::None
        }
        _ => apply_action(access, action, effects),
    }
}

fn apply_action(
    access: &mut TerminalAccess<'_, '_>,
    mut action: Action<'_>,
    effects: &mut TerminalEffects,
) -> dispatch::PendingApplication {
    let terminal = access.terminal();
    let trusted_prompt_before = terminal.trusted_shell_prompt();
    let private_prompt_marker = if let Action::OscDispatch(bytes, _) = &action {
        if !shell_integration::observe_wire_marker(terminal, bytes, effects) {
            return dispatch::PendingApplication::None;
        }
        shell_integration::is_private_prompt_marker(bytes)
    } else {
        false
    };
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
        _ if !private_prompt_marker => trace!("Classified action: {:?}", action),
        _ => {}
    }

    use dispatch::TerminalAction::Csi;
    let (modes, restore) = match action {
        Csi(ParsedCsiAction::SetPrivateModes {
            enable: true,
            modes,
        }) => (modes, false),
        Csi(ParsedCsiAction::RestorePrivateModes { modes })
            if terminal
                .saved_private_modes
                .get(&PrivateMode::SynchronizedUpdate)
                == Some(&true) =>
        {
            (modes, true)
        }
        _ => return apply_classified(access, action, effects, trusted_prompt_before),
    };
    let private_modes_action = |modes| {
        Csi(if restore {
            ParsedCsiAction::RestorePrivateModes { modes }
        } else {
            ParsedCsiAction::SetPrivateModes {
                enable: true,
                modes,
            }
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
    let action = ParsedCsiAction::Resize(crate::parser::ResizeCsiAction::Columns(cols));
    apply_classified(
        access,
        dispatch::TerminalAction::Csi(action),
        effects,
        trusted_prompt,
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
    reading_position: Option<(screen::ReadingPosition, screen::ReadingShape)>,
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
        && terminal.active.offset != 0
        && dirty_scope != SnapshotDirtyScope::None
        && matches!(
            plan.scrollback,
            ScrollbackPreparation::Preserve | ScrollbackPreparation::Archive
        ) {
        screen::reading_position(&terminal.active, &terminal.viewport).map(|position| {
            (
                position,
                screen::reading_shape(&terminal.active, &terminal.viewport),
            )
        })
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
) -> dispatch::PendingApplication {
    let terminal = access.terminal();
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
                terminal.metrics.grapheme_widths.as_mut(),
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
            let assigning_color = matches!(action, ParsedCsiAction::AssignDecColor { .. });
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
            dispatch::apply_osc_action(action, access, effects);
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
    if !terminal.active.is_alternate()
        && let Some((position, before)) = baseline.reading_position
        && before.may_have_changed(&terminal.active, &terminal.viewport)
        && screen::restore_reading_position(
            &mut terminal.active,
            &terminal.viewport,
            Some(position),
        )
    {
        terminal.snapshot.mark_all();
    }
    if std::mem::take(&mut terminal.active.switched_or_reset) {
        terminal.images.screen_epoch = terminal.images.screen_epoch.wrapping_add(1);
    }
    if terminal.active.is_alternate != baseline.was_on_alt_screen {
        crate::osc::pointer::select(&mut terminal.modes, terminal.active.is_alternate);
        terminal.clear_selection();
        terminal.shell_prompt_trust.reset_prompt_for_screen_switch();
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
fn iterm_graphics_settle_scrollback_before_the_batch_ends() {
    let mut term = TestTerm::new(10, 2, 0, 16, 8);
    term.process(b"\x1b]133;A\x07");
    let prompt = term.metadata.current_prompt_row.unwrap();
    let mut access = TerminalAccess::Exclusive(&mut term.inner);
    let mut effects = TerminalEffects::default();
    for _ in 0..2 {
        let _ = apply(&mut access, Action::Execute(b'\n'), &mut effects);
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
    let _ = apply(&mut access, action, &mut effects);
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
    use crate::parser::MainCsiAction;
    use crate::parser::ParsedCsiAction;
    let classified =
        dispatch::TerminalAction::Csi(ParsedCsiAction::Main(MainCsiAction::RepeatLastChar {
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
}
