mod tests {
    use renderer41::frame_state::apply_sticky_prompt;
    use terminal41::RowSnapshot;
    use terminal41::TermSnapshot;
    use terminal41::Terminal;
    use terminal41::sticky_prompt_for_snapshot;
    use terminal41::view;

    fn snapshot_row_text(row: &RowSnapshot) -> String {
        row.cells.concat()
    }

    fn terminal_snapshot(terminal: &mut Terminal) -> TermSnapshot {
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(terminal);
        terminal41::publish_terminal_snapshot(terminal, &mut publisher);
        output.update();
        output.read().as_ref().clone()
    }

    fn open_search_and_finish_scan(
        terminal: &mut Terminal,
        query: &str,
    ) {
        terminal.update_search(view::SearchAction::Open);
        terminal.update_search(view::SearchAction::Append(query));

        // Finishing the scan can recenter the viewport. Each snapshot scans at
        // least one remaining row.
        let rendered_rows = view::rendered_rows_len(terminal.active(), terminal.viewport());
        for _ in 0..=rendered_rows {
            let snap = terminal_snapshot(terminal);
            if snap.search.as_ref().expect("open search").results
                != terminal41::SearchResults::Pending
            {
                return;
            }
        }
        panic!("search did not finish for {query:?}");
    }

    fn terminal_with_completed_block() -> Terminal {
        terminal_with_completed_block_rows(4)
    }

