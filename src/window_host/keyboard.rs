use std::sync::atomic::Ordering;
use std::time::Instant;

use pty_pipe41::InputDelivery;
use pty_pipe41::WriteReservation;
use terminal41::Terminal;
use terminal41::view;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::ForwardedKey;
use super::ForwardedKeyEncoding;
use super::InputEndpoint;
use super::KeyboardRuntime;
use super::MouseRuntime;
use super::TabId;
use super::WindowHost;
use super::dec_local_function_key_selector;
use super::dec_udk_selector;
use super::notify_interaction_changed;
use super::show_toast;
use crate::renderer::KittyInput;
use crate::renderer::KittyKeyEventType;
use crate::renderer::KittyKeyIdentity;
use crate::renderer::ctrl_byte;
use crate::renderer::kitty_encode_input;
use crate::renderer::kitty_encode_press;
use crate::renderer::latin_shortcut_letter;
use crate::renderer::legacy_encode_keypad;
use crate::renderer::legacy_encode_named;
use crate::reset_viewport_and_invalidate;

struct KeyboardModes {
    kitty: terminal41::KittyFlags,
    app_cursor_keys: bool,
    app_keypad: bool,
    c1: terminal41::C1Mode,
    newline: bool,
    vt52: bool,
}

impl KeyboardModes {
    fn capture(terminal: &Terminal) -> Self {
        Self {
            kitty: terminal.kitty_keyboard.current(),
            app_cursor_keys: view::app_cursor_keys(terminal.active()),
            app_keypad: view::app_keypad(terminal.active()),
            c1: terminal.modes.c1_mode,
            newline: terminal.modes.newline_mode,
            vt52: terminal.modes.vt52_mode,
        }
    }
}

struct TerminalPress {
    encoding: ForwardedKeyEncoding,
    release: Option<KittyKeyIdentity>,
    interrupt: bool,
    ctrl_c_started: Option<Instant>,
}

pub(super) fn forward_key_press(
    host: &mut WindowHost,
    tab_id: TabId,
    event: KittyInput<'_>,
    native_text: Option<&str>,
    text_modifiers: ModifiersState,
    interrupt: bool,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let physical = event.physical;
    let modifiers = host.keyboard.modifiers;
    if let Some(selector) = dec_udk_selector(event.key, modifiers) {
        let bytes = target.terminal.lock().user_defined_key(selector);
        if let Some(bytes) = bytes {
            deliver_press(host, tab_id, physical, bytes, None);
            return;
        }
    }

    if let Some(selector) = dec_local_function_key_selector(event.key, modifiers) {
        let control = target.terminal.lock().local_function_key_control(selector);
        if matches!(
            control,
            Some(
                terminal41::LocalFunctionKeyControl::Local
                    | terminal41::LocalFunctionKeyControl::Disabled
            )
        ) {
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            return;
        }
    }

    let modes = KeyboardModes::capture(&target.terminal.lock());
    let native_key = native_text.map(|text| Key::Character(text.into()));
    let (key, text, location, lock_keys) = (event.key, event.text, event.location, event.lock_keys);
    let encoding = ForwardedKeyEncoding::Terminal {
        key: key.clone(),
        key_without_modifiers: event.key_without_modifiers.clone(),
        location,
        native_option: native_key.is_some(),
    };
    if !modes.vt52 {
        let kitty_input = if let Some(native_key) = &native_key {
            event.with_native_option(native_key)
        } else {
            event
        };
        if let Some((bytes, release)) = kitty_encode_press(kitty_input, modes.kitty, modes.c1) {
            let press = TerminalPress {
                encoding,
                release,
                interrupt,
                ctrl_c_started: None,
            };
            deliver_press(host, tab_id, physical, bytes, Some(press));
            return;
        }
    }

    let ctrl_c_started = (cfg!(feature = "testonly-perf-ctrl-c")
        && !target.route.output_drained.load(Ordering::Acquire)
        && modifiers.control_key()
        && legacy_control_byte(key, physical) == Some(0x03))
    .then(Instant::now);
    if let Some(bytes) = legacy_encode_key(
        native_key.as_ref().unwrap_or(key),
        text,
        location,
        physical,
        text_modifiers,
        lock_keys,
        &modes,
    ) {
        let press = TerminalPress {
            encoding,
            release: None,
            interrupt,
            ctrl_c_started,
        };
        deliver_press(host, tab_id, physical, bytes, Some(press));
    }
}

