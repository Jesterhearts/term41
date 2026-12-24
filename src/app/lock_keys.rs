use terminal41::KittyKeys;
#[cfg(not(target_os = "linux"))]
use winit::window::Window;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
pub(super) use wayland::WaylandLockKeys;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
pub(super) use x11::X11LockKeys;

#[cfg(target_os = "linux")]
const MAX_PENDING: usize = 512;

#[cfg(target_os = "linux")]
struct LockKeyQueue<K: PartialEq>(std::collections::VecDeque<(K, KittyKeys)>);

#[cfg(target_os = "linux")]
impl<K: PartialEq> Default for LockKeyQueue<K> {
    fn default() -> Self {
        Self(Default::default())
    }
}

#[cfg(target_os = "linux")]
impl<K: PartialEq> LockKeyQueue<K> {
    fn record(
        &mut self,
        key: K,
        locks: KittyKeys,
    ) {
        if self.0.len() == MAX_PENDING {
            self.0.pop_front();
        }
        self.0.push_back((key, locks));
    }

    fn try_record(
        &mut self,
        key: K,
        locks: KittyKeys,
    ) -> bool {
        if self.0.len() == MAX_PENDING {
            return false;
        }
        self.0.push_back((key, locks));
        true
    }

    fn take(
        &mut self,
        key: &K,
    ) -> Option<KittyKeys> {
        let index = self.0.iter().position(|(pending, _)| pending == key)?;
        // Winit or the input method can filter earlier native keys.
        self.0.drain(..=index).next_back().map(|(_, locks)| locks)
    }

    fn oldest(&self) -> Option<KittyKeys> {
        self.0.front().map(|(_, locks)| *locks)
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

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
