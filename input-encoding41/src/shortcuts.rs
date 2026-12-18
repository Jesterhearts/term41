use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::PhysicalKey;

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
    key: &Key,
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
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    let ch = match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Digit0 => '0',
        KeyCode::Digit1 => '1',
        KeyCode::Digit2 => '2',
        KeyCode::Digit3 => '3',
        KeyCode::Digit4 => '4',
        KeyCode::Digit5 => '5',
        KeyCode::Digit6 => '6',
        KeyCode::Digit7 => '7',
        KeyCode::Digit8 => '8',
        KeyCode::Digit9 => '9',
        KeyCode::Backquote => '`',
        KeyCode::Backslash => '\\',
        KeyCode::BracketLeft => '[',
        KeyCode::BracketRight => ']',
        KeyCode::Comma => ',',
        KeyCode::Equal => '=',
        KeyCode::Minus => '-',
        KeyCode::Period => '.',
        KeyCode::Quote => '\'',
        KeyCode::Semicolon => ';',
        KeyCode::Slash => '/',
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
        let key = Key::Character("\u{430}".into());
        let physical = PhysicalKey::Code(KeyCode::KeyF);
        assert_eq!(latin_shortcut_letter(&key, physical), Some('f'));
        assert_eq!(
            latin_shortcut_letter(&key, PhysicalKey::Code(KeyCode::Digit1)),
            None
        );
        for text in ["a", "\u{430}\u{431}", "\u{20ac}"] {
            assert_eq!(
                latin_shortcut_letter(&Key::Character(text.into()), physical),
                None
            );
        }
    }
}
