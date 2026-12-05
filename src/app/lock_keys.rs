use terminal41::KittyKeys;
use winit::window::Window;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
pub(super) use wayland::WaylandLockKeys;

#[cfg(windows)]
pub(super) fn native(_: &Window) -> KittyKeys {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CAPITAL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_NUMLOCK;

    // The low bit is the toggle state associated with this message queue.
    // SAFETY: These are valid virtual-key codes and the API takes no pointers.
    unsafe {
        from_states(
            GetKeyState(i32::from(VK_CAPITAL)) & 1 != 0,
            GetKeyState(i32::from(VK_NUMLOCK)) & 1 != 0,
        )
    }
}

#[cfg(target_os = "macos")]
pub(super) fn native(_: &Window) -> KittyKeys {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }
    const COMBINED_SESSION_STATE: i32 = 0;
    const ALPHA_SHIFT: u64 = 1 << 16;
    // SAFETY: The combined session is a valid Core Graphics event source.
    let flags = unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) };
    // macOS exposes an event's keypad origin, but has no Num Lock state.
    from_states(flags & ALPHA_SHIFT != 0, false)
}

#[cfg(target_os = "linux")]
pub(super) fn native(window: &Window) -> KittyKeys {
    use std::cell::OnceCell;

    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;
    use x11rb::protocol::xkb;
    use x11rb::protocol::xproto;
    use xkb::ConnectionExt as _;
    use xproto::ConnectionExt as _;

    type XkbIndicators = (x11rb::rust_connection::RustConnection, u32, u32);
    thread_local! {
        static INDICATORS: OnceCell<Option<XkbIndicators>> = const { OnceCell::new() };
    }
    if !window.window_handle().is_ok_and(|handle| {
        matches!(
            handle.as_raw(),
            RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
        )
    }) {
        return KittyKeys::empty();
    }
    INDICATORS.with(|connection| {
        let Some((connection, caps, num)) = connection.get_or_init(|| {
            let (connection, _) = x11rb::connect(None).ok()?;
            if !connection
                .xkb_use_extension(1, 0)
                .ok()?
                .reply()
                .ok()?
                .supported
            {
                return None;
            }
            let caps = connection
                .intern_atom(false, b"Caps Lock")
                .ok()?
                .reply()
                .ok()?
                .atom;
            let num = connection
                .intern_atom(false, b"Num Lock")
                .ok()?
                .reply()
                .ok()?
                .atom;
            Some((connection, caps, num))
        }) else {
            return KittyKeys::empty();
        };
        let request = |indicator| {
            connection.xkb_get_named_indicator(
                xkb::ID::USE_CORE_KBD.into(),
                xkb::LedClass::KBD_FEEDBACK_CLASS,
                xkb::ID::DFLT_XI_ID,
                indicator,
            )
        };
        let caps = request(*caps);
        let num = request(*num);
        from_states(
            caps.ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|r| r.found && r.on),
            num.ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|r| r.found && r.on),
        )
    })
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub(super) fn native(_: &Window) -> KittyKeys {
    KittyKeys::empty()
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn from_states(
    caps: bool,
    num: bool,
) -> KittyKeys {
    let mut locks = KittyKeys::empty();
    locks.set(KittyKeys::CAPS_LOCK, caps);
    locks.set(KittyKeys::NUM_LOCK, num);
    locks
}
