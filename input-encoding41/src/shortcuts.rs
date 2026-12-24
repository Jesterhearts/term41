use crate::Key;
use crate::PhysicalKey;

/// Return the control byte for a single supported ASCII character.
pub fn ctrl_byte(c: &str) -> Option<u8> {
    match c.as_bytes() {
        [b @ b'a'..=b'z'] => Some(b - b'a' + 1),
        [b @ b'A'..=b'Z'] => Some(b - b'A' + 1),
        [b'@' | b' ' | b'2'] => Some(0x00),
        [b'[' | b'3'] => Some(0x1B),
        [b'\\' | b'4'] => Some(0x1C),
        [b']' | b'5'] => Some(0x1D),
        [b'^' | b'6'] => Some(0x1E),
        [b'_' | b'-' | b'7' | b'/'] => Some(0x1F),
        [b'?' | b'8'] => Some(0x7F),
        _ => None,
    }
}

/// Map a single non-ASCII letter to its physical US layout letter for
/// shortcuts.
pub fn latin_shortcut_letter(
    key: Key<'_>,
    physical: PhysicalKey,
) -> Option<char> {
    let Key::Character(text) = key else {
        return None;
    };
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() || ch.is_ascii() || !ch.is_alphabetic() {
        return None;
    }
    char::from_u32(base_layout_code(physical)?).filter(char::is_ascii_alphabetic)
}

pub(super) fn base_layout_code(physical: PhysicalKey) -> Option<u32> {
    let ch = match physical {
        PhysicalKey::KeyA => 'a',
        PhysicalKey::KeyB => 'b',
        PhysicalKey::KeyC => 'c',
        PhysicalKey::KeyD => 'd',
        PhysicalKey::KeyE => 'e',
        PhysicalKey::KeyF => 'f',
        PhysicalKey::KeyG => 'g',
        PhysicalKey::KeyH => 'h',
        PhysicalKey::KeyI => 'i',
        PhysicalKey::KeyJ => 'j',
        PhysicalKey::KeyK => 'k',
        PhysicalKey::KeyL => 'l',
        PhysicalKey::KeyM => 'm',
        PhysicalKey::KeyN => 'n',
        PhysicalKey::KeyO => 'o',
        PhysicalKey::KeyP => 'p',
        PhysicalKey::KeyQ => 'q',
        PhysicalKey::KeyR => 'r',
        PhysicalKey::KeyS => 's',
        PhysicalKey::KeyT => 't',
        PhysicalKey::KeyU => 'u',
        PhysicalKey::KeyV => 'v',
        PhysicalKey::KeyW => 'w',
        PhysicalKey::KeyX => 'x',
        PhysicalKey::KeyY => 'y',
        PhysicalKey::KeyZ => 'z',
        PhysicalKey::Digit0 => '0',
        PhysicalKey::Digit1 => '1',
        PhysicalKey::Digit2 => '2',
        PhysicalKey::Digit3 => '3',
        PhysicalKey::Digit4 => '4',
        PhysicalKey::Digit5 => '5',
        PhysicalKey::Digit6 => '6',
        PhysicalKey::Digit7 => '7',
        PhysicalKey::Digit8 => '8',
        PhysicalKey::Digit9 => '9',
        PhysicalKey::Backquote => '`',
        PhysicalKey::Backslash => '\\',
        PhysicalKey::BracketLeft => '[',
        PhysicalKey::BracketRight => ']',
        PhysicalKey::Comma => ',',
        PhysicalKey::Equal => '=',
        PhysicalKey::Minus => '-',
        PhysicalKey::Period => '.',
        PhysicalKey::Quote => '\'',
        PhysicalKey::Semicolon => ';',
        PhysicalKey::Slash => '/',
        _ => return None,
    };
    Some(ch as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_bytes_require_one_supported_ascii_character() {
        assert_eq!(ctrl_byte("M"), Some(b'\r'));
        assert_eq!(ctrl_byte("j"), Some(b'\n'));
        assert_eq!(ctrl_byte("2"), Some(0));
        assert_eq!(ctrl_byte("?"), Some(0x7f));
        assert_eq!(ctrl_byte("ab"), None);
        assert_eq!(ctrl_byte("\u{430}"), None);
    }

    #[test]
    fn only_single_non_ascii_letters_use_the_physical_latin_letter() {
        let key = Key::Character("\u{430}");
        let physical = PhysicalKey::KeyF;
        assert_eq!(latin_shortcut_letter(key, physical), Some('f'));
        assert_eq!(latin_shortcut_letter(key, PhysicalKey::Digit1), None);
        for text in ["a", "\u{430}\u{431}", "\u{20ac}"] {
            assert_eq!(latin_shortcut_letter(Key::Character(text), physical), None);
        }
    }
}
