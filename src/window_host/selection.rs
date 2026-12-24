use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use commands41::EditOutcome;
use commands41::clear_selection as clear_editor_selection;
use commands41::selected_text;
use terminal41::selection::CapturedSelection;
use terminal41::selection::selection_text;

use super::MouseRuntime;
use super::SelectionAutoscroll;
use super::SelectionCopySource;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::active_input_target;
use super::cell_at;
use super::layout_snapshot;
use super::mouse::extend_mouse_selection;
use super::mouse::terminal_output_is_synchronized;
use super::refresh_command_editor_view;
use super::show_toast;
use crate::session::PresentedTerminalScene;

const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(45);

pub(super) fn captured_or_live_text(
    target: &super::InputEndpoint,
    terminal: &terminal41::Terminal,
    presented: Option<PresentedTerminalScene>,
) -> Option<String> {
    if presented
        .as_ref()
        .is_some_and(PresentedTerminalScene::is_synchronized)
        || terminal_output_is_synchronized(target, terminal)
    {
        let scene = presented?;
        terminal41::selection::CapturedSelection::from_live(scene.snapshot, terminal)?
            .text()
            .map(str::to_owned)
    } else {
        selection_text(terminal.selection(), terminal.active())
    }
}

pub(crate) fn clear_terminal_selection_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) -> bool {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    let mut terminal = target.terminal.lock();
    let captured = target.route.take_captured_selection().is_some();
    terminal.clear_selection() || captured
}

pub(crate) fn clear_command_editor_selection_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) -> bool {
    let changed = {
        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
            return false;
        };
        clear_editor_selection(&mut target.command_editor) == EditOutcome::Updated
    };
    if changed && host.input.active_tab == Some(tab_id) {
        refresh_command_editor_view(host);
    }
    changed
}

fn selection_copy_source(
    terminal_has_selection: bool,
    editor_has_selection: bool,
    editor_open: bool,
) -> Option<SelectionCopySource> {
    if terminal_has_selection {
        Some(SelectionCopySource::Terminal)
    } else if editor_open && editor_has_selection {
        Some(SelectionCopySource::Editor)
    } else {
        None
    }
}

pub(crate) fn copy_active_selection_to_clipboard(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
    clear_after_copy: bool,
    editor_open: bool,
) -> Option<SelectionCopySource> {
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let terminal = target.terminal.lock();
    let (presented, captured) = target.route.presentation_snapshot();
    let terminal_has_selection = captured.as_ref().is_some_and(|s| s.text().is_some())
        || terminal.has_selection()
        || presented.as_ref().is_some_and(|scene| {
            // Output can clear the selection before its highlight disappears.
            // A copy with no recoverable text must still consume a right click.
            scene
                .snapshot
                .rows
                .iter()
                .any(|row| row.selected.contains(&true))
        });
    let editor_selection = selected_text(&target.command_editor);
    let source = selection_copy_source(
        terminal_has_selection,
        editor_selection.is_some(),
        editor_open,
    )?;

    let payload =
        match source {
            SelectionCopySource::Terminal => {
                if let Some(captured) = captured {
                    captured
                        .text()
                        .map(str::to_owned)
                        .map(|text| (CopySelection::Captured(captured), text))
                } else {
                    terminal.selection().cloned().and_then(|selection| {
                        let text = captured_or_live_text(target, &terminal, presented)?;
                        Some((
                            CopySelection::Terminal {
                                selection,
                                revision: terminal.selection_revision(),
                            },
                            text,
                        ))
                    })
                }
            }
            SelectionCopySource::Editor => target
                .command_editor
                .selection()
                .zip(editor_selection)
                .map(|(selection, text)| {
                    (
                        CopySelection::Editor {
                            selection,
                            revision: target.command_editor.selection_revision(),
                        },
                        text,
                    )
                }),
        };
    let Some((selection, text)) = payload else {
        drop(terminal);
        show_toast(host, "Could not copy the selection");
        return Some(source);
    };
    let clear = clear_after_copy.then(|| (selection, text.clone()));
    let proxy = host.render.event_proxy.clone();
    let started = terminal
        .clipboard
        .write_text_async(vec![kind], text, move |outcome| {
            proxy.send_tab_event(tab_id, TabMessage::SelectionCopied { outcome, clear });
        });
    drop(terminal);
    if !started {
        show_toast(host, "Could not copy the selection");
    }
    Some(source)
}

