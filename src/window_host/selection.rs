use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use commands41::EditOutcome;
use commands41::clear_selection as clear_editor_selection;
use commands41::selected_text;
use terminal41::selection::CapturedSelection;
use terminal41::selection::SelectionMode;
use terminal41::selection::extend_document_selection;
use terminal41::selection::extend_rendered_selection;
use terminal41::selection::selection_text;
use terminal41::selection::start_document_selection;
use terminal41::selection::start_rendered_selection;
use terminal41::view;
use winit::event::MouseButton;

use super::InputEndpoint;
use super::LayoutMetrics;
use super::LocalPasteDestination;
use super::MouseReportPosition;
use super::PermissionRequest;
use super::SelectionAutoscroll;
use super::SelectionCopySource;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::refresh_command_editor_view;
use super::request_permission;
use super::show_toast;
use crate::session::PresentedTerminalScene;
use crate::window_host::state::MouseRuntime;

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
    host: &WindowHost,
    tab_id: TabId,
) -> bool {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    clear_endpoint_selection(target)
}

pub(super) fn clear_endpoint_selection(target: &InputEndpoint) -> bool {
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
    let target = host.input.endpoints.get(&tab_id)?;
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
    let started = start_clipboard_copy(
        &terminal.clipboard,
        &host.render.event_proxy,
        tab_id,
        kind,
        text,
        clear,
    );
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

pub(super) fn start_clipboard_copy(
    clipboard: &clip41::Clipboard,
    proxy: &crate::app::WindowProxy,
    tab_id: TabId,
    kind: ClipboardKind,
    text: String,
    clear: Option<(CopySelection, String)>,
) -> bool {
    let proxy = proxy.clone();
    clipboard.write_text_async(vec![kind], text, move |outcome| {
        proxy.send_tab_event(tab_id, TabMessage::SelectionCopied { outcome, clear });
    })
}

pub(super) fn report_clipboard_write_outcome(
    host: &mut WindowHost,
    outcome: clip41::WriteOutcome,
    failure_message: &str,
) -> bool {
    match outcome {
        clip41::WriteOutcome::System => return true,
        clip41::WriteOutcome::LocalOnly => show_toast(host, "Copied within term41 only"),
        clip41::WriteOutcome::Failed => show_toast(host, failure_message),
    }
    false
}

pub(crate) fn finish_copy_selection(
    host: &mut WindowHost,
    tab_id: TabId,
    outcome: clip41::WriteOutcome,
    clear: Option<(CopySelection, String)>,
) {
    if !report_clipboard_write_outcome(host, outcome, "Could not copy the selection") {
        return;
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
    layout: LayoutMetrics,
    selection: &CapturedSelection,
    snapshot: &Arc<terminal41::TermSnapshot>,
) -> Option<CapturedSelection> {
    let (col, _, row) = captured_selection_cell(host, layout, snapshot)?;
    selection.extend(snapshot.clone(), row, col, false)
}

pub(super) fn extend_selection_to_mouse(
    host: &mut WindowHost,
    layout: LayoutMetrics,
) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    // A drag on a captured scene can extend without waiting for the parser.
    let captured_changed = target.route.with_presentation(|scene, captured| {
        let selection = captured.as_ref()?;
        let extended = scene
            .and_then(|scene| extend_presented_selection(host, layout, selection, &scene.snapshot));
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
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    let pos = terminal_mouse_position(terminal, layout, host.metrics.window_size.1, host.mouse.pos);
    let output_is_synchronized = terminal_output_is_synchronized(target, terminal);
    let changed = target.route.with_presentation(|scene, captured| {
        extend_live_selection(
            host,
            target,
            terminal,
            layout,
            (pos.col, pos.row),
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
    layout: LayoutMetrics,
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
        if let Some(extended) = selection
            .and_then(|selection| extend_presented_selection(host, layout, selection, snapshot))
        {
            let live_text = selection_text(new_sel.as_ref(), terminal.active());
            if frozen || extended.text() != live_text.as_deref() {
                terminal.clear_selection();
                *captured = Some(Arc::new(extended));
                return SelectionExtension::Captured;
            }
        } else if !frozen {
            let Some((col, _, row)) = captured_selection_cell(host, layout, snapshot) else {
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

fn current_selection_autoscroll_direction(
    host: &WindowHost,
    layout: LayoutMetrics,
    modal_open: bool,
) -> Option<SelectionAutoscroll> {
    if !host.mouse.left_drag_active
        || !host.mouse.selection_drag_moved
        || modal_open
        || status_line_at_pointer(host, layout, host.mouse.pos.1)
    {
        return None;
    }
    let mouse_y = host.mouse.pos.1;
    let cell_height = layout.cell_height;
    let target = host.input.active_endpoint()?;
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
        terminal_cell_pitch(&terminal, cell_height, host.metrics.window_size.1),
    )
}

pub(super) fn refresh_selection_autoscroll_direction(
    host: &mut WindowHost,
    layout: LayoutMetrics,
    modal_open: bool,
) -> Option<SelectionAutoscroll> {
    let direction = current_selection_autoscroll_direction(host, layout, modal_open);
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
    layout: LayoutMetrics,
) -> AutoscrollStep {
    let Some(target) = host.input.active_endpoint() else {
        return AutoscrollStep::Stopped;
    };
    let mut terminal = target.terminal.lock();
    let pos = terminal_mouse_position(
        &terminal,
        layout,
        host.metrics.window_size.1,
        host.mouse.pos,
    );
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
    if let Some(new_sel) = extend_mouse_selection(target, &terminal, (pos.col, pos.row), false) {
        terminal.set_selection(Some(new_sel));
    }
    terminal.invalidate_snapshot_rows();
    AutoscrollStep::Scrolled
}

pub(super) fn run_selection_autoscroll(
    host: &mut WindowHost,
    now: Instant,
) {
    if !host.mouse.left_drag_active || !host.mouse.selection_drag_moved {
        clear_selection_autoscroll(&mut host.mouse);
        return;
    }
    let (layout, modal_open) = {
        let state = host.render.input_state.lock();
        (
            LayoutMetrics::from(&*state),
            super::active_modal(&state, &host.modals).is_some(),
        )
    };
    let Some(direction) = refresh_selection_autoscroll_direction(host, layout, modal_open) else {
        clear_selection_autoscroll(&mut host.mouse);
        return;
    };

    let due = host.mouse.selection_autoscroll_next.unwrap_or(now);
    if now < due {
        return;
    }

    match apply_selection_autoscroll(host, direction, layout) {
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

/// Maximum time between clicks that still count as part of a sequence.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

pub(super) fn finish_mouse_selection(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    if !pressed && button == MouseButton::Left && host.mouse.left_drag_active {
        stop_selection_drag(&mut host.mouse);
        if let Some(target) = host.input.active_endpoint() {
            let mut terminal = target.terminal.lock();
            let (presented, captured) = target.route.with_presentation(|presented, selection| {
                let captured = selection.clone();
                if captured
                    .as_ref()
                    .is_some_and(|selection| selection.text().is_none())
                {
                    selection.take();
                }
                (presented.cloned(), captured)
            });
            let text = if let Some(selection) = captured.as_ref() {
                selection.text().map(str::to_owned)
            } else {
                captured_or_live_text(target, &terminal, presented)
            };
            if let Some(text) = text {
                terminal.clipboard.set_primary_selection(text);
            } else {
                terminal.clear_selection();
            }
        }
        host.notify_interaction_changed();
        return true;
    }
    false
}

struct SelectionClick {
    cell: (u32, u32),
    count: u32,
}

impl SelectionClick {
    fn at(
        mouse: &MouseRuntime,
        cell: (u32, u32),
    ) -> Self {
        Self {
            cell,
            count: next_click_count(mouse, cell),
        }
    }

    fn mode(&self) -> SelectionMode {
        match self.count {
            2 => SelectionMode::Word,
            3 => SelectionMode::Line,
            _ => SelectionMode::Char,
        }
    }
}

enum SelectionGesture {
    Start(SelectionClick),
    Extend,
}

enum SelectionSurface {
    Live,
    Captured,
}

fn begin_selection_drag(
    host: &mut WindowHost,
    tab_id: TabId,
    gesture: SelectionGesture,
    surface: SelectionSurface,
    layout: LayoutMetrics,
) {
    let extended = matches!(gesture, SelectionGesture::Extend);
    if let SelectionGesture::Start(click) = gesture {
        host.mouse.click_count = click.count;
        host.mouse.last_click_cell = Some(click.cell);
        host.mouse.last_click_time = Some(Instant::now());
    }
    clear_command_editor_selection_for_tab(host, tab_id);
    host.mouse.left_drag_active = true;
    host.mouse.selection_drag_moved = extended;
    match surface {
        SelectionSurface::Live => {
            refresh_selection_autoscroll_direction(host, layout, false);
        }
        SelectionSurface::Captured => super::clear_selection_autoscroll(&mut host.mouse),
    }
    host.notify_interaction_changed();
}

pub(super) fn handle_terminal_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
    layout: LayoutMetrics,
    last_presented_tab: Option<TabId>,
) {
    if pressed && status_line_at_pointer(host, layout, host.mouse.pos.1) {
        return;
    }
    match (button, pressed) {
        (MouseButton::Left, true) => {
            let Some(tab_id) = host.input.active_tab else {
                return;
            };
            let Some(target) = host.input.endpoints.get(&tab_id) else {
                return;
            };
            let mut terminal = target.terminal.lock();
            let frozen = terminal_output_is_synchronized(target, &terminal);
            let position = terminal_mouse_position(
                &terminal,
                layout,
                host.metrics.window_size.1,
                host.mouse.pos,
            );
            let (col, viewport_row) = (position.col, position.row);
            let modifiers = host.keyboard.effective_modifiers();
            let shift = modifiers.shift_key();
            let press = target.route.with_presentation(|presented, captured| {
                if host.window.is_some()
                    && (last_presented_tab != Some(tab_id) || presented.is_none())
                {
                    return SelectionPress::AwaitingFrame;
                }
                if frozen
                    || presented.is_some_and(|scene| {
                        scene.is_synchronized()
                            || !terminal.matches_render_snapshot(&scene.snapshot)
                    })
                    || shift && captured.is_some()
                {
                    let gesture = presented.and_then(|scene| {
                        capture_mouse_press(
                            host,
                            layout,
                            &terminal,
                            &scene.snapshot,
                            captured,
                            shift,
                        )
                    });
                    return SelectionPress::Captured(gesture);
                }
                captured.take();
                SelectionPress::Live(presented.map(|scene| scene.snapshot.clone()))
            });
            let snapshot = match press {
                SelectionPress::AwaitingFrame => {
                    if let Some(window) = &host.window {
                        window.request_redraw();
                    }
                    return;
                }
                SelectionPress::Captured(gesture) => {
                    if let Some(gesture) = gesture {
                        terminal.clear_selection();
                        drop(terminal);
                        begin_selection_drag(
                            host,
                            tab_id,
                            gesture,
                            SelectionSurface::Captured,
                            layout,
                        );
                    }
                    return;
                }
                SelectionPress::Live(snapshot) => snapshot,
            };
            let prompt = sticky_prompt_at_pointer(target, &terminal, viewport_row);
            if modifiers.control_key() {
                let link = if let Some(prompt) = &prompt {
                    view::hyperlink_in_row(&prompt.row, &terminal.hyperlinks, col)
                } else {
                    view::rendered_hyperlink_at(
                        terminal.active(),
                        terminal.viewport(),
                        &terminal.hyperlinks,
                        terminal.on_alt_screen(),
                        viewport_row,
                        col,
                    )
                };
                if let Some(url) = link.map(str::to_owned) {
                    drop(terminal);
                    if url.split_once("://").is_some_and(|(scheme, rest)| {
                        !rest.is_empty()
                            && (scheme.eq_ignore_ascii_case("https")
                                || scheme.eq_ignore_ascii_case("http"))
                    }) {
                        request_permission(host, tab_id, PermissionRequest::OpenLink(url));
                    }
                    return;
                }
            }
            if shift
                && let Some(selection) =
                    extend_mouse_selection(target, &terminal, (col, viewport_row), true)
            {
                terminal.set_selection(Some(selection));
                host.mouse.live_drag_anchor = snapshot.and_then(|snapshot| {
                    terminal41::selection::CapturedSelection::from_live(snapshot, &terminal)
                });
                drop(terminal);
                begin_selection_drag(
                    host,
                    tab_id,
                    SelectionGesture::Extend,
                    SelectionSurface::Live,
                    layout,
                );
                return;
            }
            let click = SelectionClick::at(&host.mouse, (col, viewport_row));
            let mode = click.mode();
            let selection = if let Some(prompt) = prompt {
                start_document_selection(terminal.active(), prompt.rendered_row, col, mode)
            } else {
                start_rendered_selection(
                    terminal.active(),
                    terminal.viewport(),
                    terminal.on_alt_screen(),
                    col,
                    viewport_row,
                    mode,
                )
            };
            host.mouse.live_drag_anchor =
                snapshot
                    .filter(|_| selection.is_some())
                    .and_then(|snapshot| {
                        let (col, _, row) = captured_selection_cell(host, layout, &snapshot)?;
                        terminal41::selection::CapturedSelection::start(snapshot, row, col, mode)
                    });
            terminal.set_selection(selection);
            drop(terminal);
            begin_selection_drag(
                host,
                tab_id,
                SelectionGesture::Start(click),
                SelectionSurface::Live,
                layout,
            );
        }
        (MouseButton::Left, false) => {}
        (MouseButton::Middle, true) => {
            if let Some(tab_id) = host.input.active_tab {
                super::request_local_paste(
                    host,
                    tab_id,
                    ClipboardKind::Primary,
                    LocalPasteDestination::Terminal,
                );
            }
        }
        (MouseButton::Right, true) => {
            if let Some(tab_id) = host.input.active_tab
                && copy_active_selection_to_clipboard(
                    host,
                    tab_id,
                    ClipboardKind::Clipboard,
                    true,
                    false,
                )
                .is_none()
            {
                super::request_local_paste(
                    host,
                    tab_id,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            }
            host.notify_interaction_changed();
        }
        _ => {}
    }
}

enum SelectionPress {
    AwaitingFrame,
    Captured(Option<SelectionGesture>),
    Live(Option<Arc<terminal41::TermSnapshot>>),
}

pub(super) fn terminal_scene_is_frozen(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
) -> bool {
    target
        .route
        .presented_scene()
        .as_ref()
        .is_some_and(crate::session::PresentedTerminalScene::is_synchronized)
        || terminal_output_is_synchronized(target, terminal)
}

pub(super) fn terminal_output_is_synchronized(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
) -> bool {
    terminal41::host::synchronized_update_active(terminal.modes.synchronized_update_since)
        || target
            .snapshot_output
            .lock()
            .output_buffer()
            .synchronized_update_active
}

fn capture_mouse_press(
    host: &WindowHost,
    layout: LayoutMetrics,
    terminal: &terminal41::Terminal,
    snapshot: &Arc<terminal41::TermSnapshot>,
    captured: &mut Option<Arc<terminal41::selection::CapturedSelection>>,
    shift: bool,
) -> Option<SelectionGesture> {
    use terminal41::selection::CapturedSelection;

    let (col, display_row, row) = captured_selection_cell(host, layout, snapshot)?;
    let extended = if shift {
        captured
            .as_ref()
            .and_then(|selection| selection.extend(snapshot.clone(), row, col, true))
            .or_else(|| {
                CapturedSelection::from_live(snapshot.clone(), terminal)?.extend(
                    snapshot.clone(),
                    row,
                    col,
                    true,
                )
            })
    } else {
        None
    };
    let (selection, gesture) = if let Some(selection) = extended {
        (selection, SelectionGesture::Extend)
    } else {
        let click = SelectionClick::at(&host.mouse, (col, display_row));
        let selection = CapturedSelection::start(snapshot.clone(), row, col, click.mode())?;
        (selection, SelectionGesture::Start(click))
    };
    *captured = Some(Arc::new(selection));
    Some(gesture)
}

pub(super) fn captured_selection_cell(
    host: &WindowHost,
    layout: LayoutMetrics,
    snapshot: &terminal41::TermSnapshot,
) -> Option<(u32, u32, u32)> {
    let LayoutMetrics {
        cell_width: cell_w,
        cell_height: cell_h,
        gutter_width: gutter,
        tab_count,
    } = layout;
    let tab_bar = layout.tab_bar_height();
    let pitch = renderer41::layout::FrameLayout::snapshot_row_pitch(
        cell_h,
        tab_count > 0,
        host.metrics.window_size.1,
        snapshot,
    );
    let (x, y) = host.mouse.pos;
    let terminal_bottom = f64::from(tab_bar) + f64::from(pitch) * f64::from(snapshot.viewport_rows);
    if status_line_contains_y(snapshot.status_line_row, tab_bar, pitch, y)
        || !host.mouse.left_drag_active && y >= terminal_bottom
    {
        return None;
    }
    let (left, pitch_x) = renderer41::layout::terminal_columns(
        cell_w,
        gutter,
        snapshot.viewport_cols,
        snapshot.on_alt_screen,
    );
    let col =
        font_grid_pixel((x as u32).saturating_sub(left), pitch_x, cell_w.max(1)) / cell_w.max(1);
    let row = (((y.max(0.0) as u32).saturating_sub(tab_bar) as f32 + 0.5) / pitch) as u32;
    let col = col.min(snapshot.viewport_cols.saturating_sub(1));
    let display_row = row.min(snapshot.viewport_rows.saturating_sub(1));
    let offset = renderer41::layout::terminal_block_y_offset_rows(&snapshot.rows, snapshot);
    let row = snapshot.rows.iter().find(|row| {
        row.screen_row < snapshot.viewport_rows
            && renderer41::layout::snapshot_display_row(row.screen_row, snapshot, offset)
                == display_row
    })?;
    Some((col, display_row, row.screen_row))
}

pub(super) fn sticky_prompt_at_pointer<'a>(
    target: &InputEndpoint,
    terminal: &'a terminal41::Terminal,
    viewport_row: u32,
) -> Option<view::StickyPrompt<'a>> {
    if viewport_row != 0 || terminal.on_alt_screen() || terminal.viewport().rows <= 1 {
        return None;
    }
    let snapshot = target.snapshot_output.lock();
    let snapshot = snapshot.output_buffer();
    if !renderer41::frame_state::sticky_prompt_can_cover_top_row(snapshot) {
        return None;
    }
    view::sticky_prompt_above_view(
        terminal.active(),
        terminal.viewport(),
        snapshot.viewport_rows,
    )
}

fn extend_mouse_selection(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    (col, row): (u32, u32),
    restart_at_start: bool,
) -> Option<terminal41::selection::Selection> {
    let selection = terminal.selection()?;
    let restarted;
    let selection = if restart_at_start {
        restarted = selection.restart_at_ordered_start();
        &restarted
    } else {
        selection
    };
    if let Some(prompt) = sticky_prompt_at_pointer(target, terminal, row) {
        extend_document_selection(selection, terminal.active(), prompt.rendered_row, col)
    } else {
        extend_rendered_selection(
            selection,
            terminal.active(),
            terminal.viewport(),
            terminal.on_alt_screen(),
            col,
            row,
        )
    }
}

fn next_click_count(
    mouse: &MouseRuntime,
    cell: (u32, u32),
) -> u32 {
    let within_window = mouse
        .last_click_time
        .is_some_and(|t| t.elapsed() <= MULTI_CLICK_WINDOW);
    let same_cell = mouse.last_click_cell == Some(cell);
    if within_window && same_cell && mouse.click_count < 3 {
        mouse.click_count + 1
    } else {
        1
    }
}

/// Mouse protocols use the integer cell dimensions reported to the terminal.
pub(super) fn font_grid_pixel(
    pixel: u32,
    pitch: f32,
    nominal: u32,
) -> u32 {
    ((pixel as f64 + 0.5) * f64::from(nominal) / f64::from(pitch)) as u32
}

pub(super) fn mouse_report_position_from_pixels(
    raw_x: u32,
    raw_y: u32,
    cell_w: u32,
    cell_h: u32,
    (gutter_w, pitch_x): (u32, f32),
    cols: u32,
    rows: u32,
    terminal_row_offset: u32,
    pitch_y: f32,
) -> MouseReportPosition {
    let cell_w = cell_w.max(1);
    let cell_h = cell_h.max(1);
    let cols = cols.max(1);
    let rows = rows.max(1);
    let tab_bar = renderer41::layout::tab_bar_height(cell_h);
    let pixel_x = font_grid_pixel(raw_x.saturating_sub(gutter_w), pitch_x, cell_w)
        .min(cols.saturating_mul(cell_w).saturating_sub(1));
    let pixel_y = font_grid_pixel(raw_y.saturating_sub(tab_bar), pitch_y, cell_h)
        .saturating_add(terminal_row_offset.saturating_mul(cell_h))
        .min(rows.saturating_mul(cell_h).saturating_sub(1));

    MouseReportPosition {
        col: (pixel_x / cell_w).min(cols.saturating_sub(1)),
        row: (pixel_y / cell_h).min(rows.saturating_sub(1)),
        pixel_x,
        pixel_y,
    }
}

pub(super) fn terminal_mouse_position(
    terminal: &terminal41::Terminal,
    LayoutMetrics {
        cell_width: cell_w,
        cell_height: cell_h,
        gutter_width: gutter_w,
        ..
    }: LayoutMetrics,
    window_height: u32,
    (x, y): (f64, f64),
) -> MouseReportPosition {
    let (left, pitch_x) = renderer41::layout::terminal_columns(
        cell_w,
        gutter_w,
        terminal.viewport().cols,
        terminal.on_alt_screen(),
    );
    mouse_report_position_from_pixels(
        x.max(0.0) as u32,
        y.max(0.0) as u32,
        cell_w,
        cell_h,
        (left, pitch_x),
        terminal.viewport().cols.max(1),
        terminal.viewport().rows.max(1),
        0,
        terminal_cell_pitch(terminal, cell_h, window_height),
    )
}

pub(crate) fn terminal_cell_pitch(
    terminal: &terminal41::Terminal,
    cell_h: u32,
    window_height: u32,
) -> f32 {
    renderer41::layout::terminal_cell_pitch(
        window_height.saturating_sub(renderer41::layout::tab_bar_height(cell_h)),
        cell_h,
        terminal41::view::total_rows(terminal.active(), terminal.viewport()),
        terminal.search().is_active(),
    )
}

pub(super) fn status_line_at_pointer(
    host: &WindowHost,
    layout: LayoutMetrics,
    y: f64,
) -> bool {
    let Some(target) = host
        .input
        .active_tab
        .and_then(|tab| host.input.endpoints.get(&tab))
    else {
        return false;
    };
    let cell_h = layout.cell_height;
    let tab_bar = layout.tab_bar_height();
    let window_height = host.metrics.window_size.1;
    if let Some(scene) = target.route.presented_scene().as_ref() {
        let snapshot = &scene.snapshot;
        let pitch = renderer41::layout::FrameLayout::snapshot_row_pitch(
            cell_h,
            layout.tab_count > 0,
            window_height,
            snapshot,
        );
        return status_line_contains_y(snapshot.status_line_row, tab_bar, pitch, y);
    }
    let terminal = target.terminal.lock();
    let row = view::status_line_visible(terminal.active()).then_some(terminal.viewport().rows);
    let pitch = renderer41::layout::terminal_cell_pitch(
        window_height.saturating_sub(tab_bar),
        cell_h,
        view::total_rows(terminal.active(), terminal.viewport()),
        terminal.search().is_active(),
    );
    status_line_contains_y(row, tab_bar, pitch, y)
}

fn status_line_contains_y(
    row: Option<u32>,
    tab_bar: u32,
    pitch: f32,
    y: f64,
) -> bool {
    row.is_some_and(|row| {
        let top = f64::from(tab_bar as f32 + pitch * row as f32);
        (top..top + f64::from(pitch)).contains(&y)
    })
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
