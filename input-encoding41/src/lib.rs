//! Encode keyboard events and IME commits for terminal applications.

mod keypad;
mod kitty;
mod legacy;
mod shortcuts;

pub use kitty::KittyInput;
pub use kitty::KittyKeyEventType;
pub use kitty::KittyKeyIdentity;
pub use kitty::kitty_encode_ime_commit;
use kitty::kitty_encode_input;
pub use kitty::kitty_encode_press;
pub use kitty::kitty_encode_release;
pub use kitty::kitty_encode_repeat;
pub use legacy::function_key_tilde_code;
pub use legacy::legacy_control_byte;
pub use legacy::legacy_encode_key;
pub use legacy::legacy_encode_named;
pub use shortcuts::ctrl_byte;
pub use shortcuts::latin_shortcut_letter;
use vte_mode41::C1Mode;
use vte_mode41::KeyboardModes;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

/// Encode an isolated event using the active keyboard protocol.
/// Use [`encode_tracked_key_event`] for a stream of key presses and releases.
pub fn encode_key_event(
    input: KittyInput<'_>,
    modes: &KeyboardModes,
) -> Option<Vec<u8>> {
    if !modes.vt52
        && let Some(bytes) = kitty_encode_input(input, modes.kitty, modes.c1)
    {
        return Some(bytes);
    }
    legacy_encode_key(input, modes)
}

/// Encode an event and update the press identity for this physical key.
/// Callers must keep a separate identity per held key and send any returned
/// bytes.
pub fn encode_tracked_key_event(
    input: KittyInput<'_>,
    modes: &KeyboardModes,
    press: &mut Option<KittyKeyIdentity>,
) -> Option<Vec<u8>> {
    let encoded = match input.event_type {
        KittyKeyEventType::Press => {
            *press = None;
            kitty_encode_press(input, modes)
        }
        KittyKeyEventType::Repeat => kitty_encode_repeat(input, *press, modes),
        KittyKeyEventType::Release => {
            return kitty_encode_release(press.take()?, input.modifiers, input.lock_keys, modes);
        }
    };
    if let Some((bytes, new_identity)) = encoded {
        *press = new_identity.or(*press);
        return Some(bytes);
    }
    legacy_encode_key(input, modes)
}

fn encode_csi_bytes(
    args: std::fmt::Arguments<'_>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    if c1_mode == C1Mode::EightBit {
        out.push(0x9B);
    } else {
        out.extend_from_slice(b"\x1b[");
    }
    use std::io::Write as _;
    out.write_fmt(args).expect("write to Vec is infallible");
    out
}

fn encode_ss3_bytes(
    final_byte: char,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(3);
    if c1_mode == C1Mode::EightBit {
        out.push(0x8F);
    } else {
        out.extend_from_slice(b"\x1bO");
    }
    out.push(final_byte as u8);
    out
}

fn direct_named_code(key: NamedKey) -> Option<u32> {
    Some(match key {
        NamedKey::Enter => 13,
        NamedKey::Tab => 9,
        NamedKey::Backspace => 127,
        NamedKey::Escape => 27,
        NamedKey::Space => 32,
        _ => return None,
    })
}

fn xterm_modifier_bits(modifiers: ModifiersState) -> u8 {
    u8::from(modifiers.shift_key())
        | (u8::from(modifiers.alt_key()) << 1)
        | (u8::from(modifiers.control_key()) << 2)
}

fn format_csi_function_key(
    first_param: u32,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    action: char,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mod_param = u16::from(mod_bits) + 1;
    match event_type {
        Some(event_type) => encode_csi_bytes(
            format_args!("{first_param};{mod_param}:{}{action}", event_type as u8),
            c1_mode,
        ),
        None => encode_csi_bytes(format_args!("{first_param};{mod_param}{action}"), c1_mode),
    }
}

fn format_csi_tilde_key(
    code: u32,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    if mod_bits == 0 && event_type.is_none() {
        return encode_csi_bytes(format_args!("{code}~"), c1_mode);
    }
    format_csi_function_key(code, mod_bits, event_type, '~', c1_mode)
}

#[cfg(test)]
mod tests {
    use terminal41::test_support::TestTerm;
    use vte_mode41::KittyKeys;
    use winit::keyboard::Key;
    use winit::keyboard::KeyCode;
    use winit::keyboard::KeyLocation;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::PhysicalKey;

    use super::*;

    #[test]
    fn ctrl_i_follows_the_active_keyboard_protocol() {
        let mut terminal = TestTerm::new_80x24();
        let key = Key::Character("i".into());
        let press = KittyInput {
            key: &key,
            key_without_modifiers: &key,
            text: key.to_text(),
            physical: PhysicalKey::Code(KeyCode::KeyI),
            location: KeyLocation::Standard,
            modifiers: ModifiersState::CONTROL,
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        assert_eq!(
            encode_key_event(press, &terminal.inner.keyboard_modes()).unwrap(),
            b"\t"
        );

        terminal.process(b"\x1b[>4;2m");
        let modes = terminal.inner.keyboard_modes();
        assert_eq!(encode_key_event(press, &modes).unwrap(), b"\x1b[27;5;105~");
        let release = KittyInput {
            event_type: KittyKeyEventType::Release,
            ..press
        };
        assert!(encode_key_event(release, &modes).is_none());

        terminal.process(b"\x1b[>1u");
        assert_eq!(
            encode_key_event(press, &terminal.inner.keyboard_modes()).unwrap(),
            b"\x1b[105;5u"
        );

        terminal.process(b"\x1b[?2l");
        assert_eq!(
            encode_key_event(press, &terminal.inner.keyboard_modes()).unwrap(),
            b"\t"
        );
    }

    #[test]
    fn tracked_press_releases_with_the_current_modifiers_in_either_order() {
        let mut terminal = TestTerm::new_80x24();
        terminal.process(b"\x1b[>3u");
        let modes = terminal.inner.keyboard_modes();
        let key = Key::Character("a".into());
        let input = KittyInput {
            key: &key,
            key_without_modifiers: &key,
            text: Some("a"),
            physical: PhysicalKey::Code(KeyCode::KeyA),
            location: KeyLocation::Standard,
            modifiers: ModifiersState::CONTROL,
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        for (modifiers, expected) in [
            (ModifiersState::empty(), b"\x1b[97;1:3u"),
            (ModifiersState::CONTROL, b"\x1b[97;5:3u"),
        ] {
            let mut press = None;
            assert_eq!(
                encode_tracked_key_event(input, &modes, &mut press).unwrap(),
                b"\x1b[97;5:1u"
            );
            let release = KittyInput {
                modifiers,
                event_type: KittyKeyEventType::Release,
                ..input
            };
            assert_eq!(
                encode_tracked_key_event(release, &modes, &mut press).unwrap(),
                expected
            );
            assert!(encode_tracked_key_event(release, &modes, &mut press).is_none());
        }

        let mut press = None;
        let plain = KittyInput {
            modifiers: ModifiersState::empty(),
            ..input
        };
        assert_eq!(
            encode_tracked_key_event(plain, &modes, &mut press).unwrap(),
            b"a"
        );
        assert!(press.is_none());
        let release = KittyInput {
            event_type: KittyKeyEventType::Release,
            ..input
        };
        assert!(encode_tracked_key_event(release, &modes, &mut press).is_none());
    }
}
