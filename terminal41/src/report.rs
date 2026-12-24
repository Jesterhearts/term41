use config41::CursorShape;
use config41::FeaturePermissions;
use config41::PermissionPolicy;
use palette::Srgb;
use vte_mode41::C1Mode;
use vte_mode41::ConformanceLevel;

use crate::Screen;
use crate::Terminal;
use crate::TerminalModes;
use crate::Viewport;
use crate::charset;
use crate::conformance;
use crate::dec::color::report_alternate_text_color;
use crate::dec::color::report_color_assignment;
use crate::drcs;
use crate::drcs::DrcsStore;
use crate::hex;
use crate::screen;
use crate::screen::grid::AttrChangeExtent;
#[cfg(test)]
use crate::test_support::TestTerm;

pub(crate) fn write_terminal_state_report(
    screen: &Screen,
    out: &mut Vec<u8>,
    c1_mode: C1Mode,
) {
    let payload = dectsr_payload(screen);
    conformance::push_dcs_prefix(out, c1_mode);
    out.extend_from_slice(b"1$s");
    out.extend_from_slice(&payload);
    conformance::push_st(out, c1_mode);
}

pub(crate) fn write_color_table_report(
    dec_color: &crate::DecColorState,
    out: &mut Vec<u8>,
    c1_mode: C1Mode,
    space: crate::DecColorSpace,
) {
    let report = crate::report_color_table(dec_color, space);
    conformance::write_dcs(out, c1_mode, format_args!("2$s{report}"));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextAreaSize {
    rows: u32,
    cols: u32,
    height_px: u64,
    width_px: u64,
}

impl TextAreaSize {
    pub(crate) fn new(
        viewport: &Viewport,
        (cell_width, cell_height): (u32, u32),
    ) -> Self {
        Self {
            rows: viewport.rows,
            cols: viewport.cols,
            height_px: u64::from(viewport.rows) * u64::from(cell_height),
            width_px: u64::from(viewport.cols) * u64::from(cell_width),
        }
    }

    pub(crate) fn write_resize_report(
        self,
        c1_mode: C1Mode,
        out: &mut Vec<u8>,
    ) {
        let Self {
            rows,
            cols,
            height_px,
            width_px,
        } = self;
        conformance::write_csi(
            out,
            c1_mode,
            format_args!("48;{rows};{cols};{height_px};{width_px}t"),
        );
    }
}

pub(crate) fn write_color_scheme_report(
    out: &mut Vec<u8>,
    c1_mode: C1Mode,
    background: Srgb<u8>,
) {
    let luma = 299 * u32::from(background.red)
        + 587 * u32::from(background.green)
        + 114 * u32::from(background.blue);
    let scheme = if luma < 128_000 { 1 } else { 2 };
    conformance::write_csi(out, c1_mode, format_args!("?997;{scheme}n"));
}

pub(crate) fn write_visibility_report(
    out: &mut Vec<u8>,
    c1_mode: C1Mode,
    view_hidden: bool,
) {
    let state = if view_hidden { 2 } else { 1 };
    conformance::write_csi(out, c1_mode, format_args!("?999;{state}n"));
}

pub(crate) fn handle_decrqss(
    selector: &[u8],
    terminal: &mut Terminal,
    output: &mut Vec<u8>,
) {
    let out = output;
    let c1_mode = terminal.modes.c1_mode;
    let screen = &terminal.active;
    let status = screen
        .status_line
        .as_ref()
        .filter(|_| screen::status_line_selected(screen));

    match selector {
        b">4m" => {
            let level = terminal.modes.legacy_keys.modify_other_keys as u8;
            conformance::write_dcs(out, c1_mode, format_args!("1$r>4;{level}m"));
        }
        b"m" => {
            // The host can replay this SGR over any current rendition.
            let mut parts = vec!["0".into()];
            use font41::attrs::CellAttrs;
            let (attrs, fg_index, fg, bg_index, bg, underline_index, underline_color) = status
                .map_or(
                    (
                        screen.pen.attrs,
                        screen.pen.fg_index,
                        screen.pen.fg,
                        screen.pen.bg_index,
                        screen.pen.bg,
                        screen.pen.underline_index,
                        screen.pen.underline_color,
                    ),
                    |status| {
                        (
                            status.pen.attrs,
                            status.pen.fg_index,
                            status.pen.fg,
                            status.pen.bg_index,
                            status.pen.bg,
                            status.pen.underline_index,
                            status.pen.underline_color,
                        )
                    },
                );
            for (attribute, parameter) in [
                (CellAttrs::SINGLE_UNDERLINE, "4"),
                (CellAttrs::DOUBLE_UNDERLINE, "4:2"),
                (CellAttrs::CURLY_UNDERLINE, "4:3"),
                (CellAttrs::DOTTED_UNDERLINE, "4:4"),
                (CellAttrs::DASHED_UNDERLINE, "4:5"),
                (CellAttrs::BLINK, "5"),
                (CellAttrs::RAPID_BLINK, "6"),
            ] {
                if attrs.contains(attribute) {
                    parts.push(parameter.into());
                }
            }
            if attrs.contains(font41::attrs::CellAttrs::BOLD) {
                parts.push("1".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::DIM) {
                parts.push("2".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::ITALIC) {
                parts.push("3".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::REVERSE) {
                parts.push("7".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::HIDDEN) {
                parts.push("8".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::STRIKETHROUGH) {
                parts.push("9".into());
            }
            if attrs.contains(font41::attrs::CellAttrs::OVERLINE) {
                parts.push("53".into());
            }
            append_sgr_color(&mut parts, 38, fg_index, fg);
            append_sgr_color(&mut parts, 48, bg_index, bg);
            if let Some(color) = underline_color {
                append_sgr_color(&mut parts, 58, underline_index, color);
            }
            let sgr = parts.join(";");
            conformance::write_dcs(out, c1_mode, format_args!("1$r{sgr}m"));
        }
        b"r" => {
            let top = terminal.active.scroll_top + 1;
            let bottom = terminal.active.scroll_bottom + 1;
            conformance::write_dcs(out, c1_mode, format_args!("1$r{top};{bottom}r"));
        }
        b"s" => {
            let left = terminal.active.left_margin + 1;
            let right = terminal.active.right_margin + 1;
            conformance::write_dcs(out, c1_mode, format_args!("1$r{left};{right}s"));
        }
        b"t" => {
            let lines = screen::page_rows(&terminal.active).unwrap_or(terminal.viewport.rows);
            conformance::write_dcs(out, c1_mode, format_args!("1$r{lines}t"));
        }
        b"$|" => {
            conformance::write_dcs(
                out,
                c1_mode,
                format_args!("1$r{}$|", terminal.viewport.cols),
            );
        }
        b"*|" => {
            conformance::write_dcs(
                out,
                c1_mode,
                format_args!("1$r{}*|", terminal.viewport.rows),
            );
        }
        b"\"p" => {
            let level = terminal.modes.conformance_level.da1_code();
            if terminal.modes.conformance_level == ConformanceLevel::Level1 {
                conformance::write_dcs(out, c1_mode, format_args!("1$r{level}\"p"));
            } else {
                conformance::write_dcs(
                    out,
                    c1_mode,
                    format_args!("1$r{level};{}\"p", terminal.modes.c1_mode.decscl_param()),
                );
            }
        }
        b"*x" => {
            let ps = match terminal.active.attr_change_extent {
                AttrChangeExtent::Stream => 1,
                AttrChangeExtent::Rectangle => 2,
            };
            conformance::write_dcs(out, c1_mode, format_args!("1$r{ps}*x"));
        }
        b" q" => {
            let ps = match (terminal.cursor_style.shape, terminal.cursor_style.blink) {
                (CursorShape::Block, true) => 1,
                (CursorShape::Block, false) => 2,
                (CursorShape::Underline, true) => 3,
                (CursorShape::Underline, false) => 4,
                (CursorShape::Beam, true) => 5,
                (CursorShape::Beam, false) => 6,
            };
            conformance::write_dcs(out, c1_mode, format_args!("1$r{ps} q"));
        }
        b"$}" => {
            let ps = match terminal.active.active_display {
                screen::ActiveDisplay::Main => 0,
                screen::ActiveDisplay::Status => 1,
            };
            conformance::write_dcs(out, c1_mode, format_args!("1$r{ps}$}}"));
        }
        b"$~" => {
            let ps = match terminal.active.status_display {
                screen::StatusDisplayKind::None => 0,
                screen::StatusDisplayKind::Indicator => 1,
                screen::StatusDisplayKind::HostWritable => 2,
            };
            conformance::write_dcs(out, c1_mode, format_args!("1$r{ps}$~"));
        }
        b"+q" if terminal.udk_feature_enabled() => {
            let report = terminal.protocol.udks.report_local_functions();
            conformance::write_dcs(out, c1_mode, format_args!("1$r{report}+q"));
        }
        b"*}" if terminal.udk_feature_enabled() => {
            let report = terminal.protocol.udks.report_local_function_keys();
            conformance::write_dcs(out, c1_mode, format_args!("1$r{report}*}}"));
        }
        b"+r" if terminal.udk_feature_enabled() => {
            let report = terminal.protocol.udks.report_modifier_keys();
            conformance::write_dcs(out, c1_mode, format_args!("1$r{report}+r"));
        }
        [item @ b'0'..=b'9', b',', kind @ (b'|' | b'}')] => {
            let item = (item - b'0') as u16;
            let report = if *kind == b'|' {
                report_color_assignment(&terminal.colors.dec_color, item)
            } else {
                report_alternate_text_color(&terminal.colors.dec_color, item)
            };
            if let Some(report) = report {
                conformance::write_dcs(out, c1_mode, format_args!("1$r{report}"));
            } else {
                conformance::write_dcs(out, c1_mode, format_args!("0$r"));
            }
        }
        [b'1', b'0'..=b'5', b',', b'}'] => {
            let item = selector[0..2]
                .iter()
                .fold(0u16, |acc, b| acc * 10 + (b - b'0') as u16);
            if let Some(report) = report_alternate_text_color(&terminal.colors.dec_color, item) {
                conformance::write_dcs(out, c1_mode, format_args!("1$r{report}"));
            } else {
                conformance::write_dcs(out, c1_mode, format_args!("0$r"));
            }
        }
        b"\"q" => {
            let attrs = status.map_or(screen.pen.attrs, |status| status.pen.attrs);
            let ps = u8::from(attrs.contains(font41::attrs::CellAttrs::PROTECTED));
            conformance::write_dcs(out, c1_mode, format_args!("1$r{ps}\"q"));
        }
        _ => {
            conformance::write_dcs(out, c1_mode, format_args!("0$r"));
        }
    }
}

fn append_sgr_color(
    parts: &mut Vec<String>,
    selector: u8,
    source: crate::color::ColorSource,
    color: palette::Srgb<u8>,
) {
    use crate::color::ColorSource;
    match source {
        ColorSource::Default => {}
        ColorSource::Indexed(index @ 0..=15) if matches!(selector, 38 | 48) => {
            let base = if index < 8 {
                selector - 8
            } else {
                selector + 52
            };
            parts.push((base + index % 8).to_string());
        }
        ColorSource::Indexed(index) => parts.push(format!("{selector};5;{index}")),
        ColorSource::Dec(_) | ColorSource::Direct => {
            let palette::rgb::Rgb {
                red, green, blue, ..
            } = color;
            parts.push(format!("{selector};2;{red};{green};{blue}"));
        }
    }
}

pub(crate) fn current_page_number(screen: &Screen) -> u32 {
    screen
        .page_memory
        .as_ref()
        .map(|page| page.active_page + 1)
        .unwrap_or(1)
}

fn encode_report_byte(bits: u8) -> char {
    char::from(0x40 | (bits & 0x1f))
}

fn decode_report_byte(field: &str) -> Option<u8> {
    let &[byte] = field.as_bytes() else {
        return None;
    };
    (0x40..=0x5f).contains(&byte).then_some(byte & 0x1f)
}

fn encode_srend(screen: &Screen) -> String {
    let mut bits = 0u8;
    if screen.pen.attrs.contains(font41::attrs::CellAttrs::BOLD) {
        bits |= 1;
    }
    if screen.pen.attrs & font41::attrs::CellAttrs::UNDERLINE_MASK
        != font41::attrs::CellAttrs::empty()
    {
        bits |= 2;
    }
    if screen
        .pen
        .attrs
        .intersects(font41::attrs::CellAttrs::BLINK | font41::attrs::CellAttrs::RAPID_BLINK)
    {
        bits |= 4;
    }
    if screen.pen.attrs.contains(font41::attrs::CellAttrs::REVERSE) {
        bits |= 8;
    }
    encode_report_byte(bits).to_string()
}

fn encode_satt(screen: &Screen) -> String {
    let bits = if screen
        .pen
        .attrs
        .contains(font41::attrs::CellAttrs::PROTECTED)
    {
        1
    } else {
        0
    };
    encode_report_byte(bits).to_string()
}

fn encode_sflag(
    screen: &Screen,
    viewport: &Viewport,
) -> String {
    let mut bits = 0u8;
    if screen.origin_mode {
        bits |= 1;
    }
    if screen.autowrap && screen.cursor.col == crate::screen::main_print_cols(screen, viewport) {
        bits |= 8;
    }
    match screen.charset.single_shift {
        Some(charset::GraphicSetSlot::G2) => bits |= 2,
        Some(charset::GraphicSetSlot::G3) => bits |= 4,
        _ => {}
    }
    encode_report_byte(bits).to_string()
}

fn charset_size_bit(charset: charset::CharacterSet) -> u8 {
    match charset {
        charset::CharacterSet::IsoLatin1Supplemental
        | charset::CharacterSet::Drcs(_, drcs::CharsetSize::Cs96) => 1,
        _ => 0,
    }
}

fn encode_scss(screen: &Screen) -> String {
    let bits = charset_size_bit(screen.charset.designated(charset::GraphicSetSlot::G0))
        | (charset_size_bit(screen.charset.designated(charset::GraphicSetSlot::G1)) << 1)
        | (charset_size_bit(screen.charset.designated(charset::GraphicSetSlot::G2)) << 2)
        | (charset_size_bit(screen.charset.designated(charset::GraphicSetSlot::G3)) << 3);
    encode_report_byte(bits).to_string()
}

fn charset_designator_bytes(
    charset: charset::CharacterSet,
    drcs: &DrcsStore,
) -> Option<Vec<u8>> {
    match charset {
        charset::CharacterSet::Drcs(buffer_id, _) => drcs
            .designation_for_buffer(buffer_id)
            .map(|bytes| bytes.to_vec()),
        charset => charset::designator_for_charset(charset).map(|bytes| bytes.to_vec()),
    }
}

fn encode_sdesig(
    screen: &Screen,
    drcs: &DrcsStore,
) -> Option<String> {
    let mut data = vec![];
    for slot in [
        charset::GraphicSetSlot::G0,
        charset::GraphicSetSlot::G1,
        charset::GraphicSetSlot::G2,
        charset::GraphicSetSlot::G3,
    ] {
        data.extend(charset_designator_bytes(
            screen.charset.designated(slot),
            drcs,
        )?);
    }
    String::from_utf8(data).ok()
}

pub(crate) fn deccir_report(
    screen: &Screen,
    viewport: &Viewport,
    _modes: &TerminalModes,
    drcs: &DrcsStore,
) -> Option<String> {
    let row = screen::cursor_report_row(screen, viewport) + 1;
    let col = crate::screen::visible_cursor_column(screen, viewport) + 1;
    let pgl = screen.charset.gl_slot() as u8;
    let pgr = screen.charset.gr_slot() as u8;
    let sdesig = encode_sdesig(screen, drcs)?;
    Some(format!(
        "{row};{col};{};{};{};{};{pgl};{pgr};{};{sdesig}",
        current_page_number(screen),
        encode_srend(screen),
        encode_satt(screen),
        encode_sflag(screen, viewport),
        encode_scss(screen),
    ))
}

pub(crate) fn dectabsr_report(screen: &Screen) -> String {
    screen
        .tab_stops
        .iter()
        .enumerate()
        .filter_map(|(idx, &set)| set.then_some((idx + 1).to_string()))
        .collect::<Vec<_>>()
        .join("/")
}

fn append_ddd2_payload(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b)B");
}

fn append_ddd3_payload(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b(B");
}

pub(crate) fn dectsr_payload(screen: &Screen) -> Vec<u8> {
    let mut payload = Vec::new();
    if screen.charset.designated(charset::GraphicSetSlot::G1) == charset::CharacterSet::Ascii {
        append_ddd2_payload(&mut payload);
    }
    if screen.charset.designated(charset::GraphicSetSlot::G0) == charset::CharacterSet::Ascii {
        append_ddd3_payload(&mut payload);
    }
    payload
}

pub(crate) fn restore_dectsr(
    payload: &[u8],
    screen: &mut Screen,
) -> bool {
    if payload.is_empty() {
        return false;
    }

    let mut charset = screen.charset;
    for control in payload.chunks(3) {
        match control {
            b"\x1b)1" => {}
            b"\x1b)B" => {
                charset.designate(charset::GraphicSetSlot::G1, charset::CharacterSet::Ascii)
            }
            b"\x1b(B" => {
                charset.designate(charset::GraphicSetSlot::G0, charset::CharacterSet::Ascii)
            }
            _ => return false,
        }
    }
    screen.charset = charset;
    true
}

fn parse_deccir_designators(mut bytes: &[u8]) -> Option<[Vec<u8>; 4]> {
    let mut parsed: [Vec<u8>; 4] = std::array::from_fn(|_| Vec::new());
    for slot in &mut parsed {
        while slot.len() < 2 && matches!(bytes.first(), Some(0x20..=0x2f)) {
            slot.push(bytes[0]);
            bytes = &bytes[1..];
        }
        let final_byte = *bytes.first()?;
        if !(0x30..=0x7e).contains(&final_byte) {
            return None;
        }
        slot.push(final_byte);
        bytes = &bytes[1..];
    }
    bytes.is_empty().then_some(parsed)
}

fn decode_charset_sizes(bits: u8) -> [drcs::CharsetSize; 4] {
    std::array::from_fn(|idx| {
        if bits & (1 << idx) != 0 {
            drcs::CharsetSize::Cs96
        } else {
            drcs::CharsetSize::Cs94
        }
    })
}

#[cfg(test)]
#[test]
fn dec_restores_leave_live_state_unchanged_until_a_valid_terminator() {
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b(0\x1b[3;4H");
    let charset = term.active.charset;
    let cursor = term.cursor();
    let stops = term.active.tab_stops.clone();

    term.process(b"\x1bP1$p\x1b");
    term.process(b"(B");
    assert_eq!(term.active.charset, charset);
    term.process(b"\x18");
    assert_eq!(term.active.charset, charset);
    term.process(b"\x1bP1$p\x1b(Bbad\x1b\\");
    assert_eq!(term.active.charset, charset);
    term.process(b"\x1bP1$t1;1;1;A;@;@;0;1;@;BBB!\x1b\\");
    assert_eq!(term.active.charset, charset);
    assert_eq!(term.cursor(), cursor);
    term.process(b"\x1bP2$t1/bad\x1b\\");
    assert_eq!(term.active.tab_stops, stops);

    term.process(b"\x1bP1$p\x1b(B\x1b\\");
    assert_ne!(term.active.charset, charset);
    term.process(b"\x1bP2$t1/5\x1b\\");
    assert!(term.active.tab_stops[0] && term.active.tab_stops[4]);
    assert_eq!(
        term.active.tab_stops.iter().filter(|&&stop| stop).count(),
        2
    );
}

#[cfg(test)]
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

#[cfg(test)]
#[test]
fn cursor_report_restore_ends_grapheme_continuation() {
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?2027hAB");
    term.process(b"\x1bP1$t1;2;1;@;@;@;0;2;@;BB%5%5\x1b\\");
    assert_eq!(term.cursor(), (0, 1));
    term.process("\u{0301}".as_bytes());
    assert_eq!(term.row_text(0).trim_end(), "AB");
}

#[cfg(test)]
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

pub(crate) fn restore_deccir(
    payload: &[u8],
    screen: &mut Screen,
    viewport: &Viewport,
    _modes: &mut TerminalModes,
    drcs: &DrcsStore,
) -> bool {
    let Ok(text) = std::str::from_utf8(payload) else {
        return false;
    };
    // The final field contains four designators, each of which can end in ';'.
    let mut fields = text.splitn(10, ';');
    let Some(row) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(col) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(page) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(srend_bits) = fields.next().and_then(decode_report_byte) else {
        return false;
    };
    let Some(satt_bits) = fields.next().and_then(decode_report_byte) else {
        return false;
    };
    let Some(sflag_bits) = fields.next().and_then(decode_report_byte) else {
        return false;
    };
    let Some(pgl) = fields.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    let Some(pgr) = fields.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    let Some(scss_bits) = fields.next().and_then(decode_report_byte) else {
        return false;
    };
    let Some(sdesig) = fields.next().map(str::as_bytes) else {
        return false;
    };
    let mut attrs = screen.pen.attrs;
    attrs.remove(
        font41::attrs::CellAttrs::BOLD
            | font41::attrs::CellAttrs::BLINK
            | font41::attrs::CellAttrs::RAPID_BLINK
            | font41::attrs::CellAttrs::REVERSE
            | font41::attrs::CellAttrs::UNDERLINE_MASK,
    );
    if srend_bits & 1 != 0 {
        attrs.insert(font41::attrs::CellAttrs::BOLD);
    }
    if srend_bits & 2 != 0 {
        attrs.insert(font41::attrs::CellAttrs::SINGLE_UNDERLINE);
    }
    if srend_bits & 4 != 0 {
        attrs.insert(font41::attrs::CellAttrs::BLINK);
    }
    if srend_bits & 8 != 0 {
        attrs.insert(font41::attrs::CellAttrs::REVERSE);
    }

    if satt_bits & 1 != 0 {
        attrs.insert(font41::attrs::CellAttrs::PROTECTED);
    } else {
        attrs.remove(font41::attrs::CellAttrs::PROTECTED);
    }

    let mut charset_state = screen.charset;
    charset_state.single_shift = match sflag_bits & 0b110 {
        0b010 => Some(charset::GraphicSetSlot::G2),
        0b100 => Some(charset::GraphicSetSlot::G3),
        _ => None,
    };

    let gl = match pgl {
        0 => charset::GraphicSetSlot::G0,
        1 => charset::GraphicSetSlot::G1,
        2 => charset::GraphicSetSlot::G2,
        3 => charset::GraphicSetSlot::G3,
        _ => return false,
    };
    let gr = match pgr {
        0 => charset::GraphicSetSlot::G0,
        1 => charset::GraphicSetSlot::G1,
        2 => charset::GraphicSetSlot::G2,
        3 => charset::GraphicSetSlot::G3,
        _ => return false,
    };
    let sizes = decode_charset_sizes(scss_bits);
    let designators = match parse_deccir_designators(sdesig) {
        Some(designators) => designators,
        None => return false,
    };
    for (slot, (size, designator)) in [
        charset::GraphicSetSlot::G0,
        charset::GraphicSetSlot::G1,
        charset::GraphicSetSlot::G2,
        charset::GraphicSetSlot::G3,
    ]
    .into_iter()
    .zip(sizes.into_iter().zip(designators))
    {
        let Some(charset) = charset::resolve_designator(drcs, &designator, size) else {
            return false;
        };
        charset_state.designate(slot, charset);
    }
    charset_state.set_gl(gl);
    charset_state.set_gr(gr);

    if let Some(page_memory) = screen.page_memory.as_mut() {
        page_memory.active_page = page
            .saturating_sub(1)
            .min(page_memory.page_count().saturating_sub(1));
    }
    screen.cursor.row = row.saturating_sub(1).min(viewport.rows.saturating_sub(1));
    let cols = crate::screen::current_row_display_cols(screen, viewport);
    screen.cursor.col = col.saturating_sub(1).min(cols.saturating_sub(1));
    screen.grapheme_continuation = false;
    screen.last_char = None;
    let print_cols = crate::screen::main_print_cols(screen, viewport);
    if sflag_bits & 8 != 0 && screen.autowrap && col == print_cols {
        if print_cols < cols {
            let row = screen::active_row_index(screen, viewport);
            let last = print_cols as usize - 1;
            screen.last_char = screen
                .grid
                .rows
                .get(row)
                .and_then(|row| {
                    let start = row.grapheme_start(last);
                    Some(crate::screen::PrintedCell {
                        text: row.cells.get(start)?.clone(),
                        width: last - start + 1,
                    })
                })
                .or_else(|| {
                    Some(crate::screen::PrintedCell {
                        text: " ".into(),
                        width: 1,
                    })
                });
        }
        screen.cursor.col = print_cols;
    }
    screen.pen.attrs = attrs;
    screen.origin_mode = sflag_bits & 1 != 0;
    screen.charset = charset_state;
    true
}

pub(crate) fn restore_dectabsr(
    payload: &[u8],
    screen: &mut Screen,
) -> bool {
    if payload.is_empty() {
        screen.tab_stops.fill(false);
        return true;
    }
    let Ok(text) = std::str::from_utf8(payload) else {
        return false;
    };
    let Ok(columns) = text
        .split('/')
        .map(str::parse::<usize>)
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    screen.tab_stops.fill(false);
    for col in columns {
        let idx = col.saturating_sub(1);
        if idx < screen.tab_stops.len() {
            screen.tab_stops[idx] = true;
        }
    }
    true
}

pub(crate) fn write_primary_device_attributes(
    output: &mut Vec<u8>,
    modes: &TerminalModes,
    protocol: &crate::TerminalProtocolState,
) {
    let macros = protocol.can_use_macros();
    let keys = protocol.can_program_keys();
    let mut level = modes.conformance_level.da1_code();
    if !macros && !keys {
        level = level.min(63);
    }

    let limits = protocol.limits;
    let sixel =
        limits.inline_graphics_payload_bytes > 0 && limits.inline_graphics_decoded_bytes > 0;
    let drcs = limits.drcs_payload_bytes > 0 && limits.drcs_storage_bytes > 0;
    let features = [
        (protocol.feature_permissions.host_resize, ";1"),
        (sixel, ";4"),
        (true, ";6"), // Selective erase.
        (drcs, ";7"),
        (keys, ";8"),
        (true, ";9;15"),     // National replacement sets and DEC Technical.
        (true, ";21;22;28"), // Horizontal scrolling, color and rectangles.
        (macros, ";32"),
    ];
    conformance::write_csi(output, modes.c1_mode, format_args!("?{level}"));
    for (enabled, codes) in features {
        if enabled {
            output.extend_from_slice(codes.as_bytes());
        }
    }
    output.push(b'c');
}

pub(crate) fn write_device_status(
    output: &mut Vec<u8>,
    c1_mode: C1Mode,
    protocol: &crate::TerminalProtocolState,
    selector: u16,
    request_id: u16,
) {
    let status = match selector {
        15 => "13", // No printer.
        25 if protocol.can_program_keys() && !protocol.udks.locked() => "20",
        25 => "21",
        26 => "27;0;0;0", // Unknown keyboard language, ready, default type.
        55 => "50",       // DEC locator ready.
        56 => "57;0",
        62 => {
            let blocks = if protocol.can_use_macros() {
                protocol
                    .macros
                    .free_blocks(protocol.limits.macro_storage_bytes)
            } else {
                0
            };
            return conformance::write_csi(output, c1_mode, format_args!("{blocks}*{{"));
        }
        63 => {
            let checksum = if protocol.can_use_macros() {
                protocol.macros.checksum()
            } else {
                0
            };
            return conformance::write_dcs(
                output,
                c1_mode,
                format_args!("{request_id}!~{checksum:04X}"),
            );
        }
        75 => "70", // No data integrity error.
        85 => "83", // Multiple sessions are not configured.
        _ => return,
    };
    conformance::write_csi(output, c1_mode, format_args!("?{status}n"));
}

pub(crate) fn handle_xtgettcap(
    payload: &[u8],
    c1_mode: C1Mode,
    feature_permissions: &FeaturePermissions,
    output: &mut Vec<u8>,
) {
    // Some clients parse just one capability per DCS.
    let mut requested = false;
    let start = output.len();
    for encoded_name in payload
        .split(|&b| b == b';')
        .filter(|part| !part.is_empty())
    {
        requested = true;
        let Some(name) = hex::decode(encoded_name).and_then(|bytes| String::from_utf8(bytes).ok())
        else {
            continue;
        };
        let key = modified_key_capability(&name);
        let Some(value) = key
            .as_deref()
            .map(str::as_bytes)
            .or_else(|| xtgettcap_value(&name, feature_permissions))
        else {
            continue;
        };

        conformance::push_dcs_prefix(output, c1_mode);
        output.extend_from_slice(b"1+r");
        output.extend_from_slice(encoded_name);
        // Boolean terminfo capabilities have a name only.
        if !value.is_empty() {
            output.push(b'=');
            output.extend_from_slice(hex_encode(value).as_bytes());
        }
        conformance::push_st(output, c1_mode);
    }

    if requested && output.len() == start {
        write_xtgettcap_failure(output, c1_mode);
    }
}

fn modified_key_capability(name: &str) -> Option<String> {
    // Extended function key names describe modified F1-F12, independent
    // of the number of physical function keys on the keyboard.
    if let Some(number) = name.strip_prefix("kf") {
        if number.len() != 2 || !number.as_bytes()[0].is_ascii_digit() {
            return None;
        }
        let number = number.parse::<usize>().ok()?;
        if !(13..=63).contains(&number) {
            return None;
        }
        let modifier = [2, 5, 6, 3, 4][(number - 13) / 12];
        let key = (number - 1) % 12;
        return Some(if key < 4 {
            let letter = ['P', 'Q', 'R', 'S'][key];
            format!("\x1b[1;{modifier}{letter}")
        } else {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][key - 4];
            format!("\x1b[{code};{modifier}~")
        });
    }
    let (base, modifier) = match name.as_bytes().last()? {
        n @ b'3'..=b'7' => (&name[..name.len() - 1], n - b'0'),
        _ => (name, 2),
    };
    let (code, letter) = match base {
        "kUP" => (1, 'A'),
        "kDN" => (1, 'B'),
        "kRIT" => (1, 'C'),
        "kLFT" => (1, 'D'),
        "kEND" => (1, 'F'),
        "kHOM" => (1, 'H'),
        "kIC" => (2, '~'),
        "kDC" => (3, '~'),
        "kPRV" => (5, '~'),
        "kNXT" => (6, '~'),
        _ => return None,
    };
    Some(format!("\x1b[{code};{modifier}{letter}"))
}

fn xtgettcap_value(
    name: &str,
    feature_permissions: &FeaturePermissions,
) -> Option<&'static [u8]> {
    if name == "Ms" {
        return (feature_permissions.clipboard.write != PermissionPolicy::Deny)
            .then_some(b"\x1b]52;%p1%s;%p2%s\x07" as &[u8]);
    }

    match name {
        "am" | "bce" | "ccc" | "hs" | "km" | "mir" | "msgr" | "npc" | "xenl"
        | "AX" | "Tc" | "Su" | "XT" | "fullkbd" => Some(b""),
        "it" => Some(b"8"),
        "pairs" => Some(b"32767"),
        "cols" => Some(b"80"),
        "lines" => Some(b"24"),
        "Cs" => Some(b"\x1b]12;%p1%s\x07"),
        "Cr" => Some(b"\x1b]112\x07"),
        "is2" | "rs2" => Some(b"\x1b[!p\x1b[?3;4l\x1b[4l\x1b>"),
        "Sync" => Some(b"\x1b[?2026%?%p1%{1}%=%th%el%;"),
        "BE" => Some(b"\x1b[?2004h"),
        "BD" => Some(b"\x1b[?2004l"),
        "PS" => Some(b"\x1b[200~"),
        "PE" => Some(b"\x1b[201~"),
        "fe" => Some(b"\x1b[?1004h"),
        "fd" => Some(b"\x1b[?1004l"),
        "kxIN" => Some(b"\x1b[I"),
        "kxOUT" => Some(b"\x1b[O"),
        "kmous" => Some(b"\x1b[<"),
        "XM" => Some(b"\x1b[?1006;1000%?%p1%th%el%;"),
        "xm" => Some(b"\x1b[<%i%p3%d;%p1%d;%p2%d%?%p4%tM%em%;"),
        "RV" => Some(b"\x1b[>c"),
        "rv" => Some(b"\x1b\\[>[0-9]+;[0-9]+;[0-9]+c"),
        "XR" => Some(b"\x1b[>0q"),
        "xr" => Some(b"\x1bP>\\|[ -~]+\x1b\\\\"),
        "Enmg" => Some(b"\x1b[?69h"),
        "Dsmg" => Some(b"\x1b[?69l"),
        "Clmg" => Some(b"\x1b[s"),
        "Cmg" => Some(b"\x1b[%i%p1%d;%p2%ds"),
        "clear" => Some(b"\x1b[H\x1b[2J"),
        "E3" => Some(b"\x1b[3J"),
        "bel" | "fsl" => Some(b"\x07"),
        "flash" => Some(b"\x1b[?5h$<100/>\x1b[?5l"),
        "tsl" => Some(b"\x1b]2;"),
        "dsl" => Some(b"\x1b]2;\x07"),
        "cr" => Some(b"\r"),
        "ht" => Some(b"\t"),
        "hts" => Some(b"\x1bH"),
        "tbc" => Some(b"\x1b[3g"),
        "cbt" => Some(b"\x1b[Z"),
        "civis" => Some(b"\x1b[?25l"),
        "cnorm" => Some(b"\x1b[?12l\x1b[?25h"),
        "cvvis" => Some(b"\x1b[?12;25h"),
        "csr" => Some(b"\x1b[%i%p1%d;%p2%dr"),
        "cup" => Some(b"\x1b[%i%p1%d;%p2%dH"),
        "home" => Some(b"\x1b[H"),
        "hpa" => Some(b"\x1b[%i%p1%dG"),
        "vpa" => Some(b"\x1b[%i%p1%dd"),
        "cub" => Some(b"\x1b[%p1%dD"),
        "cub1" => Some(b"\x08"),
        "cud" => Some(b"\x1b[%p1%dB"),
        "cud1" | "ind" => Some(b"\n"),
        "cuf" => Some(b"\x1b[%p1%dC"),
        "cuf1" => Some(b"\x1b[C"),
        "cuu" => Some(b"\x1b[%p1%dA"),
        "cuu1" => Some(b"\x1b[A"),
        "sc" => Some(b"\x1b7"),
        "rc" => Some(b"\x1b8"),
        "ri" => Some(b"\x1bM"),
        "indn" => Some(b"\x1b[%p1%dS"),
        "rin" => Some(b"\x1b[%p1%dT"),
        "dch" => Some(b"\x1b[%p1%dP"),
        "dch1" => Some(b"\x1b[P"),
        "ich" => Some(b"\x1b[%p1%d@"),
        "ich1" => Some(b"\x1b[@"),
        "dl" => Some(b"\x1b[%p1%dM"),
        "dl1" => Some(b"\x1b[M"),
        "il" => Some(b"\x1b[%p1%dL"),
        "il1" => Some(b"\x1b[L"),
        "ech" => Some(b"\x1b[%p1%dX"),
        "ed" => Some(b"\x1b[J"),
        "el" => Some(b"\x1b[K"),
        "el1" => Some(b"\x1b[1K"),
        "rep" => Some(b"%p1%c%?%p2%{1}%>%t\x1b[%p2%{1}%-%db%;"),
        "smcup" => Some(b"\x1b[?1049h"),
        "rmcup" => Some(b"\x1b[?1049l"),
        "smkx" => Some(b"\x1b[?1h\x1b="),
        "rmkx" => Some(b"\x1b[?1l\x1b>"),
        "smam" => Some(b"\x1b[?7h"),
        "rmam" => Some(b"\x1b[?7l"),
        "smir" => Some(b"\x1b[4h"),
        "rmir" => Some(b"\x1b[4l"),
        "smacs" => Some(b"\x1b(0"),
        "rmacs" => Some(b"\x1b(B"),
        "acsc" => Some(b"++,,--..00``aaffgghhiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~"),
        "rs1" => Some(b"\x1bc"),
        "u6" => Some(b"\x1b[%i%d;%dR"),
        "u7" => Some(b"\x1b[6n"),
        "u8" => Some(b"\x1b[?%[;0123456789]c"),
        "u9" => Some(b"\x1b[c"),
        "bold" => Some(b"\x1b[1m"),
        "dim" => Some(b"\x1b[2m"),
        "sitm" => Some(b"\x1b[3m"),
        "ritm" => Some(b"\x1b[23m"),
        "smul" => Some(b"\x1b[4m"),
        "rmul" => Some(b"\x1b[24m"),
        "blink" => Some(b"\x1b[5m"),
        "smso" | "rev" => Some(b"\x1b[7m"),
        "rmso" => Some(b"\x1b[27m"),
        "invis" => Some(b"\x1b[8m"),
        "smxx" => Some(b"\x1b[9m"),
        "rmxx" => Some(b"\x1b[29m"),
        "Smol" => Some(b"\x1b[53m"),
        "Rmol" => Some(b"\x1b[55m"),
        "sgr0" => Some(b"\x1b(B\x1b[m"),
        "sgr" => Some(b"%?%p9%t\x1b(0%e\x1b(B%;\x1b[0%?%p6%t;1%;%?%p5%t;2%;%?%p2%t;4%;%?%p1%p3%|%t;7%;%?%p4%t;5%;%?%p7%t;8%;m"),
        "op" => Some(b"\x1b[39;49m"),
        "oc" => Some(b"\x1b]104\x07"),
        "initc" => Some(b"\x1b]4;%p1%d;rgb:%p2%{255}%*%{1000}%/%02X/%p3%{255}%*%{1000}%/%02X/%p4%{255}%*%{1000}%/%02X\x07"),
        "setaf" => Some(b"\x1b[38;5;%p1%dm"),
        "setab" => Some(b"\x1b[48;5;%p1%dm"),
        "kbs" => Some(b"\x7f"),
        "kent" => Some(b"\x1bOM"),
        "kind" => Some(b"\x1b[1;2B"),
        "kri" => Some(b"\x1b[1;2A"),
        "Co" | "colors" => Some(b"256"),
        "TN" | "name" => Some(b"xterm-256color"),
        "RGB" => Some(b"8"),
        "Ss" => Some(b"\x1b[%p1%d q"),
        "Se" => Some(b"\x1b[ q"),
        "Smulx" => Some(b"\x1b[4:%p1%dm"),
        "Setulc" => Some(b"\x1b[58:2::%p1%{65536}%/%d:%p1%{256}%/%{256}%m%d:%p1%{256}%m%dm"),
        "setrgbf" => Some(b"\x1b[38:2:%p1%d:%p2%d:%p3%dm"),
        "setrgbb" => Some(b"\x1b[48:2:%p1%d:%p2%d:%p3%dm"),
        "kcuu1" | "ku" => Some(b"\x1bOA"),
        "kcud1" | "kd" => Some(b"\x1bOB"),
        "kcuf1" | "kr" => Some(b"\x1bOC"),
        "kcub1" | "kl" => Some(b"\x1bOD"),
        "khome" | "kh" => Some(b"\x1bOH"),
        "kend" | "@7" => Some(b"\x1bOF"),
        "kich1" | "kI" => Some(b"\x1b[2~"),
        "kdch1" | "kD" => Some(b"\x1b[3~"),
        "kpp" | "kP" => Some(b"\x1b[5~"),
        "knp" | "kN" => Some(b"\x1b[6~"),
        "kcbt" | "kB" => Some(b"\x1b[Z"),
        "kf1" | "k1" => Some(b"\x1bOP"),
        "kf2" | "k2" => Some(b"\x1bOQ"),
        "kf3" | "k3" => Some(b"\x1bOR"),
        "kf4" | "k4" => Some(b"\x1bOS"),
        "kf5" | "k5" => Some(b"\x1b[15~"),
        "kf6" | "k6" => Some(b"\x1b[17~"),
        "kf7" | "k7" => Some(b"\x1b[18~"),
        "kf8" | "k8" => Some(b"\x1b[19~"),
        "kf9" | "k9" => Some(b"\x1b[20~"),
        "kf10" | "k;" => Some(b"\x1b[21~"),
        "kf11" => Some(b"\x1b[23~"),
        "kf12" => Some(b"\x1b[24~"),
        _ => None,
    }
}

fn write_xtgettcap_failure(
    output: &mut Vec<u8>,
    c1_mode: C1Mode,
) {
    conformance::push_dcs_prefix(output, c1_mode);
    output.extend_from_slice(b"0+r");
    conformance::push_st(output, c1_mode);
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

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
            &mut term.inner.protocol,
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
            &mut term.inner.protocol,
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
            &mut term.inner.protocol,
            TerminalLimits {
                xtgettcap_payload_bytes: 3,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1b\\");
        assert!(term.take_pending_output().is_empty());

        settings::set_terminal_limits(
            &mut term.inner.protocol,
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
        super::handle_decrqss(b"t", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r72t\x1b\\");
        super::handle_decrqss(b"*|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r36*|\x1b\\");
        super::handle_decrqss(b"$|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r132$|\x1b\\");
    }

    #[test]
    fn decrqss_reports_status_and_attr_change_state() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2$~\x1b[1$}\x1b[2*x");
        super::handle_decrqss(b"$~", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2$~\x1b\\");
        super::handle_decrqss(b"$}", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1$}\x1b\\");
        super::handle_decrqss(b"*x", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2*x\x1b\\");
    }

    #[test]
    fn decrqss_reports_normal_text_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        super::handle_decrqss(b"1,|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;7;0,|\x1b\\");
    }

    #[test]
    fn decrqss_reports_window_frame_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2;4;5,|");
        super::handle_decrqss(b"2,|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r2;4;5,|\x1b\\");
    }

    #[test]
    fn decrqss_reports_alternate_text_color_assignment() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[13;4;5,}");
        super::handle_decrqss(b"13,}", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r13;4;5,}\x1b\\");
    }

    #[test]
    fn decctr_reports_current_color_table() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[2;2$u");
        let expected = format!(
            "\x1bP2$s{}\x1b\\",
            report_color_table(&term.colors.dec_color, DecColorSpace::Rgb)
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
        assert_eq!(term.colors.dec_color.table[16], Srgb::new(255, 128, 0));

        term.process(b"\x1b[2;2$u");
        assert_eq!(term.take_pending_output(), report);
    }

    #[test]
    fn decac_changes_effective_default_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[1;4;7,|x");

        assert_eq!(term.colors.palette.fg, term.colors.dec_color.table[4]);
        assert_eq!(term.colors.palette.bg, term.colors.dec_color.table[7]);
        assert_eq!(term.active.grid.default_fg, term.colors.dec_color.table[4]);
        assert_eq!(term.active.grid.default_bg, term.colors.dec_color.table[7]);
        assert_eq!(
            term.active.grid.rows[0].meta[0].fg,
            term.colors.dec_color.table[4]
        );
        assert_eq!(
            term.active.grid.rows[0].meta[0].bg,
            term.colors.dec_color.table[7]
        );

        super::handle_decrqss(b"1,|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;4;7,|\x1b\\");
    }

    #[test]
    fn decctr_restore_remaps_existing_default_colored_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"ab");
        term.process(b"\x1bP2$p0;2;1;2;3/7;2;10;20;30\x1b\\");

        let expected_bg = Srgb::new(3, 5, 8);
        let expected_fg = Srgb::new(26, 51, 77);

        assert_eq!(term.colors.palette.bg, expected_bg);
        assert_eq!(term.colors.palette.fg, expected_fg);
        assert_eq!(term.active.grid.rows[0].meta[0].fg, expected_fg);
        assert_eq!(term.active.grid.rows[0].meta[0].bg, expected_bg);
        assert_eq!(term.active.grid.rows[0].meta[1].fg, expected_fg);
        assert_eq!(term.active.grid.rows[0].meta[1].bg, expected_bg);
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
        let explicit_fg = term.active.grid.rows[0].meta[0].fg;

        term.process(b"\x1bP2$p0;2;1;2;3/7;2;10;20;30/1;2;200;10;10\x1b\\");

        assert_eq!(term.active.grid.rows[0].meta[0].fg, explicit_fg);
    }

    #[test]
    fn reported_sgr_replays_underline_and_blink_styles() {
        for style in ["4", "4:2", "4:3", "4:4", "4:5", "5", "6", "4:3;5;6"] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("\x1b[{style}m\x1bP$qm\x1b\\").as_bytes());
            let attrs = term.active.pen.attrs;
            let reply = term.take_pending_output();
            let sgr = reply
                .strip_prefix(b"\x1bP1$r")
                .unwrap()
                .strip_suffix(b"\x1b\\")
                .unwrap();
            term.process(b"\x1b[1;3;4;7;31;44;58;5;12m");
            term.process(&[b"\x1b[", sgr].concat());
            assert_eq!(term.active.pen.attrs, attrs, "SGR {style}");
            assert_eq!(term.active.pen.fg_index, crate::color::ColorSource::Default);
            assert_eq!(term.active.pen.bg_index, crate::color::ColorSource::Default);
            assert_eq!(term.active.pen.underline_color, None);
        }
    }

    #[test]
    fn decctr_restore_accepts_hls_entries() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1bP2$p16;1;0;50;100/17;1;120;50;100/18;1;240;50;100/19;1;360;50;100/20;1;240;40;0\x1b\\");
        assert_eq!(
            term.colors.dec_color.table[16..=20],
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
            term.colors.dec_color.lookup_table,
            crate::DecColorLookupTable::AlternateWithAttrs
        );
        term.process(b"\x1b[3){");
        assert_eq!(
            term.colors.dec_color.lookup_table,
            crate::DecColorLookupTable::AnsiSgr
        );
    }

    #[test]
    fn decrsps_restores_tab_stops() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[3g");
        term.process(b"\x1bP2$t4/9\x1b\\");
        assert!(term.active.tab_stops[3]);
        assert!(term.active.tab_stops[8]);
        assert!(!term.active.tab_stops[7]);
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

        assert_eq!(term.active.cursor.row, 1);
        assert_eq!(term.active.cursor.col, 2);
        assert!(
            term.active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::BOLD)
        );
        assert!(
            term.active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::SINGLE_UNDERLINE)
        );
        assert!(
            term.active
                .pen
                .attrs
                .contains(font41::attrs::CellAttrs::PROTECTED)
        );
        assert!(term.active.origin_mode);
        assert_eq!(
            term.active.charset.gl_slot(),
            crate::charset::GraphicSetSlot::G1
        );
        assert_eq!(
            term.active.charset.gr_slot(),
            crate::charset::GraphicSetSlot::G2
        );
        assert_eq!(
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::DecSpecialGraphics
        );
        assert_eq!(
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.active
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
        let charset = term.active.charset;
        let mut restore = b"\x1bP1$t".to_vec();
        restore.extend_from_slice(report.strip_prefix(b"\x1bP1$u").unwrap());

        term.process(b"\x1b+B\x1b[H");
        term.process(&restore);
        assert_eq!(term.active.charset, charset);
        assert_eq!((term.active.cursor.row, term.active.cursor.col), (1, 2));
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
            let charset = term.active.charset;
            let mut restore = b"\x1bP1$t".to_vec();
            restore.extend_from_slice(report.strip_prefix(b"\x1bP1$u").unwrap());

            term.process(b"\x1b(B\x1b[H");
            term.process(&restore);
            assert_eq!(term.active.charset, charset);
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
                term.active.pen.attrs,
                CellAttrs::ITALIC | CellAttrs::CURLY_UNDERLINE
            );

            term.process(restore);
            assert_eq!(term.active.pen.attrs, CellAttrs::ITALIC | expected);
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
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::DecSpecialGraphics
        );
        assert_eq!(
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G1),
            crate::charset::CharacterSet::DecTechnical
        );

        term.process(b"\x1bP1$p\x1b)B\x1b(B\x1b\\");

        assert_eq!(
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.active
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
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(
            term.active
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

        super::handle_decrqss(b"1,|", &mut term.inner, &mut term.effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1bP1$r1;7;0,|\x1b\\");
        assert_eq!(term.colors.palette.fg, custom.fg);
        assert_eq!(term.colors.palette.bg, custom.bg);
        assert_eq!(term.active.grid.default_bg, custom.bg);
        assert_eq!(term.visible_row(0).meta[0].bg, custom.bg);
    }
}
