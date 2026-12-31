use std::sync::Arc;
use std::time::Duration;

use clip41::ClipboardKind;
use renderer41::GutterCopyAction;
use renderer41::GutterMenuAction;
use renderer41::GutterPopupLayout;
use renderer41::GutterPopupText;
use renderer41::TabMenuAction;
use renderer41::TabMenuLayout;
use terminal41::PasteMode;
use terminal41::prompt::CommandBlockCommand;
use terminal41::prompt::CommandTextSource;

use super::chrome::PointerChromeSnapshot;
use crate::window_host::InputRuntime;
use crate::window_host::PopupRerunPasteTarget;
use crate::window_host::RenderRuntime;
use crate::window_host::SharedPresentation;
use crate::window_host::TabId;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::command_runtime::command_editor_config;
use crate::window_host::geometry::LayoutMetrics;
use crate::window_host::geometry::TerminalViewportGeometry;
use crate::window_host::input::emit_popup_rerun_paste;
use crate::window_host::interaction::show_toast;
use crate::window_host::interaction::update_gutter_popup;
use crate::window_host::paste::EditorPasteOutcome;
use crate::window_host::paste::insert_command_editor_paste;
use crate::window_host::selection::clear_command_editor_selection_for_tab;
use crate::window_host::selection::terminal_scene_is_frozen_for_mirror;
use crate::window_host::shell_editing::command_editor_ready;
use crate::window_host::terminal_state::PasteTerminalState;

pub(crate) fn close_gutter_popup(
    render: &RenderRuntime,
    input: &InputRuntime,
) {
    let popup = render.input_state.lock().gutter_popup.take();
    if let Some(popup) = popup
        && let Some(target) = input.endpoints.get(&popup.view_id)
    {
        crate::window_host::selection::clear_endpoint_selection(target);
    }
}

pub(super) fn format_duration(d: Duration) -> String {
    let seconds = d.as_secs();
    if seconds == 0 {
        return format!("{:.0}ms", d.as_secs_f64() * 1000.0);
    }
    if seconds < 60 {
        return format!("{:.1}s", d.as_secs_f64());
    }

    let seconds = seconds + u64::from(seconds < 3600 && d.subsec_millis() >= 500);
    let minutes = seconds / 60;
    if minutes < 60 {
        format!("{minutes}m {}s", seconds % 60)
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

pub(super) fn open_gutter_popup(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return false;
    };
    let mirror = target.input_mirror();
    if terminal_scene_is_frozen_for_mirror(target, &mirror) {
        return false;
    }
    // Command text is read from the live terminal, so only use a row that
    // belongs to the frame the user clicked.
    let presented = target.route.presented_scene();
    let frame_missing =
        host.window.is_some() && (!chrome.active_pane_presented || presented.is_none());
    if frame_missing {
        if let Some(window) = &host.window {
            window.request_redraw();
        }
        return false;
    }
    let previous_popup_tab = chrome.gutter_popup_tab;
    let geometry = match &presented {
        Some(scene) => TerminalViewportGeometry::presented_in_rect(
            chrome.layout,
            chrome.active_pane_rect,
            &scene.snapshot,
        ),
        None => TerminalViewportGeometry::from_mirror_in_rect(
            chrome.layout,
            chrome.active_pane_rect,
            &mirror,
        ),
    };
    let screen_row = geometry.mouse_position(host.mouse.pos).row;
    let output_synchronized_hint = target
        .snapshot_output
        .lock()
        .output_buffer()
        .synchronized_update_active;
    let expected_geometry_generation = presented.is_none().then_some(mirror.geometry_generation);
    let block = match target.open_gutter_popup(
        presented.map(|scene| scene.snapshot),
        output_synchronized_hint,
        screen_row,
        expected_geometry_generation,
        previous_popup_tab == Some(tab_id),
    ) {
        terminal41::OpenGutterPopupOutcome::FrameStale => {
            if let Some(window) = &host.window {
                window.request_redraw();
            }
            return false;
        }
        terminal41::OpenGutterPopupOutcome::NoBlock => return false,
        terminal41::OpenGutterPopupOutcome::Opened(block) => *block,
    };
    target.route.take_captured_selection();
    let duration_text = block.duration.map(format_duration);
    if previous_popup_tab.is_some_and(|previous| previous != tab_id) {
        close_gutter_popup(&host.render, &host.input);
    }
    clear_command_editor_selection_for_tab(host, tab_id);
    update_gutter_popup(
        &host.render,
        Some(crate::window_host::state::GutterPopupState {
            view: renderer41::GutterPopup {
                view_id: tab_id,
                text: Arc::new(GutterPopupText {
                    rerun: block.rerun,
                    command: block.command,
                    command_and_output: block.command_and_output,
                    output: block.output,
                }),
                anchor_x: host.mouse.pos.0.max(0.0) as f32,
                anchor_y: host.mouse.pos.1.max(0.0) as f32,
                duration_text,
                hovered_item: None,
            },
            selection_clear: block.selection_clear,
        }),
    );
    true
}

fn prepare_popup_rerun(
    host: &mut WindowHost,
    tab_id: ViewId,
) -> Option<PasteTerminalState> {
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let mirror = target.input_mirror();
    let state = target.paste_target_from_mirror(&mirror);
    target.clear_selection();
    target.route.take_captured_selection();
    Some(state)
}

pub(super) fn popup_copy_command_text(command: CommandBlockCommand) -> String {
    match command.source {
        CommandTextSource::Observed => command.text.trim().to_owned(),
        CommandTextSource::UntrustedMetadata => command.text,
    }
}

pub(super) fn popup_rerun_paste(
    text: String,
    editor_available: bool,
    bracketed_paste_enabled: bool,
) -> Option<(String, PopupRerunPasteTarget)> {
    if editor_available {
        return Some((text, PopupRerunPasteTarget::Editor));
    }

    if bracketed_paste_enabled {
        return Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)));
    }

    if text.contains(char::is_control) {
        return None;
    }

    Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
}

