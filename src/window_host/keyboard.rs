use std::time::Instant;

use input_encoding41::EncodedKey;
use input_encoding41::KittyInput;
use input_encoding41::KittyKeyEventType;
use input_encoding41::KittyKeyIdentity;
use input_encoding41::Modifiers;
use input_encoding41::kitty_encode_press;
use input_encoding41::kitty_encode_release;
use input_encoding41::kitty_encode_repeat;
use input_encoding41::legacy_control_byte;
use input_encoding41::legacy_encode_key;
use pty_pipe41::InputDelivery;
use pty_pipe41::WriteReservation;
use terminal41::Terminal;
use winit::keyboard::Key;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::ForwardedKey;
use super::ForwardedKeyEncoding;
use super::InputEndpoint;
use super::KeyboardRuntime;
use super::ViewId;
use super::WindowHost;
use super::paste::submit_guard::cancel_rejected_paste_submit;
use super::paste::submit_guard::legacy_paste_submit_bytes;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::state::MouseRuntime;

struct TerminalPress {
    encoding: ForwardedKeyEncoding,
    release: Option<KittyKeyIdentity>,
    interrupt: bool,
    ctrl_c_started: Option<Instant>,
}

fn dec_udk_selector(
    key: &Key,
    mods: ModifiersState,
) -> Option<u16> {
    if !mods.shift_key() {
        return None;
    }
    match key {
        Key::Named(named) => input_encoding41::function_key_tilde_code((*named).into()),
        _ => None,
    }
}

fn dec_local_function_key_selector(
    key: &Key,
    mods: ModifiersState,
) -> Option<u16> {
    if mods.shift_key() || mods.control_key() || mods.alt_key() || mods.super_key() {
        return None;
    }
    match key {
        Key::Named(NamedKey::F1) => Some(1),
        Key::Named(NamedKey::F2) => Some(2),
        Key::Named(NamedKey::F3) => Some(3),
        Key::Named(NamedKey::F4) => Some(4),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn dec_udk_selectors_require_shift_and_exclude_f5() {
    for (named, selector) in [
        (NamedKey::F5, None),
        (NamedKey::F6, Some(17)),
        (NamedKey::F12, Some(24)),
        (NamedKey::F13, Some(25)),
        (NamedKey::F20, Some(34)),
        (NamedKey::F21, None),
    ] {
        let key = Key::Named(named);
        assert_eq!(dec_udk_selector(&key, ModifiersState::empty()), None);
        assert_eq!(dec_udk_selector(&key, ModifiersState::SHIFT), selector);
    }
}

pub(super) struct DesktopKeyEvent<'a> {
    pub(super) key: &'a Key,
    pub(super) key_without_modifiers: &'a Key,
    pub(super) text: Option<&'a str>,
    pub(super) location: KeyLocation,
    pub(super) physical: PhysicalKey,
    pub(super) modifiers: ModifiersState,
}

impl<'a> DesktopKeyEvent<'a> {
    fn terminal_input(
        self,
        lock_keys: terminal41::KittyKeys,
        event_type: KittyKeyEventType,
    ) -> KittyInput<'a> {
        KittyInput {
            key: self.key.into(),
            key_without_modifiers: self.key_without_modifiers.into(),
            text: self.text,
            location: self.location.into(),
            physical: self.physical.into(),
            modifiers: self.modifiers.into(),
            lock_keys,
            event_type,
        }
    }
}

pub(super) struct TerminalKeySnapshot {
    pub(super) search_active: bool,
    pub(super) keyboard_locked: bool,
    pub(super) editor_owns_input: bool,
    pub(super) editor_prompt: Option<u64>,
    keyboard_modes: terminal41::KeyboardModes,
    udk_bytes: Option<Vec<u8>>,
    local_fn_control: Option<terminal41::LocalFunctionKeyControl>,
}

impl TerminalKeySnapshot {
    pub(super) fn capture(
        target: &InputEndpoint,
        editor_enabled: bool,
        key: Option<(&Key, ModifiersState)>,
    ) -> Self {
        let terminal = target.terminal.lock();
        let search_active = terminal.search().is_active();
        let editor_owns_input = !search_active
            && super::input::editor::editor_owns_input(target, &terminal, editor_enabled);
        Self {
            search_active,
            keyboard_locked: terminal.modes.keyboard_locked,
            editor_owns_input,
            editor_prompt: editor_owns_input
                .then(|| terminal.shell_prompt_id())
                .flatten(),
            keyboard_modes: terminal.keyboard_modes(),
            udk_bytes: key.and_then(|(key, modifiers)| {
                terminal.user_defined_key(dec_udk_selector(key, modifiers)?)
            }),
            local_fn_control: key.and_then(|(key, modifiers)| {
                terminal
                    .local_function_key_control(dec_local_function_key_selector(key, modifiers)?)
            }),
        }
    }
}

