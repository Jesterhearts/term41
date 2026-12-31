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
use winit::event::MouseButton;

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

fn snapshot_output_synchronized(target: &PaneSession) -> bool {
    target
        .snapshot_output
        .lock()
        .output_buffer()
        .synchronized_update_active
}

/// Compute `(col, viewport_row)` and optional worker geometry check from the
/// presented frame when one exists (so `matches_render_snapshot` validates both
/// content and geometry atomically), falling back to `mirror` +
/// `geometry_generation` when no frame has been presented.
fn pointer_selection_cell(
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    pos: (f64, f64),
    mirror: &terminal41::InputMirror,
    presented: Option<&PresentedTerminalScene>,
) -> (u32, u32, Option<u64>) {
    match presented {
        Some(scene) => {
            let hit = TerminalViewportGeometry::presented_in_rect(layout, rect, &scene.snapshot)
                .mouse_position(pos);
            (hit.col, hit.row, None)
        }
        None => {
            let hit = TerminalViewportGeometry::from_mirror_in_rect(layout, rect, mirror)
                .mouse_position(pos);
            (hit.col, hit.row, Some(mirror.geometry_generation))
        }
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
    let captured = target.route.take_captured_selection().is_some();
    let had_live = target.input_mirror().has_selection_anchor;
    if had_live {
        target.clear_selection();
    }
    had_live || captured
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
    let (presented, captured) = target.route.presentation_snapshot();
    let live_read = if captured.is_none() && target.input_mirror().has_selection {
        target.read_selection_copy(
            presented.as_ref().map(|scene| scene.snapshot.clone()),
            snapshot_output_synchronized(target),
            false,
        )
    } else {
        terminal41::LiveSelectionRead {
            has_selection: false,
            copy: None,
        }
    };
    let terminal_has_selection = captured.as_ref().is_some_and(|s| s.text().is_some())
        || live_read.has_selection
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
                live_read.copy.map(|live| {
                    (
                        CopySelection::Terminal {
                            selection: live.selection,
                            revision: live.revision,
                        },
                        live.text,
                    )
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
        } => target.clear_selection_if_matches(selection, revision, text),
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
    let mirror = target.input_mirror();
    let changed = extend_pointer_selection(pointer, target, &mirror);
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
    mirror: &terminal41::InputMirror,
) -> SelectionExtension {
    let scene = target.route.with_presentation(|scene, captured| {
        if let Some(selection) = captured.as_ref() {
            let extended = scene
                .and_then(|scene| extend_presented_selection(pointer, selection, &scene.snapshot));
            if let Some(extended) = extended {
                *captured = Some(Arc::new(extended));
                return Err(SelectionExtension::Captured);
            }
            return Err(SelectionExtension::Unchanged);
        }
        Ok(scene.cloned())
    });
    let scene = match scene {
        Ok(scene) => scene,
        Err(result) => return result,
    };
    let (col, viewport_row, expected_geometry_generation) = pointer_selection_cell(
        pointer.layout,
        pointer.rect,
        pointer.mouse.pos,
        mirror,
        scene.as_ref(),
    );
    let output_synchronized_hint = snapshot_output_synchronized(target);
    let cap_cell = scene
        .as_ref()
        .and_then(|scene| captured_cell(pointer, &scene.snapshot))
        .map(|(col, _, row)| (col, row));
    let outcome = target.run_selection_command(|reply| {
        terminal41::SelectionCommand::ExtendDrag(terminal41::ExtendDragRequest {
            presented: scene.map(|scene| scene.snapshot),
            output_synchronized_hint,
            col,
            viewport_row,
            expected_geometry_generation,
            captured_cell: cap_cell,
            live_drag_anchor: pointer.mouse.live_drag_anchor.clone(),
            reply,
        })
    });
    match outcome {
        Some(terminal41::ExtendDragOutcome::Captured {
            selection,
            live_revision,
        }) => {
            let installed = target.route.with_presentation(|current_scene, captured| {
                if current_scene.is_some_and(|scene| selection.matches_scene(&scene.snapshot)) {
                    *captured = Some(selection);
                    true
                } else {
                    false
                }
            });
            if installed {
                target.clear_selection_if_revision(live_revision);
                SelectionExtension::Captured
            } else {
                SelectionExtension::Unchanged
            }
        }
        Some(terminal41::ExtendDragOutcome::Live) => SelectionExtension::Live,
        Some(terminal41::ExtendDragOutcome::Unchanged) | None => SelectionExtension::Unchanged,
    }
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
    let mirror = target.input_mirror();
    let (scene, captured) = target.route.presentation_snapshot();
    if pointer_over_status_for_mirror(&mirror, scene.as_ref(), layout, rect, mouse_y) {
        return None;
    }
    pointer_autoscroll_direction(
        SelectionPointer {
            mouse: &host.mouse,
            layout,
            rect,
        },
        target,
        &mirror,
        scene.as_ref(),
        captured.is_some(),
    )
}

pub(super) fn pointer_autoscroll_direction(
    pointer: SelectionPointer<'_>,
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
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
        && (!mirror.has_selection_anchor
            || scene.is_some_and(PresentedTerminalScene::is_synchronized)
            || terminal_output_is_synchronized_for_mirror(target, mirror))
    {
        return None;
    }
    let viewport_rows = mirror.viewport_rows;
    selection_autoscroll_direction(
        mouse_y,
        layout,
        rect.y,
        viewport_rows,
        TerminalViewportGeometry::from_mirror_in_rect(layout, rect, mirror).pitch_y,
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
    let mirror = target.input_mirror();
    if target.route.has_pending_resize(mirror.host_resize_epoch) {
        return AutoscrollStep::WaitingForPresentation;
    }
    let pos = TerminalViewportGeometry::from_mirror_in_rect(layout, rect, &mirror)
        .mouse_position(host.mouse.pos);
    let (presented, captured) = target.route.presentation_snapshot();
    let output_synchronized_hint = snapshot_output_synchronized(target);
    let captured_sent = captured.clone();
    let outcome = target.run_selection_command(|reply| {
        terminal41::SelectionCommand::Autoscroll(terminal41::SelectionAutoscrollRequest {
            direction_up: matches!(direction, SelectionAutoscroll::Up),
            presented: presented.map(|scene| scene.snapshot),
            captured,
            output_synchronized_hint,
            col: pos.col,
            viewport_row: pos.row,
            expected_geometry_generation: mirror.geometry_generation,
            reply,
        })
    });
    match outcome {
        Some(terminal41::SelectionAutoscrollOutcome::Scrolled { cleared_captured }) => {
            if cleared_captured && let Some(sent) = captured_sent {
                target.route.with_presentation(|_, current| {
                    if current
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &sent))
                    {
                        current.take();
                    }
                });
            }
            AutoscrollStep::Scrolled
        }
        Some(terminal41::SelectionAutoscrollOutcome::WaitingForPresentation) => {
            AutoscrollStep::WaitingForPresentation
        }
        Some(terminal41::SelectionAutoscrollOutcome::Stopped) | None => AutoscrollStep::Stopped,
    }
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
                let text = selection.text().map(str::to_owned);
                if text.is_none() && target.input_mirror().has_selection_anchor {
                    target.clear_selection();
                }
                text
            } else {
                target
                    .read_selection_copy(
                        presented.map(|scene| scene.snapshot),
                        snapshot_output_synchronized(target),
                        true,
                    )
                    .copy
                    .map(|live| live.text)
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
        if self.overlay_blocks(&scene.snapshot, &scene.images, captured, presented_popup) {
            return None;
        }
        resolve_snapshot_click_link(&scene.snapshot, self.pointer, self.detect_urls)
    }

    fn resolve_headless(
        &self,
        target: &PaneSession,
        mirror: &terminal41::InputMirror,
    ) -> Option<String> {
        if terminal_output_is_synchronized_for_mirror(target, mirror)
            || !TerminalViewportGeometry::from_mirror_in_rect(
                self.pointer.layout,
                self.pointer.rect,
                mirror,
            )
            .contains(self.pointer.mouse.pos)
        {
            return None;
        }
        let mut snap = target.snapshot_for_link_check(snapshot_output_synchronized(target))?;
        let prompt = snap.visuals.sticky_prompt.clone();
        renderer41::frame_state::apply_sticky_prompt(&mut snap, prompt);
        if self.overlay_blocks(&snap, snap.visuals.images.as_ref(), None, None) {
            return None;
        }
        resolve_snapshot_click_link(&snap, self.pointer, self.detect_urls)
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
    let mirror = target.input_mirror();
    let (presented, captured, presented_popup) =
        target
            .route
            .with_presentation_and_popup(|presented, captured, presented_popup| {
                (presented.cloned(), captured.clone(), presented_popup)
            });
    if host.window.is_some() && (!pane_presented || presented.is_none()) {
        if let Some(window) = &host.window {
            window.request_redraw();
        }
        return None;
    }
    let (col, viewport_row, expected_geometry_generation) =
        pointer_selection_cell(layout, rect, host.mouse.pos, &mirror, presented.as_ref());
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
    // Resolve Ctrl-click URLs purely on the UI thread before involving the
    // terminal worker. Keeping URL and overlay policy out of `terminal41`
    // avoids a worker round-trip for link clicks and preserves a single
    // consistent rule when a captured selection exists (opening a link leaves
    // it untouched, while Ctrl+Shift over an unsupported scheme falls through
    // to extend the captured selection).
    if let Some(ctx) = &url_click {
        if let Some(scene) = &presented {
            if let Some(url) = ctx.resolve_presented(scene, captured.as_deref(), presented_popup)
                && (!(shift && captured.is_some()) || terminal41::is_openable_url(&url))
            {
                return Some((tab_id, url));
            }
        } else if let Some(url) = ctx.resolve_headless(target, &mirror) {
            return Some((tab_id, url));
        }
    }
    if shift
        && captured.is_some()
        && let Some(scene) = &presented
    {
        let gesture = target.route.with_presentation(|current_scene, captured| {
            let current = current_scene?;
            let mut candidate = captured.clone();
            let gesture = capture_mouse_press(
                host,
                layout,
                rect,
                None,
                &scene.snapshot,
                &mut candidate,
                shift,
                alt,
            )?;
            let installed = candidate.as_ref()?;
            if !installed.matches_scene(&current.snapshot) {
                return None;
            }
            *captured = candidate;
            Some(gesture)
        });
        if let Some(gesture) = gesture {
            target.clear_selection();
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
    let click = SelectionClick::at(&host.mouse, (col, viewport_row), alt);
    let mode = click.mode();
    let output_synchronized_hint = snapshot_output_synchronized(target);
    let outcome = target.run_selection_command(|reply| {
        terminal41::SelectionCommand::Start(terminal41::StartSelectionRequest {
            presented: presented.as_ref().map(|scene| scene.snapshot.clone()),
            output_synchronized_hint,
            col,
            viewport_row,
            expected_geometry_generation,
            shift,
            alt,
            mode,
            reply,
        })
    })?;
    match outcome {
        terminal41::StartSelectionOutcome::Stale => None,
        terminal41::StartSelectionOutcome::Capture { from_live } => {
            let gesture = presented.as_ref().and_then(|scene| {
                target.route.with_presentation(|current_scene, captured| {
                    let current = current_scene?;
                    let mut candidate = captured.clone();
                    let gesture = capture_mouse_press(
                        host,
                        layout,
                        rect,
                        from_live,
                        &scene.snapshot,
                        &mut candidate,
                        shift,
                        alt,
                    )?;
                    let installed = candidate.as_ref()?;
                    if !installed.matches_scene(&current.snapshot) {
                        return None;
                    }
                    *captured = candidate;
                    Some(gesture)
                })
            });
            if let Some(gesture) = gesture {
                target.clear_selection();
                begin_selection_drag(
                    host,
                    tab_id,
                    gesture,
                    SelectionSurface::Captured,
                    layout,
                    rect,
                );
            }
            None
        }
        terminal41::StartSelectionOutcome::Live {
            extended,
            live_drag_anchor,
            selection_started,
        } => {
            target.route.take_captured_selection();
            if extended {
                host.mouse.live_drag_anchor = live_drag_anchor.map(Arc::new);
                begin_selection_drag(
                    host,
                    tab_id,
                    SelectionGesture::Extend,
                    SelectionSurface::Live,
                    layout,
                    rect,
                );
            } else {
                host.mouse.live_drag_anchor = presented
                    .map(|scene| scene.snapshot)
                    .filter(|_| selection_started)
                    .and_then(|snapshot| {
                        let (col, _, row) =
                            captured_selection_cell_in_rect(host, layout, rect, &snapshot)?;
                        terminal41::selection::CapturedSelection::start(snapshot, row, col, mode)
                            .map(Arc::new)
                    });
                begin_selection_drag(
                    host,
                    tab_id,
                    SelectionGesture::Start(click),
                    SelectionSurface::Live,
                    layout,
                    rect,
                );
            }
            None
        }
    }
}

pub(super) fn terminal_scene_is_frozen_for_mirror(
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
) -> bool {
    target
        .route
        .presented_scene()
        .as_ref()
        .is_some_and(crate::session::PresentedTerminalScene::is_synchronized)
        || terminal_output_is_synchronized_for_mirror(target, mirror)
}

pub(super) fn terminal_output_is_synchronized_for_mirror(
    target: &PaneSession,
    mirror: &terminal41::InputMirror,
) -> bool {
    terminal41::host::synchronized_update_active(mirror.synchronized_update_since)
        || snapshot_output_synchronized(target)
}

#[allow(clippy::too_many_arguments)]
fn capture_mouse_press(
    host: &WindowHost,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    from_live: Option<CapturedSelection>,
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
            .or_else(|| from_live?.extend(snapshot.clone(), row, col, extend))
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

fn resolve_snapshot_click_link(
    snapshot: &terminal41::TermSnapshot,
    pointer: SelectionPointer<'_>,
    detect_urls: bool,
) -> Option<String> {
    let geometry =
        TerminalViewportGeometry::presented_in_rect(pointer.layout, pointer.rect, snapshot);
    if !geometry.contains(pointer.mouse.pos) {
        return None;
    }
    let (col, _, row) = captured_cell(pointer, snapshot)?;
    if let Some(url) = snapshot.hyperlink_url(row, col) {
        return Some(url.to_owned());
    }
    if !detect_urls {
        return None;
    }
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
    let mirror = endpoint.input_mirror();
    let scene = endpoint.route.presented_scene();
    pointer_over_status_for_mirror(&mirror, scene.as_ref(), layout, rect, y)
}

pub(super) fn pointer_over_status_for_mirror(
    mirror: &terminal41::InputMirror,
    scene: Option<&PresentedTerminalScene>,
    layout: LayoutMetrics,
    rect: view41::ViewRect,
    y: f64,
) -> bool {
    if let Some(scene) = scene {
        return TerminalViewportGeometry::presented_in_rect(layout, rect, &scene.snapshot)
            .status_contains(scene.snapshot.status_line_row, y);
    }
    TerminalViewportGeometry::from_mirror_in_rect(layout, rect, mirror)
        .status_contains(mirror.status_line_row, y)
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
