use std::time::Duration;

use clip41::Clipboard;
use clip41::ClipboardKind;
use config41::ColorPalette;
use config41::FeaturePermissions;
use config41::StatusLineMode;
use config41::TerminalLimits;
use terminal41::PaneCore;
use terminal41::PaneSession;
use terminal41::SearchResults;
use terminal41::StatusDisplayKind;
use terminal41::TermSnapshot;
use terminal41::Terminal;
use terminal41::TerminalProcessor;
use terminal41::selection;
use terminal41::selection::Selection;
use terminal41::selection::SelectionMode;
use terminal41::selection::SelectionPoint;
use terminal41::settings::RuntimeSettings;
use terminal41::view::SearchAction;
use utils41::Instant;

fn new_pane(
    cols: u32,
    rows: u32,
    scrollback_limit: u32,
) -> PaneCore {
    PaneCore::with_clipboard(
        cols,
        rows,
        scrollback_limit,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    )
}

fn new_session(
    cols: u32,
    rows: u32,
    scrollback_limit: u32,
) -> PaneSession {
    PaneSession::new(new_pane(cols, rows, scrollback_limit))
}

fn row_text(
    snap: &TermSnapshot,
    row: usize,
) -> String {
    snap.rows[row].cells.concat()
}

fn row_id_at(
    pane: &PaneCore,
    offset: u32,
    viewport_row: usize,
) -> u64 {
    selection::rendered_document_row_at_viewport_row(
        pane.active(),
        pane.viewport(),
        offset,
        viewport_row as u32,
    )
    .expect("rendered document row")
}

fn snapshot_lines(snap: &TermSnapshot) -> Vec<String> {
    snap.rows
        .iter()
        .map(|row| row.cells.concat().trim_end().to_owned())
        .collect()
}

fn snapshot_has_selected_cells(snap: &TermSnapshot) -> bool {
    snap.rows
        .iter()
        .any(|row| row.selected.iter().any(|&flag| flag))
}

fn search_match_count(snap: &TermSnapshot) -> usize {
    match snap.search.as_ref().expect("active search").results {
        SearchResults::Matches { count, .. } => count,
        other => panic!("expected SearchResults::Matches, got {other:?}"),
    }
}

fn make_selection(
    anchor: SelectionPoint,
    head: SelectionPoint,
    mode: SelectionMode,
) -> Selection {
    Selection {
        anchor,
        head,
        mode,
        origin: anchor,
    }
}

fn runtime_settings_with_status<'a>(
    palette: &'a ColorPalette,
    permissions: &'a FeaturePermissions,
    status_display: StatusDisplayKind,
    scrollback_lines: u32,
) -> RuntimeSettings<'a> {
    RuntimeSettings {
        kitty_cursor_movement: Default::default(),
        sgr_pixel_origin: Default::default(),
        default_pointer: cursor_icon::CursorIcon::Text,
        grabbed_pointer: cursor_icon::CursorIcon::Default,
        allow_shift_escape: true,
        cursor_style: Default::default(),
        emoji: Default::default(),
        s8c1t: Default::default(),
        status_display,
        scrollback_lines,
        permissions,
        limits: TerminalLimits::default(),
        palette,
    }
}

