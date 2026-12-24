use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::ptr::NonNull;

use terminal41::KittyKeys;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::Proxy;
use wayland_client::QueueHandle;
use wayland_client::WEnum;
use wayland_client::protocol::wl_keyboard;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat;
use wayland_client::protocol::wl_surface;
use winit::event::ElementState;
use winit::event::WindowEvent;
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::Window;
use xkbcommon_dl as xkb;

use super::LockKeyQueue;

pub(crate) struct WaylandLockKeys {
    queue: EventQueue<Seats>,
    seats: Seats,
}

#[derive(Default)]
struct Seats {
    seats: HashMap<u32, Seat>,
    key_inputs: HashMap<usize, PendingKeyInputs>,
}

#[derive(Default)]
struct PendingKeyInputs {
    snapshots: LockKeyQueue<(PhysicalKey, ElementState)>,
    overflowed: bool,
}

impl PendingKeyInputs {
    fn record(
        &mut self,
        key: (PhysicalKey, ElementState),
        locks: KittyKeys,
    ) {
        // Once a snapshot is dropped, recording later keys could let them
        // match Winit events from the gap. Resume recording next batch.
        self.overflowed = self.overflowed || !self.snapshots.try_record(key, locks);
    }

    fn locks_for(
        &mut self,
        key: Option<(PhysicalKey, ElementState)>,
    ) -> Option<KittyKeys> {
        if let Some(key) = key {
            if let Some(locks) = self.snapshots.take(&key) {
                return Some(locks);
            }
            if self.overflowed {
                // Winit may have filtered the remaining saved keys.
                self.snapshots.clear();
                return Some(KittyKeys::empty());
            }
        }
        self.snapshots
            .oldest()
            // The seat may already have dispatched modifiers from later keys.
            .or_else(|| self.overflowed.then(KittyKeys::empty))
    }
}

struct Seat {
    seat: wl_seat::WlSeat,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    surface: Option<wl_surface::WlSurface>,
    keymap: Option<KeymapState>,
    locks: KittyKeys,
    serial: u32,
}

impl WaylandLockKeys {
    pub(in crate::app) fn new(connection: &Connection) -> Self {
        Self {
            queue: connection.new_event_queue(),
            seats: Seats::default(),
        }
    }

    pub(in crate::app) fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
    ) {
        self.seats
            .add(registry, &self.queue.handle(), name, version);
    }

    pub(in crate::app) fn remove_seat(
        &mut self,
        name: u32,
    ) {
        if let Some(seat) = self.seats.seats.remove(&name) {
            if let Some(keyboard) = seat.keyboard {
                keyboard.release();
            }
            if seat.seat.version() >= 5 {
                seat.seat.release();
            }
        }
    }

    fn dispatch(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.seats);
        let _ = self.queue.flush();
    }

    pub(crate) fn finish_batch(&mut self) {
        self.dispatch();
        // Winit has delivered its buffered window events. Discard unpaired
        // native keys and resume recording for any overflowed surface.
        self.seats.key_inputs.clear();
    }

    pub(crate) fn read(
        &mut self,
        window: &Window,
        event: &WindowEvent,
    ) -> KittyKeys {
        self.dispatch();
        let Some(surface) = crate::app::linux_window::wayland_surface_id(window) else {
            return KittyKeys::empty();
        };
        // Winit and the auxiliary keyboard have separate queues on the same
        // connection. Snapshot each key before later modifiers or focus changes
        // can be dispatched from the auxiliary queue.
        let key_event = match event {
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if !event.repeat => Some((event.physical_key, event.state)),
            _ => None,
        };
        if let Some(inputs) = self.seats.key_inputs.get_mut(&surface)
            && let Some(locks) = inputs.locks_for(key_event)
        {
            return locks;
        }
        self.seats
            .seats
            .values()
            .filter(|seat| {
                seat.surface
                    .as_ref()
                    .is_some_and(|focused| focused.id().as_ptr() as usize == surface)
            })
            .reduce(|a, b| {
                if (b.serial.wrapping_sub(a.serial) as i32) > 0 {
                    b
                } else {
                    a
                }
            })
            .map_or_else(KittyKeys::empty, |seat| seat.locks)
    }
}

impl Seats {
    fn add(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        name: u32,
        version: u32,
    ) {
        if version < 3 || self.seats.contains_key(&name) {
            return;
        }
        self.seats.insert(
            name,
            Seat {
                seat: registry.bind(name, version.min(5), qh, name),
                keyboard: None,
                surface: None,
                keymap: None,
                locks: KittyKeys::empty(),
                serial: 0,
            },
        );
    }
}

