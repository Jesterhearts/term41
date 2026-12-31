//! Cell pitch, grid sizing, and pointer-to-cell mapping for a single terminal
//! view.

use font41::FontSystem;
use terminal41::TermSnapshot;
use terminal41::Terminal;
use terminal41::view;

use crate::ViewRect;

/// Keep the number of whole font cells and share leftover pixels between them.
pub fn fitted_cell_pitch(
    available: u32,
    nominal: u32,
) -> f32 {
    let count = available / nominal.max(1);
    if count == 0 {
        nominal.max(1) as f32
    } else {
        available as f32 / count as f32
    }
}

/// Compute vertical row pitch inside a view's available pixel height.
pub fn terminal_cell_pitch(
    available: u32,
    nominal: u32,
    total_rows: u32,
    find_open: bool,
) -> f32 {
    if find_open {
        available.max(1) as f32 / total_rows.saturating_add(1) as f32
    } else {
        fitted_cell_pitch(available, nominal)
    }
}

/// Compute the prompt-status gutter width in pixels for a given cell width.
pub fn compute_gutter_width(cell_width: u32) -> u32 {
    (cell_width / 3).max(12)
}

/// Share the primary screen's gutter across alternate screen columns so
/// switching screens does not resize the PTY or reflow the primary screen.
pub fn terminal_columns(
    cell_width: u32,
    gutter: u32,
    cols: u32,
    on_alt_screen: bool,
) -> (u32, f32) {
    let width = cell_width.max(1) as f32;
    if on_alt_screen {
        (0, width + gutter as f32 / cols.max(1) as f32)
    } else {
        (gutter, width)
    }
}

/// Fit whole cells inside a view's pixel dimensions after reserving its gutter.
/// Even a zero-sized view yields a minimum grid of one column and one row.
pub fn view_grid_dimensions(
    fonts: &FontSystem,
    gutter_enabled: bool,
    (width, height): (u32, u32),
) -> (u32, u32) {
    let gutter = if gutter_enabled {
        compute_gutter_width(fonts.cell_width())
    } else {
        0
    };
    fonts.grid_dimensions(width.saturating_sub(gutter), height)
}

/// Font and gutter metrics shared by all views in a host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewMetrics {
    pub cell_width: u32,
    pub cell_height: u32,
    pub gutter_width: u32,
}

impl ViewMetrics {
    pub fn row_pitch(
        self,
        view_height: u32,
        rows: u32,
        search_active: bool,
    ) -> f32 {
        terminal_cell_pitch(view_height, self.cell_height, rows, search_active)
    }

    pub fn grid_pixels(
        self,
        (cols, rows): (u32, u32),
    ) -> (u32, u32) {
        (
            cols.saturating_mul(self.cell_width)
                .saturating_add(self.gutter_width),
            rows.saturating_mul(self.cell_height),
        )
    }

    pub fn fits_grid(
        self,
        (width, height): (u32, u32),
        (cols, rows): (u32, u32),
    ) -> bool {
        let content_width = width.saturating_sub(self.gutter_width);
        (
            content_width.checked_div(self.cell_width),
            height.checked_div(self.cell_height),
        ) == (Some(cols), Some(rows))
    }
}

/// Cell and pixel coordinates reported to terminal mouse protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewMousePosition {
    pub col: u32,
    pub row: u32,
    pub pixel_x: u32,
    pub pixel_y: u32,
}

/// Geometry of a single terminal view positioned at `rect` inside a host
/// surface.
#[derive(Debug, Clone, Copy)]
pub struct ViewViewport {
    metrics: ViewMetrics,
    rect: ViewRect,
    left_offset: u32,
    pitch_x: f32,
    pitch_y: f32,
    cols: u32,
    rows: u32,
}

impl ViewViewport {
    pub fn live(
        metrics: ViewMetrics,
        rect: ViewRect,
        terminal: &Terminal,
    ) -> Self {
        let viewport = terminal.viewport();
        Self::new(
            metrics,
            rect,
            (viewport.cols, viewport.rows),
            terminal.on_alt_screen(),
            metrics.row_pitch(
                rect.height,
                view::total_rows(terminal.active(), viewport),
                terminal.search().is_active(),
            ),
        )
    }

    pub fn presented(
        metrics: ViewMetrics,
        rect: ViewRect,
        snapshot: &TermSnapshot,
    ) -> Self {
        Self::new(
            metrics,
            rect,
            (snapshot.viewport_cols, snapshot.viewport_rows),
            snapshot.on_alt_screen,
            metrics.row_pitch(rect.height, snapshot.total_rows, snapshot.search_active),
        )
    }

    pub fn from_mirror(
        metrics: ViewMetrics,
        rect: ViewRect,
        mirror: &terminal41::InputMirror,
    ) -> Self {
        Self::new(
            metrics,
            rect,
            (mirror.viewport_cols, mirror.viewport_rows),
            mirror.on_alt_screen,
            metrics.row_pitch(rect.height, mirror.total_rows, mirror.search_active),
        )
    }