#[test]
fn two_views_scroll_independently_and_keep_reading_anchor_on_live_output() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();

    for i in 0..20 {
        let line = format!("line-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let live_view = session.attach_view();
    let history_view = session.attach_view();

    assert_eq!(session.viewport_offset(live_view), Some(0));
    assert_eq!(session.viewport_offset(history_view), Some(0));

    let scrolled = session.scroll_viewport_up(history_view, 8).unwrap();
    assert_eq!(scrolled, 8);
    assert_eq!(session.viewport_offset(live_view), Some(0));
    assert_eq!(session.viewport_offset(history_view), Some(8));

    let snap_live_before = session.snapshot_terminal(live_view).unwrap();
    let snap_hist_before = session.snapshot_terminal(history_view).unwrap();
    let pinned_top = row_text(&snap_hist_before, 0);
    assert_ne!(row_text(&snap_live_before, 0), pinned_top);

    for i in 20..25 {
        let line = format!("line-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    assert_eq!(session.viewport_offset(live_view), Some(0));
    assert_eq!(session.viewport_offset(history_view), Some(13));

    let snap_live_after = session.snapshot_terminal(live_view).unwrap();
    let snap_hist_after = session.snapshot_terminal(history_view).unwrap();
    assert!(
        snap_live_after
            .rows
            .iter()
            .any(|row| row.cells.concat().starts_with("line-24"))
    );
    assert_eq!(row_text(&snap_hist_after, 0), pinned_top);
}

#[test]
fn two_views_maintain_independent_selections_and_search_highlights() {
    let mut session = new_session(30, 6, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"alpha one\r\nbeta two\r\ngamma alpha\r\n");

    let view_a = session.attach_view();
    let view_b = session.attach_view();

    let sel_a =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word);
    let sel_b =
        selection::start_document_selection(session.pane().active(), 1, 5, SelectionMode::Word);
    assert!(session.set_selection(view_a, sel_a));
    assert!(session.set_selection(view_b, sel_b));

    session.update_search(view_a, SearchAction::Open);
    session.update_search(view_a, SearchAction::Append("alpha"));
    session.update_search(view_b, SearchAction::Open);
    session.update_search(view_b, SearchAction::Append("beta"));

    let snap_a = session.snapshot_terminal(view_a).unwrap();
    let snap_b = session.snapshot_terminal(view_b).unwrap();

    assert!(snap_a.rows[0].selected[0]);
    assert!(!snap_a.rows[1].selected[5]);
    assert!(!snap_b.rows[0].selected[0]);
    assert!(snap_b.rows[1].selected[5]);

    assert_eq!(snap_a.search.as_ref().unwrap().query, "alpha");
    assert_eq!(search_match_count(&snap_a), 2);
    assert_eq!(snap_b.search.as_ref().unwrap().query, "beta");
    assert_eq!(search_match_count(&snap_b), 1);

    // Overwriting only row 0 clears view_a's selection but preserves view_b's.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1HXXXXX");
    assert!(!session.view(view_a).unwrap().has_selection());
    assert!(session.view(view_b).unwrap().has_selection());

    assert!(session.copy_selection(view_b, ClipboardKind::Clipboard));
    assert_eq!(
        session
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("two")
    );
}

#[test]
fn two_views_maintain_independent_sticky_prompts_and_client_grid_sizes() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();

    processor.process_bytes_into_session(&mut session, b"\x1b]133;A\x07$ cmd1\x1b]133;B\x07\r\n");
    for i in 0..8 {
        let line = format!("out1-{i}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]133;D;0\x07\x1b]133;A\x07$ cmd2\x1b]133;B\x07\r\n",
    );
    for i in 0..8 {
        let line = format!("out2-{i}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let view_bottom = session.attach_view_with_grid_size(20, 4);
    let view_scrolled = session.attach_view_with_grid_size(40, 12);
    assert_eq!(
        session.view(view_bottom).unwrap().client_grid_size(),
        (20, 4)
    );
    assert_eq!(
        session.view(view_scrolled).unwrap().client_grid_size(),
        (40, 12)
    );

    session.scroll_viewport_up(view_scrolled, 10);

    let snap_bottom = session.snapshot_terminal(view_bottom).unwrap();
    let snap_scrolled = session.snapshot_terminal(view_scrolled).unwrap();

    let sticky_bottom = snap_bottom
        .visuals
        .sticky_prompt
        .as_ref()
        .expect("bottom view should pin cmd2");
    let sticky_scrolled = snap_scrolled
        .visuals
        .sticky_prompt
        .as_ref()
        .expect("scrolled view should pin cmd1");
    assert!(sticky_bottom.cells.concat().contains("$ cmd2"));
    assert!(sticky_scrolled.cells.concat().contains("$ cmd1"));

    // Updating one view's client_grid_size does not resize the canonical pane.
    assert!(session.set_client_grid_size(view_scrolled, 80, 24));
    assert_eq!(
        session.view(view_scrolled).unwrap().client_grid_size(),
        (80, 24)
    );
    assert_eq!(session.pane().viewport().cols, 20);
    assert_eq!(session.pane().viewport().rows, 4);
}

#[test]
fn pane_resets_trims_alt_screen_and_resize_push_to_all_views() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..20 {
        let line = format!("row-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 10);
    session.scroll_viewport_up(v2, 4);

    // Entering alt screen reports effective offset 0, then exiting restores
    // each view's primary scrollback offset.
    processor.process_bytes_into_session(&mut session, b"\x1b[?1049hALT");
    assert_eq!(session.viewport_offset(v1), Some(0));
    assert_eq!(session.viewport_offset(v2), Some(0));
    processor.process_bytes_into_session(&mut session, b"\x1b[?1049l");
    assert_eq!(session.viewport_offset(v1), Some(10));
    assert_eq!(session.viewport_offset(v2), Some(4));

    // CSI 3 J resets scrollback offsets on all attached views.
    processor.process_bytes_into_session(&mut session, b"\x1b[3J");
    assert_eq!(session.viewport_offset(v1), Some(0));
    assert_eq!(session.viewport_offset(v2), Some(0));

    // Refill, select on both views, and verify column resize clears selections
    // across every view.
    for i in 0..10 {
        let line = format!("next-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }
    let sel =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word);
    session.set_selection(v1, sel.clone());
    session.set_selection(v2, sel);
    session.resize(15, 4);
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn terminal_into_session_preserves_state_and_supports_additional_views() {
    let mut term = Terminal::with_clipboard(
        20,
        4,
        200,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut processor = TerminalProcessor::new();
    for i in 0..12 {
        let line = format!("item-{i:02}\r\n");
        processor.process_bytes(&mut term, line.as_bytes());
    }
    assert_eq!(term.scroll_viewport_up(5), 5);
    let sel = selection::start_document_selection(term.pane().active(), 0, 0, SelectionMode::Word);
    term.set_selection(sel);
    let snap_before = terminal41::snapshot_terminal(&mut term);

    let (mut session, first_view) = term.into_session();
    assert_eq!(session.view_count(), 1);
    assert_eq!(session.viewport_offset(first_view), Some(5));
    assert!(session.view(first_view).unwrap().has_selection());
    assert!(session.matches_render_snapshot(first_view, &snap_before));

    let second_view = session.attach_view();
    assert_eq!(session.view_count(), 2);
    assert_eq!(session.viewport_offset(second_view), Some(0));
    assert!(!session.matches_render_snapshot(second_view, &snap_before));

    // Detaching the second view restores single-view cell_watch tracking.
    assert!(session.detach_view(second_view));
    assert!(!session.detach_view(second_view));
    assert_eq!(session.view_count(), 1);
    assert!(session.view(first_view).unwrap().has_selection());
}

#[test]
fn synchronized_update_scene_is_isolated_per_view_and_handles_mid_bsu_attach() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..12 {
        let line = format!("row-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let live_view = session.attach_view();
    let scrolled_view = session.attach_view();
    session.scroll_viewport_up(scrolled_view, 6);
    let scrolled_top_id = row_id_at(session.pane(), 6, 0);
    let sel = selection::start_document_selection(
        session.pane().active(),
        scrolled_top_id,
        0,
        SelectionMode::Word,
    );
    session.set_selection(scrolled_view, sel);

    let pre_live = session.snapshot_terminal(live_view).unwrap();
    let pre_scrolled = session.snapshot_terminal(scrolled_view).unwrap();
    assert!(snapshot_has_selected_cells(&pre_scrolled));
    assert!(!snapshot_has_selected_cells(&pre_live));

    // Begin synchronized update and mutate the screen heavily inside it.
    processor.process_bytes_into_session(&mut session, b"\x1b[?2026h\x1b[2J\x1b[HINSIDE-BSU");

    // Both existing views freeze their own pre-BSU scenes.
    let bsu_live = session.snapshot_terminal(live_view).unwrap();
    let bsu_scrolled = session.snapshot_terminal(scrolled_view).unwrap();
    assert!(bsu_live.synchronized_update_active);
    assert!(bsu_scrolled.synchronized_update_active);
    let frozen_live = bsu_live
        .synchronized_scene
        .as_ref()
        .expect("live frozen scene");
    let frozen_scrolled = bsu_scrolled
        .synchronized_scene
        .as_ref()
        .expect("scrolled frozen scene");
    assert_eq!(
        snapshot_lines(&frozen_live.snapshot),
        snapshot_lines(&pre_live)
    );
    assert_eq!(
        snapshot_lines(&frozen_scrolled.snapshot),
        snapshot_lines(&pre_scrolled)
    );
    assert!(snapshot_has_selected_cells(&frozen_scrolled.snapshot));
    assert!(!snapshot_has_selected_cells(&frozen_live.snapshot));

    // A brand-new view attaching mid-BSU receives the neutral pre-BSU fallback.
    let mid_bsu_view = session.attach_view();
    let bsu_new = session.snapshot_terminal(mid_bsu_view).unwrap();
    let frozen_new = bsu_new
        .synchronized_scene
        .as_ref()
        .expect("neutral frozen scene");
    assert_eq!(
        snapshot_lines(&frozen_new.snapshot),
        snapshot_lines(&pre_live)
    );
    assert!(!snapshot_has_selected_cells(&frozen_new.snapshot));

    // Watchdog expiry drops synchronized scenes across all attached views.
    let later = Instant::now() + Duration::from_secs(5);
    assert!(!session.expire_synchronized_update(later));
    let after = session.snapshot_at(live_view, later).unwrap();
    assert!(!after.synchronized_update_active);
    assert!(after.synchronized_scene.is_none());
    assert!(row_text(&after, 0).starts_with("INSIDE-BSU"));
}

#[test]
fn consecutive_synchronized_updates_use_distinct_reset_generations() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    let view = session.attach_view();

    processor.process_bytes_into_session(&mut session, b"first\x1b[?2026hmid1");
    let snap1 = session.snapshot_terminal(view).unwrap();
    let scene1 = snap1.synchronized_scene.as_ref().unwrap().snapshot.clone();
    processor.process_bytes_into_session(&mut session, b"\x1b[?2026l");

    processor.process_bytes_into_session(&mut session, b"\x1b[2J\x1b[Hsecond\x1b[?2026hmid2");
    let snap2 = session.snapshot_terminal(view).unwrap();
    let scene2 = snap2.synchronized_scene.as_ref().unwrap().snapshot.clone();
    assert_ne!(scene1.generation, scene2.generation);
    assert!(row_text(&scene1, 0).starts_with("first"));
    assert!(row_text(&scene2, 0).starts_with("second"));

    processor.process_bytes_into_session(&mut session, b"\x1b[?2026l");
    let after = session.snapshot_terminal(view).unwrap();
    assert!(!after.synchronized_update_active);
    assert!(after.synchronized_scene.is_none());
}

#[test]
fn consecutive_width_changes_beyond_sixteen_preserve_reading_anchor_for_all_views() {
    let mut session = new_session(20, 4, 400);
    let mut processor = TerminalProcessor::new();
    for i in 0..40 {
        let line = format!("row-{i:02}-abcdefghijkl\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 20);
    session.scroll_viewport_up(v2, 8);
    let top1 = row_text(&session.snapshot_terminal(v1).unwrap(), 0);
    let top2 = row_text(&session.snapshot_terminal(v2).unwrap(), 0);

    for i in 0..24 {
        let cols = if i % 2 == 0 { 12 } else { 20 };
        session.resize(cols, 4);
    }

    assert_eq!(
        row_text(&session.snapshot_terminal(v1).unwrap(), 0).trim_end(),
        top1.trim_end()
    );
    assert_eq!(
        row_text(&session.snapshot_terminal(v2).unwrap(), 0).trim_end(),
        top2.trim_end()
    );
}

#[test]
fn height_growth_reaching_live_bottom_makes_view_follow_later_output() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..6 {
        let line = format!("line-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 2);
    assert_eq!(session.viewport_offset(v1), Some(2));
    assert_eq!(session.viewport_offset(v2), Some(0));

    // Grow tall enough that all history fits on screen (offset hits 0).
    session.resize(20, 12);
    assert_eq!(session.viewport_offset(v1), Some(0));

    // Shrink back and emit new output; view should stay at live bottom.
    session.resize(20, 4);
    for i in 6..12 {
        let line = format!("line-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }
    assert_eq!(session.viewport_offset(v1), Some(0));
    assert_eq!(session.viewport_offset(v2), Some(0));
}

#[test]
fn leaving_mode_47_alt_screen_preserves_primary_reading_anchor_for_all_views() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..20 {
        let line = format!("prim-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 10);
    session.scroll_viewport_up(v2, 5);
    let top1 = row_text(&session.snapshot_terminal(v1).unwrap(), 0);
    let top2 = row_text(&session.snapshot_terminal(v2).unwrap(), 0);

    // Enter mode 47 alt screen, resize while on alt screen, then exit mode 47.
    processor.process_bytes_into_session(&mut session, b"\x1b[?47hALT-SCREEN");
    session.resize(20, 6);
    processor.process_bytes_into_session(&mut session, b"\x1b[?47l");

    assert_eq!(
        row_text(&session.snapshot_terminal(v1).unwrap(), 0).trim_end(),
        top1.trim_end()
    );
    assert_eq!(
        row_text(&session.snapshot_terminal(v2).unwrap(), 0).trim_end(),
        top2.trim_end()
    );
}

#[test]
fn command_block_archive_and_clear_history_rebase_selections_across_all_views() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();

    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]133;A\x07$ first\x1b]133;B\x07\r\nalpha\r\n\x1b]133;D;0\x07",
    );
    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel_alpha =
        selection::start_document_selection(session.pane().active(), 1, 0, SelectionMode::Word);
    session.set_selection(v1, sel_alpha.clone());
    session.set_selection(v2, sel_alpha);

    // Start a second command block: "alpha" moves into the archive and both
    // views keep selecting "alpha".
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]133;A\x07$ second\x1b]133;B\x07\r\nbeta\r\n",
    );
    for v in [v1, v2] {
        assert!(session.view(v).unwrap().has_selection());
        session.copy_selection(v, ClipboardKind::Clipboard);
        assert_eq!(
            session
                .pane()
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("alpha")
        );
    }

    // Select "beta" on v2 (active block) while v1 still selects "alpha"
    // (archived block). CSI 3 J clears v1's archived selection and rebases v2's
    // active selection.
    let snap = session.snapshot_terminal(v2).unwrap();
    let beta_viewport_row = snap
        .rows
        .iter()
        .position(|row| row.cells.concat().starts_with("beta"))
        .expect("beta row");
    let beta_row_id = row_id_at(session.pane(), 0, beta_viewport_row);
    let sel_beta = selection::start_document_selection(
        session.pane().active(),
        beta_row_id,
        0,
        SelectionMode::Word,
    );
    session.set_selection(v2, sel_beta);
    processor.process_bytes_into_session(&mut session, b"\x1b[3J");

    assert!(!session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
    session.copy_selection(v2, ClipboardKind::Clipboard);
    assert_eq!(
        session
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("beta")
    );
}

#[test]
fn in_place_scroll_clears_only_overlapping_selections_across_disjoint_regions() {
    let mut session = new_session(20, 10, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..10 {
        let line = format!("row-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }
    processor.process_bytes_into_session(&mut session, b"\x1b[H");
    for i in 0..10 {
        let line = format!("\x1b[{};1Hline-{i:02}", i + 1);
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v_top = session.attach_view();
    let v_mid = session.attach_view();
    let v_bot = session.attach_view();
    let sel_top = selection::start_document_selection(
        session.pane().active(),
        row_id_at(session.pane(), 0, 2),
        0,
        SelectionMode::Word,
    );
    let sel_mid = selection::start_document_selection(
        session.pane().active(),
        row_id_at(session.pane(), 0, 5),
        0,
        SelectionMode::Word,
    );
    let sel_bot = selection::start_document_selection(
        session.pane().active(),
        row_id_at(session.pane(), 0, 8),
        0,
        SelectionMode::Word,
    );
    session.set_selection(v_top, sel_top);
    session.set_selection(v_mid, sel_mid);
    session.set_selection(v_bot, sel_bot);

    // Scroll two disjoint in-place regions (rows 2..=4 and rows 8..=10); row 5
    // in the gap is untouched.
    processor.process_bytes_into_session(&mut session, b"\x1b[2;4r\x1b[S\x1b[8;10r\x1b[S");
    assert!(!session.view(v_top).unwrap().has_selection());
    assert!(session.view(v_mid).unwrap().has_selection());
    assert!(!session.view(v_bot).unwrap().has_selection());
}

#[test]
fn double_width_line_narrow_and_block_selection_invalidation() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"\x1b#6abcdef");

    let v_linear = session.attach_view();
    let v_block = session.attach_view();
    // Linear selection on logical columns 0..=1 ("ab").
    session.set_selection(
        v_linear,
        Some(make_selection(
            SelectionPoint { row: 0, col: 0 },
            SelectionPoint { row: 0, col: 1 },
            SelectionMode::Char,
        )),
    );
    // Block selection on visual columns 4..=5 (logical col 2 = 'c', scaled x2).
    session.set_selection(
        v_block,
        Some(make_selection(
            SelectionPoint { row: 0, col: 4 },
            SelectionPoint { row: 0, col: 5 },
            SelectionMode::Block,
        )),
    );

    // Edit logical column 2 ('c' -> 'Z'): must clear block selection (visual
    // cols 4..=5) while preserving linear selection on logical cols 0..=1.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;3HZ");
    assert!(session.view(v_linear).unwrap().has_selection());
    assert!(!session.view(v_block).unwrap().has_selection());
}

#[test]
fn identical_repaint_preserves_selection_while_changed_repaint_clears_it() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"hello world");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word);
    session.set_selection(v1, sel.clone());
    session.set_selection(v2, sel);

    // Repaint identical characters over "hello".
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1Hhello");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());

    // Repaint with a different character.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1Hjello");
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn height_shrink_clears_only_selection_on_erased_sized_text() {
    let mut session = new_session(20, 6, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"keep\r\n\x1b]66;s=3;BIG\x07\r\n\r\n\r\n");

    let v_keep = session.attach_view();
    let v_big = session.attach_view();
    session.set_selection(
        v_keep,
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word),
    );
    session.set_selection(
        v_big,
        Some(make_selection(
            SelectionPoint { row: 1, col: 0 },
            SelectionPoint { row: 1, col: 2 },
            SelectionMode::Char,
        )),
    );

    // Shrink height below 3 rows so the s=3 tall OSC 66 text is erased.
    session.resize(20, 2);
    assert!(session.view(v_keep).unwrap().has_selection());
    assert!(!session.view(v_big).unwrap().has_selection());
}

#[test]
fn large_selection_clears_when_uncaptured_baseline_row_is_edited() {
    // 2,100 editable rows exceed the 2,048-row SelectionRowHashes budget so
    // upper editable rows remain uncaptured.
    let mut session = new_session(4, 2100, 100);
    let mut processor = TerminalProcessor::new();
    let mut init = String::with_capacity(6 * 2100);
    for row in 0..2100 {
        if row + 1 == 2100 {
            init.push_str("AAAA");
        } else {
            init.push_str("AAAA\r\n");
        }
    }
    processor.process_bytes_into_session(&mut session, init.as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let huge = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 2099, col: 3 },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(huge.clone()));
    session.set_selection(v2, Some(huge));

    // Repaint row 0 (an uncaptured upper editable row) with identical text.
    // Ordinary captured rows preserve identical repaints, so clearing proves
    // conservative uncaptured-row invalidation ran on both views.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1HA");
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn wide_selection_hashes_preserve_identical_repaints_and_clear_on_change() {
    // 200 editable rows x 400 cols fits comfortably inside SelectionRowHashes.
    let mut session = new_session(400, 200, 100);
    let mut processor = TerminalProcessor::new();
    let line = format!("{}\r\n", "A".repeat(400));
    let mut init = String::with_capacity(line.len() * 200);
    for row in 0..200 {
        if row + 1 == 200 {
            init.push_str(&"A".repeat(400));
        } else {
            init.push_str(&line);
        }
    }
    processor.process_bytes_into_session(&mut session, init.as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let huge = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 199, col: 399 },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(huge.clone()));
    session.set_selection(v2, Some(huge));

    processor.process_bytes_into_session(&mut session, b"\x1b[1;1HA");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());

    processor.process_bytes_into_session(&mut session, b"\x1b[1;1HB");
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn multi_view_preserves_untouched_row_generations_and_search_on_narrow_edit() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"row0 needle\r\nrow1 needle\r\nrow2\r\n");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.update_search(v2, SearchAction::Open);
    session.update_search(v2, SearchAction::Append("needle"));

    // Position cursor on row 2 before sampling baseline snapshots so the next
    // write is a single narrow print action on row 2.
    processor.process_bytes_into_session(&mut session, b"\x1b[3;1H");
    let snap1_before = session.snapshot_terminal(v1).unwrap();
    let snap2_before = session.snapshot_terminal(v2).unwrap();
    assert_eq!(search_match_count(&snap2_before), 2);

    // Edit only row 2 without scrolling; row 0 and row 1 generations stay
    // cached.
    processor.process_bytes_into_session(&mut session, b"edit");
    let snap1_after = session.snapshot_terminal(v1).unwrap();
    let snap2_after = session.snapshot_terminal(v2).unwrap();
    assert_eq!(
        snap1_after.rows[0].generation,
        snap1_before.rows[0].generation
    );
    assert_eq!(
        snap1_after.rows[1].generation,
        snap1_before.rows[1].generation
    );
    assert_ne!(
        snap1_after.rows[2].generation,
        snap1_before.rows[2].generation
    );
    assert_eq!(
        snap2_after.rows[0].generation,
        snap2_before.rows[0].generation
    );
    assert_eq!(
        snap2_after.rows[1].generation,
        snap2_before.rows[1].generation
    );
    assert_eq!(search_match_count(&snap2_after), 2);
}

#[test]
fn apply_settings_enabling_status_line_preserves_untouched_scrollback_selection() {
    let mut session = new_session(20, 5, 200);
    let mut processor = TerminalProcessor::new();
    for i in 0..10 {
        let line = format!("row-{i:02}\r\n");
        processor.process_bytes_into_session(&mut session, line.as_bytes());
    }

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel =
        selection::start_document_selection(session.pane().active(), 1, 0, SelectionMode::Word);
    session.set_selection(v1, sel.clone());
    session.set_selection(v2, sel);
    session.scroll_viewport_up(v2, 4);
    let pinned = row_text(&session.snapshot_terminal(v2).unwrap(), 0);

    let palette = ColorPalette::default();
    let permissions = FeaturePermissions::default();
    session.apply_settings(runtime_settings_with_status(
        &palette,
        &permissions,
        StatusDisplayKind::Indicator,
        200,
    ));

    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
    assert_eq!(row_text(&session.snapshot_terminal(v2).unwrap(), 0), pinned);
}

#[test]
fn snapshot_visuals_resized_and_matches_render_snapshot_enforce_view_ownership() {
    let mut session = new_session(20, 4, 200);
    let v1 = session.attach_view();
    let v2 = session.attach_view();

    let snap1 = session.snapshot_terminal(v1).unwrap();
    let snap2 = session.snapshot_terminal(v2).unwrap();
    assert_ne!(snap1.visuals.source_id(), snap2.visuals.source_id());
    assert!(session.matches_render_snapshot(v1, &snap1));
    assert!(!session.matches_render_snapshot(v2, &snap1));
    assert!(!snap1.visuals.resized());

    session.resize(25, 4);
    assert!(snap1.visuals.resized());
    assert!(snap2.visuals.resized());
    assert!(!session.matches_render_snapshot(v1, &snap1));
}

#[test]
fn ten_thousand_lines_push_cleanly_to_multiple_views_preserving_scrollback_selection() {
    let mut session = new_session(30, 5, 20_000);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"anchor_token\r\n");

    let v_live = session.attach_view();
    let v_hist = session.attach_view();
    let sel =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word);
    session.set_selection(v_hist, sel);
    session.update_search(v_hist, SearchAction::Open);
    session.update_search(v_hist, SearchAction::Append("anchor_token"));

    let mut batch = String::new();
    for i in 0..10_000 {
        use std::fmt::Write;
        let _ = writeln!(batch, "burst-{i:05}\r");
    }
    processor.process_bytes_into_session(&mut session, batch.as_bytes());

    assert_eq!(session.viewport_offset(v_live), Some(0));
    assert!(session.view(v_hist).unwrap().has_selection());
    let mut snap = session.snapshot_terminal(v_hist).unwrap();
    for _ in 0..32 {
        if !matches!(
            snap.search.as_ref().expect("active search").results,
            SearchResults::Pending
        ) {
            break;
        }
        snap = session.snapshot_terminal(v_hist).unwrap();
    }
    assert_eq!(search_match_count(&snap), 1);
}

#[test]
fn pending_drag_selection_survives_identical_repaint_when_another_view_has_selection() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"hello world");

    let v_pending = session.attach_view();
    let v_selected = session.attach_view();
    let pending_click =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Char);
    let word =
        selection::start_document_selection(session.pane().active(), 0, 6, SelectionMode::Word);
    session.set_selection(v_pending, pending_click);
    session.set_selection(v_selected, word);
    assert!(session.view(v_pending).unwrap().selection().is_some());
    assert!(!session.view(v_pending).unwrap().has_selection());

    // Identical repaint over "hello" must preserve the pending click just as in
    // single-view mode, while keeping the second view's selection intact.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1Hhello");
    assert!(session.view(v_pending).unwrap().selection().is_some());
    assert!(session.view(v_selected).unwrap().has_selection());
}

