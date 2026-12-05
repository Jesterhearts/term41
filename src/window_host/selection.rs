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

    let started = match source {
        SelectionCopySource::Terminal => {
            let mut terminal = target.terminal.lock();
            let started = selection_text(terminal.selection(), terminal.active())
                .is_some_and(|text| terminal.clipboard.begin_write(vec![kind], text));
            if started && clear_after_copy {
                terminal.clear_selection();
            }
            started
        }
        SelectionCopySource::Editor => {
            let text = editor_selection.expect("source requires editor selection");
            let started = {
                let mut terminal = target.terminal.lock();
                terminal.clipboard.begin_write(vec![kind], text)
            };
            if started && clear_after_copy {
                clear_editor_selection(&mut target.command_editor);
            }
            started
        }
    };

    if !started {
        show_toast(host, "Could not copy the selection");
    } else if clear_after_copy && source == SelectionCopySource::Editor {
        refresh_command_editor_view(host);
    }
    Some(source)
}

pub(crate) fn extend_selection_to_mouse(host: &mut WindowHost) -> bool {
    let cell = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
    let Some(target) = active_input_target(&mut host.input) else {
        return false;
    };
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    let Some(new_sel) = extend_mouse_selection(target, terminal, cell) else {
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
        || host.modals.permission_modal.is_some()
        || host.modals.recording_popup.is_some()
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
        host.metrics.window_size.1,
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
    if let Some(new_sel) = extend_mouse_selection(target, terminal, cell) {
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
