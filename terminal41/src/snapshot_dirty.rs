use crate::CsiAction;
use crate::MainCsiAction;
use crate::MouseTracking;
use crate::ParsedCsiAction;
use crate::ShellIntegrationPhase;
use crate::StatusDisplayKind;
use crate::Terminal;
use crate::dispatch;
use crate::screen;
use crate::snapshot::SnapshotState;
use crate::view;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotDirtyScope {
    None,
    CursorRows,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotDirtyBaseline {
    active_display: screen::ActiveDisplay,
    cursor_row: u32,
    cursor_col: u32,
    cursor_snapshot_row: Option<u32>,
    scroll_bottom: u32,
    grid_rows_len: usize,
    total_popped: usize,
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
    mouse_tracking: MouseTracking,
    shell_integration_phase: ShellIntegrationPhase,
}

pub(crate) fn action_clears_history_blocks(action: &dispatch::TerminalAction<'_>) -> bool {
    matches!(
        action,
        dispatch::TerminalAction::Csi(CsiAction::Parsed(ParsedCsiAction::Main(
            MainCsiAction::EraseInDisplay { mode: 3 }
        )))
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

fn mark_indicator_status_row(
    terminal: &mut Terminal,
    after: SnapshotDirtyBaseline,
) {
    if view::status_display_kind(&terminal.active) != StatusDisplayKind::Indicator {
        return;
    }
    if let Some(row) = after.status_line_row {
        terminal.snapshot.mark_row(row);
    }
}

pub(crate) fn snapshot_dirty_baseline(terminal: &Terminal) -> SnapshotDirtyBaseline {
    let status_line_row = view::status_line_row(&terminal.active).map(|_| terminal.viewport.rows);
    SnapshotDirtyBaseline {
        active_display: terminal.active.active_display,
        cursor_row: terminal.active.cursor.row,
        cursor_col: terminal.active.cursor.col,
        cursor_snapshot_row: None,
        scroll_bottom: terminal.active.scroll_bottom,
        grid_rows_len: terminal.active.grid.rows.len(),
        total_popped: terminal.active.grid.total_popped,
        viewport_top: terminal.viewport.top_index(terminal.active.grid.rows.len()),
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
        let row = screen::active_row_index(&terminal.active, &terminal.viewport) as u32;
        let completed = screen::completed_block_rendered_rows_len(&terminal.active) as u32;
        // Mark coordinates in the consumer's current layout. Publishing will
        // invalidate all rows if its dimensions or viewport top changed.
        baseline.cursor_snapshot_row = terminal
            .snapshot
            .published_row(completed.saturating_add(row));
    }
}

pub(crate) fn input_context_state(terminal: &Terminal) -> InputContextState {
    InputContextState {
        on_alt_screen: terminal.on_alt_screen,
        app_cursor_keys: terminal.active.app_cursor_keys,
        app_keypad: terminal.active.app_keypad,
        mouse_tracking: terminal.modes.mouse_tracking,
        shell_integration_phase: terminal.metadata.shell_integration_phase,
    }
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
    if before.cursor_row != before.scroll_bottom {
        return SnapshotDirtyScope::CursorRows;
    }

    // UTF-8 byte length bounds the advance, including for a scalar split
    // across reads. Compare against the effective width of a DEC wide row.
    let max_advance = match action {
        dispatch::BasicAction::PrintAscii(run) => run.len(),
        dispatch::BasicAction::PrintText(run) => run.len(),
        dispatch::BasicAction::Print(text) => text.len(),
        dispatch::BasicAction::Print8Bit(_) => 1,
        dispatch::BasicAction::Execute(b'\n' | b'\x0b' | b'\x0c') => {
            return SnapshotDirtyScope::All;
        }
        dispatch::BasicAction::Execute(_) => return SnapshotDirtyScope::CursorRows,
    };
    let viewport = screen::screen_viewport(&terminal.active, &terminal.viewport);
    let cols = crate::parser::current_row_display_cols(&terminal.active, &viewport);
    if (before.cursor_col as usize).saturating_add(max_advance) > cols as usize {
        SnapshotDirtyScope::All
    } else {
        SnapshotDirtyScope::CursorRows
    }
}

pub(crate) fn mark_snapshot_dirty_after(
    terminal: &mut Terminal,
    before: SnapshotDirtyBaseline,
    scope: SnapshotDirtyScope,
) {
    let sized_text_changed = std::mem::take(&mut terminal.active.grid.sized_text_changed);
    match scope {
        SnapshotDirtyScope::None => return,
        SnapshotDirtyScope::All => {
            terminal.search.invalidate();
            terminal.snapshot.mark_all();
            return;
        }
        SnapshotDirtyScope::CursorRows => {}
    }
    terminal.search.invalidate();

    let mut after = snapshot_dirty_baseline(terminal);
    if sized_text_changed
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

    match before.active_display {
        screen::ActiveDisplay::Main => {
            mark_snapshot_cursor_rows(&mut terminal.snapshot, before, after);
        }
        screen::ActiveDisplay::Status => {
            if let Some(row) = before.status_line_row.or(after.status_line_row) {
                terminal.snapshot.mark_row(row);
            }
        }
    }
    mark_indicator_status_row(terminal, after);

    if after.active_display != before.active_display {
        terminal.snapshot.mark_all();
    }
}
