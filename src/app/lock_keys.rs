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
    use std::cell::RefCell;

    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xkb;
    use x11rb::protocol::xproto;
    use xkb::ConnectionExt as _;
    use xproto::ConnectionExt as _;

    struct XkbIndicators {
        connection: x11rb::rust_connection::RustConnection,
        caps_mask: u32,
        num_mask: u32,
        state: u32,
        initial_sequence: u16,
    }

    impl XkbIndicators {
        fn connect() -> Option<Self> {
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
            let device = xkb::ID::USE_CORE_KBD.into();
            connection
                .xkb_select_events(
                    device,
                    xkb::EventType::default(),
                    xkb::EventType::INDICATOR_STATE_NOTIFY,
                    xkb::MapPart::default(),
                    xkb::MapPart::default(),
                    &xkb::SelectEventsAux::default(),
                )
                .ok()?;
            let caps = connection.intern_atom(false, b"Caps Lock").ok()?;
            let num = connection.intern_atom(false, b"Num Lock").ok()?;
            let request = |atom| {
                connection.xkb_get_named_indicator(
                    device,
                    xkb::LedClass::KBD_FEEDBACK_CLASS,
                    xkb::ID::DFLT_XI_ID,
                    atom,
                )
            };
            let caps = request(caps.reply().ok()?.atom).ok()?;
            let num = request(num.reply().ok()?.atom).ok()?;
            let indicator_mask = |indicator: xkb::GetNamedIndicatorReply| {
                u32::from(indicator.found)
                    .checked_shl(indicator.ndx.into())
                    .unwrap_or(0)
            };
            let initial = connection.xkb_get_indicator_state(device).ok()?;
            let caps_mask = indicator_mask(caps.reply().ok()?);
            let num_mask = indicator_mask(num.reply().ok()?);
            let initial = initial.reply().ok()?;
            Some(Self {
                connection,
                caps_mask,
                num_mask,
                state: initial.state,
                initial_sequence: initial.sequence,
            })
        }

        fn keys(&mut self) -> KittyKeys {
            while let Ok(Some(event)) = self.connection.poll_for_event() {
                // Ignore notifications queued before the initial state reply.
                if let Event::XkbIndicatorStateNotify(event) = event
                    && (event.sequence.wrapping_sub(self.initial_sequence) as i16) >= 0
                {
                    self.state = event.state;
                }
            }
            from_states(
                self.state & self.caps_mask != 0,
                self.state & self.num_mask != 0,
            )
        }
    }

    thread_local! {
        static INDICATORS: OnceCell<Option<RefCell<XkbIndicators>>> = const { OnceCell::new() };
    }
    if !window.window_handle().is_ok_and(|handle| {
        matches!(
            handle.as_raw(),
            RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
        )
    }) {
        return KittyKeys::empty();
    }
    INDICATORS.with(|slot| {
        slot.get_or_init(|| XkbIndicators::connect().map(RefCell::new))
            .as_ref()
            .map_or_else(KittyKeys::empty, |indicators| {
                indicators.borrow_mut().keys()
            })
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
