//! Search-in-scrollback state.
//!
//! Primary-screen matches use rendered document rows, including completed
//! command blocks. Alternate-screen matches use absolute grid rows.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use smol_str::SmolStr;
use utils41::Instant;

use super::coords::absolute_row_to_local;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::rendered::rendered_view_top;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;

// 192 KiB of retained spans and at most as much scratch space for a wide row.
const MATCH_LIMIT: usize = 8192;
const MATCH_BATCH: usize = 1024;

pub(crate) fn scan_deadline() -> Instant {
    Instant::now() + Duration::from_millis(1)
}

/// A single match span, inclusive on both ends, in terminal columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchSpan {
    /// Absolute row where the match starts.
    pub row: u64,
    /// Inclusive start column.
    pub start_col: u32,
    /// Inclusive end column.
    pub end_col: u32,
    pub end_row: u64,
}

impl MatchSpan {
    /// Whether this span covers the given absolute cell.
    pub fn contains(
        &self,
        row: u64,
        col: u32,
    ) -> bool {
        (self.row, self.start_col) <= (row, col) && (row, col) <= (self.end_row, self.end_col)
    }

    fn sort_key(&self) -> (u64, u32, u64, u32) {
        (self.end_row, self.end_col, self.row, self.start_col)
    }
}

/// Live state of the search bar. Held by `Terminal` so both the keyboard
/// router and the renderer can consult it without extra plumbing.
#[derive(Debug, Default)]
pub struct SearchState {
    active: bool,
    query: String,
    matches: VecDeque<MatchSpan>,
    first_omitted: Option<MatchSpan>,
    active_idx: usize,
    on_alt_screen: bool,
    // Stable document coordinates let appended output keep its old matches.
    // Keep the eviction repair separate from edits at the live bottom.
    // Ranges are ordered, disjoint, and include the successor of each edit.
    dirty_rows: VecDeque<Range<u64>>,
    restart: bool,
    // A reflow can invalidate the entire index. Continue rebuilding it in
    // later snapshots rather than holding the terminal lock for a full scan.
    scan: Option<SearchScan>,
    // Only the last row is likely to grow between successive snapshots.
    tail: Option<WrappedTail>,
    scan_focus: Option<MatchSpan>,
    active_base: u64,
    results_pending: bool,
    pending_steps: isize,
    scroll_after_edit: bool,
}

impl SearchState {
    /// Whether the search bar is open and consuming keyboard input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Typed query. An empty query produces no matches.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The first 8192 matches in document order, or fewer while scanning.
    pub fn matches(&self) -> &VecDeque<MatchSpan> {
        &self.matches
    }

    /// Index of the focused match. Ignore this value when `matches` is empty.
    pub fn active_index(&self) -> usize {
        self.active_idx
    }

    /// Whether further matches were omitted from navigation and highlighting.
    pub fn truncated(&self) -> bool {
        self.first_omitted.is_some()
    }

    /// Create an inactive empty search state.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn invalidate(&mut self) {
        self.restart = self.active && !self.query.is_empty();
    }

    pub(crate) fn invalidate_rows(
        &mut self,
        rows: Range<u64>,
    ) {
        if !rows.is_empty() && self.active && !self.query.is_empty() && !self.restart {
            // Changing a wrap can also change matches on the following line.
            self.queue_rows(rows.start..rows.end.saturating_add(1));
        }
    }

    fn queue_rows(
        &mut self,
        mut rows: Range<u64>,
    ) {
        let first = self
            .dirty_rows
            .partition_point(|dirty| dirty.end < rows.start);
        let end = self
            .dirty_rows
            .partition_point(|dirty| dirty.start <= rows.end);
        if first == end {
            self.dirty_rows.insert(first, rows);
            return;
        }
        rows.start = rows.start.min(self.dirty_rows[first].start);
        rows.end = rows.end.max(self.dirty_rows[end - 1].end);
        self.dirty_rows[first] = rows;
        self.dirty_rows.drain(first + 1..end);
    }

    fn discard_before(
        &mut self,
        row: u64,
    ) {
        while let Some(rows) = self.dirty_rows.front_mut() {
            if rows.end > row {
                rows.start = rows.start.max(row);
                break;
            }
            self.dirty_rows.pop_front();
        }
    }

    fn prepare_scan(
        &mut self,
        layout: &SearchLayout,
    ) {
        self.discard_before(layout.first);
        while self
            .dirty_rows
            .back()
            .is_some_and(|rows| rows.start >= layout.end)
        {
            self.dirty_rows.pop_back();
        }
        let Some(rows) = self.dirty_rows.front() else {
            return;
        };
        if let Some(scan) = &mut self.scan {
            if rows.start >= scan.next {
                if rows.start <= scan.end {
                    scan.end = scan.end.max(rows.end.min(layout.end));
                    self.dirty_rows.pop_front();
                }
                return;
            }
            // An earlier edit can invalidate the partial match. Resume from
            // the next unscanned row, even past the requested end if the
            // scan was still following a wrapped line.
            let remaining = scan.next..scan.end.max(scan.next.saturating_add(1));
            self.queue_rows(remaining);
        }
        let rows = self.dirty_rows.pop_front().unwrap();
        let mut scan = SearchScan::new(&self.query, rows.start..rows.end.min(layout.end), true);
        if let Some(tail) = self.tail.take()
            && tail.row == rows.start
            && rows.start > layout.active_base
        {
            scan.matcher.matched = tail.matched;
            scan.rewind = false;
        }
        self.scan = Some(scan);
    }

    pub(crate) fn scan_pending(&self) -> bool {
        self.scan.is_some() || !self.dirty_rows.is_empty()
    }

    pub(crate) fn results_pending(&self) -> bool {
        self.results_pending
    }

    fn repair_truncated_prefix(
        &mut self,
        layout: &SearchLayout,
    ) {
        let Some(omitted) = self.first_omitted else {
            return;
        };
        // Later edits cannot change the retained prefix. Eviction can remove
        // the first omitted match even when all retained hits are archived.
        self.dirty_rows.truncate(
            self.dirty_rows
                .partition_point(|range| range.start <= omitted.end_row),
        );
        let evicted = omitted.row < layout.first
            || (layout.active_start..layout.active_base).contains(&omitted.row)
            || omitted.end_row >= layout.end;
        if self.matches.len() == MATCH_LIMIT && !evicted && self.dirty_rows.is_empty() {
            return;
        }
        self.first_omitted = None;
        let start = self
            .dirty_rows
            .front()
            .map_or(omitted.end_row, |range| range.start);
        self.dirty_rows.clear();
        if start < layout.end {
            self.queue_rows(start..layout.end);
        }
    }

    pub(crate) fn refresh_if_dirty(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
        on_alt_screen: bool,
        deadline: Option<Instant>,
    ) -> bool {
        let screen_changed = self.on_alt_screen != on_alt_screen;
        self.on_alt_screen = on_alt_screen;
        if !self.active
            || self.query.is_empty()
            || !(screen_changed || self.restart || self.scan_pending())
        {
            return false;
        }
        let old_idx = self.active_idx;
        let was_truncated = self.truncated();
        let layout = SearchLayout::new(screen, viewport, on_alt_screen);
        let focused = if self.results_pending {
            self.scan_focus
        } else {
            self.matches.get(old_idx).copied()
        };
        let mut changed = screen_changed;
        let cut_wrapped_line = !screen_changed
            && !self.restart
            && layout.active_base > self.active_base
            && screen.grid.last_popped_wrapped
            && !screen::page_memory_active(screen);
        self.active_base = layout.active_base;
        if screen_changed || self.restart || cut_wrapped_line {
            self.tail = None;
        }
        if screen_changed || self.restart {
            self.restart = false;
            self.first_omitted = None;
            changed |= !self.matches.is_empty();
            self.matches.clear();
            self.dirty_rows.clear();
            self.scan = Some(SearchScan::new(
                &self.query,
                layout.first..layout.end,
                false,
            ));
        }
        changed |= replace_matches(&mut self.matches, 0..layout.first, Vec::new());
        changed |= replace_matches(
            &mut self.matches,
            layout.active_start..layout.active_base,
            Vec::new(),
        );
        if cut_wrapped_line && layout.active_base < layout.end {
            let first = self
                .matches
                .partition_point(|span| span.end_row < layout.active_base);
            let crossing = self
                .matches
                .get(first)
                .is_some_and(|span| span.row < layout.active_base);
            if crossing {
                self.matches.remove(first);
                changed = true;
            }
            let partial = self.scan.as_ref().is_some_and(|scan| {
                scan.matcher
                    .matched
                    .front()
                    .is_some_and(|point| point.row < layout.active_base)
            });
            if crossing || partial {
                self.invalidate_rows(layout.active_base..layout.active_base + 1);
            }
        }
        changed |= replace_matches(&mut self.matches, layout.end..u64::MAX, Vec::new());
        self.repair_truncated_prefix(&layout);
        loop {
            self.prepare_scan(&layout);
            let Some(scan) = &mut self.scan else {
                break;
            };
            let Some((rows, matches)) = scan.advance(
                &self.query,
                screen,
                viewport,
                &layout,
                &self.matches,
                deadline,
            ) else {
                break;
            };
            let end = rows.end;
            let prefix = self
                .matches
                .partition_point(|span| span.end_row < rows.start);
            let suffix = self.matches.partition_point(|span| span.end_row < end);
            if prefix + matches.len() + (self.matches.len() - suffix) > MATCH_LIMIT {
                // New hits displaced the old suffix. Continue scanning in order
                // so edits there cannot leave a stale truncation marker.
                self.matches.truncate(suffix);
                scan.end = layout.end;
                scan.done = end >= layout.end;
                changed = true;
            }
            changed |= replace_matches(&mut self.matches, rows, matches);
            if let Some(span) = scan.first_omitted {
                self.first_omitted = Some(span);
                self.scan = None;
                self.tail = None;
                self.dirty_rows.clear();
                break;
            }
            let done = scan.done;
            if done {
                self.tail = scan.tail.take();
                self.scan = None;
            }
            // Following a wrapped line can cover later queued edits too.
            self.discard_before(end);
            if deadline.is_some_and(|time| !done || Instant::now() >= time) {
                break;
            }
        }
        let pending = self.scan_pending();
        let focused = focused.filter(|_| !screen_changed);
        self.active_idx = if pending {
            0
        } else {
            focused
                .and_then(|focused| {
                    self.matches
                        .binary_search_by_key(&focused.sort_key(), MatchSpan::sort_key)
                        .ok()
                })
                .unwrap_or_else(|| first_match_at_viewport(self, screen, viewport))
        };
        self.scan_focus = focused.filter(|_| pending);
        let pending_changed = std::mem::replace(&mut self.results_pending, pending) != pending;
        // Partial results are hidden. Rebuilding every snapshot row for each
        // batch would only repaint the same pending search.
        pending_changed
            || (!pending
                && (changed || old_idx != self.active_idx || was_truncated != self.truncated()))
    }
}

