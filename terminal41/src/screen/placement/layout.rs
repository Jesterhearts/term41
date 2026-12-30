use std::sync::Arc;
use std::time::Duration;

use image41::DecodedImage;

use super::PlacedImage;
use crate::graphics::layout::ImageLayout;
use crate::graphics::layout::ItermCellFit;
use crate::graphics::layout::kitty_image_layout;

#[derive(Debug, Clone, Copy)]
pub(crate) struct KittyPlacementGeometry {
    pub(crate) source_size: (u32, u32),
    pub(crate) cell_span: (u32, u32),
    pub(crate) offsets: (u32, u32),
    pub(crate) cell_size: (u32, u32),
    pub(crate) clipped_rows: u32,
    pub(crate) clipped_pixels: u32,
    pub(crate) crop: f64,
}

impl KittyPlacementGeometry {
    pub(crate) fn pixel_rect(
        self,
        cell_width: u32,
        row_pitch: f32,
    ) -> Option<(f32, f32, f32, f32)> {
        self.render_fit()?
            .kitty_rect(self.source_size, (cell_width as f32, row_pitch))
    }

    pub(crate) fn layout(
        self,
        cell_size: (u32, u32),
    ) -> Option<ImageLayout> {
        let (x, mut y) = self.offsets;
        if self.cell_span == (0, 0) && self.clipped_rows != 0 {
            // The offset belonged to the first row, which has been removed.
            y = 0;
        }
        kitty_image_layout(self.source_size, self.cell_span, cell_size, (x, y))
    }

    pub(crate) fn render_fit(self) -> Option<ImageCellFit> {
        let (columns, rows) = self.cell_span;
        let (x_offset, y_offset) = self.offsets;
        (columns != 0 || rows != 0).then_some(ImageCellFit::Kitty {
            columns,
            rows,
            x_offset,
            y_offset,
            trimmed_rows: self.clipped_rows,
            crop: self.crop,
            column_scale: 1,
        })
    }

    pub(super) fn trimmed_layout(self) -> (f32, f32, f32, f32) {
        let (width, height) = self.cell_size;
        self.pixel_rect(width, height as f32)
            .expect("trimmed Kitty geometry has a cell fit")
    }
}

/// A snapshot of an image visible in the current viewport.
#[derive(Clone)]
pub struct VisibleImage {
    /// Decoded image pixels and frames.
    pub image: DecodedImage,
    /// Original filename supplied by an iTerm2 inline image sender.
    pub name: Option<Arc<str>>,
    /// Source crop, when this snapshot still references the full frame.
    pub source_rect: Option<[u32; 4]>,
    /// Renderer cache identity, including the shared image's frame revision.
    pub id: u64,
    /// Stable placement identity used to order overlapping images.
    pub placement_order: u64,
    /// Kitty protocol image id, when available.
    pub kitty_image_id: Option<u32>,
    /// Shared pixel identity for Kitty placements of the same source frame.
    pub kitty_pixel_revision: Option<u64>,
    /// Row of the image's top edge relative to the top of the viewport.
    /// Negative when the image's top is scrolled above the viewport; the
    /// renderer clips the image to the terminal content rectangle so only the
    /// visible terminal portion is drawn.
    pub screen_row: i32,
    /// Column position.
    pub screen_col: i32,
    /// Only draw the portion of this image inside this physical Unicode
    /// placeholder cell, given as (screen row, screen column).
    pub clip_cell: Option<(u32, u32)>,
    pub clip_bottom_row: Option<u32>,
    /// Cell bounds and offsets to fit again at the renderer's actual row pitch.
    pub cell_fit: Option<ImageCellFit>,
    /// Pixel offset from the placement cell.
    pub cell_x_offset: u32,
    /// Pixel offset from the placement cell.
    pub cell_y_offset: u32,
    /// Pixels above the retained top edge. Render the full source at its
    /// original scale and clip at this edge to keep fractional source rows.
    pub clipped_top_px: u32,
    /// Final rendered pixel width (see [`PlacedImage::display_width`]).
    pub display_width: u32,
    /// Final rendered pixel height (see [`PlacedImage::display_height`]).
    pub display_height: u32,
    /// Index into `image.frames` to render. Kitty snapshots contain only the
    /// selected frame, at index zero. Inline animations use
    /// [`DecodedImage::frame_at`].
    pub frame_index: usize,
    /// Time until the next animation change, or none when no redraw is needed.
    pub next_frame_in: Option<Duration>,
    /// Vertical stacking order.
    pub z_index: i32,
}