#[test]
fn stashed_primary_kitty_image_deletion_on_alt_screen_restores_reading_position() {
    let mut session = new_session(12, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(
        &mut session,
        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n\x1b_Ga=T,f=24,s=1,v=1,i=7,c=1,r=3,C=1;AAAA\x1b\\",
    );

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 4);
    session.scroll_viewport_up(v2, 3);
    let top1 = row_text(&session.snapshot_terminal(v1).unwrap(), 0);
    let top2 = row_text(&session.snapshot_terminal(v2).unwrap(), 0);

    // Enter mode 47 alt screen, delete the Kitty image extending primary
    // scrollback, then exit mode 47. Both views must keep their pinned top row.
    processor.process_bytes_into_session(&mut session, b"\x1b[?47hALT");
    processor.process_bytes_into_session(&mut session, b"\x1b_Ga=d,d=I,i=7;\x1b\\");
    processor.process_bytes_into_session(&mut session, b"\x1b[?47l");

    assert_eq!(
        row_text(&session.snapshot_terminal(v1).unwrap(), 0).trim_end(),
        top1.trim_end()
    );
    assert_eq!(
        row_text(&session.snapshot_terminal(v2).unwrap(), 0).trim_end(),
        top2.trim_end()
    );
}

#[test]
fn mid_bsu_attached_view_binds_frozen_scene_owner_and_resize_flag() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"before-bsu");

    let existing = session.attach_view();
    let _ = session.snapshot_terminal(existing).unwrap();

    processor.process_bytes_into_session(&mut session, b"\x1b[?2026h\x1b[2J\x1b[Hinside-bsu");
    let attached = session.attach_view();

    let live_snap = session.snapshot_terminal(attached).unwrap();
    let frozen_snap = live_snap
        .synchronized_scene
        .as_ref()
        .expect("frozen fallback scene")
        .snapshot
        .clone();
    assert_eq!(
        frozen_snap.visuals.source_id(),
        live_snap.visuals.source_id()
    );
    assert!(!frozen_snap.visuals.resized());
    assert!(!live_snap.visuals.resized());

    // A canonical pane resize invalidates both the newly attached view's live
    // snapshot and its bound frozen scene (confirming the bound frozen scene
    // shares the view's resize flag rather than staying detached), as well as
    // the existing view's frozen scene.
    let existing_snap = session.snapshot_terminal(existing).unwrap();
    let existing_frozen = existing_snap
        .synchronized_scene
        .as_ref()
        .expect("existing frozen scene")
        .snapshot
        .clone();
    assert_ne!(
        frozen_snap.visuals.source_id(),
        existing_frozen.visuals.source_id()
    );
    session.resize(40, 12);
    assert!(live_snap.visuals.resized());
    assert!(frozen_snap.visuals.resized());
    assert!(existing_frozen.visuals.resized());
}

