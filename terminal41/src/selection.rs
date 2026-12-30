//! Text-selection model for mouse-driven copy.
//!
//! Selection endpoints use document row IDs, including completed command
//! blocks.

mod captured;
mod coords;
mod document;
mod endpoints;
mod model;
mod regex_scan;
pub mod search;
mod text;
mod word;

pub use captured::CapturedRow;
pub use captured::CapturedSelection;
pub(crate) use coords::absolute_row_to_local;
#[cfg(test)]
pub(crate) use coords::active_screen_row_at_viewport_row;
pub(crate) use coords::active_viewport;
#[cfg(test)]
use coords::rendered_screen_row_at_viewport_row;
pub use document::extend_document_selection;
pub use document::extend_rendered_selection;
#[cfg(test)]
pub(crate) use document::extend_selection;
#[cfg(test)]
pub(crate) use document::extend_selection_from_start;
#[cfg(test)]
pub(crate) use document::is_cell_selected;
pub use document::is_rendered_cell_selected;
pub(crate) use document::is_rendered_row_cell_selected;
pub use document::rendered_document_row_at_viewport_row;
pub(crate) use document::rendered_row_ref;
pub(crate) use document::rendered_selection_point;
pub use document::restart_document_selection;
pub use document::start_document_selection;
pub use document::start_rendered_selection;
#[cfg(test)]
pub(crate) use document::start_selection;
pub use model::Selection;
pub use model::SelectionExtend;
pub use model::SelectionMode;
pub use model::SelectionPoint;
pub use search::SearchMode;
pub use search::SearchResults;
pub use search::close_search;
#[cfg(test)]
pub(crate) use search::is_cell_active_match;
#[cfg(test)]
pub(crate) use search::is_cell_match;
pub(crate) use search::is_document_cell_active_match;
pub(crate) use search::is_document_cell_match;
pub use search::open_search;
pub use search::open_search_with_mode;
pub use search::search_active;
pub use search::search_state;
#[cfg(test)]
pub(crate) use text::MAX_SELECTION_BASELINE_BYTES;
#[cfg(test)]
pub(crate) use text::ROWS_COMPARED;
pub(crate) use text::RowBaselineStore;
pub(crate) use text::SelectionTextBaseline;
pub use text::copy_selection;
pub(crate) use text::editable_selection_rows;
pub use text::selection_text;

#[cfg(test)]
mod integration_tests {
    use clip41::Clipboard;
    use clip41::ClipboardKind;

    use super::*;
    use crate::test_support::TestTerm;
    use crate::view::SearchAction;

    fn write_row(
        term: &mut TestTerm,
        screen_row: u32,
        text: &str,
    ) {
        term.process(format!("\x1b[{};1H", screen_row + 1).as_bytes());
        term.process(text.as_bytes());
    }

