use config41::EmojiCompatibilityMode;
use vtepp::Action;

use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::dec::color::restore_color_table;
use crate::dispatch;
use crate::dynamic_color::effective_runtime_palette;
use crate::dynamic_color::sync_effective_palette;
use crate::feature;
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
use crate::snapshot_dirty::action_clears_history_blocks;
#[cfg(test)]
use crate::test_support::TestTerm;

pub(crate) fn restore_dec_color_table(
    terminal: &mut Terminal,
    payload: &[u8],
) -> bool {
    let old_table = terminal.dec_color.table;
    if !restore_color_table(&mut terminal.dec_color, payload) {
        return false;
    }
    if old_table == terminal.dec_color.table {
        return true;
    }
    let palette = effective_runtime_palette(
        &terminal.base_palette,
        &terminal.runtime_colors,
        &terminal.dec_color,
    );
    sync_effective_palette(
        [&mut terminal.active, &mut terminal.stash],
        &mut terminal.palette,
        &terminal.dec_color,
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
    feature::define_macro(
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
    let before = (
        terminal.protocol.udks.locked(),
        terminal.protocol.udks.programmed_selectors(),
    );
    feature::define_udk(
        terminal.udk_feature_enabled(),
        &mut terminal.protocol.udks,
        params,
        payload,
        terminal.protocol.limits,
    );
    let after = (
        terminal.protocol.udks.locked(),
        terminal.protocol.udks.programmed_selectors(),
    );
    if before != after && terminal.active.status_display == crate::StatusDisplayKind::Indicator {
        terminal.snapshot.mark_row(terminal.viewport.rows);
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

fn action_preparation(
    action: &dispatch::TerminalAction<'_>
) -> (CsiPreparation, ScrollbackPreparation) {
    use dispatch::OscAction;
    use dispatch::TerminalAction;
    let scrollback = match action {
        TerminalAction::Csi(action) => {
            let csi = csi_preparation(action);
            let scrollback = match csi {
                CsiPreparation::Resize => ScrollbackPreparation::Resize,
                CsiPreparation::CancelWrap | CsiPreparation::None => {
                    ScrollbackPreparation::Preserve
                }
            };
            return (csi, scrollback);
        }
        TerminalAction::Osc(OscAction::Standard(bytes, _))
            if shell_integration::is_prompt_start_marker(bytes) =>
        {
            ScrollbackPreparation::Archive
        }
        // Image decoding can release the lock. Placement captures the reading
        // position.
        TerminalAction::Apc(dispatch::ApcAction::Glyph(_)) => ScrollbackPreparation::Preserve,
        TerminalAction::Osc(OscAction::ItermGraphics(_)) | TerminalAction::Apc(_) => {
            ScrollbackPreparation::Graphics
        }
        TerminalAction::Ignore
        | TerminalAction::Basic(_)
        | TerminalAction::Vt52(_)
        | TerminalAction::Esc(_)
        | TerminalAction::Osc(OscAction::Standard(..) | OscAction::TextSizing(_)) => {
            ScrollbackPreparation::Preserve
        }
    };
    (CsiPreparation::None, scrollback)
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
    reading_position: Option<screen::ReadingPosition>,
    was_on_alt_screen: bool,
    old_cols: u32,
    had_selection_before_archive: bool,
}

fn begin_action(
    terminal: &mut Terminal,
    action: &dispatch::TerminalAction<'_>,
    scrollback: ScrollbackPreparation,
    trusted_prompt_before: bool,
) -> ActionBaseline {
    crate::prompt::watch_command_cells(terminal);
    let grid = matches!(
        action,
        dispatch::TerminalAction::Csi(_) | dispatch::TerminalAction::Esc(_)
    )
    .then(|| terminal.grid_shape());
    let mut dirty = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let dirty_scope = snapshot_dirty::snapshot_dirty_scope(terminal, action, dirty);
    let search_scope = snapshot_dirty::search_dirty_scope(action, dirty);
    if dirty_scope == SnapshotDirtyScope::CursorRows {
        snapshot_dirty::capture_cursor_row(terminal, &mut dirty);
    }
    let input_context = snapshot_dirty::input_context_state(terminal);
    let directory = matches!(action, dispatch::TerminalAction::Osc(_)).then(|| {
        (
            terminal.metadata.current_directory.clone(),
            terminal.metadata.current_directory_is_local_uri,
        )
    });
    let was_on_alt_screen = terminal.on_alt_screen;
    let old_cols = terminal.viewport.cols;
    let had_selection_before_archive =
        scrollback == ScrollbackPreparation::Archive && terminal.selection.is_some();
    // Let resize handle the reading position using the new dimensions.
    let reading_position = (!was_on_alt_screen
        && matches!(
            scrollback,
            ScrollbackPreparation::Preserve | ScrollbackPreparation::Archive
        ))
    .then(|| screen::reading_position(&terminal.active, &terminal.viewport))
    .flatten();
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
    let (csi, scrollback) = action_preparation(&action);
    if matches!(
        scrollback,
        ScrollbackPreparation::Resize | ScrollbackPreparation::Archive
    ) {
        access.terminal().settle_scrollback();
    }
    let terminal = access.terminal();
    let mut baseline = begin_action(terminal, &action, scrollback, trusted_prompt_before);
    if !terminal.on_alt_screen
        && !screen::status_line_selected(&terminal.active)
        && !screen::page_memory_active(&terminal.active)
        && action_clears_history_blocks(&action)
    {
        rebase_selection_before_clearing_blocks(terminal);
        screen::clear_command_history_blocks(&mut terminal.active, &terminal.viewport);
        terminal.watch_selected_text();
        terminal.snapshot.mark_all();
        baseline.reading_position = screen::reading_position(&terminal.active, &terminal.viewport);
    }
    // OSC 66 can extend the previous grapheme. SGR leaves that grapheme in
    // place and changes only the style of subsequent cells.
    if !matches!(
        action,
        dispatch::TerminalAction::Basic(_)
            | dispatch::TerminalAction::Osc(dispatch::OscAction::TextSizing(_))
            | dispatch::TerminalAction::Csi(crate::ParsedCsiAction::Main(
                crate::parser::MainCsiAction::SetGraphicsRendition { .. }
            ))
    ) {
        terminal.active.grapheme_continuation = false;
    }
    let pending = match action {
        dispatch::TerminalAction::Ignore => dispatch::PendingApplication::None,
        dispatch::TerminalAction::Basic(action) => {
            let preserve_top_origin_scrollback = !terminal.on_alt_screen;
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
                terminal.grapheme_widths.as_mut(),
            );
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Vt52(action) => {
            let preserve_top_origin_scrollback = !terminal.on_alt_screen;
            dispatch::apply_vt52_action(
                action,
                &mut terminal.active,
                &terminal.viewport,
                terminal.modes.insert_mode,
                preserve_top_origin_scrollback,
            );
            dispatch::PendingApplication::None
        }
        dispatch::TerminalAction::Csi(mut action) => {
            if let ParsedCsiAction::Main(MainCsiAction::EraseInDisplay { mode }) = &mut action
                && !screen::status_line_selected(&terminal.active)
            {
                // Use the same effective erase mode for text and Kitty
                // placements.
                if *mode == 22
                    && !screen::scroll::preserves_top_origin_scrollback(
                        &terminal.active,
                        !terminal.on_alt_screen,
                    )
                {
                    *mode = 2;
                }
                if *mode == 2 {
                    graphics::erase_visible_kitty_placements(
                        &mut terminal.images,
                        &mut terminal.active,
                        &terminal.viewport,
                        (terminal.cell_width, terminal.cell_height),
                    );
                }
            }
            let assigning_color = matches!(action, ParsedCsiAction::AssignDecColor { .. });
            let text_before = terminal.dec_color.text;
            let frame_before = terminal.dec_color.window_frame;
            let pending = crate::parser::csi_apply(
                crate::control::ControlState::new(terminal),
                action,
                csi,
                effects,
            );
            if assigning_color {
                baseline.search_scope = SearchDirtyScope::None;
                if terminal.dec_color.text == text_before
                    && terminal.dec_color.window_frame == frame_before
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
    // Later actions can release the terminal lock before this batch ends.
    if baseline
        .grid
        .is_some_and(|before| terminal.grid_shape() != before)
    {
        terminal.invalidate_grid_metrics();
    }
    if !terminal.on_alt_screen
        && screen::restore_reading_position(
            &mut terminal.active,
            &terminal.viewport,
            baseline.reading_position,
        )
    {
        terminal.snapshot.mark_all();
    }
    if terminal.viewport.cols != baseline.old_cols {
        terminal.clear_selection();
        terminal.shell_prompt_trust.clear_right_prompt();
    }
    if std::mem::take(&mut terminal.active.switched_or_reset) {
        terminal.images.screen_epoch = terminal.images.screen_epoch.wrapping_add(1);
    }
    if terminal.on_alt_screen != baseline.was_on_alt_screen {
        crate::osc::pointer::select(&mut terminal.modes, terminal.on_alt_screen);
        terminal.clear_selection();
        terminal.shell_prompt_trust.reset_prompt_for_screen_switch();
    }
    if baseline.had_selection_before_archive {
        if terminal.selection.is_none() {
            terminal.selection_removed();
        } else {
            terminal.watch_selected_text();
        }
    }
    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    terminal
        .kitty_keyboard
        .set_alternate_screen(terminal.on_alt_screen);
    if snapshot_dirty::input_context_state(terminal) != baseline.input_context
        || terminal.trusted_shell_prompt() != baseline.trusted_prompt_before
        || baseline.directory.is_some_and(|(path, local_uri)| {
            path != terminal.metadata.current_directory
                || local_uri != terminal.metadata.current_directory_is_local_uri
        })
    {
        effects.input_context_changed = true;
    }
    snapshot_dirty::mark_snapshot_dirty_after(
        terminal,
        baseline.dirty,
        baseline.dirty_scope,
        baseline.search_scope,
    );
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
        assert_eq!(row.fg_sources()[0], ColorSource::Default);
        assert_eq!(row.fg_sources()[1], ColorSource::Indexed(1));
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
    let mut baseline = begin_action(
        terminal,
        &classified,
        ScrollbackPreparation::Preserve,
        terminal.trusted_shell_prompt(),
    );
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
    let Some(selection) = terminal.selection.as_mut().filter(|s| s.rendered) else {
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
}
