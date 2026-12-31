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
use winit::keyboard::Key;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::ForwardedKey;
use super::ForwardedKeyEncoding;
use super::KeyboardRuntime;
use super::PaneSession;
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
        target: &PaneSession,
        editor_enabled: bool,
        key: Option<(&Key, ModifiersState)>,
    ) -> Self {
        let mirror = target.input_mirror();
        let search_active = mirror.search_active;
        let editor_owns_input = !search_active
            && super::input::editor::editor_owns_input_for_mirror(target, &mirror, editor_enabled);
        Self {
            search_active,
            keyboard_locked: mirror.keyboard_locked,
            editor_owns_input,
            editor_prompt: editor_owns_input
                .then_some(mirror.prompt.prompt_id)
                .flatten(),
            keyboard_modes: mirror.keyboard_modes,
            udk_bytes: key.and_then(|(key, modifiers)| {
                mirror
                    .user_defined_key(dec_udk_selector(key, modifiers)?)
                    .map(ToOwned::to_owned)
            }),
            local_fn_control: key.and_then(|(key, modifiers)| {
                mirror.local_function_key_control(dec_local_function_key_selector(key, modifiers)?)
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
    target: &mut PaneSession,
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

/// Write keyboard or IME bytes directly to the PTY without taking the terminal
/// lock in the common path. When ANSI local echo (`SRM`) is active, run the
/// write and local echo atomically via `HostCommand::EchoKeyboardInput` on the
/// worker task so a fast child reply cannot overtake or disable the echoed
/// input.
pub(super) fn write_forwarded_terminal_input(
    target: &mut PaneSession,
    tab_id: ViewId,
    mirror: &terminal41::InputMirror,
    bytes: &[u8],
    write: terminal41::LocalEchoWrite,
    ctrl_c_started: Option<Instant>,
) -> std::io::Result<(terminal41::LocalEchoOutcome, Option<ViewId>)> {
    if mirror.local_echo {
        // Do not hold the perf_ctrl_c lock across a synchronous worker wait
        // because the worker's tee_read callback also acquires it. Record any
        // Ctrl+C hit on the worker immediately after the PTY write succeeds.
        let on_written: Option<Box<dyn FnOnce() + Send>> = ctrl_c_started.map(|start| {
            Box::new(move || crate::perf_ctrl_c::record_ctrl_c_hit(tab_id, start)) as _
        });
        let result = target.echo_keyboard_input(bytes.to_vec(), write, on_written)?;
        super::shell_editing::accept_forwarded_shell_input_for_prompt(
            &mut target.shell_editor.editing,
            &result.prompt,
            bytes,
        );
        return Ok((result.outcome, result.needs_snapshot.then_some(tab_id)));
    }
    let outcome =
        crate::perf_ctrl_c::record_ctrl_c_write(tab_id, ctrl_c_started, || match write {
            terminal41::LocalEchoWrite::Plain => {
                target.writer.write(bytes)?;
                Ok::<_, std::io::Error>(terminal41::LocalEchoOutcome::Plain)
            }
            terminal41::LocalEchoWrite::Tracked { reservation } => {
                let delivery = target.writer.write_tracked(bytes)?;
                Ok(terminal41::LocalEchoOutcome::Tracked {
                    delivery,
                    reservation,
                })
            }
            terminal41::LocalEchoWrite::Interrupt { release_bytes } => {
                let release = target.writer.write_interrupt(bytes, release_bytes)?;
                Ok(terminal41::LocalEchoOutcome::Interrupt { release })
            }
            terminal41::LocalEchoWrite::Followup {
                delivery,
                has_release,
            } => {
                target
                    .writer
                    .write_followup(&delivery, bytes, has_release)?;
                Ok::<_, std::io::Error>(terminal41::LocalEchoOutcome::Plain)
            }
        })?;
    super::shell_editing::accept_forwarded_shell_input_for_prompt(
        &mut target.shell_editor.editing,
        &mirror.prompt,
        bytes,
    );
    let snapshot_tab = target.reset_viewport_if_scrolled(mirror).then_some(tab_id);
    Ok((outcome, snapshot_tab))
}

fn write_key_press(
    target: &mut PaneSession,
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
    let mirror = target.input_mirror();
    let write = if interrupt {
        terminal41::LocalEchoWrite::Interrupt { release_bytes }
    } else {
        terminal41::LocalEchoWrite::Tracked { reservation }
    };
    let result =
        write_forwarded_terminal_input(target, tab_id, &mirror, bytes, write, ctrl_c_started).map(
            |(outcome, snapshot_tab)| match outcome {
                terminal41::LocalEchoOutcome::Tracked {
                    delivery,
                    reservation,
                } => (delivery, reservation, snapshot_tab),
                terminal41::LocalEchoOutcome::Interrupt { release } => {
                    (InputDelivery::default(), release, snapshot_tab)
                }
                terminal41::LocalEchoOutcome::Plain => {
                    (InputDelivery::default(), None, snapshot_tab)
                }
            },
        );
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
    let modes = target.input_mirror().keyboard_modes;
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
    let mirror = target.input_mirror();
    if !mirror.decarm || mirror.keyboard_locked {
        return;
    }
    let modes = mirror.keyboard_modes;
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
    let delivery = forwarded.delivery.clone();
    let has_release = forwarded.release.is_some();
    let snapshot_tab = match write_forwarded_terminal_input(
        target,
        tab_id,
        &mirror,
        &bytes,
        terminal41::LocalEchoWrite::Followup {
            delivery,
            has_release,
        },
        None,
    ) {
        Ok((_, snapshot_tab)) => snapshot_tab,
        Err(error) => {
            host.show_pty_write_error(error, PtyWriteKind::Input);
            return;
        }
    };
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
    use winit::keyboard::KeyCode;

    #[cfg(unix)]
    use super::super::actions::run_local_action;
    #[cfg(unix)]
    use super::super::input::handle_key_press;
    #[cfg(unix)]
    use super::super::test_support::HostFixture;
    #[cfg(unix)]
    use super::super::test_support::capture_pty_input;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::press_test_key;
    #[cfg(unix)]
    use super::super::test_support::reserve_remaining_input;
    use super::*;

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
    #[cfg(unix)]
    #[test]
    fn forwarded_key_requests_a_snapshot_only_when_leaving_scrollback() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        let mut fx = super::super::test_support::HostFixture::echo(term.inner);
        let tab = fx.tab;
        let endpoint = fx.host.input.endpoints.get_mut(&tab).unwrap();
        let mirror = endpoint.input_mirror();
        assert!(!endpoint.reset_viewport_if_scrolled(&mirror));

        endpoint.scroll_lines(-12);
        let mirror = endpoint.input_mirror();
        assert_eq!(mirror.viewport_offset, 12);
        assert!(endpoint.reset_viewport_if_scrolled(&mirror));
        let mirror = endpoint.input_mirror();
        assert_eq!(mirror.viewport_offset, 0);
        assert!(!endpoint.reset_viewport_if_scrolled(&mirror));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "counts redraws before the terminal publishes any echo"]
    fn bench_forwarded_key_redraws() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let mut fx = super::super::test_support::HostFixture::echo(term.inner);

        fx.host.session.host_wake.take_redraw();
        let mut redraws = 0;
        for _ in 0..100 {
            for repeat in [false, true] {
                fx.press_key(Key::Character("a".into()), KeyCode::KeyA, repeat);
                redraws += usize::from(fx.host.session.host_wake.take_redraw());
            }
            assert!(
                fx.host
                    .keyboard
                    .forwarded_keys
                    .contains_key(&PhysicalKey::Code(KeyCode::KeyA))
            );
            fx.release_key(KeyCode::KeyA);
            redraws += usize::from(fx.host.session.host_wake.take_redraw());
        }
        eprintln!("{redraws} redraw requests for 300 forwarded events before echo");
        assert_eq!(redraws, 0);
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_keys_skip_immediate_redraw_at_the_live_bottom() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let mut fx = super::super::test_support::HostFixture::echo(term.inner);

        let _ = fx.host.session.host_wake.take_redraw();
        for repeat in [false, true] {
            fx.press_key(Key::Character("a".into()), KeyCode::KeyA, repeat);
            assert!(!fx.host.session.host_wake.take_redraw());
        }
        fx.release_key(KeyCode::KeyA);
        assert!(!fx.host.session.host_wake.take_redraw());
        assert_eq!(fx.capture_pty(), b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:3u|");
    }

    #[cfg(unix)]
    #[test]
    fn published_echo_wakes_the_renderer_at_the_live_bottom() {
        use crate::session::SessionRequest;
        use crate::session::spawn_session;

        let (mut host, _messages) = headless_host();
        let id = ViewId(1);
        let wake = host.session.host_wake.clone();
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
        let snapshots = session.pane.snapshot_output.clone();
        assert_eq!(
            snapshots.lock().read().rows[0].cells.concat().trim_end(),
            r#"/bin/sh -c "stty raw -echo && printf R && exec cat""#
        );
        host.input.endpoints.insert(id, session.pane);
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
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(&b"line\r\n".repeat(50));
        assert_eq!(term.inner.scroll_viewport_up(12), 12);
        let mut fx = super::super::test_support::HostFixture::echo(term.inner);

        fx.host.session.host_wake.take_redraw();
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        assert!(fx.host.session.host_wake.take_redraw());
        let view = commands41::CommandEditor::new().view(&Default::default());
        fx.host
            .render
            .input_state
            .lock()
            .command_editor_views
            .insert(fx.tab, view);
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, true);
        assert!(fx.host.session.host_wake.take_redraw());
        assert!(
            fx.host
                .render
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
            let mut fx = HostFixture::echo_bytes(query);
            for (modifiers, repeat, text) in [
                (ModifiersState::ALT, false, "å"),
                (ModifiersState::ALT, true, "å"),
                (ModifiersState::empty(), true, "a"),
            ] {
                fx.modifiers_changed(modifiers);
                fx.press_key_text(
                    Key::Character(text.into()),
                    KeyCode::KeyA,
                    repeat,
                    Key::Character("a".into()),
                    Some(text),
                );
            }
            fx.modifiers_changed(ModifiersState::ALT);
            fx.release_key(KeyCode::KeyA);
            assert_eq!(fx.capture_pty(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_press_and_repeat_use_physical_control_without_window_modifiers() {
        use winit::event::ElementState;

        let mut fx = HostFixture::echo_default();
        assert!(fx.host.keyboard.modifiers.is_empty());
        fx.set_physical_modifier(
            KeyCode::ControlLeft,
            NamedKey::Control,
            ElementState::Pressed,
        );
        fx.press_key(Key::Character("b".into()), KeyCode::KeyB, false);
        fx.press_key(Key::Character("b".into()), KeyCode::KeyB, true);
        fx.set_physical_modifier(
            KeyCode::ControlLeft,
            NamedKey::Control,
            ElementState::Released,
        );
        fx.press_key(Key::Character("b".into()), KeyCode::KeyB, true);
        assert_eq!(fx.capture_pty(), b"\x02\x02b|");
    }

    #[cfg(unix)]
    #[test]
    fn dec_function_keys_use_physical_modifiers_before_window_notifications() {
        use winit::event::ElementState;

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
        let mut fx = HostFixture::echo(term.inner);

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
                fx.tap_key(Key::Named(function), code);
            }
            fx.set_physical_modifier(modifier_code, modifier, ElementState::Pressed);
            fx.tap_key(Key::Named(function), code);
            fx.set_physical_modifier(modifier_code, modifier, ElementState::Released);
        }

        assert_eq!(fx.capture_pty(), b"\x1b[1;2P\x1b[1;5Q\x1b[1;3R\x1bOSUDK|");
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
            let mut fx = HostFixture::echo_bytes(query);
            for (mods, repeat, key, text) in [
                (ModifiersState::CONTROL, false, "a", "\x01"),
                (ModifiersState::SHIFT, true, "A", "A"),
                (ModifiersState::empty(), true, "a", "a"),
            ] {
                fx.modifiers_changed(mods);
                fx.press_key_text(
                    Key::Character(key.into()),
                    KeyCode::KeyA,
                    repeat,
                    Key::Character("a".into()),
                    Some(text),
                );
                if !repeat && disable_events {
                    fx.process_terminal_bytes(b"\x1b[<u");
                }
            }
            fx.release_key(KeyCode::KeyA);
            assert_eq!(fx.capture_pty(), expected);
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
            let mut fx = HostFixture::echo_bytes(mode);
            let press = |fx: &mut HostFixture, repeat, text: &str| {
                let key = Key::Character("a".into());
                fx.press_key_text(key.clone(), KeyCode::KeyA, repeat, key, Some(text));
            };

            press(&mut fx, false, "a");
            assert_eq!(fx.read_pty_until(b"a"), b"a");
            fx.modifiers_changed(ModifiersState::CONTROL);

            if saturate_queue {
                let reservations = reserve_remaining_input(&mut fx.endpoint_mut().writer);
                press(&mut fx, true, "\x01");
                assert_eq!(
                    fx.toast_text().as_deref(),
                    Some("Terminal input was dropped: the queue is full")
                );
                drop(reservations);
                assert_eq!(fx.capture_pty(), b"|");
            }

            press(&mut fx, true, "\x01");
            fx.modifiers_changed(ModifiersState::empty());
            press(&mut fx, true, "a");
            assert_eq!(fx.capture_pty(), expected);
            let reservations = saturate_queue.then(|| {
                // Read a separate chunk so the preceding repeat has already
                // left the queue before filling it.
                assert_eq!(fx.capture_pty(), b"|");
                reserve_remaining_input(&mut fx.endpoint_mut().writer)
            });
            fx.release_key(KeyCode::KeyA);
            drop(reservations);
            let expected = if mode == b"\x1b[>3u" {
                b"\x1b[97;1:3u|".as_slice()
            } else {
                b"|".as_slice()
            };
            assert_eq!(fx.capture_pty(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn kitty_repeats_and_releases_a_modified_reset_key_with_current_modifiers() {
        let mut fx = HostFixture::echo_bytes(b"\x1b[>3u");
        let key = Key::Named(NamedKey::Backspace);
        for mods in [ModifiersState::CONTROL, ModifiersState::empty()] {
            fx.modifiers_changed(mods);
            fx.press_key(key.clone(), KeyCode::Backspace, false);
            fx.modifiers_changed(ModifiersState::empty());
            fx.press_key(key.clone(), KeyCode::Backspace, true);
            fx.release_key(KeyCode::Backspace);
        }
        assert_eq!(
            fx.capture_pty(),
            b"\x1b[127;5:1u\x1b[127;1:2u\x1b[127;1:3u\x7f\x7f|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owed_kitty_release_preserves_local_scrollback() {
        use config41::keybindings::Keybindings;

        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        term.process(b"\x1b[>11u");
        let mut fx = HostFixture::echo(term.inner).with_keybindings(Keybindings::defaults());

        let held = PhysicalKey::Code(KeyCode::KeyA);
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        fx.modifiers_changed(ModifiersState::SHIFT);
        fx.tap_key(Key::Named(NamedKey::PageUp), KeyCode::PageUp);
        fx.modifiers_changed(ModifiersState::empty());
        assert_eq!(fx.terminal().lock().viewport_offset(), 24);

        fx.release_key(KeyCode::KeyA);
        assert_eq!(fx.terminal().lock().viewport_offset(), 24);
        assert!(!fx.host.keyboard.forwarded_keys.contains_key(&held));
        assert!(!fx.host.keyboard.local_keys.contains_key(&held));
        assert_eq!(fx.capture_pty(), b"\x1b[97;1:1u\x1b[97;1:3u|");
    }

    #[cfg(unix)]
    #[test]
    fn application_keypad_uses_physical_keys_for_presses_and_repeats() {
        let mut fx = HostFixture::echo_bytes(b"\x1b=");

        let press = |fx: &mut HostFixture, key: Key, code, location| {
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    &mut fx.host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    key.to_text().map(Into::into),
                );
            }
            fx.release_key(code);
        };
        let up = Key::Named(NamedKey::ArrowUp);
        let keypad_up = |fx: &mut HostFixture| {
            press(fx, up.clone(), KeyCode::Numpad8, KeyLocation::Standard);
        };
        keypad_up(&mut fx);
        press(&mut fx, up.clone(), KeyCode::ArrowUp, KeyLocation::Standard);
        press(
            &mut fx,
            Key::Named(NamedKey::Delete),
            KeyCode::NumpadDecimal,
            KeyLocation::Standard,
        );
        let keypad_begin = |fx: &mut HostFixture| {
            press(
                fx,
                Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
                KeyCode::Numpad5,
                KeyLocation::Numpad,
            );
        };
        keypad_begin(&mut fx);
        fx.host.keyboard.lock_keys = terminal41::KittyKeys::NUM_LOCK;
        fx.process_terminal_bytes(b"\x1b[?1035l");
        press(
            &mut fx,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        fx.process_terminal_bytes(b"\x1b[?1035h");
        press(
            &mut fx,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        fx.host.keyboard.lock_keys = terminal41::KittyKeys::empty();
        fx.process_terminal_bytes(b"\x1b>");
        keypad_up(&mut fx);
        fx.process_terminal_bytes(b"\x1b=\x1b[>3u");
        keypad_up(&mut fx);
        keypad_begin(&mut fx);
        assert_eq!(
            fx.capture_pty(),
            b"\x1bOx\x1bOx\x1b[A\x1b[A\x1bOn\x1bOn\x1bOu\x1bOu\x1bOx\x1bOx88\x1b[A\x1b[A\x1b[57419;1:1u\x1b[57419;1:2u\x1b[57419;1:3u\
              \x1b[1;1:1E\x1b[1;1:2E\x1b[1;1:3E|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt52_key_presses_and_repeats_use_legacy_sequences() {
        let mut fx = HostFixture::echo_bytes(b"\x1b[?1h\x1b[>11u\x1b[?2l\x1b=");

        let press = |fx: &mut HostFixture, key, code, location| {
            let key = Key::Named(key);
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    &mut fx.host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    None,
                );
            }
            fx.release_key(code);
        };
        press(
            &mut fx,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        press(
            &mut fx,
            NamedKey::ArrowUp,
            KeyCode::Numpad8,
            KeyLocation::Standard,
        );
        press(
            &mut fx,
            NamedKey::Enter,
            KeyCode::NumpadEnter,
            KeyLocation::Numpad,
        );
        fx.process_terminal_bytes(b"\x1b>");
        press(
            &mut fx,
            NamedKey::Home,
            KeyCode::Numpad7,
            KeyLocation::Numpad,
        );
        fx.process_terminal_bytes(b"\x1b<");
        press(
            &mut fx,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        assert_eq!(
            fx.capture_pty(),
            b"\x1bA\x1bA\x1b?x\x1b?x\x1b?M\x1b?M77\x1b[1;1:1A\x1b[1;1:2A\x1b[1;1:3A|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detaching_a_tab_releases_its_held_kitty_key() {
        let mut fx = HostFixture::echo_bytes(b"\x1b[>11u");

        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        let mut detached = fx.host.take_input_endpoint(fx.tab, None).unwrap();
        fx.release_key(KeyCode::KeyA);
        assert_eq!(
            capture_pty_input(
                &mut detached.writer,
                fx.reader.as_mut().unwrap(),
                Duration::from_secs(5),
            ),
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
        let mut fx = HostFixture::echo(term.inner);

        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        fx.modifiers_changed(ModifiersState::CONTROL);
        {
            let mut state = fx.host.render.input_state.lock();
            if tab_menu {
                state.tab_context_menu = Some(renderer41::TabContextMenu {
                    tab_id: renderer41::TabId(1),
                    x: 0.0,
                    hovered_item: None,
                });
            } else {
                state.gutter_popup = Some(
                    renderer41::GutterPopup {
                        view_id: fx.tab,
                        text: Default::default(),
                        anchor_x: 0.0,
                        anchor_y: 0.0,
                        duration_text: None,
                        hovered_item: None,
                    }
                    .into(),
                );
            }
        }
        fx.tap_key(Key::Named(NamedKey::Enter), KeyCode::Enter);
        fx.modifiers_changed(ModifiersState::empty());
        fx.release_key(KeyCode::KeyA);
        fx.modifiers_changed(ModifiersState::SHIFT);
        fx.ime_commit("blocked");
        fx.ime_preedit("composing", Some((0, 9)));
        assert!(fx.host.render.input_state.lock().preedit.is_none());
        fx.press_key(Key::Named(NamedKey::Escape), KeyCode::Escape, false);
        {
            let state = fx.host.render.input_state.lock();
            assert!(state.tab_context_menu.is_none() && state.gutter_popup.is_none());
        }
        fx.modifiers_changed(ModifiersState::empty());
        fx.ime_commit("stale");
        fx.ime_commit("allowed");
        assert_eq!(
            fx.capture_pty(),
            b"\x1b[97;1:1u\x1b_:0041\x1b\\\x1b_:0040\x1b\\\x1b[97;1:3uallowed|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_delayed_paste_cannot_put_a_kitty_repeat_after_its_release() {
        for committed in [false, true] {
            let mut fx = HostFixture::echo_bytes(b"\x1b[>11u");

            fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
            fx.endpoint_mut().writer.begin_deferred_write().unwrap();
            fx.press_key(Key::Character("a".into()), KeyCode::KeyA, true);
            let press_and_repeat = b"\x1b[97;1:1u\x1b[97;1:2u";
            assert_eq!(fx.read_pty_until(press_and_repeat), press_and_repeat);
            let reservations = reserve_remaining_input(&mut fx.endpoint_mut().writer);
            let rejected_physical = PhysicalKey::Code(KeyCode::KeyB);
            fx.press_key(Key::Character("b".into()), KeyCode::KeyB, false);
            assert!(
                !fx.host
                    .keyboard
                    .forwarded_keys
                    .contains_key(&rejected_physical)
            );
            assert_eq!(
                fx.toast_text().as_deref(),
                Some("Terminal input was dropped: the queue is full")
            );
            fx.release_key(KeyCode::KeyB);
            fx.release_key(KeyCode::KeyA);
            assert_eq!(fx.read_pty_until(b"\x1b[97;1:3u"), b"\x1b[97;1:3u");
            drop(reservations);
            let writer = &mut fx.endpoint_mut().writer;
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
            assert_eq!(fx.capture_pty(), expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_forwarded_key_stops_repeating_when_find_takes_input() {
        let mut fx = HostFixture::echo_default();
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        assert_eq!(fx.read_pty_until(b"a"), b"a");
        assert!(run_local_action(&mut fx.host, Action::OpenSearch, fx.tab));
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, true);
        assert!(fx.terminal().lock().search().query().is_empty());
        assert_eq!(fx.capture_pty(), b"|");
    }

    #[test]
    #[cfg(unix)]
    fn keyboard_lock_stops_presses_until_reset() {
        let mut fx = HostFixture::echo_bytes(b"\x1b[2h");
        fx.press_key(Key::Character("a".into()), KeyCode::KeyA, false);
        fx.process_terminal_bytes(b"\x1b[2l");
        fx.press_key(Key::Character("b".into()), KeyCode::KeyB, false);
        assert_eq!(fx.capture_pty(), b"b|");
    }

    #[test]
    #[cfg(unix)]
    fn legacy_return_and_repeat_follow_ansi_newline_mode() {
        let mut fx = HostFixture::echo_bytes(b"\x1b[20h");
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, false);
        assert_eq!(fx.read_pty_until(b"\r\n"), b"\r\n");
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, true);
        assert_eq!(fx.read_pty_until(b"\r\n"), b"\r\n");
        fx.process_terminal_bytes(b"\x1b[20l");
        fx.press_key(Key::Named(NamedKey::Enter), KeyCode::Enter, true);
        assert_eq!(fx.capture_pty(), b"\r|");
    }
}
