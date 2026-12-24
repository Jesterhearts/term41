use palette::Srgb;
use vte_mode41::C1Mode;

use crate::TerminalModes;
use crate::Viewport;
use crate::conformance;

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
