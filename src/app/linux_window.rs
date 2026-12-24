use std::time::Instant;

use winit::raw_window_handle::HasWindowHandle;
use winit::raw_window_handle::RawWindowHandle;
use winit::window::Window;

use super::lock_keys::X11LockKeys;
use super::tab_drop::X11DropConnection;
use crate::app_events::WindowEventSender;

#[derive(Default)]
pub(super) struct X11State {
    output_deadline: Option<Instant>,
    pub(super) lock_keys: X11LockKeys,
    pub(super) drop_connection: Option<X11DropConnection>,
    pub(super) drop_retry_at: Option<Instant>,
}

impl X11State {
    pub(super) fn next_output_check(
        &mut self,
        sender: &WindowEventSender,
        now: Instant,
    ) -> Option<Instant> {
        match sender {
            WindowEventSender::Native {
                output: Some(output),
                ..
            } => output.next_check(&mut self.output_deadline, now),
            _ => None,
        }
    }
}

pub(super) fn x11_window_id(window: &Window) -> Option<u32> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
        RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
        _ => None,
    }
}

pub(super) fn wayland_surface_id(window: &Window) -> Option<usize> {
    let RawWindowHandle::Wayland(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    Some(handle.surface.as_ptr() as usize)
}
