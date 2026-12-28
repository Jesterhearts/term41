use config41::default_bg;
use config41::default_fg;
use font41::attrs::CellAttrs;
use palette::Srgb;

use super::*;
use crate::parser::test_support::*;
use crate::selection::SelectionMode;
use crate::selection::start_rendered_selection;
use crate::test_support::TestTerm;

#[test]
fn window_requests_include_status_rows_and_bound_allocations() {
    let mut t = TestTerm::new_80x24();
    t.allow_host_resize();
    t.process(b"\x1b[8;0;80t");
    assert!(t.take_pending_host_resize().is_none());
    t.process(b"\x1b[8;256;2048t");
    assert_eq!(t.take_pending_host_resize(), Some((2048, 256)));
    t.process(b"\x1b[8;257;2048t\x1b[8;1025;512t\x1b[8;1;2049t");
    assert!(t.take_pending_host_resize().is_none());
    t.pane.protocol.monitor_pixels = Some((t.cell_width() * 120, t.cell_height() * 50));
    t.process(b"\x1b[2$~\x1b[8;24;80t");
    assert_eq!(t.take_pending_host_resize(), Some((80, 25)));
    t.process(b"\x1b[8;;100t");
    assert_eq!(t.take_pending_host_resize(), Some((100, 50)));
    t.process(b"\x1b[8;30;t");
    assert_eq!(t.take_pending_host_resize(), Some((120, 31)));
}

#[test]
fn window_operations_distinguish_monitor_and_current_grid() {
    let mut t = TestTerm::new(80, 24, 0, 16, 8);
    t.process(b"\x1b[19t\x1b[8;30;100t");
    assert!(t.effects.host_bytes.is_empty());
    assert!(t.take_pending_host_resize().is_none());
    t.pane.protocol.monitor_pixels = Some((1920, 1080));
    t.process(b"\x1b[19t");
    assert_eq!(t.take_pending_output(), b"\x1b[9;67;240t");
    t.allow_host_resize();
    t.process(b"\x1b[8;30;100t\x1b[18t");
    assert_eq!(t.take_pending_host_resize(), Some((100, 30)));
    assert_eq!(t.take_pending_output(), b"\x1b[8;24;80t");
    t.process(b"\x1b[8;0;120t");
    assert_eq!(t.take_pending_host_resize(), Some((120, 67)));
    t.process(b"\x1b[8;65535;65535t\x1b[8;30;100;1t");
    assert!(t.take_pending_host_resize().is_none());
}

#[test]
fn checksum_reports_require_permission_and_use_the_requested_cells() {
    let mut t = TestTerm::new(10, 2, 0, 16, 8);
    t.process(b"ABC\x1b[1#y\x1b[1;1;1;1;1;3*y");
    assert!(t.effects.host_bytes.is_empty());
    t.pane.protocol.feature_permissions.screen_checksums = true;
    t.process(b"\x1b[1;1;1;1;1;3*y\x1b[7;1*y\r\x1b[1mA\x1b[2;1;1;1;1;10*y");
    t.process(b"\x1b[3#y\x1b[3;1;1;2;1;3*y");
    assert_eq!(
        t.effects.host_bytes,
        b"\x1bP1!~FF3A\x1b\\\x1bP7!~FF3A\x1b\\\x1bP2!~FEBA\x1b\\\x1bP3!~0085\x1b\\"
    );
}

#[test]
fn soft_reset_unlocks_the_keyboard_and_preserves_echo_and_scroll() {
    let mut t = TestTerm::new_80x24();
    assert!(!t.inner.echo_keyboard_input(b"a"));
    t.process(b"\x1b[2h\x1b[12l\x1b[?4h\x1b[2$p\x1b[12$p\x1b[?4$p");
    assert_eq!(t.take_pending_output(), b"\x1b[2;1$y\x1b[12;2$y\x1b[?4;1$y");
    t.process(b"\x1b[2l");
    assert!(t.inner.echo_keyboard_input(b"hello"));
    assert!(!t.inner.echo_keyboard_input(b"\x1b[2J"));
    assert_eq!(t.row_text(0).trim_end(), "hello");
    t.process(b"\x1b[2h\x1b[!p\x1b[2$p\x1b[12$p\x1b[?4$p");
    assert_eq!(t.take_pending_output(), b"\x1b[2;2$y\x1b[12;2$y\x1b[?4;1$y");
    t.process(b"\x1bc\x1b[2$p\x1b[12$p\x1b[?4$p");
    assert_eq!(t.take_pending_output(), b"\x1b[2;2$y\x1b[12;1$y\x1b[?4;2$y");
}

