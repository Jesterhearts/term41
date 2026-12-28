use crate::MouseTracking;
use crate::ShellIntegrationPhase;
use crate::Terminal;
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
    pub(crate) fn capture(terminal: &Terminal) -> Option<Self> {
        Some(Self {
            position: screen::reading_position(
                &terminal.active,
                &terminal.viewport,
                terminal.viewport_offset(),
            )?,
            shape: screen::reading_shape(&terminal.active, &terminal.viewport),
        })
    }

    pub(crate) fn restore(
        self,
        terminal: &mut Terminal,
    ) {
        if terminal.sync_scrollback_reset_epoch() {
            return;
        }
        if !terminal.active.is_alternate()
            && self
                .shape
                .may_have_changed(&terminal.active, &terminal.viewport)
            && screen::restore_reading_position(
                &terminal.active,
                &terminal.viewport,
                &mut terminal.viewport_offset,
                Some(self.position),
            )
        {
            terminal.snapshot.mark_all();
        }
    }
}

pub(crate) struct ProtocolBaseline {
    dirty: SnapshotDirtyBaseline,
    reading: Option<ReadingAnchor>,
}

impl ProtocolBaseline {
    pub(crate) fn capture(
        terminal: &Terminal,
        preserve_reading: bool,
    ) -> Self {
        let mut dirty = snapshot_dirty_baseline(terminal);
        capture_cursor_row(terminal, &mut dirty);
        Self {
            dirty,
            reading: preserve_reading
                .then(|| ReadingAnchor::capture(terminal))
                .flatten(),
        }
    }

