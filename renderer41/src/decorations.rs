use font41::attrs::CellAttrs;
use palette::Srgb;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use crate::layout::FrameLayout;
use crate::paint::underline_style_for_render;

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
    let slice = row.sized_text_at(col);
    let thickness = (h * 0.06).max(1.0);
    if !underline.is_empty() && slice.is_none_or(|slice| slice.row_offset + 1 == slice.size.rows())
    {
        let underline_color = row.underline_color[col].unwrap_or(color);
        underline_spans(underline, x, y + h - thickness, w, thickness, h, |rect| {
            emit(rect, underline_color);
        });
    }
    if attrs.contains(CellAttrs::OVERLINE) && slice.is_none_or(|slice| slice.row_offset == 0) {
        emit((x, y, w, thickness), color);
    }
    if attrs.contains(CellAttrs::STRIKETHROUGH)
        && slice.is_none_or(|slice| slice.row_offset == slice.size.rows() / 2)
    {
        let line_y = if slice.is_some_and(|slice| slice.size.rows() % 2 == 0) {
            y
        } else {
            y + (h - thickness) * 0.5
        };
        emit((x, line_y, w, thickness), color);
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
                let gap = dash_w;
                let mut dx = x;
                while dx + dash_w <= x + cell_w {
                    emit((dx, uy, dash_w, thickness));
                    dx += dash_w + gap;
                }
            }
            _ => {
                unreachable!("unexpected underline style bit set: {style:?}");
            }
        }
    }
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
