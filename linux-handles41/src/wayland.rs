//! Non-owning Wayland connection and surface helpers for Linux handles.

use raw_window_handle::RawDisplayHandle;
use raw_window_handle::RawWindowHandle;
use wayland_client::Connection;
use wayland_client::Proxy;
use wayland_client::backend::Backend;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_surface;

/// Return a process-local identity key for a Wayland `wl_display` handle.
pub fn display_key(handle: RawDisplayHandle) -> Option<usize> {
    let RawDisplayHandle::Wayland(wayland) = handle else {
        return None;
    };
    Some(wayland.display.as_ptr() as usize)
}

/// Return a process-local identity key for a Wayland `wl_surface` handle.
pub fn surface_key(handle: RawWindowHandle) -> Option<usize> {
    let RawWindowHandle::Wayland(wayland) = handle else {
        return None;
    };
    Some(wayland.surface.as_ptr() as usize)
}

/// Wrap a foreign Wayland `wl_display` handle in a
/// `wayland_client::Connection`.
///
/// # Safety
///
/// `handle` must contain a valid `wl_display *` whose owner remains alive until
/// after the returned `Connection`, all clones of that `Connection` or its
/// underlying `Backend` (including those retained by event queues), and all
/// proxies derived from them have dropped.
#[allow(unsafe_code)]
pub unsafe fn connection_from_display(handle: RawDisplayHandle) -> Option<Connection> {
    let RawDisplayHandle::Wayland(wayland) = handle else {
        return None;
    };
    // SAFETY: Caller upholds the lifetime and validity of `wayland.display`.
    let backend = unsafe { Backend::from_foreign_display(wayland.display.as_ptr().cast()) };
    Some(Connection::from_backend(backend))
}

/// Wrap a foreign Wayland `wl_surface` handle on `connection`.
///
/// # Safety
///
/// `handle` must contain a valid `wl_surface *` belonging to `connection`'s
/// display, and the owning window must remain alive while the returned
/// `WlSurface` proxy is used.
#[allow(unsafe_code)]
pub unsafe fn surface_from_window(
    connection: &Connection,
    handle: RawWindowHandle,
) -> Option<wl_surface::WlSurface> {
    let RawWindowHandle::Wayland(wayland) = handle else {
        return None;
    };
    // SAFETY: Caller upholds the validity and lifetime of `wayland.surface`.
    let id = unsafe {
        ObjectId::from_ptr(
            wl_surface::WlSurface::interface(),
            wayland.surface.as_ptr().cast(),
        )
    }
    .ok()?;
    wl_surface::WlSurface::from_id(connection, id).ok()
}