fn deliver_press(
    host: &mut WindowHost,
    tab_id: TabId,
    physical: PhysicalKey,
    bytes: Vec<u8>,
    terminal: Option<TerminalPress>,
) {
    let target = host.input.endpoints.get_mut(&tab_id).unwrap();
    let written = write_key_press(
        target,
        (&mut host.keyboard, &mut host.mouse),
        tab_id,
        &bytes,
        terminal.as_ref(),
    );
    let (delivery, reservation) = match written {
        Ok(result) => result,
        Err(error) => {
            show_pty_input_error(host, error);
            return;
        }
    };
    super::handoff_shell_input(target, &bytes);
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    let (encoding, release) = match terminal {
        Some(press) => (press.encoding, press.release.zip(reservation)),
        None => (ForwardedKeyEncoding::Sequence(bytes), None),
    };
    host.keyboard.forwarded_keys.insert(
        physical,
        ForwardedKey {
            tab_id,
            delivery,
            encoding,
            release,
        },
    );
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

fn write_key_press(
    target: &mut InputEndpoint,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: TabId,
    bytes: &[u8],
    terminal: Option<&TerminalPress>,
) -> std::io::Result<(InputDelivery, Option<WriteReservation>)> {
    // Releases have no associated text. CSI, up to three Unicode key codes,
    // modifiers and the event type fit within 64 bytes.
    let (interrupt, release_bytes, ctrl_c_started) = terminal.map_or((false, 0, None), |press| {
        let release_bytes = if press.release.is_some() { 64 } else { 0 };
        (press.interrupt, release_bytes, press.ctrl_c_started)
    });
    let reservation = if !interrupt && release_bytes != 0 {
        Some(target.writer.reserve_write(release_bytes)?)
    } else {
        None
    };
    super::shell_editing::invalidate_shell_submission_for_input(target, bytes);
    crate::perf_ctrl_c::record_ctrl_c_write(tab_id, ctrl_c_started, || {
        if interrupt {
            let result = target.writer.write_interrupt(bytes, release_bytes);
            if result.is_ok() {
                super::shell_editing::discard_interrupted_editor_paste(target);
            }
            discard_unforwarded_input(devices, tab_id);
            result.map(|release| (InputDelivery::default(), release))
        } else {
            Ok((target.writer.write_tracked(bytes)?, reservation))
        }
    })
}

pub(super) fn discard_unforwarded_input(
    (keyboard, mouse): (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: TabId,
) {
    keyboard
        .forwarded_keys
        .retain(|_, key| key.tab_id != tab_id || !key.delivery.discarded());
    for owner in &mut keyboard.dec_modifier_owners {
        if owner
            .as_ref()
            .is_some_and(|press| press.tab_id == tab_id && press.delivery.discarded())
        {
            *owner = None;
        }
    }
    mouse
        .reported_presses
        .retain(|_, press| press.tab != tab_id || !press.delivery.discarded());
}

pub(super) fn show_pty_input_error(
    host: &mut WindowHost,
    error: std::io::Error,
) {
    let message = if error.kind() == std::io::ErrorKind::WouldBlock {
        "Terminal input was dropped: the queue is full"
    } else {
        "Terminal input was dropped: the writer is closed"
    };
    show_toast(host, message);
}

pub(crate) fn handle_key_release(
    host: &mut WindowHost,
    physical: PhysicalKey,
) {
    host.keyboard.local_keys.remove(&physical);
    let Some(forwarded) = host.keyboard.forwarded_keys.remove(&physical) else {
        return;
    };
    if forwarded.delivery.discarded() {
        return;
    }
    let Some((identity, reservation)) = forwarded.release else {
        return;
    };
    let ForwardedKeyEncoding::Terminal {
        key, native_option, ..
    } = forwarded.encoding
    else {
        return;
    };
    let tab_id = forwarded.tab_id;
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let c1_mode = {
        let terminal = target.terminal.lock();
        if terminal.modes.vt52_mode
            || !terminal
                .kitty_keyboard
                .current()
                .contains(terminal41::KittyFlags::REPORT_EVENT_TYPES)
        {
            return;
        }
        terminal.modes.c1_mode
    };
    let mut modifiers = kitty_event_modifiers(&key, &host.keyboard);
    if native_option {
        modifiers.remove(ModifiersState::ALT);
    }
    let bytes = identity.release(modifiers, host.keyboard.lock_keys, c1_mode);
    if let Err(error) =
        target
            .writer
            .write_reserved_followup(&forwarded.delivery, reservation, &bytes)
    {
        show_pty_input_error(host, error);
        return;
    }
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(super) fn forward_recorded_repeat(
    host: &mut WindowHost,
    physical: PhysicalKey,
    current_key: &Key,
    current_text: Option<&str>,
) {
    let forwarded = &host.keyboard.forwarded_keys[&physical];
    if forwarded.delivery.discarded() {
        return;
    }
    let Some(target) = host.input.endpoints.get_mut(&forwarded.tab_id) else {
        return;
    };
    if !target.terminal.lock().modes.decarm {
        return;
    }
    let bytes = match &forwarded.encoding {
        ForwardedKeyEncoding::Sequence(bytes) => Some(bytes.clone()),
        ForwardedKeyEncoding::Terminal {
            key: press_key,
            key_without_modifiers,
            location,
            native_option,
        } => {
            let modes = KeyboardModes::capture(&target.terminal.lock());
            let key = forwarded_logical_key(press_key, current_key);
            let modifiers = kitty_event_modifiers(key, &host.keyboard);
            let native_text =
                native_option_text(key, key_without_modifiers, current_text, modifiers);
            let native_key = native_text.map(|text| Key::Character(text.into()));
            let mut kitty_input = KittyInput {
                key,
                key_without_modifiers,
                text: current_text,
                location: *location,
                physical,
                modifiers,
                lock_keys: host.keyboard.lock_keys,
                event_type: KittyKeyEventType::Repeat,
            };
            if let Some(native_key) = &native_key {
                kitty_input = kitty_input.with_native_option(native_key);
            }
            let encoded = if modes.vt52 {
                None
            } else if modes
                .kitty
                .contains(terminal41::KittyFlags::REPORT_EVENT_TYPES)
                && let Some((identity, _)) = &forwarded.release
            {
                let modifiers = if *native_option {
                    modifiers - ModifiersState::ALT
                } else {
                    kitty_input.modifiers
                };
                Some(identity.repeat(
                    modifiers,
                    kitty_input.lock_keys,
                    kitty_input.text,
                    modes.kitty,
                    modes.c1,
                ))
            } else {
                kitty_encode_input(kitty_input, modes.kitty, modes.c1)
            };
            encoded.or_else(|| {
                legacy_encode_key(
                    native_key.as_ref().unwrap_or(key),
                    current_text,
                    *location,
                    physical,
                    if native_key.is_some() {
                        modifiers - ModifiersState::ALT
                    } else {
                        modifiers
                    },
                    host.keyboard.lock_keys,
                    &modes,
                )
            })
        }
    };
    let Some(bytes) = bytes else {
        return;
    };
    super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
    let written =
        target
            .writer
            .write_followup(&forwarded.delivery, &bytes, forwarded.release.is_some());
    if let Err(error) = written {
        show_pty_input_error(host, error);
        return;
    }
    super::handoff_shell_input(target, &bytes);
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

fn forwarded_logical_key<'a>(
    press_key: &'a Key,
    current_key: &'a Key,
) -> &'a Key {
    if matches!(press_key, Key::Character(_)) && matches!(current_key, Key::Character(_)) {
        current_key
    } else {
        press_key
    }
}

fn legacy_encode_key(
    key: &Key,
    text: Option<&str>,
    location: winit::keyboard::KeyLocation,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    lock_keys: terminal41::KittyKeys,
    modes: &KeyboardModes,
) -> Option<Vec<u8>> {
    let num_lock = lock_keys.contains(terminal41::KittyKeys::NUM_LOCK);
    if let Some(bytes) = legacy_encode_keypad(
        key,
        location,
        physical,
        modifiers,
        modes.app_keypad,
        num_lock,
        modes.c1,
        modes.vt52,
    ) {
        return Some(bytes);
    }

    if modifiers.control_key() {
        let byte = legacy_control_byte(key, physical);
        if let Some(byte) = byte {
            return Some(if modifiers.alt_key() {
                vec![0x1b, byte]
            } else {
                vec![byte]
            });
        }
    }

    match key {
        Key::Character(c) => {
            if modifiers.alt_key() {
                let mut bytes = vec![0x1b];
                bytes.extend_from_slice(c.as_bytes());
                Some(bytes)
            } else {
                let text = if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
                    || location == KeyLocation::Numpad
                {
                    c.as_str()
                } else {
                    text.unwrap_or(c)
                };
                Some(text.as_bytes().to_vec())
            }
        }
        Key::Named(named) => {
            if cfg!(target_os = "linux")
                && *named == NamedKey::Space
                && !modifiers.intersects(
                    ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER,
                )
                && let Some(composed) = text.filter(|text| {
                    !text.is_empty() && *text != " " && !text.chars().any(char::is_control)
                })
            {
                return Some(composed.as_bytes().to_vec());
            }
            let mut bytes = legacy_encode_named(
                *named,
                modifiers,
                modes.app_cursor_keys,
                modes.c1,
                modes.vt52,
            )?;
            if modes.newline
                && *named == NamedKey::Enter
                && location != KeyLocation::Numpad
                && physical != PhysicalKey::Code(KeyCode::NumpadEnter)
            {
                bytes.push(b'\n');
            }
            Some(bytes)
        }
        Key::Unidentified(_)
            if modifiers
                .intersection(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
                .is_empty()
                && location != KeyLocation::Numpad =>
        {
            text.filter(|text| !text.is_empty())
                .map(|text| text.as_bytes().to_vec())
        }
        _ => None,
    }
}

fn legacy_control_byte(
    key: &Key,
    physical: PhysicalKey,
) -> Option<u8> {
    match key {
        Key::Character(c) => ctrl_byte(c).or_else(|| {
            let letter = latin_shortcut_letter(key, physical)?;
            Some(letter as u8 - b'a' + 1)
        }),
        Key::Named(NamedKey::Space) => Some(0x00),
        _ => None,
    }
}

pub(super) fn kitty_event_modifiers(
    key: &Key,
    keyboard: &KeyboardRuntime,
) -> ModifiersState {
    let physical = keyboard.physical_modifiers.modifiers();
    let mut modifiers = keyboard.modifiers | physical;
    let Key::Named(named) = key else {
        return modifiers;
    };
    let family = match named {
        NamedKey::Shift => Some(ModifiersState::SHIFT),
        NamedKey::Control => Some(ModifiersState::CONTROL),
        NamedKey::Alt => Some(ModifiersState::ALT),
        NamedKey::Super => Some(ModifiersState::SUPER),
        _ => None,
    };
    if let Some(family) = family {
        modifiers.set(family, physical.contains(family));
    }
    modifiers
}

pub(super) fn native_option_text<'a>(
    key: &'a Key,
    key_without_modifiers: &Key,
    text: Option<&'a str>,
    modifiers: ModifiersState,
) -> Option<&'a str> {
    if !cfg!(target_os = "macos")
        || !modifiers.alt_key()
        || modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
        || !matches!(key, Key::Character(_) | Key::Named(NamedKey::Space))
    {
        return None;
    }
    let base = key_without_modifiers.to_text()?;
    let text = text.or_else(|| key.to_text())?;
    (!text.is_empty()
        && !text.chars().any(char::is_control)
        && text.to_lowercase() != base.to_lowercase())
    .then_some(text)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::time::Duration;

    #[cfg(unix)]
    use config41::keybindings::Action;
    #[cfg(unix)]
    use terminal41::test_support::TestTerm;

    #[cfg(unix)]
    use super::super::actions::run_local_action;
    #[cfg(unix)]
    use super::super::input::handle_key_press;
    #[cfg(unix)]
    use super::super::input::handle_modifiers_changed;
    #[cfg(unix)]
    use super::super::tests::reserve_remaining_input;
    use super::*;

    const LEGACY_MODES: KeyboardModes = KeyboardModes {
        kitty: terminal41::KittyFlags::empty(),
        app_cursor_keys: false,
        app_keypad: false,
        c1: terminal41::C1Mode::SevenBit,
        newline: false,
        vt52: false,
    };
    #[test]
    fn legacy_input_preserves_both_characters_of_uncombined_key_text() {
        let encode = |modifiers| {
            legacy_encode_key(
                &Key::Character("x".into()),
                Some("\u{00b4}x"),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyX),
                modifiers,
                terminal41::KittyKeys::empty(),
                &LEGACY_MODES,
            )
            .unwrap()
        };
        assert_eq!(encode(ModifiersState::empty()), "\u{00b4}x".as_bytes());
        assert_eq!(encode(ModifiersState::ALT), b"\x1bx");
        assert_eq!(encode(ModifiersState::CONTROL), b"\x18");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_space_distinguishes_compose_text_from_literal_and_modified_space() {
        use ModifiersState as M;

        let encode = |text, modifiers| {
            legacy_encode_key(
                &Key::Named(NamedKey::Space),
                text,
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::Space),
                modifiers,
                terminal41::KittyKeys::empty(),
                &LEGACY_MODES,
            )
            .unwrap()
        };
        assert_eq!(encode(Some("^"), M::empty()), b"^");
        assert_eq!(encode(Some("´"), M::empty()), "´".as_bytes());
        assert_eq!(encode(Some("e\u{301}"), M::SHIFT), "e\u{301}".as_bytes());
        for text in [None, Some(""), Some(" "), Some("\0"), Some("\x1b[")] {
            assert_eq!(encode(text, M::empty()), b" ");
        }
        assert_eq!(encode(Some(" "), M::SHIFT), b" ");
        assert_eq!(encode(Some("´"), M::SUPER), b" ");
        assert_eq!(encode(Some("´"), M::ALT), b"\x1b ");
        assert_eq!(encode(Some("\0"), M::CONTROL), b"\0");
        assert_eq!(encode(Some("´"), M::CONTROL | M::ALT), b"\x1b\0");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_option_distinguishes_produced_text_from_shortcuts() {
        use ModifiersState as M;

        let base = Key::Character("a".into());
        let space = Key::Named(NamedKey::Space);
        let key = Key::Character("Å".into());
        assert_eq!(
            native_option_text(&key, &base, Some("Å"), M::ALT | M::SHIFT),
            Some("Å")
        );
        assert_eq!(
            native_option_text(&space, &space, Some("\u{a0}"), M::ALT),
            Some("\u{a0}")
        );
        assert_eq!(native_option_text(&base, &base, Some("a"), M::ALT), None);
        assert_eq!(
            native_option_text(&base, &base, Some("\u{1}"), M::ALT),
            None
        );
        for modifier in [M::CONTROL, M::SUPER] {
            assert_eq!(
                native_option_text(&key, &base, Some("Å"), M::ALT | modifier),
                None
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_option_text_reaches_the_pty_and_keeps_kitty_key_identity() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (query, expected) in [
            (b"\x1b[>3u".as_slice(), "ååa|".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[229::97;1:1;229u\x1b[229::97;1:2;229u\x1b[229::97;1:2;97u\x1b[229::97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let physical = PhysicalKey::Code(KeyCode::KeyA);
            for (modifiers, repeat, text) in [
                (ModifiersState::ALT, false, "å"),
                (ModifiersState::ALT, true, "å"),
                (ModifiersState::empty(), true, "a"),
            ] {
                handle_modifiers_changed(&mut host, modifiers);
                handle_key_press(
                    &mut host,
                    Key::Character(text.into()),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    Key::Character("a".into()),
                    Some(text.into()),
                );
            }
            handle_modifiers_changed(&mut host, ModifiersState::ALT);
            handle_key_release(&mut host, physical);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn kitty_repeats_a_modified_key_with_current_modifiers() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (query, disable_events, expected) in [
            (
                b"\x1b[>3u".as_slice(),
                false,
                b"\x1b[97;5:1u\x1b[97;2:2u\x1b[97;1:2u\x1b[97;1:3u|".as_slice(),
            ),
            (b"\x1b[>3u", true, b"\x1b[97;5:1uAa|"),
            (b"\x1b[>1u", false, b"\x1b[97;5uAa|"),
            (b"", false, b"\x01Aa|"),
            (
                b"\x1b[>31u",
                false,
                b"\x1b[97;5:1u\x1b[97;2:2;65u\x1b[97;1:2;97u\x1b[97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);

            let physical = PhysicalKey::Code(KeyCode::KeyA);
            for (mods, repeat, key, text) in [
                (ModifiersState::CONTROL, false, "a", "\x01"),
                (ModifiersState::SHIFT, true, "A", "A"),
                (ModifiersState::empty(), true, "a", "a"),
            ] {
                handle_modifiers_changed(&mut host, mods);
                handle_key_press(
                    &mut host,
                    Key::Character(key.into()),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    Key::Character("a".into()),
                    Some(text.into()),
                );
                if !repeat && disable_events {
                    terminal41::TerminalProcessor::new()
                        .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[<u");
                }
            }
            handle_key_release(&mut host, physical);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn kitty_repeats_and_releases_a_modified_reset_key_with_current_modifiers() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>3u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Named(NamedKey::Backspace);
        let physical = PhysicalKey::Code(KeyCode::Backspace);
        for mods in [ModifiersState::CONTROL, ModifiersState::empty()] {
            handle_modifiers_changed(&mut host, mods);
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key.clone(),
                None,
            );
            handle_modifiers_changed(&mut host, ModifiersState::empty());
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                true,
                key.clone(),
                None,
            );
            handle_key_release(&mut host, physical);
        }
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[127;5:1u\x1b[127;1:2u\x1b[127;1:3u\x7f\x7f|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owed_kitty_release_preserves_local_scrollback() {
        use config41::keybindings::Keybindings;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        let tab = TabId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let press = |host: &mut WindowHost, key: Key, physical| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key,
                None,
            );
        };
        let held = PhysicalKey::Code(KeyCode::KeyA);
        press(&mut host, Key::Character("a".into()), held);
        handle_modifiers_changed(&mut host, ModifiersState::SHIFT);
        let page_up = PhysicalKey::Code(KeyCode::PageUp);
        press(&mut host, Key::Named(NamedKey::PageUp), page_up);
        handle_key_release(&mut host, page_up);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        let viewport_offset = |host: &WindowHost| {
            view::viewport_offset(host.input.endpoints[&tab].terminal.lock().active())
        };
        assert_eq!(viewport_offset(&host), 24);

        handle_key_release(&mut host, held);
        assert_eq!(viewport_offset(&host), 24);
        assert!(!host.keyboard.forwarded_keys.contains_key(&held));
        assert!(!host.keyboard.local_keys.contains_key(&held));
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn application_keypad_uses_physical_keys_for_presses_and_repeats() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b=");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let press = |host: &mut WindowHost, key: Key, code, location| {
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    key.to_text().map(Into::into),
                );
            }
            handle_key_release(host, physical);
        };
        let up = Key::Named(NamedKey::ArrowUp);
        let keypad_up = |host: &mut WindowHost| {
            press(host, up.clone(), KeyCode::Numpad8, KeyLocation::Standard);
        };
        keypad_up(&mut host);
        press(
            &mut host,
            up.clone(),
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            Key::Named(NamedKey::Delete),
            KeyCode::NumpadDecimal,
            KeyLocation::Standard,
        );
        let keypad_begin = |host: &mut WindowHost| {
            press(
                host,
                Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
                KeyCode::Numpad5,
                KeyLocation::Numpad,
            );
        };
        keypad_begin(&mut host);
        host.keyboard.lock_keys = terminal41::KittyKeys::NUM_LOCK;
        press(
            &mut host,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        host.keyboard.lock_keys = terminal41::KittyKeys::empty();
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b>");
        keypad_up(&mut host);
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b=\x1b[>3u",
        );
        keypad_up(&mut host);
        keypad_begin(&mut host);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1bOx\x1bOx\x1b[A\x1b[A\x1bOn\x1bOn\x1bOu\x1bOu88\x1b[A\x1b[A\x1b[57419;1:1u\x1b[57419;1:2u\x1b[57419;1:3u\
              \x1b[57427;1:1u\x1b[57427;1:2u\x1b[57427;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt52_key_presses_and_repeats_use_legacy_sequences() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1h\x1b[>11u\x1b[?2l\x1b=");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let press = |host: &mut WindowHost, key, code, location| {
            let key = Key::Named(key);
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    None,
                );
            }
            handle_key_release(host, physical);
        };
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::Numpad8,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            NamedKey::Enter,
            KeyCode::NumpadEnter,
            KeyLocation::Numpad,
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b>");
        press(
            &mut host,
            NamedKey::Home,
            KeyCode::Numpad7,
            KeyLocation::Numpad,
        );
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b<");
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1bA\x1bA\x1b?x\x1b?x\x1b?M\x1b?M77\x1b[1;1:1A\x1b[1;1:2A\x1b[1;1:3A|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detaching_a_tab_releases_its_held_kitty_key() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Character("a".into());
        let physical = PhysicalKey::Code(KeyCode::KeyA);
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            physical,
            false,
            key.clone(),
            None,
        );
        let mut detached = host.take_input_endpoint(tab).unwrap();
        handle_key_release(&mut host, physical);
        detached.writer.write(b"|").unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn context_menus_swallow_new_keys_but_preserve_owed_releases() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let press = |host: &mut WindowHost, key: Key, code| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                key,
                None,
            );
        };
        let held = Key::Character("a".into());
        for tab_menu in [true, false] {
            press(&mut host, held.clone(), KeyCode::KeyA);
            {
                let mut state = host.render.input_state.lock();
                if tab_menu {
                    state.tab_context_menu = Some(renderer41::TabContextMenu {
                        tab_id: tab,
                        x: 0.0,
                        hovered_item: None,
                    });
                } else {
                    state.gutter_popup = Some(crate::renderer::GutterPopup {
                        tab_id: tab,
                        prompt: terminal41::prompt::PromptRef {
                            rendered_row: 0,
                            active_abs_row: Some(0),
                        },
                        anchor_x: 0.0,
                        anchor_y: 0.0,
                        duration_text: None,
                        hovered_item: None,
                    });
                }
            }
            let enter = Key::Named(NamedKey::Enter);
            press(&mut host, enter.clone(), KeyCode::Enter);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
            press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
            let state = host.render.input_state.lock();
            assert!(state.tab_context_menu.is_none() && state.gutter_popup.is_none());
            drop(state);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(
                read_pty_until(&mut reader, b"|", timeout),
                b"\x1b[97;1:1u\x1b[97;1:3u|"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_delayed_paste_cannot_put_a_kitty_repeat_after_its_release() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for committed in [false, true] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[>11u");
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = Key::Character("a".into());
            let physical = PhysicalKey::Code(KeyCode::KeyA);
            let press = |host: &mut WindowHost, repeat| {
                handle_key_press(
                    host,
                    key.clone(),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    key.clone(),
                    None,
                );
            };
            press(&mut host, false);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .begin_deferred_write()
                .unwrap();
            press(&mut host, true);
            let press_and_repeat = b"\x1b[97;1:1u\x1b[97;1:2u";
            assert_eq!(
                read_pty_until(&mut reader, press_and_repeat, timeout),
                press_and_repeat,
            );
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            let reservations = reserve_remaining_input(writer);
            let rejected_key = Key::Character("b".into());
            let rejected_physical = PhysicalKey::Code(KeyCode::KeyB);
            handle_key_press(
                &mut host,
                rejected_key.clone(),
                KeyLocation::Standard,
                rejected_physical,
                false,
                rejected_key.clone(),
                None,
            );
            assert!(
                !host
                    .keyboard
                    .forwarded_keys
                    .contains_key(&rejected_physical)
            );
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal input was dropped: the queue is full"
            );
            handle_key_release(&mut host, rejected_physical);
            handle_key_release(&mut host, physical);
            assert_eq!(
                read_pty_until(&mut reader, b"\x1b[97;1:3u", timeout),
                b"\x1b[97;1:3u",
            );
            drop(reservations);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            if committed {
                writer.finish_deferred_paste(b"paste", false).unwrap();
            } else {
                assert!(!writer.cancel_deferred_write());
            }
            writer.write(b"|").unwrap();
            let expected = if committed {
                b"paste|".as_slice()
            } else {
                b"|".as_slice()
            };
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_forwarded_key_stops_repeating_when_find_takes_input() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let (endpoint, _pty, mut reader) = test_pty(
            tab,
            TestTerm::new_80x24().inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Character("a".into());
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyA),
                repeat,
                key.clone(),
                None,
            );
        };
        press(&mut host, false);
        assert_eq!(read_pty_until(&mut reader, b"a", timeout), b"a");
        assert!(run_local_action(&mut host, Action::OpenSearch, tab));
        press(&mut host, true);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.terminal.lock().search.query.is_empty());
        endpoint.writer.write(b"|").unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
    }

    #[test]
    #[cfg(unix)]
    fn legacy_return_and_repeat_follow_ansi_newline_mode() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[20h");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Named(NamedKey::Enter);
        let physical = PhysicalKey::Code(KeyCode::Enter);
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                repeat,
                key.clone(),
                None,
            );
        };
        press(&mut host, false);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        press(&mut host, true);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[20l");
        press(&mut host, true);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"\r|");
    }
}