    pub(crate) fn reconcile(
        self,
        terminal: &mut Terminal,
        hint: DirtyHint,
    ) {
        if hint.snapshot != SnapshotDirtyScope::None
            && let Some(reading) = self.reading
        {
            reading.restore(terminal);
        }
        reconcile_after_action(terminal, self.dirty, hint.snapshot, hint.search);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputContextState {
    on_alt_screen: bool,
    app_cursor_keys: bool,
    app_keypad: bool,
    bracketed_paste: bool,
    mouse_tracking: MouseTracking,
    shell_integration_phase: ShellIntegrationPhase,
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

pub(crate) fn snapshot_dirty_baseline(terminal: &Terminal) -> SnapshotDirtyBaseline {
    let status_line_row =
        crate::screen::status_line_row(&terminal.active).map(|_| terminal.viewport.rows);
    let viewport_top = screen::screen_viewport(&terminal.active, &terminal.viewport)
        .top_index(terminal.active.grid.rows.len());
    let cursor_row_wrapped = terminal.active.active_display == screen::ActiveDisplay::Main
        && terminal
            .active
            .grid
            .rows
            .get(viewport_top + terminal.active.cursor.row as usize)
            .is_some_and(|row| row.wrapped);
    SnapshotDirtyBaseline {
        active_display: terminal.active.active_display,
        cursor_row: terminal.active.cursor.row,
        cursor_col: terminal.active.cursor.col,
        cursor_row_wrapped,
        cursor_snapshot_row: None,
        scroll_bottom: terminal.active.scroll_bottom,
        full_scroll_region: terminal.active.scroll_top == 0
            && terminal.active.scroll_bottom == terminal.viewport.rows - 1
            && terminal.active.left_margin == 0
            && terminal.active.right_margin == terminal.viewport.cols - 1,
        screen_epoch: terminal.images.screen_epoch,
        grid_rows_len: terminal.active.grid.rows.len(),
        total_popped: terminal.active.grid.total_popped,
        document_origin: screen::active_document_offset(&terminal.active),
        viewport_top,
        page_memory: screen::page_memory_active(&terminal.active),
        viewport_rows: terminal.viewport.rows,
        viewport_cols: terminal.viewport.cols,
        offset: terminal.viewport_offset(),
        total_rows: terminal.viewport.rows + u32::from(status_line_row.is_some()),
        status_line_row,
    }
}

pub(crate) fn capture_cursor_row(
    terminal: &Terminal,
    baseline: &mut SnapshotDirtyBaseline,
) {
    if baseline.active_display == screen::ActiveDisplay::Main {
        let row = baseline.viewport_top + baseline.cursor_row as usize;
        // Mark coordinates in the consumer's current layout. Publishing will
        // invalidate all rows if its dimensions or viewport top changed.
        baseline.cursor_snapshot_row = terminal.snapshot.published_active_row(row);
    }
}

pub(crate) fn input_context_state(terminal: &Terminal) -> InputContextState {
    InputContextState {
        on_alt_screen: terminal.active.is_alternate,
        app_cursor_keys: terminal.active.app_cursor_keys,
        app_keypad: terminal.active.app_keypad,
        bracketed_paste: terminal.modes.bracketed_paste,
        mouse_tracking: terminal.modes.mouse_tracking,
        shell_integration_phase: terminal.metadata.shell_integration_phase,
    }
}

pub(crate) fn reconcile_after_action(
    terminal: &mut Terminal,
    before: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
) {
    terminal.sync_scrollback_reset_epoch();
    reconcile_command_metadata(terminal);
    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    invalidate_after_action(terminal, before, scope, search_scope);
}

pub(crate) fn reconcile_command_metadata(terminal: &mut Terminal) {
    let edits = &mut terminal.active.grid.edits;
    let mut overwritten = std::mem::take(&mut edits.command_cells_touched)
        .then(|| edits.command_cells.take().map(|(prompt, _)| prompt))
        .flatten();
    let shifted = !edits.row_shifts.is_empty();
    for shift in edits.row_shifts.drain(..) {
        if !terminal.active.is_alternate {
            crate::prompt::shift_command_metadata(&mut terminal.metadata, &shift);
            overwritten = overwritten.and_then(|row| shift.map(row));
        }
    }
    if !terminal.active.is_alternate {
        if let Some(prompt_row) = overwritten {
            crate::prompt::invalidate_overwritten_command_cells(terminal, prompt_row);
        }
        if shifted {
            crate::prompt::refresh_command_cell_watch(&mut terminal.active, &terminal.metadata);
        }
    }
}

fn invalidate_after_action(
    terminal: &mut Terminal,
    before: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
) {
    let sized_text_changed = std::mem::take(&mut terminal.active.grid.edits.sized_text_changed);
    let predecessor = terminal.active.grid.edits.combined_predecessor_row.take();
    let changed_wrap_rows = terminal.active.grid.edits.changed_wrap_rows.take();
    if scope == SnapshotDirtyScope::None {
        return;
    }
    let mut after = snapshot_dirty_baseline(terminal);
    let predecessor = predecessor.and_then(|row| row.checked_sub(after.total_popped));
    if matches!(search_scope, SearchDirtyScope::Document) {
        terminal.search.invalidate();
    } else if terminal.search.is_active() && !terminal.search.query().is_empty() {
        mark_search_dirty(
            terminal,
            before,
            after,
            scope,
            search_scope,
            sized_text_changed,
        );
        if let Some(row) = predecessor {
            let row = after.document_origin + (after.total_popped + row) as u64;
            terminal.search.invalidate_rows(row..row + 1);
        }
        if let Some(rows) = &changed_wrap_rows {
            terminal.search.invalidate_rows(
                after.document_origin + rows.start as u64..after.document_origin + rows.end as u64,
            );
        }
    }
    match scope {
        SnapshotDirtyScope::None => return,
        SnapshotDirtyScope::All => {
            terminal.snapshot.mark_all();
            return;
        }
        SnapshotDirtyScope::CursorRows => {}
    }
    if sized_text_changed
        // Captured selections depend on wrap metadata outside the cursor row.
        || changed_wrap_rows.is_some()
        || before.grid_rows_len != after.grid_rows_len
        || before.total_popped != after.total_popped
        || before.viewport_top != after.viewport_top
        || before.viewport_rows != after.viewport_rows
        || before.viewport_cols != after.viewport_cols
        || before.offset != after.offset
        || before.total_rows != after.total_rows
        || before.status_line_row != after.status_line_row
    {
        terminal.snapshot.mark_all();
        return;
    }
    capture_cursor_row(terminal, &mut after);
    if let Some(row) = predecessor {
        let absolute = (after.total_popped + row) as u64;
        terminal
            .snapshot
            .mark_sticky_prompt_if_touched(absolute, absolute);
        if let Some(published) = terminal.snapshot.published_active_row(row) {
            terminal.snapshot.mark_row(published);
        }
    }

    match before.active_display {
        screen::ActiveDisplay::Main => {
            let first =
                (before.total_popped + before.viewport_top) as u64 + u64::from(before.cursor_row);
            let last =
                (after.total_popped + after.viewport_top) as u64 + u64::from(after.cursor_row);
            terminal
                .snapshot
                .mark_sticky_prompt_if_touched(first.min(last), first.max(last));
            mark_snapshot_cursor_rows(&mut terminal.snapshot, before, after);
        }
        screen::ActiveDisplay::Status => {
            if let Some(row) = before.status_line_row.or(after.status_line_row) {
                terminal.snapshot.mark_row(row);
            }
        }
    }

    if after.active_display != before.active_display {
        terminal.snapshot.mark_all();
    }
}

fn mark_search_dirty(
    terminal: &mut Terminal,
    before: SnapshotDirtyBaseline,
    after: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
    sized_text_changed: bool,
) {
    if sized_text_changed
        || before.screen_epoch != after.screen_epoch
        || before.page_memory != after.page_memory
        || (after.page_memory && before.viewport_top != after.viewport_top)
        || before.viewport_rows != after.viewport_rows
        || before.document_origin > after.document_origin
        || before.viewport_cols != after.viewport_cols
    {
        terminal.search.invalidate();
        return;
    }
    let before_end = before.document_origin + (before.total_popped + before.grid_rows_len) as u64;
    let after_end = after.document_origin + (after.total_popped + after.grid_rows_len) as u64;
    if before.document_origin < after.document_origin {
        // Appending a command keeps the older archived row IDs. The former
        // active block can lose padding and its recycling offset, so repair
        // that part of the document through both the old and new active grids.
        terminal
            .search
            .invalidate_rows(before.document_origin..before_end.max(after_end));
        return;
    }
    if before.total_popped > after.total_popped {
        terminal.search.invalidate();
        return;
    }
    let before_top = before.document_origin + (before.total_popped + before.viewport_top) as u64;
    let after_top = after.document_origin + (after.total_popped + after.viewport_top) as u64;
    if matches!(search_scope, SearchDirtyScope::None) {
        if after_end > before_end {
            // Cursor-driven grid growth can re-expose row IDs that belonged to
            // a recycled active block before the next snapshot runs.
            terminal.search.invalidate_rows(before_end..after_end);
        }
        return;
    }
    if matches!(search_scope, SearchDirtyScope::Snapshot) && scope == SnapshotDirtyScope::All {
        terminal.search.invalidate_rows(
            before_top.min(after_top)
                ..(before_top + u64::from(before.viewport_rows))
                    .max(after_top + u64::from(after.viewport_rows)),
        );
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
            terminal.search.invalidate_unwrapped_rows(start..end);
        } else {
            terminal.search.invalidate_rows(start..end);
        }
    }
}
