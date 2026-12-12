use terminal41::publish_terminal_snapshot;
use terminal41::selection::SelectionMode;
use terminal41::selection::extend_rendered_selection;
use terminal41::selection::selection_text;
use terminal41::selection::start_rendered_selection;
use terminal41::settings::RuntimeSettings;
use terminal41::terminal_snapshot_buffer;
use terminal41::test_support::TestTerm;
use terminal41::view::SearchAction;

#[test]
fn height_only_resize_keeps_the_view_in_completed_command_history() {
    let mut term = TestTerm::new(20, 4, 100, 16, 8);
    for id in 0..12 {
        term.process(
            format!(
                "\x1b]133;A\x07$ \
                 run{id}\x1b]133;B\x07\r\n\x1b]133;C\x07out{id}!\r\n\x1b]133;D;0\x07"
            )
            .as_bytes(),
        );
    }
    term.process(b"\x1b]133;A\x07$ new prompt");
    assert_eq!(term.scroll_viewport_up(6), 6);
    let (_, mut before) = terminal_snapshot_buffer(&mut term);
    before.update();
    let top = before.read().rows[0].cells.clone();

    term.resize(20, 5);
    let (_, mut output) = terminal_snapshot_buffer(&mut term);
    output.update();
    let snapshot = output.read();
    assert_eq!(snapshot.rows[0].cells, top);
    assert!(
        snapshot
            .rows
            .iter()
            .any(|row| row.cells.concat().contains("out"))
    );
    assert!(
        snapshot
            .rows
            .iter()
            .all(|row| !row.cells.concat().contains("new prompt"))
    );
}

#[test]
fn page_memory_activation_leaves_scrollback_and_shows_the_cursor() {
    let mut term = TestTerm::new(16, 3, 100, 16, 8);
    term.process(b"history\r\nlive\r\nsecond\r\nthird");
    assert_eq!(term.scroll_viewport_up(1), 1);
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    output.update();
    assert_eq!(output.read().viewport_offset, 1);
    assert_eq!(output.read().cursor, None);
    assert_eq!(output.read().rows[0].cells.concat().trim_end(), "history");

    term.process(b"\x1b[V");
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snapshot = output.read();
    assert_eq!(snapshot.viewport_offset, 0);
    assert_eq!(snapshot.cursor, Some((0, 0)));
    assert_eq!(snapshot.rows[0].cells.concat().trim_end(), "live");
}

#[test]
fn cursor_information_restore_refreshes_find_on_the_displayed_page() {
    let mut term = TestTerm::new(16, 4, 100, 16, 8);
    term.process(b"hit page one\x1b[U\x1b[Hpage two hit hit");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("hit"));
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    output.update();
    assert_eq!(output.read().search.as_ref().unwrap().match_count, 2);

    for (page, line, count, first_match) in
        [(1, "hit page one", 1, 0), (2, "page two hit hit", 2, 9)]
    {
        term.process(format!("\x1bP1$t1;1;{page};@;@;@;0;2;@;BB%5%5\x1b\\").as_bytes());
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        let snapshot = output.read();
        assert_eq!(snapshot.rows[0].cells.concat().trim_end(), line);
        assert_eq!(snapshot.search.as_ref().unwrap().match_count, count);
        assert_eq!(
            snapshot.rows[0].matched.iter().position(|&matched| matched),
            Some(first_match)
        );
    }
}

#[test]
fn selection_and_search_changes_publish_highlights_without_manual_invalidation() {
    let mut term = TestTerm::new(10, 3, 100, 16, 8);
    term.process(b"\x1b[?1049hhello");
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    output.update();
    let generation = output.read().rows[0].generation;

    let selection = start_rendered_selection(
        term.active(),
        term.viewport(),
        term.on_alt_screen(),
        1,
        0,
        SelectionMode::Word,
    );
    term.set_selection(selection);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let row = &output.read().rows[0];
    assert!(row.generation > generation);
    assert_eq!(&row.selected[..6], &[true, true, true, true, true, false]);

    assert!(term.clear_selection());
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("hello"));
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let row = &output.read().rows[0];
    assert!(row.selected.iter().all(|selected| !selected));
    assert_eq!(&row.matched[..6], &[true, true, true, true, true, false]);
}

