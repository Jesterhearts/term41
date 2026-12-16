use std::cell::OnceCell;
use std::collections::VecDeque;

use terminal41::KittyKeys;
use winit::event::ElementState;
use winit::event::WindowEvent;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::raw_window_handle::HasWindowHandle;
use winit::raw_window_handle::RawWindowHandle;
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xkb;
use x11rb::protocol::xproto;
use x11rb::rust_connection::RustConnection;
use xkb::ConnectionExt as _;
use xproto::ConnectionExt as _;

#[derive(Default)]
pub(crate) struct X11LockKeys {
    indicators: OnceCell<Option<Indicators>>,
}

impl X11LockKeys {
    pub(crate) fn watch(
        &mut self,
        window: &Window,
    ) {
        if let Some(window) = window_id(window)
            && let Some(indicators) = self.indicators.get_or_init(Indicators::connect)
        {
            // Key selection is nonexclusive and only covers our own windows.
            let selected = indicators.connection.change_window_attributes(
                window,
                &xproto::ChangeWindowAttributesAux::new().event_mask(
                    xproto::EventMask::KEY_PRESS
                        | xproto::EventMask::KEY_RELEASE
                        | xproto::EventMask::FOCUS_CHANGE,
                ),
            );
            if let Ok(cookie) = selected {
                cookie.ignore_error();
                let _ = indicators.connection.flush();
            }
        }
    }

    pub(crate) fn read(
        &mut self,
        window: &Window,
        event: &WindowEvent,
    ) -> KittyKeys {
        let Some(window) = window_id(window) else {
            return KittyKeys::empty();
        };
        self.indicators
            .get_mut()
            .and_then(Option::as_mut)
            .map_or(KittyKeys::empty(), |indicators| {
                indicators.read(window, event)
            })
    }
}

fn window_id(window: &Window) -> Option<xproto::Window> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => Some(handle.window as xproto::Window),
        RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
        _ => None,
    }
}

struct Indicators {
    connection: RustConnection,
    caps_mask: u32,
    num_mask: u32,
    initial_sequence: u64,
    keys: KeySnapshots,
}

#[derive(PartialEq, Eq)]
enum Input {
    Key {
        window: xproto::Window,
        code: u32,
        state: ElementState,
    },
    FocusOut(xproto::Window),
}

struct KeySnapshots {
    current: KittyKeys,
    delivered: KittyKeys,
    // Either connection can receive an event ahead of the other.
    pending: VecDeque<(Input, KittyKeys)>,
}

impl KeySnapshots {
    fn record(
        &mut self,
        input: Input,
    ) {
        const MAX_PENDING: usize = 512;
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back((input, self.current));
    }

    fn take(
        &mut self,
        input: &Input,
    ) -> Option<KittyKeys> {
        let index = self
            .pending
            .iter()
            .position(|(native, _)| native == input)?;
        // The input method can filter earlier keys from Winit's stream.
        let (_, locks) = self.pending.drain(..=index).next_back()?;
        self.delivered = locks;
        Some(locks)
    }

    fn sample_without_matching_input(
        &mut self,
        event: &WindowEvent,
    ) -> KittyKeys {
        // Do not publish a newer lock state ahead of input waiting to be
        // delivered.
        let locks = self
            .pending
            .front()
            .map_or(self.current, |(_, locks)| *locks);
        if matches!(event, WindowEvent::Focused(true)) {
            // A key can reach Winit before its native event on our connection.
            self.delivered = locks;
        }
        locks
    }
}