#[test]
fn echo_does_not_consume_host_cursor_coordinates() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b[12l\x1b[?2l\x1bY");
    assert!(!t.inner.echo_keyboard_input(b"hello"));
    t.process(b"!");
    assert!(!t.inner.echo_keyboard_input(b"\r"));
    t.process(b"#");
    assert_eq!(t.cursor(), (1, 3));
}

#[test]
fn alternate_entry_preserves_position_and_restore_keeps_the_saved_slot() {
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[3;5H\x1b[?1049h\x1b[6nB\x1b[!pC");
    assert!(term.row_text(2).starts_with("    BC"));
    term.process(b"\x1b[?1049l\x1b[?1048h\x1b[?1048$p\x1b[H\x1b[?1048l\x1b[?1048$p\x1b[H\x1b8");
    assert_eq!(term.cursor(), (2, 4));
    assert_eq!(
        term.effects.host_bytes,
        b"\x1b[3;5R\x1b[?1048;1$y\x1b[?1048;2$y"
    );
}

#[test]
fn raw_c1_requires_eight_bit_controls_in_utf8() {
    let input = b"A\x9b2;3HB\x1b G\x9b2;3HX\x1b[6n";
    for size in [1, input.len()] {
        let mut term = TestTerm::new_80x24();
        for part in input.chunks(size) {
            term.process(part);
        }
        assert_eq!(term.row_text(0).trim_end(), "A\u{fffd}2;3HB");
        assert_eq!(term.row_text(1).trim_end(), "  X");
        assert_eq!(term.effects.host_bytes, b"\x9b2;4R");
    }
}

#[test]
fn invalid_parameters_and_encoded_c1_do_not_move_the_cursor() {
    let input = b"A\x1b[1:2CB\xc2\x9b2;3H\x1b[4:3mX";
    for size in [1, input.len()] {
        let mut term = TestTerm::new_80x24();
        for part in input.chunks(size) {
            term.process(part);
        }
        assert_eq!(term.row_text(0).trim_end(), "AB2;3HX");
    }
}

#[test]
fn keyboard_resets_preserve_modifier_preferences_and_restore_inherited_alt() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b[?1039s\x1b[?1039l\x1b[?1039r");
    assert_eq!(t.pane.modes.legacy_keys.alt_escape, None);
    t.process(b"\x1b[?67;1039h\x1b[?1035;1036l\x1b[>4;2;1m\x1b[?4m\x1b[!p");
    t.process(b"\x1b[?67$p\x1b[?1036$p\x1b[?1039$p\x1b[?4m");
    assert_eq!(
        t.take_pending_output(),
        b"\x1b[>4;2m\x1b[?67;1$y\x1b[?1036;2$y\x1b[?1039;1$y\x1b[>4;0m"
    );
    t.process(b"\x1bc\x1b[?67$p\x1b[?1035$p\x1b[?1036$p\x1b[?1039$p");
    assert_eq!(
        t.take_pending_output(),
        b"\x1b[?67;2$y\x1b[?1035;2$y\x1b[?1036;2$y\x1b[?1039;1$y"
    );
}

#[test]
fn keyboard_modes_query_save_and_reset() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b[>4;1m\x1bP$q>4m\x1b\\");
    assert_eq!(t.take_pending_output(), b"\x1bP1$r>4;1m\x1b\\");
    t.process(b"\x1b[?1035s\x1b[?1035l\x1b[?1035$p\x1b[?1035r\x1b[?1035$p");
    t.process(b"\x1b[>4;2m\x1b[>4;3m\x1b[?4m\x1b[>4n\x1b[?4m");
    assert_eq!(
        t.effects.host_bytes,
        b"\x1b[?1035;2$y\x1b[?1035;1$y\x1b[>4;2m\x1b[>4;0m"
    );
}

#[test]
fn column_edits_stay_inside_the_active_margins() {
    for (edit, expected) in [(b'}', "ABC DEFHIJ"), (b'~', "ABCEFG HIJ")] {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(b"0123456789\r\nABCDEFGHIJ\r\nabcdefghij\r\n!@#$%^&*()");
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[3;7s\x1b[1;4H");
        term.process(&[0x1b, b'[', b'\'', edit]);
        assert_eq!(term.row_text(1), "ABCDEFGHIJ");
        term.process(b"\x1b[2;4H");
        let selection = start_rendered_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
            1,
            SelectionMode::Exact,
        );
        assert!(selection.is_some());
        term.set_selection(selection);
        term.process(&[0x1b, b'[', b'\'', edit]);
        assert_eq!(term.row_text(1), expected);
        assert_eq!(term.row_text(0), "0123456789");
        assert!(term.has_selection());
    }
}

#[test]
fn horizontal_scroll_shifts_and_tracks_only_rows_inside_the_scroll_region() {
    for (scroll, expected) in [
        (b"\x1b[2 @", ["AGA  ", "LMN  "]),
        (b"\x1b[2 A", ["  AFA", "  JKL"]),
        (b"\x1b[9 @", ["     ", "     "]),
        (b"\x1b[9 A", ["     ", "     "]),
    ] {
        let mut term = TestTerm::new(5, 4, 0, 16, 8);
        term.process(b"01234\r\nAFAGA\r\nJKLMN\r\n56789\x1b[2;3r");
        let selection = start_rendered_selection(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            2,
            1,
            SelectionMode::Exact,
        );
        assert!(selection.is_some());
        term.set_selection(selection);
        term.process(scroll);
        assert_eq!(term.row_text(0), "01234");
        assert_eq!(term.row_text(1), expected[0]);
        assert_eq!(term.row_text(2), expected[1]);
        assert_eq!(term.row_text(3), "56789");
        // Scrolling invalidates the selected row even when the selected cell
        // still contains "A".
        assert!(!term.has_selection());
    }
}

#[test]
fn line_edits_home_only_inside_the_active_margins() {
    let original = ["ABCDE", "FGHIJ", "KLMNO", "PQRST", "UVWXY"];
    for (edit, expected) in [
        (b"\x1b[L", ["ABCDE", "F   J", "KGHIO", "PLMNT", "UVWXY"]),
        (b"\x1b[M", ["ABCDE", "FLMNJ", "KQRSO", "P   T", "UVWXY"]),
    ] {
        let mut term = TestTerm::new(5, 5, 0, 16, 8);
        term.process(b"ABCDE\r\nFGHIJ\r\nKLMNO\r\nPQRST\r\nUVWXY");
        term.process(b"\x1b[2;4r\x1b[?69h\x1b[2;4s");
        for position in [
            b"\x1b[1;3H".as_slice(),
            b"\x1b[2;1H",
            b"\x1b[2;5H",
            b"\x1b[1;2HBCD",
        ] {
            term.process(position);
            let cursor = term.cursor();
            term.process(edit);
            assert_eq!(term.cursor(), cursor);
            for (row, text) in original.into_iter().enumerate() {
                assert_eq!(term.row_text(row as u32), text);
            }
        }
        term.process(b"\x1b[2;4HI");
        assert_eq!(term.cursor(), (1, 4));
        term.process(edit);
        assert_eq!(term.cursor(), (1, 1));
        for (row, text) in expected.into_iter().enumerate() {
            assert_eq!(term.row_text(row as u32), text);
        }
    }
}

#[test]
fn line_edits_home_to_column_one_without_horizontal_margins() {
    for edit in [b"\x1b[L", b"\x1b[M"] {
        let mut term = TestTerm::new(5, 5, 0, 16, 8);
        term.process(b"\x1b[2;3H");
        term.process(edit);
        assert_eq!(term.cursor(), (1, 0));
    }
}

#[test]
fn disabling_margins_on_the_alternate_screen_also_restores_primary_wrapping() {
    let mut term = TestTerm::new(10, 4, 0, 16, 8);
    term.process(b"\x1b[?69h\x1b[1;5s\x1b[?1049h\x1b[?69l\x1b[?1049l\x1b[?69$pabcdefgh");
    assert_eq!(term.take_pending_output(), b"\x1b[?69;2$y");
    assert_eq!(term.row_text(0).trim_end(), "abcdefgh");
}

#[test]
fn disabling_margins_preserves_the_visible_cursor_column() {
    for disable in [
        b"\x1b[?69l".as_slice(),
        b"\x1b[?47h\x1b[?69l\x1b[?47l",
        b"\x1b[?1049h\x1b[?69l\x1b[?1049l",
        b"\x1b7\x1b[2;1H\x1b[?69l\x1b8",
    ] {
        for (position, column, expected) in
            [(b"".as_slice(), 5, "     y  "), (b"\x1b[7G", 6, "     Xy ")]
        {
            let mut term = TestTerm::new(8, 4, 0, 16, 8);
            term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;6HX");
            term.process(position);
            term.process(disable);
            assert_eq!(term.cursor_col(), column);
            term.process(b"y");
            assert_eq!(term.row_text(0), expected);
        }
    }
}

#[test]
fn disabling_margins_preserves_saved_wrap_at_the_end_of_a_double_width_row() {
    let mut term = TestTerm::new(8, 4, 0, 16, 8);
    term.process(b"\x1b[?69h\x1b[2;4s\x1b#6\x1b[1;4HX\x1b7\x1b[2;1H\x1b[?69l\x1b8y");
    assert_eq!(term.cell_char(0, 3), 'X');
    assert_eq!(term.cell_char(1, 0), 'y');
}

#[test]
fn changing_right_margin_preserves_the_saved_visible_column() {
    for (position, col) in [(b"".as_slice(), 4), (b"\x1b[6G", 5)] {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;5s\x1b[5GX");
        term.process(position);
        term.process(b"\x1b7\x1b[3;8s\x1b8y");

        assert_eq!(term.visible_row(0).cells()[col], "y");
        assert_eq!(term.cursor(), (0, col as u32 + 1));
    }
}

#[test]
fn changing_only_left_margin_preserves_saved_pending_wrap() {
    let mut term = TestTerm::new(10, 4, 0, 16, 8);
    term.process(b"\x1b[?69h\x1b[3;5s\x1b[5GX\x1b7\x1b[2;5s\x1b8y");

    assert_eq!(term.visible_row(0).cells()[4], "X");
    assert_eq!(term.visible_row(1).cells()[1], "y");
}

#[test]
fn invalid_horizontal_margins_preserve_pending_wrap() {
    for invalid in [b"\x1b[3;3s", b"\x1b[2;5s"] {
        let mut term = TestTerm::new(4, 2, 0, 16, 8);
        term.process(b"\x1b[?69habcd");
        term.process(invalid);
        term.process(b"X");
        assert_eq!(term.row_text(0), "abcd");
        assert_eq!(term.row_text(1), "X   ");
    }
}

#[test]
fn csi_parse_maps_private_mode_query_semantically() {
    assert!(with_csi_action(b"\x1b[?7$p", |action| matches!(
        action,
        ParsedCsiAction::Query(QueryReport::QueryPrivateMode { mode: 7 })
    )));
}

#[test]
fn csi_parse_maps_ansi_mode_query_semantically() {
    assert!(with_csi_action(b"\x1b[4$p", |action| matches!(
        action,
        ParsedCsiAction::Query(QueryReport::QueryAnsiMode { mode: 4 })
    )));
}

#[test]
fn csi_parse_maps_private_mode_set_semantically() {
    assert!(with_csi_action(b"\x1b[?2004h", |action| matches!(
        action,
        ParsedCsiAction::Mode(ModeAction::SetPrivateModes { enable: true, .. })
    )));
}

#[test]
fn csi_parse_maps_attr_change_extent_semantically() {
    assert!(with_csi_action(b"\x1b[2*x", |action| matches!(
        action,
        ParsedCsiAction::Extension(DecExtension::SetAttrChangeExtent {
            extent: grid::AttrChangeExtent::Rectangle
        })
    )));
}

#[test]
fn csi_parse_maps_cursor_style_semantically() {
    assert!(with_csi_action(b"\x1b[5 q", |action| matches!(
        action,
        ParsedCsiAction::Cursor(CursorAction::SetCursorStyle { style: 5 })
    )));
}

#[test]
fn csi_parse_maps_soft_reset_semantically() {
    assert!(with_csi_action(b"\x1b[!p", |action| matches!(
        action,
        ParsedCsiAction::Reset(ResetAction::SoftReset)
    )));
}

#[test]
fn csi_parse_uses_declrmm_to_disambiguate_csi_s() {
    let mut modes = TerminalModes::new();
    modes.declrmm = true;
    assert!(with_csi_action_and(
        b"\x1b[2;8s",
        &modes,
        |action| matches!(
            action,
            ParsedCsiAction::Screen(ScreenEdit::SetLeftRightMargins {
                left: 2,
                right: Some(8)
            })
        )
    ));
}

// -- csi_dispatch cursor movement --------------------------------------

#[test]
fn relative_cursor_movement() {
    for (sequence, expected) in [
        (b"\x1b[3A".as_slice(), (6, 9)),
        (b"\x1b[A", (8, 9)),
        (b"\x1b[0A", (8, 9)),
        (b"\x1b[99A", (0, 9)),
        (b"\x1b[2B", (11, 9)),
        (b"\x1b[99B", (23, 9)),
        (b"\x1b[4C", (9, 13)),
        (b"\x1b[99C", (9, 79)),
        (b"\x1b[5D", (9, 4)),
        (b"\x1b[99D", (9, 0)),
        (b"\x1b[2E", (11, 0)),
        (b"\x1b[99E", (23, 0)),
        (b"\x1b[3F", (6, 0)),
        (b"\x1b[99F", (0, 0)),
    ] {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[10;10H");
        term.process(sequence);
        assert_eq!(term.cursor(), expected, "sequence {sequence:?}");
    }
}

#[test]
fn cnl_and_cpl_respect_directional_scroll_bounds_without_origin_mode() {
    let mut term = TestTerm::new(8, 6, 0, 16, 8);
    term.process(b"\x1b[2;4r\x1b[?6l");
    for (sequence, row) in [
        (b"\x1b[4;3H\x1b[E", 3),
        (b"\x1b[2;3H\x1b[F", 1),
        (b"\x1b[5;3H\x1b[E", 5),
        (b"\x1b[6;3H\x1b[F", 4),
        (b"\x1b[1;3H\x1b[E", 1),
    ] {
        term.process(sequence);
        assert_eq!(term.cursor(), (row, 0));
    }
}

#[test]
fn cup_and_hvp_position_cursor() {
    for (sequence, expected) in [
        (b"\x1b[5;10H".as_slice(), (4, 9)),
        (b"\x1b[H", (0, 0)),
        (b"\x1b[999;999H", (23, 79)),
        (b"\x1b[2;3f", (1, 2)),
    ] {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[7;12H");
        term.process(sequence);
        assert_eq!(term.cursor(), expected, "sequence {sequence:?}");
    }
}

#[test]
fn csi_s_saves_and_csi_u_restores_cursor() {
    let mut term = setup_term();
    term.process(b"\x1b[2;3H\x1b[s");
    // Move elsewhere after saving.
    term.process(b"\x1b[4;5H");
    assert_eq!(term.cursor_row(), 3);
    assert_eq!(term.cursor_col(), 4);
    term.process(b"\x1b[u");
    assert_eq!(term.cursor_row(), 1);
    assert_eq!(term.cursor_col(), 2);
}

#[test]
fn csi_u_without_prior_save_homes_cursor() {
    // Matches DECRC semantics: no saved slot -> cursor homes to 0,0.
    // Live-updating scripts that call `CSI u` on the first paint
    // before any `CSI s` get predictable behaviour instead of a
    // surprise no-op that leaves the cursor mid-screen.
    let mut term = setup_term();
    term.process(b"\x1b[2;3H");
    term.process(b"\x1b[u");
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.cursor_col(), 0);
}

#[test]
fn csi_s_shares_slot_with_esc_7() {
    // SCOSC and DECSC write the same slot, so an `ESC 8` after a
    // `CSI s` restores the CSI-written position.
    let mut term = setup_term();
    term.process(b"\x1b[2;3H\x1b[s");
    term.process(b"\x1b[4;5H");
    term.process(b"\x1b8");
    assert_eq!(term.cursor_row(), 1);
    assert_eq!(term.cursor_col(), 2);
}

#[test]
fn csi_u_does_not_trip_kitty_keyboard_path() {
    // The kitty CSI-u path requires an intermediate (`>`, `<`, `=`,
    // `?`). A plain `CSI u` must fall through to SCORC - this test
    // guards against anyone re-ordering the kitty check in front of
    // the SCORC arm.
    let mut term = setup_term();
    term.process(b"\x1b[2;3H\x1b[s\x1b[4;5H\x1b[u");
    assert_eq!(term.cursor_row(), 1);
    assert_eq!(term.cursor_col(), 2);
}

#[test]
fn csi_g_sets_column_only() {
    let mut term = setup_term();
    term.pane.active.cursor.row = 2;
    term.process(b"\x1b[5G");
    assert_eq!(term.cursor_row(), 2);
    assert_eq!(term.cursor_col(), 4);
}

#[test]
fn csi_d_lowercase_sets_row_only() {
    let mut term = setup_term();
    term.pane.active.cursor.col = 5;
    term.process(b"\x1b[3d");
    assert_eq!(term.cursor_row(), 2);
    assert_eq!(term.cursor_col(), 5);
}

// -- csi_dispatch erase / SGR / scroll region --------------------------

#[test]
fn csi_j_2_erases_entire_display() {
    let mut term = setup_term();
    term.process(b"hello\nworld");
    term.process(b"\x1b[2J");
    assert_eq!(term.row_text(0).trim(), "");
    assert_eq!(term.row_text(1).trim(), "");
}

#[test]
fn csi_k_erases_to_end_of_line() {
    let mut term = setup_term();
    term.process(b"hello");
    term.process(b"\x1b[3G"); // col=2
    term.process(b"\x1b[K");
    assert_eq!(term.row_text(0).trim_end(), "he");
}

#[test]
fn csi_m_applies_sgr_colors() {
    let mut term = setup_term();
    term.process(b"\x1b[31m");
    // SGR 31 = ANSI red fg, which is (205, 0, 0) in the standard palette.
    assert_eq!(term.pane.active.pen.fg, Srgb::new(205, 0, 0));
}

#[test]
fn csi_r_sets_scroll_region_and_homes_cursor() {
    let mut term = setup_term();
    term.pane.active.cursor.row = 3;
    term.pane.active.cursor.col = 5;
    term.process(b"\x1b[2;3r");
    assert_eq!(term.pane.active.scroll_top, 1);
    assert_eq!(term.pane.active.scroll_bottom, 2);
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.cursor_col(), 0);
}

#[test]
fn csi_r_clamps_bounds_to_viewport() {
    let mut term = setup_term();
    term.process(b"\x1b[1;99r");
    assert_eq!(term.pane.active.scroll_top, 0);
    assert_eq!(term.pane.active.scroll_bottom, TEST_ROWS - 1);
}

#[test]
fn horizontal_scroll_stays_within_both_sets_of_margins() {
    for (sequence, second_row, third_row) in [
        (b"\x1b[1 @".as_slice(), "B234 5", "Cbcd F"),
        (b"\x1b[1 A", "B 1235", "C abcF"),
        (b"\x1b[99 @", "B    5", "C    F"),
    ] {
        let mut term = TestTerm::new(6, 4, 100, 16, 8);
        term.process(b"TOPROW\r\nB12345\r\nCabcdF\r\nBOTTOM");
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[2;5s\x1b[2;2H");
        term.process(sequence);

        assert_eq!(term.row_text(0), "TOPROW");
        assert_eq!(term.row_text(1), second_row);
        assert_eq!(term.row_text(2), third_row);
        assert_eq!(term.row_text(3), "BOTTOM");
        assert_eq!(term.cursor(), (1, 1));
    }
}

#[test]
fn csi_with_intermediate_is_ignored() {
    let mut term = setup_term();
    term.pane.active.cursor.row = 2;
    term.pane.active.cursor.col = 3;
    // Intermediate ` ` before action `q` is a valid CSI shape but not one
    // we handle - we must leave state untouched.
    term.process(b"\x1b[1 q");
    assert_eq!(term.cursor_row(), 2);
    assert_eq!(term.cursor_col(), 3);
}

#[test]
fn csi_unknown_action_is_ignored() {
    let mut term = setup_term();
    term.pane.active.cursor.row = 1;
    term.pane.active.cursor.col = 1;
    // Use a genuinely unrecognized CSI action (not Z, which is now CBT).
    term.process(b"\x1b[1~");
    assert_eq!(term.cursor_row(), 1);
    assert_eq!(term.cursor_col(), 1);
}

// -- REP (CSI Ps b) ---------------------------------------------------

#[test]
fn rep_repeats_last_printed_char() {
    let mut term = setup_term();
    // Print 'A' then repeat it 3 times.
    term.process(b"A\x1b[3b");
    let row = term.visible_row(term.cursor_row());
    assert_eq!(row.cells[0].as_str(), "A");
    assert_eq!(row.cells[1].as_str(), "A");
    assert_eq!(row.cells[2].as_str(), "A");
    assert_eq!(row.cells[3].as_str(), "A");
    assert_eq!(term.cursor_col(), 4);
}

#[test]
fn rep_without_prior_char_is_noop() {
    let mut term = setup_term();
    term.process(b"\x1b[3b");
    assert_eq!(term.cursor_col(), 0);
}

#[test]
fn rep_defaults_to_one_repetition() {
    let mut term = setup_term();
    term.process(b"X\x1b[b");
    let row = term.visible_row(term.cursor_row());
    assert_eq!(row.cells[0].as_str(), "X");
    assert_eq!(row.cells[1].as_str(), "X");
    assert_eq!(term.cursor_col(), 2);
}

// -- DECSTR (CSI ! p) -------------------------------------------------

#[test]
fn decstr_resets_attrs_and_colors() {
    let mut term = setup_term();
    // Set bold + reverse + custom colors.
    term.process(b"\x1b[1;7;31;42m");
    assert!(term.pane.active.pen.attrs.contains(CellAttrs::BOLD));
    assert!(term.pane.active.pen.attrs.contains(CellAttrs::REVERSE));
    assert_ne!(term.pane.active.pen.fg, default_fg());
    // Soft reset.
    term.process(b"\x1b[!p");
    assert_eq!(term.pane.active.pen.attrs, CellAttrs::default());
    assert_eq!(term.pane.active.pen.fg, default_fg());
    assert_eq!(term.pane.active.pen.bg, default_bg());
}

#[test]
fn decstr_resets_scroll_region() {
    let mut term = setup_term();
    // Set a restrictive scroll region.
    term.process(b"\x1b[2;3r");
    assert_eq!(term.pane.active.scroll_top, 1);
    assert_eq!(term.pane.active.scroll_bottom, 2);
    // Soft reset should restore full region.
    term.process(b"\x1b[!p");
    assert_eq!(term.pane.active.scroll_top, 0);
    assert_eq!(term.pane.active.scroll_bottom, term.pane.viewport.rows - 1);
}

#[test]
fn decstr_preserves_screen_contents() {
    let mut term = setup_term();
    term.process(b"Hello");
    let before = term.row_text(0);
    term.process(b"\x1b[!p");
    assert_eq!(term.row_text(0), before);
}

// -- DECSR / DECSRC (CSI Pr + p / CSI Pr * q) -------------------------

#[test]
fn decsr_resets_screen_and_reports_confirmation() {
    let mut term = setup_term();
    term.process(b"Hello\x1b[?7l");
    assert!(!term.pane.active.autowrap);
    term.process(b"\x1b[123+p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[123*q");
    assert!(term.pane.active.autowrap);
    let row = &term.pane.active.grid.rows
        [screen::active_row_index(&term.pane.active, &term.pane.viewport)];
    assert_eq!(row.cells[0].as_str(), " ");
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.cursor_col(), 0);
}

#[test]
fn decsr_without_parameter_does_not_report_confirmation() {
    let mut term = setup_term();
    term.process(b"\x1b[+p");
    let out = term.take_pending_output();
    assert!(out.is_empty());
}

#[test]
fn decsr_confirmation_uses_reset_c1_mode() {
    let mut term = setup_term();
    term.process(b"\x1b[64;2\"p\x1b[9+p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[9*q");
}

// -- DECRQM (CSI ? Ps $ p) -----------------------------------------------

#[test]
fn decrqm_reports_cursor_visible_set() {
    let mut term = setup_term();
    // Cursor is visible by default.
    term.process(b"\x1b[?25$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?25;1$y");
}

#[test]
fn decrqm_reports_cursor_visible_reset() {
    let mut term = setup_term();
    term.pane.active.cursor_visible = false;
    term.process(b"\x1b[?25$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?25;2$y");
}

#[test]
fn decrqm_reports_sgr_pixels_mouse_encoding_set() {
    let mut term = setup_term();
    term.process(b"\x1b[?1016h");
    term.process(b"\x1b[?1016$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?1016;1$y");
}

#[test]
fn decrqpsr_reports_tab_stops() {
    let mut term = setup_term();
    term.pane.active.cursor.col = 3;
    term.process(b"\x1bH");
    term.process(b"\x1b[2$w");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1bP2$u4/9\x1b\\");
}

#[test]
fn np_switches_page_and_homes_cursor() {
    let mut term = setup_term();
    term.pane.active.cursor.row = 5;
    term.pane.active.cursor.col = 7;
    term.process(b"\x1b[2U");
    let page = term.pane.active.page_memory.as_ref().unwrap();
    assert_eq!(page.active_page, 2);
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.cursor_col(), 0);
}

#[test]
fn saved_private_modes_restore_both_set_and_reset_states() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b[?2004h\x1b[?1004l\x1b[?2004;1004s");
    t.process(b"\x1b[?2004l\x1b[?1004h\x1b[?2004;1004r");
    t.process(b"\x1b[?2004$p\x1b[?1004$p");
    assert_eq!(t.effects.host_bytes, b"\x1b[?2004;1$y\x1b[?1004;2$y");
}

#[test]
fn private_mode_1048_save_and_restore_operate_on_the_cursor_slot() {
    for (save, restore) in [
        (b"\x1b[?1048s", b"\x1b[?1048l"),
        (b"\x1b[?1048h", b"\x1b[?1048r"),
    ] {
        let mut term = TestTerm::new_80x24();
        // Save twice to make sure the operation replaces any previous cursor.
        term.process(b"\x1b[2;3H");
        term.process(save);
        term.process(b"\x1b[4;5H");
        term.process(save);
        assert_eq!(term.cursor(), (3, 4));

        for _ in 0..2 {
            term.process(b"\x1b[6;7H");
            term.process(restore);
            assert_eq!(term.cursor(), (3, 4));
        }
    }
}

#[test]
fn malformed_private_modes_cannot_set_save_or_restore_a_prefix() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b[?2004:1004;9999:1004h\x1b[??1004h");
    t.process(b"\x1b[?2004$p\x1b[?1004$p");
    assert_eq!(t.take_pending_output(), b"\x1b[?2004;2$y\x1b[?1004;2$y");

    t.process(b"\x1b[?2004h\x1b[?2004s\x1b[?2004l\x1b[?2004:1004s\x1b[?1004h");
    t.process(b"\x1b[?9999:2004r\x1b[?2004$p");
    t.process(b"\x1b[?2004:1004r\x1b[?2004$p\x1b[?1004$p");
    t.process(b"\x1b[?2004r\x1b[?2004$p");
    assert_eq!(
        t.effects.host_bytes,
        b"\x1b[?2004;2$y\x1b[?2004;2$y\x1b[?1004;1$y\x1b[?2004;1$y"
    );
}

#[test]
fn decrqm_reports_bracketed_paste() {
    let mut term = setup_term();
    // Enable bracketed paste first, then query.
    term.process(b"\x1b[?2004h\x1b[?2004$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?2004;1$y");
}

#[test]
fn decrqm_unknown_mode_reports_zero() {
    let mut term = setup_term();
    term.process(b"\x1b[?9999$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?9999;0$y");
}

#[test]
fn decrqm_ansi_mode_reports_zero_for_unknown() {
    let mut term = setup_term();
    // Query an unknown ANSI (non-private) mode.
    term.process(b"\x1b[99$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[99;0$y");
}

#[test]
fn fixed_ansi_modes_report_permanently_reset_after_set() {
    let mut term = setup_term();
    term.process(b"\x1b[5;19h\x1b[5$p\x1b[19$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[5;4$y\x1b[19;4$y");
}

// -- Tab stops -----------------------------------------------------------

#[test]
fn hts_sets_a_stop_and_tbc_0_clears_only_that_stop() {
    let mut term = TestTerm::new(24, 4, 0, 16, 8);
    term.process(b"\x1b[1;5H\x1bH\r\t");
    assert_eq!(term.cursor_col(), 4);

    term.process(b"\x1b[0g\r\t");
    assert_eq!(term.cursor_col(), 8);
    term.process(b"\x1b[0g\r\t");
    assert_eq!(term.cursor_col(), 16);
}

#[test]
fn tbc_0_clears_the_visible_cursor_stop_while_wrap_is_pending() {
    let mut term = setup_term();
    term.process(b"\x1b[1;5H\x1bH\x1b[1;6H\x1bH\x1b[?69h\x1b[2;5s");
    term.process(b"\x1b[1;5HX\x1b[0gY");
    assert_eq!(term.cell_char(0, 4), 'X');
    assert_eq!(term.cell_char(1, 1), 'Y');
    term.process(b"\x1b[?69l\r\t");
    assert_eq!(term.cursor_col(), 5);
}

#[test]
fn cht_moves_forward_n_tab_stops() {
    // Use a wider screen so we have at least two default stops.
    let screen_cols = 24;
    let mut term = TestTerm::new(screen_cols, TEST_ROWS, 100, 16, 8);
    // Default stops at 8, 16. CSI 2 I from col 0 should jump to 16.
    term.process(b"\x1b[2I");
    assert_eq!(term.cursor_col(), 16);
}

#[test]
fn cbt_moves_backward_n_tab_stops() {
    let screen_cols = 24;
    let mut term = TestTerm::new(screen_cols, TEST_ROWS, 100, 16, 8);
    // Park at col 20, then CSI 2 Z (back 2 stops) should land at 8.
    term.pane.active.cursor.col = 20;
    term.process(b"\x1b[2Z");
    assert_eq!(term.cursor_col(), 8);
}

#[test]
fn large_tab_counts_stop_at_horizontal_margins() {
    for setup in [
        b"\x1b[?69h\x1b[3;22s".as_slice(),
        b"\x1b[?69h\x1b[3;22s\x1b[3g",
    ] {
        let mut term = TestTerm::new(24, TEST_ROWS, 100, 16, 8);
        term.process(setup);

        term.process(b"\x1b[3;4H\x1b[65535I");
        assert_eq!(term.cursor(), (2, 21));

        term.process(b"\x1b[65535Z");
        assert_eq!(term.cursor(), (2, 2));
    }
}

#[test]
fn tbc_3_clears_all_tab_stops() {
    let mut term = TestTerm::new(24, 4, 0, 16, 8);
    term.process(b"\x1b[1;5H\x1bH\r");
    for col in [4, 8, 16] {
        term.process(b"\t");
        assert_eq!(term.cursor_col(), col);
    }

    term.process(b"\x1b[3g\r\t");
    assert_eq!(term.cursor_col(), 23);
    term.process(b"\x1b[Z");
    assert_eq!(term.cursor_col(), 0);
}

// -- Insert Mode (IRM) ---------------------------------------------------

#[test]
fn default_mode_is_replace() {
    let mut term = setup_term();
    term.process(b"abc");
    // Overwrite at col 0.
    term.process(b"\x1b[1;1H");
    term.process(b"X");
    let row = term.visible_row(term.cursor_row());
    assert_eq!(row.cells[0].as_str(), "X");
    assert_eq!(row.cells[1].as_str(), "b");
    assert_eq!(row.cells[2].as_str(), "c");
}

#[test]
fn insert_mode_shifts_text_right() {
    let mut term = setup_term();
    term.process(b"abc");
    // Enable insert mode (CSI 4 h), move to col 0, type 'X'.
    term.process(b"\x1b[4h");
    term.process(b"\x1b[1;1HX");
    let row = term.visible_row(term.cursor_row());
    assert_eq!(row.cells[0].as_str(), "X");
    assert_eq!(row.cells[1].as_str(), "a");
    assert_eq!(row.cells[2].as_str(), "b");
    assert_eq!(row.cells[3].as_str(), "c");
}

#[test]
fn insert_mode_disable_returns_to_replace() {
    let mut term = setup_term();
    term.process(b"abc");
    // Enable insert, then disable it.
    term.process(b"\x1b[4h\x1b[4l\x1b[1;1HX");
    let row = term.visible_row(term.cursor_row());
    // Replace mode: 'X' overwrites 'a'.
    assert_eq!(row.cells[0].as_str(), "X");
    assert_eq!(row.cells[1].as_str(), "b");
    assert_eq!(row.cells[2].as_str(), "c");
}

// -- Origin Mode (DECOM) -------------------------------------------------

#[test]
fn origin_mode_cup_relative_to_scroll_region() {
    let mut term = setup_term();
    // Set scroll region to rows 2..3 (1-based).
    term.process(b"\x1b[2;3r");
    // Enable origin mode.
    term.process(b"\x1b[?6h");
    // CUP(1,1) should land at top of scroll region (row 1 in 0-based).
    assert_eq!(term.cursor_row(), 1);
    assert_eq!(term.cursor_col(), 0);
    // CUP(2,1) should land at row 2 (scroll_bottom).
    term.process(b"\x1b[2;1H");
    assert_eq!(term.cursor_row(), 2);
}

#[test]
fn origin_mode_cup_clamps_to_scroll_region() {
    let mut term = setup_term();
    term.process(b"\x1b[2;3r");
    term.process(b"\x1b[?6h");
    // CUP(99,1) should clamp to scroll_bottom.
    term.process(b"\x1b[99;1H");
    assert_eq!(term.cursor_row(), 2);
}

#[test]
fn origin_mode_disable_returns_to_absolute() {
    let mut term = setup_term();
    term.process(b"\x1b[2;3r");
    term.process(b"\x1b[?6h");
    // Disable origin mode - cursor homes to absolute (0,0).
    term.process(b"\x1b[?6l");
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.cursor_col(), 0);
    // CUP(1,1) is now absolute row 0.
    term.process(b"\x1b[1;1H");
    assert_eq!(term.cursor_row(), 0);
}

#[test]
fn origin_mode_vpa_relative_to_scroll_region() {
    let mut term = setup_term();
    term.process(b"\x1b[2;3r");
    term.process(b"\x1b[?6h");
    // VPA(2) should land at scroll_top + 1 = row 2.
    term.process(b"\x1b[2d");
    assert_eq!(term.cursor_row(), 2);
}

#[test]
fn decrqm_reports_origin_mode() {
    let mut term = setup_term();
    // Default is off.
    term.process(b"\x1b[?6$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?6;2$y");
    // Enable and re-query.
    term.process(b"\x1b[?6h\x1b[?6$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?6;1$y");
}

#[test]
fn decrqm_irm_reports_insert_mode() {
    let mut term = setup_term();
    // Default is replace (off) -> Pm=2.
    term.process(b"\x1b[4$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[4;2$y");
    // Enable and re-query -> Pm=1.
    term.process(b"\x1b[4h\x1b[4$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[4;1$y");
}

// -- DECAWM (mode ?7) ---------------------------------------------------

#[test]
fn decawm_off_prevents_wrap() {
    let mut term = setup_term();
    term.process(b"\x1b[?7l");
    term.process(b"abcdefghijXY");
    assert_eq!(term.cursor_row(), 0);
    assert_eq!(term.row_text(0), "abcdefghiY");
}

#[test]
fn decawm_on_wraps_normally() {
    let mut term = setup_term();
    term.process(b"\x1b[?7l");
    term.process(b"\x1b[?7h");
    term.process(b"abcdefghijkl");
    assert_eq!(term.cursor_row(), 1);
}

#[test]
fn pending_wrap_counts_as_a_step_only_in_reverse_wrap_mode() {
    for motion in [b"\x08".as_slice(), b"\x1b[0D"] {
        for (mode, expected) in [(b"\x1b[?45l", "abcdefghXj"), (b"\x1b[?45h", "abcdefghiX")] {
            let mut term = setup_term();
            term.process(mode);
            term.process(b"abcdefghij");
            term.process(motion);
            term.process(b"X");
            assert_eq!(term.row_text(0), expected);
        }
    }
}

#[test]
fn reverse_wrap_respects_horizontal_margins_and_row_width() {
    let mut term = setup_term();
    term.process(b"\x1b[?45habcdefghijk\x1b[?69h\x1b[3;8s\x1b[2;3H\x08\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[1;8R");

    let mut term = setup_term();
    term.process(b"\x1b[?45h\x1b#6abcdef\x1b[2D\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[1;5R");
}

#[test]
fn reverse_wrap_crosses_soft_breaks_for_bs_and_cub() {
    for motion in [b"\x08\x08".as_slice(), b"\x1b[2D"] {
        let mut term = setup_term();
        term.process(b"\x1b[?45habcdefghijk");
        term.process(motion);
        term.process(b"X\x1b[6n");
        assert_eq!(term.row_text(0), "abcdefghiX");
        assert_eq!(term.row_text(1), "k         ");
        assert_eq!(term.take_pending_output(), b"\x1b[1;10R");
    }
}

#[test]
fn extended_reverse_wrap_crosses_hard_breaks_and_cycles_between_margins() {
    for motion in [b"\x08".as_slice(), b"\x1b[D"] {
        let mut term = setup_term();
        term.process(b"\x1b[?1045hA\r\n");
        term.process(motion);
        term.process(b"X\x1b[6n");
        assert_eq!(term.row_text(0), "A        X");
        assert_eq!(term.take_pending_output(), b"\x1b[1;10R");
        term.process(b"\x1b[?69h\x1b[3;8s\x1b[2;4r\x1b[2;3H");
        term.process(motion);
        term.process(b"\x1b[6n\x1b[65535D\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[4;8R\x1b[2;5R");
    }
}

#[test]
fn extended_reverse_wrap_counts_mixed_width_rows_and_stops_above_the_region() {
    let mut term = setup_term();
    // The region has 25 cells: 10 on each outer row and 5 on the middle row.
    term.process(b"\x1b[2;4r\x1b[3;1H\x1b#6\x1b[?45;1045h\x1b[2;1H\x1b[65535D\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[4;1R");
    term.process(b"\x1b[1;1H\x08\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[1;1R");
}

#[test]
fn extended_reverse_wrap_respects_pending_wrap_row_width_and_autowrap() {
    let mut term = setup_term();
    term.process(b"\x1b[?1045h\x1b#6abcde\x08X\x1b[2;1H\x08\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[1;5R");
    assert!(term.row_text(0).contains('X'));
    term.process(b"\x1b[?7l\x1b[2;1H\x08\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[2;1R");
}

#[test]
fn extended_reverse_wrap_is_independent_of_soft_reverse_wrap() {
    let mut term = setup_term();
    term.process(b"\x1b[?1045$p\x1b[?45;1045h\x1b[?1045s\x1b[?1045l\x1b[2;1H\x08\x1b[6n");
    term.process(b"\x1b[?1045r\x1b[?1045$p\x08\x1b[6n\x1b[?45$p");
    assert_eq!(
        term.take_pending_output(),
        b"\x1b[?1045;2$y\x1b[2;1R\x1b[?1045;1$y\x1b[1;10R\x1b[?45;1$y"
    );
    for reset in [b"\x1b[!p".as_slice(), b"\x1bc"] {
        term.process(b"\x1b[?1045h");
        term.process(reset);
        term.process(b"\x1b[?1045$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1045;2$y");
    }
}

#[test]
fn reverse_wrap_stops_at_hard_breaks_and_scroll_top() {
    let mut term = setup_term();
    term.process(b"\x1b[?45hA\r\n012345678901234567890\x1b[65535D\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[2;1R");
    term.process(b"\x1b[3;4r\x1b[4;1H\x1b[65535D\x1b[6n");
    assert_eq!(term.take_pending_output(), b"\x1b[3;1R");
}

#[test]
fn reverse_wrap_consumes_pending_wrap_and_requires_autowrap() {
    let mut term = setup_term();
    term.process(b"\x1b[?45habcdefghij\x1b[DX\x08Yk\x1b[?7l\x08\x08Z");
    assert_eq!(term.row_text(0), "abcdefghiY");
    assert_eq!(term.row_text(1), "Z         ");
}

#[test]
fn reverse_wrap_can_be_queried_saved_restored_and_reset() {
    let mut term = setup_term();
    term.process(b"\x1b[?45$p\x1b[?45h\x1b[?45s\x1b[?45l\x1b[?45$p\x1b[?45r\x1b[?45$p");
    assert_eq!(
        term.take_pending_output(),
        b"\x1b[?45;2$y\x1b[?45;2$y\x1b[?45;1$y"
    );
    for reset in [b"\x1b[!p".as_slice(), b"\x1bc"] {
        term.process(b"\x1b[?45h");
        term.process(reset);
        term.process(b"\x1b[?45$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?45;2$y");
    }
}

#[test]
fn ed_from_pending_wrap_erases_last_column() {
    let mut term = setup_term();
    term.process(b"abcdefghij");
    assert_eq!(term.cursor_col(), TEST_COLS);
    // ED 0 (erase to end) should erase the last column, not be a no-op.
    term.process(b"\x1b[J");
    let text = term.row_text(0);
    assert_eq!(&text[..TEST_COLS as usize], "abcdefghi ");
}

// -- VT52 mode -----------------------------------------------------------

/// DECRQM reports DECANM as set (ANSI) by default.
#[test]
fn decrqm_reports_decanm_set_in_ansi_mode() {
    let mut term = setup_term();
    term.process(b"\x1b[?2$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?2;1$y");
}

/// DECRQM after entering and immediately exiting VT52 mode (via ESC <)
/// reports DECANM as set again.
#[test]
fn decrqm_reports_decanm_restored_after_exit() {
    let mut term = setup_term();
    // Enter VT52 then exit with ESC < - DECRQM should see ANSI mode.
    term.process(b"\x1b[?2l");
    term.process(b"\x1b<");
    term.process(b"\x1b[?2$p");
    let out = term.take_pending_output();
    assert_eq!(out, b"\x1b[?2;1$y");
}
