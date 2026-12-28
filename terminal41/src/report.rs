mod dec_state;
mod decrqss;
mod device;
mod xtgettcap;

pub(crate) use dec_state::current_page_number;
pub(crate) use dec_state::deccir_report;
pub(crate) use dec_state::dectabsr_report;
pub(crate) use dec_state::restore_deccir;
pub(crate) use dec_state::restore_dectabsr;
pub(crate) use dec_state::restore_dectsr;
pub(crate) use dec_state::write_color_table_report;
pub(crate) use dec_state::write_terminal_state_report;
pub(crate) use decrqss::handle_decrqss;
pub(crate) use device::TextAreaSize;
pub(crate) use device::write_color_scheme_report;
pub(crate) use device::write_device_status;
pub(crate) use device::write_primary_device_attributes;
pub(crate) use device::write_visibility_report;
pub(crate) use xtgettcap::handle_xtgettcap;

#[cfg(test)]
mod integration_tests {
    use config41::ClipboardPermissions;
    use config41::FeaturePermissions;
    use config41::PermissionPolicy;
    use config41::TerminalLimits;
    use palette::Srgb;

    use crate::DecColorSpace;
    use crate::dec::color::report_color_table;
    use crate::settings;
    use crate::test_support::TestTerm;

    #[test]
    fn dec_restores_leave_live_state_unchanged_until_a_valid_terminator() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b(0\x1b[3;4H");
        let charset = term.pane.active.charset;
        let cursor = term.cursor();
        let stops = term.pane.active.tab_stops.clone();

        term.process(b"\x1bP1$p\x1b");
        term.process(b"(B");
        assert_eq!(term.pane.active.charset, charset);
        term.process(b"\x18");
        assert_eq!(term.pane.active.charset, charset);
        term.process(b"\x1bP1$p\x1b(Bbad\x1b\\");
        assert_eq!(term.pane.active.charset, charset);
        term.process(b"\x1bP1$t1;1;1;A;@;@;0;1;@;BBB!\x1b\\");
        assert_eq!(term.pane.active.charset, charset);
        assert_eq!(term.cursor(), cursor);
        term.process(b"\x1bP2$t1/bad\x1b\\");
        assert_eq!(term.pane.active.tab_stops, stops);

        term.process(b"\x1bP1$p\x1b(B\x1b\\");
        assert_ne!(term.pane.active.charset, charset);
        term.process(b"\x1bP2$t1/5\x1b\\");
        assert!(term.pane.active.tab_stops[0] && term.pane.active.tab_stops[4]);
        assert_eq!(
            term.pane
                .active
                .tab_stops
                .iter()
                .filter(|&&stop| stop)
                .count(),
            2
        );
    }

    #[test]
    fn cursor_report_restores_only_actual_pending_autowrap() {
        for positioned in [false, true] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            term.process(b"abcd");
            if positioned {
                term.process(b"\x1b[1;4H");
            }
            term.process(b"\x1b[1$w");
            let report = term.take_pending_output();
            let payload = report.strip_prefix(b"\x1bP1$u").unwrap();
            let mut restore = b"\x1bP1$t".to_vec();
            restore.extend_from_slice(payload);
            term.process(b"\x1b[H");
            term.process(&restore);
            term.process(b"e");
            assert_eq!(term.row_text(0), if positioned { "abce" } else { "abcd" });
            if !positioned {
                assert_eq!(term.row_text(1), "e   ");
            }
        }
    }