pub(super) fn forward_key_press(
    host: &mut WindowHost,
    tab_id: ViewId,
    snapshot: TerminalKeySnapshot,
    event: DesktopKeyEvent<'_>,
    native_text: Option<&str>,
    interrupt: bool,
    reject_paste_submit: bool,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let physical = event.physical;
    let devices = (&mut host.keyboard, &mut host.mouse);
    let written = if let Some(bytes) = snapshot.udk_bytes {
        deliver_press(target, devices, tab_id, physical, bytes.into(), None)
    } else if matches!(
        snapshot.local_fn_control,
        Some(
            terminal41::LocalFunctionKeyControl::Local
                | terminal41::LocalFunctionKeyControl::Disabled
        )
    ) {
        host.notify_interaction_changed();
        return;
    } else {
        let modes = snapshot.keyboard_modes;
        let encoding = ForwardedKeyEncoding::Terminal {
            key: event.key.clone(),
            key_without_modifiers: event.key_without_modifiers.clone(),
            location: event.location,
            native_option: native_text.is_some(),
        };
        let event = event.terminal_input(devices.0.lock_keys, KittyKeyEventType::Press);
        let kitty_input = if let Some(text) = native_text {
            event.with_native_option(text)
        } else {
            event
        };
        if let Some((bytes, release)) = kitty_encode_press(kitty_input, &modes) {
            let press = TerminalPress {
                encoding,
                release,
                interrupt,
                ctrl_c_started: None,
            };
            deliver_press(target, devices, tab_id, physical, bytes, Some(press))
        } else {
            let legacy_input = desktop_legacy_input(event, native_text, devices.0);
            let ctrl_c_started = (cfg!(feature = "testonly-perf-ctrl-c")
                && target.route.output_end.get().is_none()
                && legacy_input.modifiers.control_key()
                && legacy_control_byte(event.key, event.physical) == Some(0x03))
            .then(Instant::now);
            let Some(bytes) = legacy_encode_key(legacy_input, &modes) else {
                return;
            };
            // Legacy encoding can discard modifiers and leave a bare return.
            if reject_paste_submit && legacy_paste_submit_bytes(&bytes) {
                cancel_rejected_paste_submit(host, physical);
                return;
            }
            let press = TerminalPress {
                encoding,
                release: None,
                interrupt,
                ctrl_c_started,
            };
            deliver_press(target, devices, tab_id, physical, bytes, Some(press))
        }
    };
    match written {
        Ok(snapshot_tab) => host.redraw_after_forwarded_key(snapshot_tab),
        Err(error) => host.show_pty_write_error(error, PtyWriteKind::Input),
    }
}

fn deliver_press(
    target: &mut InputEndpoint,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: ViewId,
    physical: PhysicalKey,
    bytes: EncodedKey,
    terminal: Option<TerminalPress>,
) -> std::io::Result<Option<ViewId>> {
    let (delivery, reservation, snapshot_tab) = write_key_press(
        target,
        (&mut *devices.0, &mut *devices.1),
        tab_id,
        &bytes,
        terminal.as_ref(),
    )?;
    let (encoding, release) = match terminal {
        Some(press) => (press.encoding, press.release.zip(reservation)),
        None => (ForwardedKeyEncoding::Sequence(bytes), None),
    };
    devices.0.forwarded_keys.insert(
        physical,
        ForwardedKey {
            tab_id,
            delivery,
            encoding,
            release,
        },
    );
    Ok(snapshot_tab)
}

fn accepted_key(
    tab: ViewId,
    terminal: &mut Terminal,
    bytes: &[u8],
) -> Option<ViewId> {
    let echoed = terminal.echo_keyboard_input(bytes);
    return_to_live_view(tab, terminal).or(echoed.then_some(tab))
}

fn return_to_live_view(
    tab: ViewId,
    terminal: &mut Terminal,
) -> Option<ViewId> {
    // PTY output wakes the worker independently. Only scrolling back to the
    // live view needs a new snapshot before the application responds.
    (terminal.scroll_viewport_down(u32::MAX) != 0).then_some(tab)
}