impl Indicators {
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
        let repeat = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
        connection
            .xkb_per_client_flags(
                device,
                repeat,
                repeat,
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
            )
            .ok()?
            .discard_reply_and_errors();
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
        let initial = connection.xkb_get_indicator_state(device).ok()?;
        let initial_sequence = initial.sequence_number();
        let caps_mask = indicator_mask(caps.reply().ok()?);
        let num_mask = indicator_mask(num.reply().ok()?);
        let initial = initial.reply().ok()?;
        let locks = super::from_states(
            initial.state & caps_mask != 0,
            initial.state & num_mask != 0,
        );
        Some(Self {
            connection,
            caps_mask,
            num_mask,
            initial_sequence,
            keys: KeySnapshots {
                current: locks,
                delivered: locks,
                pending: VecDeque::new(),
            },
        })
    }

    fn read(
        &mut self,
        window: xproto::Window,
        event: &WindowEvent,
    ) -> KittyKeys {
        if let WindowEvent::Focused(false) = event {
            // Retire keys Winit filtered in the old focus period. Stop at the
            // matching native event so later keys keep their own snapshots.
            return self
                .snapshot(&Input::FocusOut(window))
                .unwrap_or(self.keys.delivered);
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = event
            && let Some(code) = event
                .physical_key
                .to_scancode()
                .and_then(|code| code.checked_add(8))
        {
            let input = Input::Key {
                window,
                code,
                state: event.state,
            };
            return self.snapshot(&input).unwrap_or(self.keys.delivered);
        }
        if self.keys.pending.is_empty() {
            self.drain(None);
        }
        self.keys.sample_without_matching_input(event)
    }

    fn snapshot(
        &mut self,
        input: &Input,
    ) -> Option<KittyKeys> {
        self.keys.take(input).or_else(|| {
            self.drain(Some(input));
            self.keys.take(input)
        })
    }

    fn drain(
        &mut self,
        wanted: Option<&Input>,
    ) {
        // Sample in server order on one connection, even if Winit's separate
        // connection still has keys waiting for dispatch.
        while let Ok(Some((event, sequence))) = self.connection.poll_for_event_with_sequence() {
            let input = match event {
                Event::XkbIndicatorStateNotify(event) if sequence >= self.initial_sequence => {
                    self.keys.current = super::from_states(
                        event.state & self.caps_mask != 0,
                        event.state & self.num_mask != 0,
                    );
                    None
                }
                Event::KeyPress(event) => Some(Input::Key {
                    window: event.event,
                    code: event.detail.into(),
                    state: ElementState::Pressed,
                }),
                Event::KeyRelease(event) => Some(Input::Key {
                    window: event.event,
                    code: event.detail.into(),
                    state: ElementState::Released,
                }),
                Event::FocusOut(event) => Some(Input::FocusOut(event.event)),
                _ => None,
            };
            if let Some(input) = input {
                let stop = wanted.is_none_or(|wanted| *wanted == input);
                self.keys.record(input);
                if stop {
                    break;
                }
            }
        }
    }
}

fn indicator_mask(indicator: xkb::GetNamedIndicatorReply) -> u32 {
    u32::from(indicator.found)
        .checked_shl(indicator.ndx.into())
        .unwrap_or(0)
}

#[test]
fn later_lock_changes_do_not_affect_buffered_keys() {
    let mut keys = KeySnapshots {
        current: KittyKeys::NUM_LOCK,
        delivered: KittyKeys::empty(),
        pending: VecDeque::new(),
    };
    let keypad = |window| Input::Key {
        window,
        code: 87,
        state: ElementState::Pressed,
    };
    keys.record(keypad(2));
    keys.record(keypad(1));
    keys.current = KittyKeys::empty();
    keys.record(keypad(1));
    assert_eq!(keys.take(&keypad(1)), Some(KittyKeys::NUM_LOCK));
    assert_eq!(keys.take(&keypad(1)), Some(KittyKeys::empty()));
}

#[test]
fn refocus_skips_filtered_key_and_preserves_new_key_snapshots() {
    let mut keys = KeySnapshots {
        current: KittyKeys::empty(),
        delivered: KittyKeys::empty(),
        pending: VecDeque::new(),
    };
    let key = || Input::Key {
        window: 1,
        code: 38,
        state: ElementState::Pressed,
    };
    keys.record(key());
    keys.record(Input::FocusOut(1));
    keys.current = KittyKeys::CAPS_LOCK;
    keys.record(key());
    keys.current = KittyKeys::empty();
    keys.record(key());

    assert_eq!(keys.take(&Input::FocusOut(1)), Some(KittyKeys::empty()));
    assert_eq!(keys.take(&key()), Some(KittyKeys::CAPS_LOCK));
    assert_eq!(keys.take(&key()), Some(KittyKeys::empty()));
}

#[test]
fn refocus_updates_fallback_for_a_key_that_arrives_before_its_native_event() {
    let mut keys = KeySnapshots {
        current: KittyKeys::NUM_LOCK,
        delivered: KittyKeys::empty(),
        pending: VecDeque::new(),
    };
    let key = Input::Key {
        window: 1,
        code: 87,
        state: ElementState::Pressed,
    };

    assert_eq!(
        keys.sample_without_matching_input(&WindowEvent::Focused(true)),
        KittyKeys::NUM_LOCK
    );
    assert_eq!(
        keys.take(&key).unwrap_or(keys.delivered),
        KittyKeys::NUM_LOCK
    );
}

#[test]
fn refocus_uses_the_oldest_pending_snapshot_without_consuming_it() {
    let mut keys = KeySnapshots {
        current: KittyKeys::CAPS_LOCK,
        delivered: KittyKeys::empty(),
        pending: VecDeque::new(),
    };
    let key = || Input::Key {
        window: 1,
        code: 38,
        state: ElementState::Pressed,
    };
    keys.record(key());
    keys.current = KittyKeys::NUM_LOCK;
    keys.record(key());

    assert_eq!(
        keys.sample_without_matching_input(&WindowEvent::Focused(true)),
        KittyKeys::CAPS_LOCK
    );
    assert_eq!(keys.delivered, KittyKeys::CAPS_LOCK);
    assert_eq!(keys.take(&key()), Some(KittyKeys::CAPS_LOCK));
    assert_eq!(keys.take(&key()), Some(KittyKeys::NUM_LOCK));
}
