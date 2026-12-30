use std::ops::Range;

use image41::kitty::KittyPlacementIndex;
use image41::kitty::SpatialSelector;

use super::CellDimensions;
use super::SpatialPlacementDelete;
use crate::PlacedImage;
use crate::Screen;
use crate::Viewport;
use crate::screen;
use crate::screen::placement::KittyPlacementGeometry;
use crate::screen::placement::RelativePlacement;
use crate::screen::placement::positioned_kitty_anchor;
use crate::screen::placement::screen_images;

pub(super) struct SpatialDelete {
    rows: Option<Range<i64>>,
    columns: Option<Range<i64>>,
    layer: Option<i32>,
}

impl SpatialDelete {
    /// Resolve a selector within the viewport, if possible.
    pub(super) fn from_selector(
        selector: SpatialSelector,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let (rows, columns, layer) = match selector {
            SpatialSelector::Visible => return Some(Self::visible(screen, viewport)),
            SpatialSelector::Cursor => {
                let row = screen::active_row_index(screen, viewport);
                let col = screen::visible_cursor_column(screen, viewport);
                (Some(row), Some(cell_screen_columns(screen, row, col)), None)
            }
            SpatialSelector::Cell { column, row, layer } => {
                let row = active_row_for_selector(screen, viewport, row)?;
                let column = selector_offset(column, viewport.cols)?;
                let columns = cell_screen_columns(screen, row, column);
                (Some(row), Some(columns), layer)
            }
            SpatialSelector::Row(row) => (
                Some(active_row_for_selector(screen, viewport, row)?),
                None,
                None,
            ),
            SpatialSelector::Column(column) => {
                let col = i64::from(selector_offset(column, viewport.cols)?);
                (None, Some(col..col + 1), None)
            }
        };
        let rows = if let Some(row) = rows {
            let row = i64::try_from(row).ok()?;
            Some(row..row.checked_add(1)?)
        } else {
            None
        };
        Some(Self {
            rows,
            columns,
            layer,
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

    pub(super) fn intersects_placement(
        &self,
        image: &PlacedImage,
    ) -> bool {
        self.intersects(image.pixel_rect(self.cell_size.width, self.cell_size.height as f32))
    }

    pub(super) fn intersects_geometry(
        &self,
        geometry: KittyPlacementGeometry,
    ) -> bool {
        let Some(layout) = geometry.layout((self.cell_size.width, self.cell_size.height)) else {
            return false;
        };
        self.intersects(
            geometry
                .pixel_rect(self.cell_size.width, self.cell_size.height as f32)
                .unwrap_or((
                    layout.x as f32,
                    layout.y as f32,
                    layout.width as f32,
                    layout.height as f32,
                )),
        )
    }
}

/// Resolve an anchor into a hit test using the screen state at deletion time.
pub(super) fn resolve_spatial_hit(
    delete: &SpatialPlacementDelete,
    screen: &Screen,
    index: &KittyPlacementIndex,
    relative: Option<RelativePlacement>,
    grid_anchor: (i64, i64),
    z_index: i32,
) -> Option<SpatialDeleteHit> {
    let rendered_base = delete.rendered_base;
    let (row, col) = positioned_kitty_anchor(
        relative,
        grid_anchor,
        &screen.images,
        index,
        || Some(&delete.virtual_anchors),
        rendered_base,
    )?;
    // All rows of the image use the anchor row's horizontal scale.
    let col = screen_images::active_image_screen_column(screen, rendered_base, row, col);
    delete
        .spatial
        .at_anchor((row, col), z_index, delete.cell_size)
}

fn active_row_for_selector(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> Option<usize> {
    let view = screen::screen_viewport(screen, viewport);
    let offset = usize::try_from(selector_offset(row, view.rows)?).ok()?;
    view.top_index(screen.grid.rows.len()).checked_add(offset)
}

fn selector_offset(
    position: u32,
    extent: u32,
) -> Option<u32> {
    let offset = position.saturating_sub(1);
    (offset < extent).then_some(offset)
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
