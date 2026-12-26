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
                    // *` while the owning `HasDisplayHandle` stays alive.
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
                // SAFETY: The caller keeps `_display` alive until after this
                // non-owning `XCBConnection` drops.
                unsafe { XCBConnection::from_raw_xcb_connection(ptr, false).ok() }
            }
            None => XCBConnection::connect(None).ok().map(|(conn, _)| conn),
        }
    }
}

use std::rc::Rc;

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Atom;
use x11rb::protocol::xproto::AtomEnum;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xproto::PropMode;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

use crate::BlurMode;
use crate::BlurUpdate;

const KDE_BLUR_ATOM_NAME: &[u8] = b"_KDE_NET_WM_BLUR_BEHIND_REGION";

pub(super) struct X11Host {
    shared: Rc<X11Shared>,
}

struct X11Shared {
    connection: XCBConnection,
    blur_atom: Atom,
    // Keep the foreign X11 display alive until after `connection` drops.
    _display: Box<dyn HasDisplayHandle>,
}

impl X11Host {
    pub(super) fn new(display: Box<dyn HasDisplayHandle>) -> Option<Self> {
        let raw_display = display.display_handle().ok()?.as_raw();
        let connection = ffi::connection_from_display(raw_display)?;
        let blur_atom = connection
            .intern_atom(false, KDE_BLUR_ATOM_NAME)
            .ok()?
            .reply()
            .ok()?
            .atom;
        Some(Self {
            shared: Rc::new(X11Shared {
                connection,
                blur_atom,
                _display: display,
            }),
        })
    }

    pub(super) fn attach(
        &self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
    ) -> Option<(X11WindowBlur, BlurUpdate)> {
        let window_id = x11_window_id(window.window_handle().ok()?.as_raw())?;
        let mut handle = X11WindowBlur {
            shared: Rc::clone(&self.shared),
            window_id,
            enabled: false,
        };
        let update = if mode.is_enabled() {
            handle.set_mode(mode)
        } else {
            BlurUpdate::Unchanged
        };
        Some((handle, update))
    }
}

pub(super) struct X11WindowBlur {
    shared: Rc<X11Shared>,
    window_id: u32,
    enabled: bool,
}

impl X11WindowBlur {
    pub(super) fn set_mode(
        &mut self,
        mode: BlurMode,
    ) -> BlurUpdate {
        let enabled = mode.is_enabled();
        if self.enabled == enabled {
            return BlurUpdate::Unchanged;
        }
        self.enabled = enabled;
        if enabled {
            // An empty CARDINAL property requests full-window blur in KWin and
            // Picom without racing against window resizes.
            if let Ok(cookie) = self.shared.connection.change_property32(
                PropMode::REPLACE,
                self.window_id,
                self.shared.blur_atom,
                AtomEnum::CARDINAL,
                &[],
            ) {
                cookie.ignore_error();
            }
        } else if let Ok(cookie) = self
            .shared
            .connection
            .delete_property(self.window_id, self.shared.blur_atom)
        {
            cookie.ignore_error();
        }
        let _ = self.shared.connection.flush();
        BlurUpdate::Applied
    }
}

impl Drop for X11WindowBlur {
    fn drop(&mut self) {
        if self.enabled {
            if let Ok(cookie) = self
                .shared
                .connection
                .delete_property(self.window_id, self.shared.blur_atom)
            {
                cookie.ignore_error();
            }
            let _ = self.shared.connection.flush();
        }
    }
}

fn x11_window_id(handle: RawWindowHandle) -> Option<u32> {
    match handle {
        RawWindowHandle::Xlib(xlib) => u32::try_from(xlib.window).ok(),
        RawWindowHandle::Xcb(xcb) => Some(xcb.window.get()),
        _ => None,
    }
}