fn replace_matches(
    matches: &mut VecDeque<MatchSpan>,
    rows: Range<u64>,
    replacement: Vec<MatchSpan>,
) -> bool {
    let start = matches.partition_point(|span| span.end_row < rows.start);
    let end = matches.partition_point(|span| span.end_row < rows.end);
    if matches.range(start..end).eq(&replacement) {
        return false;
    }
    if end - start == replacement.len() {
        for (slot, span) in matches.range_mut(start..end).zip(replacement) {
            *slot = span;
        }
        return true;
    }
    // Eviction normally drains a prefix and appends new matches at the back.
    // Only an interior edit needs to move the surviving matches aside.
    matches.drain(start..end);
    if !replacement.is_empty() {
        // Irregular batch sizes can otherwise double capacity past the limit.
        if matches.len() + replacement.len() > matches.capacity() {
            let capacity = (matches.len() + replacement.len()).next_power_of_two();
            matches.reserve_exact(capacity - matches.len());
        }
        let tail = matches.len() - start;
        matches.rotate_right(tail);
        matches.extend(replacement);
        matches.rotate_left(tail);
    }
    true
}

/// Close search and select the active match, if one exists.
pub fn close_search(
    search: &mut SearchState,
    selection: &mut Option<Selection>,
) {
    if !search.results_pending
        && let Some(&active) = search.matches.get(search.active_idx)
    {
        let anchor = SelectionPoint {
            row: active.row,
            col: active.start_col,
        };
        let head = SelectionPoint {
            row: active.end_row,
            col: active.end_col,
        };
        *selection = Some(Selection {
            anchor,
            head,
            mode: SelectionMode::Exact,
            rendered: !search.on_alt_screen,
            origin: anchor,
        });
    }
    search.active = false;
    search.query = String::new();
    search.matches = VecDeque::new();
    search.dirty_rows = VecDeque::new();
    search.active_idx = 0;
    reset_scan(search);
}

pub(crate) fn search_selection_cells<'a>(
    selection: &Selection,
    screen: &'a Screen,
    cols: u32,
) -> Option<impl Iterator<Item = &'a SmolStr> + use<'a>> {
    let (start, end) = selection.ordered();
    let (rows, local) = if selection.rendered {
        if let Some((base, block)) = screen.archive.blocks_from(start.row).next() {
            let local = start.row.checked_sub(base)? as usize;
            return selection_cells(&block.grid.rows, local, start, end, cols);
        }
        let local = start
            .row
            .checked_sub(screen::active_block_document_base(screen))?;
        (&screen.grid.rows, local as usize)
    } else {
        (&screen.grid.rows, absolute_row_to_local(screen, start.row)?)
    };
    selection_cells(rows, local, start, end, cols)
}

fn selection_cells(
    rows: &VecDeque<Row>,
    local: usize,
    start: SelectionPoint,
    end: SelectionPoint,
    cols: u32,
) -> Option<impl Iterator<Item = &SmolStr>> {
    let last = local.checked_add(usize::try_from(end.row - start.row).ok()?)?;
    let row_cells = move |i| {
        let row: &Row = rows.get(i)?;
        if i != last && !row.wrapped {
            return None;
        }
        let cells = searchable_cells(row, cols);
        let from = if i == local { start.col as usize } else { 0 };
        let to = if i == last {
            end.col as usize + 1
        } else {
            cells.len()
        };
        let selected = cells.get(from..to)?;
        (!(from..to).any(|col| is_reserved_cell(row, col))).then_some(selected)
    };
    if last >= rows.len() || !(local..=last).all(|i| row_cells(i).is_some()) {
        return None;
    }
    Some((local..=last).flat_map(move |i| row_cells(i).unwrap()))
}

