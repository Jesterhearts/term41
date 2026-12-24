use terminal41::TermSnapshot;
use terminal41::Terminal;
use terminal41::view;

use super::state::InputState;
use super::state::MouseReportPosition;

#[derive(Clone, Copy)]
pub(super) struct LayoutMetrics {
    pub(super) cell_width: u32,
    pub(super) cell_height: u32,
    pub(super) gutter_width: u32,
    pub(super) tab_count: usize,
}

impl LayoutMetrics {
    pub(super) fn tab_bar_height(self) -> u32 {
        if self.tab_count == 0 {
            0
        } else {
            renderer41::layout::tab_bar_height(self.cell_height)
        }
    }

    pub(super) fn consent_geometry(
        self,
        (width, height): (u32, u32),
    ) -> renderer41::card::ConsentGeometry {
        renderer41::card::ConsentGeometry {
            cell: (self.cell_width as f32, self.cell_height as f32),
            surface: (width as f32, height as f32),
            tab_bar_h: self.tab_bar_height() as f32,
        }
    }

    pub(super) fn row_pitch(
        self,
        window_height: u32,
        rows: u32,
        search_active: bool,
    ) -> f32 {
        renderer41::layout::terminal_cell_pitch(
            window_height.saturating_sub(self.tab_bar_height()),
            self.cell_height,
            rows,
            search_active,
        )
    }

    pub(super) fn grid_pixels(
        self,
        (cols, rows): (u32, u32),
    ) -> (u32, u32) {
        (
            cols.saturating_mul(self.cell_width)
                .saturating_add(self.gutter_width),
            rows.saturating_mul(self.cell_height)
                .saturating_add(self.tab_bar_height()),
        )
    }

    pub(super) fn fits_grid(
        self,
        (width, height): (u32, u32),
        (cols, rows): (u32, u32),
    ) -> bool {
        let content_width = width.saturating_sub(self.gutter_width);
        let content_height = height.saturating_sub(self.tab_bar_height());
        (
            content_width.checked_div(self.cell_width),
            content_height.checked_div(self.cell_height),
        ) == (Some(cols), Some(rows))
    }
}

impl From<&InputState> for LayoutMetrics {
    fn from(state: &InputState) -> Self {
        Self {
            cell_width: state.cell_width,
            cell_height: state.cell_height,
            gutter_width: state.gutter_width,
            tab_count: state.tab_count,
        }
    }
}

pub(crate) fn consent_geometry(
    state: &InputState,
    window_size: (u32, u32),
) -> renderer41::card::ConsentGeometry {
    LayoutMetrics::from(state).consent_geometry(window_size)
}

#[derive(Clone, Copy)]
pub(super) struct TerminalViewportGeometry {
    layout: LayoutMetrics,
    left: u32,
    pitch_x: f32,
    pub(super) pitch_y: f32,
    cols: u32,
    rows: u32,
}

impl TerminalViewportGeometry {
    pub(super) fn live(
        layout: LayoutMetrics,
        window_height: u32,
        terminal: &Terminal,
    ) -> Self {
        let viewport = terminal.viewport();
        Self::new(
            layout,
            (viewport.cols, viewport.rows),
            terminal.on_alt_screen(),
            layout.row_pitch(
                window_height,
                view::total_rows(terminal.active(), viewport),
                terminal.search().is_active(),
            ),
        )
    }

    pub(super) fn presented(
        layout: LayoutMetrics,
        window_height: u32,
        snapshot: &TermSnapshot,
    ) -> Self {
        Self::new(
            layout,
            (snapshot.viewport_cols, snapshot.viewport_rows),
            snapshot.on_alt_screen,
            layout.row_pitch(window_height, snapshot.total_rows, snapshot.search_active),
        )
    }

    fn new(
        layout: LayoutMetrics,
        (cols, rows): (u32, u32),
        alt_screen: bool,
        pitch_y: f32,
    ) -> Self {
        let (left, pitch_x) = renderer41::layout::terminal_columns(
            layout.cell_width,
            layout.gutter_width,
            cols,
            alt_screen,
        );
        Self {
            layout,
            left,
            pitch_x,
            pitch_y,
            cols,
            rows,
        }
    }