fn select_word_at(
    term: &mut TestTerm,
    row: u32,
    col: u32,
) {
    let selection = start_rendered_selection(
        term.active(),
        term.viewport(),
        term.on_alt_screen(),
        col,
        row,
        SelectionMode::Word,
    )
    .unwrap();
    term.set_selection(Some(selection));
}

#[test]
fn in_place_scrolling_clears_mouse_selection_and_published_highlights() {
    for sequence in [
        b"\x1b[S".as_slice(),
        b"\x1b[T",
        b"\x1b[2;1H\x1bM",
        b"\x1b[2;1H\x1b[L",
        b"\x1b[2;1H\x1b[M",
        b"\x1b[3;1H\n",
        b"\x1b[2;1H\x1b[1'}",
        b"\x1b[2;1H\x1b[1'~",
        b"\x1b[1 @",
        b"\x1b[1 A",
        b"\x1b[?69h\x1b[2;6s\x1b[S",
        b"\x1b[?69h\x1b[2;6s\x1b[T",
    ] {
        for alternate in [false, true] {
            let mut term = TestTerm::new(10, 4, 100, 16, 8);
            if alternate {
                term.process(b"\x1b[?1049h");
            }
            term.process(b"header\r\napple\r\nberry\r\nfooter\x1b[2;3r");
            select_word_at(&mut term, 1, 2);
            assert_eq!(
                selection_text(term.selection(), term.active()).as_deref(),
                Some("apple")
            );
            let revision = term.selection_revision();
            let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
            output.update();
            assert!(output.read().rows[1].selected[2]);

            term.process(sequence);
            assert!(
                term.selection().is_none(),
                "{sequence:?}, alternate={alternate}"
            );
            assert_ne!(term.selection_revision(), revision);
            publish_terminal_snapshot(&mut term, &mut publisher);
            output.update();
            assert!(
                output
                    .read()
                    .rows
                    .iter()
                    .all(|row| row.selected.iter().all(|&selected| !selected))
            );
        }
    }
}

#[test]
fn a_mouse_selection_spanning_the_scroll_region_is_cleared() {
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.process(b"header\r\napple\r\nberry\r\nfooter\x1b[2;3r");
    select_word_at(&mut term, 3, 2);
    let selection = extend_rendered_selection(
        term.selection().unwrap(),
        term.active(),
        term.viewport(),
        false,
        2,
        0,
    );
    term.set_selection(selection);
    assert!(term.has_selection());
    term.process(b"\x1b[S");
    assert!(term.selection().is_none());
}

#[test]
fn in_place_scrolling_preserves_mouse_selection_outside_the_region() {
    for (row, text) in [(0, "header"), (3, "footer")] {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"header\r\napple\r\nberry\r\nfooter\x1b[2;3r");
        select_word_at(&mut term, row, 2);
        let revision = term.selection_revision();
        term.process(b"\x1b[S\x1b[T\x1b[1 @");
        assert_eq!(term.selection_revision(), revision);
        assert_eq!(
            selection_text(term.selection(), term.active()).as_deref(),
            Some(text)
        );
    }
}

#[test]
fn in_place_page_scrolling_checks_the_displayed_backing_rows() {
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.process(b"header\x1b[1Uapple\r\nberry");
    select_word_at(&mut term, 0, 2);
    assert_eq!(
        selection_text(term.selection(), term.active()).as_deref(),
        Some("apple")
    );
    term.process(b"\x1b[S");
    assert!(term.selection().is_none());
}

#[test]
fn top_origin_partial_scroll_preserves_only_mouse_selection_before_the_insertion() {
    for (row, expected) in [(0, Some("header")), (3, None)] {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"header\r\napple\r\nberry\r\nfooter\x1b[1;3r");
        select_word_at(&mut term, row, 2);
        term.process(b"\x1b[S");
        assert_eq!(
            selection_text(term.selection(), term.active()).as_deref(),
            expected
        );
    }
}

#[test]
fn growing_scrollback_preserves_mouse_selection_on_retained_rows() {
    for scrollback in [1, 100] {
        let mut term = TestTerm::new(10, 3, scrollback, 16, 8);
        term.process(b"old\r\napple\r\nberry");
        select_word_at(&mut term, 1, 2);
        let revision = term.selection_revision();
        term.process(b"\r\ncherry\r\ndates");
        assert_eq!(term.selection_revision(), revision);
        assert_eq!(
            selection_text(term.selection(), term.active()).as_deref(),
            Some("apple")
        );
    }
}

