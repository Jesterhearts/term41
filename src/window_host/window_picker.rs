use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::TabDestination;
use super::TabId;
use super::WindowHost;
use super::command_palette::PaletteClick;
use super::command_palette::PaletteOverlay;
use super::command_palette::palette_can_accept;
use super::command_palette::palette_click;
use super::command_palette::wrap_index;
use super::state::PaletteModal;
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
    host.modals.palette = Some(PaletteModal::WindowPicker(WindowPicker {
        id,
        windows,
        selected: 0,
    }));
    publish_window_picker(host);
}

pub(super) fn publish_window_picker(host: &mut WindowHost) {
    host.sync_palette_view();
}

pub(crate) fn handle_window_picker_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(picker) = host.modals.window_picker() else {
        return false;
    };
    match key {
        Key::Named(NamedKey::Escape) => finish_window_picker(host, None),
        Key::Named(NamedKey::Enter) => {
            let selected = picker.selected;
            if palette_can_accept(host, PaletteOverlay::WindowPicker) {
                finish_window_picker(host, Some(selected));
            }
        }
        Key::Named(NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Tab)
            if let Some(picker) = host.modals.window_picker_mut()
                && picker.windows.len() > 1 =>
        {
            let delta = if *key == Key::Named(NamedKey::ArrowUp) {
                -1
            } else {
                1
            };
            picker.selected = wrap_index(picker.selected, picker.windows.len(), delta);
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
    let Some(picker) = host.modals.window_picker() else {
        return false;
    };
    let destinations = picker.windows.len();
    if button == MouseButton::Left {
        match palette_click(host, PaletteOverlay::WindowPicker, pressed) {
            Some(PaletteClick::OutsidePress) => finish_window_picker(host, None),
            Some(PaletteClick::Row(row)) if row < destinations => {
                finish_window_picker(host, Some(row));
            }
            _ => {}
        }
    }
    true
}

fn finish_window_picker(
    host: &mut WindowHost,
    selected: Option<usize>,
) {
    let Some(picker) = host.modals.take_window_picker() else {
        return;
    };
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
    host.dismiss_palette();
}

#[cfg(test)]
#[test]
fn enter_only_moves_the_tab_when_a_destination_is_visible() {
    let (mut host, events) = super::test_support::headless_host();
    host.render.input_state.lock().cell_width = 8;
    host.render.input_state.lock().cell_height = 16;
    host.render.input_state.lock().tab_count = 1;
    let window = host.render.event_proxy.address();
    open_window_picker(&mut host, TabId(1), vec![(window, "Other window".into())]);
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (360, tab_bar + 16);
    assert!(handle_window_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(
        host.render
            .input_state
            .lock()
            .modals
            .window_picker()
            .is_some()
    );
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

#[cfg(test)]
#[test]
fn outside_click_dismisses_the_picker_even_without_destinations() {
    use super::mouse::handle_cursor_moved;
    use super::mouse::handle_mouse_input;

    let (mut host, events) = super::test_support::headless_host();
    let tab = TabId(1);
    host.input.active_tab = Some(super::ViewId(1));
    host.metrics.window_size = (360, 240);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
    }
    let window = host.render.event_proxy.address();
    let row = f64::from(renderer41::layout::tab_bar_height(16)) + 5.0 * 16.0 + 1.0;
    for windows in [vec![(window, "Other window".into())], Vec::new()] {
        open_window_picker(&mut host, tab, windows);
        handle_cursor_moved(&mut host, 180.0, row - 16.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(host.modals.window_picker().is_some());
        assert!(events.try_recv().is_err());

        handle_cursor_moved(&mut host, 5.0, row, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.modals.window_picker().is_none());
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .window_picker()
                .is_none()
        );
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(events.try_recv().is_err());
    }
}

#[cfg(test)]
#[test]
fn picker_moves_only_when_a_press_and_release_hit_the_same_row() {
    use winit::event::WindowEvent;

    use super::mouse::handle_cursor_moved;
    use super::mouse::handle_mouse_input;

    let (mut host, events) = super::test_support::headless_host();
    let tab = TabId(1);
    host.input.active_tab = Some(super::ViewId(1));
    host.metrics.window_size = (360, 240);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
    }
    let window = host.render.event_proxy.address();
    let other_window = WindowAddress {
        generation: window.generation.wrapping_add(1),
        ..window
    };
    open_window_picker(
        &mut host,
        tab,
        vec![(window, "First".into()), (other_window, "Second".into())],
    );
    let bar = f64::from(renderer41::layout::tab_bar_height(16));
    let first = bar + 5.0 * 16.0 + 1.0;
    let second = first + 16.0;

    handle_cursor_moved(&mut host, 180.0, first, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    assert!(events.try_recv().is_err());
    handle_cursor_moved(&mut host, 180.0, second, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(events.try_recv().is_err());

    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_cursor_moved(&mut host, 5.0, second, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.modals.window_picker().is_some());
    assert!(events.try_recv().is_err());

    handle_cursor_moved(&mut host, 180.0, second, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    host.handle_window_event(
        WindowEvent::CursorLeft {
            device_id: winit::event::DeviceId::dummy(),
        },
        false,
    );
    handle_cursor_moved(&mut host, 180.0, second, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(events.try_recv().is_err());

    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    assert!(events.try_recv().is_err());
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(
        matches!(events.try_recv(), Ok(crate::app_events::AppEvent::WindowLifecycle(
        _, WindowLifecycleEvent::MoveTab(id, TabDestination::Existing { window: destination, .. })
    )) if id == tab && destination == other_window)
    );
}