    pub(super) fn contains(
        self,
        window_height: u32,
        (x, y): (f64, f64),
    ) -> bool {
        let right = self
            .layout
            .gutter_width
            .saturating_add(self.layout.cell_width.saturating_mul(self.cols));
        (f64::from(self.left)..f64::from(right)).contains(&x)
            && (f64::from(self.layout.tab_bar_height())
                ..self.bottom().min(f64::from(window_height)))
                .contains(&y)
    }

    pub(super) fn bottom(self) -> f64 {
        f64::from(self.layout.tab_bar_height()) + f64::from(self.pitch_y) * f64::from(self.rows)
    }

    pub(super) fn status_contains(
        self,
        row: Option<u32>,
        y: f64,
    ) -> bool {
        row.is_some_and(|row| {
            let top = f64::from(self.layout.tab_bar_height() as f32 + self.pitch_y * row as f32);
            (top..top + f64::from(self.pitch_y)).contains(&y)
        })
    }

    pub(super) fn mouse_position(
        self,
        (x, y): (f64, f64),
    ) -> MouseReportPosition {
        self.mouse_position_with_offset((x, y), 0)
    }

    fn mouse_position_with_offset(
        self,
        (x, y): (f64, f64),
        row_offset: u32,
    ) -> MouseReportPosition {
        let cell_w = self.layout.cell_width.max(1);
        let cell_h = self.layout.cell_height.max(1);
        let cols = self.cols.max(1);
        let rows = self.rows.max(1);
        let pixel_x = font_grid_pixel((x as u32).saturating_sub(self.left), self.pitch_x, cell_w)
            .min(cols.saturating_mul(cell_w).saturating_sub(1));
        let pixel_y = font_grid_pixel(
            (y as u32).saturating_sub(self.layout.tab_bar_height()),
            self.pitch_y,
            cell_h,
        )
        .saturating_add(row_offset.saturating_mul(cell_h))
        .min(rows.saturating_mul(cell_h).saturating_sub(1));
        MouseReportPosition {
            col: pixel_x / cell_w,
            row: pixel_y / cell_h,
            pixel_x,
            pixel_y,
        }
    }
}

// Mouse reports use the integer cell sizes reported to the application.
fn font_grid_pixel(
    pixel: u32,
    pitch: f32,
    nominal: u32,
) -> u32 {
    ((pixel as f64 + 0.5) * f64::from(nominal) / f64::from(pitch)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: LayoutMetrics = LayoutMetrics {
        cell_width: 10,
        cell_height: 20,
        gutter_width: 8,
        tab_count: 1,
    };

    #[test]
    fn extra_pixels_preserve_columns_and_adjust_rows() {
        let geometry = TerminalViewportGeometry::new(LAYOUT, (4, 3), false, 65.0 / 3.0);
        for ((x, y), (col, row)) in [
            ((17.0, 51.0), (0, 0)),
            ((18.0, 52.0), (1, 1)),
            ((50.0, 94.0), (3, 2)),
        ] {
            let hit = geometry.mouse_position((x, y));
            assert_eq!((hit.col, hit.row), (col, row));
        }
    }

    #[test]
    fn mouse_position_adds_visible_terminal_row_offset() {
        let geometry = TerminalViewportGeometry::new(LAYOUT, (80, 24), false, 20.0);
        for offset in [0, 3] {
            let hit = geometry.mouse_position_with_offset((28.0, 30.0), offset);
            assert_eq!(
                hit,
                MouseReportPosition {
                    col: 2,
                    row: offset,
                    pixel_x: 20,
                    pixel_y: offset * 20
                }
            );
        }
    }

    #[test]
    fn grid_fit_uses_the_same_chrome_as_hit_testing_when_there_are_no_tabs() {
        let layout = LayoutMetrics {
            tab_count: 0,
            ..LAYOUT
        };
        let size = layout.grid_pixels((4, 3));
        assert_eq!(size, (48, 60));
        assert!(layout.fits_grid(size, (4, 3)));
        assert_eq!(layout.consent_geometry(size).tab_bar_h, 0.0);
        let geometry = TerminalViewportGeometry::new(
            layout,
            (4, 3),
            false,
            layout.row_pitch(size.1, 3, false),
        );
        assert!(geometry.contains(size.1, (8.0, 0.0)));
        assert_eq!(geometry.mouse_position((8.0, 20.0)).row, 1);
        assert!(geometry.status_contains(Some(3), 60.0));
    }
}