#[test]
fn matches_render_snapshot_rejects_mid_bsu_frozen_fallback_snapshot() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"before");

    // Start synchronized update with zero views attached so only the neutral
    // fallback scene exists, then mutate the screen and attach a new view.
    processor.process_bytes_into_session(&mut session, b"\x1b[?2026h\x1b[2J\x1b[Hchange");
    let attached = session.attach_view();

    let live = session.snapshot_terminal(attached).unwrap();
    let frozen = live
        .synchronized_scene
        .as_ref()
        .expect("neutral frozen fallback")
        .snapshot
        .clone();

    assert!(session.matches_render_snapshot(attached, &live));
    assert!(!session.matches_render_snapshot(attached, &frozen));
}

#[test]
fn stashed_primary_kitty_image_deletion_followed_by_alt_screen_resize_preserves_reading_anchor() {
    let mut session = new_session(12, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(
        &mut session,
        b"one\r\ntwo\r\n\x1b]133;A\x07three\r\nfour\r\nfive\r\n\
          \x1b_Ga=T,f=24,s=1,v=1,i=7,c=1,r=3,C=1;AAAA\x1b\\",
    );

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    session.scroll_viewport_up(v1, 4);
    session.scroll_viewport_up(v2, 3);
    let top1 = row_text(&session.snapshot_terminal(v1).unwrap(), 0);
    let top2 = row_text(&session.snapshot_terminal(v2).unwrap(), 0);

    // Enter alt screen, delete the Kitty image extending primary scrollback,
    // resize horizontally (reflowing the stashed primary screen), then return.
    processor.process_bytes_into_session(&mut session, b"\x1b[?47hALT");
    processor.process_bytes_into_session(&mut session, b"\x1b_Ga=d,d=I,i=7;\x1b\\");
    session.resize(13, 4);
    processor.process_bytes_into_session(&mut session, b"\x1b[?47l");

    assert_eq!(
        row_text(&session.snapshot_terminal(v1).unwrap(), 0).trim_end(),
        top1.trim_end()
    );
    assert_eq!(
        row_text(&session.snapshot_terminal(v2).unwrap(), 0).trim_end(),
        top2.trim_end()
    );
}

#[test]
fn session_exposes_resize_report_visibility_and_ordered_host_replies() {
    let mut term = Terminal::with_clipboard(
        20,
        4,
        200,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut processor = TerminalProcessor::new();
    assert!(!term.set_view_hidden(true));

    let (mut session, _view) = term.into_session();
    assert!(session.is_view_hidden());

    // Subscribe to mode 2048 resize reports and mode 2033 visibility reports.
    let initial = processor.process_bytes_into_session(&mut session, b"\x1b[?2048h\x1b[?2033h");
    assert!(
        String::from_utf8_lossy(&initial.host_bytes).contains("\x1b[48;4;20;"),
        "expected initial mode 2048 report"
    );

    // Host-driven resize + queue_resize_report emits the updated mode 2048
    // report.
    session.resize(30, 8);
    session.queue_resize_report();
    assert!(session.set_view_hidden(false));
    assert!(!session.is_view_hidden());

    // Queue a host permission reply and drain via tick_session.
    session.defer_kitty_file_denials();
    session.queue_host_reply(b"HOST-REPLY").unwrap();
    let (mut effects, _) = processor.tick_session(&mut session, Instant::now());
    let drained = String::from_utf8_lossy(&effects.host_bytes).into_owned();
    assert!(drained.contains("HOST-REPLY"));
    assert!(drained.contains("\x1b[48;8;30;"));
    assert!(drained.contains("\x1b[?999;1n"));

    // append_pty_replies preserves host reply ordering on session effects.
    session.append_pty_replies(&mut effects, b"APPENDED".to_vec());
    assert!(effects.host_bytes.ends_with(b"APPENDED"));
}

#[test]
fn archiving_another_command_preserves_cell_watch_for_archived_sized_text_selection() {
    let mut term = Terminal::with_clipboard(
        20,
        6,
        200,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut processor = TerminalProcessor::new();

    // Archive one command block containing a tall (s=3) OSC 66 glyph.
    processor.process_bytes(
        &mut term,
        b"\x1b]133;A\x07\x1b]66;s=3;BIG\x07\r\n\r\n\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07second\r\n\x1b]133;D;0\x07",
    );
    // Select the archived tall OSC 66 glyph on row 0.
    term.set_selection(Some(make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 0, col: 2 },
        SelectionMode::Char,
    )));
    assert!(term.has_selection());

    // Archive another command block (replacing the active grid without changing
    // the archived selection's coordinates), then shrink height below 3 rows.
    processor.process_bytes(&mut term, b"\x1b]133;A\x07third\r\n");
    term.resize(20, 2);

    assert!(!term.has_selection());
}

#[test]
fn combined_deccolm_and_alt_screen_reset_matches_separate_resets() {
    let setup = || {
        let perms = FeaturePermissions {
            host_resize: true,
            ..Default::default()
        };
        let pane = PaneCore::with_clipboard(
            80,
            4,
            200,
            StatusLineMode::Off,
            perms,
            TerminalLimits::default(),
            16,
            8,
            ColorPalette::default(),
            Clipboard::in_memory(),
        );
        let mut session = PaneSession::new(pane);
        let v = session.attach_view();
        let mut processor = TerminalProcessor::new();
        processor.process_bytes_into_session(&mut session, b"\x1b[?40;95h");
        for i in 0..10 {
            let line = format!("row-{i:02}-{}\r\n", "x".repeat(90));
            processor.process_bytes_into_session(&mut session, line.as_bytes());
        }
        session.scroll_viewport_up(v, 8);
        processor.process_bytes_into_session(&mut session, b"\x1b[?3;1049hALT");
        (session, v, processor)
    };

    let (mut combined, vc, mut pc) = setup();
    pc.process_bytes_into_session(&mut combined, b"\x1b[?3;1049l");

    let (mut separate, vs, mut ps) = setup();
    ps.process_bytes_into_session(&mut separate, b"\x1b[?3l\x1b[?1049l");

    assert_eq!(
        combined.viewport_offset(vc),
        separate.viewport_offset(vs),
        "combined CSI ? 3 ; 1049 l must match separate resets"
    );
    assert_eq!(
        row_text(&combined.snapshot_terminal(vc).unwrap(), 0),
        row_text(&separate.snapshot_terminal(vs).unwrap(), 0)
    );
}

#[test]
fn multi_view_height_shrink_preserves_line_selection_excluding_erased_lower_sized_slice() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    // Place a 2-row tall OSC 66 glyph at col 6 of row 0, and write "hi" on row
    // 1.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;7H\x1b]66;s=2;A\x07\x1b[2;1Hhi");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let line_sel = make_selection(
        SelectionPoint { row: 1, col: 0 },
        SelectionPoint { row: 1, col: 19 },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(line_sel.clone()));
    session.set_selection(v2, Some(line_sel));

    // Shrinking to 1 row erases the 2-row glyph (including its lower slice on
    // row 1), but row 1's selected text ("hi") is unchanged.
    session.resize(20, 1);
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
    session.copy_selection(v1, ClipboardKind::Clipboard);
    assert_eq!(
        session
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("hi")
    );
}