#[test]
fn closing_search_makes_one_cell_copyable_but_a_click_does_not() {
    use clip41::Clipboard;
    use clip41::ClipboardKind;

    for alternate in [false, true] {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.clipboard = Clipboard::in_memory();
        if alternate {
            term.process(b"\x1b[?1049h");
        }
        term.process(b"abc");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("b"));
        term.update_search(SearchAction::Close);
        assert!(term.has_selection());
        term.copy_selection(ClipboardKind::Clipboard);
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("b")
        );

        let row = if alternate { 0 } else { 2 };
        let click = start_rendered_selection(
            term.active(),
            term.viewport(),
            alternate,
            1,
            row,
            SelectionMode::Char,
        );
        assert!(click.is_some());
        term.set_selection(click);
        assert!(!term.has_selection());
        term.clipboard.set(ClipboardKind::Clipboard, "unchanged");
        term.copy_selection(ClipboardKind::Clipboard);
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("unchanged")
        );
    }
}

#[test]
fn search_navigation_publishes_visible_matches_and_bounded_offsets() {
    let mut term = TestTerm::new(10, 3, 100, 16, 8);
    term.process(b"hit0\r\nblank1\r\nblank2\r\nhit3\r\nblank4\r\nblank5\r\nhit6");
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    term.update_search(SearchAction::Open);

    for (action, expected_offset, expected_row) in [
        (SearchAction::Append("hit"), 0, "hit6"),
        (SearchAction::Previous, 2, "hit3"),
        (SearchAction::Previous, 4, "hit0"),
        (SearchAction::Next, 2, "hit3"),
        (SearchAction::Next, 0, "hit6"),
        (SearchAction::Next, 4, "hit0"),
        (SearchAction::Backspace, 4, "hit0"),
    ] {
        term.update_search(action);
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        let snap = output.read();
        assert_eq!(snap.viewport_offset, expected_offset);
        let active_row = snap
            .rows
            .iter()
            .find(|row| row.active_match.iter().any(|matched| *matched))
            .unwrap_or_else(|| {
                panic!("active match {expected_row} remains visible at offset {expected_offset}")
            });
        assert_eq!(active_row.cells.concat().trim_end(), expected_row);
    }

    term.update_search(SearchAction::Close);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snap = output.read();
    assert!(!snap.search_active);
    assert_eq!(snap.viewport_offset, 4);
    assert!(
        snap.rows
            .iter()
            .any(|row| row.cells.concat().starts_with("hit0") && row.selected[..2] == [true, true])
    );

    term.set_viewport_offset(u32::MAX);
    assert_eq!(terminal41::view::viewport_offset(term.active()), 4);
    term.set_viewport_offset(0);
    assert_eq!(terminal41::view::viewport_offset(term.active()), 0);
}

#[test]
fn closing_search_selects_the_live_match_with_retained_or_trimmed_history() {
    for scrollback in [100, 2] {
        let mut term = TestTerm::new(10, 3, scrollback, 16, 8);
        term.process(b"hit0\r\nblank1\r\nblank2\r\nhit3\r\nblank4\r\nblank5\r\nhit6");
        let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("hit"));
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        let snap = output.read();
        assert_eq!(snap.viewport_offset, 0);
        let row = snap
            .rows
            .iter()
            .find(|row| row.cells.concat().starts_with("hit6"))
            .unwrap();
        assert_eq!(&row.active_match[..4], &[true, true, true, false]);

        term.update_search(SearchAction::Close);
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        let snap = output.read();
        assert_eq!(snap.viewport_offset, 0);
        assert!(!snap.search_active);
        let row = snap
            .rows
            .iter()
            .find(|row| row.cells.concat().starts_with("hit6"))
            .unwrap();
        assert_eq!(&row.selected[..4], &[true, true, true, false]);
        assert!(row.active_match.iter().all(|matched| !matched));
    }
}

