//! Synchronization between a view's pixel size, font metrics, terminal grid,
//! and PTY.

use std::sync::Arc;

use font41::FontSystem;
#[cfg(feature = "pty")]
use pty_pipe41::Pty;
#[cfg(feature = "pty")]
use pty_pipe41::PtyGeometry;
#[cfg(feature = "pty")]
use terminal41::GridMetricsStamp;
use terminal41::Terminal;

/// Return whether the terminal already matches the requested total grid
/// dimensions.
pub fn matches_grid(
    terminal: &Terminal,
    cols: u32,
    rows: u32,
) -> bool {
    let viewport = terminal.viewport();
    viewport.cols == cols && terminal41::view::total_rows(terminal.active(), viewport) == rows
}

/// Synchronize resident font coverage without passing font shaping metrics into
/// the terminal engine.
pub fn sync_font_coverage(
    terminal: &mut Terminal,
    fonts: &FontSystem,
) {
    terminal.set_glyph_coverage(Some(Arc::new(fonts.glyph_coverage())));
}

/// Apply font metrics and target grid size to a terminal.
///
/// Returns true if cell dimensions or grid dimensions changed.
/// When the grid size is unchanged, scrolling margins and tab stops are
/// preserved.
pub fn apply_grid(
    terminal: &mut Terminal,
    cols: u32,
    rows: u32,
    fonts: &FontSystem,
) -> bool {
    sync_font_coverage(terminal, fonts);
    let (cell_width, cell_height) = (fonts.cell_width(), fonts.cell_height());
    let cell_size_changed =
        (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height);
    if cell_size_changed {
        terminal.set_cell_dimensions(cell_width, cell_height);
    }
    let grid_changed = !matches_grid(terminal, cols, rows);
    if grid_changed {
        terminal.resize(cols, rows);
    }
    cell_size_changed || grid_changed
}

/// Update only the terminal's grapheme fonts and pixel cell dimensions.
///
/// Returns true if pixel cell dimensions changed.
pub fn update_cell_dimensions(
    terminal: &mut Terminal,
    fonts: &FontSystem,
) -> bool {
    sync_font_coverage(terminal, fonts);
    let (cell_width, cell_height) = (fonts.cell_width(), fonts.cell_height());
    if (terminal.cell_width(), terminal.cell_height()) == (cell_width, cell_height) {
        return false;
    }
    terminal.set_cell_dimensions(cell_width, cell_height);
    true
}

/// Snapshot of the last grid and font metrics applied to a view before handoff.
#[cfg(feature = "pty")]
pub struct ViewGridStamp {
    pub grid: (u32, u32),
    pub fonts: Arc<()>,
    pub terminal: GridMetricsStamp,
    pub pty: PtyGeometry,
}

#[cfg(feature = "pty")]
impl ViewGridStamp {
    /// Check without locking the terminal whether the recorded geometry still
    /// holds.
    pub fn is_current(
        &self,
        grid: (u32, u32),
        fonts: &Arc<()>,
        pty: &Pty,
    ) -> bool {
        self.grid == grid
            && Arc::ptr_eq(&self.fonts, fonts)
            && pty.is_current_geometry(self.pty)
            && self.terminal.is_current()
    }
}

/// Outcome of synchronizing a terminal and its PTY to a target grid or font
/// metrics.
#[cfg(feature = "pty")]
#[derive(Debug)]
pub enum ViewSyncOutcome {
    Unchanged,
    Resized,
    ResizeFailed(std::io::Error),
}

#[cfg(feature = "pty")]
impl ViewSyncOutcome {
    pub fn needs_wake(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

/// Build the PTY geometry matching a terminal's active text viewport and cell
/// size.
#[cfg(feature = "pty")]
pub fn pty_geometry(terminal: &Terminal) -> PtyGeometry {
    let viewport = terminal.viewport();
    PtyGeometry {
        cols: viewport.cols,
        rows: viewport.rows,
        cell_width: terminal.cell_width(),
        cell_height: terminal.cell_height(),
    }
}

/// Apply `grid` and `fonts` to `terminal` and resize `pty` when needed.
#[cfg(feature = "pty")]
pub fn sync_view_grid(
    terminal: &mut Terminal,
    pty: &Pty,
    (cols, rows): (u32, u32),
    fonts: &FontSystem,
) -> ViewSyncOutcome {
    let resized = apply_grid(terminal, cols, rows, fonts);
    let geometry = pty_geometry(terminal);
    if !resized && pty.is_current_geometry(geometry) {
        return ViewSyncOutcome::Unchanged;
    }
    apply_pty_resize(terminal, pty, geometry)
}

/// Update `terminal` pixel cell dimensions and resize `pty` if they changed.
#[cfg(feature = "pty")]
pub fn sync_view_cell_dimensions(
    terminal: &mut Terminal,
    pty: &Pty,
    fonts: &FontSystem,
) -> ViewSyncOutcome {
    if !update_cell_dimensions(terminal, fonts) {
        return ViewSyncOutcome::Unchanged;
    }
    apply_pty_resize(terminal, pty, pty_geometry(terminal))
}

/// Re-apply the terminal's current geometry to `pty` if a prior resize fell out
/// of sync.
#[cfg(feature = "pty")]
pub fn retry_view_pty_size(
    terminal: &mut Terminal,
    pty: &Pty,
    fonts: &FontSystem,
) -> ViewSyncOutcome {
    // A fallback font can load while a view launches without changing grid
    // epochs.
    sync_font_coverage(terminal, fonts);
    let geometry = pty_geometry(terminal);
    if pty.is_current_geometry(geometry) {
        return ViewSyncOutcome::Unchanged;
    }
    apply_pty_resize(terminal, pty, geometry)
}

#[cfg(feature = "pty")]
fn apply_pty_resize(
    terminal: &mut Terminal,
    pty: &Pty,
    geometry: PtyGeometry,
) -> ViewSyncOutcome {
    if let Err(error) = pty.resize_to(geometry) {
        return ViewSyncOutcome::ResizeFailed(error);
    }
    terminal.queue_resize_report();
    ViewSyncOutcome::Resized
}
