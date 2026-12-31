use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use commands41::EditOutcome;
use commands41::clear_selection as clear_editor_selection;
use commands41::selected_text;
use terminal41::selection::CapturedSelection;
use terminal41::selection::SelectionExtend;
use terminal41::selection::SelectionMode;
use terminal41::selection::extend_document_selection;
use terminal41::selection::extend_rendered_selection;
use terminal41::selection::restart_document_selection;
use terminal41::selection::selection_text;
use terminal41::selection::start_document_selection;
use terminal41::selection::start_rendered_selection;
use terminal41::view;
use winit::event::MouseButton;

use super::MouseReportPosition;
use super::PaneSession;
use super::SelectionAutoscroll;
use super::SelectionCopySource;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
use super::geometry::LayoutMetrics;
use super::geometry::TerminalViewportGeometry;
use crate::session::PresentedTerminalScene;
use crate::window_host::command_runtime::refresh_command_editor_view;
use crate::window_host::interaction::show_toast;
use crate::window_host::state::MouseRuntime;

const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(45);

pub(super) fn captured_or_live_text(
    target: &super::PaneSession,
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
    tab_id: ViewId,
) -> bool {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    clear_endpoint_selection(target)
}

pub(super) fn clear_endpoint_selection(target: &PaneSession) -> bool {
    let (live_cleared, captured) = {
        let mut terminal = target.terminal.lock();
        let captured = target.route.take_captured_selection().is_some();
        (terminal.clear_selection(), captured)
    };
    if live_cleared {
        // Wake this endpoint's own worker so clearing selection on a visible
        // non-active pane publishes a snapshot without the stale highlight.
        target.wake_terminal();
    }
    live_cleared || captured
}

pub(crate) fn clear_command_editor_selection_for_tab(
    host: &mut WindowHost,
    tab_id: ViewId,
) -> bool {
    let changed = {
        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
            return false;
        };
        clear_editor_selection(&mut target.shell_editor.editor) == EditOutcome::Updated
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
    tab_id: ViewId,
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
    let editor_selection = selected_text(&target.shell_editor.editor);
    let source = selection_copy_source(
        terminal_has_selection,
        editor_selection.is_some(),
        editor_open,
    )?;

    let payload = match source {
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
            .shell_editor
            .editor
            .selection()
            .zip(editor_selection)
            .map(|(selection, text)| {
                (
                    CopySelection::Editor {
                        selection,
                        revision: target.shell_editor.editor.selection_revision(),
                    },
                    text,
                )
            }),
    };
    drop(terminal);
    let Some((selection, text)) = payload else {
        show_toast(host, "Could not copy the selection");
        return Some(source);
    };
    let clear = clear_after_copy.then(|| (selection, text.clone()));
    let started = start_clipboard_copy(
        &target.clipboard,
        &host.render.event_proxy,
        tab_id,
        kind,
        text,
        clear,
    );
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
    proxy: &crate::app_events::WindowProxy,
    tab_id: ViewId,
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
    tab_id: ViewId,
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
            target.shell_editor.editor.selection_revision() == revision
                && target.shell_editor.editor.selection() == Some(selection)
                && selected_text(&target.shell_editor.editor).as_deref() == Some(&text)
                && clear_editor_selection(&mut target.shell_editor.editor) == EditOutcome::Updated
        }
    };
    if cleared && host.input.active_tab == Some(tab_id) {
        refresh_command_editor_view(host);
        host.notify_interaction_changed();
    }
}

#[derive(Clone, Copy)]
pub(super) struct SelectionPointer<'a> {
    pub(super) mouse: &'a MouseRuntime,
    pub(super) layout: LayoutMetrics,
    pub(super) rect: view41::ViewRect,
}

fn extend_presented_selection(
    pointer: SelectionPointer<'_>,
    selection: &CapturedSelection,
    snapshot: &Arc<terminal41::TermSnapshot>,
) -> Option<CapturedSelection> {
    let (col, _, row) = captured_cell(pointer, snapshot)?;
    selection.extend(snapshot.clone(), row, col, SelectionExtend::Drag)
}

