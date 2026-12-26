mod wayland;
mod x11;

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawDisplayHandle;

use crate::BlurMode;
use crate::BlurUpdate;
use crate::LogicalSize;

pub(crate) struct Host(HostKind);

enum HostKind {
    Wayland(wayland::WaylandHost),
    X11(x11::X11Host),
    Inactive,
}

impl Host {
    pub(crate) fn new(display: Box<dyn HasDisplayHandle>) -> Self {
        let Ok(handle) = display.display_handle() else {
            return Self(HostKind::Inactive);
        };
        let kind = match handle.as_raw() {
            RawDisplayHandle::Wayland(_) => wayland::WaylandHost::new(display)
                .map(HostKind::Wayland)
                .unwrap_or(HostKind::Inactive),
            RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_) => x11::X11Host::new(display)
                .map(HostKind::X11)
                .unwrap_or(HostKind::Inactive),
            _ => HostKind::Inactive,
        };
        Self(kind)
    }

    pub(crate) fn inactive() -> Self {
        Self(HostKind::Inactive)
    }

    pub(crate) fn dispatch_pending(&self) {
        if let HostKind::Wayland(host) = &self.0 {
            host.dispatch_pending();
        }
    }

    pub(crate) fn attach(
        &self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> (WindowHandle, BlurUpdate) {
        let (kind, update) = match &self.0 {
            HostKind::Wayland(host) => match host.attach(window, mode, logical_size) {
                Some((handle, update)) => (WindowKind::Wayland(handle), update),
                None => (WindowKind::Inactive, BlurUpdate::Unchanged),
            },
            HostKind::X11(host) => match host.attach(window, mode) {
                Some((handle, update)) => (WindowKind::X11(handle), update),
                None => (WindowKind::Inactive, BlurUpdate::Unchanged),
            },
            HostKind::Inactive => (WindowKind::Inactive, BlurUpdate::Unchanged),
        };
        (WindowHandle(kind), update)
    }
}

pub(crate) struct WindowHandle(WindowKind);

enum WindowKind {
    Wayland(wayland::WaylandWindowBlur),
    X11(x11::X11WindowBlur),
    Inactive,
}

impl WindowHandle {
    pub(crate) fn needs_retry(
        &self,
        _mode: BlurMode,
    ) -> bool {
        false
    }

    pub(crate) fn set_mode(
        &mut self,
        _window: &dyn HasWindowHandle,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> BlurUpdate {
        match &mut self.0 {
            WindowKind::Wayland(handle) => handle.set_mode(mode, logical_size),
            WindowKind::X11(handle) => handle.set_mode(mode),
            WindowKind::Inactive => BlurUpdate::Unchanged,
        }
    }

    pub(crate) fn set_logical_size(
        &mut self,
        _window: &dyn HasWindowHandle,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> BlurUpdate {
        match &mut self.0 {
            WindowKind::Wayland(handle) => handle.set_logical_size(mode, logical_size),
            WindowKind::X11(_) | WindowKind::Inactive => BlurUpdate::Unchanged,
        }
    }
}