/// Open search and reset any prior query/matches.
pub fn open_search(search: &mut SearchState) {
    search.active = true;
    search.query.clear();
    search.matches.clear();
    search.active_idx = 0;
    reset_scan(search);
}

/// Whether search is currently active.
pub fn search_active(search: &SearchState) -> bool {
    search.is_active()
}

/// Return search state only while search is active.
pub fn search_state(search: &SearchState) -> Option<&SearchState> {
    search.is_active().then_some(search)
}

#[must_use]
/// Append text to the search query and return the next viewport offset.
///
/// This scans synchronously. For incremental scanning on a terminal, use
/// [`crate::Terminal::update_search`].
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
///
/// This scans synchronously. For incremental scanning on a terminal, use
/// [`crate::Terminal::update_search`].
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
    step_search(search, screen, viewport, 1)
}

#[must_use]
/// Move to the previous match and return the next viewport offset.
pub fn search_step_prev(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    step_search(search, screen, viewport, -1)
}

fn step_search(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
    steps: isize,
) -> u32 {
    if search.results_pending {
        search.pending_steps = search.pending_steps.saturating_add(steps);
        return screen.offset;
    }
    if !search.active || search.matches.is_empty() {
        return screen.offset;
    }
    let index = search.active_idx as i128 + steps as i128;
    search.active_idx = index.rem_euclid(search.matches.len() as i128) as usize;
    scroll_to_active_match(search, screen, viewport)
}

pub(crate) fn apply_pending_navigation(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) -> Option<u32> {
    if search.results_pending {
        return None;
    }
    let steps = std::mem::take(&mut search.pending_steps);
    let scroll = std::mem::take(&mut search.scroll_after_edit);
    (scroll || steps != 0).then(|| step_search(search, screen, viewport, steps))
}

pub(crate) fn edit_query(
    search: &mut SearchState,
    edit: impl FnOnce(&mut String),
) {
    if !search.active {
        return;
    }
    edit(&mut search.query);
    reset_scan(search);
    search.matches.clear();
    search.active_idx = 0;
    search.invalidate();
    search.scroll_after_edit = !search.query.is_empty();
}

/// Whether a viewport cell belongs to any search match.
pub fn is_cell_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    searchable_position(search, screen, viewport, screen_row, screen_col)
        .is_some_and(|point| is_absolute_cell_match(search, point.row, point.col))
}

/// Test a cell using its document row, or its absolute grid row on the
/// alternate screen.
pub(crate) fn is_absolute_cell_match(
    search: &SearchState,
    absolute_row: u64,
    col: u32,
) -> bool {
    if !search.active || search.results_pending || search.matches.is_empty() {
        return false;
    }
    let first = search
        .matches
        .partition_point(|m| (m.end_row, m.end_col) < (absolute_row, col));
    search
        .matches
        .get(first)
        .is_some_and(|m| m.contains(absolute_row, col))
}

/// Whether a viewport cell belongs to the active search match.
pub fn is_cell_active_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    searchable_position(search, screen, viewport, screen_row, screen_col)
        .is_some_and(|point| is_absolute_cell_active_match(search, point.row, point.col))
}

fn searchable_position(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    col: u32,
) -> Option<SelectionPoint> {
    let id = search_row(search, screen, viewport, screen_row)?;
    let row = if search.on_alt_screen {
        &screen.grid.rows[absolute_row_to_local(screen, id)?]
    } else {
        super::rendered::rendered_row_ref(screen, id)?
    };
    if col >= row.line_attr.display_cols(viewport.cols) {
        return None;
    }
    let columns_per_cell = u32::from(row.line_attr.text_layout().0.columns_per_cell());
    let (offset, col) = row.text_hit(col * columns_per_cell);
    if offset == 0 && col as usize >= searchable_cells(row, viewport.cols).len() {
        return None;
    }
    Some(SelectionPoint {
        row: id.checked_sub(u64::from(offset))?,
        col,
    })
}