fn write_key_press(
    target: &mut InputEndpoint,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: ViewId,
    bytes: &[u8],
    terminal: Option<&TerminalPress>,
) -> std::io::Result<(InputDelivery, Option<WriteReservation>, Option<ViewId>)> {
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
    let mut guard = target.terminal.lock();
    let result = crate::perf_ctrl_c::record_ctrl_c_write(tab_id, ctrl_c_started, || {
        let writer = &mut target.writer;
        if interrupt {
            let release = writer.write_interrupt(bytes, release_bytes)?;
            Ok((InputDelivery::default(), release))
        } else {
            Ok((writer.write_tracked(bytes)?, reservation))
        }
    })
    .map(|(delivery, reservation)| {
        super::shell_editing::accept_forwarded_shell_input(
            &mut target.shell_editor.editing,
            &guard,
            bytes,
        );
        (
            delivery,
            reservation,
            accepted_key(tab_id, &mut guard, bytes),
        )
    });
    drop(guard);
    if interrupt {
        if result.is_ok() {
            super::shell_editing::discard_interrupted_editor_paste(target);
        }
        discard_unforwarded_input(devices, tab_id);
    }
    result
}

pub(super) fn discard_unforwarded_input(
    (keyboard, mouse): (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: ViewId,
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
        .retain(|_, press| press.tab != tab_id || !press.delivery.input.discarded());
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
    let modes = target.terminal.lock().keyboard_modes();
    let mut modifiers = kitty_event_modifiers(&key, &host.keyboard);
    if native_option {
        modifiers.remove(ModifiersState::ALT);
    }
    let Some(bytes) =
        kitty_encode_release(identity, modifiers.into(), host.keyboard.lock_keys, &modes)
    else {
        return;
    };
    if let Err(error) =
        target
            .writer
            .write_reserved_followup(&forwarded.delivery, reservation, &bytes)
    {
        host.show_pty_write_error(error, PtyWriteKind::Input);
        return;
    }
    host.redraw_after_forwarded_key(None);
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
    let tab_id = forwarded.tab_id;
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let terminal = target.terminal.lock();
    if !terminal.modes.decarm || terminal.modes.keyboard_locked {
        return;
    }
    let modes = terminal.keyboard_modes();
    drop(terminal);
    let bytes = match &forwarded.encoding {
        ForwardedKeyEncoding::Sequence(bytes) => Some(bytes.clone()),
        ForwardedKeyEncoding::Terminal {
            key: press_key,
            key_without_modifiers,
            location,
            native_option,
        } => {
            let key = forwarded_logical_key(press_key, current_key);
            let modifiers = kitty_event_modifiers(key, &host.keyboard);
            let native_text =
                native_option_text(key, key_without_modifiers, current_text, modifiers);
            let event = DesktopKeyEvent {
                key,
                key_without_modifiers,
                text: current_text,
                location: *location,
                physical,
                modifiers,
            }
            .terminal_input(host.keyboard.lock_keys, KittyKeyEventType::Repeat);
            let mut kitty_input = if let Some(text) = native_text {
                event.with_native_option(text)
            } else {
                event
            };
            let identity = forwarded.release.as_ref().map(|(identity, _)| *identity);
            if identity.is_some()
                && *native_option
                && modes
                    .kitty
                    .contains(terminal41::KittyFlags::REPORT_EVENT_TYPES)
            {
                kitty_input.modifiers.remove(Modifiers::ALT);
            }
            let encoded = match kitty_encode_repeat(kitty_input, identity, &modes) {
                Some((bytes, Some(identity))) => {
                    let press = TerminalPress {
                        encoding: ForwardedKeyEncoding::Terminal {
                            key: press_key.clone(),
                            key_without_modifiers: key_without_modifiers.clone(),
                            location: *location,
                            native_option: native_text.is_some(),
                        },
                        release: Some(identity),
                        interrupt: false,
                        ctrl_c_started: None,
                    };
                    match deliver_press(
                        target,
                        (&mut host.keyboard, &mut host.mouse),
                        tab_id,
                        physical,
                        bytes,
                        Some(press),
                    ) {
                        Ok(snapshot_tab) => host.redraw_after_forwarded_key(snapshot_tab),
                        Err(error) => host.show_pty_write_error(error, PtyWriteKind::Input),
                    }
                    return;
                }
                Some((bytes, None)) => Some(bytes),
                None => None,
            };
            encoded.or_else(|| {
                legacy_encode_key(
                    desktop_legacy_input(event, native_text, &host.keyboard),
                    &modes,
                )
            })
        }
    };
    let Some(bytes) = bytes else {
        return;
    };
    let mut terminal = target.terminal.lock();
    if let Err(error) =
        target
            .writer
            .write_followup(&forwarded.delivery, &bytes, forwarded.release.is_some())
    {
        drop(terminal);
        host.show_pty_write_error(error, PtyWriteKind::Input);
        return;
    }
    super::shell_editing::accept_forwarded_shell_input(
        &mut target.shell_editor.editing,
        &terminal,
        &bytes,
    );
    let snapshot_tab = accepted_key(tab_id, &mut terminal, &bytes);
    drop(terminal);
    host.redraw_after_forwarded_key(snapshot_tab);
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

fn desktop_legacy_input<'a>(
    mut input: KittyInput<'a>,
    native_text: Option<&'a str>,
    keyboard: &KeyboardRuntime,
) -> KittyInput<'a> {
    input.modifiers = keyboard.effective_modifiers().into();
    if let Some(text) = native_text {
        input.key = input_encoding41::Key::Character(text);
        input.modifiers.remove(Modifiers::ALT);
    }
    // On Linux a compose sequence may commit text on a named Space event.
    if !cfg!(target_os = "linux")
        && input.key == input_encoding41::Key::Named(input_encoding41::NamedKey::Space)
    {
        input.text = None;
    }
    input
}

