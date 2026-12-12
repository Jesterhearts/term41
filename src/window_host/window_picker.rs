use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::TabDestination;
use super::TabId;
use super::WindowHost;
use super::notify_interaction_changed;
use crate::app::WindowAddress;
use crate::app::WindowLifecycleEvent;

pub(crate) struct WindowPicker {
    id: TabId,
    windows: Vec<(WindowAddress, String)>,
    selected: usize,
}

impl WindowPicker {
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
    host.modals.invalidate_history_lookup();
    super::stop_selection_drag(&mut host.mouse);
    let mut state = host.render.input_state.lock();
    state.command_palette = None;
    state.window_picker = Some(WindowPicker {
        id,
        windows,
        selected: 0,
    });
    drop(state);
    refresh(host);
}

pub(crate) fn handle_window_picker_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let mut state = host.render.input_state.lock();
    let cell = (state.cell_width as f32, state.cell_height as f32);
    let tab_bar_h = renderer41::layout::tab_bar_height(state.cell_height) as f32;
    let (width, height) = host.metrics.window_size;
    let Some(picker) = state.window_picker.as_mut() else {
        return false;
    };
    match key {
        Key::Named(NamedKey::Escape) => {
            state.window_picker = None;
        }
        Key::Named(NamedKey::Enter) => {
            if !renderer41::overlay::command_palette_can_accept(
                &picker.render_view(),
                cell,
                (width as f32, height as f32),
                tab_bar_h,
            ) {
                return true;
            }
            let picker = state.window_picker.take().unwrap();
            let selected = picker.selected;
            drop(state);
            accept(host, picker, selected);
            return true;
        }
        Key::Named(NamedKey::ArrowUp) if !picker.windows.is_empty() => {
            picker.selected = (picker.selected + picker.windows.len() - 1) % picker.windows.len();
        }
        Key::Named(NamedKey::ArrowDown | NamedKey::Tab) if !picker.windows.is_empty() => {
            picker.selected = (picker.selected + 1) % picker.windows.len();
        }
        _ => return true,
    }
    drop(state);
    refresh(host);
    true
}

pub(crate) fn handle_window_picker_mouse(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    let mut state = host.render.input_state.lock();
    if state.window_picker.is_none() {
        return false;
    }
    if pressed && button == MouseButton::Left {
        let picker = state.window_picker.take().unwrap();
        let selected = renderer41::overlay::command_palette_row_at(
            &picker.render_view(),
            (state.cell_width as f32, state.cell_height as f32),
            (
                host.metrics.window_size.0 as f32,
                host.metrics.window_size.1 as f32,
            ),
            renderer41::layout::tab_bar_height(state.cell_height) as f32,
            (host.mouse.pos.0 as f32, host.mouse.pos.1 as f32),
        );
        drop(state);
        if let Some(selected) = selected {
            accept(host, picker, selected);
        } else {
            refresh(host);
        }
    }
    true
}

fn accept(
    host: &mut WindowHost,
    picker: WindowPicker,
    selected: usize,
) {
    if let Some(&(window, _)) = picker.windows.get(selected) {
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
    refresh(host);
}

fn refresh(host: &mut WindowHost) {
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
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
        Ok(crate::app::AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::MoveTab(..)
        ))
    ));
}
