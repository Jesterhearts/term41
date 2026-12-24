use vte_mode41::ConformanceLevel;

use crate::Terminal;
use crate::conformance;
use crate::cursor::DecCusr;
use crate::dec::color::report_alternate_text_color;
use crate::dec::color::report_color_assignment;
use crate::screen;
use crate::screen::grid::AttrChangeExtent;

pub(crate) fn handle_decrqss(
    selector: &[u8],
    terminal: &Terminal,
    output: &mut Vec<u8>,
) {
    let out = output;
    let c1_mode = terminal.modes.c1_mode;
    let screen = &terminal.active;
    let pen = screen.active_pen();

    match selector {
        b">4m" => {
            let level = terminal.modes.legacy_keys.modify_other_keys as u8;
            conformance::write_dcs(out, c1_mode, format_args!("1$r>4;{level}m"));
        }
        b"m" => {
            // The host can replay this SGR over any current rendition.
            let mut parts = vec!["0".into()];
            use font41::attrs::CellAttrs;
            let attrs = pen.attrs;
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
            append_sgr_color(&mut parts, 38, pen.fg_index, pen.fg);
            append_sgr_color(&mut parts, 48, pen.bg_index, pen.bg);
            if let Some(color) = pen.underline_color {
                append_sgr_color(&mut parts, 58, pen.underline_index, color);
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
            let ps = DecCusr::from_style(terminal.cursor_style);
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
            let ps = u8::from(pen.attrs.contains(font41::attrs::CellAttrs::PROTECTED));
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
