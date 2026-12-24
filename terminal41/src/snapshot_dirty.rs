use crate::MainCsiAction;
use crate::MouseTracking;
use crate::ParsedCsiAction;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::dispatch;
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotDirtyBaseline {
    active_display: screen::ActiveDisplay,
    cursor_row: u32,
    cursor_col: u32,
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

pub(crate) fn action_clears_history_blocks(action: &dispatch::TerminalAction<'_>) -> bool {
    matches!(
        action,
        dispatch::TerminalAction::Csi(ParsedCsiAction::Main(MainCsiAction::EraseInDisplay {
            mode: 3
        }))
    )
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
    SnapshotDirtyBaseline {
        active_display: terminal.active.active_display,
        cursor_row: terminal.active.cursor.row,
        cursor_col: terminal.active.cursor.col,
        cursor_snapshot_row: None,
        scroll_bottom: terminal.active.scroll_bottom,
        full_scroll_region: terminal.active.scroll_top == 0
            && terminal.active.scroll_bottom == terminal.viewport.rows - 1
            && terminal.active.left_margin == 0
            && terminal.active.right_margin == terminal.viewport.cols - 1,
        screen_epoch: terminal.images.screen_epoch,
        grid_rows_len: terminal.active.grid.rows.len(),
        total_popped: terminal.active.grid.total_popped,
        document_origin: if terminal.active.is_alternate {
            0
        } else {
            screen::active_block_document_base(&terminal.active)
                - terminal.active.grid.total_popped as u64
        },
        viewport_top: screen::screen_viewport(&terminal.active, &terminal.viewport)
            .top_index(terminal.active.grid.rows.len()),
        page_memory: screen::page_memory_active(&terminal.active),
        viewport_rows: terminal.viewport.rows,
        viewport_cols: terminal.viewport.cols,
        offset: terminal.active.offset,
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

fn csi_preserves_rows(action: &ParsedCsiAction<'_>) -> bool {
    matches!(
        action,
        ParsedCsiAction::Unsupported
            | ParsedCsiAction::ReportTerminalState
            | ParsedCsiAction::ReportColorTable(_)
            | ParsedCsiAction::ColorStack(crate::dynamic_color::StackAction::Report)
            | ParsedCsiAction::PrivateDeviceStatusReport { .. }
            | ParsedCsiAction::ReportStatus { .. }
            | ParsedCsiAction::QueryPrivateMode { .. }
            | ParsedCsiAction::QueryAnsiMode { .. }
            | ParsedCsiAction::RectangleChecksum(_)
            | ParsedCsiAction::ReportUserPreferredSupplementalSet
            | ParsedCsiAction::ReportXtVersion
            | ParsedCsiAction::ReportSecondaryDeviceAttrs
            | ParsedCsiAction::ReportTertiaryDeviceAttrs
            | ParsedCsiAction::Main(
                MainCsiAction::ReportPrimaryDeviceAttrs
                    | MainCsiAction::DeviceStatusReport { .. }
                    | MainCsiAction::ReportPixelSize
                    | MainCsiAction::ReportCellSize
                    | MainCsiAction::ReportTextSize
                    | MainCsiAction::ReportScreenSize
                    // SGR changes the style of future writes only.
                    | MainCsiAction::SetGraphicsRendition { .. }
            )
    )
}

pub(crate) fn snapshot_dirty_scope(
    terminal: &Terminal,
    action: &dispatch::TerminalAction<'_>,
    before: SnapshotDirtyBaseline,
) -> SnapshotDirtyScope {
    match action {
        dispatch::TerminalAction::Ignore => SnapshotDirtyScope::None,
        dispatch::TerminalAction::Basic(action) => {
            basic_action_dirty_scope(terminal, action, before)
        }
        dispatch::TerminalAction::Vt52(action) => match action {
            dispatch::Vt52Action::AwaitCursorColumn => SnapshotDirtyScope::None,
            dispatch::Vt52Action::CursorPosition { trailing_ascii, .. } => {
                if trailing_ascii.is_empty() {
                    SnapshotDirtyScope::CursorRows
                } else {
                    SnapshotDirtyScope::All
                }
            }
        },
        dispatch::TerminalAction::Csi(action) if csi_preserves_rows(action) => {
            SnapshotDirtyScope::None
        }
        dispatch::TerminalAction::Csi(ParsedCsiAction::Main(_))
            if screen::status_line_selected(&terminal.active) =>
        {
            SnapshotDirtyScope::CursorRows
        }
        dispatch::TerminalAction::Csi(_)
        | dispatch::TerminalAction::Esc(_)
        | dispatch::TerminalAction::Osc(_)
        | dispatch::TerminalAction::Apc(_) => SnapshotDirtyScope::All,
    }
}

fn basic_action_dirty_scope(
    terminal: &Terminal,
    action: &dispatch::BasicAction<'_>,
    before: SnapshotDirtyBaseline,
) -> SnapshotDirtyScope {
    if before.active_display == screen::ActiveDisplay::Status {
        return SnapshotDirtyScope::CursorRows;
    }
    // UTF-8 byte length bounds the advance, including for a scalar split
    // across reads. Compare against the effective width of a DEC wide row.
    let max_advance = match action {
        dispatch::BasicAction::PrintAscii(run) => run.len(),
        dispatch::BasicAction::PrintText(run) => run.len(),
        dispatch::BasicAction::Print(text) => text.len(),
        dispatch::BasicAction::Print8Bit(_) => 1,
        dispatch::BasicAction::Execute(b'\n' | b'\x0b' | b'\x0c')
            if before.cursor_row == before.scroll_bottom =>
        {
            return SnapshotDirtyScope::All;
        }
        dispatch::BasicAction::Execute(_) => return SnapshotDirtyScope::CursorRows,
    };
    let viewport = screen::screen_viewport(&terminal.active, &terminal.viewport);
    let cols = crate::parser::write::main_print_cols(&terminal.active, &viewport);
    if (before.cursor_col as usize).saturating_add(max_advance) > cols as usize {
        // One print run can wrap several times and scroll rows above its
        // starting cursor, even when it starts above the scroll margin.
        SnapshotDirtyScope::All
    } else {
        SnapshotDirtyScope::CursorRows
    }
}

pub(crate) fn search_dirty_scope(
    action: &dispatch::TerminalAction<'_>,
    before: SnapshotDirtyBaseline,
) -> SearchDirtyScope {
    use dispatch::BasicAction;
    use dispatch::TerminalAction;

    use crate::parser::ParsedEscAction;

    match action {
        TerminalAction::Basic(BasicAction::Execute(byte))
            if !matches!(byte, b'\n' | b'\x0b' | b'\x0c') =>
        {
            SearchDirtyScope::None
        }
        TerminalAction::Csi(action) if csi_preserves_rows(action) => SearchDirtyScope::None,
        TerminalAction::Csi(ParsedCsiAction::Main(_))
            if before.active_display == screen::ActiveDisplay::Status =>
        {
            SearchDirtyScope::None
        }
        TerminalAction::Basic(_)
        | TerminalAction::Esc(dispatch::EscAction::Parsed(
            ParsedEscAction::Index | ParsedEscAction::NextLine,
        ))
        | TerminalAction::Csi(ParsedCsiAction::Main(MainCsiAction::RepeatLastChar { .. }))
            if before.full_scroll_region && !before.page_memory =>
        {
            SearchDirtyScope::CursorRows
        }
        _ => SearchDirtyScope::Snapshot,
    }
}

pub(crate) fn reconcile_after_action(
    terminal: &mut Terminal,
    before: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
    search_scope: SearchDirtyScope,
) {
    reconcile_command_metadata(terminal);
    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    invalidate_after_action(terminal, before, scope, search_scope);
}

fn reconcile_command_metadata(terminal: &mut Terminal) {
    let mut overwritten = terminal
        .active
        .grid
        .edits
        .command_cell_watch
        .take()
        .filter(|watch| watch.overwritten)
        .map(|watch| watch.prompt_row);
    for shift in terminal.active.grid.edits.row_shifts.drain(..) {
        if !terminal.active.is_alternate {
            crate::prompt::shift_command_metadata(&mut terminal.metadata, &shift);
            overwritten = overwritten.and_then(|row| shift.map(row));
        }
    }
    if !terminal.active.is_alternate
        && let Some(prompt_row) = overwritten
    {
        crate::prompt::invalidate_overwritten_command_cells(terminal, prompt_row);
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
    if terminal.search.is_active() && !terminal.search.query().is_empty() {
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
    if before.document_origin < after.document_origin {
        // Appending a command keeps the older archived row IDs. The former
        // active block can lose padding and its recycling offset, so repair
        // that part of the document through the new active grid.
        let end = after.document_origin + (after.total_popped + after.grid_rows_len) as u64;
        terminal.search.invalidate_rows(before.document_origin..end);
        return;
    }
    if before.total_popped > after.total_popped {
        terminal.search.invalidate();
        return;
    }
    let before_top = before.document_origin + (before.total_popped + before.viewport_top) as u64;
    let after_top = after.document_origin + (after.total_popped + after.viewport_top) as u64;
    if matches!(search_scope, SearchDirtyScope::None) {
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
        terminal
            .search
            .invalidate_rows(before_row.min(after_row)..before_row.max(after_row) + 1);
    }
}
