use vte_mode41::C1Mode;

use crate::EncodedKey;
use crate::Key;
use crate::KeyLocation;
use crate::Modifiers;
use crate::NamedKey;
use crate::PhysicalKey;
use crate::encode_ss3_bytes;
use crate::legacy::legacy_modifier_param;

pub(super) fn kitty_numpad_key(
    key: Key<'_>,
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
    code: PhysicalKey,
    kitty_code: u32,
    application_final: u8,
    numeric: u8,
}

fn keypad_key(
    key: Key<'_>,
    location: KeyLocation,
    physical: PhysicalKey,
) -> Option<KeypadKey> {
    let code = if physical == PhysicalKey::Unidentified
        && location == KeyLocation::Numpad
        && key == Key::Named(NamedKey::Enter)
    {
        PhysicalKey::NumpadEnter
    } else {
        physical
    };
    let (kitty_code, application_final, numeric) = match code {
        PhysicalKey::Numpad0 => (57399, b'p', b'0'),
        PhysicalKey::Numpad1 => (57400, b'q', b'1'),
        PhysicalKey::Numpad2 => (57401, b'r', b'2'),
        PhysicalKey::Numpad3 => (57402, b's', b'3'),
        PhysicalKey::Numpad4 => (57403, b't', b'4'),
        PhysicalKey::Numpad5 => (57404, b'u', b'5'),
        PhysicalKey::Numpad6 => (57405, b'v', b'6'),
        PhysicalKey::Numpad7 => (57406, b'w', b'7'),
        PhysicalKey::Numpad8 => (57407, b'x', b'8'),
        PhysicalKey::Numpad9 => (57408, b'y', b'9'),
        PhysicalKey::NumpadDecimal => (57409, b'n', b'.'),
        PhysicalKey::NumpadDivide => (57410, b'o', b'/'),
        PhysicalKey::NumpadMultiply => (57411, b'j', b'*'),
        PhysicalKey::NumpadSubtract => (57412, b'm', b'-'),
        PhysicalKey::NumpadAdd => (57413, b'k', b'+'),
        PhysicalKey::NumpadEnter => (57414, b'M', b'\r'),
        PhysicalKey::NumpadEqual => (57415, b'X', b'='),
        PhysicalKey::NumpadComma => (57416, b'l', b','),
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
    key: Key<'_>,
    location: KeyLocation,
    physical: PhysicalKey,
    mods: Modifiers,
    app_keypad: bool,
    num_lock: bool,
    c1_mode: C1Mode,
    vt52_mode: bool,
) -> Option<EncodedKey> {
    if !vt52_mode && legacy_modifier_param(mods) != 0 {
        return None;
    }

    let keypad = keypad_key(key, location, physical)?;
    let code = keypad.code;
    if app_keypad
        && (!num_lock
            || code == PhysicalKey::NumpadEnter
            || vt52_mode && !matches!(key, Key::Character(_)))
    {
        return Some(if vt52_mode {
            EncodedKey::from([0x1b, b'?', keypad.application_final])
        } else {
            encode_ss3_bytes(keypad.application_final, c1_mode)
        });
    }

    let text = match key {
        Key::Character(text) => text,
        _ if vt52_mode || code == PhysicalKey::NumpadEnter => "",
        _ => return None,
    };
    if matches!(code, PhysicalKey::NumpadDecimal | PhysicalKey::NumpadComma)
        && text.chars().count() == 1
        && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Some(text.as_bytes().into());
    }
    Some(EncodedKey::from([keypad.numeric]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_keypad_encodes_application_and_numeric_modes() {
        for (key, physical, app_keypad, num_lock, expected) in [
            (
                Key::Named(NamedKey::Enter),
                PhysicalKey::NumpadEnter,
                true,
                true,
                b"\x1bOM".as_slice(),
            ),
            (
                Key::Character("7"),
                PhysicalKey::Numpad7,
                true,
                false,
                b"\x1bOw",
            ),
            (
                Key::Character("Home"),
                PhysicalKey::Numpad7,
                true,
                true,
                b"7",
            ),
        ] {
            let bytes = legacy_encode_keypad(
                key,
                KeyLocation::Numpad,
                physical,
                Modifiers::empty(),
                app_keypad,
                num_lock,
                C1Mode::SevenBit,
                false,
            );
            assert_eq!(
                bytes.as_deref(),
                Some(expected),
                "{key:?} {physical:?} app={app_keypad} num={num_lock}"
            );
        }
    }

    #[test]
    fn numeric_keypad_accepts_one_printable_separator_or_uses_the_physical_default() {
        for (code, text, expected) in [
            (PhysicalKey::NumpadDecimal, ",", ","),
            (PhysicalKey::NumpadComma, "\u{66b}", "\u{66b}"),
            (PhysicalKey::NumpadDecimal, "\t", "."),
            (PhysicalKey::NumpadComma, " ", ","),
            (PhysicalKey::NumpadDecimal, "..", "."),
            (PhysicalKey::NumpadComma, "\x07", ","),
        ] {
            let bytes = legacy_encode_keypad(
                Key::Character(text),
                KeyLocation::Numpad,
                code,
                Modifiers::empty(),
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
}
