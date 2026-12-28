//! Search-in-scrollback state.
//!
//! Matches use document row IDs, including completed command blocks.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use smol_str::SmolStr;
use utils41::Instant;

use super::MAX_SELECTION_BASELINE_BYTES;
use super::editable_selection_rows;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::regex_scan::CompiledRegex;
use super::regex_scan::RegexLineScanner;
use super::regex_scan::RegexLineStep;
use super::reserve_bounded;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;
use crate::screen::RenderedLayout;

// 192 KiB of retained spans and at most as much scratch space for a wide row.
const MATCH_LIMIT: usize = 8192;
const MATCH_BATCH: usize = 1024;

/// Matching mode for scrollback search.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Literal,
    Regex,
}

/// Result state of an active scrollback search for rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchResults {
    /// Query is empty; no search is running.
    Empty,
    /// Incremental scan is still in progress.
    Pending,
    /// Regex pattern failed to compile or exceeded size limits.
    InvalidRegex,
    /// Scan finished with zero matches.
    NoMatch,
    /// Regex search exceeded its work budget before finding any matches.
    Incomplete,
    /// Scan finished with at least one match.
    Matches {
        /// Zero-based index of the focused match (`< count`).
        active_idx: usize,
        /// Number of retained matches (`>= 1`).
        count: usize,
        /// True when more matches may exist (hit match limit or work budget).
        truncated: bool,
    },
}

#[derive(Debug, Default)]
enum CompiledQuery {
    #[default]
    Empty,
    Literal,
    Regex(Box<CompiledRegex>),
    InvalidRegex,
}

