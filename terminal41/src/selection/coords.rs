use crate::Screen;
use crate::Terminal;
use crate::Viewport;
use crate::screen;

pub(crate) fn active_viewport(
    screen: &Screen,
    viewport: &Viewport,
) -> Viewport {
    let mut view = screen::screen_viewport(screen, viewport);
    if screen.offset > 0 {
        view.top = view
            .top_index(screen.grid.rows.len())
            .saturating_sub(screen.offset as usize);
    }
    view
}

pub(crate) fn screen_row_to_absolute(
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
) -> u64 {
    let base = active_viewport(screen, viewport).top_index(screen.grid.rows.len());
    (screen.grid.total_popped + base + screen_row as usize) as u64
}

/// Map a physical viewport row from mouse input to the terminal row index used
/// by snapshots and selection APIs.
pub fn rendered_screen_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    viewport_row: u32,
) -> Option<u32> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, on_alt_screen);
    let local = layout.viewport_row_to_local(viewport_row)?;
    Some((local - layout.view_top) as u32)
}

/// Map a physical viewport row to a row relative to the active grid viewport.
pub fn active_screen_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    viewport_row: u32,
) -> Option<u32> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, on_alt_screen);
    let local = layout.viewport_row_to_local(viewport_row)?;
    if on_alt_screen || screen::page_memory_active(screen) {
        return Some(viewport_row);
    }
    let grid_row = local.checked_sub(layout.archive_rows)?;
    let top = active_viewport(screen, viewport).top_index(screen.grid.rows.len());
    grid_row.checked_sub(top).map(|row| row as u32)
}

impl Terminal {
    pub fn host_mouse_row_at_viewport_row(
        &self,
        viewport_row: u32,
    ) -> Option<u32> {
        let screen = &self.active;
        let viewport = &self.viewport;
        let layout =
            screen::RenderedLayout::compute(screen, viewport, viewport.rows, self.on_alt_screen());
        let local = layout.viewport_row_to_local(viewport_row)?;
        if self.on_alt_screen() || screen::page_memory_active(screen) {
            return Some(viewport_row);
        }
        let grid_row = local.checked_sub(layout.archive_rows)?;
        let live_row = grid_row.checked_sub(layout.active_view_top)?;
        (grid_row < screen.grid.rows.len() && live_row < layout.viewport_rows)
            .then_some(live_row as u32)
    }
}

pub(crate) fn absolute_row_to_local(
    screen: &Screen,
    abs: u64,
) -> Option<usize> {
    let popped = screen.grid.total_popped as u64;
    if abs < popped {
        return None;
    }
    let local = (abs - popped) as usize;
    if local >= screen.grid.rows.len() {
        return None;
    }
    Some(local)
}