    #[test]
    fn shrinking_height_clears_only_selections_on_removed_archived_sized_text() {
        for (col, selected, retained) in [(0, "A", None), (3, "B", Some("B"))] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            term.process(b"\x1b]66;s=2;A\x07 B\r\n\r\n\x1b]133;A\x07prompt");
            assert_eq!(term.pane.active.archive.blocks().len(), 1);
            let selection =
                start_document_selection(term.active(), 0, col, SelectionMode::Word).unwrap();
            term.set_selection(Some(selection));
            assert_eq!(
                selection_text(term.selection(), term.active()).as_deref(),
                Some(selected)
            );

            term.resize(8, 1);

            assert_eq!(term.has_selection(), retained.is_some());
            assert_eq!(
                selection_text(term.selection(), term.active()).as_deref(),
                retained
            );
        }
    }

    #[test]
    fn copy_excludes_inaccessible_backing_cells_on_double_width_rows() {
        let mut term = TestTerm::new(9, 3, 100, 16, 8);
        term.process(b"\x1b#6ABCD\r\nE\x1b[88;1;5;1;5$x");
        assert_eq!(term.cell_char(0, 4), 'X');
        let screen = &term.inner.pane.active;
        let first = SelectionPoint { row: 0, col: 0 };
        for (mode, head, expected) in [
            (SelectionMode::Line, first, "ABCD"),
            (
                SelectionMode::Exact,
                SelectionPoint { row: 0, col: 4 },
                "ABCD",
            ),
            (
                SelectionMode::Char,
                SelectionPoint { row: 1, col: 0 },
                "ABCD\nE",
            ),
        ] {
            let selection = Selection {
                anchor: first,
                head,
                mode,
                origin: first,
            };
            assert_eq!(
                selection_text(Some(&selection), screen).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn narrowing_does_not_reflow_inaccessible_double_width_cells() {
        let mut term = TestTerm::new(9, 3, 100, 16, 8);
        term.process(b"\x1b#6ABCD\r\nE\x1b[88;1;5;1;5$x");
        assert_eq!(term.cell_char(0, 4), 'X');

        term.resize(4, 3);

        let anchor = SelectionPoint { row: 0, col: 0 };
        let selection = Selection {
            anchor,
            head: SelectionPoint { row: 2, col: 0 },
            mode: SelectionMode::Char,
            origin: anchor,
        };
        assert_eq!(
            selection_text(Some(&selection), &term.pane.active).as_deref(),
            Some("ABCD\nE")
        );
    }

    #[test]
    fn erase_to_start_breaks_a_wrap_from_scrollback() {
        for cursor in [b"\x1b[1;4H", b"\x1b[2;4H"] {
            let mut term = TestTerm::new(4, 2, 100, 16, 8);
            term.process(b"ABCDE\r\nX");
            term.process(cursor);
            term.process(b"\x1b[1J\x1b[HNEW");

            let anchor = SelectionPoint { row: 0, col: 0 };
            let selection = Selection {
                anchor,
                head: SelectionPoint { row: 1, col: 2 },
                mode: SelectionMode::Char,
                origin: anchor,
            };
            assert_eq!(
                selection_text(Some(&selection), &term.pane.active).as_deref(),
                Some("ABCD\nNEW")
            );
        }
    }

    #[test]
    fn repeated_width_changes_preserve_the_full_logical_line() {
        let mut term = TestTerm::new(8, 9, 100, 16, 8);
        let text = "abcdefghijklmnopqrstu";
        term.process(text.as_bytes());

        for width in [8, 11, 6, 4, 24] {
            term.inner.resize(width, 9);
            let screen = &term.inner.pane.active;
            let offset = term.inner.viewport_offset();
            let mut selection = start_selection(
                screen,
                &term.inner.pane.viewport,
                offset,
                0,
                0,
                SelectionMode::Char,
            )
            .unwrap();
            selection = extend_selection(
                &selection,
                screen,
                &term.inner.pane.viewport,
                offset,
                20 % width,
                20 / width,
            )
            .unwrap();
            assert_eq!(
                selection_text(Some(&selection), screen).as_deref(),
                Some(text),
                "width {width}"
            );
        }
    }

    #[test]
    fn deleting_a_wrapped_continuation_keeps_unrelated_lines_separate() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"ABCDE\r\nXYZ\x1b[2;1H\x1b[M");
        term.pane.clipboard = Clipboard::in_memory();

        for width in [4, 8] {
            term.resize(width, 4);
            let screen = &term.inner.pane.active;
            let viewport = &term.inner.pane.viewport;
            let offset = term.inner.viewport_offset();
            let start =
                start_selection(screen, viewport, offset, 0, 0, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, screen, viewport, offset, 2, 1);
            term.set_selection(selection);
            term.copy_selection(ClipboardKind::Clipboard);
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
                Some("ABCD\nXYZ"),
                "width {width}"
            );
        }
    }

    #[test]
    fn clearing_the_viewport_keeps_scrollback_separate_from_new_text() {
        for erase in ["\x1b[2J", "\x1b[0J"] {
            let mut term = TestTerm::new(4, 2, 100, 16, 8);
            term.process(format!("ABCDE\r\nX\x1b[H{erase}NEW").as_bytes());

            assert_copied_text(&mut term, 1, 2, "ABCD\nNEW");
            term.resize(8, 2);
            assert_copied_text(&mut term, 1, 2, "ABCD\nNEW");
        }
    }

    #[test]
    fn explicit_line_feed_breaks_an_existing_wrap() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"ABCDE\x1b[H1234\r\nXYZ");

        assert_copied_text(&mut term, 1, 2, "1234\nXYZ");
        term.resize(8, 4);
        assert_copied_text(&mut term, 1, 2, "1234\nXYZ");
    }

    #[test]
    fn inserting_a_line_keeps_it_separate_from_the_wrapped_line_above() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"ABCDE\x1b[2;1H\x1b[LXYZ");

        assert_copied_text(&mut term, 2, 0, "ABCD\nXYZ\nE");
        term.resize(8, 4);
        assert_copied_text(&mut term, 2, 0, "ABCD\nXYZ\nE");
    }

    #[test]
    fn scrolling_up_breaks_the_wrap_into_a_fixed_footer() {
        for command in [b"\x1b[S", b"\x1b[M"] {
            for (region, footer, expected) in [
                (b"\x1b[2;3r\x1b[2;1H".as_slice(), 3, "\nABCD\nXYZ\nE"),
                (b"\x1b[1;3r", 4, "\n\nABCD\nXYZ\nE"),
            ] {
                let mut term = TestTerm::new(4, 4, 100, 16, 8);
                term.process(b"\x1b[3;1HABCDE");
                term.process(region);
                term.process(command);
                term.process(b"\x1b[3;1HXYZ");

                assert_copied_text(&mut term, footer, 0, expected);
                term.resize(8, 4);
                assert_copied_text(&mut term, footer, 0, expected);
            }
        }
    }

    #[test]
    fn automatic_wrap_scrolls_into_the_new_row_above_a_fixed_footer() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"\x1b[4;1HEND\x1b[2;3r\x1b[3;1HABCDE");
        assert_copied_text(&mut term, 3, 2, "\nABCDE\nEND");
    }

    #[test]
    fn scrolling_down_discards_the_wrap_into_the_removed_row() {
        for command in [b"\x1b[L", b"\x1b[T"] {
            let mut term = TestTerm::new(4, 4, 100, 16, 8);
            term.process(b"ABCDE\r\nXYZ\x1b[1;2r");
            term.process(command);

            assert_copied_text(&mut term, 2, 2, "\nABCD\nXYZ");
            term.resize(8, 4);
            assert_copied_text(&mut term, 2, 2, "\nABCD\nXYZ");
        }
    }

    #[test]
    fn scrolling_down_preserves_wraps_between_rows_that_move_together() {
        for command in [b"\x1b[L", b"\x1b[T"] {
            let mut term = TestTerm::new(4, 4, 100, 16, 8);
            term.process(b"ABCDEFGHI\r\nXYZ\x1b[1;3r");
            term.process(command);

            assert_copied_text(&mut term, 3, 2, "\nABCDEFGH\nXYZ");
            term.resize(8, 4);
            assert_copied_text(&mut term, 2, 2, "\nABCDEFGH\nXYZ");
        }
    }

    #[test]
    fn clearing_part_of_the_viewport_keeps_the_wrap_into_the_edited_row() {
        let mut term = TestTerm::new(4, 2, 100, 16, 8);
        term.process(b"ABCDE\r\nX\x1b[1;2H\x1b[JNEW");

        assert_copied_text(&mut term, 1, 3, "ABCDENEW");
        term.resize(8, 2);
        assert_copied_text(&mut term, 0, 7, "ABCDENEW");
    }

    fn assert_copied_text(
        term: &mut TestTerm,
        end_row: u64,
        end_col: u32,
        expected: &str,
    ) {
        let anchor = SelectionPoint { row: 0, col: 0 };
        term.pane.clipboard = Clipboard::in_memory();
        term.set_selection(Some(Selection {
            anchor,
            head: SelectionPoint {
                row: end_row,
                col: end_col,
            },
            mode: SelectionMode::Char,
            origin: anchor,
        }));
        term.copy_selection(ClipboardKind::Clipboard);
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some(expected),
            "width {}",
            term.pane.viewport.cols
        );
    }

    #[test]
    fn copying_a_wrapped_wide_glyph_skips_padding_but_keeps_printed_spaces() {
        for prefix in ["abc", "ab ", "abc "] {
            let text = format!("{prefix}\u{754c}x");
            let mut term = TestTerm::new(4, 4, 100, 16, 8);
            term.process(text.as_bytes());
            term.pane.clipboard = Clipboard::in_memory();

            for (width, end_col, end_row) in [(4, 2, 1), (8, prefix.len() as u32 + 2, 0)] {
                term.inner.resize(width, 4);
                let offset = term.inner.viewport_offset();
                let selection = start_selection(
                    &term.inner.pane.active,
                    &term.inner.pane.viewport,
                    offset,
                    0,
                    0,
                    SelectionMode::Char,
                )
                .unwrap();
                let selection = extend_selection(
                    &selection,
                    &term.inner.pane.active,
                    &term.inner.pane.viewport,
                    offset,
                    end_col,
                    end_row,
                );
                term.set_selection(selection);
                term.copy_selection(ClipboardKind::Clipboard);
                assert_eq!(
                    term.pane.clipboard.get(ClipboardKind::Clipboard),
                    Some(text.clone())
                );
            }
        }
    }

    #[test]
    fn start_selection_char_mode_is_empty_initially() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            1,
            SelectionMode::Char,
        );
        assert!(term.view.selection.is_some());
        assert!(!term.has_selection());
    }

    #[test]
    fn viewport_mouse_row_maps_to_bottom_aligned_active_row() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        write_row(&mut term, 0, "hello");

        assert_eq!(
            rendered_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                0,
            ),
            None
        );
        assert_eq!(
            rendered_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                2,
            ),
            Some(0)
        );
        let row = active_screen_row_at_viewport_row(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
        )
        .unwrap();
        assert_eq!(row, 0);
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            row,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            4,
            row,
        );

        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn viewport_mouse_row_does_not_select_completed_command_blocks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"old");
        term.process(b"\x1b]133;A\x07new");

        assert_eq!(
            rendered_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                1,
            ),
            Some(0)
        );
        assert_eq!(
            active_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                1,
            ),
            None
        );
        assert_eq!(
            active_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                3,
            ),
            Some(0)
        );
    }

    #[test]
    fn viewport_mouse_row_maps_to_active_row_after_multiple_command_blocks() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");

        assert_eq!(
            active_screen_row_at_viewport_row(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                4,
            ),
            Some(0)
        );
    }

    #[test]
    fn viewport_mouse_row_selects_visible_active_rows_after_scrollback() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07zero\r\none\r\ntwo\r\nthree\r\nfour");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert_eq!(term.pane.active.grid.rows.len(), 5);
        for (offset, expected) in [
            (0, [Some("two"), Some("three"), Some("four")]),
            (1, [Some("one"), Some("two"), Some("three")]),
            (3, [None, Some("zero"), Some("one")]),
        ] {
            term.set_viewport_offset(offset);
            let screen = &term.pane.active;
            let viewport = &term.pane.viewport;
            let current_offset = term.viewport_offset();
            for (viewport_row, expected) in expected.into_iter().enumerate() {
                let selection = active_screen_row_at_viewport_row(
                    screen,
                    viewport,
                    current_offset,
                    viewport_row as u32,
                )
                .and_then(|row| {
                    start_selection(
                        screen,
                        viewport,
                        current_offset,
                        0,
                        row,
                        SelectionMode::Line,
                    )
                });
                assert_eq!(
                    selection_text(selection.as_ref(), screen).as_deref(),
                    expected,
                    "viewport row {viewport_row} at scroll offset {offset}",
                );
            }
        }
    }

    #[test]
    fn rendered_mouse_selection_can_copy_completed_command_blocks() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");

        term.inner.view.selection = start_rendered_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_rendered_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            2,
        );

        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("one\n\ntwo")
        );
    }

    #[test]
    fn backward_word_drag_copies_across_completed_block_separator() {
        let mut term = TestTerm::new(12, 5, 100, 16, 8);
        term.process(b"first word\x1b]133;A\x07");
        term.process(b"second word\x1b]133;A\x07third");

        let screen = &term.pane.active;
        let origin = start_document_selection(screen, 2, 2, SelectionMode::Word).unwrap();
        let selection = extend_document_selection(&origin, screen, 0, 8).unwrap();

        assert_eq!(selection.anchor, SelectionPoint { row: 2, col: 5 });
        assert_eq!(selection.head, SelectionPoint { row: 0, col: 6 });
        assert_eq!(
            selection_text(Some(&selection), screen).as_deref(),
            Some("word\n\nsecond")
        );
    }

    #[test]
    fn bottom_aligned_rendered_mouse_selection_can_copy_visible_blocks() {
        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");

        term.inner.view.selection = start_rendered_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            3,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_rendered_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            5,
        );

        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("one\n\ntwo")
        );
    }

    #[test]
    fn rendered_mouse_selection_uses_active_grid_on_alt_screen() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");
        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[Halpha\r\nbeta");

        term.inner.view.selection = start_rendered_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_rendered_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            3,
            1,
        );

        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("alpha\nbeta")
        );
    }

    #[test]
    fn terminal_column_request_clears_selection_before_host_acknowledgement() {
        let mut term = TestTerm::new(132, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(&[b'A'; 132]);
        term.process(b"BC");
        let selection = start_rendered_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            23,
            SelectionMode::Char,
        )
        .unwrap();
        let selection = extend_rendered_selection(
            &selection,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            23,
        );
        term.set_selection(selection);
        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("BC")
        );
        let revision = term.selection_revision();

        term.process(b"\x1b[80$|");
        let (cols, rows) = term.take_pending_host_resize().unwrap();
        assert_eq!((cols, rows), (80, 24));
        assert!(term.selection().is_none());
        assert_eq!(term.selection_revision(), revision + 1);
        term.resize(cols, rows);
        assert!(term.selection().is_none());
        assert_eq!(term.selection_revision(), revision + 1);
    }

    #[test]
    fn rendered_mouse_selection_uses_retained_active_rows_after_scrollback_recycling() {
        let mut term = TestTerm::new(8, 3, 2, 16, 8);
        for i in 0..8 {
            term.process(format!("line{i}\r\n").as_bytes());
        }
        term.process(b"tail");
        assert!(term.inner.pane.active.grid.total_popped > 0);

        let bottom_row = term.inner.pane.viewport.rows - 1;
        term.inner.view.selection = start_rendered_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            bottom_row,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_rendered_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            3,
            bottom_row,
        );

        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("tail")
        );

        let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(&snap.rows.last().unwrap().selected[..4], &[true; 4]);
    }

    #[test]
    fn word_selection_snaps_to_boundaries() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        write_row(&mut term, 0, "hello world");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
            SelectionMode::Word,
        );
        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn line_selection_covers_full_row_through_test_term() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"hello world  ");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            5,
            0,
            SelectionMode::Line,
        );
        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("hello world  ")
        );
    }

    #[test]
    fn selection_spans_rows_with_newline_separator() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"abc  \r\ndef");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            1,
        );
        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("abc  \ndef")
        );
    }

    #[test]
    fn selection_can_extend_into_scrolled_history() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        for i in 0..6 {
            term.process(format!("line{i}\r\n").as_bytes());
        }
        term.process(b"tail");
        assert!(term.pane.active.grid.scrollback_len(&term.pane.viewport) > 0);

        let live_bottom = term.pane.viewport.rows - 1;
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            3,
            live_bottom,
            SelectionMode::Char,
        );
        let origin = term.inner.view.selection.as_ref().unwrap().origin;

        term.scroll_viewport_up(1);
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
        );

        let selection = term.inner.view.selection.as_ref().unwrap();
        let (start, end) = selection.ordered();
        assert!(start.row < origin.row);
        assert_eq!(end, origin);
        assert!(
            selection_text(Some(selection), &term.inner.pane.active)
                .unwrap()
                .contains("tail")
        );
    }

    #[test]
    fn shift_extension_uses_selection_start_after_viewport_scroll() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        for i in 0..6 {
            term.process(format!("line{i}\r\n").as_bytes());
        }
        term.process(b"tail");

        let live_bottom = term.pane.viewport.rows - 1;
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            live_bottom,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            3,
            live_bottom,
        );
        let original_start = term.inner.view.selection.as_ref().unwrap().ordered().0;

        term.scroll_viewport_up(1);
        term.inner.view.selection = extend_selection_from_start(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            4,
            0,
        );

        let selection = term.inner.view.selection.as_ref().unwrap();
        assert_eq!(selection.anchor, original_start);
        assert_eq!(selection.origin, original_start);
        assert_eq!(
            selection.head,
            SelectionPoint {
                row: coords::screen_row_to_absolute(
                    &term.inner.pane.active,
                    &term.inner.pane.viewport,
                    term.viewport_offset(),
                    0
                ),
                col: 4,
            }
        );
    }

    #[test]
    fn selection_drags_backwards_flips_anchor_head() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        write_row(&mut term, 0, "hello world");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            8,
            0,
            SelectionMode::Word,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
        );
        assert_eq!(
            selection_text(term.inner.view.selection.as_ref(), &term.inner.pane.active).as_deref(),
            Some("hello world")
        );
    }

    #[test]
    fn is_cell_selected_matches_contains() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        write_row(&mut term, 0, "abcdefghij");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            5,
            0,
        );
        assert!(!is_cell_selected(
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            1,
        ));
        assert!(is_cell_selected(
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            2,
        ));
        assert!(is_cell_selected(
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            5,
        ));
        assert!(!is_cell_selected(
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            6
        ));
        assert!(!is_cell_selected(
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            3,
        ));
    }

    #[test]
    fn search_close_promotes_active_match_to_selection() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        write_row(&mut term, 0, "abc foo def");
        term.open_search();
        term.update_search(SearchAction::Append("foo"));
        term.refresh_search_for_test(None);
        term.update_search(SearchAction::Close);
        let selection = term.inner.view.selection.as_ref();
        for col in 0..11 {
            assert_eq!(
                is_rendered_cell_selected(selection, 0, col),
                (4..=6).contains(&col)
            );
        }
    }

    #[test]
    fn search_close_without_matches_leaves_prior_selection() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        write_row(&mut term, 0, "hello world");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            4,
            0,
        );
        assert!(term.has_selection());
        term.open_search();
        term.update_search(SearchAction::Append("nonexistent"));
        term.refresh_search_for_test(None);
        term.update_search(SearchAction::Close);
        assert!(is_cell_selected(
            term.view.selection.as_ref(),
            &term.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0
        ));
        assert!(is_cell_selected(
            term.view.selection.as_ref(),
            &term.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            4
        ));
    }

    #[test]
    fn copy_selection_writes_to_clipboard() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.pane.clipboard = Clipboard::in_memory();
        write_row(&mut term, 0, "copy-me");
        term.inner.view.selection = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Char,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            6,
            0,
        );
        term.inner.view.selection = extend_selection(
            term.inner.view.selection.as_ref().unwrap(),
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            6,
            0,
        );
        copy_selection(
            &term.inner.pane.clipboard,
            term.inner.view.selection.as_ref(),
            &term.inner.pane.active,
            ClipboardKind::Clipboard,
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("copy-me")
        );
        assert!(term.has_selection());
    }

    #[test]
    fn block_selection_copies_column_rectangle_in_all_drag_directions() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"abcdef\r\n123456\r\nABCDEF");
        let corners = [
            ((1, 0), (3, 2)),
            ((3, 2), (1, 0)),
            ((3, 0), (1, 2)),
            ((1, 2), (3, 0)),
        ];
        for ((c0, r0), (c1, r1)) in corners {
            let start = start_selection(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                c0,
                r0,
                SelectionMode::Block,
            )
            .unwrap();
            assert!(start.is_empty());
            let sel = extend_selection(
                &start,
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset(),
                c1,
                r1,
            )
            .unwrap();
            assert_eq!(
                selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
                Some("bcd\n234\nBCD")
            );
            term.set_selection(Some(sel));
            let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
            for row in snap.rows.iter().take(3) {
                assert_eq!(&row.selected[..6], &[false, true, true, true, false, false]);
            }
        }
    }

    #[test]
    fn block_selection_separates_soft_wrapped_rows_with_newlines() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"abcdefghijkl");
        assert!(term.visible_row(0).wrapped);
        assert!(term.visible_row(1).wrapped);

        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            2,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
            Some("bc\nfg\njk")
        );
    }

    #[test]
    fn block_selection_trims_unprinted_padding_and_keeps_printed_spaces_and_blank_rows() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        // Row 0 has printed trailing spaces; row 1 is shorter (blank inside
        // cols 2..=5); row 2 has text up to col 3 followed by unprinted cells.
        term.process(b"ab  \r\nx\r\n0123");
        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            5,
            2,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
            Some("b  \n\n123")
        );
    }

    #[test]
    fn block_selection_matches_wide_character_highlights_and_copied_text() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process("a\u{754c}b\r\n0123".as_bytes());

        // Left edge lands on the continuation cell (col 2) of the wide glyph:
        // neither half is highlighted and only 'b' is copied on row 0.
        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            3,
            1,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
            Some("b\n23")
        );
        term.set_selection(Some(sel));
        let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(&snap.rows[0].selected[..4], &[false, false, false, true]);
        assert_eq!(&snap.rows[1].selected[..4], &[false, false, true, true]);

        // Right edge lands on the anchor cell (col 1) of the wide glyph: both
        // halves are highlighted and the wide glyph is copied on row 0.
        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            1,
            1,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
            Some("a\u{754c}\n01")
        );
        term.set_selection(Some(sel));
        let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(&snap.rows[0].selected[..4], &[true, true, true, false]);
        assert_eq!(&snap.rows[1].selected[..4], &[true, true, false, false]);
    }

    #[test]
    fn block_selection_aligns_double_width_rows_and_excludes_hidden_cells() {
        let mut term = TestTerm::new(9, 3, 100, 16, 8);
        term.process(b"01234567\r\n\x1b#6ABCD\r\nabcdefgh\x1b[88;2;5;2;5$x");
        assert_eq!(term.cell_char(1, 4), 'X');

        // Screen columns 2..=5 cover '2345', double-width 'BC', and 'cdef'.
        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            5,
            2,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&sel), &term.inner.pane.active).as_deref(),
            Some("2345\nBC\ncdef")
        );
        term.set_selection(Some(sel));
        let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(
            &snap.rows[0].selected[..8],
            &[false, false, true, true, true, true, false, false]
        );
        assert_eq!(&snap.rows[1].selected[..4], &[false, true, true, false]);
        assert_eq!(
            &snap.rows[2].selected[..8],
            &[false, false, true, true, true, true, false, false]
        );

        // Extending to physical column 8 still excludes the inaccessible cell
        // 'X'.
        let full = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            8,
            2,
        )
        .unwrap();
        assert_eq!(
            selection_text(Some(&full), &term.inner.pane.active).as_deref(),
            Some("234567\nBCD\ncdefgh")
        );
    }

    #[test]
    fn block_selection_watch_ignores_outside_columns_and_invalidates_inside_edits() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"01234567\r\n\x1b#6ABCD\r\nabcdefgh");
        let start = start_selection(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            2,
            0,
            SelectionMode::Block,
        )
        .unwrap();
        let sel = extend_selection(
            &start,
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
            5,
            2,
        )
        .unwrap();
        term.set_selection(Some(sel));
        let revision = term.selection_revision();

        // Edits strictly outside columns 2..=5 do not even compare rows.
        ROWS_COMPARED.set(0);
        term.process(b"\x1b[1;1HZ\x1b[3;8HY\x1b[2;1HQ");
        assert_eq!(ROWS_COMPARED.get(), 0);
        assert_eq!(term.selection_revision(), revision);
        assert_eq!(
            selection_text(term.selection(), term.active()).as_deref(),
            Some("2345\nBC\ncdef")
        );

        // Editing logical column 1 ('B', physical columns 2..=3) on the
        // double-width row invalidates the rectangular selection.
        term.process(b"\x1b[2;2H!");
        assert!(term.selection().is_none());
    }

    #[test]
    fn block_selection_copies_across_completed_command_block_separator() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(
            b"\x1b]133;A\x07$ echo\r\n\x1b]133;C\x07hello\x1b]133;D;0\x07\x1b]133;A\x07$ next",
        );
        let start = start_document_selection(term.active(), 0, 2, SelectionMode::Block).unwrap();
        let sel = extend_document_selection(&start, term.active(), 3, 5).unwrap();
        assert_eq!(
            selection_text(Some(&sel), term.active()).as_deref(),
            Some("echo\nllo\n\nnext")
        );
    }
}
