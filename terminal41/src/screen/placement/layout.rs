use std::sync::Arc;
use std::time::Duration;

use image41::DecodedImage;

use super::PlacedImage;

pub(super) const MAX_PLACEMENT_CELLS: u32 = 4096;
const MAX_PLACEMENT_PIXELS: u32 = 32_768;

#[derive(Clone, Copy)]
pub(crate) struct ImageLayout {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Clone, Copy)]
enum ImageFit {
    Stretch,
    PreserveAspect,
    Kitty,
}

pub(crate) fn image_layout(
    source: (u32, u32),
    bounds: (Option<u32>, Option<u32>),
    preserve_aspect: bool,
    cell_size: (u32, u32),
    offsets: (u32, u32),
) -> Option<ImageLayout> {
    let fit = if preserve_aspect {
        ImageFit::PreserveAspect
    } else {
        ImageFit::Stretch
    };
    fit_image_layout(source, bounds, cell_size, offsets, fit)
}

fn fit_image_layout(
    (width, height): (u32, u32),
    bounds: (Option<u32>, Option<u32>),
    (cell_width, cell_height): (u32, u32),
    (x, y): (u32, u32),
    fit: ImageFit,
) -> Option<ImageLayout> {
    if width == 0 || height == 0 || x >= cell_width || y >= cell_height {
        return None;
    }

    let (box_width, box_height) = bounds;
    let available = (
        box_width.map(|w| w.saturating_sub(x)),
        box_height.map(|h| h.saturating_sub(y)),
    );
    if available.0 == Some(0) || available.1 == Some(0) {
        return None;
    }
    let (mut fitted_width, mut fitted_height) =
        (available.0.unwrap_or(width), available.1.unwrap_or(height));
    if !matches!(fit, ImageFit::Stretch) {
        // Kitty's renderer keeps fractional dimensions. Include any partial
        // pixel on an unbounded axis when counting cells occupied by the image.
        let cover_unbounded_axis = matches!(fit, ImageFit::Kitty);
        let match_width = match available {
            (Some(w), Some(h)) => {
                Some(u64::from(w) * u64::from(height) <= u64::from(h) * u64::from(width))
            }
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        match match_width {
            Some(true) => {
                fitted_height = scaled_dimension(
                    height,
                    fitted_width,
                    width,
                    cover_unbounded_axis && box_height.is_none(),
                )?;
            }
            Some(false) => {
                fitted_width = scaled_dimension(
                    width,
                    fitted_height,
                    height,
                    cover_unbounded_axis && box_width.is_none(),
                )?;
            }
            None => {}
        }
    }
    let area_width = box_width.unwrap_or(fitted_width);
    let area_height = box_height.unwrap_or(fitted_height);
    let cols = box_width
        .unwrap_or(area_width.checked_add(x)?)
        .div_ceil(cell_width);
    let rows = box_height
        .unwrap_or(area_height.checked_add(y)?)
        .div_ceil(cell_height);
    if area_width == 0
        || area_height == 0
        || area_width > MAX_PLACEMENT_PIXELS
        || area_height > MAX_PLACEMENT_PIXELS
        || cols > MAX_PLACEMENT_CELLS
        || rows > MAX_PLACEMENT_CELLS
    {
        return None;
    }
    Some(ImageLayout {
        width: fitted_width,
        height: fitted_height,
        x: x.checked_add((available.0.unwrap_or(fitted_width) - fitted_width) / 2)?,
        y: y.checked_add((available.1.unwrap_or(fitted_height) - fitted_height) / 2)?,
        cols,
        rows,
    })
}

fn scaled_dimension(
    source: u32,
    target: u32,
    other_source: u32,
    round_up: bool,
) -> Option<u32> {
    let numerator = u64::from(source) * u64::from(target);
    let denominator = u64::from(other_source);
    let pixels = if round_up {
        numerator.div_ceil(denominator)
    } else {
        numerator / denominator
    };
    u32::try_from(pixels.max(1)).ok()
}

pub(crate) fn kitty_image_layout(
    source: (u32, u32),
    (columns, rows): (u32, u32),
    (cell_width, cell_height): (u32, u32),
    offsets: (u32, u32),
) -> Option<ImageLayout> {
    let width = columns.checked_mul(cell_width)?;
    let height = rows.checked_mul(cell_height)?;
    fit_image_layout(
        source,
        (
            (columns != 0).then_some(width),
            (rows != 0).then_some(height),
        ),
        (cell_width, cell_height),
        offsets,
        ImageFit::Kitty,
    )
}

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

#[derive(Debug, Clone, Copy)]
pub(crate) struct ItermPlacementGeometry {
    pub(crate) width: image41::iterm::Dimension,
    pub(crate) height: image41::iterm::Dimension,
    pub(crate) viewport_size: (u32, u32),
    pub(crate) available_width: image41::iterm::Dimension,
    pub(crate) preserve_aspect: bool,
    pub(crate) trimmed_rows: u32,
    pub(crate) crop: Option<(u32, u32)>,
}

impl ItermPlacementGeometry {
    pub(crate) fn uses_relative_dimensions(self) -> bool {
        use image41::iterm::Dimension;

        [self.width, self.height]
            .into_iter()
            .any(|dimension| matches!(dimension, Dimension::Cells(_) | Dimension::Percent(_)))
    }

    pub(crate) fn layout(
        self,
        source_size: (u32, u32),
        (cell_width, cell_height): (u32, u32),
    ) -> Option<ImageLayout> {
        let width = Self::bound(self.width, cell_width, self.viewport_size.0)?;
        let height = Self::bound(self.height, cell_height, self.viewport_size.1)?;
        let available = self.available_width.to_pixels(cell_width, 0)?;
        let fit = |width| {
            image_layout(
                source_size,
                (width, height),
                self.preserve_aspect,
                (cell_width, cell_height),
                (0, 0),
            )
        };
        if let Some(width) = width {
            return fit(Some(width.min(available)));
        }
        // An automatic width can exceed the placement limits before fitting.
        fit(None)
            .filter(|layout| layout.width <= available)
            .or_else(|| fit(Some(available)))
    }

    fn bound(
        dimension: image41::iterm::Dimension,
        cell: u32,
        cells: u32,
    ) -> Option<Option<u32>> {
        use image41::iterm::Dimension;

        Some(match dimension {
            Dimension::Auto => None,
            Dimension::Percent(_) => Some(dimension.to_pixels(cell, cells.checked_mul(cell)?)?),
            _ => Some(dimension.to_pixels(cell, 0)?),
        })
    }

    pub(crate) fn render_fit(
        self,
        (cell_width, cell_height): (u32, u32),
    ) -> Option<ItermCellFit> {
        use image41::iterm::Dimension;

        let relative_width = matches!(self.width, Dimension::Cells(_) | Dimension::Percent(_));
        let rows = match self.height {
            Dimension::Cells(rows) => Some(rows),
            _ if relative_width => None,
            _ => return None,
        };
        Some(ItermCellFit {
            relative_width,
            nominal_cell_width: cell_width,
            fixed_height: if rows.is_none() {
                Self::bound(self.height, cell_height, self.viewport_size.1)?
            } else {
                None
            },
            width: Self::bound(self.width, cell_width, self.viewport_size.0)?,
            available_width: self.available_width.to_pixels(cell_width, 0)?,
            rows,
            nominal_cell_height: cell_height,
            preserve_aspect: self.preserve_aspect,
            trimmed_rows: self.trimmed_rows,
            crop: self.crop,
        })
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

#[derive(Debug, Clone, Copy)]
pub struct ItermCellFit {
    pub relative_width: bool,
    pub nominal_cell_width: u32,
    pub fixed_height: Option<u32>,
    pub width: Option<u32>,
    pub available_width: u32,
    pub rows: Option<u32>,
    pub nominal_cell_height: u32,
    pub preserve_aspect: bool,
    pub trimmed_rows: u32,
    pub crop: Option<(u32, u32)>,
}

impl ItermCellFit {
    /// Returns the fitted pixel rectangle and top crop when the displayed
    /// cell pitches change the iTerm layout.
    pub fn resized_rect(
        self,
        (source_width, source_height): (u32, u32),
        (y_offset, display_height): (u32, u32),
        (column_pitch, row_pitch): (f32, f32),
    ) -> Option<(f32, f32, f32, f32, f32)> {
        let nominal_pitch = self.nominal_cell_height as f32;
        let width_scale = if self.relative_width {
            column_pitch / self.nominal_cell_width.max(1) as f32
        } else {
            1.0
        };
        let refit_rows = self.fixed_height.is_none()
            && (self.rows.is_some() || self.preserve_aspect)
            && (row_pitch < nominal_pitch || (self.rows.is_some() && row_pitch > nominal_pitch));
        if width_scale == 1.0 && !refit_rows {
            return None;
        }

        let box_h = self
            .rows
            .map(|rows| rows as f32 * row_pitch)
            .or(self.fixed_height.map(|h| h as f32))
            .or_else(|| (!self.preserve_aspect).then_some(display_height as f32));
        let source_width = source_width.max(1) as f32;
        let aspect = source_width / source_height.max(1) as f32;
        let natural_w = box_h
            .filter(|_| self.preserve_aspect)
            .map_or(source_width, |height| height * aspect);
        let box_w = self
            .width
            .map_or(natural_w, |width| width as f32 * width_scale)
            .min(self.available_width as f32 * width_scale);
        let crop_fraction = self
            .crop
            .map_or(0.0, |(clipped, full)| clipped as f32 / full as f32);
        let occupied_rows = (u64::from(y_offset) + u64::from(display_height))
            .div_ceil(u64::from(self.nominal_cell_height));
        let retained_h = occupied_rows as f32 * row_pitch;
        let height_limit = box_h
            .unwrap_or(f32::INFINITY)
            .min(retained_h / (1.0 - crop_fraction));
        let (width, height) = if self.preserve_aspect {
            (
                box_w.min(height_limit * aspect),
                height_limit.min(box_w / aspect),
            )
        } else {
            (box_w, height_limit)
        };
        let x = if self.width.is_some() {
            (box_w - width) * 0.5
        } else {
            0.0
        };
        let y = if self.crop.is_some() {
            0.0
        } else {
            ((box_h.unwrap_or(height) - height) * 0.5 - self.trimmed_rows as f32 * row_pitch)
                .clamp(0.0, (retained_h - height).max(0.0))
        };
        Some((x, y, width, height, height * crop_fraction))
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
