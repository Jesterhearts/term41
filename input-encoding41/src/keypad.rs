use vte_mode41::C1Mode;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use crate::encode_ss3_bytes;
use crate::legacy::legacy_modifier_param;

pub(super) fn kitty_numpad_key(
    key: &Key,
    location: KeyLocation,
    physical: PhysicalKey,
) -> Option<KittyKeypadKey> {
    let keypad = keypad_key(key, location, physical)?;
    Some(KittyKeypadKey {
        code: keypad.kitty_code,
        is_digit: keypad.numeric.is_ascii_digit(),
    })
}

#[derive(Clone, Copy)]
pub(super) struct KittyKeypadKey {
    pub(super) code: u32,
    pub(super) is_digit: bool,
}

pub(super) enum KittyKeypadForm {
    Begin,
    CsiU(u32),
}

pub(super) fn kitty_named_numpad_form(
    named: NamedKey,
    location: KeyLocation,
    physical_code: Option<KittyKeypadKey>,
) -> Option<KittyKeypadForm> {
    if location != KeyLocation::Numpad && physical_code.is_none() {
        return None;
    }
    let code = match named {
        NamedKey::ArrowLeft => 57417,
        NamedKey::ArrowRight => 57418,
        NamedKey::ArrowUp => 57419,
        NamedKey::ArrowDown => 57420,
        NamedKey::PageUp => 57421,
        NamedKey::PageDown => 57422,
        NamedKey::Home => 57423,
        NamedKey::End => 57424,
        NamedKey::Insert => 57425,
        NamedKey::Delete => 57426,
        NamedKey::Clear => return Some(KittyKeypadForm::Begin),
        _ => physical_code?.code,
    };
    Some(KittyKeypadForm::CsiU(code))
}

struct KeypadKey {
    code: KeyCode,
    kitty_code: u32,
    application_final: char,
    numeric: u8,
}

fn keypad_key(
    key: &Key,
    location: KeyLocation,
    physical: PhysicalKey,
) -> Option<KeypadKey> {
    let code = match physical {
        PhysicalKey::Code(code) => code,
        _ if location == KeyLocation::Numpad && *key == Key::Named(NamedKey::Enter) => {
            KeyCode::NumpadEnter
        }
        _ => return None,
    };
    let (kitty_code, application_final, numeric) = match code {
        KeyCode::Numpad0 => (57399, 'p', b'0'),
        KeyCode::Numpad1 => (57400, 'q', b'1'),
        KeyCode::Numpad2 => (57401, 'r', b'2'),
        KeyCode::Numpad3 => (57402, 's', b'3'),
        KeyCode::Numpad4 => (57403, 't', b'4'),
        KeyCode::Numpad5 => (57404, 'u', b'5'),
        KeyCode::Numpad6 => (57405, 'v', b'6'),
        KeyCode::Numpad7 => (57406, 'w', b'7'),
        KeyCode::Numpad8 => (57407, 'x', b'8'),
        KeyCode::Numpad9 => (57408, 'y', b'9'),
        KeyCode::NumpadDecimal => (57409, 'n', b'.'),
        KeyCode::NumpadDivide => (57410, 'o', b'/'),
        KeyCode::NumpadMultiply => (57411, 'j', b'*'),
        KeyCode::NumpadSubtract => (57412, 'm', b'-'),
        KeyCode::NumpadAdd => (57413, 'k', b'+'),
        KeyCode::NumpadEnter => (57414, 'M', b'\r'),
        KeyCode::NumpadEqual => (57415, 'X', b'='),
        KeyCode::NumpadComma => (57416, 'l', b','),
        _ => return None,
    };
    Some(KeypadKey {
        code,
        kitty_code,
        application_final,
        numeric,
    })
}

/// Encode a keypad key, or return `None` to continue normal key handling.
pub(crate) fn legacy_encode_keypad(
    key: &Key,
    location: KeyLocation,
    physical: PhysicalKey,
    mods: ModifiersState,
    app_keypad: bool,
    num_lock: bool,
    c1_mode: C1Mode,
    vt52_mode: bool,
) -> Option<Vec<u8>> {
    if !vt52_mode && legacy_modifier_param(mods) != 0 {
        return None;
    }

    let keypad = keypad_key(key, location, physical)?;
    let code = keypad.code;
    if app_keypad
        && (!num_lock
            || code == KeyCode::NumpadEnter
            || vt52_mode && !matches!(key, Key::Character(_)))
    {
        return Some(if vt52_mode {
            vec![0x1b, b'?', keypad.application_final as u8]
        } else {
            encode_ss3_bytes(keypad.application_final, c1_mode)
        });
    }

    let text = match key {
        Key::Character(text) => text.as_str(),
        _ if vt52_mode || code == KeyCode::NumpadEnter => "",
        _ => return None,
    };
    if matches!(code, KeyCode::NumpadDecimal | KeyCode::NumpadComma)
        && text.chars().count() == 1
        && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Some(text.as_bytes().to_vec());
    }
    Some(vec![keypad.numeric])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_app_keypad_encodes_numpad_named_keys_as_ss3() {
        let bytes = legacy_encode_keypad(
            &Key::Named(NamedKey::Enter),
            KeyLocation::Numpad,
            PhysicalKey::Code(KeyCode::NumpadEnter),
            ModifiersState::empty(),
            true,
            true,
            C1Mode::SevenBit,
            false,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1bOM");
    }

    #[test]
    fn legacy_app_keypad_encodes_numpad_digits_as_ss3() {
        let bytes = legacy_encode_keypad(
            &Key::Character("7".into()),
            KeyLocation::Numpad,
            PhysicalKey::Code(KeyCode::Numpad7),
            ModifiersState::empty(),
            true,
            false,
            C1Mode::SevenBit,
            false,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1bOw");
    }

    #[test]
    fn numeric_keypad_accepts_one_printable_separator_or_uses_the_physical_default() {
        for (code, text, expected) in [
            (KeyCode::NumpadDecimal, ",", ","),
            (KeyCode::NumpadComma, "\u{66b}", "\u{66b}"),
            (KeyCode::NumpadDecimal, "\t", "."),
            (KeyCode::NumpadComma, " ", ","),
            (KeyCode::NumpadDecimal, "..", "."),
            (KeyCode::NumpadComma, "\x07", ","),
        ] {
            let bytes = legacy_encode_keypad(
                &Key::Character(text.into()),
                KeyLocation::Numpad,
                PhysicalKey::Code(code),
                ModifiersState::empty(),
                false,
                true,
                C1Mode::SevenBit,
                false,
            );
            assert_eq!(
                bytes.as_deref(),
                Some(expected.as_bytes()),
                "{code:?} {text:?}"
            );
        }
    }

    #[test]
    fn legacy_numeric_keypad_uses_physical_numpad_digit_even_if_logical_key_varies() {
        let bytes = legacy_encode_keypad(
            &Key::Character("Home".into()),
            KeyLocation::Numpad,
            PhysicalKey::Code(KeyCode::Numpad7),
            ModifiersState::empty(),
            true,
            true,
            C1Mode::SevenBit,
            false,
        )
        .expect("encoded");
        assert_eq!(bytes, b"7");
    }
}