fn search_row(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> Option<u64> {
    if search.on_alt_screen {
        let viewport = screen::screen_viewport(screen, viewport);
        let top = viewport.top_index(screen.grid.rows.len());
        return Some((screen.grid.total_popped + top) as u64 + u64::from(row));
    }
    let top = rendered_view_top(screen, viewport);
    screen::document_row_for_local_row(screen, viewport, top as usize + row as usize)
}

/// Test the focused match in the same row coordinates as
/// `is_absolute_cell_match`.
pub(crate) fn is_absolute_cell_active_match(
    search: &SearchState,
    absolute_row: u64,
    col: u32,
) -> bool {
    if !search.active || search.results_pending {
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
    if search.matches.is_empty() {
        return 0;
    }
    let Some(viewport_top) = search_row(search, screen, viewport, 0) else {
        return 0;
    };
    let first = search.matches.partition_point(|m| m.end_row < viewport_top);
    if first == search.matches.len() {
        0
    } else {
        first
    }
}

pub(crate) fn searchable_cells(
    row: &Row,
    cols: u32,
) -> &[SmolStr] {
    let limit = row
        .wrapped_text_limit()
        .min(row.line_attr.display_cols(cols) as usize);
    // Blanks inside a soft wrap, including cells erased after wrapping,
    // still occupy columns before the continuation.
    let end = if row.wrapped {
        limit
    } else {
        row.printed_text_end(0..limit)
    };
    &row.cells[..end]
}

fn is_reserved_cell(
    row: &Row,
    col: usize,
) -> bool {
    row.sized_text_at(col)
        .is_some_and(|slice| slice.row_offset != 0)
}

fn recompute_matches(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) {
    reset_scan(search);
    search.on_alt_screen = screen.is_alternate;
    search.matches.clear();
    if search.query.is_empty() {
        return;
    }
    let layout = SearchLayout::new(screen, viewport, search.on_alt_screen);
    search.active_base = layout.active_base;
    let mut scan = SearchScan::new(&search.query, layout.first..layout.end, false);
    if let Some((_, matches)) = scan.advance(
        &search.query,
        screen,
        viewport,
        &layout,
        &search.matches,
        None,
    ) {
        search.matches = matches.into();
        search.first_omitted = scan.first_omitted;
        search.tail = scan.tail;
    }
}

fn reset_scan(search: &mut SearchState) {
    search.first_omitted = None;
    search.restart = false;
    search.dirty_rows.clear();
    search.scan = None;
    search.tail = None;
    search.scan_focus = None;
    search.active_base = 0;
    search.results_pending = false;
    search.pending_steps = 0;
    search.scroll_after_edit = false;
}

struct SearchLayout {
    first: u64,
    active_start: u64,
    active_base: u64,
    active_local_start: usize,
    end: u64,
}

impl SearchLayout {
    fn new(
        screen: &Screen,
        viewport: &Viewport,
        on_alt_screen: bool,
    ) -> Self {
        let popped = screen.grid.total_popped as u64;
        if on_alt_screen || screen::page_memory_active(screen) {
            let viewport = screen::screen_viewport(screen, viewport);
            let top = viewport.top_index(screen.grid.rows.len());
            let base = if on_alt_screen {
                popped
            } else {
                screen::active_block_document_base(screen)
            };
            let first = base + top as u64;
            return Self {
                first,
                active_start: first,
                active_base: first,
                active_local_start: top,
                end: first + (screen.grid.rows.len() - top).min(viewport.rows as usize) as u64,
            };
        }
        let active_base = screen::active_block_document_base(screen);
        let active_start = active_base - popped;
        Self {
            first: if screen.archive.blocks().is_empty() {
                active_base
            } else {
                screen.archive.row_base()
            },
            active_start,
            active_base,
            active_local_start: 0,
            end: active_base
                + screen::active_block_rendered_rows_len_for_viewport(screen, viewport)
                    .min(screen.grid.rows.len()) as u64,
        }
    }

    fn blocks<'a>(
        &self,
        screen: &'a Screen,
        start: u64,
    ) -> impl Iterator<Item = (u64, &'a VecDeque<Row>, Range<usize>)> {
        let completed = (start < self.active_start)
            .then(|| screen.archive.blocks_from(start))
            .into_iter()
            .flatten()
            .filter(move |(base, block)| *base + block.grid.rows.len() as u64 > start)
            .map(|(base, block)| (base, &*block.grid.rows, 0..block.grid.rows.len()));
        completed.chain(std::iter::once((
            self.active_base,
            &*screen.grid.rows,
            self.active_local_start
                ..self.active_local_start + (self.end - self.active_base) as usize,
        )))
    }
}

#[derive(Debug)]
struct WrappedTail {
    row: u64,
    // The prefix table depends only on the query. The partial match carries
    // the column positions needed for hits that start in earlier rows.
    matched: VecDeque<SelectionPoint>,
}

#[derive(Debug)]
struct SearchScan {
    next: u64,
    end: u64,
    rewind: bool,
    done: bool,
    first_omitted: Option<MatchSpan>,
    matcher: QueryMatcher,
    tail: Option<WrappedTail>,
}

impl SearchScan {
    fn new(
        query: &str,
        rows: Range<u64>,
        rewind: bool,
    ) -> Self {
        Self {
            next: rows.start,
            end: rows.end,
            rewind,
            done: false,
            first_omitted: None,
            matcher: QueryMatcher::new(query.as_bytes()),
            tail: None,
        }
    }

    fn advance(
        &mut self,
        query: &str,
        screen: &Screen,
        viewport: &Viewport,
        layout: &SearchLayout,
        existing: &VecDeque<MatchSpan>,
        deadline: Option<Instant>,
    ) -> Option<(Range<u64>, Vec<MatchSpan>)> {
        let expired = || deadline.is_some_and(|time| Instant::now() >= time);
        let next = self.next.clamp(layout.first, layout.end);
        if next != self.next
            || self.matcher.matched.front().is_some_and(|point| {
                point.row < layout.first
                    || (layout.active_start..layout.active_base).contains(&point.row)
            })
        {
            self.matcher.clear();
        }
        self.next = next;
        self.end = self.end.min(layout.end);
        if self.rewind {
            if let Some((base, rows, local)) = layout.blocks(screen, self.next).next()
                && self.next < base + local.len() as u64
                && self.next >= base
            {
                while self.next > base
                    && rows[local.start + (self.next - base - 1) as usize].wrapped
                {
                    self.next -= 1;
                    if expired() {
                        return None;
                    }
                }
            }
            self.rewind = false;
        }
        let start = self.next;
        let limit = MATCH_LIMIT - existing.partition_point(|span| span.end_row < start);
        let mut matches = Vec::new();
        for (base, rows, local) in layout.blocks(screen, start) {
            let first = self.next.max(base);
            let last = base + local.len() as u64;
            if first >= last {
                continue;
            }
            if first > self.next {
                self.matcher.clear();
                if first >= self.end {
                    self.done = true;
                    return Some((start..start.max(self.end), matches));
                }
            }
            for id in first..last {
                if self.next > start
                    && (expired() || (deadline.is_some() && matches.len() >= MATCH_BATCH))
                {
                    return Some((start..self.next, matches));
                }
                let index = local.start + (id - base) as usize;
                if id + 1 == layout.end && id > layout.active_base && rows[index - 1].wrapped {
                    self.tail = Some(WrappedTail {
                        row: id,
                        matched: self.matcher.matched.clone(),
                    });
                }
                let row = &rows[index];
                if let Some(span) = self.matcher.scan_row(
                    query.as_bytes(),
                    id,
                    row,
                    viewport.cols,
                    &mut matches,
                    limit,
                ) {
                    self.first_omitted = Some(span);
                    self.done = true;
                    return Some((start..layout.end, matches));
                }
                self.next = id + 1;
                if !row.wrapped || self.next == last {
                    self.matcher.clear();
                    if self.next >= self.end {
                        self.done = true;
                        return Some((start..self.next, matches));
                    }
                }
            }
        }
        self.done = true;
        Some((start..layout.end, matches))
    }
}

#[derive(Debug)]
struct QueryMatcher {
    prefixes: Vec<usize>,
    matched: VecDeque<SelectionPoint>,
}

impl QueryMatcher {
    fn new(query: &[u8]) -> Self {
        let mut prefixes = vec![0; query.len()];
        let mut prefix = 0;
        for i in 1..query.len() {
            while prefix > 0 && query[i] != query[prefix] {
                prefix = prefixes[prefix - 1];
            }
            if query[i] == query[prefix] {
                prefix += 1;
            }
            prefixes[i] = prefix;
        }
        Self {
            prefixes,
            matched: VecDeque::new(),
        }
    }

    fn clear(&mut self) {
        self.matched.clear();
    }

    /// Return the first match that does not fit in the index.
    fn scan_row(
        &mut self,
        query: &[u8],
        id: u64,
        row: &Row,
        cols: u32,
        matches: &mut Vec<MatchSpan>,
        limit: usize,
    ) -> Option<MatchSpan> {
        let cells = searchable_cells(row, cols);
        for (col, cell) in cells.iter().enumerate() {
            // A match must cover a contiguous selection of visible text.
            if is_reserved_cell(row, col) {
                self.clear();
                continue;
            }
            for &byte in font41::drcs_cell_text(cell).as_bytes() {
                while !self.matched.is_empty() && byte != query[self.matched.len()] {
                    let remaining = self.prefixes[self.matched.len() - 1];
                    self.matched.drain(..self.matched.len() - remaining);
                }
                if byte != query[self.matched.len()] {
                    continue;
                }
                self.matched.push_back(SelectionPoint {
                    row: id,
                    col: col as u32,
                });
                if self.matched.len() == query.len() {
                    let start = self.matched[0];
                    let mut end_col = col;
                    while cells.get(end_col + 1).is_some_and(SmolStr::is_empty) {
                        end_col += 1;
                    }
                    let span = MatchSpan {
                        row: start.row,
                        start_col: start.col,
                        end_col: end_col as u32,
                        end_row: id,
                    };
                    if matches.len() == limit {
                        return Some(span);
                    }
                    matches.push(span);
                    self.clear();
                }
            }
        }
        None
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
    use crate::test_support::TestTerm;
    use crate::view::SearchAction;

    #[test]
    fn search_finds_exact_case_sensitive_matches() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"abc foo xyz FOO bar");
        term.open_search();
        assert!(term.search_active());
        term.update_search(SearchAction::Append("foo"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
        let matched = term.search.matches[0];
        assert_eq!((matched.start_col, matched.end_col), (4, 6));
        for col in 0..term.viewport().cols {
            assert_eq!(
                is_cell_match(&term.search, term.active(), term.viewport(), 0, col),
                (4..=6).contains(&col),
                "column {col}"
            );
        }
    }

    #[test]
    fn search_close_clears_state() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"hello");
        term.open_search();
        term.update_search(SearchAction::Append("hello"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
        term.update_search(SearchAction::Close);
        assert!(!term.search_active());
        assert!(term.search.matches.is_empty());
        assert!(term.search.query.is_empty());
    }

    #[test]
    fn closing_dense_search_releases_match_storage_and_keeps_the_selection() {
        let mut term = TestTerm::new(128, 4, 100, 16, 8);
        for _ in 0..64 {
            term.process(&[b'x'; 128]);
            term.process(b"\r\n");
        }
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 8192);
        assert!(!term.search.truncated());
        assert!(term.search.matches.capacity() >= 8192);

        term.update_search(SearchAction::Close);

        assert_eq!(term.search.matches.capacity(), 0);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("x")
        );
    }

    #[test]
    fn dense_search_limits_navigation_and_exposes_truncation() {
        let mut term = TestTerm::new(100, 4, 100, 16, 8);
        term.process(format!("{}\r\n", "x".repeat(100)).repeat(90).as_bytes());
        term.scroll_viewport_up(u32::MAX);
        term.open_search();
        term.update_search_with_deadline(SearchAction::Append("x"), Instant::now());
        term.update_search_with_deadline(SearchAction::Previous, Instant::now());
        assert!(term.search.results_pending());
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), MATCH_LIMIT);
        assert!(term.search.matches.capacity() <= MATCH_LIMIT);
        assert_eq!(term.search.active_idx, MATCH_LIMIT - 1);
        assert_eq!(term.search.matches.back().unwrap().end_col, 91);
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let bar = output.read().search.as_ref().unwrap();
        assert!(bar.truncated);
        assert_eq!(bar.match_count, MATCH_LIMIT);
        term.update_search(SearchAction::Next);
        assert_eq!(term.search.active_idx, 0);
        term.update_search(SearchAction::Append("y"));
        term.refresh_search_matches(None);
        assert!(!term.search.truncated());
        assert!(term.search.matches.is_empty());
    }

    #[test]
    fn archived_matches_lose_truncation_when_only_the_extra_hit_is_erased() {
        let mut term = TestTerm::new(128, 4, 64, 16, 8);
        term.process(format!("{}\r\n", "x".repeat(128)).repeat(64).as_bytes());
        term.process(b"\x1b]133;A\x07x");
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_matches(None);
        assert!(term.search.truncated());
        assert_eq!(term.search.matches.len(), MATCH_LIMIT);
        term.process(b"\r\x1b[2K");
        term.refresh_search_matches(None);
        assert!(!term.search.truncated());
        assert_eq!(term.search.matches.len(), MATCH_LIMIT);
        let mut reference = SearchState::new();
        open_search(&mut reference);
        let _ = search_append(&mut reference, term.active(), term.viewport(), "x");
        assert_eq!(term.search.matches, reference.matches);

        // Scrolling past the history limit can evict the archived hits too.
        term.process("\r\n".repeat(68).as_bytes());
        term.refresh_search_matches(None);
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert!(reference.matches.is_empty());
        assert_eq!(term.search.matches, reference.matches);
        assert!(!term.search.truncated());
    }

    #[test]
    fn inserting_matches_can_displace_an_unchanged_suffix() {
        let mut term = TestTerm::new(128, 6, 64, 16, 8);
        let line = format!("{}\r\n", "x".repeat(128));
        term.process(line.repeat(60).as_bytes());
        term.process(b"\r\n");
        term.process(line.repeat(4).as_bytes());
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), MATCH_LIMIT);
        assert!(!term.search.truncated());

        term.process(b"\x1b[1;1Hx");
        term.refresh_search_matches(None);
        assert!(!term.search.results_pending());
        assert!(term.search.truncated());
        assert_eq!(term.search.matches.len(), MATCH_LIMIT);
        assert_eq!(term.search.matches.back().unwrap().end_col, 126);
    }

    #[test]
    fn dense_search_refills_after_edits_and_eviction() {
        let mut term = TestTerm::new(100, 4, 80, 16, 8);
        term.process(format!("{}\r\n", "x".repeat(100)).repeat(83).as_bytes());
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_matches(None);
        assert!(term.search.truncated());
        for edit in [
            b"\x1b[4;1Hxxx".as_slice(),
            b"\x1b[1;1H\x1b[2K",
            b"\x1b[2;1H\x1b[2K",
            &[b'x'; 100],
            b"\x1b[4;1H\r\n",
        ] {
            term.process(edit);
            term.refresh_search_matches(Some(Instant::now()));
            term.refresh_search_matches(None);
            let mut reference = SearchState::new();
            open_search(&mut reference);
            let _ = search_append(&mut reference, term.active(), term.viewport(), "x");
            assert_eq!(term.search.matches, reference.matches);
            assert_eq!(term.search.truncated(), reference.truncated());
            assert!(term.search.matches.capacity() <= MATCH_LIMIT);
        }
        assert!(term.active.grid.total_popped > 0);
        assert!(!term.search.truncated());
    }

    #[test]
    fn synchronous_search_closes_with_an_absolute_selection_on_the_alternate_screen() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b[1U\x1b[Hneedle");
        let mut search = SearchState::new();
        open_search(&mut search);
        assert_eq!(
            search_append(&mut search, term.active(), term.viewport(), "needle"),
            0
        );

        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("needle"));
        term.refresh_search_matches(None);
        assert_eq!(search.matches, term.search.matches);
        assert_eq!(search.matches[0].row, 4);

        let mut selected = None;
        close_search(&mut search, &mut selected);
        assert!(!selected.as_ref().unwrap().rendered);
        assert_eq!(
            crate::selection::selection_text(selected.as_ref(), term.active()).as_deref(),
            Some("needle")
        );
    }

    #[test]
    fn search_navigation_wraps_around_in_both_directions() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"foo\r\nfoo\r\nfoo");
        term.open_search();
        term.update_search(SearchAction::Append("foo"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 3);
        assert_eq!(term.search.matches[term.search.active_idx].row, 0);
        for row in [1, 2, 0] {
            term.update_search(SearchAction::Next);
            assert_eq!(term.search.matches[term.search.active_idx].row, row);
        }
        for row in [2, 1, 0] {
            term.update_search(SearchAction::Previous);
            assert_eq!(term.search.matches[term.search.active_idx].row, row);
        }
    }

    #[test]
    fn search_backspace_trims_query_and_rescans() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"fox foxy fo");
        term.open_search();
        term.update_search(SearchAction::Append("foxy"));
        term.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
        term.update_search(SearchAction::Backspace);
        term.refresh_search_matches(None);
        assert_eq!(term.search.query, "fox");
        assert_eq!(term.search.matches.len(), 2);
    }

    #[test]
    fn find_matches_printed_spaces_but_not_trailing_padding() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"word\r\nword \r\n\x1b[44mword\x1b[K\x1b[0m");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("word "));
        term.inner.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 4,
            }]
        );
        term.inner.update_search(SearchAction::Append(" "));
        term.inner.refresh_search_matches(None);
        assert!(term.search.matches.is_empty());
    }

    #[test]
    fn hidden_cells_do_not_extend_search_or_line_selection_past_printed_text() {
        use crate::selection::SelectionMode;
        use crate::selection::selection_text;
        use crate::selection::start_document_selection;

        let mut term = TestTerm::new(9, 3, 100, 16, 8);
        term.process(b"\x1b#6ab\r\n\x1b#6ab \x1b[88;1;5;2;5$x");
        assert_eq!(term.cell_char(0, 4), 'X');
        assert_eq!(term.cell_char(1, 4), 'X');

        for (row, text) in [(0, "ab"), (1, "ab ")] {
            let selection =
                start_document_selection(term.active(), row, 0, SelectionMode::Line).unwrap();
            assert_eq!(
                selection_text(Some(&selection), term.active()).as_deref(),
                Some(text)
            );
        }
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("ab "));
        term.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 2,
            }]
        );
    }

    #[test]
    fn find_skips_reserved_cells_below_sized_text() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[2;3H  B");
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("  "));
        term.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 2,
                end_row: 1,
                end_col: 3,
            }]
        );
        for col in 0..4 {
            assert_eq!(
                is_cell_match(&term.search, term.active(), term.viewport(), 1, col),
                col >= 2,
            );
        }

        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("A"));
        term.refresh_search_matches(None);
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let snapshot = output.read();
        for (row, snapshot_row) in snapshot.rows[..2].iter().enumerate() {
            assert_eq!(&snapshot_row.active_match[..3], &[true, true, false]);
            for col in 0..3 {
                assert_eq!(
                    is_cell_match(
                        &term.search,
                        term.active(),
                        term.viewport(),
                        row as u32,
                        col
                    ),
                    snapshot_row.matched[col as usize]
                );
                assert_eq!(
                    is_cell_active_match(
                        &term.search,
                        term.active(),
                        term.viewport(),
                        row as u32,
                        col
                    ),
                    snapshot_row.active_match[col as usize]
                );
            }
        }
    }

    #[test]
    fn find_keeps_space_only_rows_searchable_after_resize_and_archiving() {
        let mut term = TestTerm::new(6, 4, 100, 16, 8);
        term.process(b"\x1b[3;1H  \x1b[H");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("  "));
        let expected = [MatchSpan {
            row: 2,
            start_col: 0,
            end_row: 2,
            end_col: 1,
        }];
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches, expected);
        term.resize(8, 4);
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches, expected);
        term.inner.update_search(SearchAction::Close);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("  ")
        );

        term.process(b"\x1b]133;A\x07prompt");
        assert_eq!(term.active.archive.blocks().len(), 1);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("  "));
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches, expected);
    }

    #[test]
    fn find_joins_soft_wraps_with_printed_spaces_but_skips_wide_wrap_padding() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process("abc x\r\nabc界".as_bytes());
        for (query, row, end_col) in [("c x", 0, 0), ("c界", 2, 1)] {
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append(query));
            term.inner.refresh_search_matches(None);
            assert_eq!(
                term.search.matches,
                [MatchSpan {
                    row,
                    start_col: 2,
                    end_row: row + 1,
                    end_col,
                }]
            );
        }
    }

    #[test]
    fn find_skips_padding_added_to_a_wrapped_page_row() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"\x1b[Vabc x");
        assert!(screen::page_memory_active(term.active()));
        term.resize(8, 4);

        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("c  "));
        term.inner.refresh_search_matches(None);
        assert!(term.search.matches.is_empty());

        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("c x"));
        term.inner.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 2,
                end_row: 1,
                end_col: 0,
            }]
        );
    }

    #[test]
    fn find_skips_virtual_image_rows_in_a_compact_block() {
        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07hit\x1b_Ga=T,f=32,s=1,v=1,r=3,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.active.grid.rows.len(), 1);
        assert_eq!(
            screen::active_block_rendered_rows_len_for_viewport(term.active(), term.viewport()),
            3
        );
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
        term.inner.update_search(SearchAction::Close);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("hit")
        );
        assert_eq!(term.active.grid.rows.len(), 1);
    }

    #[test]
    fn budgeted_scan_crosses_multiple_wraps_without_overlapping_matches() {
        let mut term = TestTerm::new(2, 8, 100, 16, 8);
        term.process(b"aaaaaaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("aaaaa"), Instant::now());
        assert!(term.search.results_pending());
        for _ in 0..3 {
            term.inner.refresh_search_matches(Some(Instant::now()));
            assert!(term.search.results_pending());
        }
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(!term.search.results_pending());
        assert_eq!(
            term.search.matches,
            [
                MatchSpan {
                    row: 0,
                    start_col: 0,
                    end_row: 2,
                    end_col: 0
                },
                MatchSpan {
                    row: 2,
                    start_col: 1,
                    end_row: 4,
                    end_col: 1
                },
            ]
        );
    }

    #[test]
    fn growing_wrapped_line_needs_only_two_row_budgets_per_append() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"aaaaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaaaaaa"));
        term.inner.refresh_search_matches(None);
        for _ in 0..64 {
            term.process(b"aaaa");
            for _ in 0..2 {
                term.inner.refresh_search_matches(Some(Instant::now()));
            }
            assert!(!term.search.scan_pending());
            let mut reference = SearchState {
                query: "aaaaaaa".into(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.search.matches, reference.matches);
        }
    }

    #[test]
    fn updating_a_continuation_refreshes_a_match_starting_above_it() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"abcdef");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("cde"));
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
        term.process(b"\x1b[2;1HZ");
        term.inner.refresh_search_matches(None);
        assert!(term.search.matches.is_empty());
        term.process(b"\x1b[2;1He");
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 1);
    }

    #[test]
    fn evicting_the_start_of_a_match_restarts_matching_on_the_retained_line() {
        let mut term = TestTerm::new(2, 3, 0, 16, 8);
        term.process(b"aaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaa"));
        term.inner.refresh_search_matches(None);
        assert_eq!(term.search.matches.len(), 2);
        term.process(b"\r\n");
        term.inner.refresh_search_matches(None);
        assert_eq!(term.active.grid.total_popped, 1);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 2,
                end_col: 0
            }]
        );
    }

    #[test]
    fn wrapped_eviction_and_append_skip_unchanged_history() {
        let mut term = TestTerm::new(4, 4, 128, 16, 8);
        term.process(b"aaaaaaaa\r\n");
        term.process("aaa\r\n".repeat(129).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaa"));
        term.inner.refresh_search_matches(None);
        let focus = term.search.matches[term.search.active_idx];
        assert!(focus.row > 2);

        term.process(b"aaa\r\n");
        assert_eq!(term.active.grid.total_popped, 1);
        // An expired deadline permits one row. Repair the retained half of
        // the first line and its successor, then the two live cursor rows.
        for _ in 0..3 {
            term.inner.refresh_search_matches(Some(Instant::now()));
            assert!(term.search.results_pending());
        }
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(!term.search.scan_pending());
        assert_eq!(term.search.matches[term.search.active_idx], focus);
        let mut reference = SearchState {
            query: "aaa".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.search.matches, reference.matches);
    }

    #[test]
    fn earlier_edit_preserves_unfinished_and_queued_search_ranges() {
        let mut term = TestTerm::new(8, 12, 0, 16, 8);
        term.process("aaa\r\n".repeat(11).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaa"));
        term.inner.refresh_search_matches(None);
        term.inner
            .search
            .matches
            .retain(|span| !matches!(span.row, 0 | 4..=6 | 10));
        term.inner.search.invalidate_rows(4..7);
        term.inner.search.invalidate_rows(10..11);
        term.inner.refresh_search_matches(Some(Instant::now()));
        term.inner.search.invalidate_rows(0..1);
        term.inner.refresh_search_matches(None);
        assert!(!term.search.scan_pending());
        assert_eq!(
            term.search
                .matches
                .iter()
                .map(|span| span.row)
                .collect::<Vec<_>>(),
            (0..11).collect::<Vec<_>>()
        );
    }

    #[test]
    fn recycling_discards_a_partial_wrapped_match_at_the_scan_cursor() {
        let mut term = TestTerm::new(2, 3, 0, 16, 8);
        term.process(b"aaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("aaa"), Instant::now());
        let scan = term.search.scan.as_ref().unwrap();
        assert_eq!(scan.next, 1);
        assert_eq!(scan.matcher.matched.len(), 2);

        term.process(b"\r\n");
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(term.search.matches.is_empty());
        term.inner.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 2,
                end_col: 0,
            }]
        );
    }

    #[test]
    fn find_does_not_join_hard_lines_or_command_blocks() {
        let mut term = TestTerm::new(4, 8, 100, 16, 8);
        term.process(b"abcd\r\nefghi\x1b[2K\x1b[2;1H\x1b]133;A\x07ijkl");
        assert_eq!(term.active.archive.blocks().len(), 1);
        let rows = &term.active.archive.blocks()[0].grid.rows;
        assert_eq!(rows.len(), 2);
        assert!(rows[1].wrapped);
        for query in ["de", "hi"] {
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append(query));
            term.inner.refresh_search_matches(None);
            assert!(term.search.matches.is_empty(), "{query}");
        }
    }

    #[test]
    fn minimum_width_accepts_text_and_searches_double_width_rows() {
        for width in [0, 1, 2] {
            let mut term = TestTerm::new(width, 2, 0, 16, 8);
            assert_eq!(term.inner.viewport().cols, width.max(1));
            term.process(b"\x1b#6Z");
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append("Z"));
            let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
            crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
            output.update();
            let snap = output.read();
            assert_eq!(snap.rows[0].cells[0], "Z");
            assert!(snap.rows[0].matched[0]);
            assert!(snap.rows[0].active_match[0]);
        }
    }

    #[test]
    fn live_search_retains_focus_as_rows_arrive_and_are_evicted() {
        let mut term = TestTerm::new(24, 4, 3, 16, 8);
        term.process(b"hit first\r\nhit second\r\nhit third\r\n");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.update_search(SearchAction::Next);
        let focus = term.search.matches[term.search.active_idx];
        assert_eq!(focus.row, 1);
        let (mut publisher, _) = crate::terminal_snapshot_buffer(&mut term.inner);
        for line in [b"hit fourth\r\n".as_slice(), b"\r\n", b"\r\n", b"\r\n"] {
            term.process(line);
            crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
            assert_eq!(term.search.matches[term.search.active_idx], focus);
        }
        assert_eq!(
            term.search
                .matches
                .iter()
                .map(|m| m.row)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        term.process(b"\r\n");
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            term.search
                .matches
                .iter()
                .map(|m| m.row)
                .collect::<Vec<_>>(),
            [2, 3]
        );
    }

    #[test]
    fn dense_matches_survive_recycling_and_interior_edits() {
        let mut term = TestTerm::new(8, 4, 8, 16, 8);
        term.process(b"aaaaaa\r\n");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aa"));
        for _ in 0..48 {
            term.process(b"aaaaaa\r\n");
            term.inner.refresh_search_matches(None);
        }
        for edit in [b"\x1b[2;1H\x1b[2K".as_slice(), b"aaaa", b"\x1b[2;1HaaXaaa"] {
            term.process(edit);
            term.inner.refresh_search_matches(None);
            let mut reference = SearchState {
                query: "aa".into(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.search.matches, reference.matches);
        }
    }

    #[test]
    fn budgeted_find_keeps_progress_while_full_scrollback_recycles() {
        let mut term = TestTerm::new(16, 4, 24, 16, 8);
        term.process("hit old\r\n".repeat(32).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        let mut previous_next = term.search.scan.as_ref().unwrap().next;
        let mut completed_while_recycling = false;
        for batch in 0..40 {
            let line = format!("\x1b[32mhit {batch}\x1b[0m\r\n");
            let previous_popped = term.active.grid.total_popped;
            term.process(line.as_bytes());
            assert_eq!(term.active.grid.total_popped, previous_popped + 1);
            for _ in 0..2 {
                term.inner.refresh_search_matches(Some(Instant::now()));
                if let Some(scan) = &term.search.scan {
                    if !completed_while_recycling {
                        assert!(scan.next > previous_next);
                    }
                    previous_next = scan.next;
                } else {
                    completed_while_recycling = true;
                    let mut reference = SearchState {
                        query: "hit".into(),
                        ..SearchState::default()
                    };
                    recompute_matches(&mut reference, term.active(), term.viewport());
                    assert_eq!(term.search.matches, reference.matches);
                }
                assert!(term.search.matches.len() < term.active.grid.rows.len());
                assert!(
                    term.search
                        .matches
                        .iter()
                        .all(|span| { span.row >= term.active.grid.total_popped as u64 })
                );
            }
        }
        assert!(completed_while_recycling);
    }

    #[test]
    fn budgeted_reflow_scan_resumes_without_duplicate_matches() {
        let mut term = TestTerm::new(24, 4, 128, 16, 8);
        term.process("hit first\r\n".repeat(60).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.resize(18, 5);
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(term.search.scan_pending());
        term.inner.refresh_search_matches(None);
        assert!(!term.search.scan_pending());
        assert_eq!(term.search.matches.len(), 60);

        let mut reference = SearchState {
            query: "hit".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.search.matches, reference.matches);
    }

    #[test]
    fn editing_a_pending_search_replaces_its_partial_results() {
        let mut term = TestTerm::new(24, 4, 128, 16, 8);
        term.process("hit one hit two\r\n".repeat(60).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        assert!(term.search.results_pending());
        assert_eq!(term.search.matches.len(), 2);

        term.update_search_with_deadline(SearchAction::Append(" two"), Instant::now());
        assert!(term.search.results_pending());
        assert_eq!(term.search.matches.len(), 1);
        assert_eq!(term.search.matches[0].start_col, 8);
        term.inner.refresh_search_matches(None);
        assert!(!term.search.results_pending());
        assert_eq!(term.search.matches.len(), 60);
        assert!(term.search.matches.iter().all(|span| span.start_col == 8));
    }

    #[test]
    fn partial_scan_hides_highlights_and_defers_navigation_from_the_focused_match() {
        let mut term = TestTerm::new(24, 4, 128, 16, 8);
        term.process("hit first\r\n".repeat(6).as_bytes());
        term.scroll_viewport_up(u32::MAX);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_matches(None);
        term.inner.update_search(SearchAction::Previous);
        term.inner.update_search(SearchAction::Previous);
        assert_eq!(term.search.matches[term.search.active_idx].row, 4);
        term.inner.search.invalidate();
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(term.search.results_pending());
        assert!(!is_absolute_cell_match(&term.search, 0, 0));
        assert!(!is_absolute_cell_active_match(&term.search, 0, 0));
        let offset = term.active.offset;
        term.update_search_with_deadline(SearchAction::Next, Instant::now());
        assert!(term.search.results_pending());
        assert_eq!(term.active.offset, offset);
        term.inner.refresh_search_matches(None);
        assert!(!term.search.results_pending());
        assert_eq!(term.search.matches.len(), 6);
        assert_eq!(term.search.matches[term.search.active_idx].row, 5);
        assert!(term.active.offset < offset);
    }

    #[test]
    fn cursor_row_overwrite_removes_the_focused_match() {
        let mut term = TestTerm::new(24, 4, 12, 16, 8);
        term.process(b"hit remaining\r\nhit focus");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_matches(None);
        term.inner.update_search(SearchAction::Next);
        assert_eq!(term.search.matches[term.search.active_idx].row, 1);
        term.process(b"\rnot");
        // A previous edit in the same batch can leave the first refresh
        // with more than the edited cursor row to scan.
        term.inner.search.invalidate_rows(0..4);
        term.inner.refresh_search_matches(Some(Instant::now()));
        assert!(term.search.results_pending());
        assert!(!is_absolute_cell_match(&term.search, 1, 0));
        term.inner.refresh_search_matches(None);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 0,
                end_col: 2,
                end_row: 0,
            }]
        );
        assert_eq!(term.search.active_idx, 0);
    }

    #[test]
    fn live_search_stays_in_sync_across_command_blocks_and_screen_switches() {
        let mut term = TestTerm::new(24, 4, 12, 16, 8);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        for output in [
            b"hit initial\r\n".as_slice(),
            b"\x1b]133;A\x07$ hit command\r\nhit result\r\n",
            b"\x1b]133;A\x07$ hit next\r\n",
            b"\x1b[?1049hHit alt\r\nhit alt",
            b"\x1b[?1049l",
            b"\x1b[3J",
        ] {
            term.process(output);
            term.inner.refresh_search_matches(None);
            let mut reference = SearchState {
                query: "hit".into(),
                on_alt_screen: term.on_alt_screen(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.search.matches, reference.matches, "{output:?}");
        }
    }

    #[test]
    fn budgeted_search_keeps_scanning_history_while_commands_finish() {
        let mut term = TestTerm::new(12, 4, 80, 16, 8);
        term.process("hit archive\r\n".repeat(32).as_bytes());
        term.process(b"\x1b]133;A\x07");
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        assert_eq!(term.search.matches.len(), 1);

        for count in 2..=17 {
            term.process(
                b"$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07hit new\r\n\x1b]133;D;0\x07\x1b]133;A\x07",
            );
            term.inner.refresh_search_matches(Some(Instant::now()));
            assert!(term.search.results_pending());
            assert_eq!(term.search.matches.len(), count);
        }
        assert_eq!(term.active.archive.blocks().len(), 17);

        term.inner.refresh_search_matches(None);
        assert!(!term.search.results_pending());
        let mut reference = SearchState {
            query: "hit".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.search.matches.len(), 48);
        assert_eq!(term.search.matches, reference.matches);
    }

    #[test]
    fn archiving_recycled_rows_replaces_matches_at_their_new_coordinates() {
        let mut term = TestTerm::new(4, 3, 8, 16, 8);
        term.process("junk\r\n".repeat(24).as_bytes());
        term.process(b"abcdef");
        let recycled = term.active.grid.total_popped;
        assert!(recycled > 0);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("cde"));
        term.inner.refresh_search_matches(None);
        let old = term.search.matches[0];
        assert_eq!(old.end_row, old.row + 1);

        term.process(b"\x1b]133;A\x07");
        term.inner.refresh_search_matches(None);
        let mut reference = SearchState {
            query: "cde".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.search.matches, reference.matches);
        assert_eq!(
            term.search.matches,
            [MatchSpan {
                row: old.row - recycled as u64,
                end_row: old.end_row - recycled as u64,
                ..old
            }]
        );
    }

    #[test]
    fn wrapped_print_run_updates_matches_above_its_starting_row_after_a_scroll() {
        let mut term = TestTerm::new(17, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b[2;4r\x1b[3;1H");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.process(b"hit hit hit hit hit hit hit hit hit hit hit hit");
        term.inner.refresh_search_matches(None);

        assert!(term.search.matches.iter().any(|span| span.row == 1));
    }

    #[test]
    fn wrapping_at_a_side_margin_updates_scrolled_rows_and_search_matches() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[3;4Hhit\x1b[3;8H");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        assert_eq!(term.search.matches[0].row, 2);
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let generation = output.read().rows[1].generation;

        term.process(b"XY");
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let snapshot = output.read();
        assert_ne!(snapshot.rows[1].generation, generation);
        assert_eq!(&snapshot.rows[1].cells[3..6], ["h", "i", "t"]);
        assert_eq!(term.search.matches[0].row, 1);
        assert_eq!(term.search.matches.len(), 1);
    }

    #[test]
    fn erasing_display_invalidates_a_match_in_the_preceding_history_row() {
        for erase in [b"\x1b[J".as_slice(), b"\x1b[2J"] {
            let mut term = TestTerm::new(4, 2, 10, 16, 8);
            term.process(b"ABCDE\x1b[1;2H\x1b[3X\x1b[2;1H\n\x1b[1;1H");
            assert!(term.active.grid.rows[0].wrapped);
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append("A "));
            assert_eq!(term.search.matches.len(), 1);
            assert_eq!(term.search.matches[0].row, 0);

            term.process(erase);
            assert!(!term.active.grid.rows[0].wrapped);
            term.inner.refresh_search_matches(None);
            assert!(term.search.matches.is_empty(), "{erase:?}");
        }
    }

    #[test]
    fn match_contains_is_inclusive() {
        let m = MatchSpan {
            row: 3,
            start_col: 4,
            end_col: 6,
            end_row: 3,
        };
        assert!(!m.contains(3, 3));
        assert!(m.contains(3, 4));
        assert!(m.contains(3, 5));
        assert!(m.contains(3, 6));
        assert!(!m.contains(3, 7));
        assert!(!m.contains(2, 5));
    }
}
