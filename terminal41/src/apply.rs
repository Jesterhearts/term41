use config41::EmojiCompatibilityMode;
use utils41::Instant;
use vtepp::Action;

use crate::KittyFileRequest;
use crate::PlacedImage;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::dec::color::restore_color_table;
use crate::dispatch;
use crate::dynamic_color::effective_runtime_palette;
use crate::feature;
use crate::graphics;
use crate::mode::PrivateMode;
use crate::parser::BorrowedParams;
use crate::parser::CsiPreparation;
use crate::parser::MainCsiAction;
use crate::parser::ParsedCsiAction;
use crate::parser::csi_preparation;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::screen::palette_sync::apply_palette_to_screens;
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
    apply_dec_color_defaults(terminal);
    terminal.snapshot.mark_all();
    true
}

fn apply_dec_color_defaults(terminal: &mut Terminal) {
    terminal.palette = effective_runtime_palette(
        &terminal.base_palette,
        &terminal.runtime_colors,
        &terminal.dec_color,
    );
    apply_palette_to_screens(
        &mut terminal.active,
        &mut terminal.stash,
        &terminal.palette,
        &terminal.dec_color,
    );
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
    use dispatch::CsiAction;
    use dispatch::OscAction;
    use dispatch::TerminalAction;
    let scrollback = match action {
        TerminalAction::Csi(action) => {
            let csi = match action {
                CsiAction::Parsed(parsed) => csi_preparation(parsed),
                CsiAction::Ignore | CsiAction::Special(_) | CsiAction::ColorStack(_) => {
                    CsiPreparation::None
                }
            };
            let scrollback = match csi {
                CsiPreparation::Resize => ScrollbackPreparation::Resize,
                CsiPreparation::CancelWrap | CsiPreparation::None => {
                    ScrollbackPreparation::Preserve
                }
            };
            return (csi, scrollback);
        }
        TerminalAction::Osc(OscAction::Standard(bytes, _))
            if bytes.starts_with(b"133;A") || bytes.starts_with(b"633;A") =>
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
    if let Action::OscDispatch(bytes, _) = &action {
        let executed_prompt_before = terminal.last_executed_shell_prompt();
        if let Some(marker) = bytes.strip_prefix(b"133;R;") {
            if trusted_prompt_before {
                let before = terminal.shell_prompt_trust.right_prompt.clone();
                let row = screen::active_row_index(&terminal.active, &terminal.viewport)
                    + terminal.active.grid.total_popped;
                terminal
                    .shell_prompt_trust
                    .observe_right_prompt(marker, (row as u64, terminal.active.cursor.col));
                effects.input_context_changed |= terminal.shell_prompt_trust.right_prompt != before;
            }
            return dispatch::PendingApplication::None;
        }
        use crate::osc::shell_integration::MarkerObservation;
        match terminal
            .shell_prompt_trust
            .observe(bytes, &terminal.metadata, terminal.on_alt_screen)
        {
            MarkerObservation::Ignore => return dispatch::PendingApplication::None,
            MarkerObservation::Apply => {}
            MarkerObservation::ArchivedFinish { id, exit, started } => {
                effects.command_finished = Some(exit);
                terminal
                    .active
                    .archive
                    .finish_last_prompt(id, exit, started.elapsed());
                terminal.snapshot.mark_all();
                return dispatch::PendingApplication::None;
            }
            MarkerObservation::UnpromptedOutputStart => {
                terminal.metadata.current_prompt_row = None;
            }
            MarkerObservation::AuthenticatedPromptStart => {
                crate::osc::pointer::reset_main(&mut terminal.modes);
                terminal.modes.keyboard_locked = false;
                terminal.kitty_keyboard.clear_main_stack();
                terminal.activity.clear_transient_activity();
            }
            MarkerObservation::AuthenticatedFinish(exit) => {
                effects.command_finished = Some(exit);
                crate::osc::shell_integration::record_authenticated_finish(
                    &mut terminal.active,
                    terminal.metadata.current_prompt_row,
                    exit,
                );
            }
        }
        effects.input_context_changed |=
            terminal.last_executed_shell_prompt() != executed_prompt_before;
    }
    let private_prompt_marker = matches!(&action, Action::OscDispatch(bytes, _)
            if bytes.starts_with(b"133;A;term41=")
                || bytes.starts_with(b"133;B;term41=")
                || bytes.starts_with(b"133;C;term41=")
                || bytes.strip_prefix(b"133;D;").is_some_and(|args| {
                    args.splitn(2, |&byte| byte == b';')
                        .nth(1)
                        .is_some_and(|args| args.starts_with(b"term41="))
                })
                || bytes.starts_with(b"133;P;term41=")
                || bytes.starts_with(b"133;H;term41="));
    let action = dispatch::classify_action(
        &terminal.active,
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

    use dispatch::CsiAction::Parsed;
    use dispatch::TerminalAction::Csi;
    let (modes, restore) = match action {
        Csi(Parsed(ParsedCsiAction::SetPrivateModes {
            enable: true,
            modes,
        })) => (modes, false),
        Csi(Parsed(ParsedCsiAction::RestorePrivateModes { modes }))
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
        Csi(Parsed(if restore {
            ParsedCsiAction::RestorePrivateModes { modes }
        } else {
            ParsedCsiAction::SetPrivateModes {
                enable: true,
                modes,
            }
        }))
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
        dispatch::TerminalAction::Csi(dispatch::CsiAction::Parsed(action)),
        effects,
        trusted_prompt,
    );
    let changed = access.terminal().viewport.cols != old_cols;
    effects.text_area_changed |= changed;
    changed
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
    let grid_before = matches!(
        action,
        dispatch::TerminalAction::Csi(_) | dispatch::TerminalAction::Esc(_)
    )
    .then(|| terminal.grid_shape());
    let mut dirty_before = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let mut dirty_scope = snapshot_dirty::snapshot_dirty_scope(terminal, &action, dirty_before);
    let mut search_scope = snapshot_dirty::search_dirty_scope(&action, dirty_before);
    if dirty_scope == SnapshotDirtyScope::CursorRows {
        snapshot_dirty::capture_cursor_row(terminal, &mut dirty_before);
    }
    let input_context_before = snapshot_dirty::input_context_state(terminal);
    let directory_before = matches!(&action, dispatch::TerminalAction::Osc(_)).then(|| {
        (
            terminal.metadata.current_directory.clone(),
            terminal.metadata.current_directory_is_local_uri,
        )
    });
    if !terminal.on_alt_screen
        && !screen::page_memory_active(&terminal.active)
        && action_clears_history_blocks(&action)
    {
        rebase_selection_before_clearing_blocks(terminal);
        screen::clear_command_history_blocks(&mut terminal.active, &terminal.viewport);
        terminal.watch_selected_text();
        terminal.snapshot.mark_all();
    }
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
    // OSC 66 can extend the previous grapheme. SGR leaves that grapheme in
    // place and changes only the style of subsequent cells.
    if !matches!(
        action,
        dispatch::TerminalAction::Basic(_)
            | dispatch::TerminalAction::Osc(dispatch::OscAction::TextSizing(_))
            | dispatch::TerminalAction::Csi(dispatch::CsiAction::Parsed(
                crate::ParsedCsiAction::Main(
                    crate::parser::MainCsiAction::SetGraphicsRendition { .. }
                ) | crate::ParsedCsiAction::StatusLine(
                    crate::parser::StatusLineCsiAction::SetGraphicsRendition { .. }
                )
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
            if let dispatch::CsiAction::Parsed(ParsedCsiAction::Main(
                MainCsiAction::EraseInDisplay { mode },
            )) = &mut action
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
            let assigning_color = matches!(
                action,
                dispatch::CsiAction::Special(dispatch::SpecialCsi::AssignDecColor { .. })
            );
            let text_before = terminal.dec_color.text;
            let frame_before = terminal.dec_color.window_frame;
            let pending = crate::control::apply_csi(
                crate::control::ControlState::new(terminal),
                action,
                csi,
                effects,
            );
            if assigning_color {
                search_scope = SearchDirtyScope::None;
                if terminal.dec_color.text == text_before
                    && terminal.dec_color.window_frame == frame_before
                {
                    dirty_scope = SnapshotDirtyScope::None;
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
                dirty_scope = SnapshotDirtyScope::None;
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
    let terminal = access.terminal();
    // Later actions can release the terminal lock before this batch ends.
    if grid_before.is_some_and(|before| terminal.grid_shape() != before) {
        terminal.invalidate_grid_metrics();
    }
    if !terminal.on_alt_screen
        && screen::restore_reading_position(
            &mut terminal.active,
            &terminal.viewport,
            reading_position,
        )
    {
        terminal.snapshot.mark_all();
    }
    if terminal.viewport.cols != old_cols {
        terminal.clear_selection();
        terminal.shell_prompt_trust.clear_right_prompt();
    }
    if std::mem::take(&mut terminal.active.switched_or_reset) {
        terminal.images.screen_epoch = terminal.images.screen_epoch.wrapping_add(1);
    }
    if terminal.on_alt_screen != was_on_alt_screen {
        crate::osc::pointer::select(&mut terminal.modes, terminal.on_alt_screen);
        terminal.clear_selection();
        terminal.shell_prompt_trust.reset_prompt_for_screen_switch();
    }
    if had_selection_before_archive {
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
    if snapshot_dirty::input_context_state(terminal) != input_context_before
        || terminal.trusted_shell_prompt() != trusted_prompt_before
        || directory_before.is_some_and(|(path, local_uri)| {
            path != terminal.metadata.current_directory
                || local_uri != terminal.metadata.current_directory_is_local_uri
        })
    {
        effects.input_context_changed = true;
    }
    snapshot_dirty::mark_snapshot_dirty_after(terminal, dirty_before, dirty_scope, search_scope);
    pending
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
    use crate::parser::StatusLineCsiAction;

    let before = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let action = if status_line {
        ParsedCsiAction::StatusLine(StatusLineCsiAction::RepeatLastChar { count })
    } else {
        ParsedCsiAction::Main(MainCsiAction::RepeatLastChar { count })
    };
    let classified = dispatch::TerminalAction::Csi(dispatch::CsiAction::Parsed(action.clone()));
    let scope = snapshot_dirty::snapshot_dirty_scope(terminal, &classified, before);
    let search_scope = snapshot_dirty::search_dirty_scope(&classified, before);
    let reading_position = screen::reading_position(&terminal.active, &terminal.viewport);
    let preparation = csi_preparation(&action);
    crate::parser::csi_apply(
        crate::control::ControlState::new(terminal),
        action,
        preparation,
        effects,
    );
    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    if screen::restore_reading_position(&mut terminal.active, &terminal.viewport, reading_position)
    {
        terminal.snapshot.mark_all();
    }
    snapshot_dirty::mark_snapshot_dirty_after(terminal, before, scope, search_scope);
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

fn sixel_placement(
    terminal: &Terminal,
    size: (u32, u32),
) -> Option<((usize, u32), u32)> {
    let layout = crate::image::image_layout(
        size,
        (None, None),
        false,
        (terminal.cell_width, terminal.cell_height),
        (0, 0),
    )?;
    let row = screen::active_row_index(&terminal.active, &terminal.viewport);
    let col = crate::parser::visible_cursor_column(&terminal.active, &terminal.viewport);
    Some(((row, col), layout.rows))
}

pub(super) fn sixel_plan(
    terminal: &Terminal,
    raster: &image41::sixel::SixelRaster<'_>,
) -> Option<crate::image::SixelPlan> {
    let (anchor, rows) = sixel_placement(terminal, raster.size())?;
    crate::image::sixel_plan(
        &terminal.active,
        raster,
        terminal.protocol.limits.inline_graphics_decoded_bytes,
        anchor,
        rows as usize,
        terminal.cell_height,
    )
}

pub(super) fn render_and_place_sixel(
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    raster: image41::sixel::SixelRaster<'_>,
) {
    let Some(mut plan) = sixel_plan(access.terminal(), &raster) else {
        return;
    };
    // Allow one retry for a resize. Repeated changes must not stall PTY
    // processing.
    for _ in 0..2 {
        let terminal = access.terminal();
        let Some(_charge) = terminal.images.render_budget.reserve(
            plan.output_bytes(&raster),
            terminal.protocol.limits.inline_graphics_decoded_bytes,
        ) else {
            return;
        };
        let Some(image) = access.without_lock(|| crate::image::render_sixel(raster.clone(), &plan))
        else {
            return;
        };
        let Some(retry) = try_place_sixel(access.terminal(), &raster, image, plan) else {
            return;
        };
        plan = retry;
    }
}

/// Return a new plan only when the pixels need to be rendered again.
pub(super) fn try_place_sixel(
    terminal: &mut Terminal,
    raster: &image41::sixel::SixelRaster<'_>,
    image: image41::DecodedImage,
    plan: crate::image::SixelPlan,
) -> Option<crate::image::SixelPlan> {
    if raster.transparent() {
        // Recheck the budget and base under the same lock as removal.
        let current = sixel_plan(terminal, raster)?;
        if !plan.same_source(&current) {
            return Some(current);
        }
    }
    place_sixel_image(terminal, image, raster.size(), plan);
    None
}

/// Place a fully decoded sixel image at the current cursor position.
pub(super) fn place_sixel_image(
    terminal: &mut Terminal,
    image: image41::DecodedImage,
    patch_size: (u32, u32),
    plan: crate::image::SixelPlan,
) {
    use crate::image::SixelPlan;
    let Some(((row, col), image_rows)) = sixel_placement(terminal, patch_size) else {
        return;
    };
    let dirty_before = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let limit = terminal.protocol.limits.inline_graphics_decoded_bytes;
    let (display_width, display_height) = (image.width, image.height);
    let retained = match plan {
        SixelPlan::Replace => crate::image::retain_inline_replacement(
            &mut terminal.active,
            image,
            limit,
            (row, col),
            image_rows as usize,
            terminal.cell_height,
        ),
        SixelPlan::Overlay | SixelPlan::Composite { .. } => {
            if let SixelPlan::Composite { id, .. } = plan {
                terminal.active.images.remove(&id);
            }
            terminal.active.inline_image_budget.retain(image, limit)
        }
    };
    let Some((image, placement_charge)) = retained else {
        return;
    };

    let id = terminal.images.next_image_id;
    terminal.images.next_image_id += 1;
    terminal.active.images.insert(
        id,
        PlacedImage {
            placement_charge,
            kind: crate::image::PlacementKind::Sixel(
                image,
                crate::image::SixelPlacementGeometry {
                    cell_height: terminal.cell_height,
                    clipped_top_px: 0,
                    clip_rows: None,
                },
            ),
            name: None,
            id,
            relative_to: None,
            row,
            col,
            display_width,
            display_height,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            placed_at: Instant::now(),
        },
    );

    let scrolled = crate::image::advance_cursor_after_inline_image(
        &mut terminal.active,
        &terminal.viewport,
        image_rows,
    );

    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    snapshot_dirty::mark_snapshot_dirty_after(
        terminal,
        dirty_before,
        if scrolled {
            SnapshotDirtyScope::All
        } else {
            SnapshotDirtyScope::CursorRows
        },
        SearchDirtyScope::Snapshot,
    );
}

/// Apply one approved kitty graphics file request after the app-level
/// permission path has allowed reading the local file.
pub fn apply_prepared_kitty_file(
    terminal: &mut Terminal,
    file: crate::PreparedKittyFile,
) -> TerminalEffects {
    apply_kitty_file_with_access(TerminalAccess::Exclusive(terminal), file)
}

pub(crate) fn apply_kitty_file_with_access(
    mut access: TerminalAccess<'_, '_>,
    file: crate::PreparedKittyFile,
) -> TerminalEffects {
    if file.denied {
        return deny_kitty_file_request(file.request);
    }
    let dirty_before = snapshot_dirty::snapshot_dirty_baseline(access.terminal());
    let mut effects = TerminalEffects::default();
    graphics::apply_decoded_kitty_file_request(
        &mut access,
        file.request,
        file.image,
        &mut effects.host_bytes,
    );
    let terminal = access.terminal();
    terminal.settle_scrollback();
    snapshot_dirty::mark_snapshot_dirty_after(
        terminal,
        dirty_before,
        SnapshotDirtyScope::All,
        SearchDirtyScope::Snapshot,
    );
    effects
}

/// Reject one kitty graphics file request after the app-level permission
/// path has denied reading the local file.
pub fn deny_kitty_file_request(request: KittyFileRequest) -> TerminalEffects {
    let mut effects = TerminalEffects::default();
    graphics::deny_kitty_file_request(request, &mut effects.host_bytes);
    effects
}
