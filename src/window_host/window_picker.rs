use std::sync::Arc;

use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::TabDestination;
use super::TabId;
use super::WindowHost;
use super::interaction::advance_pending_modals;
use super::interaction::layout_snapshot;
use super::interaction::prepare_modal_open;
use crate::app_events::WindowAddress;
use crate::app_events::WindowLifecycleEvent;

pub(crate) struct WindowPicker {
    id: TabId,
    windows: Vec<(WindowAddress, String)>,
    selected: usize,
}

impl WindowPicker {
    pub(super) fn tab_id(&self) -> TabId {
        self.id
    }

    pub(crate) fn render_view(&self) -> renderer41::CommandPaletteView {
        renderer41::CommandPaletteView {
            query: "Move Tab to Window".into(),
            labels: if self.windows.is_empty() {
                vec!["No other windows".into()]
            } else {
                self.windows
                    .iter()
                    .map(|(_, label)| label.clone())
                    .collect()
            },
            selected: self.selected,
            show_cursor: false,
        }
    }
}

pub(crate) fn open_window_picker(
    host: &mut WindowHost,
    id: TabId,
    windows: Vec<(WindowAddress, String)>,
) {
    prepare_modal_open(host);
    host.modals.command_palette = None;
    host.modals.window_picker = Some(WindowPicker {
        id,
        windows,
        selected: 0,
    });
    host.render.input_state.lock().command_palette = None;
    publish_window_picker(host);
}

pub(super) fn publish_window_picker(host: &mut WindowHost) {
    let view = host
        .modals
        .window_picker
        .as_ref()
        .map(|picker| Arc::new(picker.render_view()));
    host.render.input_state.lock().window_picker = view;
    super::cancel_overlay_mouse_press(&mut host.mouse);
    host.notify_interaction_changed();
}

pub(crate) fn handle_window_picker_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(picker) = host.modals.window_picker.as_mut() else {
        return false;
    };
    match key {
        Key::Named(NamedKey::Escape) => finish_window_picker(host, None),
        Key::Named(NamedKey::Enter) => {
            let geometry = layout_snapshot(&host.render).palette_geometry(host.metrics.window_size);
            let can_accept = host
                .render
                .input_state
                .lock()
                .window_picker
                .as_ref()
                .is_some_and(|view| {
                    renderer41::overlay::command_palette_can_accept(
                        view,
                        geometry.cell,
                        geometry.surface,
                        geometry.tab_bar_h,
                    )
                });
            if can_accept {
                let selected = picker.selected;
                finish_window_picker(host, Some(selected));
            }
        }
        Key::Named(NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Tab)
            if picker.windows.len() > 1 =>
        {
            let step = if *key == Key::Named(NamedKey::ArrowUp) {
                picker.windows.len() - 1
            } else {
                1
            };
            picker.selected = (picker.selected + step) % picker.windows.len();
            publish_window_picker(host);
        }
        _ => {}
    }
    true
}

pub(crate) fn handle_window_picker_mouse(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    if host.modals.window_picker.is_none() {
        return false;
    }
    if pressed && button == MouseButton::Left {
        let geometry = layout_snapshot(&host.render).palette_geometry(host.metrics.window_size);
        let selected = host
            .render
            .input_state
            .lock()
            .window_picker
            .as_ref()
            .and_then(|view| {
                renderer41::overlay::command_palette_row_at(
                    view,
                    geometry.cell,
                    geometry.surface,
                    geometry.tab_bar_h,
                    (host.mouse.pos.0 as f32, host.mouse.pos.1 as f32),
                )
            });
        finish_window_picker(host, selected);
    }
    true
}

fn finish_window_picker(
    host: &mut WindowHost,
    selected: Option<usize>,
) {
    let picker = host.modals.window_picker.take().unwrap();
    if let Some(&(window, _)) = selected.and_then(|selected| picker.windows.get(selected)) {
        host.render
            .event_proxy
            .send_lifecycle_event(WindowLifecycleEvent::MoveTab(
                picker.id,
                TabDestination::Existing {
                    window,
                    before: None,
                },
            ));
    }
    publish_window_picker(host);
    advance_pending_modals(host);
}

#[cfg(test)]
#[test]
fn enter_only_moves_the_tab_when_a_destination_is_visible() {
    let (mut host, events) = super::test_support::headless_host();
    host.render.input_state.lock().cell_width = 8;
    host.render.input_state.lock().cell_height = 16;
    let window = host.render.event_proxy.address();
    open_window_picker(&mut host, TabId(1), vec![(window, "Other window".into())]);
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (360, tab_bar + 16);
    assert!(handle_window_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(host.render.input_state.lock().window_picker.is_some());
    assert!(events.try_recv().is_err());
    host.metrics.window_size.1 += 16;
    assert!(handle_window_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(crate::app_events::AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::MoveTab(..)
        ))
    ));
}