#[test]
fn search_highlights_and_selects_completed_command_output() {
    let mut term = TestTerm::new(20, 3, 100, 16, 8);
    term.process(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\run\r\n\x1b]133;C\x1b\\old hit\r\nout\r\n\x1b]133;D;0\x1b\\");
    term.process(b"\x1b]133;A\x1b\\$ live hit");
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("hit"));
    term.update_search(SearchAction::Previous);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snap = output.read();
    assert_eq!(snap.search.as_ref().unwrap().match_count, 2);
    assert!(snap.viewport_offset > 0);
    assert!(snap.rows.iter().any(|row| {
        row.cells.concat().starts_with("old hit")
            && row.active_match[3..8] == [false, true, true, true, false]
    }));

    term.update_search(SearchAction::Close);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    assert!(output.read().rows.iter().any(|row| {
        row.cells.concat().starts_with("old hit")
            && row.selected[3..8] == [false, true, true, true, false]
    }));
}

#[test]
fn search_selection_follows_output_into_a_completed_block() {
    let mut term = TestTerm::new(10, 3, 2, 16, 8);
    term.process(b"\x1b]133;A\x07$ run\x1b]133;B\x07\r\n\x1b]133;C\x07");
    term.process(b"out0\r\nout1\r\nout2\r\nout3\r\nout4\r\nhit5\r\nout6");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("hit5"));
    term.update_search(SearchAction::Close);
    term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
    assert_eq!(
        terminal41::selection::selection_text(term.selection(), term.active()).as_deref(),
        Some("hit5"),
    );
}

#[test]
fn replacing_an_unfinished_command_clears_its_search_selection() {
    let mut term = TestTerm::new(10, 3, 100, 16, 8);
    term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07hit\r\nnext");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("hit"));
    term.update_search(SearchAction::Close);
    assert!(term.has_selection());

    term.process(b"\x1b]133;A\x07$ replacement");
    assert!(term.selection().is_none());
}

#[test]
fn clearing_scrollback_keeps_only_search_selections_in_live_rows() {
    for (query, expected) in [("live", Some("live")), ("old", None), ("active", None)] {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ run\x1b]133;B\x07\r\n\x1b]133;C\x07old");
        term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ active\r\nout0\r\nout1\r\nlive");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append(query));
        term.update_search(SearchAction::Close);
        assert!(term.has_selection());
        term.process(b"\x1b[3J");
        assert_eq!(
            terminal41::selection::selection_text(term.selection(), term.active()).as_deref(),
            expected,
        );
    }
}

#[test]
fn search_refreshes_after_overwrite_even_without_an_intervening_snapshot() {
    for (alt_screen, publish_before_close) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        if alt_screen {
            term.process(b"\x1b[?1049h");
        }
        term.process(b"hit");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("hit"));
        let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
        term.process(b"\rbye");

        if publish_before_close {
            publish_terminal_snapshot(&mut term, &mut publisher);
            output.update();
            let snap = output.read();
            assert_eq!(snap.search.as_ref().unwrap().match_count, 0);
            assert!(snap.rows.iter().all(|row| !row.matched.iter().any(|m| *m)));
        }

        term.update_search(SearchAction::Close);
        assert!(term.selection().is_none());
    }
}

#[test]
fn overwriting_a_closed_search_match_clears_its_selection() {
    for alt_screen in [false, true] {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        if alt_screen {
            term.process(b"\x1b[?1049h");
        }
        term.process(b"hit");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("hit"));
        term.update_search(SearchAction::Close);
        let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
        output.update();
        assert!(output.read().rows.iter().any(|row| row.selected[0]));

        term.process(b" ok");
        assert!(term.has_selection());
        term.process(b"\rbye");
        assert!(term.selection().is_none());
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        assert!(
            output
                .read()
                .rows
                .iter()
                .all(|row| !row.selected.iter().any(|selected| *selected))
        );
    }
}

#[test]
fn evicting_a_completed_block_clears_its_search_selection() {
    let mut term = TestTerm::new(20, 4, 12, 16, 8);
    term.process(b"\x1b]133;A\x07$ run\x1b]133;B\x07\r\n\x1b]133;C\x07old hit\r\n");
    term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ long\x1b]133;B\x07\r\n\x1b]133;C\x07");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("old hit"));
    term.update_search(SearchAction::Close);
    assert!(term.has_selection());

    term.process(&b"more output\r\n".repeat(20));
    assert!(term.selection().is_none());
}

