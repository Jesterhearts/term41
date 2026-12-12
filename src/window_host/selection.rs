use std::time::Instant;

use clip41::ClipboardKind;
use commands41::EditOutcome;
use commands41::clear_selection as clear_editor_selection;
use commands41::selected_text;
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
use super::notify_interaction_changed;
use super::refresh_command_editor_view;
use super::show_toast;
use crate::SELECTION_AUTOSCROLL_INTERVAL;
use crate::selection_autoscroll_direction;
use crate::selection_copy_source;

pub(crate) fn clear_terminal_selection_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) -> bool {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    let mut terminal = target.terminal.lock();
    terminal.clear_selection()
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

pub(crate) fn copy_active_selection_to_clipboard(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
    clear_after_copy: bool,
    editor_open: bool,
) -> Option<SelectionCopySource> {
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let terminal_has_selection = target.terminal.lock().has_selection();
    let editor_selection = selected_text(&target.command_editor);
    let source = selection_copy_source(
        terminal_has_selection,
        editor_selection.is_some(),
        editor_open,
    )?;

    let mut terminal = target.terminal.lock();
    let payload =
        match source {
            SelectionCopySource::Terminal => terminal.selection().cloned().and_then(|selection| {
                let text = selection_text(Some(&selection), terminal.active())?;
                Some((
                    CopySelection::Terminal {
                        selection,
                        revision: terminal.selection_revision(),
                    },
                    text,
                ))
            }),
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
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
    }
}

pub(crate) fn extend_selection_to_mouse(host: &mut WindowHost) -> bool {
    let cell = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
    let Some(target) = active_input_target(&mut host.input) else {
        return false;
    };
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    let Some(new_sel) = extend_mouse_selection(target, terminal, cell, false) else {
        return false;
    };
    terminal.set_selection(Some(new_sel));
    drop(guard);
    if let Some(tab_id) = host.input.active_tab {
        clear_command_editor_selection_for_tab(host, tab_id);
    }
    true
}

pub(crate) fn current_selection_autoscroll_direction(
    host: &mut WindowHost
) -> Option<SelectionAutoscroll> {
    if !host.mouse.left_drag_active
        || !host.mouse.selection_drag_moved
        || super::modal_input_owner(host).is_some()
    {
        return None;
    }
    let mouse_y = host.mouse.pos.1;
    let (_, cell_height, _, _) = layout_snapshot(&host.render);
    let target = active_input_target(&mut host.input)?;
    let terminal = target.terminal.lock();
    terminal.selection()?;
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
    clear_selection_autoscroll(mouse);
}

pub(crate) fn apply_selection_autoscroll(
    host: &mut WindowHost,
    direction: SelectionAutoscroll,
) -> bool {
    let cell = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
    let Some(target) = active_input_target(&mut host.input) else {
        return false;
    };
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    if terminal.selection().is_none() {
        return false;
    }
    let scrolled = match direction {
        SelectionAutoscroll::Up => terminal.scroll_viewport_up(1),
        SelectionAutoscroll::Down => terminal.scroll_viewport_down(1),
    };
    if scrolled == 0 {
        return false;
    }
    if let Some(new_sel) = extend_mouse_selection(target, terminal, cell, false) {
        terminal.set_selection(Some(new_sel));
    }
    terminal.invalidate_snapshot_rows();
    true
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

    if apply_selection_autoscroll(host, direction) {
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        host.mouse.selection_autoscroll_next = Some(now + SELECTION_AUTOSCROLL_INTERVAL);
    } else {
        clear_selection_autoscroll(&mut host.mouse);
    }
}