#[test]
fn settings_reload_on_alt_screen_after_kitty_image_deletion_preserves_saved_reading_anchor() {
    let mut session = new_session(12, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(
        &mut session,
        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n\x1b]133;A\x07\
          \x1b_Ga=T,f=24,s=1,v=1,i=7,c=1,r=4,C=1;AAAA\x1b\\",
    );

    let v = session.attach_view();
    session.scroll_viewport_up(v, 5);
    let pinned = row_text(&session.snapshot_terminal(v).unwrap(), 0);
    assert!(pinned.starts_with("two"), "got {pinned:?}");

    processor.process_bytes_into_session(&mut session, b"\x1b[?47hALT");
    processor.process_bytes_into_session(&mut session, b"\x1b_Ga=d,d=I,i=7;\x1b\\");

    let palette = ColorPalette::default();
    let permissions = FeaturePermissions::default();
    session.apply_settings(runtime_settings_with_status(
        &palette,
        &permissions,
        StatusDisplayKind::None,
        200,
    ));

    processor.process_bytes_into_session(&mut session, b"\x1b[?47l");
    let after = row_text(&session.snapshot_terminal(v).unwrap(), 0);
    assert_eq!(after, pinned);
}

#[test]
fn ris_restoring_status_line_clears_archived_erased_sized_text_in_multi_view() {
    let pane = PaneCore::with_clipboard(
        20,
        3,
        200,
        StatusLineMode::Indicator,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut session = PaneSession::new(pane);
    let mut processor = TerminalProcessor::new();

    // Temporarily hide the status line so all 3 rows are available, archive a
    // 3-row OSC 66 glyph, then start a second prompt.
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b[0$~\x1b]133;A\x07\x1b]66;s=3;BIG\x07\r\n\r\n\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07second",
    );

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 0, col: 2 },
        SelectionMode::Char,
    );
    session.set_selection(v1, Some(sel.clone()));
    session.set_selection(v2, Some(sel));

    // RIS restores the default indicator status line, shrinking main height to
    // 2 rows and erasing the archived 3-row glyph. Both views must clear their
    // selections rather than copying spaces.
    processor.process_bytes_into_session(&mut session, b"\x1bc");
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn ris_disabling_status_line_clears_wrapped_scrollback_selection_in_multi_view() {
    let mut session = new_session(4, 4, 200);
    let mut processor = TerminalProcessor::new();
    // Enable status indicator (3 main rows), then print 20 chars across 5
    // soft-wrapped rows so rows 0 and 1 sit in scrollback.
    processor.process_bytes_into_session(&mut session, b"\x1b[1$~\x1b[H");
    processor.process_bytes_into_session(&mut session, b"ABCD    IJKLMNOPQRST");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel = make_selection(
        SelectionPoint { row: 0, col: 1 },
        SelectionPoint { row: 1, col: 3 },
        SelectionMode::Char,
    );
    session.set_selection(v1, Some(sel.clone()));
    session.set_selection(v2, Some(sel));
    session.copy_selection(v1, ClipboardKind::Clipboard);
    assert_eq!(
        session
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("BCD    ")
    );

    // RIS disables the status line (exposing row 1) and clears row 0's soft
    // wrap. Both views must clear the selection before recapturing baselines.
    processor.process_bytes_into_session(&mut session, b"\x1bc");
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());
}