#[cfg(test)]
pub(super) fn extend_selection_to_mouse(
    host: &mut WindowHost,
    layout: LayoutMetrics,
) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    let rect = {
        let state = host.render.input_state.lock();
        super::mouse::active_pane_rect(host, &state, Some(tab_id), layout)
    };
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return false;
    };
    let pointer = SelectionPointer {
        mouse: &host.mouse,
        layout,
        rect,
    };
    let mut terminal = target.terminal.lock();
    let changed = target.route.with_presentation(|scene, captured| {
        extend_pointer_selection(pointer, target, &mut terminal, scene, captured)
    });
    drop(terminal);
    if changed == SelectionExtension::Live {
        clear_command_editor_selection_for_tab(host, tab_id);
    }
    changed != SelectionExtension::Unchanged
}

#[derive(PartialEq, Eq)]
pub(super) enum SelectionExtension {
    Unchanged,
    Captured,
    Live,
}

pub(super) fn extend_pointer_selection(
    pointer: SelectionPointer<'_>,
    target: &PaneSession,
    terminal: &mut terminal41::Terminal,
    scene: Option<&PresentedTerminalScene>,
    captured: &mut Option<Arc<CapturedSelection>>,
) -> SelectionExtension {
    if let Some(selection) = captured.as_ref() {
        let extended =
            scene.and_then(|scene| extend_presented_selection(pointer, selection, &scene.snapshot));
        if let Some(extended) = extended {
            *captured = Some(Arc::new(extended));
            return SelectionExtension::Captured;
        }
        return SelectionExtension::Unchanged;
    }
    let pos = terminal_mouse_position(terminal, pointer.layout, pointer.rect, pointer.mouse.pos);
    let cell = (pos.col, pos.row);
    let output_is_synchronized = terminal_output_is_synchronized(target, terminal);
    let frozen =
        output_is_synchronized || scene.is_some_and(PresentedTerminalScene::is_synchronized);
    let mut new_sel = if frozen {
        None
    } else {
        extend_mouse_selection(target, terminal, cell, SelectionExtend::Drag)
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
            pointer.mouse.live_drag_anchor.as_ref()
        } else {
            live_capture = CapturedSelection::from_live(snapshot.clone(), terminal);
            live_capture
                .as_ref()
                .or(pointer.mouse.live_drag_anchor.as_ref().filter(|_| frozen))
        };
        if let Some(extended) =
            selection.and_then(|selection| extend_presented_selection(pointer, selection, snapshot))
        {
            let live_text = selection_text(new_sel.as_ref(), terminal.active());
            if frozen || extended.text() != live_text.as_deref() {
                terminal.clear_selection();
                *captured = Some(Arc::new(extended));
                return SelectionExtension::Captured;
            }
        } else if !frozen {
            let Some((col, _, row)) = captured_cell(pointer, snapshot) else {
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
    layout: LayoutMetrics,
    pane_top: u32,
    viewport_rows: u32,
    cell_pitch: f32,
) -> Option<SelectionAutoscroll> {
    if layout.cell_height == 0 || viewport_rows == 0 {
        return None;
    }

    let terminal_top = f64::from(pane_top);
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
    rect: view41::ViewRect,
    modal_open: bool,
) -> Option<SelectionAutoscroll> {
    if !host.mouse.left_drag_active || !host.mouse.selection_drag_moved || modal_open {
        return None;
    }
    let mouse_y = host.mouse.pos.1;
    let target = host.input.active_endpoint()?;
    let terminal = target.terminal.lock();
    let (scene, captured) = target.route.presentation_snapshot();
    if pointer_over_status(&terminal, scene.as_ref(), layout, rect, mouse_y) {
        return None;
    }
    pointer_autoscroll_direction(
        SelectionPointer {
            mouse: &host.mouse,
            layout,
            rect,
        },
        target,
        &terminal,
        scene.as_ref(),
        captured.is_some(),
    )
}

pub(super) fn pointer_autoscroll_direction(
    pointer: SelectionPointer<'_>,
    target: &PaneSession,
    terminal: &terminal41::Terminal,
    scene: Option<&PresentedTerminalScene>,
    captured: bool,
) -> Option<SelectionAutoscroll> {
    let SelectionPointer {
        mouse,
        layout,
        rect,
    } = pointer;
    let mouse_y = mouse.pos.1;
    if !captured
        && (terminal.selection().is_none()
            || scene.is_some_and(PresentedTerminalScene::is_synchronized)
            || terminal_output_is_synchronized(target, terminal))
    {
        return None;
    }
    let viewport_rows = terminal.viewport().rows;
    selection_autoscroll_direction(
        mouse_y,
        layout,
        rect.y,
        viewport_rows,
        TerminalViewportGeometry::live_in_rect(layout, rect, terminal).pitch_y,
    )
}

pub(super) fn refresh_selection_autoscroll_direction(
    host: &mut WindowHost,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    modal_open: bool,
) -> Option<SelectionAutoscroll> {
    let direction = current_selection_autoscroll_direction(host, layout, rect, modal_open);
    set_selection_autoscroll_direction(&mut host.mouse, direction);
    direction
}

pub(super) fn set_selection_autoscroll_direction(
    mouse: &mut MouseRuntime,
    direction: Option<SelectionAutoscroll>,
) {
    if mouse.selection_autoscroll_direction != direction {
        mouse.selection_autoscroll_next = None;
        mouse.selection_autoscroll_direction = direction;
    }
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
    rect: view41::ViewRect,
) -> AutoscrollStep {
    let Some(target) = host.input.active_endpoint() else {
        return AutoscrollStep::Stopped;
    };
    let mut terminal = target.terminal.lock();
    let pos = terminal_mouse_position(&terminal, layout, rect, host.mouse.pos);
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
    if let Some(new_sel) =
        extend_mouse_selection(target, &terminal, (pos.col, pos.row), SelectionExtend::Drag)
    {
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
    let layout = host.layout_metrics();
    let (rect, modal_open) = {
        let state = host.render.input_state.lock();
        let rect = super::mouse::active_pane_rect(host, &state, host.input.active_tab, layout);
        (rect, host.modals.active_modal().is_some())
    };
    let Some(direction) = refresh_selection_autoscroll_direction(host, layout, rect, modal_open)
    else {
        clear_selection_autoscroll(&mut host.mouse);
        return;
    };

    let due = host.mouse.selection_autoscroll_next.unwrap_or(now);
    if now < due {
        return;
    }

    match apply_selection_autoscroll(host, direction, layout, rect) {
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
            let text = {
                let mut terminal = target.terminal.lock();
                let (presented, captured) =
                    target.route.with_presentation(|presented, selection| {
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
                if text.is_none() {
                    terminal.clear_selection();
                }
                text
            };
            if let Some(text) = text {
                target.clipboard.set_primary_selection(text);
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
    rectangular: bool,
}

impl SelectionClick {
    fn at(
        mouse: &MouseRuntime,
        cell: (u32, u32),
        rectangular: bool,
    ) -> Self {
        Self {
            cell,
            count: if rectangular {
                0
            } else {
                next_click_count(mouse, cell)
            },
            rectangular,
        }
    }

    fn mode(&self) -> SelectionMode {
        if self.rectangular {
            return SelectionMode::Block;
        }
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
    tab_id: ViewId,
    gesture: SelectionGesture,
    surface: SelectionSurface,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
) {
    let extended = matches!(gesture, SelectionGesture::Extend);
    if let SelectionGesture::Start(click) = gesture {
        host.mouse.click_count = click.count;
        host.mouse.last_click_cell = (!click.rectangular).then_some(click.cell);
        host.mouse.last_click_time = (!click.rectangular).then(Instant::now);
    }
    clear_command_editor_selection_for_tab(host, tab_id);
    host.mouse.left_drag_active = true;
    host.mouse.selection_drag_moved = extended;
    match surface {
        SelectionSurface::Live => {
            refresh_selection_autoscroll_direction(host, layout, rect, false);
        }
        SelectionSurface::Captured => {
            crate::window_host::selection::clear_selection_autoscroll(&mut host.mouse)
        }
    }
    host.notify_interaction_changed();
}

struct UrlClickContext<'a> {
    detect_urls: bool,
    pointer: SelectionPointer<'a>,
    #[cfg(test)]
    fallback_completion_editor: Option<commands41::CommandLineView>,
}

impl UrlClickContext<'_> {
    fn overlay_blocks(
        &self,
        snap: &terminal41::TermSnapshot,
        images: &[terminal41::VisibleImage],
        captured_selection: Option<&terminal41::selection::CapturedSelection>,
        presented_popup: Option<(f32, f32, f32, f32)>,
    ) -> bool {
        let pointer = (
            self.pointer.mouse.pos.0 as f32,
            self.pointer.mouse.pos.1 as f32,
        );
        let metrics = self.pointer.layout.view_metrics();
        let rect = self.pointer.rect;
        let covered_by_completion = if let Some(popup_rect) = presented_popup {
            crate::renderer::frame_prep::rect_contains(popup_rect, pointer)
        } else {
            #[cfg(test)]
            {
                self.fallback_completion_editor
                    .as_ref()
                    .is_some_and(|editor| {
                        crate::renderer::frame_prep::completion_popup_rect(
                            snap,
                            captured_selection,
                            editor,
                            metrics,
                            rect,
                            None,
                        )
                        .is_some_and(|popup_rect| {
                            crate::renderer::frame_prep::rect_contains(popup_rect, pointer)
                        })
                    })
            }
            #[cfg(not(test))]
            {
                let _ = captured_selection;
                false
            }
        };
        covered_by_completion
            || crate::renderer::frame_prep::foreground_image_contains(
                snap, images, metrics, rect, pointer,
            )
    }

    fn resolve_presented(
        &self,
        scene: &PresentedTerminalScene,
        captured: Option<&terminal41::selection::CapturedSelection>,
        presented_popup: Option<(f32, f32, f32, f32)>,
    ) -> Option<String> {
        if !self.detect_urls
            || self.overlay_blocks(&scene.snapshot, &scene.images, captured, presented_popup)
        {
            return None;
        }
        captured_plain_text_url(self.pointer, &scene.snapshot)
    }

    fn resolve_live(
        &self,
        terminal: &mut terminal41::Terminal,
        presented: Option<(
            &terminal41::TermSnapshot,
            &[terminal41::VisibleImage],
            Option<(f32, f32, f32, f32)>,
        )>,
        captured: Option<&terminal41::selection::CapturedSelection>,
        col: u32,
        viewport_row: u32,
    ) -> Option<String> {
        if !TerminalViewportGeometry::live_in_rect(self.pointer.layout, self.pointer.rect, terminal)
            .contains(self.pointer.mouse.pos)
        {
            return None;
        }
        let headless_snapshot = presented
            .is_none()
            .then(|| snapshot_with_sticky_prompt(terminal));
        let (click_snapshot, images, popup) = match presented {
            Some(parts) => parts,
            None => {
                let snap = headless_snapshot.as_ref().expect("snapshot available");
                (snap, snap.visuals.images.as_ref(), None)
            }
        };
        if self.overlay_blocks(click_snapshot, images, captured, popup) {
            return None;
        }
        resolve_live_click_link(
            terminal,
            click_snapshot,
            self.pointer,
            self.detect_urls,
            col,
            viewport_row,
        )
    }
}

pub(super) fn start_terminal_selection(
    host: &mut WindowHost,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    pane_presented: bool,
) -> Option<(ViewId, String)> {
    let tab_id = host.input.active_tab?;
    let target = host.input.endpoints.get(&tab_id)?;
    let (detect_urls, composing) = {
        let state = host.render.input_state.lock();
        let composing = state.preedit.as_ref().is_some_and(|preedit| {
            preedit.field == renderer41::PreeditField::Terminal && !preedit.text.is_empty()
        });
        (state.detect_urls(), composing)
    };
    #[cfg(test)]
    let fallback_completion_editor = {
        let state = host.render.input_state.lock();
        (host.window.is_none() && !state.popups_cover_terminal() && !composing)
            .then(|| crate::window_host::command_editor_view_for_input_tab(&state, tab_id))
            .flatten()
            .cloned()
    };
    let mut terminal = target.terminal.lock();
    let frozen = terminal_output_is_synchronized(target, &terminal);
    let position = terminal_mouse_position(&terminal, layout, rect, host.mouse.pos);
    let (col, viewport_row) = (position.col, position.row);
    let modifiers = host.keyboard.effective_modifiers();
    let shift = modifiers.shift_key();
    let alt = modifiers.alt_key();
    // Ctrl+Alt+drag selects a rectangle on desktops that reserve Alt+drag for
    // window movement, so only open hyperlinks when Alt is not held.
    let url_click = (modifiers.control_key() && !alt && !composing).then_some(UrlClickContext {
        detect_urls,
        pointer: SelectionPointer {
            mouse: &host.mouse,
            layout,
            rect,
        },
        #[cfg(test)]
        fallback_completion_editor,
    });
    let press = target
        .route
        .with_presentation_and_popup(|presented, captured, presented_popup| {
            if host.window.is_some() && (!pane_presented || presented.is_none()) {
                return SelectionPress::AwaitingFrame;
            }
            let content_differs = frozen
                || presented.is_some_and(|scene| {
                    scene.is_synchronized() || !terminal.matches_render_snapshot(&scene.snapshot)
                });
            if content_differs {
                if let Some(url) = url_click.as_ref().and_then(|ctx| {
                    ctx.resolve_presented(presented?, captured.as_deref(), presented_popup)
                }) {
                    return SelectionPress::Link(url);
                }
                let gesture = presented.and_then(|scene| {
                    capture_mouse_press(
                        host,
                        layout,
                        rect,
                        &terminal,
                        &scene.snapshot,
                        captured,
                        shift,
                        alt,
                    )
                });
                return SelectionPress::Captured(gesture);
            }
            if shift && captured.is_some() {
                // When the live terminal already matches the presented frame,
                // let Ctrl+Shift clicks over openable links (including OSC 8
                // links when Shift bypasses mouse tracking) open the link
                // instead of extending the captured selection.
                if let Some(url) = url_click
                    .as_ref()
                    .and_then(|ctx| {
                        ctx.resolve_live(
                            &mut terminal,
                            presented.map(|scene| {
                                (
                                    scene.snapshot.as_ref(),
                                    scene.images.as_ref(),
                                    presented_popup,
                                )
                            }),
                            captured.as_deref(),
                            col,
                            viewport_row,
                        )
                    })
                    .filter(|url| terminal41::is_openable_url(url))
                {
                    return SelectionPress::Link(url);
                }
                let gesture = presented.and_then(|scene| {
                    capture_mouse_press(
                        host,
                        layout,
                        rect,
                        &terminal,
                        &scene.snapshot,
                        captured,
                        shift,
                        alt,
                    )
                });
                return SelectionPress::Captured(gesture);
            }
            captured.take();
            SelectionPress::Live(presented.map(|scene| {
                (
                    scene.snapshot.clone(),
                    scene.images.clone(),
                    presented_popup,
                )
            }))
        });
    let live_scene = match press {
        SelectionPress::AwaitingFrame => {
            if let Some(window) = &host.window {
                window.request_redraw();
            }
            return None;
        }
        SelectionPress::Link(url) => {
            return Some((tab_id, url));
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
                    rect,
                );
            }
            return None;
        }
        SelectionPress::Live(scene) => scene,
    };
    if let Some(url) = url_click.as_ref().and_then(|ctx| {
        ctx.resolve_live(
            &mut terminal,
            live_scene
                .as_ref()
                .map(|(snap, images, popup)| (snap.as_ref(), images.as_ref(), *popup)),
            None,
            col,
            viewport_row,
        )
    }) {
        return Some((tab_id, url));
    }
    let snapshot = live_scene.map(|(snap, _, _)| snap);
    let prompt = sticky_prompt_at_pointer(target, &terminal, viewport_row);
    let shift_extend = if alt {
        SelectionExtend::FromStartBlock
    } else {
        SelectionExtend::FromStart
    };
    if shift
        && let Some(selection) =
            extend_mouse_selection(target, &terminal, (col, viewport_row), shift_extend)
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
            rect,
        );
        return None;
    }
    let click = SelectionClick::at(&host.mouse, (col, viewport_row), alt);
    let mode = click.mode();
    let selection = if let Some(prompt) = prompt {
        start_document_selection(terminal.active(), prompt.rendered_row, col, mode)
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
    host.mouse.live_drag_anchor = snapshot
        .filter(|_| selection.is_some())
        .and_then(|snapshot| {
            let (col, _, row) = captured_selection_cell_in_rect(host, layout, rect, &snapshot)?;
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
        rect,
    );
    None
}

enum SelectionPress {
    AwaitingFrame,
    Link(String),
    Captured(Option<SelectionGesture>),
    Live(
        Option<(
            Arc<terminal41::TermSnapshot>,
            Arc<[terminal41::VisibleImage]>,
            Option<(f32, f32, f32, f32)>,
        )>,
    ),
}

pub(super) fn terminal_scene_is_frozen(
    target: &PaneSession,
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
    target: &PaneSession,
    terminal: &terminal41::Terminal,
) -> bool {
    terminal41::host::synchronized_update_active(terminal.pane().modes.synchronized_update_since())
        || target
            .snapshot_output
            .lock()
            .output_buffer()
            .synchronized_update_active
}

fn capture_mouse_press(
    host: &WindowHost,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    terminal: &terminal41::Terminal,
    snapshot: &Arc<terminal41::TermSnapshot>,
    captured: &mut Option<Arc<terminal41::selection::CapturedSelection>>,
    shift: bool,
    alt: bool,
) -> Option<SelectionGesture> {
    use terminal41::selection::CapturedSelection;

    let (col, display_row, row) = captured_selection_cell_in_rect(host, layout, rect, snapshot)?;
    let extended = if shift {
        let extend = if alt {
            SelectionExtend::FromStartBlock
        } else {
            SelectionExtend::FromStart
        };
        captured
            .as_ref()
            .and_then(|selection| selection.extend(snapshot.clone(), row, col, extend))
            .or_else(|| {
                CapturedSelection::from_live(snapshot.clone(), terminal)?.extend(
                    snapshot.clone(),
                    row,
                    col,
                    extend,
                )
            })
    } else {
        None
    };
    let (selection, gesture) = if let Some(selection) = extended {
        (selection, SelectionGesture::Extend)
    } else {
        let click = SelectionClick::at(&host.mouse, (col, display_row), alt);
        let selection = CapturedSelection::start(snapshot.clone(), row, col, click.mode())?;
        (selection, SelectionGesture::Start(click))
    };
    *captured = Some(Arc::new(selection));
    Some(gesture)
}

#[cfg(test)]
pub(super) fn captured_selection_cell(
    host: &WindowHost,
    layout: LayoutMetrics,
    snapshot: &terminal41::TermSnapshot,
) -> Option<(u32, u32, u32)> {
    let rect = {
        let state = host.render.input_state.lock();
        super::mouse::active_pane_rect(host, &state, host.input.active_tab, layout)
    };
    captured_selection_cell_in_rect(host, layout, rect, snapshot)
}

fn captured_selection_cell_in_rect(
    host: &WindowHost,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    snapshot: &terminal41::TermSnapshot,
) -> Option<(u32, u32, u32)> {
    captured_cell(
        SelectionPointer {
            mouse: &host.mouse,
            layout,
            rect,
        },
        snapshot,
    )
}

fn snapshot_with_sticky_prompt(terminal: &mut terminal41::Terminal) -> terminal41::TermSnapshot {
    let mut snap = terminal41::snapshot_terminal(terminal);
    let prompt = snap.visuals.sticky_prompt.clone();
    renderer41::frame_state::apply_sticky_prompt(&mut snap, prompt);
    snap
}

fn resolve_live_click_link(
    terminal: &terminal41::Terminal,
    snapshot: &terminal41::TermSnapshot,
    pointer: SelectionPointer<'_>,
    detect_urls: bool,
    col: u32,
    viewport_row: u32,
) -> Option<String> {
    let osc8 = if renderer41::frame_state::sticky_prompt_covers_row(snapshot, viewport_row) {
        view::sticky_prompt_above_view(
            terminal.active(),
            terminal.viewport(),
            terminal.viewport_offset(),
            snapshot.viewport_rows,
        )
        .and_then(|prompt| {
            view::sticky_prompt_hyperlink_at(
                terminal.active(),
                terminal.viewport(),
                &prompt,
                &terminal.pane().hyperlinks,
                col,
            )
        })
    } else {
        view::rendered_hyperlink_at(
            terminal.active(),
            terminal.viewport(),
            terminal.viewport_offset(),
            &terminal.pane().hyperlinks,
            viewport_row,
            col,
        )
    };
    if let Some(url) = osc8 {
        return Some(url.to_owned());
    }
    if !detect_urls {
        return None;
    }
    captured_plain_text_url(pointer, snapshot)
}

fn captured_plain_text_url(
    pointer: SelectionPointer<'_>,
    snapshot: &terminal41::TermSnapshot,
) -> Option<String> {
    let geometry =
        TerminalViewportGeometry::presented_in_rect(pointer.layout, pointer.rect, snapshot);
    if !geometry.contains(pointer.mouse.pos) {
        return None;
    }
    let (col, _, row) = captured_cell(pointer, snapshot)?;
    terminal41::url::plain_text_url_at_snapshot(snapshot, row, col).map(|hovered| hovered.url)
}

fn captured_cell(
    pointer: SelectionPointer<'_>,
    snapshot: &terminal41::TermSnapshot,
) -> Option<(u32, u32, u32)> {
    let geometry =
        TerminalViewportGeometry::presented_in_rect(pointer.layout, pointer.rect, snapshot);
    let (_, y) = pointer.mouse.pos;
    if geometry.status_contains(snapshot.status_line_row, y)
        || !pointer.mouse.left_drag_active && y >= geometry.bottom()
    {
        return None;
    }
    let hit = geometry.mouse_position(pointer.mouse.pos);
    let (col, display_row) = (hit.col, hit.row);
    let offset = renderer41::layout::terminal_block_y_offset_rows(&snapshot.rows, snapshot);
    let row = snapshot.rows.iter().find(|row| {
        row.screen_row < snapshot.viewport_rows
            && renderer41::layout::snapshot_display_row(row.screen_row, snapshot, offset)
                == display_row
    })?;
    Some((col, display_row, row.screen_row))
}

pub(super) fn sticky_prompt_at_pointer<'a>(
    target: &PaneSession,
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
        terminal.viewport_offset(),
        snapshot.viewport_rows,
    )
}

fn extend_mouse_selection(
    target: &PaneSession,
    terminal: &terminal41::Terminal,
    (col, row): (u32, u32),
    extend: SelectionExtend,
) -> Option<terminal41::selection::Selection> {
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
    if let Some(prompt) = sticky_prompt_at_pointer(target, terminal, row) {
        extend_document_selection(selection, terminal.active(), prompt.rendered_row, col)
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

pub(super) fn terminal_mouse_position(
    terminal: &terminal41::Terminal,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    position: (f64, f64),
) -> MouseReportPosition {
    TerminalViewportGeometry::live_in_rect(layout, rect, terminal).mouse_position(position)
}

#[cfg(test)]
pub(super) fn status_line_at_pointer(
    host: &WindowHost,
    layout: LayoutMetrics,
    y: f64,
) -> bool {
    let Some(endpoint) = host.input.active_endpoint() else {
        return false;
    };
    let rect = {
        let state = host.render.input_state.lock();
        super::mouse::active_pane_rect(host, &state, host.input.active_tab, layout)
    };
    let terminal = endpoint.terminal.lock();
    let scene = endpoint.route.presented_scene();
    pointer_over_status(&terminal, scene.as_ref(), layout, rect, y)
}

pub(super) fn pointer_over_status(
    terminal: &terminal41::Terminal,
    scene: Option<&PresentedTerminalScene>,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    y: f64,
) -> bool {
    if let Some(scene) = scene {
        return TerminalViewportGeometry::presented_in_rect(layout, rect, &scene.snapshot)
            .status_contains(scene.snapshot.status_line_row, y);
    }
    let row = view::status_line_visible(terminal.active()).then_some(terminal.viewport().rows);
    TerminalViewportGeometry::live_in_rect(layout, rect, terminal).status_contains(row, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_autoscroll_detects_terminal_edges() {
        let layout = LayoutMetrics {
            cell_width: 10,
            cell_height: 20,
            gutter_width: 0,
            tab_count: 1,
        };
        let top = layout.tab_bar_height();
        assert_eq!(
            selection_autoscroll_direction(25.0, layout, top, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(
            selection_autoscroll_direction(49.0, layout, top, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(
            selection_autoscroll_direction(50.0, layout, top, 5, 20.0),
            None
        );
        assert_eq!(
            selection_autoscroll_direction(110.0, layout, top, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
        assert_eq!(
            selection_autoscroll_direction(135.0, layout, top, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
    }

    #[test]
    fn selection_autoscroll_ignores_empty_viewports() {
        let mut layout = LayoutMetrics {
            cell_width: 10,
            cell_height: 0,
            gutter_width: 0,
            tab_count: 1,
        };
        let top = layout.tab_bar_height();
        assert_eq!(
            selection_autoscroll_direction(0.0, layout, top, 5, 22.5),
            None
        );
        layout.cell_height = 20;
        assert_eq!(
            selection_autoscroll_direction(0.0, layout, top, 0, 22.5),
            None
        );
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
