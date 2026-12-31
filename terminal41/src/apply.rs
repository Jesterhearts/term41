use config41::EmojiCompatibilityMode;
use vtepp::Action;

use crate::ClientView;
use crate::PaneCore;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::dispatch;
use crate::graphics;
use crate::osc::shell_integration;
use crate::osc::shell_integration::VscodeMetadataRevision;
use crate::parser::BorrowedParams;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::snapshot_dirty;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;
#[cfg(test)]
use crate::test_support::TestTerm;

pub(crate) fn define_macro(
    pane: &mut PaneCore,
    params: vtepp::Params,
    payload: &[u8],
) {
    crate::dec::r#macro::define_macro(
        pane.macro_feature_enabled(),
        &mut pane.protocol.macros,
        params,
        payload,
        pane.protocol.limits,
    );
}

pub(crate) fn define_udk(
    pane: &mut PaneCore,
    params: vtepp::Params,
    payload: &[u8],
) {
    if pane.protocol.udk_feature_enabled() {
        pane.protocol
            .udks
            .define(params, payload, pane.protocol.limits.udk_storage_bytes);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmojiPolicy {
    Combine,
    Shell,
    Legacy,
}

pub(crate) fn emoji_policy(pane: &PaneCore) -> EmojiPolicy {
    match pane.emoji_compatibility_mode {
        EmojiCompatibilityMode::Legacy => EmojiPolicy::Legacy,
        EmojiCompatibilityMode::On => EmojiPolicy::Shell,
        EmojiCompatibilityMode::Auto
            if pane.metadata.shell_integration_phase == ShellIntegrationPhase::Command =>
        {
            EmojiPolicy::Shell
        }
        _ => EmojiPolicy::Combine,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollbackPreparation {
    Unchanged,
    Preserve,
    Resize,
    Archive,
    Graphics,
}

pub(crate) struct ActionPlan {
    pub(crate) scrollback: ScrollbackPreparation,
    pub(crate) snapshot: SnapshotDirtyScope,
    pub(crate) search: SearchDirtyScope,
    pub(crate) check_geometry: bool,
    pub(crate) clear_history: bool,
    pub(crate) preserve_grapheme: bool,
    pub(crate) check_directory: bool,
}

impl ActionPlan {
    pub(crate) const fn new(
        scrollback: ScrollbackPreparation,
        snapshot: SnapshotDirtyScope,
        search: SearchDirtyScope,
    ) -> Self {
        Self {
            scrollback,
            snapshot,
            search,
            check_geometry: false,
            clear_history: false,
            preserve_grapheme: false,
            check_directory: false,
        }
    }

    pub(crate) const fn csi(
        snapshot: SnapshotDirtyScope,
        search: SearchDirtyScope,
    ) -> Self {
        Self {
            check_geometry: true,
            ..Self::new(ScrollbackPreparation::Preserve, snapshot, search)
        }
    }

    pub(crate) const fn csi_resize() -> Self {
        Self {
            scrollback: ScrollbackPreparation::Resize,
            ..Self::csi(SnapshotDirtyScope::All, SearchDirtyScope::Snapshot)
        }
    }

    pub(crate) const fn esc(search: SearchDirtyScope) -> Self {
        Self::csi(SnapshotDirtyScope::All, search)
    }
}

pub(crate) fn pane_search_rows(
    screen: &crate::Screen,
    viewport: &crate::Viewport,
) -> SearchDirtyScope {
    let whole_view = screen.scroll_top == 0
        && screen.scroll_bottom == viewport.rows - 1
        && screen.left_margin == 0
        && screen.right_margin == viewport.cols - 1
        && !screen::page_memory_active(screen);
    if whole_view {
        SearchDirtyScope::CursorRows
    } else {
        SearchDirtyScope::Snapshot
    }
}

fn basic_action_plan(
    action: &dispatch::BasicAction<'_>,
    screen: &crate::Screen,
    viewport: &crate::Viewport,
) -> ActionPlan {
    use SnapshotDirtyScope::All;
    use SnapshotDirtyScope::CursorRows;
    use dispatch::BasicAction;

    let status = screen::status_line_selected(screen);
    let mut plan = ActionPlan {
        preserve_grapheme: true,
        ..ActionPlan::new(
            ScrollbackPreparation::Preserve,
            CursorRows,
            pane_search_rows(screen, viewport),
        )
    };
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
    plan
}

impl Terminal {
    /// Echo accepted keyboard text in ANSI half duplex mode. Never interpret
    /// a key sequence as application output or allow it to issue requests.
    pub fn echo_keyboard_input(
        &mut self,
        bytes: &[u8],
    ) -> bool {
        echo_keyboard_input_with_access(TerminalAccess::Exclusive(self), bytes)
    }
}

pub(crate) fn echo_keyboard_input_with_access(
    mut access: TerminalAccess<'_, '_>,
    bytes: &[u8],
) -> bool {
    let pane = access.pane();
    if !pane.modes.local_echo
        || bytes.is_empty()
        || pane.vt52_cursor_addr != crate::Vt52CursorAddr::Idle
    {
        return false;
    }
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
    let (pane, views) = access.parts();
    pane.settle_scrollback_with_views(views);
    true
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
    pending_osc: Option<&crate::osc::PendingOscGuard>,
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
        Action::Print(text) if text.contains(is_c1) => dispatch::PendingApplication::None,
        Action::CancelApc { identifier } if identifier != Some(b'G') => {
            dispatch::PendingApplication::None
        }
        _ => apply_action(access, action, effects, pending_osc),
    }
}

fn apply_action(
    access: &mut TerminalAccess<'_, '_>,
    action: Action<'_>,
    effects: &mut TerminalEffects,
    pending_osc: Option<&crate::osc::PendingOscGuard>,
) -> dispatch::PendingApplication {
    let (pane, views) = access.parts();
    if let Some(vt52_action) = dispatch::classify_vt52_cursor_action(
        &mut pane.vt52_cursor_addr,
        &action,
        pane.modes.grapheme_mode,
    ) {
        let trusted_prompt_before = pane.trusted_shell_prompt();
        trace!("Classified action: Vt52({vt52_action:?})");
        return apply_vt52(access, vt52_action, effects, trusted_prompt_before);
    }
    // Plain SGR only mutates the active pen and erase defaults without
    // touching rows, cursor, modes, or dirty baselines.
    if let Action::CsiDispatch {
        params,
        intermediates,
        action: 'm',
    } = &action
        && intermediates.as_slice().is_empty()
        && !pane.modes.vt52_mode
    {
        trace!("Classified action: SetGraphicsRendition");
        crate::parser::apply_sgr(
            &mut pane.active,
            &pane.colors.palette,
            &pane.colors.dec_color,
            BorrowedParams::from_vte(params),
        );
        return dispatch::PendingApplication::None;
    }
    let trusted_prompt_before = pane.trusted_shell_prompt();
    let vt52_mode = pane.modes.vt52_mode;
    match action {
        Action::PrintAscii(run) => apply_basic(
            access,
            dispatch::BasicAction::PrintAscii(run),
            effects,
            trusted_prompt_before,
        ),
        Action::PrintText(run) => apply_basic(
            access,
            dispatch::BasicAction::PrintText(run),
            effects,
            trusted_prompt_before,
        ),
        Action::Print(text) => apply_basic(
            access,
            dispatch::BasicAction::Print(text),
            effects,
            trusted_prompt_before,
        ),
        Action::Print8Bit(byte) => apply_basic(
            access,
            dispatch::BasicAction::Print8Bit(byte),
            effects,
            trusted_prompt_before,
        ),
        Action::Execute(byte @ (0x84 | 0x85 | 0x88 | 0x8D | 0x8E | 0x8F)) if !vt52_mode => {
            trace!("Classified action: Esc([], 0x{:02x})", byte - 0x40);
            crate::parser::apply_esc(access, &[], byte - 0x40, effects, trusted_prompt_before)
        }
        Action::Execute(byte) => apply_basic(
            access,
            dispatch::BasicAction::Execute(byte),
            effects,
            trusted_prompt_before,
        ),
        Action::CsiDispatch { .. } if vt52_mode => {
            pane.active.grapheme_continuation = false;
            dispatch::PendingApplication::None
        }
        Action::CsiDispatch {
            params,
            intermediates,
            action,
        } => {
            trace!(
                "Classified action: Csi({:?}, {action:?})",
                intermediates.as_slice()
            );
            crate::parser::apply_csi(
                access,
                params,
                intermediates.as_slice(),
                action,
                effects,
                trusted_prompt_before,
            )
        }
        Action::EscDispatch {
            intermediates,
            byte,
        } => {
            trace!(
                "Classified action: Esc({:?}, 0x{byte:02x})",
                intermediates.as_slice()
            );
            crate::parser::apply_esc(
                access,
                intermediates.as_slice(),
                byte,
                effects,
                trusted_prompt_before,
            )
        }
        Action::OscDispatch(data, terminator) => {
            let osc = dispatch::classify_osc_action(data, terminator);
            if matches!(osc, dispatch::OscAction::ItermGraphics(_)) {
                // Placement can release the lock and then capture the reading
                // position.
                pane.settle_scrollback_with_views(views);
            } else {
                trace!("Classified action: {osc:?}");
            }
            apply_osc(access, osc, effects, trusted_prompt_before, pending_osc)
        }
        Action::ApcDispatch(data) => apply_apc(access, data, effects, trusted_prompt_before),
        Action::CancelApc {
            identifier: Some(b'G'),
        } => run_planned_action(
            access,
            ActionPlan::new(
                ScrollbackPreparation::Graphics,
                SnapshotDirtyScope::All,
                SearchDirtyScope::Snapshot,
            ),
            effects,
            trusted_prompt_before,
            |access, _dirty_scope, _effects| {
                access.pane().images.cancel_kitty_upload();
                dispatch::PendingApplication::None
            },
        ),
        Action::Hook { .. }
        | Action::Put(_)
        | Action::Unhook
        | Action::CancelDcs
        | Action::CancelApc { .. }
        | Action::CancelOsc { .. } => {
            pane.active.grapheme_continuation = false;
            dispatch::PendingApplication::None
        }
    }
}

pub(crate) fn apply_columns(
    access: &mut TerminalAccess<'_, '_>,
    cols: u16,
    effects: &mut TerminalEffects,
) -> bool {
    let pane = access.pane();
    let old_cols = pane.viewport.cols;
    let trusted_prompt = pane.trusted_shell_prompt();
    run_pane_action(
        access,
        ActionPlan::csi_resize(),
        effects,
        trusted_prompt,
        |pane, views, _dirty_scope, effects| {
            crate::parser::apply_resize(
                crate::control::ControlState::new(pane, views),
                crate::parser::ResizeAction::Columns(cols),
                effects,
            );
            dispatch::PendingApplication::None
        },
    );
    let changed = access.pane().viewport.cols != old_cols;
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
    directory: Option<(Option<std::sync::Arc<std::path::Path>>, bool)>,
    reading_positions: snapshot_dirty::ReadingAnchors,
    primary_reset_epoch_before: u64,
    was_on_alt_screen: bool,
    old_cols: u32,
}

fn begin_action(
    pane: &mut PaneCore,
    views: &[ClientView],
    plan: &ActionPlan,
    trusted_prompt_before: bool,
) -> ActionBaseline {
    let grid = plan.check_geometry.then(|| pane.grid_shape());
    let single_view = match views {
        [single] => Some(single),
        _ => None,
    };
    let mut dirty = snapshot_dirty::snapshot_dirty_baseline(pane, single_view);
    let dirty_scope = plan.snapshot;
    let search_scope = plan.search;
    if dirty_scope == SnapshotDirtyScope::CursorRows
        && let Some(view) = single_view
    {
        snapshot_dirty::capture_cursor_row(view, &mut dirty);
    }
    let input_context = snapshot_dirty::input_context_state(pane);
    let directory = plan.check_directory.then(|| {
        (
            pane.metadata.current_directory.clone(),
            pane.metadata.current_directory_is_local_uri,
        )
    });
    let was_on_alt_screen = pane.active.is_alternate;
    let old_cols = pane.viewport.cols;
    let primary_reset_epoch_before = pane.primary_screen().scrollback_reset_epoch;
    // Resize and image placement preserve the reading position themselves.
    let preserve_reading = !was_on_alt_screen
        && dirty_scope != SnapshotDirtyScope::None
        && matches!(
            plan.scrollback,
            ScrollbackPreparation::Preserve | ScrollbackPreparation::Archive
        );
    let reading_positions = if preserve_reading {
        snapshot_dirty::ReadingAnchors::capture(pane, views)
    } else {
        snapshot_dirty::ReadingAnchors::None
    };
    ActionBaseline {
        grid,
        dirty,
        dirty_scope,
        search_scope,
        input_context,
        trusted_prompt_before,
        directory,
        reading_positions,
        primary_reset_epoch_before,
        was_on_alt_screen,
        old_cols,
    }
}

pub(crate) fn run_planned_action(
    access: &mut TerminalAccess<'_, '_>,
    plan: ActionPlan,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    apply_fn: impl FnOnce(
        &mut TerminalAccess<'_, '_>,
        &mut SnapshotDirtyScope,
        &mut TerminalEffects,
    ) -> dispatch::PendingApplication,
) -> dispatch::PendingApplication {
    let mut baseline = {
        let (pane, views) = access.parts();
        if matches!(
            plan.scrollback,
            ScrollbackPreparation::Resize | ScrollbackPreparation::Archive
        ) {
            pane.settle_scrollback_with_views(views);
        }
        let mut baseline = begin_action(pane, views, &plan, trusted_prompt_before);
        if plan.clear_history {
            let completed_rows = screen::completed_block_rendered_rows_len(&pane.active);
            let first_active_row = screen::active_block_document_base(&pane.active);
            let grid_len = pane.active.grid.rows.len();
            let first_visible =
                screen::screen_viewport(&pane.active, &pane.viewport).top_index(grid_len) as u64;
            for view in views.iter_mut() {
                view.apply_clear_history(completed_rows, first_active_row, first_visible);
                view.search.invalidate();
                view.snapshot.mark_all();
            }
            screen::clear_command_history_blocks(&mut pane.active, &pane.viewport);
            pane.sync_view_tracking(views);
            baseline.reading_positions = snapshot_dirty::ReadingAnchors::None;
        }
        if !plan.preserve_grapheme {
            pane.active.grapheme_continuation = false;
        }
        baseline
    };
    let pending = apply_fn(access, &mut baseline.dirty_scope, effects);
    if matches!(pending, dispatch::PendingApplication::Offload(_)) {
        baseline.dirty_scope = SnapshotDirtyScope::None;
        baseline.search_scope = SearchDirtyScope::None;
    }
    let (pane, views) = access.parts();
    finish_action(pane, views, baseline, effects);
    pending
}

pub(crate) fn run_pane_action(
    access: &mut TerminalAccess<'_, '_>,
    plan: ActionPlan,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    apply_fn: impl FnOnce(
        &mut PaneCore,
        &mut [ClientView],
        &mut SnapshotDirtyScope,
        &mut TerminalEffects,
    ) -> dispatch::PendingApplication,
) -> dispatch::PendingApplication {
    run_planned_action(
        access,
        plan,
        effects,
        trusted_prompt_before,
        |access, dirty_scope, effects| {
            let (pane, views) = access.parts();
            apply_fn(pane, views, dirty_scope, effects)
        },
    )
}

fn apply_basic(
    access: &mut TerminalAccess<'_, '_>,
    action: dispatch::BasicAction<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> dispatch::PendingApplication {
    let plan = {
        let pane = access.pane();
        basic_action_plan(&action, &pane.active, &pane.viewport)
    };
    trace!("Classified action: Basic({action:?})");
    run_pane_action(
        access,
        plan,
        effects,
        trusted_prompt_before,
        |pane, _views, _dirty_scope, effects| {
            let preserve_top_origin_scrollback = !pane.active.is_alternate;
            let legacy_emoji_compatibility = emoji_policy(pane);
            dispatch::apply_basic_action(
                action,
                &mut pane.active,
                &pane.viewport,
                pane.modes.insert_mode,
                pane.modes.newline_mode,
                &mut effects.bell,
                preserve_top_origin_scrollback,
                legacy_emoji_compatibility,
                pane.modes.grapheme_mode,
                pane.ambiguous_width,
            );
            dispatch::PendingApplication::None
        },
    )
}

fn apply_vt52(
    access: &mut TerminalAccess<'_, '_>,
    action: dispatch::Vt52Action<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> dispatch::PendingApplication {
    let snapshot = match action {
        dispatch::Vt52Action::AwaitCursorColumn => SnapshotDirtyScope::None,
        dispatch::Vt52Action::CursorPosition {
            trailing_ascii: [], ..
        } => SnapshotDirtyScope::CursorRows,
        _ => SnapshotDirtyScope::All,
    };
    run_pane_action(
        access,
        ActionPlan::new(
            ScrollbackPreparation::Preserve,
            snapshot,
            SearchDirtyScope::Snapshot,
        ),
        effects,
        trusted_prompt_before,
        |pane, _views, _dirty_scope, _effects| {
            let preserve_top_origin_scrollback = !pane.active.is_alternate;
            dispatch::apply_vt52_action(
                action,
                &mut pane.active,
                &pane.viewport,
                pane.modes.insert_mode,
                preserve_top_origin_scrollback,
            );
            dispatch::PendingApplication::None
        },
    )
}

fn osc_action_plan(action: &dispatch::OscAction<'_>) -> ActionPlan {
    use dispatch::OscAction;

    let mut plan = ActionPlan {
        check_directory: true,
        ..ActionPlan::new(
            ScrollbackPreparation::Preserve,
            SnapshotDirtyScope::All,
            SearchDirtyScope::Snapshot,
        )
    };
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
        OscAction::Shell(_) => unreachable!("shell markers handled above"),
    }
    plan
}

fn apply_osc(
    access: &mut TerminalAccess<'_, '_>,
    action: dispatch::OscAction<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    pending_osc: Option<&crate::osc::PendingOscGuard>,
) -> dispatch::PendingApplication {
    use dispatch::OscAction;

    if let OscAction::Shell(action) = action {
        match action {
            shell_integration::ShellAction::Ready(marker) => {
                if pending_osc
                    .and_then(|guard| guard.shell.as_deref())
                    .is_none_or(|revision| revision.accepts_marker(access.pane(), &marker))
                {
                    let (pane, views) = access.parts();
                    apply_shell_action(pane, views, marker, effects, trusted_prompt_before);
                }
            }
            shell_integration::ShellAction::Decode(metadata) => {
                let captured;
                let revision = match pending_osc.and_then(|guard| guard.shell.as_deref()) {
                    Some(revision) => {
                        if !metadata.is_current(access.pane(), revision) {
                            return dispatch::PendingApplication::None;
                        }
                        revision
                    }
                    None => {
                        captured = VscodeMetadataRevision::capture(access.pane());
                        &captured
                    }
                };
                let marker = access.without_lock(|| metadata.decode());
                let (pane, views) = access.parts();
                apply_decoded_shell_action(pane, views, revision, marker, effects);
            }
        }
        return dispatch::PendingApplication::None;
    }

    let plan = osc_action_plan(&action);
    run_planned_action(
        access,
        plan,
        effects,
        trusted_prompt_before,
        |access, _dirty_scope, effects| match action {
            OscAction::ItermGraphics(data) => {
                graphics::handle_iterm_graphics(data.payload(), access, effects)
            }
            other => dispatch::apply_osc_action(other, access, effects, pending_osc),
        },
    )
}

fn apply_apc(
    access: &mut TerminalAccess<'_, '_>,
    data: &[u8],
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> dispatch::PendingApplication {
    if let Some(payload) = data.strip_prefix(b"25a1;") {
        return run_pane_action(
            access,
            ActionPlan::new(
                ScrollbackPreparation::Preserve,
                SnapshotDirtyScope::All,
                SearchDirtyScope::Snapshot,
            ),
            effects,
            trusted_prompt_before,
            |pane, _views, dirty_scope, effects| {
                let before = pane.protocol.drcs.render_generation();
                crate::glyph::handle(payload, pane, &mut effects.host_bytes);
                if pane.protocol.drcs.render_generation() == before {
                    *dirty_scope = SnapshotDirtyScope::None;
                }
                dispatch::PendingApplication::None
            },
        );
    }
    run_planned_action(
        access,
        ActionPlan::new(
            ScrollbackPreparation::Graphics,
            SnapshotDirtyScope::All,
            SearchDirtyScope::Snapshot,
        ),
        effects,
        trusted_prompt_before,
        |access, _dirty_scope, effects| graphics::handle_kitty_graphics(data, access, effects),
    )
}

fn apply_decoded_shell_action(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    revision: &shell_integration::VscodeMetadataRevision,
    marker: shell_integration::ShellMarker<'static>,
    effects: &mut TerminalEffects,
) {
    if revision.accepts_marker(pane, &marker) {
        let trusted_prompt_before = pane.trusted_shell_prompt();
        apply_shell_action(pane, views, marker, effects, trusted_prompt_before);
    }
}

fn apply_shell_action(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    marker: shell_integration::ShellMarker<'_>,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) {
    use shell_integration::ShellIntegrationAction;
    use shell_integration::ShellMarker;

    use crate::prompt::trust::MarkerObservation;

    let transition = shell_integration::advance(pane, &marker);
    let archive = matches!(
        marker,
        ShellMarker::Lifecycle {
            action: ShellIntegrationAction::PromptStart,
            ..
        }
    ) && matches!(transition.observation, MarkerObservation::Apply);
    if archive {
        pane.settle_scrollback_with_views(views);
    }
    let mut plan = ActionPlan {
        check_directory: matches!(marker, ShellMarker::SetDirectory(_)),
        ..ActionPlan::new(
            match marker {
                _ if archive => ScrollbackPreparation::Archive,
                ShellMarker::Lifecycle { .. } => ScrollbackPreparation::Preserve,
                _ => ScrollbackPreparation::Unchanged,
            },
            SnapshotDirtyScope::All,
            SearchDirtyScope::Snapshot,
        )
    };
    if matches!(transition.observation, MarkerObservation::Ignore) {
        if transition.right_prompt.is_none() {
            return;
        }
        plan.snapshot = SnapshotDirtyScope::None;
        plan.search = SearchDirtyScope::None;
    }
    let mut baseline = begin_action(pane, views, &plan, trusted_prompt_before);
    if !matches!(
        transition.observation,
        MarkerObservation::Ignore | MarkerObservation::ArchivedFinish { .. }
    ) {
        pane.active.grapheme_continuation = false;
    }
    let hint = shell_integration::apply_transition(pane, views, marker, transition, effects);
    baseline.dirty_scope = hint.snapshot;
    baseline.search_scope = hint.search;
    finish_action(pane, views, baseline, effects);
}

fn finish_action(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    mut baseline: ActionBaseline,
    effects: &mut TerminalEffects,
) {
    if pane.primary_screen().scrollback_reset_epoch != baseline.primary_reset_epoch_before {
        for view in views.iter_mut() {
            view.on_scrollback_reset();
        }
    }
    // This action may release the lock before the batch ends.
    let geometry_changed = baseline
        .grid
        .is_some_and(|before| pane.grid_shape() != before);
    if geometry_changed {
        let cols_changed = pane.viewport.cols != baseline.old_cols;
        pane.on_geometry_changed_with_views(views, cols_changed);
    } else {
        baseline.reading_positions.restore(pane, views);
    }
    if std::mem::take(&mut pane.active.switched_or_reset) {
        pane.images.screen_epoch = pane.images.screen_epoch.wrapping_add(1);
    }
    if pane.active.is_alternate != baseline.was_on_alt_screen {
        let entered_alt = pane.active.is_alternate;
        crate::osc::pointer::select(&mut pane.modes, entered_alt);
        pane.stash.grid.edits.mutated_rows.clear();
        for (index, view) in views.iter_mut().enumerate() {
            let pre_action_reading = entered_alt
                .then(|| baseline.reading_positions.take_position_for(index))
                .flatten();
            view.on_screen_switched(pane, entered_alt, pre_action_reading);
        }
        pane.sync_view_tracking(views);
        pane.shell_prompt_trust.reset_prompt_for_screen_switch();
        pane.metadata.shell_revision += 1;
        pane.metadata.right_prompt = Default::default();
    }
    if pane.modes.synchronized_update_since.is_none() && pane.synchronized_scene.is_some() {
        pane.clear_synchronized_scene_with_views(views);
    }
    snapshot_dirty::reconcile_after_action(
        pane,
        views,
        baseline.dirty,
        baseline.dirty_scope,
        baseline.search_scope,
    );
    pane.kitty_keyboard
        .set_alternate_screen(pane.active.is_alternate);
    if snapshot_dirty::input_context_state(pane) != baseline.input_context
        || pane.trusted_shell_prompt() != baseline.trusted_prompt_before
        || baseline.directory.is_some_and(|(path, local_uri)| {
            path.as_deref().map(std::path::Path::as_os_str)
                != pane
                    .metadata
                    .current_directory
                    .as_deref()
                    .map(std::path::Path::as_os_str)
                || local_uri != pane.metadata.current_directory_is_local_uri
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
        let revision = VscodeMetadataRevision::capture(&term.inner.pane);
        term.process(update);
        let decoded = metadata.decode();
        assert!(matches!(decoded, ShellMarker::SetCommandLine(_)));
        let (pane, views) = term.inner.split_mut();
        apply_decoded_shell_action(pane, views, &revision, decoded, &mut term.effects);

        let prompt = term.pane.metadata.current_prompt_row.unwrap();
        assert_eq!(
            term.pane
                .metadata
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
        let revision = VscodeMetadataRevision::capture(&term.inner.pane);
        term.process(update);
        let expected = term.pane.metadata.current_directory.clone().unwrap();
        let local_uri = term.pane.metadata.current_directory_is_local_uri;
        let decoded = metadata.decode();
        assert!(matches!(decoded, ShellMarker::SetDirectory(_)));
        let (pane, views) = term.inner.split_mut();
        apply_decoded_shell_action(pane, views, &revision, decoded, &mut term.effects);

        assert_eq!(term.pane.metadata.current_directory, Some(expected));
        assert_eq!(term.pane.metadata.current_directory_is_local_uri, local_uri);
    }
}

#[test]
fn off_lock_vscode_directory_checks_the_metadata_instance_and_path() {
    let root = if cfg!(windows) { "C:/" } else { "/" };
    let new_directory: std::sync::Arc<std::path::Path> =
        std::path::PathBuf::from(format!("{root}new")).into();
    let packet = format!("633;P;Cwd={root}{}", "\\x61".repeat(1200));
    for replace in [false, true] {
        let mut term = TestTerm::new_80x24();
        if replace {
            term.pane.metadata.current_directory = Some(new_directory.clone());
        }
        let Some(shell_integration::ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected directory metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner.pane);
        assert!(metadata.is_current(&term.inner.pane, &revision));
        let decoded = metadata.decode();
        assert!(matches!(
            decoded,
            shell_integration::ShellMarker::SetDirectory(_)
        ));

        if replace {
            term.pane.metadata = Default::default();
        }
        term.pane.metadata.current_directory = Some(new_directory.clone());
        let (pane, views) = term.inner.split_mut();
        apply_decoded_shell_action(pane, views, &revision, decoded, &mut term.effects);
        assert_eq!(
            term.pane.metadata.current_directory.as_ref(),
            Some(&new_directory)
        );
    }
}

#[test]
fn off_lock_vscode_command_checks_the_metadata_instance_and_prompt_entry() {
    let packet = format!("633;E;{}", "\\x61".repeat(1200));
    for replace in [false, true] {
        let mut term = TestTerm::new_80x24();
        term.pane.metadata.current_prompt_row = Some(0);
        let mut command = crate::CommandMeta::new();
        command.untrusted_command_line = Some(
            if replace {
                "new command"
            } else {
                "previous command"
            }
            .into(),
        );
        term.pane.metadata.command_metas.insert(0, command.clone());
        let Some(shell_integration::ShellAction::Decode(metadata)) =
            shell_integration::classify_shell_marker(packet.as_bytes())
        else {
            panic!("expected command-line metadata to decode off-lock");
        };
        let revision = VscodeMetadataRevision::capture(&term.inner.pane);
        assert!(metadata.is_current(&term.inner.pane, &revision));
        let decoded = metadata.decode();
        assert!(matches!(
            decoded,
            shell_integration::ShellMarker::SetCommandLine(_)
        ));

        if replace {
            term.pane.metadata = Default::default();
            term.pane.metadata.current_prompt_row = Some(0);
        }
        command.untrusted_command_line = Some("new command".into());
        term.pane.metadata.command_metas.insert(0, command);
        let (pane, views) = term.inner.split_mut();
        apply_decoded_shell_action(pane, views, &revision, decoded, &mut term.effects);
        assert_eq!(
            term.pane.metadata.command_metas[&0]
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
    let prompt = term.pane.metadata.current_prompt_row.unwrap();
    let mut access = TerminalAccess::Exclusive(&mut term.inner);
    let mut effects = TerminalEffects::default();
    for _ in 0..2 {
        let _ = apply(&mut access, Action::Execute(b'\n'), &mut effects, None);
    }
    assert!(access.pane().active.grid.total_popped as u64 > prompt);
    assert!(access.pane().metadata.command_metas.get(&prompt).is_some());

    let action = Action::OscDispatch(b"1337;File=:YQ==", vtepp::OscTerminator::Bell);
    let pending = apply(&mut access, action, &mut effects, None);
    assert!(access.pane().metadata.command_metas.get(&prompt).is_none());
    crate::offload::run_pending_inline(&mut access, pending, &mut effects);
    assert_eq!(effects.iterm_downloads[0].bytes, b"a");
}

#[cfg(test)]
#[test]
fn transfer_and_clipboard_actions_preserve_user_scrolling_with_an_image() {
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.process(&b"line\r\n".repeat(12));
    term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=9,C=1,q=2;/wAA/w==\x1b\\");
    assert!(term.pane.active.images.has_placements());
    term.pane.protocol.feature_permissions.clipboard.write = config41::PermissionPolicy::Allow;
    term.process(b"\x1b]5522;type=write\x07");

    for data in [
        b"5113;id=test;ac=send;q=2".as_slice(),
        b"5522;type=wdata:mime=dGV4dC9wbGFpbg==;YWJj",
        b"52;c;YWJj",
    ] {
        term.set_viewport_offset(2);
        let osc = dispatch::OscAction::Standard(data, vtepp::OscTerminator::Bell);
        let plan = osc_action_plan(&osc);
        let trusted = term.trusted_shell_prompt();
        let baseline = {
            let (pane, views) = term.inner.split_mut();
            begin_action(pane, views, &plan, trusted)
        };
        let mut access = TerminalAccess::Exclusive(&mut term.inner);
        dispatch::apply_osc_action(osc, &mut access, &mut term.effects, None);

        // Model a scroll between capturing the baseline and reconciling the
        // action.
        term.set_viewport_offset(5);
        let (pane, views) = term.inner.split_mut();
        finish_action(pane, views, baseline, &mut term.effects);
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

    let status = term.pane.active.status_line.as_ref().unwrap();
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
        term.pane.metadata.current_directory.as_deref(),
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
    pane: &mut PaneCore,
    views: &mut [ClientView],
    status_line: bool,
    count: u16,
    effects: &mut TerminalEffects,
) {
    let plan = if status_line && screen::status_line_selected(&pane.active) {
        ActionPlan::csi(SnapshotDirtyScope::CursorRows, SearchDirtyScope::None)
    } else if !status_line && !screen::status_line_selected(&pane.active) {
        ActionPlan::csi(
            SnapshotDirtyScope::All,
            pane_search_rows(&pane.active, &pane.viewport),
        )
    } else {
        // A host settings change between slices can change which display is
        // selected. Keep repeating on the target captured by the original CSI.
        ActionPlan::csi(SnapshotDirtyScope::All, SearchDirtyScope::Snapshot)
    };
    let baseline = begin_action(pane, views, &plan, pane.trusted_shell_prompt());
    crate::parser::apply_repeat(
        crate::control::ControlState::new(pane, views),
        status_line,
        count,
    );
    finish_action(pane, views, baseline, effects);
}
