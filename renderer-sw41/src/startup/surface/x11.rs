#[allow(unsafe_code)]
mod ffi {
    use std::ffi::CStr;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use raw_window_handle::RawDisplayHandle;
    use x11rb::xcb_ffi::XCBConnection;

    type XGetXcbConnectionFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

    fn xget_xcb_connection() -> Option<XGetXcbConnectionFn> {
        static FN: OnceLock<Option<XGetXcbConnectionFn>> = OnceLock::new();
        *FN.get_or_init(|| unsafe {
            let open =
                |name: &CStr| libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            let lib = open(c"libX11-xcb.so.1");
            let lib = if lib.is_null() {
                open(c"libX11-xcb.so")
            } else {
                lib
            };
            if lib.is_null() {
                return None;
            }
            let sym = libc::dlsym(lib, c"XGetXCBConnection".as_ptr());
            if sym.is_null() {
                libc::dlclose(lib);
                return None;
            }
            Some(std::mem::transmute::<*mut c_void, XGetXcbConnectionFn>(sym))
        })
    }

    pub(super) fn connection_from_display(handle: RawDisplayHandle) -> Option<XCBConnection> {
        let raw_xcb = match handle {
            RawDisplayHandle::Xcb(xcb) => xcb.connection.map(|ptr| ptr.as_ptr()),
            RawDisplayHandle::Xlib(xlib) => match xlib.display {
                Some(ptr) => {
                    let get_xcb = xget_xcb_connection()?;
                    // SAFETY: `RawDisplayHandle::Xlib` holds a valid `Display
                    // *` for the duration of the synchronous query below.
                    let xcb = unsafe { get_xcb(ptr.as_ptr()) };
                    if xcb.is_null() {
                        return None;
                    }
                    Some(xcb)
                }
                None => None,
            },
            _ => return None,
        };
        match raw_xcb {
            Some(ptr) => {
                // SAFETY: The caller keeps `window` (and its display handle)
                // alive until after this non-owning `XCBConnection` drops.
                unsafe { XCBConnection::from_raw_xcb_connection(ptr, false).ok() }
            }
            None => XCBConnection::connect(None).ok().map(|(conn, _)| conn),
        }
    }
}

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xproto::VisualClass;

/// Return whether `window` is an X11 window backed by a 32-bit ARGB TrueColor
/// or DirectColor visual on a screen with an active compositing manager.
///
/// Without an active compositor (`_NET_WM_CM_S<screen>`), the X server displays
/// a 32-bit window's RGB channels directly as opaque pixels, so premultiplied
/// alpha would darken the background instead of blending with what is behind.
pub(super) fn window_supports_alpha(window: &Window) -> bool {
    let Ok(display) = window.display_handle() else {
        return false;
    };
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let (window_id, visual_hint) = match handle.as_raw() {
        RawWindowHandle::Xlib(xlib) => {
            let Ok(id) = u32::try_from(xlib.window) else {
                return false;
            };
            let visual = u32::try_from(xlib.visual_id).ok().filter(|&v| v != 0);
            (id, visual)
        }
        RawWindowHandle::Xcb(xcb) => (xcb.window.get(), xcb.visual_id.map(|v| v.get())),
        _ => return false,
    };

    let Some(connection) = ffi::connection_from_display(display.as_raw()) else {
        return false;
    };
    let Some(geometry) = connection
        .get_geometry(window_id)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    if geometry.depth != 32 {
        return false;
    }

    let Some((screen_index, screen)) = connection
        .setup()
        .roots
        .iter()
        .enumerate()
        .find(|(_, screen)| screen.root == geometry.root)
    else {
        return false;
    };

    let visual_id = match visual_hint {
        Some(visual) => visual,
        None => match connection
            .get_window_attributes(window_id)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            Some(attrs) => attrs.visual,
            None => return false,
        },
    };

    let has_argb32_visual = screen
        .allowed_depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| depth.visuals.iter())
        .any(|visual| {
            visual.visual_id == visual_id
                && matches!(
                    visual.class,
                    VisualClass::TRUE_COLOR | VisualClass::DIRECT_COLOR
                )
                && (visual.red_mask, visual.green_mask, visual.blue_mask)
                    == (0x00ff_0000, 0x0000_ff00, 0x0000_00ff)
        });
    has_argb32_visual && screen_has_compositor(&connection, screen_index)
}

fn screen_has_compositor(
    connection: &x11rb::xcb_ffi::XCBConnection,
    screen_index: usize,
) -> bool {
    let atom_name = format!("_NET_WM_CM_S{screen_index}");
    let Some(atom) = connection
        .intern_atom(true, atom_name.as_bytes())
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
        .filter(|&atom| atom != x11rb::NONE)
    else {
        return false;
    };
    connection
        .get_selection_owner(atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| reply.owner != x11rb::NONE)
}