pub(crate) enum CopySelection {
    Captured(Arc<terminal41::selection::CapturedSelection>),
    Terminal {
        selection: terminal41::selection::Selection,
        revision: u64,
    },
    Editor {
        selection: commands41::EditorSelection,
        revision: u64,
    },
}

pub(super) const LOCAL_COPY_NOTICE: &str = "Copied within term41 only";

pub(crate) fn finish_copy_selection(
    host: &mut WindowHost,
    tab_id: TabId,
    outcome: clip41::WriteOutcome,
    clear: Option<(CopySelection, String)>,
) {
    match outcome {
        clip41::WriteOutcome::System => {}
        clip41::WriteOutcome::LocalOnly => {
            show_toast(host, LOCAL_COPY_NOTICE);
            return;
        }
        clip41::WriteOutcome::Failed => {
            show_toast(host, "Could not copy the selection");
            return;
        }
    }
    let Some((selection, text)) = clear else {
        return;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let cleared = match selection {
        CopySelection::Captured(copied) => target.route.with_presentation(|_, selected| {
            let same = selected
                .as_ref()
                .is_some_and(|selected| Arc::ptr_eq(selected, &copied));
            if same {
                selected.take();
            }
            same
        }),
        CopySelection::Terminal {
            selection,
            revision,
        } => {
            let mut terminal = target.terminal.lock();
            terminal.selection_revision() == revision
                && terminal.selection() == Some(&selection)
                && selection_text(terminal.selection(), terminal.active()).as_deref() == Some(&text)
                && terminal.clear_selection()
        }
        CopySelection::Editor {
            selection,
            revision,
        } => {
            target.command_editor.selection_revision() == revision
                && target.command_editor.selection() == Some(selection)
                && selected_text(&target.command_editor).as_deref() == Some(&text)
                && clear_editor_selection(&mut target.command_editor) == EditOutcome::Updated
        }
    };
    if cleared && host.input.active_tab == Some(tab_id) {
        refresh_command_editor_view(host);
        host.notify_interaction_changed();
    }
}

fn extend_presented_selection(
    host: &WindowHost,
    selection: &CapturedSelection,
    snapshot: &Arc<terminal41::TermSnapshot>,
) -> Option<CapturedSelection> {
    let (col, _, row) = super::mouse::captured_selection_cell(host, snapshot)?;
    selection.extend(snapshot.clone(), row, col, false)
}

pub(crate) fn extend_selection_to_mouse(host: &mut WindowHost) -> bool {
    if super::mouse::status_line_at_pointer(host, host.mouse.pos.1) {
        return false;
    }
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    // A drag on a captured scene can extend without waiting for the parser.
    let captured_changed = target.route.with_presentation(|scene, captured| {
        let selection = captured.as_ref()?;
        let extended =
            scene.and_then(|scene| extend_presented_selection(host, selection, &scene.snapshot));
        if let Some(extended) = extended {
            *captured = Some(Arc::new(extended));
            Some(true)
        } else {
            Some(false)
        }
    });
    if let Some(changed) = captured_changed {
        return changed;
    }
    let cell = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
    let target = &host.input.endpoints[&tab_id];
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    let output_is_synchronized = terminal_output_is_synchronized(target, terminal);
    let changed = target.route.with_presentation(|scene, captured| {
        extend_live_selection(
            host,
            target,
            terminal,
            cell,
            scene,
            captured,
            output_is_synchronized,
        )
    });
    if !matches!(changed, SelectionExtension::Live) {
        return matches!(changed, SelectionExtension::Captured);
    }
    drop(guard);
    clear_command_editor_selection_for_tab(host, tab_id);
    true
}

enum SelectionExtension {
    Unchanged,
    Captured,
    Live,
}

fn extend_live_selection(
    host: &WindowHost,
    target: &super::InputEndpoint,
    terminal: &mut terminal41::Terminal,
    cell: (u32, u32),
    scene: Option<&PresentedTerminalScene>,
    captured: &mut Option<Arc<CapturedSelection>>,
    output_is_synchronized: bool,
) -> SelectionExtension {
    let frozen =
        output_is_synchronized || scene.is_some_and(PresentedTerminalScene::is_synchronized);
    let mut new_sel = if frozen {
        None
    } else {
        extend_mouse_selection(target, terminal, cell, false)
    };
    if let Some(scene) = scene
        && (frozen || !terminal.matches_render_snapshot(&scene.snapshot))
    {
        // Synchronized output can change or clear the live selection while
        // the same text is still on screen. Keep extending the presented drag.
        // For ordinary lag, compare text so highlight changes alone do not
        // force a switch away from the live selection.
        let snapshot = &scene.snapshot;
        let live_capture;
        let selection = if terminal
            .selection()
            .is_some_and(|selection| selection.is_empty())
        {
            host.mouse.live_drag_anchor.as_ref()
        } else {
            live_capture = CapturedSelection::from_live(snapshot.clone(), terminal);
            live_capture
                .as_ref()
                .or(host.mouse.live_drag_anchor.as_ref().filter(|_| frozen))
        };
        if let Some(extended) =
            selection.and_then(|selection| extend_presented_selection(host, selection, snapshot))
        {
            let live_text = selection_text(new_sel.as_ref(), terminal.active());
            if frozen || extended.text() != live_text.as_deref() {
                terminal.clear_selection();
                *captured = Some(Arc::new(extended));
                return SelectionExtension::Captured;
            }
        } else if !frozen {
            let Some((col, _, row)) = super::mouse::captured_selection_cell(host, snapshot) else {
                return SelectionExtension::Unchanged;
            };
            new_sel =
                CapturedSelection::extend_live_from_offscreen_origin(snapshot, terminal, row, col);
        }
    }
    let Some(new_sel) = new_sel else {
        return SelectionExtension::Unchanged;
    };
    terminal.set_selection(Some(new_sel));
    SelectionExtension::Live
}

fn selection_autoscroll_direction(
    mouse_y: f64,
    cell_height: u32,
    viewport_rows: u32,
    cell_pitch: f32,
) -> Option<SelectionAutoscroll> {
    if cell_height == 0 || viewport_rows == 0 {
        return None;
    }

    let tab_bar = renderer41::layout::tab_bar_height(cell_height);
    let terminal_top = f64::from(tab_bar);
    let cell_height = f64::from(cell_pitch);
    let terminal_bottom = terminal_top + viewport_rows as f64 * cell_height;
    let top_edge = terminal_top + cell_height;
    let bottom_edge = terminal_bottom - cell_height;

    if mouse_y < top_edge {
        Some(SelectionAutoscroll::Up)
    } else if mouse_y >= bottom_edge {
        Some(SelectionAutoscroll::Down)
    } else {
        None
    }
}

pub(crate) fn current_selection_autoscroll_direction(
    host: &mut WindowHost
) -> Option<SelectionAutoscroll> {
    if !host.mouse.left_drag_active
        || !host.mouse.selection_drag_moved
        || super::modal_input_owner(host).is_some()
        || super::mouse::status_line_at_pointer(host, host.mouse.pos.1)
    {
        return None;
    }
    let mouse_y = host.mouse.pos.1;
    let (_, cell_height, _, _) = layout_snapshot(&host.render);
    let target = active_input_target(&mut host.input)?;
    let terminal = target.terminal.lock();
    let (scene, captured) = target.route.presentation_snapshot();
    if captured.is_none()
        && (terminal.selection().is_none()
            || scene
                .as_ref()
                .is_some_and(PresentedTerminalScene::is_synchronized)
            || terminal_output_is_synchronized(target, &terminal))
    {
        return None;
    }
    let viewport_rows = terminal.viewport().rows;
    selection_autoscroll_direction(
        mouse_y,
        cell_height,
        viewport_rows,
        super::mouse::terminal_cell_pitch(&terminal, cell_height, host.metrics.window_size.1),
    )
}

pub(crate) fn refresh_selection_autoscroll_direction(
    host: &mut WindowHost
) -> Option<SelectionAutoscroll> {
    let direction = current_selection_autoscroll_direction(host);
    if host.mouse.selection_autoscroll_direction != direction {
        host.mouse.selection_autoscroll_next = None;
        host.mouse.selection_autoscroll_direction = direction;
    }
    direction
}

pub(crate) fn clear_selection_autoscroll(mouse: &mut MouseRuntime) {
    mouse.selection_autoscroll_direction = None;
    mouse.selection_autoscroll_next = None;
}

pub(crate) fn stop_selection_drag(mouse: &mut MouseRuntime) {
    mouse.left_drag_active = false;
    mouse.selection_drag_moved = false;
    mouse.live_drag_anchor = None;
    clear_selection_autoscroll(mouse);
}

enum AutoscrollStep {
    Scrolled,
    WaitingForPresentation,
    Stopped,
}

fn apply_selection_autoscroll(
    host: &mut WindowHost,
    direction: SelectionAutoscroll,
) -> AutoscrollStep {
    let cell = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
    let Some(target) = active_input_target(&mut host.input) else {
        return AutoscrollStep::Stopped;
    };
    let mut terminal = target.terminal.lock();
    let output_is_synchronized = terminal_output_is_synchronized(target, &terminal);
    let step = target.route.with_presentation(|presented, captured| {
        let frozen = output_is_synchronized
            || presented.is_some_and(PresentedTerminalScene::is_synchronized);
        let resumed = if let Some(selection) = captured.as_ref() {
            let Some(selection) = presented
                .filter(|_| !frozen)
                .and_then(|scene| selection.as_live_selection(&scene.snapshot, &terminal))
            else {
                return AutoscrollStep::WaitingForPresentation;
            };
            Some(selection.clone())
        } else {
            if frozen || terminal.selection().is_none() {
                return AutoscrollStep::Stopped;
            }
            None
        };
        let scrolled = match direction {
            SelectionAutoscroll::Up => terminal.scroll_viewport_up(1),
            SelectionAutoscroll::Down => terminal.scroll_viewport_down(1),
        };
        if scrolled == 0 {
            return AutoscrollStep::Stopped;
        }
        if let Some(selection) = resumed {
            terminal.set_selection(Some(selection));
            captured.take();
        }
        AutoscrollStep::Scrolled
    });
    if !matches!(step, AutoscrollStep::Scrolled) {
        return step;
    }
    if let Some(new_sel) = extend_mouse_selection(target, &terminal, cell, false) {
        terminal.set_selection(Some(new_sel));
    }
    terminal.invalidate_snapshot_rows();
    AutoscrollStep::Scrolled
}

pub(crate) fn run_selection_autoscroll(host: &mut WindowHost) {
    let Some(direction) = refresh_selection_autoscroll_direction(host) else {
        clear_selection_autoscroll(&mut host.mouse);
        return;
    };

    let now = Instant::now();
    let due = host.mouse.selection_autoscroll_next.unwrap_or(now);
    if now < due {
        return;
    }

    match apply_selection_autoscroll(host, direction) {
        AutoscrollStep::Scrolled => {
            host.notify_interaction_changed();
            host.mouse.selection_autoscroll_next = Some(now + SELECTION_AUTOSCROLL_INTERVAL);
        }
        AutoscrollStep::WaitingForPresentation => {
            // The renderer may present the matching frame without a window
            // event.
            host.mouse.selection_autoscroll_next = Some(now + SELECTION_AUTOSCROLL_INTERVAL);
        }
        AutoscrollStep::Stopped => clear_selection_autoscroll(&mut host.mouse),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_autoscroll_detects_terminal_edges() {
        assert_eq!(
            selection_autoscroll_direction(25.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(
            selection_autoscroll_direction(49.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(selection_autoscroll_direction(50.0, 20, 5, 20.0), None);
        assert_eq!(
            selection_autoscroll_direction(110.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
        assert_eq!(
            selection_autoscroll_direction(135.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
    }

    #[test]
    fn selection_autoscroll_ignores_empty_viewports() {
        assert_eq!(selection_autoscroll_direction(0.0, 0, 5, 22.5), None);
        assert_eq!(selection_autoscroll_direction(0.0, 20, 0, 22.5), None);
    }

    #[test]
    fn copy_source_prefers_terminal_selection_over_editor_selection() {
        assert_eq!(
            selection_copy_source(true, true, true),
            Some(SelectionCopySource::Terminal)
        );
        assert_eq!(
            selection_copy_source(false, true, true),
            Some(SelectionCopySource::Editor)
        );
        assert_eq!(selection_copy_source(false, true, false), None);
        assert_eq!(selection_copy_source(false, false, true), None);
    }
}
