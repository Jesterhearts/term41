use font41::attrs::CellAttrs;
use palette::Srgb;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use crate::layout::FrameLayout;
use crate::paint::underline_style_for_render;

pub fn decorations_hidden_by_blink(
    snap: &TermSnapshot,
    attrs: CellAttrs,
    blink_off: bool,
    rapid_blink_off: bool,
) -> bool {
    ((blink_off && attrs.contains(CellAttrs::BLINK))
        || (rapid_blink_off && attrs.contains(CellAttrs::RAPID_BLINK)))
        && crate::paint::blink_animation_enabled(snap, attrs)
}

pub fn cell_decoration_spans(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    col: usize,
    (x, y, w, h): (f32, f32, f32, f32),
    color: Srgb<u8>,
    mut emit: impl FnMut((f32, f32, f32, f32), Srgb<u8>),
) {
    let attrs = row.attrs[col];
    if attrs.contains(CellAttrs::HIDDEN) {
        return;
    }
    let mut underline = underline_style_for_render(snap, attrs) & CellAttrs::UNDERLINE_MASK;
    if underline.is_empty() && row.has_link[col] {
        underline = CellAttrs::SINGLE_UNDERLINE;
    }
    if underline.is_empty() && !attrs.intersects(CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH) {
        return;
    }
    let (size, row_offset) = row.sized_text_at(col).map_or_else(
        || row.line_attr.text_layout(),
        |slice| (slice.size, slice.row_offset),
    );
    let (top, scale) = size.vertical_layout(row_offset);
    let text_top = y + top * h;
    let text_height = scale * h;
    let text_bottom = text_top + text_height;
    let clip_top = y.max(text_top);
    let clip_bottom = (y + h).min(text_bottom);
    if clip_top >= clip_bottom {
        return;
    }
    let line_height = h.min(text_height);
    let thickness = (line_height * 0.06).max(1.0).min(line_height);
    let mut emit_in_row = |(x, y, w, h): (f32, f32, f32, f32), color| {
        let top = y.max(clip_top);
        let bottom = (y + h).min(clip_bottom);
        if top < bottom {
            emit((x, top, w, bottom - top), color);
        }
    };
    if !underline.is_empty() {
        let underline_color = row.underline_color[col].unwrap_or(color);
        underline_spans(
            underline,
            x,
            text_bottom - thickness,
            w,
            thickness,
            line_height,
            |rect| emit_in_row(rect, underline_color),
        );
    }
    if attrs.contains(CellAttrs::OVERLINE) {
        emit_in_row((x, text_top, w, thickness), color);
    }
    if attrs.contains(CellAttrs::STRIKETHROUGH) {
        let center = text_top + text_height * 0.5;
        let line_y = if scale == f32::from(size.rows()) && size.rows().is_multiple_of(2) {
            // Integral double-height text starts the strike on the lower row.
            center
        } else {
            center - thickness * 0.5
        };
        emit_in_row((x, line_y, w, thickness), color);
    }
}

pub fn block_separator_span(
    snap: &TermSnapshot,
    y: f32,
    layout: &FrameLayout,
) -> (f32, f32, f32, f32) {
    let thickness = (layout.cell_h * 0.08).max(1.0);
    let inset = layout.cell_w * 0.5;
    let x = layout.gutter_px + inset;
    let width = (snap.viewport_cols as f32 * layout.cell_w - inset * 2.0).max(0.0);
    (x, y + (layout.cell_h - thickness) * 0.5, width, thickness)
}

fn underline_spans(
    style: CellAttrs,
    x: f32,
    uy: f32,
    cell_w: f32,
    thickness: f32,
    cell_h: f32,
    mut emit: impl FnMut((f32, f32, f32, f32)),
) {
    for style in style & CellAttrs::UNDERLINE_MASK {
        match style {
            CellAttrs::SINGLE_UNDERLINE => {
                emit((x, uy, cell_w, thickness));
            }
            CellAttrs::DOUBLE_UNDERLINE => {
                let gap = thickness;
                emit((x, uy - gap - thickness, cell_w, thickness));
                emit((x, uy, cell_w, thickness));
            }
            CellAttrs::CURLY_UNDERLINE => {
                // Approximate a sine wave with short line-segment quads. Four
                // segments per cell gives a recognisable wave without bloating
                // the vertex count.
                let segments = 4u32;
                let seg_w = cell_w / segments as f32;
                let amplitude = (cell_h * 0.08)
                    .max(1.5)
                    .min((cell_h - thickness).max(0.0) * 0.5);
                let center = uy - amplitude;
                for s in 0..segments {
                    let t0 = s as f32 / segments as f32;
                    let t1 = (s + 1) as f32 / segments as f32;
                    let y0 = center - amplitude * (t0 * std::f32::consts::TAU).sin();
                    let y1 = center - amplitude * (t1 * std::f32::consts::TAU).sin();
                    let sx = x + s as f32 * seg_w;
                    let (top, bot) = if y0 < y1 {
                        (y0, y1 + thickness)
                    } else {
                        (y1, y0 + thickness)
                    };
                    emit((sx, top, seg_w, bot - top));
                }
            }
            CellAttrs::DOTTED_UNDERLINE => {
                // Dots spaced at roughly twice the thickness apart.
                let dot_size = thickness.max(1.0);
                let gap = dot_size * 2.0;
                let mut dx = x;
                while dx + dot_size <= x + cell_w {
                    emit((dx, uy, dot_size, thickness));
                    dx += gap;
                }
            }
            CellAttrs::DASHED_UNDERLINE => {
                // Three dashes per cell.
                let dash_w = cell_w / 5.0;
                for segment in [0.0, 2.0, 4.0] {
                    emit((x + segment * dash_w, uy, dash_w, thickness));
                }
            }
            _ => {
                unreachable!("unexpected underline style bit set: {style:?}");
            }
        }
    }
}

#[test]
fn dashed_underline_keeps_all_three_dashes_at_a_nonzero_offset() {
    let mut spans = Vec::new();
    underline_spans(
        CellAttrs::DASHED_UNDERLINE,
        16.0,
        15.0,
        8.0,
        1.0,
        16.0,
        |span| spans.push(span),
    );
    assert_eq!(
        spans,
        [
            (16.0, 15.0, 1.6, 1.0),
            (19.2, 15.0, 1.6, 1.0),
            (22.4, 15.0, 1.6, 1.0)
        ]
    );
}

#[cfg(test)]
#[test]
fn curly_underline_does_not_damage_the_next_row() {
    for height in [4.0, 16.0, 17.5] {
        let thickness = (height * 0.06_f32).max(1.0);
        let top = 32.0;
        underline_spans(
            CellAttrs::CURLY_UNDERLINE,
            0.0,
            top + height - thickness,
            8.0,
            thickness,
            height,
            |(_, y, _, h)| {
                assert!(y >= top && y + h <= top + height);
            },
        );
    }
}

#[cfg(test)]
#[test]
fn double_height_line_decorations_use_the_correct_halves() {
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.process(b"\x1b#3\x1b[4;9;53mA\r\n\x1b#4A");
    let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = snapshots.read();
    let mut positions = Vec::new();
    for (index, row) in snap.rows.iter().take(2).enumerate() {
        cell_decoration_spans(
            snap,
            row,
            0,
            (0.0, index as f32 * 16.0, 16.0, 16.0),
            Srgb::new(255, 255, 255),
            |(_, y, _, _), _| positions.push(y),
        );
    }
    assert_eq!(positions, [0.0, 31.0, 16.0]);
}