pub(super) fn execute_popup_action(
    host: &mut WindowHost,
    action: GutterMenuAction,
) {
    let popup = host.render.input_state.lock().gutter_popup.take();
    let Some(popup) = popup else {
        return;
    };
    let selection_clear = popup.selection_clear;
    let tab_id = popup.view.view_id;
    if host.input.active_tab != Some(tab_id) {
        return;
    }
    let text = &popup.view.text;
    match action {
        GutterMenuAction::Rerun => {
            let Some(expected) = prepare_popup_rerun(host, tab_id) else {
                return;
            };
            let Some(cmd) = text.rerun.clone() else {
                host.notify_interaction_changed();
                return;
            };
            let config = command_editor_config(&host.render);
            let editor_available = host
                .input
                .endpoints
                .get(&tab_id)
                .is_some_and(|endpoint| command_editor_ready(endpoint, &config));
            if let Some((text, target)) =
                popup_rerun_paste(cmd, editor_available, expected.bracketed())
            {
                match target {
                    PopupRerunPasteTarget::Editor => {
                        let message =
                            match insert_command_editor_paste(host, tab_id, text, Some(expected)) {
                                Ok(EditorPasteOutcome::Applied) => {
                                    "Pasted command into editor; review before Enter"
                                }
                                Ok(EditorPasteOutcome::Queued) => {
                                    "Command paste queued; wait for the prompt before pressing \
                                     Enter"
                                }
                                Err(error) => error,
                            };
                        show_toast(host, message);
                    }
                    PopupRerunPasteTarget::Terminal(mode) => {
                        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
                            return;
                        };
                        let message = match emit_popup_rerun_paste(target, expected, &text, mode) {
                            Ok(()) => "Pasted command; review before Enter",
                            Err(error) => error,
                        };
                        show_toast(host, message);
                    }
                }
            } else {
                show_toast(
                    host,
                    "Rerun needs bracketed paste or the editor for commands with control \
                     characters. Use Copy Command instead.",
                );
            }
        }
        GutterMenuAction::Copy(copy) => {
            let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
                return;
            };
            let copy_text = match copy {
                GutterCopyAction::Command => text.command.clone().map(popup_copy_command_text),
                GutterCopyAction::CommandAndOutput => text.command_and_output.clone(),
                GutterCopyAction::Output => text.output.clone(),
            };
            let clear = selection_clear.map(|live| {
                (
                    crate::window_host::selection::CopySelection::Terminal {
                        selection: live.selection,
                        revision: live.revision,
                    },
                    live.text,
                )
            });
            let accepted = copy_text.is_some_and(|text| {
                crate::window_host::selection::start_clipboard_copy(
                    &target.clipboard,
                    &host.render.event_proxy,
                    tab_id,
                    ClipboardKind::Clipboard,
                    text,
                    clear,
                )
            });
            if !accepted {
                show_toast(host, "Could not copy the command block");
            }
        }
    }
    host.notify_interaction_changed();
}

#[derive(Clone, Copy)]
pub(super) enum PopupHit {
    Tab(TabMenuAction, TabId, usize),
    Gutter(GutterMenuAction, usize),
}

pub(super) fn popup_hit_at(
    state: &SharedPresentation,
    layout_metrics: LayoutMetrics,
    window_size: (u32, u32),
    (x, y): (f64, f64),
) -> Option<PopupHit> {
    if let Some(menu) = &state.tab_context_menu {
        let layout = TabMenuLayout::new(
            menu.x,
            (
                layout_metrics.cell_width as f32,
                layout_metrics.cell_height as f32,
            ),
            layout_metrics.tab_bar_height() as f32,
            (window_size.0 as f32, window_size.1 as f32),
        );
        let (action, idx) = layout.item_at((x as f32, y as f32))?;
        return Some(PopupHit::Tab(action, menu.tab_id, idx));
    }
    if layout_metrics.gutter_width == 0 {
        return None;
    }
    let (window_w, window_h) = window_size;
    let layout = GutterPopupLayout::new(
        state.gutter_popup.as_ref()?,
        (
            layout_metrics.cell_width as f32,
            layout_metrics.cell_height as f32,
        ),
        layout_metrics.tab_bar_height() as f32,
        layout_metrics.gutter_width as f32,
        (window_w as f32, window_h as f32),
    );
    let (action, idx) = layout.item_at((x as f32, y as f32))?;
    Some(PopupHit::Gutter(action, idx))
}
