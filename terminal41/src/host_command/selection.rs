//! Worker-side selection commands and sticky-prompt hit eligibility.

use std::sync::Arc;

use crate::TermSnapshot;
use crate::Terminal;
use crate::host_command::HostReply;
use crate::screen::ActiveDisplay;
use crate::screen::RenderedLayout;
use crate::selection::CapturedSelection;
use crate::selection::Selection;
use crate::selection::SelectionExtend;
use crate::selection::SelectionMode;
use crate::selection::extend_document_selection;
use crate::selection::extend_rendered_selection;
use crate::selection::is_document_cell_match;
use crate::selection::restart_document_selection;
use crate::selection::selection_text;
use crate::selection::start_document_selection;
use crate::selection::start_rendered_selection;

/// Snapshot of a live terminal selection and its copied text.
#[derive(Debug, Clone)]
pub struct LiveSelectionCopy {
    pub selection: Selection,
    pub revision: u64,
    pub text: String,
}

/// Result of reading the live terminal selection for copy or primary selection.
#[derive(Debug, Clone)]
pub struct LiveSelectionRead {
    pub has_selection: bool,
    pub copy: Option<LiveSelectionCopy>,
}

/// Request payload for starting or shift-extending a live selection on press.
pub struct StartSelectionRequest {
    pub presented: Option<Arc<TermSnapshot>>,
    pub output_synchronized_hint: bool,
    pub col: u32,
    pub viewport_row: u32,
    pub expected_geometry_generation: Option<u64>,
    pub shift: bool,
    pub alt: bool,
    pub mode: SelectionMode,
    pub reply: HostReply<StartSelectionOutcome>,
}

/// Outcome of a mouse-press selection request executed on the worker.
pub enum StartSelectionOutcome {
    /// Coordinates were calculated against an older geometry generation.
    Stale,
    /// Selection must operate on the captured presented snapshot rather than
    /// live terminal state.
    Capture {
        from_live: Option<CapturedSelection>,
    },
    /// Selection started or shift-extended on the live terminal.
    Live {
        extended: bool,
        live_drag_anchor: Option<CapturedSelection>,
        selection_started: bool,
    },
}

/// Request payload for extending a live drag selection on pointer motion.
pub struct ExtendDragRequest {
    pub presented: Option<Arc<TermSnapshot>>,
    pub output_synchronized_hint: bool,
    pub col: u32,
    pub viewport_row: u32,
    pub expected_geometry_generation: Option<u64>,
    pub captured_cell: Option<(u32, u32)>,
    pub live_drag_anchor: Option<Arc<CapturedSelection>>,
    pub reply: HostReply<ExtendDragOutcome>,
}

/// Outcome of extending a live drag selection on the worker.
pub enum ExtendDragOutcome {
    Unchanged,
    Live,
    /// Drag transitioned to a captured selection on `presented`. The live
    /// selection is kept intact until the UI confirms `selection.matches_scene`
    /// and clears it via [`SelectionCommand::ClearIfRevision`].
    Captured {
        selection: Arc<CapturedSelection>,
        live_revision: u64,
    },
}

/// Request payload for one selection autoscroll tick on the worker.
pub struct SelectionAutoscrollRequest {
    pub direction_up: bool,
    pub presented: Option<Arc<TermSnapshot>>,
    pub captured: Option<Arc<CapturedSelection>>,
    pub output_synchronized_hint: bool,
    pub col: u32,
    pub viewport_row: u32,
    pub expected_geometry_generation: u64,
    pub reply: HostReply<SelectionAutoscrollOutcome>,
}

/// Outcome of one selection autoscroll tick on the worker.
pub enum SelectionAutoscrollOutcome {
    Scrolled { cleared_captured: bool },
    WaitingForPresentation,
    Stopped,
}

/// Typed selection query or mutation serialized on the terminal worker task.
pub enum SelectionCommand {
    /// Clear the live terminal selection without blocking the caller.
    Clear,
    /// Clear the live selection only if its revision still equals `revision`.
    ClearIfRevision(u64),
    /// Clear the live selection only if it still matches `selection`,
    /// `revision`, and `expected_text`.
    ClearIfMatches {
        selection: Selection,
        revision: u64,
        expected_text: String,
        reply: HostReply<bool>,
    },
    /// Read the active live selection (or its synchronized-update capture on
    /// `presented`), optionally clearing an empty or unreadable selection.
    ReadCopy {
        presented: Option<Arc<TermSnapshot>>,
        output_synchronized_hint: bool,
        clear_if_empty: bool,
        reply: HostReply<LiveSelectionRead>,
    },
    /// Capture a live snapshot for headless Ctrl-click link resolution when no
    /// presented frame exists, returning `None` while synchronized output is
    /// active.
    SnapshotForLinkCheck {
        output_synchronized_hint: bool,
        reply: HostReply<Option<TermSnapshot>>,
    },
    Start(StartSelectionRequest),
    ExtendDrag(ExtendDragRequest),
    Autoscroll(SelectionAutoscrollRequest),
}

