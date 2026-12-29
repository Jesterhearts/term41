//! Non-owning XCB connection and window-id helpers for Linux X11 handles.

use std::ffi::CStr;
use std::ffi::c_void;
use std::sync::OnceLock;

use raw_window_handle::RawDisplayHandle;
use raw_window_handle::RawWindowHandle;
use x11rb::xcb_ffi::XCBConnection;

type XGetXcbConnectionFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

#[allow(unsafe_code)]
fn xget_xcb_connection() -> Option<XGetXcbConnectionFn> {
    static FN: OnceLock<Option<XGetXcbConnectionFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let open = |name: &CStr| libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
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

/// Borrow a non-owning `XCBConnection` from an X11 `RawDisplayHandle`, or open
/// the default display when the handle carries no connection pointer.
///
/// # Safety
///
/// When `handle` contains a foreign Xlib `Display *` or XCB `xcb_connection_t
/// *`, that pointer must be valid and its owner must remain alive until after
/// the returned `XCBConnection` drops.
#[allow(unsafe_code)]
pub unsafe fn connection_from_display(handle: RawDisplayHandle) -> Option<XCBConnection> {
    let raw_xcb = match handle {
        RawDisplayHandle::Xcb(xcb) => xcb.connection.map(|ptr| ptr.as_ptr()),
        RawDisplayHandle::Xlib(xlib) => match xlib.display {
            Some(ptr) => {
                let get_xcb = xget_xcb_connection()?;
                // SAFETY: The caller guarantees `ptr` is a valid Xlib
                // `Display *` for the lifetime of the returned connection.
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
            // SAFETY: The caller guarantees the owning display stays alive
            // until after this non-owning `XCBConnection` drops.
            unsafe { XCBConnection::from_raw_xcb_connection(ptr, false).ok() }
        }
        None => XCBConnection::connect(None).ok().map(|(conn, _)| conn),
    }
}

/// Extract the X11 window ID from an Xlib or XCB `RawWindowHandle`.
pub fn window_id(handle: RawWindowHandle) -> Option<u32> {
    match handle {
        RawWindowHandle::Xlib(xlib) => u32::try_from(xlib.window).ok(),
        RawWindowHandle::Xcb(xcb) => Some(xcb.window.get()),
        _ => None,
    }
}

/// Extract the X11 window ID and optional visual ID from an Xlib or XCB
/// `RawWindowHandle`.
pub fn window_id_and_visual(handle: RawWindowHandle) -> Option<(u32, Option<u32>)> {
    match handle {
        RawWindowHandle::Xlib(xlib) => {
            let id = u32::try_from(xlib.window).ok()?;
            let visual = u32::try_from(xlib.visual_id).ok().filter(|&v| v != 0);
            Some((id, visual))
        }
        RawWindowHandle::Xcb(xcb) => Some((xcb.window.get(), xcb.visual_id.map(|v| v.get()))),
        _ => None,
    }
}
