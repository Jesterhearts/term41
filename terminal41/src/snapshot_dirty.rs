use std::ops::Range;

use crate::ClientView;
use crate::MouseTracking;
use crate::PaneCore;
use crate::ShellIntegrationPhase;
use crate::pane::EditedRegionRef;
use crate::pane::SearchInvalidation;
use crate::pane::SnapshotInvalidation;
use crate::screen;
use crate::snapshot::SnapshotState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotDirtyScope {
    None,
    CursorRows,
    All,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum SearchDirtyScope {
    None,
    CursorRows,
    Snapshot,
    Document,
}

#[derive(Clone, Copy)]
pub(crate) struct DirtyHint {
    pub(crate) snapshot: SnapshotDirtyScope,
    pub(crate) search: SearchDirtyScope,
}

impl DirtyHint {
    pub(crate) const CURSOR_ROWS: Self = Self {
        snapshot: SnapshotDirtyScope::CursorRows,
        search: SearchDirtyScope::Snapshot,
    };
    pub(crate) const MARKS: Self = Self {
        snapshot: SnapshotDirtyScope::All,
        search: SearchDirtyScope::None,
    };
    pub(crate) const NONE: Self = Self {
        snapshot: SnapshotDirtyScope::None,
        search: SearchDirtyScope::None,
    };
    pub(crate) const PAGE: Self = Self {
        snapshot: SnapshotDirtyScope::All,
        search: SearchDirtyScope::Document,
    };
    pub(crate) const SCREEN: Self = Self {
        snapshot: SnapshotDirtyScope::All,
        search: SearchDirtyScope::Snapshot,
    };
}

pub(crate) struct ReadingAnchor {
    position: screen::ReadingPosition,
    shape: screen::ReadingShape,
}

impl ReadingAnchor {
    pub(crate) fn capture(
        pane: &PaneCore,
        view: &ClientView,
    ) -> Option<Self> {
        Some(Self {
            position: screen::reading_position(
                &pane.active,
                &pane.viewport,
                view.viewport_offset(pane),
            )?,
            shape: screen::reading_shape(&pane.active, &pane.viewport),
        })
    }

    pub(crate) fn restore(
        self,
        pane: &PaneCore,
        view: &mut ClientView,
    ) {
        if !pane.active.is_alternate()
            && self.shape.may_have_changed(&pane.active, &pane.viewport)
            && screen::restore_reading_position(
                &pane.active,
                &pane.viewport,
                &mut view.viewport_offset,
                Some(self.position),
            )
        {
            view.snapshot.mark_all();
        }
    }
}

/// Zero-allocation reading-position snapshot when 0 or 1 attached views are
/// scrolled back, falling back to a `Vec` only when multiple views are
/// scrolled back simultaneously.
pub(crate) enum ReadingAnchors {
    None,
    One { index: usize, anchor: ReadingAnchor },
    Many(Vec<Option<ReadingAnchor>>),
}

impl ReadingAnchors {
    pub(crate) fn capture(
        pane: &PaneCore,
        views: &[ClientView],
    ) -> Self {
        if views.is_empty()
            || pane.active.is_alternate()
            || screen::page_memory_active(&pane.active)
        {
            return Self::None;
        }
        let mut first: Option<(usize, ReadingAnchor)> = None;
        for (index, view) in views.iter().enumerate() {
            if view.viewport_offset == 0 {
                continue;
            }
            let Some(anchor) = ReadingAnchor::capture(pane, view) else {
                continue;
            };
            if let Some((first_idx, first_anchor)) = first.take() {
                let mut many: Vec<Option<ReadingAnchor>> = (0..views.len()).map(|_| None).collect();
                many[first_idx] = Some(first_anchor);
                many[index] = Some(anchor);
                for (rest_idx, rest_view) in views.iter().enumerate().skip(index + 1) {
                    if rest_view.viewport_offset != 0 {
                        many[rest_idx] = ReadingAnchor::capture(pane, rest_view);
                    }
                }
                return Self::Many(many);
            }
            first = Some((index, anchor));
        }
        match first {
            Some((index, anchor)) => Self::One { index, anchor },
            None => Self::None,
        }
    }

    pub(crate) fn restore(
        &mut self,
        pane: &PaneCore,
        views: &mut [ClientView],
    ) {
        if pane.active.is_alternate() {
            return;
        }
        match std::mem::replace(self, Self::None) {
            Self::None => {}
            Self::One { index, anchor } => {
                if let Some(view) = views.get_mut(index) {
                    anchor.restore(pane, view);
                }
            }
            Self::Many(anchors) => {
                for (anchor, view) in anchors.into_iter().zip(views.iter_mut()) {
                    if let Some(anchor) = anchor {
                        anchor.restore(pane, view);
                    }
                }
            }
        }
    }

    pub(crate) fn take_position_for(
        &mut self,
        target: usize,
    ) -> Option<screen::ReadingPosition> {
        match self {
            Self::None => None,
            Self::One { index, .. } if *index == target => {
                match std::mem::replace(self, Self::None) {
                    Self::One { anchor, .. } => Some(anchor.position),
                    _ => unreachable!(),
                }
            }
            Self::One { .. } => None,
            Self::Many(anchors) => anchors
                .get_mut(target)
                .and_then(Option::take)
                .map(|anchor| anchor.position),
        }
    }
}

pub(crate) struct ProtocolBaseline {
    dirty: SnapshotDirtyBaseline,
    reading: ReadingAnchors,
    primary_reset_epoch_before: u64,
}

impl ProtocolBaseline {
    pub(crate) fn capture(
        pane: &PaneCore,
        views: &[ClientView],
        preserve_reading: bool,
    ) -> Self {
        let single_view = match views {
            [single] => Some(single),
            _ => None,
        };
        let mut dirty = snapshot_dirty_baseline(pane, single_view);
        if let Some(view) = single_view {
            capture_cursor_row(view, &mut dirty);
        }
        let reading = if preserve_reading {
            ReadingAnchors::capture(pane, views)
        } else {
            ReadingAnchors::None
        };
        Self {
            dirty,
            reading,
            primary_reset_epoch_before: pane.primary_screen().scrollback_reset_epoch,
        }
    }

    pub(crate) fn reconcile(
        mut self,
        pane: &mut PaneCore,
        views: &mut [ClientView],
        hint: DirtyHint,
    ) {
        if pane.primary_screen().scrollback_reset_epoch != self.primary_reset_epoch_before {
            for view in views.iter_mut() {
                view.on_scrollback_reset();
            }
        }
        if hint.snapshot != SnapshotDirtyScope::None {
            self.reading.restore(pane, views);
        }
        reconcile_after_action(pane, views, self.dirty, hint.snapshot, hint.search);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotDirtyBaseline {
    active_display: screen::ActiveDisplay,
    cursor_row: u32,
    cursor_col: u32,
    cursor_row_wrapped: bool,
    cursor_snapshot_row: Option<u32>,
    scroll_bottom: u32,
    full_scroll_region: bool,
    screen_epoch: u64,
    grid_rows_len: usize,
    total_popped: usize,
    document_origin: u64,
    page_memory: bool,
    viewport_top: usize,
    viewport_rows: u32,
    viewport_cols: u32,
    offset: u32,
    total_rows: u32,
    status_line_row: Option<u32>,
}

/// Lightweight per-action input-context summary checked inside
/// `apply::begin_action` / `finish_action` without row scans or hash lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputContextState {
    on_alt_screen: bool,
    app_cursor_keys: bool,
    app_keypad: bool,
    bracketed_paste: bool,
    mouse_tracking: MouseTracking,
    shell_integration_phase: ShellIntegrationPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ViewInputContext {
    search_active: bool,
    has_selection: bool,
    has_selection_anchor: bool,
    viewport_offset: u32,
}

impl ViewInputContext {
    fn capture(
        pane: &PaneCore,
        view: &ClientView,
    ) -> Self {
        Self {
            search_active: view.search().is_active(),
            has_selection: view.has_selection(),
            has_selection_anchor: view.selection().is_some(),
            viewport_offset: view.viewport_offset(pane),
        }
    }
}

#[derive(Debug)]
enum ViewLocalBaseline {
    None,
    One(ViewInputContext),
    Many(Vec<ViewInputContext>),
}

/// Zero-allocation baseline for view-local [`crate::InputMirror`] fields across
/// zero or one attached views (spilling to a `Vec` only when multiple views
/// are attached).
#[derive(Debug)]
pub(crate) struct ViewInputContextBaseline(ViewLocalBaseline);

impl ViewInputContextBaseline {
    pub(crate) fn capture(
        pane: &PaneCore,
        views: &[ClientView],
    ) -> Self {
        Self(match views {
            [] => ViewLocalBaseline::None,
            [single] => ViewLocalBaseline::One(ViewInputContext::capture(pane, single)),
            many => ViewLocalBaseline::Many(
                many.iter()
                    .map(|view| ViewInputContext::capture(pane, view))
                    .collect(),
            ),
        })
    }

    pub(crate) fn changed(
        &self,
        pane: &PaneCore,
        views: &[ClientView],
    ) -> bool {
        match (&self.0, views) {
            (ViewLocalBaseline::None, []) => false,
            (ViewLocalBaseline::One(before), [single]) => {
                *before != ViewInputContext::capture(pane, single)
            }
            (ViewLocalBaseline::Many(before), many) if before.len() == many.len() => before
                .iter()
                .zip(many.iter())
                .any(|(prev, view)| *prev != ViewInputContext::capture(pane, view)),
            _ => true,
        }
    }
}

fn mark_snapshot_cursor_rows(
    snapshot: &mut SnapshotState,
    before: SnapshotDirtyBaseline,
    after: SnapshotDirtyBaseline,
) {
    match (before.cursor_snapshot_row, after.cursor_snapshot_row) {
        (Some(before_row), Some(after_row)) => snapshot.mark_rows(before_row, after_row),
        (Some(row), None) | (None, Some(row)) => snapshot.mark_row(row),
        (None, None) => {}
    }
}

pub(crate) fn snapshot_dirty_baseline(
    pane: &PaneCore,
    view: Option<&ClientView>,
) -> SnapshotDirtyBaseline {
    let status_line_row = crate::screen::status_line_row(&pane.active).map(|_| pane.viewport.rows);
    let viewport_top = screen::screen_viewport(&pane.active, &pane.viewport)
        .top_index(pane.active.grid.rows.len());
    let cursor_row_wrapped = pane.active.active_display == screen::ActiveDisplay::Main
        && pane
            .active
            .grid
            .rows
            .get(viewport_top + pane.active.cursor.row as usize)
            .is_some_and(|row| row.wrapped);
    SnapshotDirtyBaseline {
        active_display: pane.active.active_display,
        cursor_row: pane.active.cursor.row,
        cursor_col: pane.active.cursor.col,
        cursor_row_wrapped,
        cursor_snapshot_row: None,
        scroll_bottom: pane.active.scroll_bottom,
        full_scroll_region: pane.active.scroll_top == 0
            && pane.active.scroll_bottom == pane.viewport.rows - 1
            && pane.active.left_margin == 0
            && pane.active.right_margin == pane.viewport.cols - 1,
        screen_epoch: pane.images.screen_epoch,
        grid_rows_len: pane.active.grid.rows.len(),
        total_popped: pane.active.grid.total_popped,
        document_origin: screen::active_document_offset(&pane.active),
        viewport_top,
        page_memory: screen::page_memory_active(&pane.active),
        viewport_rows: pane.viewport.rows,
        viewport_cols: pane.viewport.cols,
        offset: view.map_or(0, |view| view.viewport_offset(pane)),
        total_rows: pane.viewport.rows + u32::from(status_line_row.is_some()),
        status_line_row,
    }
}

pub(crate) fn capture_cursor_row(
    view: &ClientView,
    baseline: &mut SnapshotDirtyBaseline,
) {
    if baseline.active_display == screen::ActiveDisplay::Main {
        let row = baseline.viewport_top + baseline.cursor_row as usize;
        // Mark coordinates in the consumer's current layout. Publishing will
        // invalidate all rows if its dimensions or viewport top changed.
        baseline.cursor_snapshot_row = view.snapshot.published_active_row(row);
    }
}

pub(crate) fn input_context_state(pane: &PaneCore) -> InputContextState {
    InputContextState {
        on_alt_screen: pane.active.is_alternate,
        app_cursor_keys: pane.active.app_cursor_keys,
        app_keypad: pane.active.app_keypad,
        bracketed_paste: pane.modes.bracketed_paste,
        mouse_tracking: pane.modes.mouse_tracking,
        shell_integration_phase: pane.metadata.shell_integration_phase,
    }
}

pub(crate) fn reconcile_after_action(
    pane: &mut PaneCore,
    views: &mut [ClientView],
    before: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
) {
    reconcile_command_metadata(pane);
    let sized_text_changed = std::mem::take(&mut pane.active.grid.edits.sized_text_changed);
    let predecessor = pane.active.grid.edits.combined_predecessor_row.take();
    let changed_wrap_rows = pane.active.grid.edits.changed_wrap_rows.take();

    match views {
        [] => {
            pane.active.grid.edits.scrolled_rows.clear();
            pane.active.grid.edits.damaged_rows.clear();
            pane.active.grid.edits.mutated_rows.clear();
        }
        [single] => {
            if !pane.active.grid.edits.damaged_rows.is_empty() {
                let damaged = &mut pane.active.grid.edits.damaged_rows;
                damaged.sort_unstable_by_key(|damage| damage.row);
                damaged.dedup_by_key(|damage| damage.row);
            }
            let mut selection_cleared =
                single.invalidate_scrolled_selection(pane, &pane.active.grid.edits.scrolled_rows);
            if !selection_cleared && !pane.active.grid.edits.damaged_rows.is_empty() {
                selection_cleared |=
                    single.invalidate_damaged_selection(pane, &pane.active.grid.edits.damaged_rows);
            }
            pane.active.grid.edits.scrolled_rows.clear();
            pane.active.grid.edits.damaged_rows.clear();
            pane.active.grid.edits.mutated_rows.clear();
            if selection_cleared {
                pane.sync_view_tracking(std::slice::from_ref(single));
            }
            if scope != SnapshotDirtyScope::None {
                let after = snapshot_dirty_baseline(pane, Some(&*single));
                let predecessor_local =
                    predecessor.and_then(|row| row.checked_sub(after.total_popped));
                let extra_row = predecessor_local
                    .map(|row| after.document_origin + (after.total_popped + row) as u64);
                let wrap_rows = changed_wrap_rows.as_ref().map(|rows| {
                    after.document_origin + rows.start as u64
                        ..after.document_origin + rows.end as u64
                });
                let need_search = matches!(search_scope, SearchDirtyScope::Document)
                    || (single.search.is_active() && !single.search.query().is_empty());
                let search = if need_search {
                    compute_search_invalidation(
                        before,
                        after,
                        scope,
                        search_scope,
                        sized_text_changed,
                    )
                } else {
                    SearchInvalidation::None
                };
                invalidate_single_view_after_action(
                    single,
                    before,
                    after,
                    scope,
                    sized_text_changed,
                    predecessor_local,
                    extra_row,
                    wrap_rows,
                    &search,
                );
            }
        }
        many => {
            let after = snapshot_dirty_baseline(pane, None);
            let predecessor_local = predecessor.and_then(|row| row.checked_sub(after.total_popped));
            let extra_row = predecessor_local
                .map(|row| after.document_origin + (after.total_popped + row) as u64);
            let wrap_rows = changed_wrap_rows.as_ref().map(|rows| {
                after.document_origin + rows.start as u64..after.document_origin + rows.end as u64
            });
            let edited_region =
                (!pane.active.grid.edits.mutated_rows.is_empty()).then_some(EditedRegionRef {
                    region: &pane.active.grid.edits.mutated_rows,
                    doc_origin: after.document_origin,
                });
            let bounds_may_have_shrunk = after.total_popped != before.total_popped
                || after.grid_rows_len < before.grid_rows_len
                || after.document_origin != before.document_origin;
            let search = if scope != SnapshotDirtyScope::None
                && (matches!(search_scope, SearchDirtyScope::Document)
                    || many
                        .iter()
                        .any(|view| view.search.is_active() && !view.search.query().is_empty()))
            {
                compute_search_invalidation(before, after, scope, search_scope, sized_text_changed)
            } else {
                SearchInvalidation::None
            };
            let snapshot_inv = (scope != SnapshotDirtyScope::None).then(|| {
                compute_snapshot_invalidation(
                    before,
                    after,
                    scope,
                    sized_text_changed,
                    wrap_rows.is_some(),
                )
            });

            let mut any_selection_cleared = false;
            for view in many.iter_mut() {
                if view.selection.is_some()
                    && (view
                        .invalidate_scrolled_selection(pane, &pane.active.grid.edits.scrolled_rows)
                        || view.invalidate_mutated_selection(
                            pane,
                            edited_region,
                            wrap_rows.as_ref(),
                            sized_text_changed,
                            bounds_may_have_shrunk,
                        ))
                {
                    any_selection_cleared = true;
                }
                if let Some(snapshot_inv) = snapshot_inv {
                    view.apply_search_invalidation(&search, extra_row, wrap_rows.as_ref());
                    view.apply_snapshot_invalidation(snapshot_inv, extra_row);
                }
            }
            pane.active.grid.edits.scrolled_rows.clear();
            pane.active.grid.edits.damaged_rows.clear();
            pane.active.grid.edits.mutated_rows.clear();
            if any_selection_cleared {
                pane.sync_view_tracking(many);
            }
        }
    }
}

fn compute_snapshot_invalidation(
    before: SnapshotDirtyBaseline,
    after: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    sized_text_changed: bool,
    wrap_rows_changed: bool,
) -> SnapshotInvalidation {
    if scope != SnapshotDirtyScope::CursorRows
        || sized_text_changed
        || wrap_rows_changed
        || before.grid_rows_len != after.grid_rows_len
        || before.total_popped != after.total_popped
        || before.document_origin != after.document_origin
        || before.viewport_top != after.viewport_top
        || before.viewport_rows != after.viewport_rows
        || before.viewport_cols != after.viewport_cols
        || before.total_rows != after.total_rows
        || before.status_line_row != after.status_line_row
        || before.active_display != after.active_display
    {
        return SnapshotInvalidation::All;
    }
    match before.active_display {
        screen::ActiveDisplay::Main => {
            let first = before.document_origin
                + (before.total_popped + before.viewport_top) as u64
                + u64::from(before.cursor_row);
            let last = after.document_origin
                + (after.total_popped + after.viewport_top) as u64
                + u64::from(after.cursor_row);
            SnapshotInvalidation::DocumentRows {
                first: first.min(last),
                last: first.max(last),
            }
        }
        screen::ActiveDisplay::Status => SnapshotInvalidation::StatusLine,
    }
}

pub(crate) fn reconcile_command_metadata(pane: &mut PaneCore) {
    let edits = &mut pane.active.grid.edits;
    let mut overwritten = std::mem::take(&mut edits.command_cells_touched)
        .then(|| edits.command_cells.take().map(|(prompt, _)| prompt))
        .flatten();
    let shifted = !edits.row_shifts.is_empty();
    for shift in edits.row_shifts.drain(..) {
        if !pane.active.is_alternate {
            crate::prompt::shift_command_metadata(&mut pane.metadata, &shift);
            overwritten = overwritten.and_then(|row| shift.map(row));
        }
    }
    if !pane.active.is_alternate {
        if let Some(prompt_row) = overwritten {
            crate::prompt::invalidate_overwritten_command_cells(pane, prompt_row);
        }
        if shifted {
            crate::prompt::refresh_command_cell_watch(&mut pane.active, &pane.metadata);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn invalidate_single_view_after_action(
    view: &mut ClientView,
    before: SnapshotDirtyBaseline,
    mut after: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    sized_text_changed: bool,
    predecessor: Option<usize>,
    extra_row: Option<u64>,
    wrap_rows: Option<Range<u64>>,
    search: &SearchInvalidation,
) {
    view.apply_search_invalidation(search, extra_row, wrap_rows.as_ref());
    match scope {
        SnapshotDirtyScope::None => return,
        SnapshotDirtyScope::All => {
            view.snapshot.mark_all();
            return;
        }
        SnapshotDirtyScope::CursorRows => {}
    }
    if sized_text_changed
        // Captured selections depend on wrap metadata outside the cursor row.
        || wrap_rows.is_some()
        || before.grid_rows_len != after.grid_rows_len
        || before.total_popped != after.total_popped
        || before.viewport_top != after.viewport_top
        || before.viewport_rows != after.viewport_rows
        || before.viewport_cols != after.viewport_cols
        || before.offset != after.offset
        || before.total_rows != after.total_rows
        || before.status_line_row != after.status_line_row
    {
        view.snapshot.mark_all();
        return;
    }
    capture_cursor_row(view, &mut after);
    if let Some(row) = predecessor {
        let absolute = (after.total_popped + row) as u64;
        view.snapshot
            .mark_sticky_prompt_if_touched(absolute, absolute);
        if let Some(published) = view.snapshot.published_active_row(row) {
            view.snapshot.mark_row(published);
        }
    }

    match before.active_display {
        screen::ActiveDisplay::Main => {
            let first =
                (before.total_popped + before.viewport_top) as u64 + u64::from(before.cursor_row);
            let last =
                (after.total_popped + after.viewport_top) as u64 + u64::from(after.cursor_row);
            view.snapshot
                .mark_sticky_prompt_if_touched(first.min(last), first.max(last));
            mark_snapshot_cursor_rows(&mut view.snapshot, before, after);
        }
        screen::ActiveDisplay::Status => {
            if let Some(row) = before.status_line_row.or(after.status_line_row) {
                view.snapshot.mark_row(row);
            }
        }
    }

    if after.active_display != before.active_display {
        view.snapshot.mark_all();
    }
}

fn compute_search_invalidation(
    before: SnapshotDirtyBaseline,
    after: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
    sized_text_changed: bool,
) -> SearchInvalidation {
    if matches!(search_scope, SearchDirtyScope::Document)
        || sized_text_changed
        || before.screen_epoch != after.screen_epoch
        || before.page_memory != after.page_memory
        || (after.page_memory && before.viewport_top != after.viewport_top)
        || before.viewport_rows != after.viewport_rows
        || before.document_origin > after.document_origin
        || before.viewport_cols != after.viewport_cols
    {
        return SearchInvalidation::Full;
    }
    let before_end = before.document_origin + (before.total_popped + before.grid_rows_len) as u64;
    let after_end = after.document_origin + (after.total_popped + after.grid_rows_len) as u64;
    if before.document_origin < after.document_origin {
        // Appending a command keeps the older archived row IDs. The former
        // active block can lose padding and its recycling offset, so repair
        // that part of the document through both the old and new active grids.
        return SearchInvalidation::Rows(before.document_origin..before_end.max(after_end));
    }
    if before.total_popped > after.total_popped {
        return SearchInvalidation::Full;
    }
    let before_top = before.document_origin + (before.total_popped + before.viewport_top) as u64;
    let after_top = after.document_origin + (after.total_popped + after.viewport_top) as u64;
    if matches!(search_scope, SearchDirtyScope::None) {
        if after_end > before_end {
            // Cursor-driven grid growth can re-expose row IDs that belonged to
            // a recycled active block before the next snapshot runs.
            return SearchInvalidation::Rows(before_end..after_end);
        }
        return SearchInvalidation::None;
    }
    if matches!(search_scope, SearchDirtyScope::Snapshot) && scope == SnapshotDirtyScope::All {
        SearchInvalidation::Rows(
            before_top.min(after_top)
                ..(before_top + u64::from(before.viewport_rows))
                    .max(after_top + u64::from(after.viewport_rows)),
        )
    } else if before.active_display == screen::ActiveDisplay::Main {
        let before_row = before_top + u64::from(before.cursor_row);
        let after_row = after_top + u64::from(after.cursor_row);
        let start = before_row.min(after_row);
        let end = before_row.max(after_row) + 1;
        // When an edit stays on one unwrapped row without wrapping or breaking
        // a wrap, the hard-line successor cannot change.
        let single_unwrapped_row = before_top == after_top
            && before.grid_rows_len == after.grid_rows_len
            && before_row == after_row
            && !before.cursor_row_wrapped
            && !after.cursor_row_wrapped;
        if single_unwrapped_row {
            SearchInvalidation::UnwrappedRows(start..end)
        } else {
            SearchInvalidation::Rows(start..end)
        }
    } else {
        SearchInvalidation::None
    }
}
