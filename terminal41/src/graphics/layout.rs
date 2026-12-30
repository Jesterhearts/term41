pub(crate) const MAX_PLACEMENT_CELLS: u32 = 4096;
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
    let (width, height) = fit_image_box(
        (width, height),
        (available.0.map(f64::from), available.1.map(f64::from)),
        !matches!(fit, ImageFit::Stretch),
    );
    // Kitty counts any partial pixel on an unbounded axis. iTerm uses whole
    // pixels for the nominal cell pitch and fractional pixels when refitting.
    let round_up = matches!(fit, ImageFit::Kitty);
    let fitted_width = layout_dimension(width, round_up && box_width.is_none())?;
    let fitted_height = layout_dimension(height, round_up && box_height.is_none())?;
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

fn layout_dimension(
    pixels: f64,
    round_up: bool,
) -> Option<u32> {
    let pixels = if round_up {
        pixels.ceil()
    } else {
        pixels.floor()
    }
    .max(1.0);
    (pixels <= f64::from(u32::MAX)).then_some(pixels as u32)
}

// Keep the limiting axis exact. Rounding the scale first can move a fitted
// edge just past a whole pixel or cell.
fn fit_image_box(
    (width, height): (u32, u32),
    (bound_width, bound_height): (Option<f64>, Option<f64>),
    preserve_aspect: bool,
) -> (f64, f64) {
    let (width, height) = (f64::from(width), f64::from(height));
    if !preserve_aspect {
        return (bound_width.unwrap_or(width), bound_height.unwrap_or(height));
    }
    match (bound_width, bound_height) {
        (Some(w), Some(h)) if w * height > h * width => (h * width / height, h),
        (Some(w), _) => (w, w * height / width),
        (None, Some(h)) => (h * width / height, h),
        (None, None) => (width, height),
    }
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
pub(crate) struct ItermPlacementGeometry {
    pub(crate) width: image41::iterm::Dimension,
    pub(crate) height: image41::iterm::Dimension,
    pub(crate) viewport_size: (u32, u32),
    pub(crate) available_width: image41::iterm::Dimension,
    pub(crate) preserve_aspect: bool,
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

    fn render_fit(
        self,
        (cell_width, cell_height): (u32, u32),
        trimmed_rows: u32,
        crop: Option<(u32, u32)>,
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
            trimmed_rows,
            crop,
        })
    }
}

/// iTerm geometry and clipping history for one placement.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ItermPlacementState {
    geometry: Option<ItermPlacementGeometry>,
    pub(crate) cell_height: u32,
    pub(crate) clipped_top_px: u32,
    pub(crate) clip_rows: Option<usize>,
    trimmed_rows: u32,
    crop: Option<(u32, u32)>,
}

pub(crate) enum ItermResize {
    Fixed,
    Hidden,
    Fitted(ImageLayout),
}

impl ItermPlacementState {
    pub(crate) fn new(
        geometry: ItermPlacementGeometry,
        cell_height: u32,
    ) -> Self {
        Self {
            geometry: geometry.uses_relative_dimensions().then_some(geometry),
            cell_height,
            clipped_top_px: 0,
            clip_rows: None,
            trimmed_rows: 0,
            crop: None,
        }
    }

    pub(crate) fn render_fit(
        self,
        cell_size: (u32, u32),
    ) -> Option<ItermCellFit> {
        self.geometry?
            .render_fit(cell_size, self.trimmed_rows, self.crop)
    }

    pub(crate) fn trim_top(
        &mut self,
        rows: u32,
        clipped: u32,
        clip_rows: Option<usize>,
        retained_height: u32,
    ) {
        self.clip_rows = clip_rows;
        self.clipped_top_px = self.clipped_top_px.saturating_add(clipped);
        self.trimmed_rows = self.trimmed_rows.saturating_add(rows);
        if clipped != 0 {
            self.crop = Some((
                self.clipped_top_px,
                retained_height.saturating_add(self.clipped_top_px),
            ));
        }
    }

    pub(crate) fn resize(
        &mut self,
        source_size: (u32, u32),
        cell_size: (u32, u32),
    ) -> ItermResize {
        self.cell_height = cell_size.1;
        let Some(geometry) = self.geometry else {
            return ItermResize::Fixed;
        };
        let Some(mut layout) = geometry.layout(source_size, cell_size) else {
            return ItermResize::Hidden;
        };
        self.clipped_top_px = self.crop.map_or(0, |(clipped, full)| {
            (u64::from(clipped) * u64::from(layout.height) / u64::from(full)) as u32
        });
        layout.height = layout.height.saturating_sub(self.clipped_top_px);
        layout.y = if self.crop.is_some() {
            0
        } else {
            layout
                .y
                .saturating_sub(self.trimmed_rows.saturating_mul(cell_size.1))
        };
        ItermResize::Fitted(layout)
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
            .or(self.fixed_height.map(|height| height as f32))
            .or_else(|| (!self.preserve_aspect).then_some(display_height as f32));
        let source = (source_width.max(1), source_height.max(1));
        let natural_width =
            fit_image_box(source, (None, box_h.map(f64::from)), self.preserve_aspect).0 as f32;
        let box_w = self
            .width
            .map_or(natural_width, |width| width as f32 * width_scale)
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
        let (width, height) = fit_image_box(
            source,
            (Some(f64::from(box_w)), Some(f64::from(height_limit))),
            self.preserve_aspect,
        );
        // Center and clip at the precision used by the renderer's grid edges.
        let (width, height) = (width as f32, height as f32);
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

#[cfg(test)]
mod tests {
    use image41::iterm::Dimension;

    use super::*;

    #[test]
    fn iterm_layout_and_refit_use_the_same_limiting_axis() {
        let geometry = ItermPlacementGeometry {
            width: Dimension::Cells(2),
            height: Dimension::Cells(2),
            viewport_size: (10, 6),
            available_width: Dimension::Cells(10),
            preserve_aspect: true,
        };
        let nominal = geometry.layout((3, 2), (7, 8)).unwrap();
        assert_eq!((nominal.width, nominal.height), (14, 9));
        let state = ItermPlacementState::new(geometry, 8);
        let fit = state.render_fit((7, 8)).unwrap();
        let (_, _, width, height, crop) = fit
            .resized_rect((3, 2), (nominal.y, nominal.height), (9.0, 8.0))
            .unwrap();
        let resized = geometry.layout((3, 2), (9, 8)).unwrap();
        assert_eq!((width, height, crop), (18.0, 12.0, 0.0));
        assert_eq!((resized.width, resized.height), (18, 12));
    }
}
