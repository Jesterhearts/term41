use terminal41::TermSnapshot;
use terminal41::Terminal;
use view41::ViewMetrics;
use view41::ViewRect;
use view41::ViewViewport;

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
    pub(super) fn view_metrics(self) -> ViewMetrics {
        ViewMetrics {
            cell_width: self.cell_width,
            cell_height: self.cell_height,
            gutter_width: self.gutter_width,
        }
    }

    pub(super) fn tab_bar_height(self) -> u32 {
        if self.tab_count == 0 {
            0
        } else {
            renderer41::layout::tab_bar_height(self.cell_height)
        }
    }

    pub(super) fn content_rect(
        self,
        (width, height): (u32, u32),
    ) -> ViewRect {
        let top = self.tab_bar_height();
        ViewRect::new(0, top, width, height.saturating_sub(top))
    }

    pub(super) fn fallback_pane_rect(
        self,
        (width, height): (u32, u32),
    ) -> ViewRect {
        let width = if width == 0 { u32::MAX } else { width };
        self.content_rect((width, height))
    }

    pub(super) fn pane_row_pitch(
        self,
        pane_height: u32,
        rows: u32,
        search_active: bool,
    ) -> f32 {
        self.view_metrics()
            .row_pitch(pane_height, rows, search_active)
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

    #[cfg(test)]
    pub(super) fn row_pitch(
        self,
        window_height: u32,
        rows: u32,
        search_active: bool,
    ) -> f32 {
        self.view_metrics().row_pitch(
            window_height.saturating_sub(self.tab_bar_height()),
            rows,
            search_active,
        )
    }

    pub(super) fn grid_pixels(
        self,
        (cols, rows): (u32, u32),
    ) -> (u32, u32) {
        let (width, height) = self.view_metrics().grid_pixels((cols, rows));
        (width, height.saturating_add(self.tab_bar_height()))
    }

    pub(super) fn fits_grid(
        self,
        (width, height): (u32, u32),
        (cols, rows): (u32, u32),
    ) -> bool {
        self.view_metrics().fits_grid(
            (width, height.saturating_sub(self.tab_bar_height())),
            (cols, rows),
        )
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
    viewport: ViewViewport,
    pub(super) pitch_y: f32,
}

impl TerminalViewportGeometry {
    pub(super) fn live_in_rect(
        layout: LayoutMetrics,
        rect: ViewRect,
        terminal: &Terminal,
    ) -> Self {
        let viewport = ViewViewport::live(layout.view_metrics(), rect, terminal);
        Self {
            viewport,
            pitch_y: viewport.pitch_y(),
        }
    }

    pub(super) fn presented_in_rect(
        layout: LayoutMetrics,
        rect: ViewRect,
        snapshot: &TermSnapshot,
    ) -> Self {
        let viewport = ViewViewport::presented(layout.view_metrics(), rect, snapshot);
        Self {
            viewport,
            pitch_y: viewport.pitch_y(),
        }
    }

    #[cfg(test)]
    fn new(
        layout: LayoutMetrics,
        (cols, rows): (u32, u32),
        alt_screen: bool,
        pitch_y: f32,
    ) -> Self {
        let rect = layout.content_rect((u32::MAX, u32::MAX));
        let viewport = ViewViewport::new(
            layout.view_metrics(),
            rect,
            (cols, rows),
            alt_screen,
            pitch_y,
        );
        Self { viewport, pitch_y }
    }

    pub(super) fn contains(
        self,
        (x, y): (f64, f64),
    ) -> bool {
        self.viewport.contains((x, y))
    }

    pub(super) fn bottom(self) -> f64 {
        self.viewport.bottom()
    }

    pub(super) fn status_contains(
        self,
        row: Option<u32>,
        y: f64,
    ) -> bool {
        self.viewport.status_contains(row, y)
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
        let pos = self.viewport.mouse_position_with_offset((x, y), row_offset);
        MouseReportPosition {
            col: pos.col,
            row: pos.row,
            pixel_x: pos.pixel_x,
            pixel_y: pos.pixel_y,
        }
    }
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
        assert!(geometry.contains((8.0, 0.0)));
        assert_eq!(geometry.mouse_position((8.0, 20.0)).row, 1);
        assert!(geometry.status_contains(Some(3), 60.0));
    }
}