impl Dispatch<wl_seat::WlSeat, u32> for Seats {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(current) = state.seats.get_mut(name) else {
            return;
        };
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        match (
            capabilities.contains(wl_seat::Capability::Keyboard),
            &current.keyboard,
        ) {
            (true, None) => current.keyboard = Some(seat.get_keyboard(qh, *name)),
            (false, Some(keyboard)) => {
                keyboard.release();
                current.keyboard = None;
                current.surface = None;
                current.keymap = None;
                current.locks = KittyKeys::empty();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, u32> for Seats {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state
            .seats
            .get_mut(name)
            .filter(|seat| seat.keyboard.as_ref() == Some(keyboard))
        else {
            return;
        };
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                seat.keymap = KeymapState::new(fd, size);
                seat.locks = KittyKeys::empty();
            }
            wl_keyboard::Event::Enter {
                surface, serial, ..
            } => {
                seat.surface = Some(surface);
                seat.serial = serial;
            }
            wl_keyboard::Event::Leave { .. } => {
                seat.surface = None;
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                seat.serial = serial;
                let key_state = match key_state {
                    wl_keyboard::KeyState::Pressed => ElementState::Pressed,
                    wl_keyboard::KeyState::Released => ElementState::Released,
                    _ => return,
                };
                if let Some(surface) = &seat.surface {
                    state
                        .key_inputs
                        .entry(surface.id().as_ptr() as usize)
                        .or_default()
                        .record((PhysicalKey::from_scancode(key), key_state), seat.locks);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(keymap) = &seat.keymap {
                    seat.locks = keymap.lock_keys(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }
}

struct KeymapState {
    lib: &'static xkb::XkbCommon,
    state: NonNull<xkb::xkb_state>,
}

fn read_keymap(
    fd: OwnedFd,
    size: u32,
) -> Option<Vec<u8>> {
    if size > 4 * 1024 * 1024 {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    std::fs::File::from(fd).read_exact_at(&mut bytes, 0).ok()?;
    Some(bytes)
}

impl KeymapState {
    fn new(
        fd: OwnedFd,
        size: u32,
    ) -> Option<Self> {
        let lib = xkb::xkbcommon_option()?;
        let bytes = read_keymap(fd, size)?;
        let text = std::ffi::CStr::from_bytes_with_nul(&bytes).ok()?;
        // SAFETY: The keymap text is nul terminated. Each XKB object takes
        // its own reference to the parent object.
        unsafe {
            let context = NonNull::new((lib.xkb_context_new)(
                xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS,
            ))?;
            let keymap = (lib.xkb_keymap_new_from_string)(
                context.as_ptr(),
                text.as_ptr(),
                xkb::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (lib.xkb_context_unref)(context.as_ptr());
            let keymap = NonNull::new(keymap)?;
            let state = (lib.xkb_state_new)(keymap.as_ptr());
            (lib.xkb_keymap_unref)(keymap.as_ptr());
            Some(Self {
                lib,
                state: NonNull::new(state)?,
            })
        }
    }

    fn lock_keys(
        &self,
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    ) -> KittyKeys {
        // SAFETY: This state is owned by the event-loop thread and the names
        // are nul terminated. The compositor supplies masks for this keymap.
        unsafe {
            let state = self.state.as_ptr();
            (self.lib.xkb_state_update_mask)(state, depressed, latched, locked, 0, 0, group);
            let is_locked = |name: &std::ffi::CStr| {
                (self.lib.xkb_state_mod_name_is_active)(
                    state,
                    name.as_ptr(),
                    xkb::xkb_state_component::XKB_STATE_MODS_LOCKED,
                ) == 1
            };
            super::from_states(is_locked(c"Lock"), is_locked(c"NumLock"))
        }
    }
}

impl Drop for KeymapState {
    fn drop(&mut self) {
        // SAFETY: This releases the reference created by xkb_state_new.
        unsafe { (self.lib.xkb_state_unref)(self.state.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use std::io::Seek;
    use std::io::Write;

    use winit::keyboard::KeyCode;

    use super::*;
    use crate::app::lock_keys::MAX_PENDING;

    #[test]
    fn keys_queued_on_both_sides_of_a_lock_toggle_keep_their_own_state() {
        let letter = PhysicalKey::Code(KeyCode::KeyA);
        let toggle = PhysicalKey::Code(KeyCode::CapsLock);
        let off = KittyKeys::empty();
        let on = KittyKeys::CAPS_LOCK;
        let mut inputs = PendingKeyInputs::default();
        inputs.record((letter, ElementState::Pressed), off);
        inputs.record((toggle, ElementState::Pressed), off);
        inputs.record((letter, ElementState::Released), on);

        // A repeat does not consume an entry from the native key stream.
        assert_eq!(inputs.locks_for(None), Some(off));
        for (key, state, locks) in [
            (letter, ElementState::Pressed, off),
            (toggle, ElementState::Pressed, off),
            (letter, ElementState::Released, on),
        ] {
            assert_eq!(inputs.locks_for(Some((key, state))), Some(locks));
        }
        assert_eq!(inputs.locks_for(None), None);
    }

    #[test]
    fn filtered_key_does_not_hold_up_lock_snapshots() {
        let filtered = PhysicalKey::Code(KeyCode::KeyA);
        let toggle = PhysicalKey::Code(KeyCode::CapsLock);
        let delivered = PhysicalKey::Code(KeyCode::KeyB);
        let pressed = ElementState::Pressed;
        let off = KittyKeys::empty();
        let on = KittyKeys::CAPS_LOCK;
        let mut inputs = PendingKeyInputs::default();
        inputs.record((filtered, pressed), off);
        inputs.record((toggle, pressed), off);
        inputs.record((delivered, pressed), on);

        assert_eq!(inputs.locks_for(Some((toggle, pressed))), Some(off));
        assert_eq!(inputs.locks_for(Some((delivered, pressed))), Some(on));
        assert_eq!(inputs.locks_for(None), None);
    }

    #[test]
    fn overflowing_a_wayland_batch_preserves_earlier_lock_states() {
        let letter = PhysicalKey::Code(KeyCode::KeyA);
        let caps_lock = PhysicalKey::Code(KeyCode::CapsLock);
        let press = (letter, ElementState::Pressed);
        let release = (letter, ElementState::Released);
        let off = KittyKeys::empty();
        let on = KittyKeys::CAPS_LOCK;
        let mut events = [(press, on); 516];
        events[0] = (press, off);
        events[1] = (release, off);
        events[2] = ((caps_lock, ElementState::Pressed), off);
        events[3] = ((caps_lock, ElementState::Released), on);
        let (pairs, _) = events[4..].as_chunks_mut::<2>();
        for pair in pairs {
            pair[1] = (release, on);
        }

        let mut inputs = PendingKeyInputs::default();
        for &(key, locks) in &events[..515] {
            inputs.record(key, locks);
        }
        for &(key, locks) in &events[..512] {
            assert_eq!(inputs.locks_for(Some(key)), Some(locks));
        }
        // Another native event arrives after space has opened in the queue.
        let (key, locks) = events[515];
        inputs.record(key, locks);
        for &(key, _) in &events[512..] {
            assert_eq!(inputs.locks_for(Some(key)), Some(off));
        }
    }

    #[test]
    fn overflow_discards_filtered_tail_snapshots_on_the_first_unmatched_key() {
        let letter = PhysicalKey::Code(KeyCode::KeyA);
        let filtered = PhysicalKey::Code(KeyCode::KeyB);
        let caps_lock = PhysicalKey::Code(KeyCode::CapsLock);
        let press = (letter, ElementState::Pressed);
        let release = (letter, ElementState::Released);
        let filtered_press = (filtered, ElementState::Pressed);
        let after_toggle = (PhysicalKey::Code(KeyCode::KeyC), ElementState::Pressed);
        let on = KittyKeys::CAPS_LOCK;
        let off = KittyKeys::empty();

        let mut inputs = PendingKeyInputs::default();
        for _ in 0..(MAX_PENDING - 2) / 2 {
            inputs.record(press, on);
            inputs.record(release, on);
        }
        inputs.record(filtered_press, on);
        inputs.record((filtered, ElementState::Released), on);
        inputs.record((caps_lock, ElementState::Pressed), on);
        inputs.record((caps_lock, ElementState::Released), off);
        inputs.record(after_toggle, off);

        for _ in 0..(MAX_PENDING - 2) / 2 {
            assert_eq!(inputs.locks_for(Some(press)), Some(on));
            assert_eq!(inputs.locks_for(Some(release)), Some(on));
        }
        // Winit skips the saved tail and the Caps Lock events.
        assert_eq!(inputs.locks_for(Some(after_toggle)), Some(off));

        // A later press of the filtered key must not match its old snapshot.
        inputs.record(filtered_press, off);
        assert_eq!(inputs.locks_for(Some(filtered_press)), Some(off));
    }

    #[test]
    fn reads_duplicated_keymaps_without_moving_the_shared_offset() {
        let mut file = tempfile::tempfile().unwrap();
        let keymap = b"xkb_keymap {}\0";
        file.write_all(keymap).unwrap();
        for _ in 0..2 {
            assert_eq!(
                super::read_keymap(file.try_clone().unwrap().into(), keymap.len() as u32).unwrap(),
                keymap
            );
            assert_eq!(file.stream_position().unwrap(), keymap.len() as u64);
        }
    }
}