    pub fn new(
        metrics: ViewMetrics,
        rect: ViewRect,
        (cols, rows): (u32, u32),
        alt_screen: bool,
        pitch_y: f32,
    ) -> Self {
        let (left_offset, pitch_x) =
            terminal_columns(metrics.cell_width, metrics.gutter_width, cols, alt_screen);
        Self {
            metrics,
            rect,
            left_offset,
            pitch_x,
            pitch_y,
            cols,
            rows,
        }
    }

    pub const fn rect(self) -> ViewRect {
        self.rect
    }

    pub const fn pitch_x(self) -> f32 {
        self.pitch_x
    }

    pub const fn pitch_y(self) -> f32 {
        self.pitch_y
    }

    pub const fn cols(self) -> u32 {
        self.cols
    }

    pub const fn rows(self) -> u32 {
        self.rows
    }

    pub const fn content_left(self) -> u32 {
        self.rect.x.saturating_add(self.left_offset)
    }

    pub fn contains(
        self,
        (x, y): (f64, f64),
    ) -> bool {
        let right = self
            .rect
            .x
            .saturating_add(self.metrics.gutter_width)
            .saturating_add(self.metrics.cell_width.saturating_mul(self.cols))
            .min(self.rect.right());
        let left = self.content_left();
        (f64::from(left)..f64::from(right)).contains(&x)
            && (f64::from(self.rect.y)..self.bottom().min(f64::from(self.rect.bottom())))
                .contains(&y)
    }

    pub fn bottom(self) -> f64 {
        f64::from(self.rect.y) + f64::from(self.pitch_y) * f64::from(self.rows)
    }

    pub fn status_contains(
        self,
        row: Option<u32>,
        y: f64,
    ) -> bool {
        row.is_some_and(|row| {
            let top = f64::from(self.rect.y as f32 + self.pitch_y * row as f32);
            (top..top + f64::from(self.pitch_y)).contains(&y)
        })
    }

    pub fn mouse_position(
        self,
        (x, y): (f64, f64),
    ) -> ViewMousePosition {
        self.mouse_position_with_offset((x, y), 0)
    }

    pub fn mouse_position_with_offset(
        self,
        (x, y): (f64, f64),
        row_offset: u32,
    ) -> ViewMousePosition {
        let cell_w = self.metrics.cell_width.max(1);
        let cell_h = self.metrics.cell_height.max(1);
        let cols = self.cols.max(1);
        let rows = self.rows.max(1);
        let left = self.content_left();
        let px_x = (x.max(0.0) as u32).saturating_sub(left);
        let px_y = (y.max(0.0) as u32).saturating_sub(self.rect.y);
        let pixel_x = font_grid_pixel(px_x, self.pitch_x, cell_w)
            .min(cols.saturating_mul(cell_w).saturating_sub(1));
        let pixel_y = font_grid_pixel(px_y, self.pitch_y, cell_h)
            .saturating_add(row_offset.saturating_mul(cell_h))
            .min(rows.saturating_mul(cell_h).saturating_sub(1));
        ViewMousePosition {
            col: pixel_x / cell_w,
            row: pixel_y / cell_h,
            pixel_x,
            pixel_y,
        }
    }
}

// Mouse reports use the integer cell sizes reported to the application.
pub fn font_grid_pixel(
    pixel: u32,
    pitch: f32,
    nominal: u32,
) -> u32 {
    ((pixel as f64 + 0.5) * f64::from(nominal) / f64::from(pitch)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: ViewMetrics = ViewMetrics {
        cell_width: 10,
        cell_height: 20,
        gutter_width: 8,
    };

    #[test]
    fn offset_view_maps_host_coordinates_to_local_cells() {
        let rect = ViewRect::new(100, 30, 48, 65);
        let viewport = ViewViewport::new(METRICS, rect, (4, 3), false, 65.0 / 3.0);
        assert!(viewport.contains((108.0, 30.0)));
        assert!(!viewport.contains((107.0, 30.0)));
        assert!(!viewport.contains((148.0, 30.0)));
        for ((x, y), (col, row)) in [
            ((117.0, 51.0), (0, 0)),
            ((118.0, 52.0), (1, 1)),
            ((150.0, 94.0), (3, 2)),
        ] {
            let hit = viewport.mouse_position((x, y));
            assert_eq!((hit.col, hit.row), (col, row));
        }
    }

    #[test]
    fn view_grid_dimensions_reserves_gutter_and_keeps_minimum_grid() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        assert_eq!(view_grid_dimensions(&fonts, true, (80, 40)), (8, 2));
        assert_eq!(view_grid_dimensions(&fonts, false, (80, 40)), (10, 2));
        assert_eq!(view_grid_dimensions(&fonts, true, (0, 40)), (1, 2));
        assert_eq!(view_grid_dimensions(&fonts, true, (80, 0)), (8, 1));
    }
}