fn compile_query(
    query: &str,
    mode: SearchMode,
) -> CompiledQuery {
    if query.is_empty() {
        return CompiledQuery::Empty;
    }
    match mode {
        SearchMode::Literal => CompiledQuery::Literal,
        SearchMode::Regex => CompiledRegex::compile(query)
            .map_or(CompiledQuery::InvalidRegex, |re| {
                CompiledQuery::Regex(Box::new(re))
            }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OmittedMatch {
    pub(crate) span: MatchSpan,
    // Inclusive start row and exclusive end row of the logical line containing
    // `span`. Edits strictly before `line_start` only need to repair the
    // retained prefix unless they change match count or wrap into `line_start`.
    pub(crate) line_start: u64,
    pub(crate) line_end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirtyRows {
    /// Rows to rescan, including the successor of each edit so breaking a soft
    /// wrap also repairs matches that ended on the following line.
    scan: Range<u64>,
    /// Exclusive upper bound of rows actually edited in this range. Rows in
    /// `edited_end..scan.end` are only included as wrap successors.
    edited_end: u64,
}

impl DirtyRows {
    fn from_edit(rows: Range<u64>) -> Self {
        Self {
            scan: rows.start..rows.end.saturating_add(1),
            edited_end: rows.end,
        }
    }

    fn from_scan(rows: Range<u64>) -> Self {
        Self {
            edited_end: rows.end,
            scan: rows,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BudgetOrigin {
    /// Inclusive start and exclusive end of archived rows before the stopped
    /// line that contributed work to the exhausted budget.
    archived: Option<(u64, u64)>,
    /// Inclusive start and exclusive end of active-grid rows before the
    /// stopped line that contributed work to the exhausted budget.
    active: Option<(u64, u64)>,
}

impl BudgetOrigin {
    pub(crate) fn record_archived(
        &mut self,
        line_start: u64,
        line_end: u64,
    ) {
        self.archived = Some(match self.archived {
            Some((start, end)) => (start.min(line_start), end.max(line_end)),
            None => (line_start, line_end),
        });
    }

    pub(crate) fn record_active(
        &mut self,
        line_start: u64,
        line_end: u64,
    ) {
        self.active = Some(match self.active {
            Some((start, end)) => (start.min(line_start), end.max(line_end)),
            None => (line_start, line_end),
        });
    }

    pub(crate) fn before(
        self,
        line_start: u64,
    ) -> Self {
        let clamp = |range: Option<(u64, u64)>| {
            let (start, end) = range?;
            (start < line_start).then_some((start, end.min(line_start)))
        };
        Self {
            archived: clamp(self.archived),
            active: clamp(self.active),
        }
    }

    fn is_evicted(
        self,
        layout: &SearchLayout,
    ) -> bool {
        let archived_evicted = self
            .archived
            .is_some_and(|(start, _)| start < layout.first || start >= layout.active_start);
        let active_evicted = self.active.is_some_and(|(start, _)| {
            start < layout.first
                || (layout.active_start..layout.active_base).contains(&start)
                || start >= layout.end
        });
        archived_evicted || active_evicted
    }

    fn is_edited(
        self,
        dirty_rows: &VecDeque<DirtyRows>,
        screen: &Screen,
        layout: &SearchLayout,
    ) -> bool {
        let touches = |start: u64, end: u64| {
            dirty_rows
                .iter()
                .any(|range| range.edited_end > start && range.scan.start < end)
                || (dirty_rows.iter().any(|range| range.scan.end > start)
                    && previous_row_wraps_into(screen, layout, start))
        };
        self.archived
            .is_some_and(|(start, end)| touches(start, end))
            || self.active.is_some_and(|(start, end)| touches(start, end))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IncompleteStop {
    pub(crate) line_start: u64,
    pub(crate) line_end: u64,
    pub(crate) prior_work: BudgetOrigin,
}

impl IncompleteStop {
    fn is_evicted(
        self,
        layout: &SearchLayout,
    ) -> bool {
        self.line_start < layout.first
            || (layout.active_start..layout.active_base).contains(&self.line_start)
            || self.line_end > layout.end
            || self.prior_work.is_evicted(layout)
    }
}

impl OmittedMatch {
    fn is_evicted(
        self,
        layout: &SearchLayout,
    ) -> bool {
        self.line_start < layout.first
            || (layout.active_start..layout.active_base).contains(&self.line_start)
            || self.line_end > layout.end
    }
}

pub(crate) fn scan_deadline() -> Instant {
    Instant::now() + Duration::from_millis(1)
}

/// A single match span, inclusive on both ends, in terminal columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchSpan {
    /// Document row where the match starts.
    pub row: u64,
    /// Inclusive start column.
    pub start_col: u32,
    /// Inclusive end column.
    pub end_col: u32,
    pub end_row: u64,
}

impl MatchSpan {
    /// Whether this span covers the given document cell.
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
    mode: SearchMode,
    query: String,
    compiled: CompiledQuery,
    matches: VecDeque<MatchSpan>,
    first_omitted: Option<OmittedMatch>,
    incomplete_from: Option<IncompleteStop>,
    active_idx: usize,
    on_alt_screen: bool,
    // Stable document coordinates let appended output keep its old matches.
    // Keep the eviction repair separate from edits at the live bottom.
    // Ranges are ordered and non-overlapping, tracking edited rows separately
    // from their wrap-successor row.
    dirty_rows: VecDeque<DirtyRows>,
    restart: bool,
    // A reflow can invalidate the entire index. Continue rebuilding it in
    // later snapshots rather than holding the terminal lock for a full scan.
    scan: Option<SearchScan>,
    // Only the last row is likely to grow between successive snapshots.
    tail: Option<WrappedTail>,
    scan_focus: Option<MatchSpan>,
    first_row: u64,
    active_base: u64,
    end_row: u64,
    results_pending: bool,
    pending_steps: isize,
    scroll_after_edit: bool,
}

impl SearchState {
    /// Whether the search bar is open and consuming keyboard input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Active matching mode (literal substring or regular expression).
    pub fn mode(&self) -> SearchMode {
        self.mode
    }

    /// Typed query. An empty query produces no matches.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Current result state for rendering the search bar.
    pub fn results(&self) -> SearchResults {
        if matches!(self.compiled, CompiledQuery::InvalidRegex) {
            return SearchResults::InvalidRegex;
        }
        if self.query.is_empty() {
            return SearchResults::Empty;
        }
        if self.results_pending {
            return SearchResults::Pending;
        }
        if self.matches.is_empty() {
            return if self.incomplete_from.is_some() {
                SearchResults::Incomplete
            } else {
                SearchResults::NoMatch
            };
        }
        SearchResults::Matches {
            active_idx: self.active_idx,
            count: self.matches.len(),
            truncated: self.truncated(),
        }
    }

    /// The first 8192 matches in document order, or fewer while scanning.
    pub fn matches(&self) -> &VecDeque<MatchSpan> {
        &self.matches
    }

    /// Index of the focused match. Ignore this value when `matches` is empty.
    pub fn active_index(&self) -> usize {
        self.active_idx
    }

    /// Whether further matches may have been omitted due to the match limit or
    /// regex work budget.
    pub fn truncated(&self) -> bool {
        self.first_omitted.is_some() || self.incomplete_from.is_some()
    }

    /// Create an inactive empty search state.
    pub fn new() -> Self {
        Self::default()
    }

    fn can_match(&self) -> bool {
        matches!(
            self.compiled,
            CompiledQuery::Literal | CompiledQuery::Regex(_)
        )
    }

    pub(crate) fn invalidate(&mut self) {
        self.restart = self.active && self.can_match();
    }

    pub(crate) fn invalidate_rows(
        &mut self,
        rows: Range<u64>,
    ) {
        if !rows.is_empty() && self.active && self.can_match() && !self.restart {
            // Changing a wrap can also change matches on the following line.
            self.queue_dirty(DirtyRows::from_edit(rows));
        }
    }

    pub(crate) fn invalidate_unwrapped_rows(
        &mut self,
        rows: Range<u64>,
    ) {
        if !rows.is_empty() && self.active && self.can_match() && !self.restart {
            // The edit stayed on an unwrapped row and did not change its wrap
            // boundary, so the following hard line does not need rescanning.
            self.queue_dirty(DirtyRows::from_scan(rows));
        }
    }

    fn queue_rows(
        &mut self,
        rows: Range<u64>,
    ) {
        if !rows.is_empty() {
            self.queue_dirty(DirtyRows::from_scan(rows));
        }
    }

    fn queue_dirty(
        &mut self,
        mut rows: DirtyRows,
    ) {
        let first = self.dirty_rows.partition_point(|dirty| {
            dirty.scan.end < rows.scan.start
                || (dirty.scan.end == rows.scan.start && dirty.edited_end < rows.scan.start)
        });
        let end = self.dirty_rows.partition_point(|dirty| {
            dirty.scan.start < rows.scan.end
                || (dirty.scan.start == rows.scan.end && rows.edited_end == rows.scan.end)
        });
        if first == end {
            self.dirty_rows.insert(first, rows);
            return;
        }
        rows.scan.start = rows.scan.start.min(self.dirty_rows[first].scan.start);
        rows.scan.end = rows.scan.end.max(self.dirty_rows[end - 1].scan.end);
        rows.edited_end = rows
            .edited_end
            .max(self.dirty_rows[end - 1].edited_end)
            .min(rows.scan.end);
        self.dirty_rows[first] = rows;
        self.dirty_rows.drain(first + 1..end);
    }

    fn discard_before(
        &mut self,
        row: u64,
    ) {
        while let Some(rows) = self.dirty_rows.front_mut() {
            if rows.scan.end > row {
                rows.scan.start = rows.scan.start.max(row);
                rows.edited_end = rows.edited_end.max(rows.scan.start);
                break;
            }
            self.dirty_rows.pop_front();
        }
    }

    fn discard_range(
        &mut self,
        covered: Range<u64>,
    ) {
        let mut idx = self
            .dirty_rows
            .partition_point(|dirty| dirty.scan.end <= covered.start);
        while let Some(dirty) = self.dirty_rows.get_mut(idx) {
            if dirty.scan.start >= covered.end {
                break;
            }
            if dirty.scan.start < covered.start && dirty.scan.end > covered.end {
                let tail_edited = dirty.edited_end.max(covered.end);
                let tail = DirtyRows {
                    scan: covered.end..dirty.scan.end,
                    edited_end: tail_edited,
                };
                dirty.scan.end = covered.start;
                dirty.edited_end = dirty.edited_end.min(covered.start);
                self.dirty_rows.insert(idx + 1, tail);
                break;
            }
            if dirty.scan.start < covered.start {
                dirty.scan.end = covered.start;
                dirty.edited_end = dirty.edited_end.min(covered.start);
                idx += 1;
            } else if dirty.scan.end > covered.end {
                dirty.scan.start = covered.end;
                dirty.edited_end = dirty.edited_end.max(covered.end);
                break;
            } else {
                self.dirty_rows.remove(idx);
            }
        }
    }

    fn prepare_scan(
        &mut self,
        screen: &Screen,
        layout: &SearchLayout,
    ) {
        self.discard_before(layout.first);
        let mut trimmed_tail = false;
        while self
            .dirty_rows
            .back()
            .is_some_and(|rows| rows.scan.start >= layout.end)
        {
            self.dirty_rows.pop_back();
            trimmed_tail = true;
        }
        if trimmed_tail
            && layout.end > layout.active_base
            && active_row_wraps(screen, layout, layout.end - 1)
        {
            // An erased continuation row can disappear from the rendered layout
            // before the next snapshot. Requeue its wrapped predecessor so the
            // shortened logical line is rescanned.
            self.queue_rows((layout.end - 1)..layout.end);
        }
        if self.dirty_rows.is_empty() {
            return;
        }
        if let Some(scan) = &mut self.scan {
            let first = self
                .dirty_rows
                .partition_point(|range| range.scan.start < scan.next);
            let can_defer_earlier = first > 0
                && scan.has_in_progress_regex_line()
                && self.dirty_rows[first - 1].edited_end <= scan.next
                && !previous_row_wraps_into(screen, layout, scan.next);
            if first == 0 || can_defer_earlier {
                let touched_end = scan.active_line_touched_end();
                let mut invalidated = false;
                while let Some(range) = self.dirty_rows.get(first) {
                    let hits_active_line = touched_end.is_some_and(|end| range.scan.start < end);
                    if !hits_active_line && range.scan.start > scan.end {
                        break;
                    }
                    invalidated |= hits_active_line;
                    scan.end = scan.end.max(range.scan.end.min(layout.end));
                    self.dirty_rows.remove(first);
                }
                if invalidated {
                    scan.clear_active_line();
                }
                return;
            }
            // An earlier edit can invalidate the partial match. Resume from
            // the next unscanned row, even past the requested end if the
            // scan was still following a wrapped line.
            let remaining = scan.next..scan.end.max(scan.next.saturating_add(1));
            self.queue_rows(remaining);
        }
        let rows = self.dirty_rows.pop_front().unwrap().scan;
        let mut scan = SearchScan::new(
            &self.query,
            self.mode,
            rows.start..rows.end.min(layout.end),
            true,
        );
        if let Some(tail) = self.tail.take()
            && tail.row == rows.start
            && rows.start > layout.active_base
            && let ScanEngine::Literal(matcher) = &mut scan.engine
        {
            matcher.matched = tail.matched;
            matcher.line_start = Some(tail.line_start.max(layout.active_base));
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
        screen: &Screen,
        layout: &SearchLayout,
    ) {
        if let Some(omitted) = self.first_omitted {
            // Later edits cannot change the retained prefix. Eviction can
            // remove the first omitted match even when all retained hits are
            // archived.
            self.dirty_rows.truncate(
                self.dirty_rows
                    .partition_point(|range| range.scan.start < omitted.line_end),
            );
            let evicted = omitted.is_evicted(layout);
            let touches_omitted_line = self.dirty_rows.iter().any(|range| {
                range.edited_end > omitted.line_start && range.scan.start < omitted.line_end
            }) || (self
                .dirty_rows
                .iter()
                .any(|range| range.scan.end > omitted.line_start)
                && previous_row_wraps_into(screen, layout, omitted.line_start));
            if self.matches.len() == MATCH_LIMIT && !evicted && !touches_omitted_line {
                // Earlier edits do not touch the omitted line; scan only those
                // ranges before deciding whether the retained prefix changed.
                for range in &mut self.dirty_rows {
                    range.scan.end = range.scan.end.min(omitted.line_start);
                    range.edited_end = range.edited_end.min(range.scan.end);
                }
                self.dirty_rows.retain(|range| !range.scan.is_empty());
                return;
            }
            self.first_omitted = None;
            let tail_start = if touches_omitted_line {
                self.dirty_rows
                    .iter()
                    .find(|range| range.edited_end > omitted.line_start)
                    .map_or(omitted.line_start, |range| {
                        range.scan.start.min(omitted.line_start)
                    })
            } else {
                omitted.line_start
            };
            self.dirty_rows.truncate(
                self.dirty_rows
                    .partition_point(|range| range.scan.start < tail_start),
            );
            if tail_start < layout.end {
                self.queue_rows(tail_start..layout.end);
            }
            return;
        }
        let Some(stop) = self.incomplete_from else {
            return;
        };
        self.dirty_rows.truncate(
            self.dirty_rows
                .partition_point(|range| range.scan.start < stop.line_end),
        );
        // Evicting or editing either the stopped line or earlier rows that
        // contributed to the exhausted cumulative regex budget lets the
        // remainder retry.
        let evicted = stop.is_evicted(layout);
        let touches_stopped_line =
            self.dirty_rows.iter().any(|range| {
                range.edited_end > stop.line_start && range.scan.start < stop.line_end
            }) || (self
                .dirty_rows
                .iter()
                .any(|range| range.scan.end > stop.line_start)
                && previous_row_wraps_into(screen, layout, stop.line_start));
        let touches_prior_budget = stop.prior_work.is_edited(&self.dirty_rows, screen, layout);
        if !evicted && !touches_stopped_line && !touches_prior_budget {
            for range in &mut self.dirty_rows {
                range.scan.end = range.scan.end.min(stop.line_start);
                range.edited_end = range.edited_end.min(range.scan.end);
            }
            self.dirty_rows.retain(|range| !range.scan.is_empty());
            return;
        }
        self.incomplete_from = None;
        let tail_start = if touches_stopped_line {
            self.dirty_rows
                .iter()
                .find(|range| range.edited_end > stop.line_start)
                .map_or(stop.line_start, |range| {
                    range.scan.start.min(stop.line_start)
                })
        } else {
            stop.line_start
        };
        self.dirty_rows.truncate(
            self.dirty_rows
                .partition_point(|range| range.scan.start < tail_start),
        );
        if !touches_stopped_line {
            for range in &mut self.dirty_rows {
                range.scan.end = range.scan.end.min(tail_start);
                range.edited_end = range.edited_end.min(range.scan.end);
            }
            self.dirty_rows.retain(|range| !range.scan.is_empty());
            if tail_start < layout.end {
                // Keep the retried tail as its own scan range so an unrelated
                // adjacent edit above `tail_start` does not keep re-attaching
                // itself to a single-line budget stop.
                self.dirty_rows
                    .push_back(DirtyRows::from_scan(tail_start..layout.end));
            }
        } else if tail_start < layout.end {
            self.queue_rows(tail_start..layout.end);
        }
    }

    pub(crate) fn refresh_if_dirty(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
        rendered: RenderedLayout,
        deadline: Option<Instant>,
    ) -> bool {
        let screen_changed = self.on_alt_screen != screen.is_alternate();
        self.on_alt_screen = screen.is_alternate();
        if !self.active || !self.can_match() {
            return false;
        }
        let layout = SearchLayout::from_layout(screen, rendered);
        let bounds_changed = layout.first != self.first_row
            || layout.active_base != self.active_base
            || layout.end != self.end_row;
        let truncated_evicted = self
            .first_omitted
            .is_some_and(|omitted| omitted.is_evicted(&layout))
            || self
                .incomplete_from
                .is_some_and(|stop| stop.is_evicted(&layout));
        if !(screen_changed
            || self.restart
            || self.scan_pending()
            || bounds_changed
            || truncated_evicted)
        {
            return false;
        }
        let old_idx = self.active_idx;
        let was_truncated = self.truncated();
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
        let previous_end = self.end_row;
        self.first_row = layout.first;
        self.active_base = layout.active_base;
        self.end_row = layout.end;
        if !screen_changed && !self.restart {
            if layout.end > previous_end {
                // Growing the rendered extent can reveal stored wrapped blank
                // rows and extend a previously wrapped tail line.
                let start = if previous_end > layout.active_base
                    && active_row_wraps(screen, &layout, previous_end - 1)
                {
                    previous_end - 1
                } else {
                    previous_end
                };
                self.queue_rows(start..layout.end);
            } else if layout.end < previous_end
                && layout.end > layout.active_base
                && active_row_wraps(screen, &layout, layout.end - 1)
            {
                // Shrinking the rendered extent past a wrapped row shortens
                // that logical line even when no cells were edited.
                self.queue_rows((layout.end - 1)..layout.end);
            }
        }
        if screen_changed || self.restart || cut_wrapped_line {
            self.tail = None;
        }
        if screen_changed || self.restart {
            self.restart = false;
            self.first_omitted = None;
            self.incomplete_from = None;
            changed |= !self.matches.is_empty();
            self.matches.clear();
            self.dirty_rows.clear();
            self.scan = Some(SearchScan::new(
                &self.query,
                self.mode,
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
            let partial = self
                .scan
                .as_ref()
                .is_some_and(|scan| scan.has_partial_match_before(layout.active_base));
            // In regex mode, removing the start of a wrapped line changes the
            // start of the retained line, which can affect anchors such as `^`
            // and `\b` even when no match crossed the evicted row.
            if crossing || partial || self.mode == SearchMode::Regex {
                self.invalidate_rows(layout.active_base..layout.active_base + 1);
            }
        }
        changed |= replace_matches(&mut self.matches, layout.end..u64::MAX, Vec::new());
        self.repair_truncated_prefix(screen, &layout);
        loop {
            self.prepare_scan(screen, &layout);
            let Some(scan) = &mut self.scan else {
                break;
            };
            let Some((rows, matches)) = scan.advance(
                &self.query,
                &self.compiled,
                screen,
                viewport,
                &layout,
                &self.matches,
                deadline,
            ) else {
                break;
            };
            let scanned = rows.clone();
            let end = rows.end;
            let prefix = self
                .matches
                .partition_point(|span| span.end_row < rows.start);
            let suffix = self.matches.partition_point(|span| span.end_row < end);
            let crossed_truncated = self
                .first_omitted
                .is_some_and(|omitted| end > omitted.line_start)
                || self
                    .incomplete_from
                    .is_some_and(|stop| end > stop.line_start);
            if prefix + matches.len() + (self.matches.len() - suffix) > MATCH_LIMIT
                || crossed_truncated
            {
                // New hits displaced the old suffix or a wrap crossed into the
                // truncated tail. Continue scanning in order so no stale
                // truncation marker survives.
                self.matches.truncate(suffix);
                self.first_omitted = None;
                self.incomplete_from = None;
                scan.end = layout.end;
                scan.done = end >= layout.end;
                changed = true;
            }
            changed |= replace_matches(&mut self.matches, rows, matches);
            if let Some(span) = scan.first_omitted {
                self.first_omitted = Some(span);
                self.incomplete_from = None;
                self.scan = None;
                self.tail = None;
                self.discard_range(scanned);
                self.repair_truncated_prefix(screen, &layout);
                if self.dirty_rows.is_empty() || deadline.is_some_and(|time| Instant::now() >= time)
                {
                    break;
                }
                continue;
            }
            if let Some(stop) = scan.incomplete_from {
                self.incomplete_from = Some(stop);
                self.scan = None;
                self.tail = None;
                self.discard_range(scanned);
                self.repair_truncated_prefix(screen, &layout);
                if self.dirty_rows.is_empty() || deadline.is_some_and(|time| Instant::now() >= time)
                {
                    break;
                }
                continue;
            }
            let done = scan.done;
            if done {
                self.tail = scan.tail.take();
                self.scan = None;
            }
            // Following a wrapped line can cover later queued edits too, while
            // keeping any earlier edits deferred during an active regex line.
            self.discard_range(scanned);
            if self.first_omitted.is_some() && self.matches.len() < MATCH_LIMIT {
                self.repair_truncated_prefix(screen, &layout);
            }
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
                .unwrap_or_else(|| first_match_at_viewport(self, rendered))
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
            origin: anchor,
        });
    }
    search.active = false;
    search.mode = SearchMode::Literal;
    search.query = String::new();
    search.compiled = CompiledQuery::Empty;
    search.matches = VecDeque::new();
    search.dirty_rows = VecDeque::new();
    search.active_idx = 0;
    reset_scan(search);
}

/// Original searchable cells for mutable rows of a search-promoted selection.
/// Copy text alone does not distinguish reserved cells or a hard line break
/// from a soft wrap. Stored in a bounded, length-prefixed byte buffer so large
/// regex matches stay compact and responsive on close.
#[derive(Debug, Default)]
pub(crate) struct SearchSelectionCells {
    data: Vec<u8>,
    rows: HashMap<u64, Range<usize>>,
    /// Editable rows of the search selection that did not fit within the byte
    /// budget.
    uncaptured_rows: Option<std::ops::RangeInclusive<u64>>,
}

impl SearchSelectionCells {
    pub(crate) fn capture(
        selection: &Selection,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let (start, end) = selection.ordered();
        selected_search_row(screen, start.row, start, end, viewport.cols)?;
        if end.row != start.row {
            selected_search_row(screen, end.row, start, end, viewport.cols)?;
        }
        let mut cells = Self::default();
        let Some(editable) = editable_selection_rows(screen, viewport, selection) else {
            return Some(cells);
        };
        let editable_start = *editable.start();
        for id in editable.rev() {
            let selected = selected_search_row(screen, id, start, end, viewport.cols)?;
            let row_bytes = encoded_search_cells_len(selected);
            if cells.data.len().saturating_add(row_bytes) > MAX_SELECTION_BASELINE_BYTES {
                cells.uncaptured_rows = Some(editable_start..=id);
                break;
            }
            reserve_bounded(
                cells.data.len(),
                cells.data.capacity(),
                row_bytes,
                MAX_SELECTION_BASELINE_BYTES,
                |additional| cells.data.reserve_exact(additional),
            );
            let offset = cells.data.len();
            encode_search_cells(selected, &mut cells.data);
            cells.rows.insert(id, offset..cells.data.len());
        }
        Some(cells)
    }

    pub(crate) fn rebase_rows(
        &mut self,
        from: u64,
        subtract: u64,
    ) {
        if subtract != 0 {
            self.rows = self
                .rows
                .drain()
                .map(|(row, range)| {
                    let row = if row >= from { row - subtract } else { row };
                    (row, range)
                })
                .collect();
            if let Some(uncaptured) = self.uncaptured_rows.take() {
                let start = if *uncaptured.start() >= from {
                    *uncaptured.start() - subtract
                } else {
                    *uncaptured.start()
                };
                let end = if *uncaptured.end() >= from {
                    *uncaptured.end() - subtract
                } else {
                    *uncaptured.end()
                };
                self.uncaptured_rows = Some(start..=end);
            }
        }
    }

    pub(crate) fn uncaptured_rows(&self) -> Option<&std::ops::RangeInclusive<u64>> {
        self.uncaptured_rows.as_ref()
    }

    pub(crate) fn contains_row(
        &self,
        row: u64,
    ) -> bool {
        self.rows.contains_key(&row)
    }

    pub(crate) fn matches_row(
        &self,
        selection: &Selection,
        screen: &Screen,
        cols: u32,
        id: u64,
        scratch: &mut Vec<u8>,
    ) -> bool {
        let Some(range) = self.rows.get(&id) else {
            return false;
        };
        let (start, end) = selection.ordered();
        let Some(selected) = selected_search_row(screen, id, start, end, cols) else {
            return false;
        };
        scratch.clear();
        encode_search_cells(selected, scratch);
        self.data[range.clone()] == scratch[..]
    }

    #[cfg(test)]
    pub(crate) fn retained_capacity(&self) -> usize {
        self.data.capacity()
    }
}

fn encoded_search_cells_len(cells: &[SmolStr]) -> usize {
    let mut total = 0usize;
    for cell in cells {
        let mut len = cell.len();
        let mut prefix_bytes = 1usize;
        while len >= 0x80 {
            len >>= 7;
            prefix_bytes += 1;
        }
        total = total
            .saturating_add(prefix_bytes)
            .saturating_add(cell.len());
    }
    total
}

fn encode_search_cells(
    cells: &[SmolStr],
    out: &mut Vec<u8>,
) {
    for cell in cells {
        let mut len = cell.len();
        loop {
            let byte = (len & 0x7f) as u8;
            len >>= 7;
            if len == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out.extend_from_slice(cell.as_bytes());
    }
}

fn selected_search_row(
    screen: &Screen,
    id: u64,
    start: SelectionPoint,
    end: SelectionPoint,
    cols: u32,
) -> Option<&[SmolStr]> {
    let row = super::document::rendered_row_ref(screen, id)?;
    if id < end.row && !row.wrapped {
        return None;
    }
    let cells = searchable_cells(row, cols);
    let from = if id == start.row {
        start.col as usize
    } else {
        0
    };
    let to = if id == end.row {
        end.col as usize + 1
    } else {
        cells.len()
    };
    let selected = cells.get(from..to)?;
    (!(from..to).any(|col| is_reserved_cell(row, col))).then_some(selected)
}

/// Open search in literal mode and reset any prior query/matches.
pub fn open_search(search: &mut SearchState) {
    open_search_with_mode(search, SearchMode::Literal);
}

/// Open search in the given mode and reset any prior query/matches.
pub fn open_search_with_mode(
    search: &mut SearchState,
    mode: SearchMode,
) {
    search.active = true;
    search.mode = mode;
    search.query.clear();
    search.compiled = CompiledQuery::Empty;
    search.matches.clear();
    search.active_idx = 0;
    reset_scan(search);
}

pub(crate) fn toggle_regex(search: &mut SearchState) {
    if !search.active {
        return;
    }
    search.mode = match search.mode {
        SearchMode::Literal => SearchMode::Regex,
        SearchMode::Regex => SearchMode::Literal,
    };
    recompile_and_reset(search);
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
#[cfg(test)]
fn search_append(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    s: &str,
) -> u32 {
    if !search.active {
        return offset;
    }
    search.query.push_str(s);
    refresh_search(search, screen, viewport, offset)
}

pub(crate) fn step_search(
    search: &mut SearchState,
    layout: RenderedLayout,
    offset: u32,
    steps: isize,
) -> u32 {
    if search.results_pending {
        search.pending_steps = search.pending_steps.saturating_add(steps);
        return offset;
    }
    if !search.active || search.matches.is_empty() {
        return offset;
    }
    let index = search.active_idx as i128 + steps as i128;
    search.active_idx = index.rem_euclid(search.matches.len() as i128) as usize;
    scroll_to_active_match(search, layout, offset)
}

pub(crate) fn apply_pending_navigation(
    search: &mut SearchState,
    layout: RenderedLayout,
    offset: u32,
) -> Option<u32> {
    if search.results_pending {
        return None;
    }
    let steps = std::mem::take(&mut search.pending_steps);
    let scroll = std::mem::take(&mut search.scroll_after_edit);
    (scroll || steps != 0).then(|| step_search(search, layout, offset, steps))
}

pub(crate) fn edit_query(
    search: &mut SearchState,
    edit: impl FnOnce(&mut String),
) {
    if !search.active {
        return;
    }
    edit(&mut search.query);
    recompile_and_reset(search);
}

fn recompile_and_reset(search: &mut SearchState) {
    reset_scan(search);
    search.matches.clear();
    search.active_idx = 0;
    search.compiled = compile_query(&search.query, search.mode);
    search.invalidate();
    search.scroll_after_edit = search.can_match();
}

/// Whether a viewport cell belongs to any search match.
#[cfg(test)]
pub fn is_cell_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    searchable_position(screen, viewport, offset, screen_row, screen_col)
        .is_some_and(|point| is_document_cell_match(search, point.row, point.col))
}

/// Test a cell using its document row ID.
pub(crate) fn is_document_cell_match(
    search: &SearchState,
    document_row: u64,
    col: u32,
) -> bool {
    if !search.active || search.results_pending || search.matches.is_empty() {
        return false;
    }
    let first = search
        .matches
        .partition_point(|m| (m.end_row, m.end_col) < (document_row, col));
    search
        .matches
        .get(first)
        .is_some_and(|m| m.contains(document_row, col))
}

/// Whether a viewport cell belongs to the active search match.
#[cfg(test)]
pub fn is_cell_active_match(
    search: &SearchState,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    searchable_position(screen, viewport, offset, screen_row, screen_col)
        .is_some_and(|point| is_document_cell_active_match(search, point.row, point.col))
}

#[cfg(test)]
fn searchable_position(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    col: u32,
) -> Option<SelectionPoint> {
    let layout = RenderedLayout::compute(screen, viewport, viewport.rows, offset);
    let id = search_row(layout, screen_row)?;
    let row = super::document::rendered_row_ref(screen, id)?;
    if col >= row.line_attr.display_cols(viewport.cols) {
        return None;
    }
    let (offset, col) = row.text().logical_text_hit(col);
    if offset == 0 && col as usize >= searchable_cells(row, viewport.cols).len() {
        return None;
    }
    Some(SelectionPoint {
        row: id.checked_sub(u64::from(offset))?,
        col,
    })
}

fn search_row(
    layout: RenderedLayout,
    row: u32,
) -> Option<u64> {
    (row < layout.visible_rows as u32).then_some(())?;
    layout.local_to_document_row(layout.view_top + row as usize)
}

/// Test the focused match in the same row coordinates as
/// `is_document_cell_match`.
pub(crate) fn is_document_cell_active_match(
    search: &SearchState,
    document_row: u64,
    col: u32,
) -> bool {
    if !search.active || search.results_pending {
        return false;
    }
    let Some(active) = search.matches.get(search.active_idx) else {
        return false;
    };
    active.contains(document_row, col)
}

#[cfg(test)]
#[must_use]
fn refresh_search(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
) -> u32 {
    recompute_matches(search, screen, viewport);
    let layout = RenderedLayout::compute(screen, viewport, viewport.rows, offset);
    search.active_idx = first_match_at_viewport(search, layout);
    scroll_to_active_match(search, layout, offset)
}

fn first_match_at_viewport(
    search: &SearchState,
    layout: RenderedLayout,
) -> usize {
    if search.matches.is_empty() {
        return 0;
    }
    let Some(viewport_top) = search_row(layout, 0) else {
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

pub(crate) fn is_reserved_cell(
    row: &Row,
    col: usize,
) -> bool {
    row.sized_text_at(col)
        .is_some_and(|slice| slice.row_offset != 0)
}

#[cfg(test)]
fn recompute_matches(
    search: &mut SearchState,
    screen: &Screen,
    viewport: &Viewport,
) {
    reset_scan(search);
    search.on_alt_screen = screen.is_alternate;
    search.matches.clear();
    search.compiled = compile_query(&search.query, search.mode);
    if !search.can_match() {
        return;
    }
    let layout = SearchLayout::from_layout(
        screen,
        RenderedLayout::compute(screen, viewport, viewport.rows, 0),
    );
    search.first_row = layout.first;
    search.active_base = layout.active_base;
    search.end_row = layout.end;
    let mut scan = SearchScan::new(&search.query, search.mode, layout.first..layout.end, false);
    if let Some((_, matches)) = scan.advance(
        &search.query,
        &search.compiled,
        screen,
        viewport,
        &layout,
        &search.matches,
        None,
    ) {
        search.matches = matches.into();
        search.first_omitted = scan.first_omitted;
        search.incomplete_from = scan.incomplete_from;
        search.tail = scan.tail;
    }
}

fn reset_scan(search: &mut SearchState) {
    search.first_omitted = None;
    search.incomplete_from = None;
    search.restart = false;
    search.dirty_rows.clear();
    search.scan = None;
    search.tail = None;
    search.scan_focus = None;
    search.first_row = 0;
    search.active_base = 0;
    search.end_row = 0;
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
    fn from_layout(
        screen: &Screen,
        layout: RenderedLayout,
    ) -> Self {
        let active_base = layout.active_document_origin();
        if layout.is_fixed() {
            let top = layout.active_view_top;
            let first = active_base + top as u64;
            return Self {
                first,
                active_start: first,
                active_base: first,
                active_local_start: top,
                end: first
                    + layout
                        .active_rows
                        .saturating_sub(top)
                        .min(layout.visible_rows) as u64,
            };
        }
        Self {
            first: if layout.archive_rows == 0 {
                active_base
            } else {
                layout.archive_base
            },
            active_start: active_base - layout.total_popped as u64,
            active_base,
            active_local_start: 0,
            end: active_base + layout.active_rows.min(screen.grid.rows.len()) as u64,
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
            .map(|(base, block)| (base, &block.grid.rows, 0..block.grid.rows.len()));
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
    line_start: u64,
    // The prefix table depends only on the query. The partial match carries
    // the column positions needed for hits that start in earlier rows.
    matched: VecDeque<SelectionPoint>,
}

#[derive(Debug)]
enum ScanEngine {
    Literal(QueryMatcher),
    Regex(Box<RegexLineScanner>),
}

impl ScanEngine {
    fn clear(&mut self) {
        match self {
            Self::Literal(matcher) => matcher.clear(),
            Self::Regex(scanner) => scanner.clear(),
        }
    }
}

fn previous_row_wraps_into(
    screen: &Screen,
    layout: &SearchLayout,
    row: u64,
) -> bool {
    if row <= layout.first {
        return false;
    }
    let Some((base, rows, local)) = layout.blocks(screen, row).next() else {
        return false;
    };
    row > base
        && row < base + local.len() as u64
        && rows[local.start + (row - base - 1) as usize].wrapped
}

fn active_row_wraps(
    screen: &Screen,
    layout: &SearchLayout,
    row: u64,
) -> bool {
    if row < layout.active_base || row >= layout.end {
        return false;
    }
    let local_idx = layout.active_local_start + (row - layout.active_base) as usize;
    screen
        .grid
        .rows
        .get(local_idx)
        .is_some_and(|row| row.wrapped)
}

#[derive(Debug)]
struct SearchScan {
    next: u64,
    end: u64,
    rewind: bool,
    done: bool,
    first_omitted: Option<OmittedMatch>,
    incomplete_from: Option<IncompleteStop>,
    engine: ScanEngine,
    tail: Option<WrappedTail>,
}

impl SearchScan {
    fn new(
        query: &str,
        mode: SearchMode,
        rows: Range<u64>,
        rewind: bool,
    ) -> Self {
        let engine = match mode {
            SearchMode::Literal => ScanEngine::Literal(QueryMatcher::new(query.as_bytes())),
            SearchMode::Regex => ScanEngine::Regex(Box::default()),
        };
        Self {
            next: rows.start,
            end: rows.end,
            rewind,
            done: false,
            first_omitted: None,
            incomplete_from: None,
            engine,
            tail: None,
        }
    }

    fn has_partial_match_before(
        &self,
        row: u64,
    ) -> bool {
        matches!(
            &self.engine,
            ScanEngine::Literal(matcher)
                if matcher.matched.front().is_some_and(|point| point.row < row)
        )
    }

    fn has_in_progress_regex_line(&self) -> bool {
        matches!(&self.engine, ScanEngine::Regex(scanner) if !scanner.is_idle())
    }

    fn active_line_touched_end(&self) -> Option<u64> {
        match &self.engine {
            ScanEngine::Literal(_) => None,
            ScanEngine::Regex(scanner) => scanner.touched_end(),
        }
    }

    fn clear_active_line(&mut self) {
        if let ScanEngine::Regex(scanner) = &mut self.engine {
            scanner.clear();
        }
    }

    fn advance(
        &mut self,
        query: &str,
        compiled: &CompiledQuery,
        screen: &Screen,
        viewport: &Viewport,
        layout: &SearchLayout,
        existing: &VecDeque<MatchSpan>,
        deadline: Option<Instant>,
    ) -> Option<(Range<u64>, Vec<MatchSpan>)> {
        let expired = || deadline.is_some_and(|time| Instant::now() >= time);
        let next = self.next.clamp(layout.first, layout.end);
        let partial_evicted = match &self.engine {
            ScanEngine::Literal(matcher) => matcher.matched.front().is_some_and(|point| {
                point.row < layout.first
                    || (layout.active_start..layout.active_base).contains(&point.row)
            }),
            ScanEngine::Regex(scanner) => scanner.is_stale(
                layout.first,
                layout.active_start,
                layout.active_base,
                layout.end,
                next,
            ),
        };
        if next != self.next || partial_evicted {
            self.engine.clear();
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
        match (&mut self.engine, compiled) {
            (ScanEngine::Literal(matcher), CompiledQuery::Literal) => {
                for (base, rows, local) in layout.blocks(screen, start) {
                    let first = self.next.max(base);
                    let last = base + local.len() as u64;
                    if first >= last {
                        continue;
                    }
                    if first > self.next {
                        matcher.clear();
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
                        let line_start = *matcher.line_start.get_or_insert(id);
                        let index = local.start + (id - base) as usize;
                        if id + 1 == layout.end
                            && id > layout.active_base
                            && rows[index - 1].wrapped
                        {
                            self.tail = Some(WrappedTail {
                                row: id,
                                line_start,
                                matched: matcher.matched.clone(),
                            });
                        }
                        let row = &rows[index];
                        if let Some(span) = matcher.scan_row(
                            query.as_bytes(),
                            id,
                            row,
                            viewport.cols,
                            &mut matches,
                            limit,
                        ) {
                            self.first_omitted = Some(OmittedMatch {
                                span,
                                line_start: line_start.clamp(base, span.row),
                                line_end: span.end_row.saturating_add(1),
                            });
                            self.done = true;
                            return Some((start..layout.end, matches));
                        }
                        self.next = id + 1;
                        if !row.wrapped || self.next == last {
                            matcher.clear();
                            if self.next >= self.end {
                                self.done = true;
                                return Some((start..self.next, matches));
                            }
                        }
                    }
                }
            }
            (ScanEngine::Regex(scanner), CompiledQuery::Regex(regex)) => {
                for (base, rows, local) in layout.blocks(screen, start) {
                    let first = self.next.max(base);
                    let last = base + local.len() as u64;
                    if first >= last {
                        continue;
                    }
                    if first > self.next {
                        scanner.clear();
                        self.next = first;
                        if first >= self.end {
                            self.done = true;
                            return Some((start..start.max(self.end), matches));
                        }
                    }
                    while self.next < last {
                        if self.next > start
                            && scanner.is_idle()
                            && (expired() || (deadline.is_some() && matches.len() >= MATCH_BATCH))
                        {
                            return Some((start..self.next, matches));
                        }
                        match scanner.step(
                            regex,
                            rows,
                            local.start,
                            base,
                            last,
                            self.next,
                            layout.active_base,
                            viewport.cols,
                            &mut matches,
                            limit,
                            &expired,
                        ) {
                            RegexLineStep::Yielded => {
                                return (self.next > start).then_some((start..self.next, matches));
                            }
                            RegexLineStep::Truncated(omitted) => {
                                self.first_omitted = Some(omitted);
                                self.done = true;
                                return Some((start..layout.end, matches));
                            }
                            RegexLineStep::Incomplete(stop) => {
                                self.incomplete_from = Some(stop);
                                self.done = true;
                                return Some((start..layout.end, matches));
                            }
                            RegexLineStep::LineDone { line_end } => {
                                self.next = line_end;
                                if self.next >= self.end {
                                    self.done = true;
                                    return Some((start..self.next, matches));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        self.done = true;
        Some((start..layout.end, matches))
    }
}

#[derive(Debug)]
struct QueryMatcher {
    prefixes: Vec<usize>,
    matched: VecDeque<SelectionPoint>,
    line_start: Option<u64>,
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
            line_start: None,
        }
    }

    fn clear(&mut self) {
        self.matched.clear();
        self.line_start = None;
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
                self.matched.clear();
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
                    self.matched.clear();
                }
            }
        }
        None
    }
}

#[must_use]
fn scroll_to_active_match(
    search: &SearchState,
    layout: RenderedLayout,
    offset: u32,
) -> u32 {
    let Some(m) = search.matches.get(search.active_idx).copied() else {
        return offset;
    };
    if layout.is_fixed() {
        return offset;
    }
    let Some(local) = layout.document_row_to_local(m.row) else {
        return offset;
    };
    let max_top = layout.max_offset();
    let centered_top = local.saturating_sub(layout.viewport_rows / 2);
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
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        let matched = term.view.search.matches[0];
        assert_eq!((matched.start_col, matched.end_col), (4, 6));
        for col in 0..term.viewport().cols {
            assert_eq!(
                is_cell_match(
                    &term.view.search,
                    term.active(),
                    term.viewport(),
                    term.viewport_offset(),
                    0,
                    col
                ),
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
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        term.update_search(SearchAction::Close);
        assert!(!term.search_active());
        assert!(term.view.search.matches.is_empty());
        assert!(term.view.search.query.is_empty());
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
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 8192);
        assert!(!term.view.search.truncated());
        assert!(term.view.search.matches.capacity() >= 8192);

        term.update_search(SearchAction::Close);

        assert_eq!(term.view.search.matches.capacity(), 0);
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
        assert!(term.view.search.results_pending());
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        assert!(term.view.search.matches.capacity() <= MATCH_LIMIT);
        assert_eq!(term.view.search.active_idx, MATCH_LIMIT - 1);
        assert_eq!(term.view.search.matches.back().unwrap().end_col, 91);
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let bar = output.read().search.as_ref().unwrap();
        assert_eq!(
            bar.results,
            SearchResults::Matches {
                active_idx: MATCH_LIMIT - 1,
                count: MATCH_LIMIT,
                truncated: true,
            }
        );
        term.update_search(SearchAction::Next);
        assert_eq!(term.view.search.active_idx, 0);
        term.update_search(SearchAction::Append("y"));
        term.refresh_search_for_test(None);
        assert!(!term.view.search.truncated());
        assert!(term.view.search.matches.is_empty());
    }

    #[test]
    fn archived_matches_lose_truncation_when_only_the_extra_hit_is_erased() {
        let mut term = TestTerm::new(128, 4, 64, 16, 8);
        term.process(format!("{}\r\n", "x".repeat(128)).repeat(64).as_bytes());
        term.process(b"\x1b]133;A\x07x");
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.truncated());
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        term.process(b"\r\x1b[2K");
        term.refresh_search_for_test(None);
        assert!(!term.view.search.truncated());
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        let mut reference = SearchState::new();
        open_search(&mut reference);
        let _ = search_append(
            &mut reference,
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            "x",
        );
        assert_eq!(term.view.search.matches, reference.matches);

        // Scrolling past the history limit can evict the archived hits too.
        term.process("\r\n".repeat(68).as_bytes());
        term.refresh_search_for_test(None);
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert!(reference.matches.is_empty());
        assert_eq!(term.view.search.matches, reference.matches);
        assert!(!term.view.search.truncated());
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
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        assert!(!term.view.search.truncated());

        term.process(b"\x1b[1;1Hx");
        term.refresh_search_for_test(None);
        assert!(!term.view.search.results_pending());
        assert!(term.view.search.truncated());
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        assert_eq!(term.view.search.matches.back().unwrap().end_col, 126);
    }

    #[test]
    fn dense_search_refills_after_edits_and_eviction() {
        let mut term = TestTerm::new(100, 4, 80, 16, 8);
        term.process(format!("{}\r\n", "x".repeat(100)).repeat(83).as_bytes());
        term.open_search();
        term.update_search(SearchAction::Append("x"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.truncated());
        for edit in [
            b"\x1b[4;1Hxxx".as_slice(),
            b"\x1b[1;1H\x1b[2K",
            b"\x1b[2;1H\x1b[2K",
            &[b'x'; 100],
            b"\x1b[4;1H\r\n",
        ] {
            term.process(edit);
            term.refresh_search_for_test(Some(Instant::now()));
            term.refresh_search_for_test(None);
            let mut reference = SearchState::new();
            open_search(&mut reference);
            let _ = search_append(
                &mut reference,
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                "x",
            );
            assert_eq!(term.view.search.matches, reference.matches);
            assert_eq!(term.view.search.truncated(), reference.truncated());
            assert!(term.view.search.matches.capacity() <= MATCH_LIMIT);
        }
        assert!(term.pane.active.grid.total_popped > 0);
        assert!(!term.view.search.truncated());
    }

    #[test]
    fn synchronous_search_closes_with_a_selection_on_the_alternate_screen() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b[1U\x1b[Hneedle");
        let mut search = SearchState::new();
        open_search(&mut search);
        assert_eq!(
            search_append(
                &mut search,
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                "needle"
            ),
            0
        );

        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("needle"));
        term.refresh_search_for_test(None);
        assert_eq!(search.matches, term.view.search.matches);
        assert_eq!(search.matches[0].row, 4);

        let mut selected = None;
        close_search(&mut search, &mut selected);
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
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 3);
        assert_eq!(term.view.search.matches[term.view.search.active_idx].row, 0);
        for row in [1, 2, 0] {
            term.update_search(SearchAction::Next);
            assert_eq!(
                term.view.search.matches[term.view.search.active_idx].row,
                row
            );
        }
        for row in [2, 1, 0] {
            term.update_search(SearchAction::Previous);
            assert_eq!(
                term.view.search.matches[term.view.search.active_idx].row,
                row
            );
        }
    }

    #[test]
    fn search_backspace_trims_query_and_rescans() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"fox foxy fo");
        term.open_search();
        term.update_search(SearchAction::Append("foxy"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        term.update_search(SearchAction::Backspace);
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.query, "fox");
        assert_eq!(term.view.search.matches.len(), 2);
    }

    #[test]
    fn find_matches_printed_spaces_but_not_trailing_padding() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"word\r\nword \r\n\x1b[44mword\x1b[K\x1b[0m");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("word "));
        term.inner.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 4,
            }]
        );
        term.inner.update_search(SearchAction::Append(" "));
        term.inner.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());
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
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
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
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 2,
                end_row: 1,
                end_col: 3,
            }]
        );
        for col in 0..4 {
            assert_eq!(
                is_cell_match(
                    &term.view.search,
                    term.active(),
                    term.viewport(),
                    term.viewport_offset(),
                    1,
                    col
                ),
                col >= 2,
            );
        }

        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("A"));
        term.refresh_search_for_test(None);
        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let snapshot = output.read();
        for (row, snapshot_row) in snapshot.rows[..2].iter().enumerate() {
            assert_eq!(&snapshot_row.active_match[..3], &[true, true, false]);
            for col in 0..3 {
                assert_eq!(
                    is_cell_match(
                        &term.view.search,
                        term.active(),
                        term.viewport(),
                        term.viewport_offset(),
                        row as u32,
                        col
                    ),
                    snapshot_row.matched[col as usize]
                );
                assert_eq!(
                    is_cell_active_match(
                        &term.view.search,
                        term.active(),
                        term.viewport(),
                        term.viewport_offset(),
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
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches, expected);
        term.resize(8, 4);
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches, expected);
        term.inner.update_search(SearchAction::Close);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("  ")
        );

        term.process(b"\x1b]133;A\x07prompt");
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("  "));
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches, expected);
    }

    #[test]
    fn find_joins_soft_wraps_with_printed_spaces_but_skips_wide_wrap_padding() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process("abc x\r\nabc界".as_bytes());
        for (query, row, end_col) in [("c x", 0, 0), ("c界", 2, 1)] {
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append(query));
            term.inner.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.matches,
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
        term.inner.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());

        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("c x"));
        term.inner.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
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
        assert_eq!(term.pane.active.grid.rows.len(), 1);
        assert_eq!(
            screen::active_block_rendered_rows_len_for_viewport(term.active(), term.viewport()),
            3
        );
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        term.inner.update_search(SearchAction::Close);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("hit")
        );
        assert_eq!(term.pane.active.grid.rows.len(), 1);
    }

    #[test]
    fn budgeted_scan_crosses_multiple_wraps_without_overlapping_matches() {
        let mut term = TestTerm::new(2, 8, 100, 16, 8);
        term.process(b"aaaaaaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("aaaaa"), Instant::now());
        assert!(term.view.search.results_pending());
        for _ in 0..3 {
            term.inner.refresh_search_for_test(Some(Instant::now()));
            assert!(term.view.search.results_pending());
        }
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(!term.view.search.results_pending());
        assert_eq!(
            term.view.search.matches,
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
        term.inner.refresh_search_for_test(None);
        for _ in 0..64 {
            term.process(b"aaaa");
            for _ in 0..2 {
                term.inner.refresh_search_for_test(Some(Instant::now()));
            }
            assert!(!term.view.search.scan_pending());
            let mut reference = SearchState {
                query: "aaaaaaa".into(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.view.search.matches, reference.matches);
        }
    }

    #[test]
    fn updating_a_continuation_refreshes_a_match_starting_above_it() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"abcdef");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("cde"));
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        term.process(b"\x1b[2;1HZ");
        term.inner.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());
        term.process(b"\x1b[2;1He");
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
    }

    #[test]
    fn evicting_the_start_of_a_match_restarts_matching_on_the_retained_line() {
        let mut term = TestTerm::new(2, 3, 0, 16, 8);
        term.process(b"aaaaaa");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaa"));
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 2);
        term.process(b"\r\n");
        term.inner.refresh_search_for_test(None);
        assert_eq!(term.pane.active.grid.total_popped, 1);
        assert_eq!(
            term.view.search.matches,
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
        term.inner.refresh_search_for_test(None);
        let focus = term.view.search.matches[term.view.search.active_idx];
        assert!(focus.row > 2);

        term.process(b"aaa\r\n");
        assert_eq!(term.pane.active.grid.total_popped, 1);
        // An expired deadline permits one row. Repair the retained half of
        // the first line and its successor, then the two live cursor rows.
        for _ in 0..3 {
            term.inner.refresh_search_for_test(Some(Instant::now()));
            assert!(term.view.search.results_pending());
        }
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(!term.view.search.scan_pending());
        assert_eq!(term.view.search.matches[term.view.search.active_idx], focus);
        let mut reference = SearchState {
            query: "aaa".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches, reference.matches);
    }

    #[test]
    fn earlier_edit_preserves_unfinished_and_queued_search_ranges() {
        let mut term = TestTerm::new(8, 12, 0, 16, 8);
        term.process("aaa\r\n".repeat(11).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("aaa"));
        term.inner.refresh_search_for_test(None);
        term.inner
            .view
            .search
            .matches
            .retain(|span| !matches!(span.row, 0 | 4..=6 | 10));
        term.inner.view.search.invalidate_rows(4..7);
        term.inner.view.search.invalidate_rows(10..11);
        term.inner.refresh_search_for_test(Some(Instant::now()));
        term.inner.view.search.invalidate_rows(0..1);
        term.inner.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(
            term.view
                .search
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
        let scan = term.view.search.scan.as_ref().unwrap();
        assert_eq!(scan.next, 1);
        let ScanEngine::Literal(matcher) = &scan.engine else {
            panic!("expected literal scan engine");
        };
        assert_eq!(matcher.matched.len(), 2);

        term.process(b"\r\n");
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(term.view.search.matches.is_empty());
        term.inner.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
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
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        let rows = &term.pane.active.archive.blocks()[0].grid.rows;
        assert_eq!(rows.len(), 2);
        assert!(rows[1].wrapped);
        for query in ["de", "hi"] {
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append(query));
            term.inner.refresh_search_for_test(None);
            assert!(term.view.search.matches.is_empty(), "{query}");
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
        let focus = term.view.search.matches[term.view.search.active_idx];
        assert_eq!(focus.row, 1);
        let (mut publisher, _) = crate::terminal_snapshot_buffer(&mut term.inner);
        for line in [b"hit fourth\r\n".as_slice(), b"\r\n", b"\r\n", b"\r\n"] {
            term.process(line);
            crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
            assert_eq!(term.view.search.matches[term.view.search.active_idx], focus);
        }
        assert_eq!(
            term.view
                .search
                .matches
                .iter()
                .map(|m| m.row)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        term.process(b"\r\n");
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            term.view
                .search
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
            term.inner.refresh_search_for_test(None);
        }
        for edit in [b"\x1b[2;1H\x1b[2K".as_slice(), b"aaaa", b"\x1b[2;1HaaXaaa"] {
            term.process(edit);
            term.inner.refresh_search_for_test(None);
            let mut reference = SearchState {
                query: "aa".into(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.view.search.matches, reference.matches);
        }
    }

    #[test]
    fn budgeted_find_keeps_progress_while_full_scrollback_recycles() {
        let mut term = TestTerm::new(16, 4, 24, 16, 8);
        term.process("hit old\r\n".repeat(32).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        let mut previous_next = term.view.search.scan.as_ref().unwrap().next;
        let mut completed_while_recycling = false;
        for batch in 0..40 {
            let line = format!("\x1b[32mhit {batch}\x1b[0m\r\n");
            let previous_popped = term.pane.active.grid.total_popped;
            term.process(line.as_bytes());
            assert_eq!(term.pane.active.grid.total_popped, previous_popped + 1);
            for _ in 0..2 {
                term.inner.refresh_search_for_test(Some(Instant::now()));
                if let Some(scan) = &term.view.search.scan {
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
                    assert_eq!(term.view.search.matches, reference.matches);
                }
                assert!(term.view.search.matches.len() < term.pane.active.grid.rows.len());
                assert!(
                    term.view
                        .search
                        .matches
                        .iter()
                        .all(|span| { span.row >= term.pane.active.grid.total_popped as u64 })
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
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(term.view.search.scan_pending());
        term.inner.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(term.view.search.matches.len(), 60);

        let mut reference = SearchState {
            query: "hit".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches, reference.matches);
    }

    #[test]
    fn editing_a_pending_search_replaces_its_partial_results() {
        let mut term = TestTerm::new(24, 4, 128, 16, 8);
        term.process("hit one hit two\r\n".repeat(60).as_bytes());
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        assert!(term.view.search.results_pending());
        assert_eq!(term.view.search.matches.len(), 2);

        term.update_search_with_deadline(SearchAction::Append(" two"), Instant::now());
        assert!(term.view.search.results_pending());
        assert_eq!(term.view.search.matches.len(), 1);
        assert_eq!(term.view.search.matches[0].start_col, 8);
        term.inner.refresh_search_for_test(None);
        assert!(!term.view.search.results_pending());
        assert_eq!(term.view.search.matches.len(), 60);
        assert!(
            term.view
                .search
                .matches
                .iter()
                .all(|span| span.start_col == 8)
        );
    }

    #[test]
    fn partial_scan_hides_highlights_and_defers_navigation_from_the_focused_match() {
        let mut term = TestTerm::new(24, 4, 128, 16, 8);
        term.process("hit first\r\n".repeat(6).as_bytes());
        term.scroll_viewport_up(u32::MAX);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_for_test(None);
        term.inner.update_search(SearchAction::Previous);
        term.inner.update_search(SearchAction::Previous);
        assert_eq!(term.view.search.matches[term.view.search.active_idx].row, 4);
        term.inner.view.search.invalidate();
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(term.view.search.results_pending());
        assert!(!is_document_cell_match(&term.view.search, 0, 0));
        assert!(!is_document_cell_active_match(&term.view.search, 0, 0));
        let offset = term.viewport_offset();
        term.update_search_with_deadline(SearchAction::Next, Instant::now());
        assert!(term.view.search.results_pending());
        assert_eq!(term.viewport_offset(), offset);
        term.inner.refresh_search_for_test(None);
        assert!(!term.view.search.results_pending());
        assert_eq!(term.view.search.matches.len(), 6);
        assert_eq!(term.view.search.matches[term.view.search.active_idx].row, 5);
        assert!(term.viewport_offset() < offset);
    }

    #[test]
    fn cursor_row_overwrite_removes_the_focused_match() {
        let mut term = TestTerm::new(24, 4, 12, 16, 8);
        term.process(b"hit remaining\r\nhit focus");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        term.inner.refresh_search_for_test(None);
        term.inner.update_search(SearchAction::Next);
        assert_eq!(term.view.search.matches[term.view.search.active_idx].row, 1);
        term.process(b"\rnot");
        // A previous edit in the same batch can leave the first refresh
        // with more than the edited cursor row to scan.
        term.inner.view.search.invalidate_rows(0..4);
        term.inner.refresh_search_for_test(Some(Instant::now()));
        assert!(term.view.search.results_pending());
        assert!(!is_document_cell_match(&term.view.search, 1, 0));
        term.inner.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 0,
                end_col: 2,
                end_row: 0,
            }]
        );
        assert_eq!(term.view.search.active_idx, 0);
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
            term.inner.refresh_search_for_test(None);
            let mut reference = SearchState {
                query: "hit".into(),
                on_alt_screen: term.on_alt_screen(),
                ..SearchState::default()
            };
            recompute_matches(&mut reference, term.active(), term.viewport());
            assert_eq!(term.view.search.matches, reference.matches, "{output:?}");
        }
    }

    #[test]
    fn budgeted_search_keeps_scanning_history_while_commands_finish() {
        let mut term = TestTerm::new(12, 4, 80, 16, 8);
        term.process("hit archive\r\n".repeat(32).as_bytes());
        term.process(b"\x1b]133;A\x07");
        term.inner.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("hit"), Instant::now());
        assert_eq!(term.view.search.matches.len(), 1);

        for count in 2..=17 {
            term.process(
                b"$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07hit new\r\n\x1b]133;D;0\x07\x1b]133;A\x07",
            );
            term.inner.refresh_search_for_test(Some(Instant::now()));
            assert!(term.view.search.results_pending());
            assert_eq!(term.view.search.matches.len(), count);
        }
        assert_eq!(term.pane.active.archive.blocks().len(), 17);

        term.inner.refresh_search_for_test(None);
        assert!(!term.view.search.results_pending());
        let mut reference = SearchState {
            query: "hit".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches.len(), 48);
        assert_eq!(term.view.search.matches, reference.matches);
    }

    #[test]
    fn archiving_recycled_rows_replaces_matches_at_their_new_coordinates() {
        let mut term = TestTerm::new(4, 3, 8, 16, 8);
        term.process("junk\r\n".repeat(24).as_bytes());
        term.process(b"abcdef");
        let recycled = term.pane.active.grid.total_popped;
        assert!(recycled > 0);
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("cde"));
        term.inner.refresh_search_for_test(None);
        let old = term.view.search.matches[0];
        assert_eq!(old.end_row, old.row + 1);

        term.process(b"\x1b]133;A\x07");
        term.inner.refresh_search_for_test(None);
        let mut reference = SearchState {
            query: "cde".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches, reference.matches);
        assert_eq!(
            term.view.search.matches,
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
        term.inner.refresh_search_for_test(None);

        assert!(term.view.search.matches.iter().any(|span| span.row == 1));
    }

    #[test]
    fn wrapping_at_a_side_margin_updates_scrolled_rows_and_search_matches() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.process(b"\x1b[2;3r\x1b[?69h\x1b[4;8s\x1b[3;4Hhit\x1b[3;8H");
        term.inner.update_search(SearchAction::Open);
        term.inner.update_search(SearchAction::Append("hit"));
        assert_eq!(term.view.search.matches[0].row, 2);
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
        assert_eq!(term.view.search.matches[0].row, 1);
        assert_eq!(term.view.search.matches.len(), 1);
    }

    #[test]
    fn erasing_display_invalidates_a_match_in_the_preceding_history_row() {
        for erase in [b"\x1b[J".as_slice(), b"\x1b[2J"] {
            let mut term = TestTerm::new(4, 2, 10, 16, 8);
            term.process(b"ABCDE\x1b[1;2H\x1b[3X\x1b[2;1H\n\x1b[1;1H");
            assert!(term.pane.active.grid.rows[0].wrapped);
            term.inner.update_search(SearchAction::Open);
            term.inner.update_search(SearchAction::Append("A "));
            assert_eq!(term.view.search.matches.len(), 1);
            assert_eq!(term.view.search.matches[0].row, 0);

            term.process(erase);
            assert!(!term.pane.active.grid.rows[0].wrapped);
            term.inner.refresh_search_for_test(None);
            assert!(term.view.search.matches.is_empty(), "{erase:?}");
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

    #[test]
    fn regex_search_matches_patterns_anchors_and_toggles_mode() {
        let mut term = TestTerm::new(30, 5, 100, 16, 8);
        term.process(b"err 404\r\nwarn 500\r\nERROR 200\r\na.b axb");

        term.update_search(SearchAction::OpenRegex);
        assert_eq!(term.view.search.mode(), SearchMode::Regex);
        assert_eq!(term.view.search.results(), SearchResults::Empty);

        term.update_search(SearchAction::Append(r"(?i)err\w* \d+"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [
                MatchSpan {
                    row: 0,
                    start_col: 0,
                    end_row: 0,
                    end_col: 6,
                },
                MatchSpan {
                    row: 2,
                    start_col: 0,
                    end_row: 2,
                    end_col: 8,
                },
            ]
        );
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 2,
                truncated: false,
            }
        );

        // Anchors match per logical line.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(r"^warn \d+$"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 7,
            }]
        );

        // Toggle between literal and regex while keeping the query.
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("a.b"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.mode(), SearchMode::Literal);
        assert_eq!(term.view.search.matches.len(), 1);
        assert_eq!(term.view.search.matches[0].start_col, 0);

        term.update_search(SearchAction::ToggleRegex);
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.mode(), SearchMode::Regex);
        assert_eq!(term.view.search.query(), "a.b");
        assert_eq!(term.view.search.matches.len(), 2);
        assert_eq!(term.view.search.matches[0].start_col, 0);
        assert_eq!(term.view.search.matches[1].start_col, 4);

        // Closing promotes the focused regex match and resets mode to literal.
        term.update_search(SearchAction::Next);
        term.update_search(SearchAction::Close);
        assert!(!term.search_active());
        assert_eq!(term.view.search.mode(), SearchMode::Literal);
        assert_eq!(
            crate::selection::selection_text(term.selection(), term.active()).as_deref(),
            Some("axb")
        );
    }

    #[test]
    fn regex_search_reports_invalid_and_oversized_patterns() {
        let mut term = TestTerm::new(24, 4, 100, 16, 8);
        term.process(b"[a-z literal alpha 123");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("[a-z"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::InvalidRegex);
        assert!(term.view.search.matches.is_empty());
        assert!(!term.view.search.scan_pending());
        assert!(!is_document_cell_match(&term.view.search, 0, 0));

        // Navigation and snapshot publish stay valid while the pattern is
        // broken.
        term.update_search(SearchAction::Next);
        term.update_search(SearchAction::Previous);
        let snap = crate::snapshot_terminal(&mut term.inner);
        let bar = snap.search.as_ref().unwrap();
        assert_eq!(bar.mode, SearchMode::Regex);
        assert_eq!(bar.results, SearchResults::InvalidRegex);

        // Toggling to literal mode searches the exact text immediately.
        term.update_search(SearchAction::ToggleRegex);
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.mode(), SearchMode::Literal);
        assert_eq!(term.view.search.matches.len(), 1);
        assert_eq!(term.view.search.matches[0].end_col, 3);

        // Toggling back to regex reports InvalidRegex again until fixed.
        term.update_search(SearchAction::ToggleRegex);
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::InvalidRegex);
        term.update_search(SearchAction::Append("]+"));
        term.refresh_search_for_test(None);
        assert!(matches!(
            term.view.search.results(),
            SearchResults::Matches { count: 4, .. }
        ));

        // Patterns that exceed the compiled regex size limit fail gracefully.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a{1000}{1000}"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::InvalidRegex);
        assert!(term.view.search.matches.is_empty());
    }

    #[test]
    fn regex_search_skips_zero_length_matches() {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"baac\r\n\r\nbar foo");

        for empty_only in ["^", "$", r"\b", "(?:)", "^$"] {
            term.update_search(SearchAction::OpenRegex);
            term.update_search(SearchAction::Append(empty_only));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.results(),
                SearchResults::NoMatch,
                "{empty_only}"
            );
            assert!(term.view.search.matches.is_empty(), "{empty_only}");
        }

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a*"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [
                MatchSpan {
                    row: 0,
                    start_col: 1,
                    end_row: 0,
                    end_col: 2,
                },
                MatchSpan {
                    row: 2,
                    start_col: 1,
                    end_row: 2,
                    end_col: 1,
                },
            ]
        );

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("foo|"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 2,
                start_col: 4,
                end_row: 2,
                end_col: 6,
            }]
        );
    }

    #[test]
    fn regex_search_handles_soft_wraps_wide_chars_graphemes_and_boundaries() {
        let mut term = TestTerm::new(4, 6, 100, 16, 8);
        term.process("abc界x\r\ne\u{0301}z\r\n".as_bytes());

        // Match spans across a soft wrap and includes the wide continuation
        // cell.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("c.x$"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 2,
                end_row: 1,
                end_col: 2,
            }]
        );

        // Matching a single wide glyph includes its continuation column.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("界"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 1,
            }]
        );

        // Single-char regex on a combining grapheme cell emits one span per
        // cell, never duplicate or overlapping spans on the same cell.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("."));
        term.refresh_search_for_test(None);
        let row2: Vec<_> = term
            .view
            .search
            .matches
            .iter()
            .copied()
            .filter(|span| span.row == 2)
            .collect();
        assert_eq!(
            row2,
            [
                MatchSpan {
                    row: 2,
                    start_col: 0,
                    end_row: 2,
                    end_col: 0,
                },
                MatchSpan {
                    row: 2,
                    start_col: 1,
                    end_row: 2,
                    end_col: 1,
                },
            ]
        );

        // Combining mark inside a grapheme cell is still searchable.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("\u{0301}"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 2,
                start_col: 0,
                end_row: 2,
                end_col: 0,
            }]
        );

        // Hard line breaks are never crossed, even with (?s).
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("(?s)x.*z"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());
    }

    #[test]
    fn regex_search_skips_reserved_cells_below_sized_text() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b[1;4H\x1b]66;s=2;A\x07\x1b[2;1Hfoo\x1b[2;6Hbar");

        // Reserved cells at row 1 cols 3..5 split the line into two segments.
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("(?s)foo.*bar"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());

        // Anchors stay bound to the full logical line, not internal reserved
        // gaps.
        for pattern in ["^foo$", "^bar$", "^bar", "foo$"] {
            term.update_search(SearchAction::OpenRegex);
            term.update_search(SearchAction::Append(pattern));
            term.refresh_search_for_test(None);
            assert!(term.view.search.matches.is_empty(), "{pattern}");
        }

        for (pattern, start_col, end_col) in [("^foo", 0, 2), ("bar$", 5, 7)] {
            term.update_search(SearchAction::OpenRegex);
            term.update_search(SearchAction::Append(pattern));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.matches,
                [MatchSpan {
                    row: 1,
                    start_col,
                    end_row: 1,
                    end_col,
                }],
                "{pattern}"
            );
        }

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("foo|bar"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.matches,
            [
                MatchSpan {
                    row: 1,
                    start_col: 0,
                    end_row: 1,
                    end_col: 2,
                },
                MatchSpan {
                    row: 1,
                    start_col: 5,
                    end_row: 1,
                    end_col: 7,
                },
            ]
        );
    }

    #[test]
    fn regex_search_updates_anchored_matches_after_wrapped_eviction() {
        let mut term = TestTerm::new(4, 3, 0, 16, 8);
        term.process(b"foo bar\r\nend");
        assert!(term.pane.active.grid.rows[0].wrapped);

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("^bar$"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.matches.is_empty());

        // Scroll one line so "foo " is evicted and "bar" starts the retained
        // line.
        term.process(b"\r\nnext");
        term.refresh_search_for_test(None);
        assert_eq!(term.pane.active.grid.total_popped, 1);
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 2,
            }]
        );
    }

    #[test]
    fn regex_search_budgeted_scan_and_wrapped_truncation_repair() {
        // Budgeted incremental scan across wrapped lines and command blocks.
        let mut term = TestTerm::new(4, 4, 80, 16, 8);
        for i in 0..20 {
            term.process(format!("ab{i:02}cd\r\n").as_bytes());
        }
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07ab99cd\r\n");

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append(r"ab\d{2}cd"), Instant::now());
        assert!(term.view.search.results_pending());
        while term.view.search.scan_pending() {
            term.refresh_search_for_test(Some(Instant::now()));
        }
        let mut reference = SearchState {
            mode: SearchMode::Regex,
            query: r"ab\d{2}cd".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches.len(), 21);
        assert_eq!(term.view.search.matches, reference.matches);

        // Editing the tail of a wrapped logical line that holds `first_omitted`
        // must re-scan that logical line even when the edit is after
        // `omitted.end_row`.
        let mut dense = TestTerm::new(100, 120, 0, 16, 8);
        dense.process(&[b'a'; 8500]);
        dense.update_search(SearchAction::OpenRegex);
        dense.update_search(SearchAction::Append("a.*Z|a"));
        dense.refresh_search_for_test(None);
        assert!(dense.view.search.truncated());
        assert_eq!(dense.view.search.matches.len(), MATCH_LIMIT);

        // Write `Z` at the end of the wrapped logical line (row 85, well past
        // the first omitted match on row 81).
        dense.process(b"Z");
        dense.refresh_search_for_test(None);
        assert!(!dense.view.search.truncated());
        assert_eq!(dense.view.search.matches.len(), 1);
        assert_eq!(dense.view.search.matches[0].row, 0);
        assert_eq!(dense.view.search.matches[0].start_col, 0);
        assert_eq!(dense.view.search.matches[0].end_row, 85);
        assert_eq!(dense.view.search.matches[0].end_col, 0);
    }

    #[test]
    fn regex_search_yields_within_a_single_long_wrapped_line_and_handles_mid_scan_edits() {
        // A single wrapped line spanning 150 rows must yield during both row
        // collection (> COLLECT_DEADLINE_CHECK_ROWS) and matching when the
        // deadline has expired, rather than scanning the whole line in one
        // call.
        let mut term = TestTerm::new(10, 160, 0, 16, 8);
        term.process(&[b'a'; 1500]);

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append("a.*Z|a"), Instant::now());
        assert!(term.view.search.results_pending());
        // The first expired-deadline call yields before finishing the line.
        assert!(term.view.search.matches.is_empty());

        // Step a few times while streaming, then edit the end of the line
        // mid-scan so the in-progress scan invalidates and picks up `Z`.
        for _ in 0..4 {
            term.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(term.view.search.results_pending());
        term.process(b"Z");
        term.refresh_search_for_test(None);

        assert!(!term.view.search.scan_pending());
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 0,
                end_row: 150,
                end_col: 0,
            }]
        );
    }

    #[test]
    fn regex_search_yields_on_unicode_word_boundary_pikevm_fallback() {
        // Unicode `\b` on Japanese text forces a lazy-DFA quit and exercises
        // the resumable PikeVM fallback with deadline yielding.
        let mut term = TestTerm::new(20, 40, 100, 16, 8);
        let line = format!("{}a", "界".repeat(120));
        term.process(line.as_bytes());

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append(r".{10}\b"), Instant::now());
        assert!(term.view.search.results_pending());

        let mut steps = 0;
        while term.view.search.scan_pending() {
            term.refresh_search_for_test(Some(Instant::now()));
            steps += 1;
            assert!(steps < 500, "resumable PikeVM must make forward progress");
        }
        assert!(steps > 1, "expected multiple budgeted slices");
        assert!(!term.view.search.matches.is_empty());
        let mut reference = SearchState {
            mode: SearchMode::Regex,
            query: r".{10}\b".into(),
            ..SearchState::default()
        };
        recompute_matches(&mut reference, term.active(), term.viewport());
        assert_eq!(term.view.search.matches, reference.matches);
    }

    #[test]
    fn regex_search_keeps_progress_when_next_hard_line_or_newer_commands_update() {
        // Case 1: Editing a progress indicator on the next hard line must not
        // restart an in-progress regex scan of the preceding wrapped line.
        let mut term = TestTerm::new(10, 20, 200, 16, 8);
        term.process(&[b'a'; 100]);
        term.process(b"\r\nprogress 0");
        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append("a.*Z|a"), Instant::now());
        assert!(term.view.search.results_pending());

        let mut finished = false;
        for step in 1..=200 {
            term.process(format!("\rprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(Instant::now()));
            if term
                .view
                .search
                .scan
                .as_ref()
                .is_none_or(|scan| scan.next >= 10)
            {
                finished = true;
                break;
            }
        }
        assert!(
            finished,
            "edits on the next hard line must not starve a wrapped regex scan"
        );

        // Case 2: Completing newer commands must not invalidate an in-progress
        // regex scan of an older archived command block.
        let mut archived = TestTerm::new(10, 20, 400, 16, 8);
        archived.process(&[b'a'; 100]);
        archived.process(b"\r\n\x1b]133;A\x07$ prompt");
        assert_eq!(archived.pane.active.archive.blocks().len(), 1);
        archived.update_search(SearchAction::OpenRegex);
        archived.update_search_with_deadline(SearchAction::Append("a.*Z|a"), Instant::now());
        assert!(archived.view.search.results_pending());

        let mut archived_done = false;
        for i in 0..200 {
            archived.process(format!("\r\n\x1b]133;A\x07$ cmd{i}\r\n\x1b]133;D;0\x07").as_bytes());
            archived.refresh_search_for_test(Some(Instant::now()));
            if archived
                .view
                .search
                .scan
                .as_ref()
                .is_none_or(|scan| scan.next >= 10)
            {
                archived_done = true;
                break;
            }
        }
        assert!(
            archived_done,
            "completing new commands must not restart an archived regex scan"
        );

        // Case 3: Expiring unrelated earlier scrollback rows in the active grid
        // must not restart an in-progress regex scan of a later wrapped line.
        let mut recycling = TestTerm::new(10, 4, 30, 16, 8);
        for _ in 0..20 {
            recycling.process(b"old\r\n");
        }
        recycling.process(&[b'a'; 100]);
        recycling.process(b"\r\ntail");
        let wrapped_start = recycling.pane.active.grid.total_popped as u64 + 20;
        recycling.update_search(SearchAction::OpenRegex);
        recycling.update_search_with_deadline(SearchAction::Append("a.*Z|a"), Instant::now());
        // Advance past the 20 short lines into the wrapped line.
        while recycling
            .view
            .search
            .scan
            .as_ref()
            .is_some_and(|scan| scan.next < wrapped_start)
        {
            recycling.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(recycling.view.search.results_pending());
        let initial_popped = recycling.pane.active.grid.total_popped;
        let mut recycled_done = false;
        for _ in 0..150 {
            // Append lines so old rows scroll out while the wrapped line stays
            // retained at the same document row IDs.
            if recycling.pane.active.grid.total_popped - initial_popped < 10 {
                recycling.process(b"\r\nb");
            }
            recycling.refresh_search_for_test(Some(Instant::now()));
            if recycling
                .view
                .search
                .scan
                .as_ref()
                .is_none_or(|scan| scan.next >= wrapped_start + 10)
            {
                recycled_done = true;
                break;
            }
        }
        assert!(recycling.pane.active.grid.total_popped > initial_popped);
        assert!(
            recycled_done,
            "expiring unrelated scrollback rows must not starve a wrapped regex scan"
        );
    }

    #[test]
    fn regex_streaming_preserves_matches_and_word_boundaries_on_large_wrapped_lines() {
        let mut term = TestTerm::new(64, 40, 200, 16, 8);
        let mut line = "a".repeat(64 * 10 - 1);
        line.push_str("XYY");
        term.process(line.as_bytes());

        for (pattern, expected_count) in [
            ("XY", 1),
            (r"X\b", 0),
            (".+", 1),
            (r"^a+XYY$", 1),
            ("a|ab", 639),
            ("ab|a", 639),
        ] {
            term.update_search(SearchAction::OpenRegex);
            term.update_search(SearchAction::Append(pattern));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.matches.len(),
                expected_count,
                "pattern {pattern}"
            );
        }
    }

    #[test]
    fn regex_search_retains_truncated_line_matches_across_finding_line_end_yields() {
        // 27,000 `a`s wrapped at 4 columns creates 6,750 wrapped rows (> 4,096
        // `SKIP_DEADLINE_CHECK_ROWS`), forcing `FindingLineEnd` to yield after
        // reaching `MATCH_LIMIT` on the same logical line.
        let mut term = TestTerm::new(4, 10, 7000, 16, 8);
        term.process(&[b'a'; 27_000]);

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append("a"), Instant::now());
        let mut slices = 0;
        while term.view.search.scan_pending() {
            term.refresh_search_for_test(Some(Instant::now()));
            slices += 1;
            assert!(
                slices < MATCH_LIMIT + 100,
                "truncated wrapped scan must terminate"
            );
        }
        assert!(slices > MATCH_LIMIT, "expected FindingLineEnd to yield too");
        assert!(term.view.search.truncated());
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
    }

    #[test]
    fn regex_search_pikevm_tracks_empty_continuation_row_edit_after_yield() {
        // Force a PikeVM fallback on row 0 (Unicode `\b` over non-ASCII text)
        // ending with a single-byte ASCII space (`' '`) before an empty wrapped
        // continuation row 1. With ~2,400 NFA states, PikeVM yields right after
        // stepping row 0's last byte (`col = 3`), before inspecting row 1.
        // Writing `X` to row 1 at that exact yield point must be observed.
        let mut term = TestTerm::new(4, 10, 100, 16, 8);
        term.process("界a ".as_bytes());
        term.process(b" \r\x1b[K");
        assert!(term.pane.active.grid.rows[0].wrapped);

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append(r"(?:c?){800}\bX"), Instant::now());
        assert!(term.view.search.results_pending());

        // Slice 1 processed `'界'` lead byte; slice 2 processes `'a'`; slice 3
        // processes `' '` (the last byte of row 0) and yields before row 1.
        term.refresh_search_for_test(Some(Instant::now()));
        term.refresh_search_for_test(Some(Instant::now()));
        assert!(term.view.search.scan_pending());
        let touched = match term.view.search.scan.as_ref().map(|scan| &scan.engine) {
            Some(ScanEngine::Regex(scanner)) => scanner.touched_end(),
            _ => None,
        };
        assert_eq!(touched, Some(1));

        term.process(b"X");
        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 1,
                start_col: 0,
                end_row: 1,
                end_col: 0,
            }]
        );
    }

    #[test]
    fn regex_search_eviction_with_tail_edit_merges_dirty_range_and_completes() {
        // Appending one character to a full 100-row wrapped scrollback evicts
        // row 0 (invalidating row 1) while queuing a disjoint tail edit on row
        // 100. Merging the tail edit when the active wrapped scan touches it
        // prevents repeated restarts from exhausting the work budget.
        let mut term = TestTerm::new(100, 24, 76, 16, 8);
        term.process(&[b'a'; 10_000]);

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("^a.*a$"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );

        term.process(b"a");
        let mut slices = 0;
        while term.view.search.scan_pending() {
            term.refresh_search_for_test(Some(Instant::now()));
            slices += 1;
            assert!(
                slices < 200,
                "evicted wrapped scan must not restart forever"
            );
        }
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
    }

    #[test]
    fn regex_search_resumes_truncated_wrapped_line_when_eviction_frees_capacity() {
        // Fill 8,192 lines with `a`, followed by a 5,000-row wrapped line
        // starting with `a`. While `FindingLineEnd` is paused on the 5,000-row
        // line, evict all 8,192 earlier matches; resuming must keep the match
        // on the wrapped line rather than reporting `NoMatch`.
        let mut term = TestTerm::new(4, 10, 13_200, 16, 8);
        let prefix = b"a\r\n".repeat(MATCH_LIMIT);
        term.process(&prefix);
        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        assert!(!term.view.search.truncated());

        let mut wrapped = vec![b'b'; 20_000];
        wrapped[0] = b'a';
        term.process(&wrapped);

        term.refresh_search_for_test(Some(Instant::now()));
        let paused_in_finding_line_end = term.view.search.scan.as_ref().is_some_and(|scan| {
            let touched = match &scan.engine {
                ScanEngine::Regex(scanner) => scanner.touched_end(),
                ScanEngine::Literal(_) => None,
            };
            scan.next == MATCH_LIMIT as u64 && touched.is_some_and(|end| end > scan.next + 1)
        });
        assert!(
            paused_in_finding_line_end,
            "expected scan to pause in FindingLineEnd on the truncated wrapped line"
        );

        // Evict all 8,192 earlier `a` lines while keeping row 8,192 (the start
        // of the 5,000-row wrapped line containing the remaining `a`).
        let filler = b"\r\nc".repeat(MATCH_LIMIT + 18);
        term.process(&filler);
        assert_eq!(term.pane.active.grid.total_popped, MATCH_LIMIT);

        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: MATCH_LIMIT as u64,
                start_col: 0,
                end_row: MATCH_LIMIT as u64,
                end_col: 0,
            }]
        );
    }

    #[test]
    fn closing_large_regex_match_bounds_selection_baseline_memory() {
        let mut term = TestTerm::new(120, 24, 4_000, 16, 8);
        term.process(&[b'a'; 120 * 4_000]);

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);
        assert!(term.view.search.matches[0].end_row > 3_900);

        term.update_search(SearchAction::Close);
        assert!(term.selection().is_some());
        let search_cap = term
            .view
            .search_selection_cells
            .as_ref()
            .expect("search selection tracked")
            .retained_capacity();
        let text_cap = term.view.selected_text_baseline.retained_capacity();
        assert!(
            search_cap <= MAX_SELECTION_BASELINE_BYTES,
            "search cell baseline capacity exceeded cap: {search_cap}"
        );
        assert!(
            text_cap <= MAX_SELECTION_BASELINE_BYTES,
            "selection text baseline capacity exceeded cap: {text_cap}"
        );

        // Redrawing identical text on the live viewport preserves the
        // selection.
        term.process(b"\x1b[24;1Ha");
        assert!(term.selection().is_some());

        // Overwriting a live viewport cell with different text clears it.
        term.process(b"\x1b[24;1Hb");
        assert!(term.selection().is_none());
    }

    #[test]
    fn closing_oversized_single_row_regex_match_retains_zero_baseline_capacity() {
        let mut term = TestTerm::new(120, 4, 100, 16, 8);
        let big_cell: SmolStr = "a".repeat(4_096).into();
        for cell in &mut term.pane.active.grid.rows[0].cells[..120] {
            *cell = big_cell.clone();
        }

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches.len(), 1);

        term.update_search(SearchAction::Close);
        assert!(term.selection().is_some());
        assert_eq!(
            term.view
                .search_selection_cells
                .as_ref()
                .expect("search selection tracked")
                .retained_capacity(),
            0
        );
        assert_eq!(term.view.selected_text_baseline.retained_capacity(), 0);

        // Any edit to an uncaptured oversized row conservatively clears it.
        term.process(b"\x1b[1;1Ha");
        assert!(term.selection().is_none());
    }

    #[test]
    fn regex_search_preserves_progress_across_earlier_progress_bar_updates() {
        // Row 0 is a live progress indicator above two blank lines and a
        // wrapped line. Repeated edits to row 0 must not discard mid-line
        // regex progress on the wrapped line below.
        let mut term = TestTerm::new(20, 300, 500, 16, 8);
        term.process(b"progress 0\r\n\r\n\r\n");
        term.process(&[b'a'; 160]);
        term.process(b"\x1b[1;1H");

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append("a.*z|a"), Instant::now());
        // Advance past rows 0..3 and start scanning the wrapped line at row 3.
        while term
            .view
            .search
            .scan
            .as_ref()
            .is_some_and(|scan| scan.next < 3 || !scan.has_in_progress_regex_line())
        {
            term.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(term.view.search.scan_pending());
        assert!(
            term.view
                .search
                .scan
                .as_ref()
                .is_some_and(|scan| scan.next == 3 && scan.has_in_progress_regex_line())
        );

        let mut finished_wrapped_line = false;
        for step in 1..=300 {
            term.process(format!("\rprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(Instant::now()));
            if term
                .view
                .search
                .scan
                .as_ref()
                .is_none_or(|scan| scan.next >= 11)
            {
                finished_wrapped_line = true;
                break;
            }
        }
        assert!(
            finished_wrapped_line,
            "earlier progress updates must not starve an active wrapped regex scan"
        );
        // One more slice finishes the queued row-0 edit.
        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(term.view.search.matches.len(), 160);
    }

    #[test]
    fn regex_search_resumes_after_single_reserved_cell_barrier_in_wrap() {
        // Place a single OSC 66 `s=2` glyph at row 0, col 0 so row 1, cols 0..2
        // hold reserved cells inside a wrapped line containing non-ASCII text
        // before the barrier and `bar` after it. Both DFA (`bar`) and PikeVM
        // (`\bbar`) must resume immediately after the barrier and find `bar`.
        let mut term = TestTerm::new(8, 6, 100, 16, 8);
        term.process("ab\u{754c}defgxxbar".as_bytes());
        term.process(b"\x1b[1;1H\x1b]66;s=2;X\x07");

        // Compare against literal search for `bar`.
        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("bar"));
        term.refresh_search_for_test(None);
        let literal_matches = term.view.search.matches.clone();
        assert_eq!(
            literal_matches,
            [MatchSpan {
                row: 1,
                start_col: 2,
                end_row: 1,
                end_col: 4,
            }]
        );

        // Both DFA (`bar`) and PikeVM fallback (`\bbar` after U+754C) must
        // find the same match as literal search.
        for pattern in ["bar", r"\bbar"] {
            term.update_search(SearchAction::OpenRegex);
            term.update_search(SearchAction::Append(pattern));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.matches, literal_matches,
                "regex {pattern:?} missed match after reserved-cell barrier"
            );
        }
    }

    #[test]
    fn regex_search_preserves_progress_across_preceding_hard_line_updates() {
        // Row 0 is a live progress indicator immediately above a wrapped line
        // starting at row 1 (no blank line between them). Successor
        // invalidation from editing row 0 must not discard mid-line regex
        // progress on row 1 when row 0 does not wrap into row 1.
        let mut term = TestTerm::new(20, 300, 500, 16, 8);
        term.process(b"progress 0\r\n");
        term.process(&[b'a'; 160]);
        term.process(b"\x1b[1;1H");

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append("a.*z|a"), Instant::now());
        while term
            .view
            .search
            .scan
            .as_ref()
            .is_some_and(|scan| scan.next < 1 || !scan.has_in_progress_regex_line())
        {
            term.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(
            term.view
                .search
                .scan
                .as_ref()
                .is_some_and(|scan| scan.next == 1 && scan.has_in_progress_regex_line())
        );

        let mut finished_wrapped_line = false;
        for step in 1..=300 {
            term.process(format!("\rprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(Instant::now()));
            if term
                .view
                .search
                .scan
                .as_ref()
                .is_none_or(|scan| scan.next >= 9)
            {
                finished_wrapped_line = true;
                break;
            }
        }
        assert!(
            finished_wrapped_line,
            "preceding hard-line edits must not starve an active wrapped regex scan"
        );
        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(term.view.search.matches.len(), 160);
    }

    #[test]
    fn regex_search_reuses_truncated_prefix_across_earlier_progress_updates() {
        // Row 0 is a live progress indicator above two blank lines and 10,000
        // wrapped `a` characters (> MATCH_LIMIT). Updating row 0 while the
        // truncated scan completes must repair row 0 and reuse the retained
        // truncated prefix rather than rescanning the document forever.
        let mut term = TestTerm::new(20, 600, 1_000, 16, 8);
        term.process(b"progress 0\r\n\r\n\r\n");
        term.process(&[b'a'; 10_000]);
        term.process(b"\x1b[1;1H");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a"));
        // Use a real 1 ms budget per step while continuously updating row 0.
        let mut completed = false;
        for step in 1..=120 {
            term.process(format!("\rprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(scan_deadline()));
            if !term.view.search.scan_pending() {
                completed = true;
                break;
            }
        }
        assert!(
            completed,
            "unrelated earlier edits must not prevent a truncated regex scan from publishing"
        );
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: MATCH_LIMIT,
                truncated: true,
            }
        );

        // If row 0 actually gains a match, the truncated prefix is repaired so
        // the new match on row 0 is included.
        term.process(b"\rprogress a");
        term.refresh_search_for_test(None);
        assert!(!term.view.search.scan_pending());
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        assert_eq!(term.view.search.matches[0].row, 0);
        assert!(term.view.search.truncated());
    }

    #[test]
    fn regex_search_does_not_rescan_unchanged_wrapped_successor_on_preceding_edit() {
        // Row 0 is an unwrapped progress indicator immediately above an
        // 8,000-character wrapped line. Once the search completes, updating
        // row 0 must only rescan row 0 so snapshots stay ready instead of
        // flipping back to `Pending`.
        let mut term = TestTerm::new(20, 500, 1_000, 16, 8);
        term.process(b"progress 0\r\n");
        term.process(&[b'a'; 8_000]);
        term.process(b"\x1b[1;1H");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a.*z|a"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 8_000,
                truncated: false,
            }
        );

        for step in 1..=50 {
            term.process(format!("\rprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(Instant::now()));
            assert!(
                !term.view.search.scan_pending(),
                "update {step} rescanned the unchanged wrapped line below"
            );
            assert_eq!(
                term.view.search.results(),
                SearchResults::Matches {
                    active_idx: 0,
                    count: 8_000,
                    truncated: false,
                }
            );
        }
    }

    #[test]
    fn regex_search_retries_incomplete_scan_after_earlier_budget_rows_evict() {
        // Two 2,500-`a` lines (32 rows each at 80 columns) exceed the 4 MiB
        // cumulative empty-match budget for `.*Z|` before reaching `Z` on the
        // following line. Scrollback holds 50 rows plus the 24-row viewport
        // (74 rows total), so the initial lines fit and appending lines later
        // evicts only the first 2,500-`a` line.
        let mut term = TestTerm::new(80, 24, 50, 16, 8);
        let line = "a".repeat(2_500);
        term.process(line.as_bytes());
        term.process(b"\r\n");
        term.process(line.as_bytes());
        term.process(b"\r\nZ\r\n");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*Z|"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::Incomplete);
        assert!(term.view.search.incomplete_from.is_some());

        // Evict the first 2,500-`a` line while keeping the second line and `Z`.
        for _ in 0..35 {
            term.process(b"x\r\n");
        }
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert!(term.view.search.incomplete_from.is_none());
    }

    #[test]
    fn regex_search_retries_incomplete_scan_when_archived_budget_block_evicts() {
        // Put the first 2,500-`a` line in an archived command block (33 rows)
        // and the second 2,500-`a` line plus `Z` in the active grid (35 rows).
        // With 60 scrollback rows plus a 24-row viewport (84 rows total), both
        // fit initially, and appending 25 lines evicts the archived block while
        // keeping the entire active block.
        let mut term = TestTerm::new(80, 24, 60, 16, 8);
        let line = "a".repeat(2_500);
        term.process(b"\x1b]133;A\x07$ cmd1\r\n\x1b]133;C\x07");
        term.process(line.as_bytes());
        term.process(b"\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ cmd2\r\n\x1b]133;C\x07");
        term.process(line.as_bytes());
        term.process(b"\r\nZ\r\n");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*Z|"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::Incomplete);
        assert!(
            term.view
                .search
                .incomplete_from
                .is_some_and(|stop| stop.prior_work.archived.is_some())
        );

        // Append enough lines for the active block alone to fill the 84-row
        // budget, evicting the archived block without popping active rows.
        for _ in 0..49 {
            term.process(b"x\r\n");
        }
        assert!(term.pane.active.archive.blocks().is_empty());
        assert_eq!(term.pane.active.grid.total_popped, 0);
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
    }

    #[test]
    fn regex_search_single_line_incomplete_does_not_retry_on_unrelated_eviction() {
        // When a single line alone exhausts the empty-match budget, evicting
        // unrelated earlier rows cannot let that line finish and must not keep
        // re-burning the budget.
        let mut term = TestTerm::new(80, 10, 60, 16, 8);
        // 3,000 `a` characters alone need ~4.5M empty-match work (> 4 MiB).
        let huge = "a".repeat(3_000);
        term.process(b"header\r\n");
        term.process(huge.as_bytes());
        term.process(b"\r\n");
        for _ in 0..20 {
            term.process(b"pad\r\n");
        }

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*Z|"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::Incomplete);
        assert_eq!(
            term.view.search.incomplete_from.map(|stop| stop.prior_work),
            Some(BudgetOrigin::default())
        );

        // Evicting `header` and appending more rows keeps the stopped line
        // intact without restarting a pending scan.
        for _ in 0..10 {
            term.process(b"more\r\n");
            term.refresh_search_for_test(Some(Instant::now()));
            assert!(!term.view.search.scan_pending());
            assert_eq!(term.view.search.results(), SearchResults::Incomplete);
        }
    }

    #[test]
    fn regex_search_preserves_progress_during_erase_in_line_progress_redraws() {
        // 8,000 wrapped `a` characters followed by a separate progress line
        // redrawn with `\r\x1b[K`. Erasing only the progress line must not
        // invalidate the unchanged wrapped line above it.
        let mut term = TestTerm::new(80, 24, 1_000, 16, 8);
        term.process(&[b'a'; 8_000]);
        term.process(b"\r\nprogress 0");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: term.view.search.active_index(),
                count: 8_000,
                truncated: false,
            }
        );

        for step in 1..=60 {
            term.process(format!("\r\x1b[Kprogress {step}").as_bytes());
            term.refresh_search_for_test(Some(Instant::now()));
            assert!(
                !term.view.search.scan_pending(),
                "erase-in-line progress redraw {step} rescanned the wrapped line"
            );
            assert_eq!(term.view.search.matches.len(), 8_000);
        }

        // Also verify `\x1b[K` on a wrapped line itself still updates matches
        // and breaks its soft wrap cleanly.
        let mut edit_term = TestTerm::new(8, 4, 20, 16, 8);
        edit_term.process(b"abcdefghijkl");
        edit_term.update_search(SearchAction::OpenRegex);
        edit_term.update_search(SearchAction::Append("efghij"));
        edit_term.refresh_search_for_test(None);
        assert_eq!(edit_term.view.search.matches.len(), 1);

        edit_term.process(b"\x1b[1;5H\x1b[K");
        edit_term.refresh_search_for_test(None);
        assert!(edit_term.view.search.matches.is_empty());
    }

    #[test]
    fn regex_search_retries_incomplete_scan_when_earlier_budget_line_is_edited() {
        // Two 2,200-`a` lines (28 rows each at 80 columns) exceed the 4 MiB
        // empty-match budget for `a+Y|Z|` before reaching `Z`. Replacing the
        // middle character of the first line with `b` halves its quadratic
        // suffix work so the live search must retry and find `Z`.
        let mut term = TestTerm::new(80, 64, 100, 16, 8);
        let line = "a".repeat(2_200);
        term.process(line.as_bytes());
        term.process(b"\r\n");
        term.process(line.as_bytes());
        term.process(b"\r\nZ\r\n");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("a+Y|Z|"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::Incomplete);

        // Replace character 1,100 (row 14, col 61 in 1-based CUP coordinates)
        // on the first wrapped line with `b`.
        term.process(b"\x1b[14;61Hb");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert!(term.view.search.incomplete_from.is_none());
    }

    #[test]
    fn regex_search_rescans_wrapped_predecessor_when_erased_tail_disappears() {
        // On a 5-column terminal, `abcdef` wraps onto row 1. Erasing row 1 and
        // moving the cursor home in one batch drops row 1 from the rendered
        // layout before the next snapshot; the wrapped predecessor on row 0
        // must still be rescanned so `^abcde$` matches.
        let mut term = TestTerm::new(5, 4, 20, 16, 8);
        term.process(b"abcdef");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("^abcde$"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::NoMatch);

        term.process(b"\x1b[2K\x1b[H");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert_eq!(
            term.view.search.matches,
            [MatchSpan {
                row: 0,
                start_col: 0,
                end_row: 0,
                end_col: 4,
            }]
        );
    }

    #[test]
    fn cursor_movement_evicting_archived_command_block_updates_live_search() {
        // With zero scrollback on a 5x4 terminal, moving the cursor to row 4
        // grows the active grid and evicts the archived command block holding
        // `hit`. Both literal and regex live searches must drop the evicted
        // match on the next refresh.
        for open in [SearchAction::Open, SearchAction::OpenRegex] {
            let mut term = TestTerm::new(5, 4, 0, 16, 8);
            term.process(b"hit\x1b]133;A\x07");

            term.update_search(open);
            term.update_search(SearchAction::Append("hit"));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.results(),
                SearchResults::Matches {
                    active_idx: 0,
                    count: 1,
                    truncated: false,
                }
            );

            term.process(b"\x1b[4;1H");
            term.refresh_search_for_test(None);
            assert_eq!(term.view.search.results(), SearchResults::NoMatch);
            assert!(term.view.search.matches.is_empty());
        }
    }

    #[test]
    fn cursor_growth_after_recycling_command_block_clears_stale_matches() {
        // After recycling scrollback on a 5x4 zero-scrollback terminal,
        // archiving the block and immediately expanding the new active grid
        // with CUP before the next snapshot re-exposes the old match's row ID.
        // Both literal and regex searches must drop the stale match.
        for open in [SearchAction::Open, SearchAction::OpenRegex] {
            let mut term = TestTerm::new(5, 4, 0, 16, 8);
            for _ in 0..7 {
                term.process(b"a\r\n");
            }
            term.process(b"hit");

            term.update_search(open);
            term.update_search(SearchAction::Append("hit"));
            term.refresh_search_for_test(None);
            assert_eq!(
                term.view.search.results(),
                SearchResults::Matches {
                    active_idx: 0,
                    count: 1,
                    truncated: false,
                }
            );

            term.process(b"\x1b]133;A\x07\x1b[4;1H");
            term.refresh_search_for_test(None);
            assert_eq!(term.view.search.results(), SearchResults::NoMatch);
            assert!(term.view.search.matches.is_empty());
        }
    }

    #[test]
    fn literal_truncated_search_rescans_when_preceding_wrap_breaks() {
        // 8,191 `aa` lines plus wrapped `xxxaaaa` at 4 columns fills
        // MATCH_LIMIT with a cross-row `aa` match and omits the final `aa` on
        // the `aaa` continuation row. Breaking the `xxxa` row's wrap with
        // `\x1b[K` must replace the stale cross-row match with the match on
        // `aaa` and clear truncation.
        let mut term = TestTerm::new(4, 10, 9_000, 16, 8);
        for _ in 0..8_191 {
            term.process(b"aa\r\n");
        }
        term.process(b"xxxaaaa");

        term.update_search(SearchAction::Open);
        term.update_search(SearchAction::Append("aa"));
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: term.view.search.active_index(),
                count: MATCH_LIMIT,
                truncated: true,
            }
        );

        // Move up to the `xxxa` row, column 4 (1-based) and erase to end of
        // line, removing the trailing `a` and breaking the wrap.
        term.process(b"\x1b[A\x1b[4G\x1b[K");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: term.view.search.active_index(),
                count: MATCH_LIMIT,
                truncated: false,
            }
        );
        assert_eq!(
            term.view.search.matches.back().copied(),
            Some(MatchSpan {
                row: 8_192,
                start_col: 0,
                end_row: 8_192,
                end_col: 1,
            })
        );
    }

    #[test]
    fn regex_search_rechecks_wrapped_tail_when_hidden_continuation_grows() {
        // Part 1: Incomplete stop on a wrapped line whose blank continuation
        // row was hidden must retry when text is written to that continuation.
        let mut term = TestTerm::new(100, 40, 100, 16, 8);
        term.process(&[b'a'; 3_001]);
        term.process(b"\x1b[2K\x1b[H");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append(".*Z|"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::Incomplete);

        term.process(b"\x1b[31;1HZ");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert!(term.view.search.incomplete_from.is_none());

        // Part 2: A suspended reverse DFA scan that already observed the
        // hidden tail as EndOfLine must discard that obsolete boundary when
        // the continuation row reappears with `Z`.
        let mut rev_term = TestTerm::new(100, 80, 100, 16, 8);
        rev_term.process(&[b'a'; 6_001]);
        rev_term.process(b"\x1b[2K\x1b[H");

        rev_term.update_search(SearchAction::OpenRegex);
        rev_term.update_search_with_deadline(SearchAction::Append("^a+$"), Instant::now());
        // Step with expired deadline until the active line scan has read row
        // 59 (`touched_end == 60`) and paused in the reverse scan.
        while rev_term
            .view
            .search
            .scan
            .as_ref()
            .is_some_and(|scan| scan.active_line_touched_end() != Some(60))
        {
            rev_term.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(rev_term.view.search.scan_pending());
        assert_eq!(
            rev_term
                .view
                .search
                .scan
                .as_ref()
                .and_then(SearchScan::active_line_touched_end),
            Some(60)
        );

        rev_term.process(b"\x1b[61;1HZ");
        rev_term.refresh_search_for_test(None);
        assert_eq!(rev_term.view.search.results(), SearchResults::NoMatch);
        assert!(rev_term.view.search.matches.is_empty());
    }

    #[test]
    fn cursor_movement_changing_rendered_extent_updates_wrapped_search() {
        // Part 1: Moving home hides a stored wrapped blank continuation row,
        // shortening the logical line so `head$` matches; moving back down
        // reveals it so `head$` no longer matches.
        let mut term = TestTerm::new(4, 4, 20, 16, 8);
        term.process(b"headabcde\x1b[2K\x1b[2;1H\x1b[4X");

        term.update_search(SearchAction::OpenRegex);
        term.update_search(SearchAction::Append("head$"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::NoMatch);

        term.process(b"\x1b[H");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );

        term.process(b"\x1b[2;1H");
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.results(), SearchResults::NoMatch);

        // Part 2: Revealing a stored wrapped blank row below an unwrapped line
        // makes its wrapped spaces searchable.
        let mut reveal = TestTerm::new(4, 4, 20, 16, 8);
        reveal.process(b"hi\r\nabcde\x1b[2K\x1b[2;1H\x1b[4X\x1b[H");

        reveal.update_search(SearchAction::Open);
        reveal.update_search(SearchAction::Append("    "));
        reveal.refresh_search_for_test(None);
        assert_eq!(reveal.view.search.results(), SearchResults::NoMatch);

        reveal.process(b"\x1b[2;1H");
        reveal.refresh_search_for_test(None);
        assert_eq!(
            reveal.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
    }

    #[test]
    fn literal_truncation_records_logical_line_start_across_budgeted_slices() {
        // A long wrapped prefix followed by > MATCH_LIMIT matches scanned
        // across multiple budgeted slices must record the true logical line
        // start (`0`) on `first_omitted` in O(1) without rewinding.
        let mut term = TestTerm::new(10, 20, 2_000, 16, 8);
        term.process(&[b'x'; 5_000]);
        term.process(&[b'a'; MATCH_LIMIT + 1]);

        term.update_search(SearchAction::Open);
        term.update_search_with_deadline(SearchAction::Append("a"), Instant::now());
        let mut slices = 0usize;
        while term.view.search.scan_pending() {
            term.refresh_search_for_test(Some(Instant::now()));
            slices += 1;
        }
        assert!(slices > 1, "expected multi-slice budgeted scan");
        assert_eq!(term.view.search.matches.len(), MATCH_LIMIT);
        let omitted = term
            .view
            .search
            .first_omitted
            .expect("expected literal truncation");
        assert_eq!(omitted.line_start, 0);
        assert!(omitted.span.row >= 500);
    }

    #[test]
    fn regex_search_refunds_discarded_line_budget_on_mid_scan_edit() {
        // A 2,500-`a` line (~3.1M empty-match work for `.*Z|`) followed by `Z`
        // fits within the 4 MiB empty-match budget, but scanning halfway and
        // restarting without refunding the discarded line's work would double-
        // charge it past 4 MiB and leave the search `Incomplete`.
        let mut term = TestTerm::new(80, 40, 100, 16, 8);
        let line = "a".repeat(2_500);
        term.process(line.as_bytes());
        term.process(b"\r\nZ\r\n");

        term.update_search(SearchAction::OpenRegex);
        term.update_search_with_deadline(SearchAction::Append(".*Z|"), Instant::now());
        // Advance about halfway through the 2,500-`a` line while keeping the
        // scan pending on row 0.
        for _ in 0..800 {
            term.refresh_search_for_test(Some(Instant::now()));
        }
        assert!(term.view.search.scan_pending());
        assert!(
            term.view
                .search
                .scan
                .as_ref()
                .is_some_and(SearchScan::has_in_progress_regex_line)
        );

        // Overwrite the first character mid-scan so `prepare_scan` discards
        // and restarts the active line.
        term.process(b"\x1b[1;1Ha");
        term.refresh_search_for_test(None);
        assert_eq!(
            term.view.search.results(),
            SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            }
        );
        assert!(term.view.search.incomplete_from.is_none());
    }

    #[test]
    fn regex_search_preserves_progress_across_esc_save_restore_and_cursor_visibility_redraws() {
        // Progress redraws wrapped in DECSC/DECRC (`\x1b7` / `\x1b8`), cursor
        // hide/show (`\x1b[?25l` / `\x1b[?25h`), and synchronized output
        // (`\x1b[?2026h` / `\x1b[?2026l`) on a separate line must not
        // invalidate an unchanged wrapped line above it.
        for seq in [
            "\x1b7\r\x1b[Kprogress {}\x1b8",
            "\x1b[?25l\r\x1b[Kprogress {}\x1b[?25h",
            "\x1b[?2026h\r\x1b[Kprogress {}\x1b[?2026l",
        ] {
            let mut term = TestTerm::new(20, 40, 200, 16, 8);
            term.process(&[b'a'; 200]);
            term.process(b"\r\nprogress 0");

            term.update_search(SearchAction::OpenRegex);
            term.update_search_with_deadline(SearchAction::Append("a.*Z|a"), Instant::now());
            let mut finished = false;
            for step in 1..=500 {
                if step % 15 == 0 {
                    let update = seq.replace("{}", &step.to_string());
                    term.process(update.as_bytes());
                }
                term.refresh_search_for_test(Some(Instant::now()));
                if !term.view.search.scan_pending() {
                    finished = true;
                    break;
                }
            }
            assert!(
                finished,
                "cursor/mode redraw sequence {seq:?} starved the wrapped regex scan"
            );
            assert_eq!(term.view.search.matches.len(), 200);
        }
    }
}
