use std::ops::Range;

use super::CellDimensions;
use crate::Screen;
use crate::Viewport;
use crate::screen;

pub(super) struct SpatialDelete {
    rows: Option<Range<i64>>,
    columns: Option<Range<i64>>,
    layer: Option<i32>,
}

impl SpatialDelete {
    pub(super) fn from_command(
        selector: u8,
        (x, y): (u32, u32),
        z_index: i32,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let selector = selector.to_ascii_lowercase();
        let (rows, columns) = match selector {
            0 | b'a' => return Some(Self::visible(screen, viewport)),
            b'c' => {
                let row = screen::active_row_index(screen, viewport);
                let col = crate::parser::visible_cursor_column(screen, viewport);
                (Some(row), Some(cell_screen_columns(screen, row, col)))
            }
            b'p' | b'q' | b'y' => {
                let view = screen::screen_viewport(screen, viewport);
                let row = view.top_index(screen.grid.rows.len()) + y.saturating_sub(1) as usize;
                let col = x.saturating_sub(1);
                let columns = (selector != b'y').then(|| cell_screen_columns(screen, row, col));
                (Some(row), columns)
            }
            b'x' => {
                let col = i64::from(x.saturating_sub(1));
                (None, Some(col..col + 1))
            }
            _ => return None,
        };
        Some(Self {
            rows: rows.map(|row| row as i64..row as i64 + 1),
            columns,
            layer: (selector == b'q').then_some(z_index),
        })
    }

    pub(super) fn visible(
        screen: &Screen,
        viewport: &Viewport,
    ) -> Self {
        let view = screen::screen_viewport(screen, viewport);
        let top = view.top_index(screen.grid.rows.len()) as i64;
        Self {
            rows: Some(top..top + i64::from(view.rows)),
            columns: Some(0..i64::from(view.cols)),
            layer: None,
        }
    }

    pub(super) fn at_anchor(
        &self,
        (row, col): (i64, i64),
        z_index: i32,
        cell_size: CellDimensions,
    ) -> Option<SpatialDeleteHit> {
        if self.layer.is_some_and(|layer| layer != z_index) {
            return None;
        }
        let relative_pixels = |range: &Range<i64>, anchor: i64, pitch: u32| {
            let edge = |cell| (i128::from(cell) - i128::from(anchor)) * i128::from(pitch);
            edge(range.start)..edge(range.end)
        };
        let rows = self
            .rows
            .as_ref()
            .map(|rows| relative_pixels(rows, row, cell_size.height));
        let columns = self
            .columns
            .as_ref()
            .map(|cols| relative_pixels(cols, col, cell_size.width));
        Some(SpatialDeleteHit {
            rows,
            columns,
            cell_size,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SpatialDeleteHit {
    rows: Option<Range<i128>>,
    columns: Option<Range<i128>>,
    pub(super) cell_size: CellDimensions,
}

impl SpatialDeleteHit {
    pub(super) fn can_hit_untrimmed(&self) -> bool {
        self.rows.as_ref().is_none_or(|rows| rows.end > 0)
            && self.columns.as_ref().is_none_or(|cols| cols.end > 0)
    }

    pub(super) fn intersects(
        &self,
        (left, top, width, height): (f32, f32, f32, f32),
    ) -> bool {
        let overlaps = |range: &Range<i128>, start: f32, end: f32| {
            f64::from(start).max(range.start as f64) < f64::from(end).min(range.end as f64)
        };
        // Crop any part of a trimmed image above its anchor.
        self.rows
            .as_ref()
            .is_none_or(|rows| overlaps(rows, top.max(0.0), top + height))
            && self
                .columns
                .as_ref()
                .is_none_or(|cols| overlaps(cols, left, left + width))
    }
}

fn cell_screen_columns(
    screen: &Screen,
    row: usize,
    col: u32,
) -> Range<i64> {
    let col = i64::from(col);
    let scale = screen.grid.rows.get(row).map_or(1, |row| {
        i64::from(row.line_attr.text_layout().0.columns_per_cell())
    });
    col * scale..(col + 1) * scale
}