    fn terminal_with_completed_block_rows(rows: u32) -> Terminal {
        let mut terminal = Terminal::new(
            8,
            rows,
            100,
            config41::StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            16,
            8,
            config41::ColorPalette::default(),
        );
        let mut processor = terminal41::TerminalProcessor::new();

        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07$ abc\x1b]133;B\x07");
        processor.process_bytes(&mut terminal, b"\r\n\x1b]133;C\x07out1");
        processor.process_bytes(&mut terminal, b"\r\nout2\r\nout3\r\nout4\r\nout5\r\nout6");
        processor.process_bytes(&mut terminal, b"\x1b]133;D;0\x07");
        processor.process_bytes(&mut terminal, b"\x1b]133;A\x07$ ");
        terminal
    }

    #[test]
    fn sticky_prompt_is_applied_as_render_snapshot_postprocess() {
        let mut terminal = terminal_with_completed_block();
        let target_top = 4;
        let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
            .saturating_sub(terminal.viewport().rows);
        terminal.set_viewport_offset(max_top.saturating_sub(target_top));

        let mut snap = terminal_snapshot(&mut terminal);
        let sticky_prompt = sticky_prompt_for_snapshot(&terminal, &snap);
        apply_sticky_prompt(&mut snap, sticky_prompt.map(Into::into));

        assert_eq!(snapshot_row_text(&snap.rows[0]), "$ abc   ");
        assert!(snap.rows[0].prompt_start);
        assert_eq!(snapshot_row_text(&snap.rows[1]), "out5    ");
        assert_eq!(snapshot_row_text(&snap.rows[2]), "out6    ");
        assert_eq!(snapshot_row_text(&snap.rows[3]).trim_end(), "");
    }

    #[test]
    fn one_content_row_never_gets_replaced_by_the_pinned_prompt() {
        for status in [false, true] {
            let mut terminal = terminal_with_completed_block();
            let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
                .saturating_sub(terminal.viewport().rows);
            terminal.set_viewport_offset(max_top.saturating_sub(4));
            let snap = terminal_snapshot(&mut terminal);
            let sticky = sticky_prompt_for_snapshot(&terminal, &snap).expect("prompt above output");
            if status {
                let mut processor = terminal41::TerminalProcessor::new();
                processor.process_bytes(&mut terminal, b"\x1b[1$~");
            }
            terminal.resize(8, 1 + u32::from(status));
            let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
                .saturating_sub(1);
            terminal.set_viewport_offset(max_top.saturating_sub(4));
            let mut snap = terminal_snapshot(&mut terminal);
            assert_eq!(snap.viewport_rows, 1);
            assert_eq!(snap.status_line_row, status.then_some(1));
            assert_eq!(snapshot_row_text(&snap.rows[0]), "out4    ");
            assert!(sticky_prompt_for_snapshot(&terminal, &snap).is_none());
            apply_sticky_prompt(&mut snap, Some(sticky.into()));
            assert!(!snap.rows[0].sticky_prompt);
            assert_eq!(snapshot_row_text(&snap.rows[0]), "out4    ");
        }
    }

    #[test]
    fn sticky_prompt_does_not_cover_search_results() {
        let mut terminal = terminal_with_completed_block();
        open_search_and_finish_scan(&mut terminal, "out");
        let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
            .saturating_sub(terminal.viewport().rows);
        terminal.set_viewport_offset(max_top.saturating_sub(4));
        let mut snap = terminal_snapshot(&mut terminal);
        assert!(snap.rows[0].matched[0]);
        let sticky_prompt = sticky_prompt_for_snapshot(&terminal, &snap);
        assert!(sticky_prompt.is_some());
        apply_sticky_prompt(&mut snap, sticky_prompt.map(Into::into));
        assert_eq!(snapshot_row_text(&snap.rows[0]), "out4    ");
        assert!(snap.rows[0].matched[0]);
    }

    #[test]
    fn sticky_prompt_highlights_its_own_search_match() {
        let mut terminal = terminal_with_completed_block();
        open_search_and_finish_scan(&mut terminal, "abc");
        let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
            .saturating_sub(terminal.viewport().rows);
        terminal.set_viewport_offset(max_top.saturating_sub(4));
        let mut snap = terminal_snapshot(&mut terminal);
        let sticky = sticky_prompt_for_snapshot(&terminal, &snap);
        assert_eq!(snap.visuals.sticky_prompt.as_deref(), sticky.as_ref());
        apply_sticky_prompt(&mut snap, sticky.map(Into::into));
        assert!(snap.rows[0].sticky_prompt);
        assert_eq!(
            &snap.rows[0].matched[..5],
            &[false, false, true, true, true]
        );
        assert_eq!(snap.rows[0].active_match, snap.rows[0].matched);
    }

    #[test]
    fn prompt_row_does_not_stick_when_viewport_starts_on_prompt() {
        let mut terminal = terminal_with_completed_block();
        let max_top = (view::rendered_rows_len(terminal.active(), terminal.viewport()) as u32)
            .saturating_sub(terminal.viewport().rows);
        terminal.set_viewport_offset(max_top);

        let snap = terminal_snapshot(&mut terminal);

        assert!(sticky_prompt_for_snapshot(&terminal, &snap).is_none());
    }

    #[test]
    fn sticky_prompt_replaces_separator_at_live_bottom() {
        let mut terminal = terminal_with_completed_block_rows(2);
        terminal.set_viewport_offset(0);
        terminal.invalidate_snapshot_rows();

        let mut snap = terminal_snapshot(&mut terminal);
        let sticky_prompt = sticky_prompt_for_snapshot(&terminal, &snap);

        assert!(snap.rows[0].block_separator);
        assert!(sticky_prompt.is_some());

        apply_sticky_prompt(&mut snap, sticky_prompt.map(Into::into));

        assert_eq!(snapshot_row_text(&snap.rows[0]), "$ abc   ");
        assert!(snap.rows[0].prompt_start);
        assert_eq!(snapshot_row_text(&snap.rows[1]).trim_end(), "$");
    }

    #[test]
    fn sticky_prompt_does_not_push_live_cursor_offscreen() {
        let mut terminal = terminal_with_completed_block();
        terminal.set_viewport_offset(0);
        terminal.invalidate_snapshot_rows();

        let mut snap = terminal_snapshot(&mut terminal);
        let sticky_prompt = sticky_prompt_for_snapshot(&terminal, &snap);

        assert!(sticky_prompt.is_some());
        assert_eq!(snap.cursor, Some((terminal.viewport().rows - 1, 2)));
        assert_eq!(snapshot_row_text(snap.rows.last().unwrap()).trim_end(), "$");

        apply_sticky_prompt(&mut snap, sticky_prompt.map(Into::into));

        assert_eq!(snapshot_row_text(&snap.rows[0]), "$ abc   ");
        assert!(snap.rows[0].prompt_start);
        assert_eq!(snap.cursor, Some((terminal.viewport().rows - 1, 2)));
        assert_eq!(snapshot_row_text(snap.rows.last().unwrap()).trim_end(), "$");
    }

    #[test]
    fn sticky_prompt_selection_uses_absolute_active_rows_after_completed_blocks() {
        let mut terminal = terminal_with_completed_block_rows(3);
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(
            &mut terminal,
            b"hit\x1b]133;B\x07\r\n\x1b]133;C\x07out1\r\nout2\r\nout3\r\nout4\r\nout5\r\nout6",
        );

        for (query, expected) in [
            ("hit", [false, false, true, true, true, false, false, false]),
            ("out4", [false; 8]),
        ] {
            open_search_and_finish_scan(&mut terminal, query);
            terminal.update_search(view::SearchAction::Close);
            terminal.set_viewport_offset(0);
            let mut snap = terminal_snapshot(&mut terminal);
            let sticky =
                sticky_prompt_for_snapshot(&terminal, &snap).expect("active prompt above output");
            assert_eq!(snapshot_row_text(&sticky), "$ hit   ");
            assert_eq!(
                sticky.selected, expected,
                "selection from search for {query}"
            );
            apply_sticky_prompt(&mut snap, Some(sticky.into()));
            assert_eq!(snap.rows[0].selected, expected);
        }
    }
}