    #[test]
    fn cursor_report_restore_ends_grapheme_continuation() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2027hAB");
        term.process(b"\x1bP1$t1;2;1;@;@;@;0;2;@;BB%5%5\x1b\\");
        assert_eq!(term.cursor(), (0, 1));
        term.process("\u{0301}".as_bytes());
        assert_eq!(term.row_text(0).trim_end(), "AB");
    }

    #[test]
    fn sgr_report_uses_the_selected_display() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[3;38;5;10m\x1b[2$~\x1b[1$}\x1b[1;38;5;11m\x1bP$qm\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP1$r0;1;93m\x1b\\");
        term.process(b"\x1b[0$}\x1bP$qm\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP1$r0;3;92m\x1b\\");
        term.process(b"\x1b[0;1;31;107;58;5;2m\x1bP$qm\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1$r0;1;31;107;58;5;2m\x1b\\"
        );
    }

    #[test]
    fn xtversion_replies_without_the_installed_release_number() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>0q");
        assert_eq!(term.take_pending_output(), b"\x1bP>|term41\x1b\\");
    }

    #[test]
    fn xtgettcap_reports_bits_per_rgb_component_and_indexed_color_count() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP+q436f;524742;5a5a\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r436f=323536\x1b\\\x1bP1+r524742=38\x1b\\"
        );
    }

    #[test]
    fn xtgettcap_reports_policy_filtered_capabilities() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP+q544E;636F6C6F7273;6B6631\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r544E=787465726D2D323536636F6C6F72\x1b\\\x1bP1+r636F6C6F7273=323536\x1b\\\x1bP1+r6B6631=1B4F50\x1b\\"
        );
    }

    #[test]
    fn xtgettcap_cursor_color_programs() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP+q4373;4372\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r4373=1B5D31323B257031257307\x1b\\\x1bP1+r4372=1B5D31313207\x1b\\"
        );
    }

    #[test]
    fn xtgettcap_reports_visual_bell_without_advertising_a_printer() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP+q666C617368;6D633569\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r666C617368=1B5B3F3568243C3130302F3E1B5B3F356C\x1b\\"
        );
    }

    #[test]
    fn xtgettcap_reports_flags_modes_and_modified_keys() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP+q5463;4245;6B555035;6B663235;6B663633;6B663634\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            concat!(
                "\x1bP1+r5463\x1b\\",
                "\x1bP1+r4245=1B5B3F3230303468\x1b\\",
                "\x1bP1+r6B555035=1B5B313B3541\x1b\\",
                "\x1bP1+r6B663235=1B5B313B3550\x1b\\",
                "\x1bP1+r6B663633=1B5B313B3452\x1b\\",
            )
            .as_bytes()
        );
    }

    #[test]
    fn xtgettcap_keeps_recognized_names_in_request_order() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP+q5a5a;436f;5;FF;;6B6631;6E6F7065\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r436f=323536\x1b\\\x1bP1+r6B6631=1B4F50\x1b\\"
        );

        term.process(b"\x1bP+q5a5a;6E6F7065\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP0+r\x1b\\");

        term.process(b"\x1bP+q5\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP0+r\x1b\\");
    }

    #[test]
    fn xtgettcap_clipboard_capability_follows_write_policy() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP+q4D73\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1+r4D73=1B5D35323B25703125733B257032257307\x1b\\"
        );

        settings::set_feature_permissions(
            &mut term.inner.pane.protocol,
            FeaturePermissions {
                clipboard: ClipboardPermissions {
                    write: PermissionPolicy::Deny,
                    ..ClipboardPermissions::default()
                },
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1bP+q4D73\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP0+r\x1b\\");
        term.process(b"\x1b G\x90+q524742;4D73;436F\x9c");
        assert_eq!(
            term.take_pending_output(),
            b"\x901+r524742=38\x9c\x901+r436F=323536\x9c"
        );
    }

    #[test]
    fn xtgettcap_payload_limit_drops_oversized_queries() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                xtgettcap_payload_bytes: 3,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP+q544E\x1b\\");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn xtgettcap_rechecks_payload_limit_at_termination() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP+q436F");
        assert!(term.take_pending_output().is_empty());
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                xtgettcap_payload_bytes: 3,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1b\\");
        assert!(term.take_pending_output().is_empty());

        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                xtgettcap_payload_bytes: 4,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP+q436F\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1bP1+r436F=323536\x1b\\");
    }

    #[test]
    fn decrqss_reports_page_geometry_settings() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[36*|\x1b[72t\x1b[132$|");
        super::handle_decrqss(b"t", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r72t\x1b\\");
        super::handle_decrqss(b"*|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r36*|\x1b\\");
        super::handle_decrqss(b"$|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r132$|\x1b\\");
    }

    #[test]
    fn decrqss_reports_status_and_attr_change_state() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2$~\x1b[1$}\x1b[2*x");
        super::handle_decrqss(b"$~", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2$~\x1b\\");
        super::handle_decrqss(b"$}", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1$}\x1b\\");
        super::handle_decrqss(b"*x", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2*x\x1b\\");
    }

    #[test]
    fn decrqss_reports_normal_text_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        super::handle_decrqss(b"1,|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;7;0,|\x1b\\");
    }

    #[test]
    fn decrqss_reports_window_frame_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2;4;5,|");
        super::handle_decrqss(b"2,|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2;4;5,|\x1b\\");
    }

    #[test]
    fn decrqss_reports_alternate_text_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[13;4;5,}");
        super::handle_decrqss(b"13,}", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r13;4;5,}\x1b\\");
    }

    #[test]
    fn decctr_reports_current_color_table() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2;2$u");
        let expected = format!(
            "\x1bP2$s{}\x1b\\",
            report_color_table(&term.pane.colors.dec_color, DecColorSpace::Rgb)
        );
        assert_eq!(term.take_pending_output(), expected.as_bytes());
    }

    #[test]
    fn decctr_reports_current_color_table_in_hls() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP2$p16;2;0;0;100/17;2;100;0;0/18;2;0;100;0\x1b\\\x1b[2;1$u");
        let report = term.take_pending_output();
        let payload = report
            .strip_prefix(b"\x1bP2$s")
            .unwrap()
            .strip_suffix(b"\x1b\\")
            .unwrap();
        let entries: Vec<_> = payload
            .split(|&byte| byte == b'/')
            .skip(16)
            .take(3)
            .collect();
        assert_eq!(
            entries,
            [
                b"16;1;0;50;100".as_slice(),
                b"17;1;120;50;100",
                b"18;1;240;50;100"
            ]
        );
    }

    #[test]
    fn decctr_rgb_report_can_be_restored_as_percentages() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP2$p16;2;100;50;0\x1b\\\x1b[2;2$u");
        let report = term.take_pending_output();
        let payload = report.strip_prefix(b"\x1bP2$s").unwrap();
        let entry = payload.split(|&byte| byte == b'/').nth(16).unwrap();
        assert_eq!(entry, b"16;2;100;50;0");

        term.process(b"\x1bP2$p16;2;0;0;0\x1b\\");
        term.process(&[b"\x1bP2$p", payload].concat());
        assert_eq!(term.pane.colors.dec_color.table[16], Srgb::new(255, 128, 0));

        term.process(b"\x1b[2;2$u");
        assert_eq!(term.take_pending_output(), report);
    }

    #[test]
    fn decac_changes_effective_default_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[1;4;7,|x");

        assert_eq!(
            term.pane.colors.palette.fg,
            term.pane.colors.dec_color.table[4]
        );
        assert_eq!(
            term.pane.colors.palette.bg,
            term.pane.colors.dec_color.table[7]
        );
        assert_eq!(
            term.pane.active.grid.default_fg,
            term.pane.colors.dec_color.table[4]
        );
        assert_eq!(
            term.pane.active.grid.default_bg,
            term.pane.colors.dec_color.table[7]
        );
        assert_eq!(
            term.pane.active.grid.rows[0].meta[0].fg,
            term.pane.colors.dec_color.table[4]
        );
        assert_eq!(
            term.pane.active.grid.rows[0].meta[0].bg,
            term.pane.colors.dec_color.table[7]
        );

        super::handle_decrqss(b"1,|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;4;7,|\x1b\\");
    }

    #[test]
    fn decctr_restore_remaps_existing_default_colored_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"ab");
        term.process(b"\x1bP2$p0;2;1;2;3/7;2;10;20;30\x1b\\");

        let expected_bg = Srgb::new(3, 5, 8);
        let expected_fg = Srgb::new(26, 51, 77);

        assert_eq!(term.pane.colors.palette.bg, expected_bg);
        assert_eq!(term.pane.colors.palette.fg, expected_fg);
        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, expected_fg);
        assert_eq!(term.pane.active.grid.rows[0].meta[0].bg, expected_bg);
        assert_eq!(term.pane.active.grid.rows[0].meta[1].fg, expected_fg);
        assert_eq!(term.pane.active.grid.rows[0].meta[1].bg, expected_bg);
    }

    #[test]
    fn decctr_restore_invalidates_published_rows() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"ab");
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        let original_generation = output.read().rows[0].generation;

        term.process(b"\x1bP2$p0;2;1;2;3/7;2;10;20;30\x1b\\");
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();

        assert_ne!(output.read().rows[0].generation, original_generation);
    }

    #[test]
    fn decctr_restore_preserves_explicit_sgr_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[31mx");
        let explicit_fg = term.pane.active.grid.rows[0].meta[0].fg;

        term.process(b"\x1bP2$p0;2;1;2;3/7;2;10;20;30/1;2;200;10;10\x1b\\");

        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, explicit_fg);
    }

    #[test]
    fn reported_sgr_replays_underline_and_blink_styles() {
        for style in ["4", "4:2", "4:3", "4:4", "4:5", "5", "6", "4:3;5;6"] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("\x1b[{style}m\x1bP$qm\x1b\\").as_bytes());
            let attrs = term.pane.active.pen.attrs;
            let reply = term.take_pending_output();
            let sgr = reply
                .strip_prefix(b"\x1bP1$r")
                .unwrap()
                .strip_suffix(b"\x1b\\")
                .unwrap();
            term.process(b"\x1b[1;3;4;7;31;44;58;5;12m");
            term.process(&[b"\x1b[", sgr].concat());
            assert_eq!(term.pane.active.pen.attrs, attrs, "SGR {style}");
            assert_eq!(
                term.pane.active.pen.fg_index,
                crate::color::ColorSource::Default
            );
            assert_eq!(
                term.pane.active.pen.bg_index,
                crate::color::ColorSource::Default
            );
            assert_eq!(term.pane.active.pen.underline_color, None);
        }
    }

    #[test]
    fn decctr_restore_accepts_hls_entries() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1bP2$p16;1;0;50;100/17;1;120;50;100/18;1;240;50;100/19;1;360;50;100/20;1;240;40;0\x1b\\");
        assert_eq!(
            term.pane.colors.dec_color.table[16..=20],
            [
                Srgb::new(0, 0, 255),
                Srgb::new(255, 0, 0),
                Srgb::new(0, 255, 0),
                Srgb::new(0, 0, 255),
                Srgb::new(102, 102, 102),
            ]
        );
    }

    #[test]
    fn decstglt_selects_lookup_table_mode() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[1){");
        assert_eq!(
            term.pane.colors.dec_color.lookup_table,
            crate::DecColorLookupTable::AlternateWithAttrs
        );
        term.process(b"\x1b[3){");
        assert_eq!(
            term.pane.colors.dec_color.lookup_table,
            crate::DecColorLookupTable::AnsiSgr
        );
    }

    #[test]
    fn decrsps_restores_tab_stops() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[3g");
        term.process(b"\x1bP2$t4/9\x1b\\");
        assert!(term.pane.active.tab_stops[3]);
        assert!(term.pane.active.tab_stops[8]);
        assert!(!term.pane.active.tab_stops[7]);
    }

    #[test]
    fn decrqpsr_reports_cursor_information() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[?6h\x1b(0\x0e\x1b[1;4m");
        term.process(b"\x1b[2;3H");
        term.process(b"\x1b[1$w");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1$u2;3;1;C;@;A;1;2;@;0B%5%5\x1b\\"
        );
    }

    #[test]
    fn decrsps_restores_cursor_information() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1bP1$t2;3;1;C;A;A;1;2;@;0B%5%5\x1b\\");

        assert_eq!(term.pane.active.cursor.row, 1);
        assert_eq!(term.pane.active.cursor.col, 2);
        assert!(
            term.pane
                .active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::BOLD)
        );
        assert!(
            term.pane
                .active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::SINGLE_UNDERLINE)
        );
        assert!(
            term.pane
                .active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::PROTECTED)
        );
        assert!(term.pane.active.origin_mode);
        assert_eq!(
            term.pane.active.charset.gl_slot(),
            crate::charset::GraphicSetSlot::G1
        );
        assert_eq!(
            term.pane.active.charset.gr_slot(),
            crate::charset::GraphicSetSlot::G2
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::DecSpecialGraphics
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G2),
            crate::charset::CharacterSet::DecSupplemental
        );
    }

    #[test]
    fn decrsps_rejects_malformed_cursor_report_fields_without_restoring_state() {
        for (page, rendition, attributes, flags, sizes) in [
            ("x", "@", "@", "@", "@"),
            ("", "@", "@", "@", "@"),
            ("1", "!", "@", "@", "@"),
            ("1", "@", "!", "@", "@"),
            ("1", "@", "", "@", "@"),
            ("1", "@", "@", "!", "@"),
            ("1", "@", "@", "@@", "@"),
            ("1", "@", "@", "@", "@@"),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[1m\x1b[1\"q\x1b[?6h\x1b(0\x1b[3;4H\x1bN\x1b[1$w");
            let before = term.take_pending_output();
            let restore = format!(
                "\x1bP1$t1;1;{page};{rendition};{attributes};{flags};0;2;{sizes};BB%5%5\x1b\\"
            );
            term.process(restore.as_bytes());
            term.process(b"\x1b[1$w");
            assert_eq!(term.take_pending_output(), before, "{restore:?}");
        }
    }

    #[test]
    fn decrsps_restores_downloaded_charsets_with_the_reported_sizes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP1;3;1;6;0;2;16;0{A~\x1b\\");
        let soft94 = font41::encode_drcs_char(2).unwrap();
        let soft96 = font41::encode_drcs_char(font41::DRCS_GLYPHS_PER_SET + 3).unwrap();
        let restore = b"\x1bP1$t1;1;1;@;@;@;0;2;B;AA%5%5\x1b\\";

        for (download, expected_96) in [
            (b"".as_slice(), '\u{00a3}'),
            (b"\x1bP2;3;1;6;0;2;16;1{A~\x1b\\".as_slice(), soft96),
        ] {
            term.process(download);
            term.process(restore);
            term.process(b"#\x0e#");
            let row = term.visible_row(0);
            let cells = &row.cells()[..2];
            assert_eq!(cells[0].chars().next(), Some(soft94));
            assert_eq!(cells[1].chars().next(), Some(expected_96));
        }
    }

    #[test]
    fn decrsps_round_trips_cursor_report_with_semicolon_designator() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP1;1{ ;~\x1b\\\x1b+ ;\x1b[2;3H\x1b[1$w");
        let report = term.take_pending_output();
        assert_eq!(report, b"\x1bP1$u2;3;1;@;@;@;0;2;@;BB%5 ;\x1b\\");
        let charset = term.pane.active.charset;
        let mut restore = b"\x1bP1$t".to_vec();
        restore.extend_from_slice(report.strip_prefix(b"\x1bP1$u").unwrap());

        term.process(b"\x1b+B\x1b[H");
        term.process(&restore);
        assert_eq!(term.pane.active.charset, charset);
        assert_eq!(
            (term.pane.active.cursor.row, term.pane.active.cursor.col),
            (1, 2)
        );
    }

    #[test]
    fn decrsps_round_trips_cursor_report_after_downloaded_charset_changes_size() {
        for (before_reload, after_reload) in [
            (b"".as_slice(), b"".as_slice()),
            (b"\x1b7\x1b(B", b"\x1b8"),
            (b"\x1b[?1047h", b"\x1b[?1047l"),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1bP1;1{ @~\x1b\\\x1b( @");
            term.process(before_reload);
            term.process(b"\x1bP1;1;1;6;0;2;16;1{ X~\x1b\\");
            term.process(after_reload);
            term.process(b"\x1b[2;3H\x1b[1$w");
            let report = term.take_pending_output();
            assert_eq!(report, b"\x1bP1$u2;3;1;@;@;@;0;2;A; XB%5%5\x1b\\");
            let charset = term.pane.active.charset;
            let mut restore = b"\x1bP1$t".to_vec();
            restore.extend_from_slice(report.strip_prefix(b"\x1bP1$u").unwrap());

            term.process(b"\x1b(B\x1b[H");
            term.process(&restore);
            assert_eq!(term.pane.active.charset, charset);
            term.process(b"!");
            assert_eq!(
                term.visible_row(1).cells()[2].chars().next(),
                font41::encode_drcs_char(1)
            );
        }
    }

    #[test]
    fn decrsps_replaces_existing_underline_style() {
        use font41::attrs::CellAttrs;

        for (restore, expected) in [
            (
                b"\x1bP1$t1;1;1;B;@;@;0;2;@;BB%5%5\x1b\\",
                CellAttrs::SINGLE_UNDERLINE,
            ),
            (
                b"\x1bP1$t1;1;1;@;@;@;0;2;@;BB%5%5\x1b\\",
                CellAttrs::empty(),
            ),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[3;4:3m");
            assert_eq!(
                term.pane.active.pen.attrs,
                CellAttrs::ITALIC | CellAttrs::CURLY_UNDERLINE
            );

            term.process(restore);
            assert_eq!(term.pane.active.pen.attrs, CellAttrs::ITALIC | expected);
        }
    }

    #[test]
    fn decrqtsr_reports_ascii_g0_and_g1_designations() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[1$u");
        assert_eq!(term.take_pending_output(), b"\x1bP1$s\x1b)B\x1b(B\x1b\\");
    }

    #[test]
    fn decrsts_restores_ascii_g0_and_g1_designations() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b(0\x1b)>");
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::DecSpecialGraphics
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::DecTechnical
        );

        term.process(b"\x1bP1$p\x1b)B\x1b(B\x1b\\");

        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::Ascii
        );
    }

    #[test]
    fn decrsts_accepts_ddd1_without_rejecting_the_report() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1bP1$p\x1b)1\x1b)B\x1b(B\x1b\\");

        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.pane
                .active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::Ascii
        );
    }

    #[test]
    fn ris_resets_dec_color_state() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        let mut custom = term.inner.palette().clone();
        custom.bg = Srgb::new(24, 32, 48);
        custom.fg = Srgb::new(220, 210, 200);
        term.set_palette(custom.clone());
        term.process(b"\x1b[1;4;7,|\x1bP2$p4;2;8;9;10\x1b\\");
        term.process(b"\x1bc");

        super::handle_decrqss(b"1,|", &term.inner.pane, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;7;0,|\x1b\\");
        assert_eq!(term.pane.colors.palette.fg, custom.fg);
        assert_eq!(term.pane.colors.palette.bg, custom.bg);
        assert_eq!(term.pane.active.grid.default_bg, custom.bg);
        assert_eq!(term.visible_row(0).meta[0].bg, custom.bg);
    }
}
