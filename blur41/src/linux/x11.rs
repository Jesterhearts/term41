use std::rc::Rc;

use linux_handles41::x11 as x11_handles;
use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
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
        // SAFETY: `X11Shared` stores `_display` after `connection`, keeping the
        // foreign display alive until after `connection` drops.
        #[allow(unsafe_code)]
        let connection = unsafe { x11_handles::connection_from_display(raw_display) }?;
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
        let window_id = x11_handles::window_id(window.window_handle().ok()?.as_raw())?;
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