#[test]
fn csi_ed_erasing_tall_sized_glyph_preserves_adjacent_scrollback_selection_in_multi_view() {
    let mut session = new_session(20, 3, 200);
    let mut processor = TerminalProcessor::new();
    // Row 0: "keep" at cols 0..4 and a 3-row tall OSC 66 glyph at cols 6..9.
    // Push two lines down so rows 0 and 1 sit in scrollback while the glyph's
    // bottom slice (row 2) remains on the top visible row.
    processor.process_bytes_into_session(&mut session, b"keep  \x1b]66;s=3;A\x07\r\n\r\n\r\n\r\n");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel =
        selection::start_document_selection(session.pane().active(), 0, 0, SelectionMode::Word);
    session.set_selection(v1, sel.clone());
    session.set_selection(v2, sel);

    // CSI 2 J clears visible rows and erases the tall glyph's scrollback
    // slices (cols 6..9), but must preserve the adjacent "keep" selection on
    // row 0 cols 0..4 across all views.
    processor.process_bytes_into_session(&mut session, b"\x1b[2J");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
    session.copy_selection(v1, ClipboardKind::Clipboard);
    assert_eq!(
        session
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("keep")
    );
}

#[test]
fn sticky_prompt_for_view_snapshot_uses_frozen_prompt_and_rejects_foreign_views() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]133;A\x07$ old\x1b]133;B\x07\r\nout1\r\nout2\r\nout3\r\nout4\r\n",
    );

    // Start BSU and replace the screen with a new prompt inside the update.
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b[?2026h\x1b[2J\x1b[H\x1b]133;A\x07$ new\x1b]133;B\x07\r\nn1\r\nn2\r\nn3\r\nn4\r\n",
    );

    let mid_bsu = session.attach_view();
    let other = session.attach_view();
    let live = session.snapshot_terminal(mid_bsu).unwrap();
    let frozen = live
        .synchronized_scene
        .as_ref()
        .expect("neutral frozen scene")
        .snapshot
        .clone();

    let sticky = terminal41::sticky_prompt_for_view_snapshot(
        session.pane(),
        session.view(mid_bsu).unwrap(),
        &frozen,
    )
    .expect("frozen sticky prompt");
    assert!(sticky.cells.concat().contains("$ old"));
    assert!(
        terminal41::sticky_prompt_for_view_snapshot(
            session.pane(),
            session.view(other).unwrap(),
            &frozen,
        )
        .is_none()
    );
}

#[test]
fn max_row_selection_bounds_do_not_overflow_during_multi_view_processing() {
    let mut session = new_session(20, 4, 200);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"hello");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let extreme = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint {
            row: u64::MAX,
            col: 0,
        },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(extreme));
    session.set_selection(v2, None);

    // Must not panic on overflow during multi-view action reconciliation.
    processor.process_bytes_into_session(&mut session, b"\x1b[0mX");
}

#[test]
fn rectangular_erase_across_nine_rows_preserves_disjoint_uncaptured_block_selection() {
    // 400x200 editable grid exceeds the 64 KiB SelectionTextBaseline limit so
    // upper rows of the block selection remain uncaptured.
    let mut session = new_session(400, 200, 100);
    let mut processor = TerminalProcessor::new();
    let line = format!("{}\r\n", "A".repeat(400));
    let mut init = String::with_capacity(line.len() * 200);
    for row in 0..200 {
        if row + 1 == 200 {
            init.push_str(&"A".repeat(400));
        } else {
            init.push_str(&line);
        }
    }
    processor.process_bytes_into_session(&mut session, init.as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let block = make_selection(
        SelectionPoint { row: 0, col: 2 },
        SelectionPoint { row: 199, col: 399 },
        SelectionMode::Block,
    );
    session.set_selection(v1, Some(block.clone()));
    session.set_selection(v2, Some(block));

    // DECERA (CSI 1;1;9;1 $ z) erases only column 0 across 9 rows (compacting
    // beyond MAX_MUTATED_ROW_COLS). Disjoint block selection on cols 2..=399
    // must survive on both views.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1;9;1$z");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
}

#[test]
fn scrollback_trim_drains_multi_view_damage_before_subsequent_actions() {
    let mut session = new_session(20, 3, 100);
    let mut processor = TerminalProcessor::new();
    let v1 = session.attach_view();
    let v2 = session.attach_view();

    // Place a 2-row OSC 66 glyph at row 0 (lower slice on row 1), write "hi"
    // on row 1, then push into scrollback.
    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]66;s=2;A\x07\x1b[2;4Hhi\r\nlast\r\nmore\r\nmore\r\nmore",
    );
    let initial_sel = make_selection(
        SelectionPoint { row: 1, col: 0 },
        SelectionPoint { row: 1, col: 19 },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(initial_sel.clone()));
    session.set_selection(v2, Some(initial_sel.clone()));

    // Lower scrollback limit so pop_front_row trims row 0 and splits the 2-row
    // OSC 66 glyph on row 1. Damage must be reconciled and drained immediately.
    let palette = ColorPalette::default();
    let permissions = FeaturePermissions::default();
    session.apply_settings(runtime_settings_with_status(
        &palette,
        &permissions,
        StatusDisplayKind::None,
        2,
    ));
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());

    // Selecting the retained row AFTER the trim must survive a subsequent no-op
    // SGR reset (no leaked multi-view damage from the earlier trim).
    session.set_selection(v1, Some(initial_sel));
    processor.process_bytes_into_session(&mut session, b"\x1b[0m");
    assert!(session.view(v1).unwrap().has_selection());
}

