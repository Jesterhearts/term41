use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::TabDestination;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::notify_interaction_changed;
use crate::app::WindowAddress;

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
    let Some(picker) = state.window_picker.as_mut() else {
        return false;
    };
    match key {
        Key::Named(NamedKey::Escape) => {
            state.window_picker = None;
        }
        Key::Named(NamedKey::Enter) => {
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
        host.render.event_proxy.send_event(WindowMessage::MoveTab(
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