#[derive(Debug, Clone, Copy)]
pub enum ImageCellFit {
    Kitty {
        columns: u32,
        rows: u32,
        x_offset: u32,
        y_offset: u32,
        trimmed_rows: u32,
        crop: f64,
        /// Horizontal display scale of a Unicode placeholder's text row.
        column_scale: u32,
    },
    Iterm(ItermCellFit),
}

impl ImageCellFit {
    pub fn kitty_rect(
        self,
        (source_width, source_height): (u32, u32),
        (cell_width, row_pitch): (f32, f32),
    ) -> Option<(f32, f32, f32, f32)> {
        let Self::Kitty {
            columns,
            rows,
            x_offset,
            y_offset,
            trimmed_rows,
            crop,
            column_scale,
        } = self
        else {
            return None;
        };
        let (source_width, source_height) = (
            f64::from(source_width.max(1)),
            f64::from(source_height.max(1)),
        );
        let (cell_width, row_pitch) = (f64::from(cell_width), f64::from(row_pitch));
        let (x_offset, y_offset) = (f64::from(x_offset), f64::from(y_offset));
        let box_width =
            (columns != 0).then_some((f64::from(columns) * cell_width - x_offset).max(0.0));
        let box_height = (rows != 0).then_some((f64::from(rows) * row_pitch - y_offset).max(0.0));
        // Keep the limiting axis exact and multiply before dividing on the
        // other axis. A rounded scale can push an exact edge into the next
        // cell.
        let (mut width, mut height) = match (box_width, box_height) {
            (Some(w), Some(h)) if w * source_height > h * source_width => {
                (h * source_width / source_height, h)
            }
            (Some(w), _) => (w, w * source_height / source_width),
            (None, Some(h)) => (h * source_width / source_height, h),
            (None, None) => (source_width, source_height),
        };
        let mut y = y_offset + (box_height.unwrap_or(height) - height) * 0.5;
        if trimmed_rows != 0 {
            let trimmed_px = f64::from(trimmed_rows) * row_pitch;
            let remaining = if rows == 0 {
                f64::INFINITY
            } else {
                f64::from(rows.saturating_sub(trimmed_rows)) * row_pitch
            };
            if crop >= 1.0 || remaining <= 0.0 || height <= 0.0 {
                return Some((0.0, 0.0, 0.0, 0.0));
            }
            let fitted_height = height.min(remaining / (1.0 - crop));
            width *= fitted_height / height;
            height = fitted_height;
            y = if crop > 0.0 {
                -(crop * height)
            } else {
                (y - trimmed_px).clamp(0.0, (remaining - height).max(0.0))
            };
        }
        let column_scale = f64::from(column_scale);
        Some((
            ((x_offset + (box_width.unwrap_or(width) - width) * 0.5) * column_scale) as f32,
            y as f32,
            (width * column_scale) as f32,
            height as f32,
        ))
    }
}

impl VisibleImage {
    pub fn source_bounds(&self) -> [u32; 4] {
        image41::kitty::source_rect(&self.image, self.source_rect.unwrap_or_default())
    }
}

impl PlacedImage {
    pub(crate) fn layout_extent(
        &self,
        col: i64,
        cols: u32,
        cell_size: (u32, u32),
    ) -> Option<i64> {
        let (cell_width, cell_height) = cell_size;
        let left = i128::from(col) * i128::from(cell_width);
        let right = i128::from(cols) * i128::from(cell_width);
        let (x, y, width, height) = self.pixel_rect(cell_width, cell_height as f32);
        let left = left as f64 + f64::from(x);
        if left >= right as f64 || left + f64::from(width) <= 0.0 {
            return None;
        }
        if self
            .kind
            .kitty_geometry()
            .is_some_and(|geometry| geometry.render_fit().is_some())
        {
            let bottom = f64::from(y + height);
            return (width > 0.0 && height > 0.0 && bottom > 0.0)
                .then(|| (bottom / f64::from(cell_height)).ceil() as i64);
        }
        Some(self.rows_from_anchor(cell_height) as i64)
    }
}
