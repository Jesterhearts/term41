use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::c_void;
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
use wayland_client::backend::Backend;
use wayland_client::globals::GlobalListContents;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_keyboard;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat;
use wayland_client::protocol::wl_surface;
use winit::event::ElementState;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::OwnedDisplayHandle;
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::raw_window_handle::HasDisplayHandle;
use winit::raw_window_handle::HasWindowHandle;
use winit::raw_window_handle::RawDisplayHandle;
use winit::raw_window_handle::RawWindowHandle;
use winit::window::Window;
use xkbcommon_dl as xkb;

pub(crate) struct WaylandLockKeys {
    queue: EventQueue<Seats>,
    seats: Seats,
    _display: OwnedDisplayHandle,
}

#[derive(Default)]
struct Seats {
    seats: HashMap<u32, Seat>,
    key_inputs: HashMap<*mut c_void, VecDeque<KeyInput>>,
}

struct KeyInput {
    key: PhysicalKey,
    state: ElementState,
    locks: KittyKeys,
}

fn queued_locks(
    inputs: &mut VecDeque<KeyInput>,
    key_event: Option<(PhysicalKey, ElementState)>,
) -> Option<KittyKeys> {
    let input = inputs.front()?;
    let locks = input.locks;
    if key_event == Some((input.key, input.state)) {
        inputs.pop_front();
    }
    Some(locks)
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
    pub(crate) fn new(event_loop: &ActiveEventLoop) -> Option<Self> {
        let display = event_loop.owned_display_handle();
        let RawDisplayHandle::Wayland(handle) = display.display_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: The owned display pins winit's connection. This queue only
        // dispatches its own objects; winit reads from the shared socket.
        let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<Seats>(&connection).ok()?;
        let mut seats = Seats::default();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_seat" {
                seats.add(
                    globals.registry(),
                    &queue.handle(),
                    global.name,
                    global.version,
                );
            }
        }
        let _ = queue.flush();
        Some(Self {
            queue,
            seats,
            _display: display,
        })
    }

    fn dispatch(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.seats);
        let _ = self.queue.flush();
    }

    pub(crate) fn finish_batch(&mut self) {
        self.dispatch();
        // Winit has delivered its buffered window events. Any unpaired native
        // keys must not match a key delivered in the next batch.
        self.seats.key_inputs.clear();
    }

    pub(crate) fn read(
        &mut self,
        window: &Window,
        event: &WindowEvent,
    ) -> KittyKeys {
        self.dispatch();
        let Ok(handle) = window.window_handle() else {
            return KittyKeys::empty();
        };
        let RawWindowHandle::Wayland(handle) = handle.as_raw() else {
            return KittyKeys::empty();
        };
        let surface = handle.surface.as_ptr();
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
            && let Some(locks) = queued_locks(inputs, key_event)
        {
            return locks;
        }
        self.seats
            .seats
            .values()
            .filter(|seat| {
                seat.surface
                    .as_ref()
                    .is_some_and(|focused| focused.id().as_ptr().cast() == surface)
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
        if version < 5 {
            return;
        }
        self.seats.insert(
            name,
            Seat {
                seat: registry.bind(name, 5, qh, name),
                keyboard: None,
                surface: None,
                keymap: None,
                locks: KittyKeys::empty(),
                serial: 0,
            },
        );
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Seats {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => {
                state.add(registry, qh, name, version);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(seat) = state.seats.remove(&name) {
                    if let Some(keyboard) = seat.keyboard {
                        keyboard.release();
                    }
                    seat.seat.release();
                }
            }
            _ => {}
        }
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
                        .entry(surface.id().as_ptr().cast())
                        .or_default()
                        .push_back(KeyInput {
                            key: PhysicalKey::from_scancode(key),
                            state: key_state,
                            locks: seat.locks,
                        });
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

    #[test]
    fn keys_queued_on_both_sides_of_a_lock_toggle_keep_their_own_state() {
        let letter = PhysicalKey::Code(KeyCode::KeyA);
        let toggle = PhysicalKey::Code(KeyCode::CapsLock);
        let off = KittyKeys::empty();
        let on = KittyKeys::CAPS_LOCK;
        let mut inputs = VecDeque::from([
            KeyInput {
                key: letter,
                state: ElementState::Pressed,
                locks: off,
            },
            KeyInput {
                key: toggle,
                state: ElementState::Pressed,
                locks: off,
            },
            KeyInput {
                key: letter,
                state: ElementState::Released,
                locks: on,
            },
        ]);

        // A repeat does not consume an entry from the native key stream.
        assert_eq!(queued_locks(&mut inputs, None), Some(off));
        for (key, state, locks) in [
            (letter, ElementState::Pressed, off),
            (toggle, ElementState::Pressed, off),
            (letter, ElementState::Released, on),
        ] {
            assert_eq!(queued_locks(&mut inputs, Some((key, state))), Some(locks));
        }
        assert_eq!(queued_locks(&mut inputs, None), None);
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