pub(crate) enum SelectionReply {
    ClearIfMatches(HostReply<bool>, bool),
    ReadCopy(HostReply<LiveSelectionRead>, LiveSelectionRead),
    Snapshot(HostReply<Option<TermSnapshot>>, Option<Box<TermSnapshot>>),
    Start(HostReply<StartSelectionOutcome>, StartSelectionOutcome),
    ExtendDrag(HostReply<ExtendDragOutcome>, ExtendDragOutcome),
    Autoscroll(
        HostReply<SelectionAutoscrollOutcome>,
        SelectionAutoscrollOutcome,
    ),
}

impl SelectionReply {
    pub(crate) fn deliver(self) {
        match self {
            Self::ClearIfMatches(tx, cleared) => tx.send(cleared),
            Self::ReadCopy(tx, read) => tx.send(read),
            Self::Snapshot(tx, snapshot) => tx.send(snapshot.map(|snap| *snap)),
            Self::Start(tx, outcome) => tx.send(outcome),
            Self::ExtendDrag(tx, outcome) => tx.send(outcome),
            Self::Autoscroll(tx, outcome) => tx.send(outcome),
        }
    }
}

pub(crate) fn is_output_frozen(
    terminal: &Terminal,
    presented: Option<&TermSnapshot>,
    output_synchronized_hint: bool,
) -> bool {
    output_synchronized_hint
        || presented.is_some_and(|snapshot| snapshot.synchronized_scene.is_some())
        || crate::host::synchronized_update_active(
            terminal.pane().modes.synchronized_update_since(),
        )
}

pub(crate) fn capture_live_selection_copy(terminal: &Terminal) -> Option<LiveSelectionCopy> {
    let selection = terminal.selection()?.clone();
    let text = selection_text(Some(&selection), terminal.active())?;
    Some(LiveSelectionCopy {
        selection,
        revision: terminal.selection_revision(),
        text,
    })
}

fn row_zero_has_search_match(
    terminal: &Terminal,
    layout: RenderedLayout,
) -> bool {
    let search = &terminal.view.search;
    if !search.is_active() || search.results_pending() || search.matches().is_empty() {
        return false;
    }
    let Some(local) = layout.viewport_row_to_local(0) else {
        return false;
    };
    let Some(absolute) = layout.local_to_document_row(local) else {
        return false;
    };
    let Some(grid_row) = crate::selection::rendered_row_ref(terminal.active(), absolute) else {
        return false;
    };
    let cols = grid_row.line_attr.display_cols(terminal.viewport().cols);
    let limit =
        crate::selection::search::searchable_cells(grid_row, terminal.viewport().cols).len() as u32;
    let text = grid_row.text();
    for index in 0..cols {
        let (offset, col) = text.logical_text_hit(index);
        if offset == 0 && col >= limit {
            continue;
        }
        let id = absolute.saturating_sub(u64::from(offset));
        if is_document_cell_match(search, id, col) {
            return true;
        }
    }
    false
}

/// Return the pinned sticky prompt's document row when `viewport_row == 0` is
/// eligible to display a sticky prompt (matching
/// `renderer41::frame_state::sticky_prompt_can_cover_top_row`).
fn sticky_prompt_rendered_row_at(
    terminal: &Terminal,
    viewport_row: u32,
) -> Option<u64> {
    if viewport_row != 0 || terminal.on_alt_screen() || terminal.viewport().rows <= 1 {
        return None;
    }
    let viewport_offset = terminal.viewport_offset();
    let layout = RenderedLayout::compute(
        terminal.active(),
        terminal.viewport(),
        terminal.viewport().rows,
        viewport_offset,
    );
    if viewport_offset == 0
        && terminal.active().active_display != ActiveDisplay::Status
        && layout
            .cursor_viewport_row(terminal.active().cursor.row, layout.view_top)
            .saturating_sub(layout.row_offset as u32)
            == 0
    {
        return None;
    }
    if row_zero_has_search_match(terminal, layout) {
        return None;
    }
    crate::navigation::sticky_prompt_in_layout(terminal.active(), layout)
        .map(|prompt| prompt.rendered_row)
}

