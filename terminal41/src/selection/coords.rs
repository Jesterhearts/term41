use crate::Screen;
use crate::Terminal;
use crate::Viewport;
use crate::screen;

pub(crate) fn active_viewport(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
) -> Viewport {
    let mut view = screen::screen_viewport(screen, viewport);
    if offset > 0 && !screen.is_alternate() && !screen::page_memory_active(screen) {
        view.top = view
            .top_index(screen.grid.rows.len())
            .saturating_sub(offset as usize);
    }
    view
}

#[cfg(test)]
pub(crate) fn screen_row_to_absolute(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
) -> u64 {
    let base = active_viewport(screen, viewport, offset).top_index(screen.grid.rows.len());
    (screen.grid.total_popped + base + screen_row as usize) as u64
}

/// Map a physical viewport row from mouse input to the terminal row index used
/// by snapshots and selection APIs.
#[cfg(test)]
pub fn rendered_screen_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    viewport_row: u32,
) -> Option<u32> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, offset);
    let local = layout.viewport_row_to_local(viewport_row)?;
    Some((local - layout.view_top) as u32)
}

/// Map a physical viewport row to a row relative to the active grid viewport.
#[cfg(test)]
pub(crate) fn active_screen_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    viewport_row: u32,
) -> Option<u32> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, offset);
    let local = layout.viewport_row_to_local(viewport_row)?;
    if screen.is_alternate() || screen::page_memory_active(screen) {
        return Some(viewport_row);
    }
    let grid_row = local.checked_sub(layout.archive_rows)?;
    let top = active_viewport(screen, viewport, offset).top_index(screen.grid.rows.len());
    grid_row.checked_sub(top).map(|row| row as u32)
}

impl crate::ClientView {
    /// Map a canonical snapshot viewport row to a live host mouse row.
    ///
    /// `TermSnapshot`, scrolling, search, selection, and mouse row mapping all
    /// project against the canonical pane viewport (`pane.viewport`) so frame
    /// updates always carry canonical PTY dimensions and mismatched frontends
    /// can pad, clip, or scale on the client side before leader promotion.
    pub fn host_mouse_row_at_viewport_row(
        &self,
        pane: &crate::PaneCore,
        viewport_row: u32,
    ) -> Option<u32> {
        if !self.belongs_to_pane(pane) {
            return None;
        }
        let screen = &pane.active;
        let viewport = &pane.viewport;
        let layout = screen::RenderedLayout::compute(
            screen,
            viewport,
            viewport.rows,
            self.viewport_offset(pane),
        );
        let local = layout.viewport_row_to_local(viewport_row)?;
        if pane.on_alt_screen() || screen::page_memory_active(screen) {
            return (viewport_row < viewport.rows).then_some(viewport_row);
        }
        let grid_row = local.checked_sub(layout.archive_rows)?;
        let live_row = grid_row.checked_sub(layout.active_view_top)?;
        (grid_row < screen.grid.rows.len() && live_row < layout.viewport_rows)
            .then_some(live_row as u32)
    }
}

impl Terminal {
    pub fn host_mouse_row_at_viewport_row(
        &self,
        viewport_row: u32,
    ) -> Option<u32> {
        self.view
            .host_mouse_row_at_viewport_row(&self.pane, viewport_row)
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