impl KeyboardRuntime {
    pub(in crate::window_host) fn effective_modifiers(&self) -> ModifiersState {
        // A key event can arrive before the window reports its new modifier
        // state.
        self.modifiers | self.physical_modifiers.modifiers()
    }
}

pub(super) fn kitty_event_modifiers(
    key: &Key,
    keyboard: &KeyboardRuntime,
) -> ModifiersState {
    let mut modifiers = keyboard.effective_modifiers();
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
        modifiers.set(
            family,
            keyboard.physical_modifiers.modifiers().contains(family),
        );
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
    use terminal41::KeyboardModes;
    use terminal41::test_support::TestTerm;
    use terminal41::view;
    use winit::keyboard::KeyCode;

    #[cfg(unix)]
    use super::super::actions::run_local_action;
    #[cfg(unix)]
    use super::super::input::handle_key_press;
    #[cfg(unix)]
    use super::super::input::handle_modifiers_changed;
    #[cfg(unix)]
    use super::super::input::sync_modifier_key_from_keyboard_event;
    #[cfg(unix)]
    use super::super::test_support::capture_pty_input;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::press_test_key;
    #[cfg(unix)]
    use super::super::test_support::read_pty_until;
    #[cfg(unix)]
    use super::super::test_support::reserve_remaining_input;
    use super::*;
    #[cfg(unix)]
    use crate::window_host::test_support::attach_echo_pty;

    const LEGACY_MODES: KeyboardModes = KeyboardModes {
        legacy: terminal41::LegacyKeys::DEFAULT,
        kitty: terminal41::KittyFlags::empty(),
        app_cursor_keys: false,
        app_keypad: false,
        c1: terminal41::C1Mode::SevenBit,
        newline: false,
        vt52: false,
    };

    fn encode_legacy_press(
        key: &Key,
        text: Option<&str>,
        physical: KeyCode,
        modifiers: ModifiersState,
        modes: &KeyboardModes,
    ) -> Option<EncodedKey> {
        let keyboard = KeyboardRuntime {
            modifiers,
            ..Default::default()
        };
        let input = DesktopKeyEvent {
            key,
            key_without_modifiers: key,
            text,
            location: KeyLocation::Standard,
            physical: PhysicalKey::Code(physical),
            modifiers: ModifiersState::empty(),
        }
        .terminal_input(terminal41::KittyKeys::empty(), KittyKeyEventType::Press);
        legacy_encode_key(desktop_legacy_input(input, None, &keyboard), modes)
    }

    #[test]
    fn legacy_keys_follow_terminal_requests() {
        let mut term = TestTerm::new_80x24();
        let encode = |term: &TestTerm, key, mods| {
            encode_legacy_press(
                &key,
                None,
                KeyCode::KeyI,
                mods,
                &term.inner.keyboard_modes(),
            )
            .unwrap()
        };
        let i = Key::Character("i".into());
        term.process(b"\x1b[>4;2m");
        assert_eq!(
            encode(&term, i.clone(), ModifiersState::CONTROL),
            b"\x1b[27;5;105~"
        );
        term.process(b"\x1b[>4;1m");
        assert_eq!(encode(&term, i.clone(), ModifiersState::CONTROL), b"\t");
        assert_eq!(
            encode(
                &term,
                Key::Character("X".into()),
                ModifiersState::ALT | ModifiersState::SHIFT | ModifiersState::CONTROL
            ),
            b"\x1bX"
        );
        term.process(b"\x1b[>4n\x1b[?67h\x1b[?1036l");
        assert_eq!(
            encode(
                &term,
                Key::Named(NamedKey::Backspace),
                ModifiersState::empty()
            ),
            b"\x08"
        );
        assert_eq!(encode(&term, i.clone(), ModifiersState::ALT), b"i");
        term.process(b"\x1b[?1039h");
        assert_eq!(
            encode(
                &term,
                Key::Named(NamedKey::Backspace),
                ModifiersState::CONTROL
            ),
            b"\x7f"
        );
        assert_eq!(
            encode(&term, Key::Named(NamedKey::Backspace), ModifiersState::ALT),
            b"\x1b\x08"
        );
        assert_eq!(encode(&term, i, ModifiersState::ALT), b"\x1bi");
    }
    #[test]
    fn forwarded_key_requests_a_snapshot_only_when_leaving_scrollback() {
        let tab = ViewId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        assert_eq!(return_to_live_view(tab, &mut term.inner), None);
        assert_eq!(term.inner.scroll_viewport_up(12), 12);
        assert_eq!(return_to_live_view(tab, &mut term.inner), Some(tab));
        assert_eq!(view::viewport_offset(term.inner.active()), 0);
        assert_eq!(return_to_live_view(tab, &mut term.inner), None);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "counts redraws before the terminal publishes any echo"]
    fn bench_forwarded_key_redraws() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (_pty, _reader) = attach_echo_pty(&mut host, tab, term.inner);

        host.render.thread_handle.take_redraw();
        let mut redraws = 0;
        for _ in 0..100 {
            for repeat in [false, true] {
                press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, repeat);
                redraws += usize::from(host.render.thread_handle.take_redraw());
            }
            assert!(
                host.keyboard
                    .forwarded_keys
                    .contains_key(&PhysicalKey::Code(KeyCode::KeyA))
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
            redraws += usize::from(host.render.thread_handle.take_redraw());
        }
        eprintln!("{redraws} redraw requests for 300 forwarded events before echo");
        assert_eq!(redraws, 0);
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_keys_skip_immediate_redraw_at_the_live_bottom() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        let _ = host.render.thread_handle.take_redraw();
        for repeat in [false, true] {
            press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, repeat);
            assert!(!host.render.thread_handle.take_redraw());
        }
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
        assert!(!host.render.thread_handle.take_redraw());
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn published_echo_wakes_the_renderer_at_the_live_bottom() {
        use crate::session::SessionRequest;
        use crate::session::spawn_session;

        let (mut host, _messages) = headless_host();
        let id = ViewId(1);
        let wake = host.render.thread_handle.clone();
        wake.set(std::thread::current()).unwrap();
        let session = spawn_session(
            SessionRequest {
                id,
                cols: 80,
                rows: 24,
                command: Some(pty_pipe41::LaunchCommand::Argv(
                    ["/bin/sh", "-c", "stty raw -echo && printf R && exec cat"]
                        .map(Into::into)
                        .into(),
                )),
                cwd: None,
                environment: None,
                umask: None,
                window_sync_epoch: None,
            },
            &config41::Config::default(),
            &font41::FontSystem::new(None, 16.0, 1),
            wake.clone(),
            host.render.event_proxy.event_sender(),
        )
        .unwrap();
        let snapshots = session.endpoint.snapshot_output.clone();
        assert_eq!(
            snapshots.lock().read().rows[0].cells.concat().trim_end(),
            r#"/bin/sh -c "stty raw -echo && printf R && exec cat""#
        );
        host.input.endpoints.insert(id, session.endpoint);
        host.input.active_tab = Some(id);
        session.start_terminal.start().unwrap();
        let wait_for_cell = |col: usize, expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if wake.take_redraw() && snapshots.lock().read().rows[1].cells[col] == expected {
                    return;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "no redraw with {expected} at {col}");
                std::thread::park_timeout(remaining);
            }
        };
        wait_for_cell(0, "R");
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        wait_for_cell(1, "a");
    }

    #[cfg(unix)]
    #[test]
    fn forwarding_redraws_local_changes_without_waiting_for_echo() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(&b"line\r\n".repeat(50));
        assert_eq!(term.inner.scroll_viewport_up(12), 12);
        let (_pty, _reader) = attach_echo_pty(&mut host, tab, term.inner);

        host.render.thread_handle.take_redraw();
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        assert!(host.render.thread_handle.take_redraw());
        let view = commands41::CommandEditor::new().view(&Default::default());
        host.render
            .input_state
            .lock()
            .command_editor_views
            .insert(tab, view);
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, true);
        assert!(host.render.thread_handle.take_redraw());
        assert!(
            host.render
                .input_state
                .lock()
                .command_editor_views
                .is_empty()
        );
    }

    #[test]
    fn legacy_input_preserves_both_characters_of_uncombined_key_text() {
        let encode = |modifiers| {
            encode_legacy_press(
                &Key::Character("x".into()),
                Some("\u{00b4}x"),
                KeyCode::KeyX,
                modifiers,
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
            encode_legacy_press(
                &Key::Named(NamedKey::Space),
                text,
                KeyCode::Space,
                modifiers,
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
        for (query, expected) in [
            (b"\x1b[>3u".as_slice(), "ååa|".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[229::97;1:1;229u\x1b[229::97;1:2;229u\x1b[229::97;1:2;97u\x1b[229::97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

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
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_press_and_repeat_use_physical_control_without_window_modifiers() {
        use winit::event::ElementState;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let control = |host: &mut WindowHost, state| {
            sync_modifier_key_from_keyboard_event(
                &mut host.keyboard,
                PhysicalKey::Code(KeyCode::ControlLeft),
                &Key::Named(NamedKey::Control),
                state,
            );
        };
        let press = |host: &mut WindowHost, repeat| {
            press_test_key(host, Key::Character("b".into()), KeyCode::KeyB, repeat);
        };

        assert!(host.keyboard.modifiers.is_empty());
        control(&mut host, ElementState::Pressed);
        press(&mut host, false);
        press(&mut host, true);
        control(&mut host, ElementState::Released);
        press(&mut host, true);

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x02\x02b|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dec_function_keys_use_physical_modifiers_before_window_notifications() {
        use winit::event::ElementState;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        let config = config41::Config {
            feature_permissions: config41::FeaturePermissions {
                udks: config41::ProgramAllowlist::AllowAll,
                ..Default::default()
            },
            ..Default::default()
        };
        term.apply_settings((&config).into());
        term.process(b"\x1bP1;1|17/55444B\x1b\\\x1b[0;3*}");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        for (function, code, modifier, modifier_code) in [
            (
                NamedKey::F1,
                KeyCode::F1,
                NamedKey::Shift,
                KeyCode::ShiftLeft,
            ),
            (
                NamedKey::F2,
                KeyCode::F2,
                NamedKey::Control,
                KeyCode::ControlLeft,
            ),
            (NamedKey::F3, KeyCode::F3, NamedKey::Alt, KeyCode::AltLeft),
            (
                NamedKey::F4,
                KeyCode::F4,
                NamedKey::Super,
                KeyCode::SuperLeft,
            ),
            (
                NamedKey::F6,
                KeyCode::F6,
                NamedKey::Shift,
                KeyCode::ShiftLeft,
            ),
        ] {
            if function != NamedKey::F6 {
                press_test_key(&mut host, Key::Named(function), code, false);
                handle_key_release(&mut host, code.into());
            }
            sync_modifier_key_from_keyboard_event(
                &mut host.keyboard,
                modifier_code.into(),
                &Key::Named(modifier),
                ElementState::Pressed,
            );
            press_test_key(&mut host, Key::Named(function), code, false);
            handle_key_release(&mut host, code.into());
            sync_modifier_key_from_keyboard_event(
                &mut host.keyboard,
                modifier_code.into(),
                &Key::Named(modifier),
                ElementState::Released,
            );
        }

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[1;2P\x1b[1;5Q\x1b[1;3R\x1bOSUDK|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kitty_repeats_a_modified_key_with_current_modifiers() {
        for (query, disable_events, expected) in [
            (
                b"\x1b[>3u".as_slice(),
                false,
                b"\x1b[97;5:1u\x1b[97;2:2u\x1b[97;1:2u\x1b[97;1:3u|".as_slice(),
            ),
            (b"\x1b[>3u", true, b"\x1b[97;5:1uAa|"),
            (b"\x1b[>1u", false, b"\x1b[97;5uAa|"),
            (b"\x1b[>4;2m\x1b[>1u", false, b"\x1b[97;5uAa|"),
            (b"\x1b[>4;2m", false, b"\x1b[27;5;97~Aa|"),
            (b"", false, b"\x01Aa|"),
            (
                b"\x1b[>31u",
                false,
                // Shifted key and associated text both report 'A'.
                b"\x1b[97;5:1u\x1b[97:65;2:2;65u\x1b[97;1:2;97u\x1b[97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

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
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_raw_key_repeat_starts_kitty_events_with_a_press() {
        for (mode, saturate_queue, expected) in [
            (b"\x1b[>1u", false, b"\x1b[97;5ua|".as_slice()),
            (b"\x1b[>3u", false, b"\x1b[97;5:1u\x1b[97;1:2u|".as_slice()),
            (b"\x1b[>3u", true, b"\x1b[97;5:1u\x1b[97;1:2u|".as_slice()),
        ] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);
            let physical = PhysicalKey::Code(KeyCode::KeyA);
            let press = |host: &mut WindowHost, repeat, text: &str| {
                let key = Key::Character("a".into());
                handle_key_press(
                    host,
                    key.clone(),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    key,
                    Some(text.into()),
                );
            };

            press(&mut host, false, "a");
            assert_eq!(read_pty_until(&mut reader, b"a", timeout), b"a");
            handle_modifiers_changed(&mut host, ModifiersState::CONTROL);

            if saturate_queue {
                let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
                let reservations = reserve_remaining_input(&mut endpoint.writer);
                press(&mut host, true, "\x01");
                assert_eq!(
                    host.render.input_state.lock().toast.as_ref().unwrap().text,
                    "Terminal input was dropped: the queue is full"
                );
                drop(reservations);
                let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
                assert_eq!(
                    capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
                    b"|"
                );
            }

            press(&mut host, true, "\x01");
            handle_modifiers_changed(&mut host, ModifiersState::empty());
            press(&mut host, true, "a");
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert_eq!(
                capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
                expected
            );
            let reservations = saturate_queue.then(|| {
                // Read a separate chunk so the preceding repeat has already
                // left the queue before filling it.
                assert_eq!(
                    capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
                    b"|"
                );
                reserve_remaining_input(&mut endpoint.writer)
            });
            handle_key_release(&mut host, physical);
            drop(reservations);
            let expected = if mode == b"\x1b[>3u" {
                b"\x1b[97;1:3u|".as_slice()
            } else {
                b"|".as_slice()
            };
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert_eq!(
                capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn kitty_repeats_and_releases_a_modified_reset_key_with_current_modifiers() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>3u");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let key = Key::Named(NamedKey::Backspace);
        let physical = PhysicalKey::Code(KeyCode::Backspace);
        for mods in [ModifiersState::CONTROL, ModifiersState::empty()] {
            handle_modifiers_changed(&mut host, mods);
            press_test_key(&mut host, key.clone(), KeyCode::Backspace, false);
            handle_modifiers_changed(&mut host, ModifiersState::empty());
            press_test_key(&mut host, key.clone(), KeyCode::Backspace, true);
            handle_key_release(&mut host, physical);
        }
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1b[127;5:1u\x1b[127;1:2u\x1b[127;1:3u\x7f\x7f|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owed_kitty_release_preserves_local_scrollback() {
        use config41::keybindings::Keybindings;

        let (mut host, _) = headless_host();
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        let tab = ViewId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        term.process(b"\x1b[>11u");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let held = PhysicalKey::Code(KeyCode::KeyA);
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        handle_modifiers_changed(&mut host, ModifiersState::SHIFT);
        let page_up = PhysicalKey::Code(KeyCode::PageUp);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::PageUp),
            KeyCode::PageUp,
            false,
        );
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
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn application_keypad_uses_physical_keys_for_presses_and_repeats() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b=");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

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
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?1035l",
        );
        press(
            &mut host,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?1035h",
        );
        press(
            &mut host,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        host.keyboard.lock_keys = terminal41::KittyKeys::empty();
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b>");
        keypad_up(&mut host);
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b=\x1b[>3u",
        );
        keypad_up(&mut host);
        keypad_begin(&mut host);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1bOx\x1bOx\x1b[A\x1b[A\x1bOn\x1bOn\x1bOu\x1bOu\x1bOx\x1bOx88\x1b[A\x1b[A\x1b[57419;1:1u\x1b[57419;1:2u\x1b[57419;1:3u\
              \x1b[1;1:1E\x1b[1;1:2E\x1b[1;1:3E|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt52_key_presses_and_repeats_use_legacy_sequences() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1h\x1b[>11u\x1b[?2l\x1b=");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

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
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1bA\x1bA\x1b?x\x1b?x\x1b?M\x1b?M77\x1b[1;1:1A\x1b[1;1:2A\x1b[1;1:3A|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detaching_a_tab_releases_its_held_kitty_key() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let physical = PhysicalKey::Code(KeyCode::KeyA);
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        let mut detached = host.take_input_endpoint(tab, None).unwrap();
        handle_key_release(&mut host, physical);
        assert_eq!(
            capture_pty_input(&mut detached.writer, &mut reader, timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tab_context_menu_blocks_input_and_preserves_owed_releases() {
        check_context_menu_input(true);
    }

    #[cfg(unix)]
    #[test]
    fn gutter_popup_blocks_input_and_preserves_owed_releases() {
        check_context_menu_input(false);
    }

    #[cfg(unix)]
    fn check_context_menu_input(tab_menu: bool) {
        use winit::event::Ime;
        use winit::event::WindowEvent;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        let config = config41::Config {
            feature_permissions: config41::FeaturePermissions {
                udks: config41::ProgramAllowlist::AllowAll,
                ..Default::default()
            },
            ..Default::default()
        };
        term.apply_settings((&config).into());
        term.process(b"\x1b[>11u\x1b[1;2+r\x1b[4;2+r");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        {
            let mut state = host.render.input_state.lock();
            if tab_menu {
                state.tab_context_menu = Some(renderer41::TabContextMenu {
                    tab_id: renderer41::TabId(1),
                    x: 0.0,
                    hovered_item: None,
                });
            } else {
                state.gutter_popup = Some(renderer41::GutterPopup {
                    view_id: tab,
                    text: Default::default(),
                    anchor_x: 0.0,
                    anchor_y: 0.0,
                    duration_text: None,
                    hovered_item: None,
                });
            }
        }
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
        handle_modifiers_changed(&mut host, ModifiersState::SHIFT);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("blocked".into())), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("composing".into(), Some((0, 9)))),
            false,
        );
        assert!(host.render.input_state.lock().preedit.is_none());
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Escape),
            KeyCode::Escape,
            false,
        );
        {
            let state = host.render.input_state.lock();
            assert!(state.tab_context_menu.is_none() && state.gutter_popup.is_none());
        }
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("allowed".into())), false);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1b[97;1:1u\x1b_:0041\x1b\\\x1b_:0040\x1b\\\x1b[97;1:3uallowed|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_delayed_paste_cannot_put_a_kitty_repeat_after_its_release() {
        for committed in [false, true] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[>11u");
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

            let physical = PhysicalKey::Code(KeyCode::KeyA);
            let press = |host: &mut WindowHost, repeat| {
                press_test_key(host, Key::Character("a".into()), KeyCode::KeyA, repeat);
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
            let rejected_physical = PhysicalKey::Code(KeyCode::KeyB);
            press_test_key(&mut host, Key::Character("b".into()), KeyCode::KeyB, false);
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
            let expected = if committed {
                b"paste|".as_slice()
            } else {
                b"|".as_slice()
            };
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_forwarded_key_stops_repeating_when_find_takes_input() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);

        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        assert_eq!(read_pty_until(&mut reader, b"a", timeout), b"a");
        assert!(run_local_action(&mut host, Action::OpenSearch, tab));
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, true);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.terminal.lock().search().query().is_empty());
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            b"|"
        );
    }

    #[test]
    #[cfg(unix)]
    fn keyboard_lock_stops_presses_until_reset() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[2h");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[2l");
        press_test_key(&mut host, Key::Character("b".into()), KeyCode::KeyB, false);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"b|"
        );
    }

    #[test]
    #[cfg(unix)]
    fn legacy_return_and_repeat_follow_ansi_newline_mode() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[20h");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let press = |host: &mut WindowHost, repeat| {
            press_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, repeat);
        };
        press(&mut host, false);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        press(&mut host, true);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[20l");
        press(&mut host, true);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"\r|");
    }
}