#[test]
fn opening_another_search_clears_only_the_previous_search_selection() {
    let mut term = TestTerm::new(10, 3, 100, 16, 8);
    term.process(b"\x1b[?1049hfirst next");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("first"));
    term.update_search(SearchAction::Close);
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);

    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("next"));
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let row = &output.read().rows[0];
    assert!(row.selected.iter().all(|selected| !selected));
    assert_eq!(&row.active_match[6..10], &[true; 4]);

    term.update_search(SearchAction::Close);
    let selection = start_rendered_selection(
        term.active(),
        term.viewport(),
        term.on_alt_screen(),
        1,
        0,
        SelectionMode::Word,
    );
    term.set_selection(selection);
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("missing"));
    term.update_search(SearchAction::Close);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    assert_eq!(
        &output.read().rows[0].selected[..6],
        &[true, true, true, true, true, false]
    );
}

#[test]
fn wrapped_find_highlights_both_rows_and_copies_without_wrap_padding() {
    use terminal41::selection::selection_text;

    let mut term = TestTerm::new(4, 5, 100, 16, 8);
    term.process("abc界d\r\nabc界d".as_bytes());
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("c界"));
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snap = output.read();
    assert_eq!(snap.search.as_ref().unwrap().match_count, 2);
    assert_eq!(snap.rows[0].active_match[..4], [false, false, true, false]);
    assert_eq!(snap.rows[1].active_match[..4], [true, true, false, false]);
    assert_eq!(snap.rows[2].matched[..4], [false, false, true, false]);
    assert_eq!(snap.rows[3].matched[..4], [true, true, false, false]);
    term.update_search(SearchAction::Next);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snap = output.read();
    assert!(!snap.rows[0].active_match[2]);
    assert!(snap.rows[2].active_match[2]);
    assert!(snap.rows[3].active_match[0]);
    term.update_search(SearchAction::Close);
    publish_terminal_snapshot(&mut term, &mut publisher);
    output.update();
    let snap = output.read();
    assert_eq!(snap.rows[2].selected[..4], [false, false, true, false]);
    assert_eq!(snap.rows[3].selected[..4], [true, true, false, false]);
    assert_eq!(
        selection_text(term.selection(), term.active()).as_deref(),
        Some("c界")
    );
    term.process(b"\x1b[4;1HZ");
    assert!(term.selection().is_none());
}

#[test]
fn search_rebuilds_matches_when_reflow_changes_row_boundaries() {
    let mut term = TestTerm::new(8, 3, 100, 16, 8);
    term.process(b"abcxyz");
    term.update_search(SearchAction::Open);
    term.update_search(SearchAction::Append("xyz"));
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);

    for cols in [4, 8] {
        term.resize(cols, 3);
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        assert_eq!(output.read().search.as_ref().unwrap().match_count, 1);
    }
}

#[test]
fn settings_recolor_both_screens_and_keep_row_arrays_aligned_after_resize() {
    let mut term = TestTerm::new(10, 3, 100, 16, 8);
    term.process(b"primary\x1b[?1049halternate");
    let (mut publisher, mut output) = terminal_snapshot_buffer(&mut term);
    let mut config = config41::Config::default();
    config.palette.fg = palette::Srgb::new(10, 20, 30);
    config.palette.bg = palette::Srgb::new(40, 50, 60);
    term.apply_settings(RuntimeSettings::from(&config));
    term.set_cell_dimensions(0, 0);
    assert_eq!((term.cell_width(), term.cell_height()), (1, 1));
    term.resize(12, 4);

    for restore_primary in [false, true] {
        if restore_primary {
            term.process(b"\x1b[?1049l");
        }
        publish_terminal_snapshot(&mut term, &mut publisher);
        output.update();
        let snap = output.read();
        assert_eq!(snap.viewport_cols, 12);
        assert_eq!(snap.viewport_rows, 4);
        assert_eq!(snap.palette.fg, config.palette.fg);
        for row in &snap.rows {
            assert_eq!(row.cells.len(), 12);
            assert_eq!(row.attrs.len(), row.cells.len());
            assert_eq!(row.fg.len(), row.cells.len());
            assert_eq!(row.bg.len(), row.cells.len());
            assert!(row.fg.iter().all(|fg| *fg == config.palette.fg));
            assert!(row.bg.iter().all(|bg| *bg == config.palette.bg));
        }
    }
}