#[test]
fn host_mouse_row_matches_canonical_snapshot_layout_for_mismatched_client_size() {
    let mut session = new_session(20, 4, 100);
    let mut processor = TerminalProcessor::new();
    let small_view = session.attach_view_with_grid_size(20, 2);

    // Snapshots, scroll limits, and mouse row mapping all use the canonical
    // 20x4 pane viewport so mismatched frontends can pad, clip, or scale
    // canonical frames cleanly.
    processor.process_bytes_into_session(&mut session, b"only");
    let snap = session.snapshot_at(small_view, Instant::now()).unwrap();
    assert_eq!(snap.viewport_rows, 4);
    assert_eq!(session.host_mouse_row_at_viewport_row(small_view, 0), None);
    assert_eq!(session.host_mouse_row_at_viewport_row(small_view, 1), None);
    assert_eq!(session.host_mouse_row_at_viewport_row(small_view, 2), None);
    assert_eq!(
        session.host_mouse_row_at_viewport_row(small_view, 3),
        Some(0)
    );

    // Fill all 4 canonical rows: snapshot has all 4 rows, scrolling is 0, and
    // viewport rows 0..=3 map 1:1 to canonical rows 0..=3.
    processor.process_bytes_into_session(&mut session, b"\r\nr1\r\nr2\r\nr3");
    let snap = session.snapshot_at(small_view, Instant::now()).unwrap();
    assert_eq!(snap.viewport_rows, 4);
    assert_eq!(session.scroll_viewport_up(small_view, 1), Some(0));
    assert_eq!(
        session.host_mouse_row_at_viewport_row(small_view, 0),
        Some(0)
    );
    assert_eq!(
        session.host_mouse_row_at_viewport_row(small_view, 3),
        Some(3)
    );
    assert_eq!(session.host_mouse_row_at_viewport_row(small_view, 4), None);
}

#[test]
fn protocol_driven_resize_synchronizes_embedded_view_without_overwriting_session_client_sizes() {
    let permissions = FeaturePermissions {
        host_resize: true,
        ..FeaturePermissions::default()
    };
    let mut term = Terminal::with_clipboard(
        80,
        24,
        100,
        StatusLineMode::Off,
        permissions.clone(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
        Clipboard::in_memory(),
    );
    let mut processor = TerminalProcessor::new();

    // DECSLPP (CSI 48 t) resizes the canonical pane to 48 rows. Terminal's
    // embedded view must stay synchronized with protocol-driven resizes.
    processor.process_bytes(&mut term, b"\x1b[48t\x1b[48;1Hbottom");
    assert_eq!(term.viewport().rows, 48);
    assert_eq!(term.view().client_grid_size(), (80, 48));
    assert_eq!(term.host_mouse_row_at_viewport_row(47), Some(47));

    // In a multi-view PaneSession, protocol-driven resize must not overwrite
    // independent client_grid_size values recorded on attached views.
    let (mut session, migrated) = term.into_session();
    let other = session.attach_view_with_grid_size(40, 12);
    processor.process_bytes_into_session(&mut session, b"\x1b[24t");
    assert_eq!(session.pane().viewport().rows, 24);
    assert_eq!(session.view(migrated).unwrap().client_grid_size(), (80, 48));
    assert_eq!(session.view(other).unwrap().client_grid_size(), (40, 12));
}

#[test]
fn rectangular_erase_with_wide_glyph_on_first_row_preserves_disjoint_uncaptured_block_selection() {
    // 400x200 editable grid exceeds the 64 KiB SelectionTextBaseline limit so
    // upper rows of the block selection remain uncaptured.
    let mut session = new_session(400, 200, 100);
    let mut processor = TerminalProcessor::new();
    let line = format!("{}\r\n", "A".repeat(400));
    let mut init = String::with_capacity(line.len() * 200);
    for row in 0..200 {
        if row + 1 == 200 {
            init.push_str(&"A".repeat(400));
        } else {
            init.push_str(&line);
        }
    }
    processor.process_bytes_into_session(&mut session, init.as_bytes());
    // Place a wide CJK glyph at row 0, col 0 (covering cols 0..2), while rows
    // 1..=8 have single-width cells at col 0 (covering col 0..1).
    processor.process_bytes_into_session(&mut session, "\x1b[1;1H\u{4e2d}".as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let block = make_selection(
        SelectionPoint { row: 1, col: 1 },
        SelectionPoint { row: 199, col: 399 },
        SelectionMode::Block,
    );
    session.set_selection(v1, Some(block.clone()));
    session.set_selection(v2, Some(block));

    // DECERA (CSI 1;1;9;1 $ z) erases col 0..2 on row 0 (wide glyph) and
    // col 0..1 on rows 1..=8. Block selection on rows 1..=199, cols 1..=399 is
    // untouched and must survive on both views.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1;9;1$z");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
}

#[test]
fn status_line_trimming_tall_sized_glyph_reconciles_selection_damage_once() {
    // Compare VT status-line enable (DECSSDT CSI 2 $ ~) with a direct height
    // shrink when a selected row in deep scrollback contains the lower slice
    // of a 2-row OSC 66 glyph whose upper row is trimmed.
    let setup = |use_status_line: bool| {
        let mut session = new_session(20, 4, 3);
        let mut processor = TerminalProcessor::new();
        let v1 = session.attach_view();
        let v2 = session.attach_view();

        // Write a 2-row OSC 66 glyph at row 0 (lower slice on row 1) with
        // ordinary text on row 1, select row 1 while live (capturing its text
        // baseline), then scroll row 0 and row 1 into scrollback.
        processor.process_bytes_into_session(&mut session, b"\x1b]66;s=2;A\x07\x1b[2;4Hhi");
        let sel = make_selection(
            SelectionPoint { row: 1, col: 0 },
            SelectionPoint { row: 1, col: 19 },
            SelectionMode::Line,
        );
        session.set_selection(v1, Some(sel.clone()));
        session.set_selection(v2, Some(sel));

        // Scroll into scrollback so row 0 is at the front of the 3-row budget.
        processor.process_bytes_into_session(&mut session, b"\r\nr2\r\nr3\r\nr4\r\nr5\r\nr6");

        if use_status_line {
            processor.process_bytes_into_session(&mut session, b"\x1b[2$~");
        } else {
            session.resize(20, 3);
        }
        (
            session.view(v1).unwrap().has_selection(),
            session.view(v2).unwrap().has_selection(),
        )
    };

    let direct_resize = setup(false);
    let vt_status_line = setup(true);
    assert_eq!(direct_resize, (true, true));
    assert_eq!(vt_status_line, direct_resize);
}

#[test]
fn mixed_width_rectangular_erase_across_nine_rows_preserves_disjoint_uncaptured_block_selection() {
    // 400x200 editable grid exceeds the 64 KiB SelectionTextBaseline limit so
    // upper rows of the block selection remain uncaptured.
    let mut session = new_session(400, 200, 100);
    let mut processor = TerminalProcessor::new();
    let line = format!("{}\r\n", "A".repeat(400));
    let mut init = String::with_capacity(line.len() * 200);
    for row in 0..200 {
        if row + 1 == 200 {
            init.push_str(&"A".repeat(400));
        } else {
            init.push_str(&line);
        }
    }
    processor.process_bytes_into_session(&mut session, init.as_bytes());
    // Set row 1 (1-based) to double-width so DECERA across rows 1..=9 mixes
    // scale-2 and scale-1 cell edits while compacting beyond
    // MAX_MUTATED_ROW_COLS.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1H\x1b#6");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let block = make_selection(
        SelectionPoint { row: 0, col: 2 },
        SelectionPoint { row: 199, col: 399 },
        SelectionMode::Block,
    );
    session.set_selection(v1, Some(block.clone()));
    session.set_selection(v2, Some(block));

    // DECERA (CSI 1;1;9;1 $ z) erases column 0 (display columns 0..2 on the
    // double-width row, column 0 on single-width rows). A disjoint block
    // selection on columns 2..=399 must survive on both views.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;1;9;1$z");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
}

#[test]
fn height_shrink_trimming_tall_sized_glyph_clears_scrollback_selection_in_multi_view() {
    // Scrollback budget of 3 history rows: 2-row OSC 66 glyph spans rows 0 and
    // 1. After shrinking height from 4 to 3, 1 more row enters history and
    // trim_to_row_budget pops row 0, clearing the lower slice on row 1.
    let mut session = new_session(20, 4, 3);
    let mut processor = TerminalProcessor::new();
    let v1 = session.attach_view();
    let v2 = session.attach_view();

    processor.process_bytes_into_session(
        &mut session,
        b"\x1b]66;s=2;A\x07\x1b[2;4Hhi\r\nr2\r\nr3\r\nr4\r\nr5\r\nr6",
    );
    let sel = make_selection(
        SelectionPoint { row: 1, col: 0 },
        SelectionPoint { row: 1, col: 19 },
        SelectionMode::Line,
    );
    session.set_selection(v1, Some(sel.clone()));
    session.set_selection(v2, Some(sel.clone()));

    session.resize(20, 3);
    assert!(!session.view(v1).unwrap().has_selection());
    assert!(!session.view(v2).unwrap().has_selection());

    // Selecting row 1 after the resize must survive a subsequent no-op SGR
    // reset (no leaked multi-view edit damage from resize).
    session.set_selection(v1, Some(sel));
    processor.process_bytes_into_session(&mut session, b"\x1b[0m");
    assert!(session.view(v1).unwrap().has_selection());
}

#[test]
fn sized_text_write_outside_selection_preserves_selection_in_multi_view() {
    let mut session = new_session(40, 10, 100);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session, b"keep this line\r\n");

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 0, col: 13 },
        SelectionMode::Char,
    );
    session.set_selection(v1, Some(sel.clone()));
    session.set_selection(v2, Some(sel));

    // Write a 2-row OSC 66 glyph far below row 0. Both views' unrelated
    // selections must remain intact.
    processor.process_bytes_into_session(&mut session, b"\x1b[5;1H\x1b]66;s=2;B\x07");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
    assert_eq!(
        selection::selection_text(
            session.view(v1).unwrap().selection(),
            session.pane().active()
        )
        .as_deref(),
        Some("keep this line")
    );
}

