//! Encode keyboard events and IME commits for terminal applications.

mod keypad;
mod kitty;
mod legacy;
mod shortcuts;

pub use keypad::legacy_encode_keypad;
pub use kitty::KittyInput;
pub use kitty::KittyKeyEventType;
pub use kitty::KittyKeyIdentity;
pub use kitty::kitty_encode_ime_commit;
pub use kitty::kitty_encode_input;
pub use kitty::kitty_encode_press;
pub use legacy::function_key_tilde_code;
pub use legacy::legacy_control_byte;
pub use legacy::legacy_encode_key;
pub use legacy::legacy_encode_named;
pub use legacy::modify_other_key;
pub use shortcuts::ctrl_byte;
pub use shortcuts::latin_shortcut_letter;
use vte_mode41::C1Mode;
use vte_mode41::KeyboardModes;

/// Encode a normalized event using the active keyboard protocol.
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

fn encode_csi_bytes(
    args: std::fmt::Arguments<'_>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mut out = Vec::new();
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
    let mut out = Vec::new();
    if c1_mode == C1Mode::EightBit {
        out.push(0x8F);
    } else {
        out.extend_from_slice(b"\x1bO");
    }
    out.push(final_byte as u8);
    out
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
}
