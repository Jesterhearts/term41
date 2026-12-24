//! Encode keyboard events and IME commits for terminal applications.

mod encoded;
mod keypad;
mod keys;
mod kitty;
mod legacy;
mod shortcuts;
#[cfg(feature = "winit")]
mod winit;

pub use encoded::EncodedKey;
pub use keys::Key;
pub use keys::KeyLocation;
pub use keys::Modifiers;
pub use keys::NamedKey;
pub use keys::PhysicalKey;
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

/// Encode an isolated event using the active keyboard protocol.
/// Use [`encode_tracked_key_event`] for a stream of key presses and releases.
pub fn encode_key_event(
    input: KittyInput<'_>,
    modes: &KeyboardModes,
) -> Option<EncodedKey> {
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
) -> Option<EncodedKey> {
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

fn csi_prefix(c1_mode: C1Mode) -> EncodedKey {
    if c1_mode == C1Mode::EightBit {
        [0x9b].into()
    } else {
        (*b"\x1b[").into()
    }
}

fn encode_csi_final(
    final_byte: u8,
    c1_mode: C1Mode,
) -> EncodedKey {
    let mut result = csi_prefix(c1_mode);
    result.push(final_byte);
    result
}

fn encode_ss3_bytes(
    final_byte: u8,
    c1_mode: C1Mode,
) -> EncodedKey {
    if c1_mode == C1Mode::EightBit {
        [0x8f, final_byte].into()
    } else {
        [0x1b, b'O', final_byte].into()
    }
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

fn xterm_modifier_bits(modifiers: Modifiers) -> u8 {
    (modifiers & (Modifiers::SHIFT | Modifiers::ALT | Modifiers::CONTROL)).bits()
}

#[derive(Clone, Copy)]
enum BaseNamedKeyForm {
    Cursor(u8),
    Function(u8),
    Tilde(u32),
}

fn base_named_key_form(key: NamedKey) -> Option<BaseNamedKeyForm> {
    use BaseNamedKeyForm::Cursor;
    use BaseNamedKeyForm::Function;
    use BaseNamedKeyForm::Tilde;

    Some(match key {
        NamedKey::ArrowUp => Cursor(b'A'),
        NamedKey::ArrowDown => Cursor(b'B'),
        NamedKey::ArrowRight => Cursor(b'C'),
        NamedKey::ArrowLeft => Cursor(b'D'),
        NamedKey::Home => Cursor(b'H'),
        NamedKey::End => Cursor(b'F'),
        NamedKey::Insert => Tilde(2),
        NamedKey::Delete => Tilde(3),
        NamedKey::PageUp => Tilde(5),
        NamedKey::PageDown => Tilde(6),
        NamedKey::F1 => Function(b'P'),
        NamedKey::F2 => Function(b'Q'),
        NamedKey::F3 => Function(b'R'),
        NamedKey::F4 => Function(b'S'),
        NamedKey::F5 => Tilde(15),
        NamedKey::F6
        | NamedKey::F7
        | NamedKey::F8
        | NamedKey::F9
        | NamedKey::F10
        | NamedKey::F11
        | NamedKey::F12 => Tilde(u32::from(function_key_tilde_code(key)?)),
        _ => return None,
    })
}

fn format_csi_function_key(
    first_param: u32,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    action: u8,
    c1_mode: C1Mode,
) -> EncodedKey {
    let mut out = csi_prefix(c1_mode);
    out.push_u32(first_param);
    out.push(b';');
    out.push_u32(u32::from(mod_bits) + 1);
    if let Some(event_type) = event_type {
        out.push(b':');
        out.push_u32(event_type as u32);
    }
    out.push(action);
    out
}

fn format_csi_tilde_key(
    code: u32,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    c1_mode: C1Mode,
) -> EncodedKey {
    if mod_bits == 0 && event_type.is_none() {
        let mut out = csi_prefix(c1_mode);
        out.push_u32(code);
        out.push(b'~');
        return out;
    }
    format_csi_function_key(code, mod_bits, event_type, b'~', c1_mode)
}

#[cfg(test)]
mod tests {
    use terminal41::test_support::TestTerm;
    use vte_mode41::KittyKeys;

    use super::*;
    use crate::Key;
    use crate::KeyLocation;
    use crate::Modifiers;
    use crate::PhysicalKey;

    #[test]
    fn ctrl_i_follows_the_active_keyboard_protocol() {
        let mut terminal = TestTerm::new_80x24();
        let key = Key::Character("i");
        let press = KittyInput {
            key,
            key_without_modifiers: key,
            text: key.to_text(),
            physical: PhysicalKey::KeyI,
            location: KeyLocation::Standard,
            modifiers: Modifiers::CONTROL,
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
        let key = Key::Character("a");
        let input = KittyInput {
            key,
            key_without_modifiers: key,
            text: Some("a"),
            physical: PhysicalKey::KeyA,
            location: KeyLocation::Standard,
            modifiers: Modifiers::CONTROL,
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        for (modifiers, expected) in [
            (Modifiers::empty(), b"\x1b[97;1:3u"),
            (Modifiers::CONTROL, b"\x1b[97;5:3u"),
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
            modifiers: Modifiers::empty(),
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
