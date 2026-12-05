//! Search-in-scrollback state.
//!
//! Primary-screen matches use rendered document rows, including completed
//! command blocks. Alternate-screen matches use absolute grid rows.
//! Matching is exact, case-sensitive, and confined to a single row.

use smol_str::SmolStr;

use super::coords::absolute_row_to_local;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::rendered::rendered_row_ref;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::lifecycle_ops;
use crate::screen;

/// A single match span, inclusive on both ends, in terminal columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchSpan {
    /// Absolute row containing the match.
    pub row: u64,
    /// Inclusive start column.
    pub start_col: u32,
    /// Inclusive end column.
    pub end_col: u32,
}

impl MatchSpan {
    /// Whether this span covers the given absolute cell.
    pub fn contains(
        &self,
        row: u64,
        col: u32,
    ) -> bool {
        self.row == row && col >= self.start_col && col <= self.end_col
    }
}

/// Live state of the search bar. Held by `Terminal` so both the keyboard
/// router and the renderer can consult it without extra plumbing.
#[derive(Debug, Default)]
pub struct SearchState {
    /// True while the search bar is open and consuming keyboard input.
    pub active: bool,
    /// Typed query. Empty query produces no matches.
    pub query: String,
    /// All matches in document order.
    pub matches: Vec<MatchSpan>,
    /// Index of the "focused" match - the one `next`/`prev` cycle from,
    /// and the one the viewport scrolls to. Ignored when `matches` is empty.
    pub active_idx: usize,
    on_alt_screen: bool,
    dirty: bool,
}

impl SearchState {
    /// Create an inactive empty search state.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn invalidate(&mut self) {
        self.dirty = self.active && !self.query.is_empty();
    }

    pub(crate) fn refresh_if_dirty(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
        on_alt_screen: bool,
    ) -> bool {
        let screen_changed = self.on_alt_screen != on_alt_screen;
        self.on_alt_screen = on_alt_screen;
        if !self.active || !(screen_changed || self.dirty) {
            return false;
        }
        let old_idx = self.active_idx;
        let old_matches = std::mem::take(&mut self.matches);
        let focused = old_matches.get(old_idx).filter(|_| !screen_changed);
        recompute_matches(self, screen, viewport);
        self.active_idx = focused
            .and_then(|focused| self.matches.iter().position(|m| m == focused))
            .unwrap_or_else(|| first_match_at_viewport(self, screen, viewport));
        screen_changed || old_matches != self.matches || old_idx != self.active_idx
    }
}

/// Close search and select the active match, if one exists.
pub fn close_search(
    search: &mut SearchState,
    selection: &mut Option<Selection>,
) {
    if let Some(&active) = search.matches.get(search.active_idx) {
        let anchor = SelectionPoint {
            row: active.row,
            col: active.start_col,
        };
        let head = SelectionPoint {
            row: active.row,
            col: active.end_col,
        };
        *selection = Some(Selection {
            anchor,
            head,
            mode: SelectionMode::Char,
            rendered: !search.on_alt_screen,
            origin: anchor,
        });
    }
    search.active = false;
    search.query.clear();
    search.matches.clear();
    search.active_idx = 0;
    search.dirty = false;
}

pub(crate) fn search_selection_cells<'a>(
    selection: &Selection,
    screen: &'a Screen,
    cols: u32,
) -> Option<&'a [SmolStr]> {
    let (start, end) = selection.ordered();
    if start.row != end.row {
        return None;
    }
    let row = if selection.rendered {
        rendered_row_ref(screen, start.row)?
    } else {
        &screen.grid.rows[absolute_row_to_local(screen, start.row)?]
    };
    searchable_cells(row, cols).get(start.col as usize..=end.col as usize)
}

/// Open search and reset any prior query/matches.
pub fn open_search(search: &mut SearchState) {
    search.active = true;
    search.query.clear();
    search.matches.clear();
    search.active_idx = 0;
    search.dirty = false;
}

/// Whether search is currently active.
pub fn search_active(search: &SearchState) -> bool {
    search.active
}

/// Return search state only while search is active.
pub fn search_state(search: &SearchState) -> Option<&SearchState> {
    if search.active { Some(search) } else { None }
}

#[must_use]
/// Append text to the search query and return the next viewport offset.
pub fn search_append(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
    s: &str,
) -> u32 {
    if !search.active {
        return screen.offset;
    }
    search.query.push_str(s);
    refresh_search(search, screen, viewport)
}

#[must_use]
/// Remove one character from the search query and return the next viewport
/// offset.
pub fn search_backspace(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    if !search.active {
        return screen.offset;
    }
    search.query.pop();
    refresh_search(search, screen, viewport)
}

#[must_use]
/// Move to the next match and return the next viewport offset.
pub fn search_step_next(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    if !search.active || search.matches.is_empty() {
        return screen.offset;
    }
    search.active_idx = (search.active_idx + 1) % search.matches.len();
    scroll_to_active_match(search, screen, viewport)
}

#[must_use]
/// Move to the previous match and return the next viewport offset.
pub fn search_step_prev(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    if !search.active || search.matches.is_empty() {
        return screen.offset;
    }
    let n = search.matches.len();
    search.active_idx = (search.active_idx + n - 1) % n;
    scroll_to_active_match(search, screen, viewport)
}

