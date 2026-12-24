use vte_mode41::C1Mode;

use crate::Screen;
use crate::Viewport;
use crate::charset;
use crate::conformance;
use crate::drcs;
use crate::drcs::DrcsStore;
use crate::screen;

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

pub(crate) fn restore_deccir(
    payload: &[u8],
    screen: &mut Screen,
    viewport: &Viewport,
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