fn extend_mouse_selection_on_terminal(
    terminal: &Terminal,
    (col, row): (u32, u32),
    extend: SelectionExtend,
) -> Option<Selection> {
    let selection = terminal.selection()?;
    let restarted;
    let selection = match extend {
        SelectionExtend::Drag => selection,
        SelectionExtend::FromStart => {
            restarted = restart_document_selection(selection, terminal.active(), false);
            &restarted
        }
        SelectionExtend::FromStartBlock => {
            restarted = restart_document_selection(selection, terminal.active(), true);
            &restarted
        }
    };
    if let Some(rendered_row) = sticky_prompt_rendered_row_at(terminal, row) {
        extend_document_selection(selection, terminal.active(), rendered_row, col)
    } else {
        extend_rendered_selection(
            selection,
            terminal.active(),
            terminal.viewport(),
            terminal.viewport_offset(),
            col,
            row,
        )
    }
}

pub(crate) fn execute_selection_command(
    terminal: &mut Terminal,
    command: SelectionCommand,
) -> Option<SelectionReply> {
    match command {
        SelectionCommand::Clear => {
            terminal.clear_selection();
            None
        }
        SelectionCommand::ClearIfRevision(revision) => {
            if terminal.selection_revision() == revision {
                terminal.clear_selection();
            }
            None
        }
        SelectionCommand::ClearIfMatches {
            selection,
            revision,
            expected_text,
            reply,
        } => {
            let cleared = terminal.selection_revision() == revision
                && terminal.selection() == Some(&selection)
                && selection_text(terminal.selection(), terminal.active()).as_deref()
                    == Some(&expected_text)
                && terminal.clear_selection();
            Some(SelectionReply::ClearIfMatches(reply, cleared))
        }
        SelectionCommand::ReadCopy {
            presented,
            output_synchronized_hint,
            clear_if_empty,
            reply,
        } => {
            let has_selection = terminal.has_selection();
            let frozen = is_output_frozen(terminal, presented.as_deref(), output_synchronized_hint);
            let text = if frozen {
                presented
                    .and_then(|snapshot| CapturedSelection::from_live(snapshot, terminal))
                    .and_then(|captured| captured.text().map(str::to_owned))
            } else {
                selection_text(terminal.selection(), terminal.active())
            };
            let copy = if let Some(text) = text {
                terminal
                    .selection()
                    .cloned()
                    .map(|selection| LiveSelectionCopy {
                        selection,
                        revision: terminal.selection_revision(),
                        text,
                    })
            } else {
                if clear_if_empty {
                    terminal.clear_selection();
                }
                None
            };
            Some(SelectionReply::ReadCopy(
                reply,
                LiveSelectionRead {
                    has_selection,
                    copy,
                },
            ))
        }
        SelectionCommand::SnapshotForLinkCheck {
            output_synchronized_hint,
            reply,
        } => {
            let frozen = is_output_frozen(terminal, None, output_synchronized_hint);
            let snapshot = (!frozen).then(|| Box::new(crate::snapshot_terminal(terminal)));
            Some(SelectionReply::Snapshot(reply, snapshot))
        }
        SelectionCommand::Start(request) => Some(execute_start_selection(terminal, request)),
        SelectionCommand::ExtendDrag(request) => Some(execute_extend_drag(terminal, request)),
        SelectionCommand::Autoscroll(request) => Some(execute_autoscroll(terminal, request)),
    }
}

fn execute_start_selection(
    terminal: &mut Terminal,
    request: StartSelectionRequest,
) -> SelectionReply {
    let StartSelectionRequest {
        presented,
        output_synchronized_hint,
        col,
        viewport_row,
        expected_geometry_generation,
        shift,
        alt,
        mode,
        reply,
    } = request;
    let frozen = is_output_frozen(terminal, presented.as_deref(), output_synchronized_hint);
    let content_differs = frozen
        || presented
            .as_ref()
            .is_some_and(|snapshot| !terminal.matches_render_snapshot(snapshot));
    let outcome = if content_differs {
        let from_live = shift
            .then(|| {
                presented
                    .as_ref()
                    .and_then(|snap| CapturedSelection::from_live(snap.clone(), terminal))
            })
            .flatten();
        StartSelectionOutcome::Capture { from_live }
    } else if expected_geometry_generation
        .is_some_and(|expected| terminal.pane.geometry_generation != expected)
    {
        StartSelectionOutcome::Stale
    } else {
        let shift_extend = if alt {
            SelectionExtend::FromStartBlock
        } else {
            SelectionExtend::FromStart
        };
        if shift
            && let Some(selection) =
                extend_mouse_selection_on_terminal(terminal, (col, viewport_row), shift_extend)
        {
            terminal.set_selection(Some(selection));
            let live_drag_anchor =
                presented.and_then(|snap| CapturedSelection::from_live(snap, terminal));
            StartSelectionOutcome::Live {
                extended: true,
                live_drag_anchor,
                selection_started: true,
            }
        } else {
            let selection =
                if let Some(rendered_row) = sticky_prompt_rendered_row_at(terminal, viewport_row) {
                    start_document_selection(terminal.active(), rendered_row, col, mode)
                } else {
                    start_rendered_selection(
                        terminal.active(),
                        terminal.viewport(),
                        terminal.viewport_offset(),
                        col,
                        viewport_row,
                        mode,
                    )
                };
            let selection_started = selection.is_some();
            terminal.set_selection(selection);
            StartSelectionOutcome::Live {
                extended: false,
                live_drag_anchor: None,
                selection_started,
            }
        }
    };
    SelectionReply::Start(reply, outcome)
}