/// Whether a viewport cell belongs to any search match.
pub fn is_cell_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    search_row(search, screen, viewport, screen_row)
        .is_some_and(|row| is_absolute_cell_match(search, row, screen_col))
}

/// Test a cell using its document row, or its absolute grid row on the
/// alternate screen.
pub(crate) fn is_absolute_cell_match(
    search: &SearchState,
    absolute_row: u64,
    col: u32,
) -> bool {
    if !search.active || search.matches.is_empty() {
        return false;
    }
    let first = search.matches.partition_point(|m| m.row < absolute_row);
    search.matches[first..]
        .iter()
        .take_while(|m| m.row == absolute_row)
        .any(|m| m.contains(absolute_row, col))
}

/// Whether a viewport cell belongs to the active search match.
pub fn is_cell_active_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    search_row(search, screen, viewport, screen_row)
        .is_some_and(|row| is_absolute_cell_active_match(search, row, screen_col))
}

fn search_row(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> Option<u64> {
    if search.on_alt_screen {
        let top = viewport.top_index(screen.grid.rows.len());
        return Some((screen.grid.total_popped + top) as u64 + u64::from(row));
    }
    let top = lifecycle_ops::rendered_view_top(screen, viewport, viewport.rows);
    screen::document_row_for_local_row(screen, viewport, top as usize + row as usize)
}

/// Test the focused match in the same row coordinates as
/// `is_absolute_cell_match`.
pub(crate) fn is_absolute_cell_active_match(
    search: &SearchState,
    absolute_row: u64,
    col: u32,
) -> bool {
    if !search.active {
        return false;
    }
    let Some(active) = search.matches.get(search.active_idx) else {
        return false;
    };
    active.contains(absolute_row, col)
}

#[must_use]
fn refresh_search(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    recompute_matches(search, screen, viewport);
    search.active_idx = first_match_at_viewport(search, screen, viewport);
    scroll_to_active_match(search, screen, viewport)
}

fn first_match_at_viewport(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    let Some(viewport_top) = search_row(search, screen, viewport, 0) else {
        return 0;
    };
    search
        .matches
        .iter()
        .position(|m| m.row >= viewport_top)
        .unwrap_or(0)
}

fn searchable_cells(
    row: &Row,
    cols: u32,
) -> &[SmolStr] {
    let cols = cols / u32::from(row.line_attr.text_layout().0.columns_per_cell());
    &row.cells[..row.cells.len().min(cols as usize)]
}

fn recompute_matches(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) {
    search.dirty = false;
    search.matches.clear();
    if search.query.is_empty() {
        return;
    }
    let q = search.query.as_str();
    let mut text = String::new();
    let mut cell_byte_starts: Vec<usize> = Vec::new();
    let mut scan = |base: u64, local: usize, row: &Row| {
        let cells = searchable_cells(row, viewport.cols);
        text.clear();
        cell_byte_starts.clear();
        cell_byte_starts.reserve(cells.len());
        for cell in cells {
            cell_byte_starts.push(text.len());
            text.push_str(cell);
        }
        if text.len() < q.len() {
            return;
        }
        for (byte, _) in text.match_indices(q) {
            let start_col = cell_byte_starts
                .partition_point(|&s| s <= byte)
                .saturating_sub(1) as u32;
            let end_byte = byte + q.len();
            let end_col = cell_byte_starts
                .partition_point(|&s| s < end_byte)
                .saturating_sub(1) as u32;
            search.matches.push(MatchSpan {
                row: base + local as u64,
                start_col,
                end_col,
            });
        }
    };
    if search.on_alt_screen {
        let top = viewport.top_index(screen.grid.rows.len());
        let base = (screen.grid.total_popped + top) as u64;
        for (local, row) in screen
            .grid
            .rows
            .iter()
            .skip(top)
            .take(viewport.rows as usize)
            .enumerate()
        {
            scan(base, local, row);
        }
    } else {
        for (base, block) in screen::completed_document_blocks(screen) {
            for (local, row) in block.grid.rows.iter().enumerate() {
                scan(base, local, row);
            }
        }
        let base = screen::active_block_document_base(screen);
        let len = screen::active_block_rendered_rows_len_for_viewport(screen, viewport);
        for (local, row) in screen.grid.rows.iter().take(len).enumerate() {
            scan(base, local, row);
        }
    }
}

#[must_use]
fn scroll_to_active_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    let Some(m) = search.matches.get(search.active_idx).copied() else {
        return screen.offset;
    };
    if search.on_alt_screen || screen::page_memory_active(screen) {
        return screen.offset;
    }
    let Some(local) = screen::local_row_for_document_row(screen, viewport, m.row) else {
        return screen.offset;
    };
    let max_top = screen::rendered_scrollback_len(screen, viewport);
    let centered_top = local.saturating_sub(viewport.rows as usize / 2);
    max_top.saturating_sub(centered_top as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_contains_is_inclusive() {
        let m = MatchSpan {
            row: 3,
            start_col: 4,
            end_col: 6,
        };
        assert!(!m.contains(3, 3));
        assert!(m.contains(3, 4));
        assert!(m.contains(3, 5));
        assert!(m.contains(3, 6));
        assert!(!m.contains(3, 7));
        assert!(!m.contains(2, 5));
    }
}