#[test]
fn combining_character_on_wrapped_predecessor_preserves_disjoint_uncaptured_block_selection() {
    // Fill a 400x200 grid with soft-wrapped 'A's so upper rows exceed the
    // 64 KiB SelectionTextBaseline limit.
    let mut session = new_session(400, 200, 100);
    let mut processor = TerminalProcessor::new();
    let payload = "A".repeat(400 * 200);
    processor.process_bytes_into_session(&mut session, payload.as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let block = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 199, col: 396 },
        SelectionMode::Block,
    );
    session.set_selection(v1, Some(block.clone()));
    session.set_selection(v2, Some(block));

    // Write combining acute accent at row 2, col 1 (1-based) so it combines
    // onto col 399 of wrapped predecessor row 0. Block selection on cols
    // 0..=396 is untouched and must survive on both views.
    processor.process_bytes_into_session(&mut session, "\x1b[2;1H\u{0301}".as_bytes());
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
}

#[test]
fn host_mouse_row_rejects_foreign_pane() {
    let mut session_a = new_session(10, 3, 100);
    let mut session_b = new_session(10, 3, 100);
    let mut processor = TerminalProcessor::new();
    processor.process_bytes_into_session(&mut session_a, b"0\r\n1\r\n2\r\n3\r\n4\r\n5");
    processor.process_bytes_into_session(&mut session_b, b"0\r\n1\r\n2\r\n3\r\n4\r\n5");

    let view_a = session_a.attach_view();
    assert_eq!(session_a.scroll_viewport_up(view_a, 3), Some(3));
    let view_ref = session_a.view(view_a).unwrap();

    // Scrolled 3 rows into history on its own pane, row 0 is not a live row.
    assert_eq!(
        view_ref.host_mouse_row_at_viewport_row(session_a.pane(), 0),
        None
    );
    // Passing a foreign pane must be rejected rather than falling back to
    // offset 0 on the foreign pane.
    assert_eq!(
        view_ref.host_mouse_row_at_viewport_row(session_b.pane(), 0),
        None
    );
}

#[test]
fn tick_session_expires_synchronized_update_when_no_views_attached() {
    let mut session = new_session(20, 4, 100);
    let mut processor = TerminalProcessor::new();
    let start = Instant::now();

    // Start DECSET 2026 synchronized output with zero views attached so the
    // pane captures a neutral fallback frozen scene.
    processor.process_bytes_into_session(&mut session, b"before\x1b[?2026h\x1b[2J\x1b[Hlive");
    assert!(session.pane().modes.synchronized_update_since().is_some());

    // Before the watchdog deadline, tick_session keeps synchronized output
    // active and returns the watchdog deadline.
    let before_deadline = start + Duration::from_millis(10);
    let (_, wake) = processor.tick_session(&mut session, before_deadline);
    let deadline = wake.expect("watchdog deadline");
    assert!(session.pane().modes.synchronized_update_since().is_some());

    // Once the watchdog deadline arrives with no attached views, tick_session
    // must expire synchronized output and drop the retained neutral scene.
    let (_, wake_after) = processor.tick_session(&mut session, deadline);
    assert!(wake_after.is_none());
    assert!(session.pane().modes.synchronized_update_since().is_none());

    // Attaching a view afterward sees live output with no stale frozen scene.
    let v = session.attach_view();
    let snap = session.snapshot_at(v, deadline).unwrap();
    assert!(snap.synchronized_scene.is_none());
    assert_eq!(row_text(&snap, 0).trim_end(), "live");
}

#[test]
fn mid_bsu_attached_view_avoids_status_row_generation_collision_with_fallback_scene() {
    let mut session = new_session(20, 4, 100);
    let mut processor = TerminalProcessor::new();
    let existing = session.attach_view();

    // Advance the existing view's generation counter with several updates and
    // enable a host-writable status line with initial text "old".
    processor.process_bytes_into_session(&mut session, b"a");
    let _ = session.snapshot_terminal(existing);
    processor.process_bytes_into_session(&mut session, b"b");
    let _ = session.snapshot_terminal(existing);
    processor.process_bytes_into_session(&mut session, b"\x1b[2$~\x1b[1$}\x1b[2Kold\x1b[0$}");
    let _ = session.snapshot_terminal(existing);

    // Begin synchronized output (captures neutral fallback with existing's
    // status row generation), hide status line, attach a new view, then
    // restore status line with different text "new".
    processor.process_bytes_into_session(&mut session, b"\x1b[?2026h\x1b[0$~");
    let attached = session.attach_view();
    processor.process_bytes_into_session(&mut session, b"\x1b[2$~\x1b[1$}\x1b[2Knew\x1b[0$}");

    let live = session.snapshot_terminal(attached).unwrap();
    let frozen = &live
        .synchronized_scene
        .as_ref()
        .expect("bound fallback scene")
        .snapshot;
    let frozen_status_row_id = frozen.status_line_row.expect("frozen status row");
    let live_status_row_id = live.status_line_row.expect("live status row");
    let frozen_status = frozen
        .rows
        .iter()
        .find(|row| row.screen_row == frozen_status_row_id)
        .expect("frozen status row snapshot");
    let live_status = live
        .rows
        .iter()
        .find(|row| row.screen_row == live_status_row_id)
        .expect("live status row snapshot");
    assert_eq!(frozen_status.cells.concat().trim_end(), "old");
    assert_eq!(live_status.cells.concat().trim_end(), "new");
    assert!(
        live_status.generation > frozen_status.generation,
        "live status row generation ({}) must exceed frozen fallback generation ({})",
        live_status.generation,
        frozen_status.generation,
    );
}

#[test]
fn selection_ending_in_untouched_wrap_padding_survives_trailing_write_in_multi_view() {
    // Fill a 4000-column row with long combining graphemes so the row exceeds
    // the 64 KiB SelectionTextBaseline limit, then place a 2-cell OSC 66 glyph
    // that wraps 3 columns before the right edge (leaving wrap padding at
    // cols 3997..4000).
    let mut session = new_session(4000, 4, 100);
    let mut processor = TerminalProcessor::new();
    let cluster = format!("a{}", "\u{0301}".repeat(9));
    let mut payload = String::with_capacity(cluster.len() * 3997 + 32);
    for _ in 0..3997 {
        payload.push_str(&cluster);
    }
    // OSC 66 width-4 glyph cannot fit in the remaining 3 columns, so row 0
    // wraps with wrap_end = 3997.
    payload.push_str("\x1b]66;s=4;X\x07");
    processor.process_bytes_into_session(&mut session, payload.as_bytes());

    let v1 = session.attach_view();
    let v2 = session.attach_view();
    let sel = make_selection(
        SelectionPoint { row: 0, col: 0 },
        SelectionPoint { row: 0, col: 3997 },
        SelectionMode::Char,
    );
    session.set_selection(v1, Some(sel.clone()));
    session.set_selection(v2, Some(sel));

    // Overwrite only the final column (1-based col 4000 = 0-based col 3999) in
    // wrap padding. Because the selection ends on row 0 at col 3997 and does
    // not continue onto row 1, both views must preserve the selection.
    processor.process_bytes_into_session(&mut session, b"\x1b[1;4000HZ");
    assert!(session.view(v1).unwrap().has_selection());
    assert!(session.view(v2).unwrap().has_selection());
}