fn execute_extend_drag(
    terminal: &mut Terminal,
    request: ExtendDragRequest,
) -> SelectionReply {
    let ExtendDragRequest {
        presented,
        output_synchronized_hint,
        col,
        viewport_row,
        expected_geometry_generation,
        captured_cell,
        live_drag_anchor,
        reply,
    } = request;
    let frozen = is_output_frozen(terminal, presented.as_deref(), output_synchronized_hint);
    let geometry_stale = expected_geometry_generation
        .is_some_and(|expected| terminal.pane.geometry_generation != expected);
    let mut new_sel = if frozen || geometry_stale {
        None
    } else {
        extend_mouse_selection_on_terminal(terminal, (col, viewport_row), SelectionExtend::Drag)
    };
    if let Some(snapshot) = presented
        && (frozen || !terminal.matches_render_snapshot(&snapshot))
    {
        let live_capture;
        let selection = if terminal
            .selection()
            .is_some_and(|selection| selection.is_empty())
        {
            live_drag_anchor.as_deref()
        } else {
            live_capture = CapturedSelection::from_live(snapshot.clone(), terminal);
            live_capture
                .as_ref()
                .or(live_drag_anchor.as_deref().filter(|_| frozen))
        };
        let extended = selection.and_then(|selection| {
            let (cap_col, cap_row) = captured_cell?;
            selection.extend(snapshot.clone(), cap_row, cap_col, SelectionExtend::Drag)
        });
        if let Some(extended) = extended {
            let live_text = selection_text(new_sel.as_ref(), terminal.active());
            if frozen || extended.text() != live_text.as_deref() {
                // Keep the live selection intact until the UI confirms the
                // captured selection still matches the current presented scene.
                return SelectionReply::ExtendDrag(
                    reply,
                    ExtendDragOutcome::Captured {
                        selection: Arc::new(extended),
                        live_revision: terminal.selection_revision(),
                    },
                );
            }
        } else if !frozen {
            let Some((cap_col, cap_row)) = captured_cell else {
                return SelectionReply::ExtendDrag(reply, ExtendDragOutcome::Unchanged);
            };
            new_sel = CapturedSelection::extend_live_from_offscreen_origin(
                &snapshot, terminal, cap_row, cap_col,
            );
        }
    }
    let outcome = if let Some(new_sel) = new_sel {
        terminal.set_selection(Some(new_sel));
        ExtendDragOutcome::Live
    } else {
        ExtendDragOutcome::Unchanged
    };
    SelectionReply::ExtendDrag(reply, outcome)
}

fn execute_autoscroll(
    terminal: &mut Terminal,
    request: SelectionAutoscrollRequest,
) -> SelectionReply {
    let SelectionAutoscrollRequest {
        direction_up,
        presented,
        captured,
        output_synchronized_hint,
        col,
        viewport_row,
        expected_geometry_generation,
        reply,
    } = request;
    let frozen = is_output_frozen(terminal, presented.as_deref(), output_synchronized_hint);
    let outcome = (|| {
        if terminal.pane.geometry_generation != expected_geometry_generation {
            return SelectionAutoscrollOutcome::WaitingForPresentation;
        }
        let resumed = if let Some(selection) = captured.as_ref() {
            let Some(selection) = presented
                .as_ref()
                .filter(|_| !frozen)
                .and_then(|snapshot| selection.as_live_selection(snapshot, terminal))
            else {
                return SelectionAutoscrollOutcome::WaitingForPresentation;
            };
            Some(selection.clone())
        } else {
            if frozen || terminal.selection().is_none() {
                return SelectionAutoscrollOutcome::Stopped;
            }
            None
        };
        let scrolled = if direction_up {
            terminal.scroll_viewport_up(1)
        } else {
            terminal.scroll_viewport_down(1)
        };
        if scrolled == 0 {
            return SelectionAutoscrollOutcome::Stopped;
        }
        let cleared_captured = resumed.is_some();
        if let Some(selection) = resumed {
            terminal.set_selection(Some(selection));
        }
        if let Some(new_sel) =
            extend_mouse_selection_on_terminal(terminal, (col, viewport_row), SelectionExtend::Drag)
        {
            terminal.set_selection(Some(new_sel));
        }
        terminal.invalidate_snapshot_rows();
        SelectionAutoscrollOutcome::Scrolled { cleared_captured }
    })();
    SelectionReply::Autoscroll(reply, outcome)
}
