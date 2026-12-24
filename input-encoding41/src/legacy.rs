use vte_mode41::C1Mode;
use vte_mode41::KeyboardModes;
use vte_mode41::KittyKeys;
use vte_mode41::ModifyOtherKeys;
use vte_mode41::udk_selector;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use crate::KittyInput;
use crate::KittyKeyEventType;
use crate::ctrl_byte;
use crate::encode_csi_bytes;
use crate::encode_ss3_bytes;
use crate::latin_shortcut_letter;
use crate::legacy_encode_keypad;

/// Encode a legacy key press or repeat after the host has normalized its event.
/// For a named Space, nonliteral text can carry a platform compose result.
pub fn legacy_encode_key(
    input: KittyInput<'_>,
    modes: &KeyboardModes,
) -> Option<Vec<u8>> {
    if input.event_type == KittyKeyEventType::Release {
        return None;
    }
    let KittyInput {
        key,
        text,
        location,
        physical,
        mut modifiers,
        lock_keys,
        ..
    } = input;
    let legacy = modes.legacy;
    let num_lock = legacy.num_lock && lock_keys.contains(KittyKeys::NUM_LOCK);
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

    let alt_escape = legacy.alt_escape.unwrap_or(legacy.meta_escape);
    if !modes.vt52 && modes.kitty.is_empty() {
        if legacy.modify_other_keys == ModifyOtherKeys::ExceptLegacy
            && modifiers.contains(ModifiersState::ALT | ModifiersState::SHIFT)
            && alt_escape
            && matches!(key, Key::Character(_))
        {
            // Level one preserves an ESC-prefixed shifted character.
            modifiers.remove(ModifiersState::CONTROL);
        }
        if location != KeyLocation::Numpad
            && let Some(bytes) = modify_other_key(
                key,
                modifiers,
                legacy.modify_other_keys,
                modifiers.control_key() && legacy_control_byte(key, physical).is_some(),
                modes.c1,
            )
        {
            return Some(bytes);
        }
    }
    if !alt_escape
        && matches!(
            key,
            Key::Character(_)
                | Key::Named(
                    NamedKey::Space
                        | NamedKey::Enter
                        | NamedKey::Tab
                        | NamedKey::Backspace
                        | NamedKey::Escape
                )
        )
    {
        modifiers.remove(ModifiersState::ALT);
    }
    if modifiers.control_key()
        && let Some(byte) = legacy_control_byte(key, physical)
    {
        return Some(if modifiers.alt_key() {
            vec![0x1b, byte]
        } else {
            vec![byte]
        });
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
            if *named == NamedKey::Space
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
            if *named == NamedKey::Backspace
                && legacy.backspace_sends_bs
                && let Some(last) = bytes.last_mut()
            {
                *last = if modifiers.control_key() { 127 } else { 8 };
            }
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
            if !modifiers.intersects(
                ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER,
            ) && location != KeyLocation::Numpad =>
        {
            text.filter(|text| !text.is_empty())
                .map(|text| text.as_bytes().to_vec())
        }
        _ => None,
    }
}

/// Return a key's legacy control byte, including the physical Latin fallback.
pub fn legacy_control_byte(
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

/// Encode xterm's non-function keys. Preserve composed text and ordinary
/// shifted letters, which already carry their Shift in the text itself.
pub fn modify_other_key(
    key: &Key,
    mods: ModifiersState,
    level: ModifyOtherKeys,
    has_control_byte: bool,
    c1: C1Mode,
) -> Option<Vec<u8>> {
    let parameter = legacy_modifier_param(mods);
    if parameter == 0 || level == ModifyOtherKeys::Off {
        return None;
    }
    let code = match key {
        Key::Character(text) if parameter != 2 && text.chars().count() == 1 => {
            text.chars().next()? as u32
        }
        Key::Named(NamedKey::Space) => 32,
        Key::Named(NamedKey::Enter) => 13,
        Key::Named(NamedKey::Tab) => 9,
        Key::Named(NamedKey::Backspace) => 127,
        Key::Named(NamedKey::Escape) => 27,
        _ => return None,
    };
    if level == ModifyOtherKeys::ExceptLegacy {
        let preserve = match code {
            9 => mods.shift_key() && !mods.control_key(),
            13 => false,
            27 | 127 => true,
            32 => !mods.control_key(),
            _ => !mods.control_key() || has_control_byte && !mods.shift_key(),
        };
        if preserve {
            return None;
        }
    }
    Some(encode_csi_bytes(format_args!("27;{parameter};{code}~"), c1))
}

/// Encode a named key for legacy (non-Kitty) mode, using xterm-style
/// modifier encoding. Plain keys use standard VT/xterm sequences;
/// modified keys use the `CSI 1;mod X` (arrows/Home/End) or
/// `CSI code;mod ~` (F-keys/Ins/Del/PgUp/PgDn) format where
/// mod = 1 + Shift(1) + Alt(2) + Ctrl(4).
pub fn legacy_encode_named(
    key: NamedKey,
    mods: ModifiersState,
    app_cursor_keys: bool,
    c1_mode: C1Mode,
    vt52_mode: bool,
) -> Option<Vec<u8>> {
    let shifted_function_key = match (key, vt52_mode) {
        (NamedKey::F13, false) => Some(NamedKey::F1),
        (NamedKey::F14, false) => Some(NamedKey::F2),
        (NamedKey::F15, false) => Some(NamedKey::F3),
        (NamedKey::F16, false) => Some(NamedKey::F4),
        (NamedKey::F17, false) => Some(NamedKey::F5),
        (NamedKey::F18, false) => Some(NamedKey::F6),
        (NamedKey::F19, false) => Some(NamedKey::F7),
        (NamedKey::F20, false) => Some(NamedKey::F8),
        _ => None,
    };
    let (key, mods) =
        shifted_function_key.map_or((key, mods), |key| (key, mods | ModifiersState::SHIFT));
    let mod_param = legacy_modifier_param(mods);

    if let Some(mut bytes) = legacy_direct_key(key, mods, c1_mode) {
        if mods.alt_key() {
            bytes.insert(0, 0x1b);
        }
        return Some(bytes);
    }

    // Unmodified F1-F4 always use SS3 in ANSI mode. Cursor keys use SS3 only in
    // DECCKM.
    let letter = match key {
        NamedKey::ArrowUp => Some(('A', app_cursor_keys)),
        NamedKey::ArrowDown => Some(('B', app_cursor_keys)),
        NamedKey::ArrowRight => Some(('C', app_cursor_keys)),
        NamedKey::ArrowLeft => Some(('D', app_cursor_keys)),
        NamedKey::Home => Some(('H', app_cursor_keys)),
        NamedKey::End => Some(('F', app_cursor_keys)),
        NamedKey::F1 => Some(('P', true)),
        NamedKey::F2 => Some(('Q', true)),
        NamedKey::F3 => Some(('R', true)),
        NamedKey::F4 => Some(('S', true)),
        _ => None,
    };
    if let Some((ch, use_ss3)) = letter {
        return if vt52_mode {
            Some(vec![0x1b, ch as u8])
        } else if mod_param > 0 {
            Some(encode_csi_bytes(format_args!("1;{mod_param}{ch}"), c1_mode))
        } else if use_ss3 {
            Some(encode_ss3_bytes(ch, c1_mode))
        } else {
            Some(encode_csi_bytes(format_args!("{ch}"), c1_mode))
        };
    }

    // Tilde-style keys: CSI code [;mod] ~
    let tilde_code = match key {
        NamedKey::Insert => Some(2),
        NamedKey::Delete => Some(3),
        NamedKey::PageUp => Some(5),
        NamedKey::PageDown => Some(6),
        NamedKey::ContextMenu => Some(29),
        NamedKey::F5 => Some(15),
        _ => function_key_tilde_code(key),
    };
    tilde_code.map(|code| {
        if mod_param > 0 {
            encode_csi_bytes(format_args!("{code};{mod_param}~"), c1_mode)
        } else {
            encode_csi_bytes(format_args!("{code}~"), c1_mode)
        }
    })
}

/// Return the F6-F20 tilde codes, which also serve as DEC UDK selectors.
pub fn function_key_tilde_code(key: NamedKey) -> Option<u16> {
    let function_key = match key {
        NamedKey::F6 => 6,
        NamedKey::F7 => 7,
        NamedKey::F8 => 8,
        NamedKey::F9 => 9,
        NamedKey::F10 => 10,
        NamedKey::F11 => 11,
        NamedKey::F12 => 12,
        NamedKey::F13 => 13,
        NamedKey::F14 => 14,
        NamedKey::F15 => 15,
        NamedKey::F16 => 16,
        NamedKey::F17 => 17,
        NamedKey::F18 => 18,
        NamedKey::F19 => 19,
        NamedKey::F20 => 20,
        _ => return None,
    };
    udk_selector(function_key)
}

fn legacy_direct_key(
    key: NamedKey,
    mods: ModifiersState,
    c1_mode: C1Mode,
) -> Option<Vec<u8>> {
    match key {
        NamedKey::Enter => Some(b"\r".to_vec()),
        NamedKey::Backspace if mods.control_key() => Some(b"\x08".to_vec()),
        NamedKey::Backspace => Some(b"\x7f".to_vec()),
        NamedKey::Tab if mods.shift_key() => Some(encode_csi_bytes(format_args!("Z"), c1_mode)),
        NamedKey::Tab => Some(b"\t".to_vec()),
        NamedKey::Escape => Some(b"\x1b".to_vec()),
        NamedKey::Space if mods.control_key() => Some(b"\0".to_vec()),
        NamedKey::Space => Some(b" ".to_vec()),
        _ => None,
    }
}

/// Compute the xterm modifier parameter: 1 + (shift | alt | ctrl).
/// Returns 0 when no modifiers are held, meaning the plain (unmodified)
/// sequence should be used.
pub(super) fn legacy_modifier_param(mods: ModifiersState) -> u8 {
    let mut bits: u8 = 0;
    if mods.shift_key() {
        bits |= 1;
    }
    if mods.alt_key() {
        bits |= 2;
    }
    if mods.control_key() {
        bits |= 4;
    }
    if bits == 0 { 0 } else { bits + 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_named_keys_keep_legacy_exceptions_at_level_one() {
        use ModifyOtherKeys::All;
        use ModifyOtherKeys::ExceptLegacy;
        use winit::keyboard::Key;
        let encode = |key, mods, level| {
            modify_other_key(
                &Key::Named(key),
                mods,
                level,
                key == NamedKey::Space,
                C1Mode::EightBit,
            )
        };
        let alt = ModifiersState::ALT;
        let shift = ModifiersState::SHIFT;
        let ctrl = ModifiersState::CONTROL;
        for level in [ExceptLegacy, All] {
            assert_eq!(encode(NamedKey::Tab, alt, level).unwrap(), b"\x9b27;3;9~");
            assert_eq!(
                encode(NamedKey::Enter, alt, level).unwrap(),
                b"\x9b27;3;13~"
            );
            assert_eq!(
                encode(NamedKey::Space, ctrl, level).unwrap(),
                b"\x9b27;5;32~"
            );
        }
        for key in [NamedKey::Space, NamedKey::Tab, NamedKey::Escape] {
            assert_eq!(encode(key, alt | shift, ExceptLegacy), None);
        }
        assert_eq!(
            encode(NamedKey::Escape, ctrl, All).unwrap(),
            b"\x9b27;5;27~"
        );
    }

    #[test]
    fn vt52_arrows_and_pf_keys_ignore_ansi_modifier_and_c1_modes() {
        for (key, expected) in [
            (NamedKey::ArrowUp, b"\x1bA"),
            (NamedKey::ArrowDown, b"\x1bB"),
            (NamedKey::ArrowRight, b"\x1bC"),
            (NamedKey::ArrowLeft, b"\x1bD"),
            (NamedKey::F1, b"\x1bP"),
            (NamedKey::F2, b"\x1bQ"),
            (NamedKey::F3, b"\x1bR"),
            (NamedKey::F4, b"\x1bS"),
        ] {
            let bytes =
                legacy_encode_named(key, ModifiersState::SHIFT, true, C1Mode::EightBit, true);
            assert_eq!(bytes.as_deref(), Some(expected.as_slice()));
        }
    }

    #[test]
    fn legacy_app_cursor_keys_use_8bit_ss3_when_requested() {
        let bytes = legacy_encode_named(
            NamedKey::ArrowUp,
            ModifiersState::empty(),
            true,
            C1Mode::EightBit,
            false,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x8fA");
    }

    #[test]
    fn legacy_modified_navigation_keys_use_csi_in_both_cursor_modes() {
        for app_cursor_keys in [false, true] {
            for (key, expected) in [
                (NamedKey::ArrowUp, b"\x9b1;5A".as_slice()),
                (NamedKey::PageUp, b"\x9b5;5~"),
            ] {
                assert_eq!(
                    legacy_encode_named(
                        key,
                        ModifiersState::CONTROL,
                        app_cursor_keys,
                        C1Mode::EightBit,
                        false,
                    )
                    .as_deref(),
                    Some(expected),
                );
            }
        }
    }

    #[test]
    fn advertised_navigation_keys_match_application_mode_encoding() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        terminal.process(b"\x1b[?1h\x1b=");
        let app_cursor = terminal41::view::app_cursor_keys(terminal.active());
        assert!(terminal41::view::app_keypad(terminal.active()));
        for (name, key, normal) in [
            ("kcuu1", NamedKey::ArrowUp, b"\x1b[A"),
            ("kcud1", NamedKey::ArrowDown, b"\x1b[B"),
            ("kcuf1", NamedKey::ArrowRight, b"\x1b[C"),
            ("kcub1", NamedKey::ArrowLeft, b"\x1b[D"),
            ("khome", NamedKey::Home, b"\x1b[H"),
            ("kend", NamedKey::End, b"\x1b[F"),
            ("kf3", NamedKey::F3, b"\x1bOR"),
        ] {
            let capability = hex(name.as_bytes());
            terminal.process(format!("\x1bP+q{capability}\x1b\\").as_bytes());
            let output = terminal.take_pending_output();
            let value = output
                .strip_prefix(format!("\x1bP1+r{capability}=").as_bytes())
                .unwrap()
                .strip_suffix(b"\x1b\\")
                .unwrap();
            let encode = |app_cursor| {
                legacy_encode_named(
                    key,
                    ModifiersState::empty(),
                    app_cursor,
                    C1Mode::SevenBit,
                    false,
                )
                .unwrap()
            };
            assert!(value.eq_ignore_ascii_case(hex(&encode(app_cursor)).as_bytes()));
            assert_eq!(encode(false), normal);
        }
    }

    #[test]
    fn programmable_function_keys_keep_their_dec_selectors() {
        for (key, selector) in [
            (NamedKey::F6, 17),
            (NamedKey::F7, 18),
            (NamedKey::F8, 19),
            (NamedKey::F9, 20),
            (NamedKey::F10, 21),
            (NamedKey::F11, 23),
            (NamedKey::F12, 24),
            (NamedKey::F13, 25),
            (NamedKey::F14, 26),
            (NamedKey::F15, 28),
            (NamedKey::F16, 29),
            (NamedKey::F17, 31),
            (NamedKey::F18, 32),
            (NamedKey::F19, 33),
            (NamedKey::F20, 34),
        ] {
            assert_eq!(function_key_tilde_code(key), Some(selector), "{key:?}");
        }
        assert_eq!(function_key_tilde_code(NamedKey::F5), None);
        assert_eq!(function_key_tilde_code(NamedKey::F21), None);
    }

    #[test]
    fn legacy_f13_through_f20_and_xtgettcap_match_xterm_256color() {
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>()
        };
        for (name, key, sequence) in [
            ("kf13", NamedKey::F13, b"\x1b[1;2P".as_slice()),
            ("kf14", NamedKey::F14, b"\x1b[1;2Q"),
            ("kf15", NamedKey::F15, b"\x1b[1;2R"),
            ("kf16", NamedKey::F16, b"\x1b[1;2S"),
            ("kf17", NamedKey::F17, b"\x1b[15;2~"),
            ("kf18", NamedKey::F18, b"\x1b[17;2~"),
            ("kf19", NamedKey::F19, b"\x1b[18;2~"),
            ("kf20", NamedKey::F20, b"\x1b[19;2~"),
        ] {
            let capability = hex(name.as_bytes());
            let value = hex(sequence);
            terminal.process(format!("\x1bP+q{capability}\x1b\\").as_bytes());
            assert_eq!(
                terminal.take_pending_output(),
                format!("\x1bP1+r{capability}={value}\x1b\\").as_bytes()
            );

            let eight_bit_sequence = [&[0x9B], &sequence[2..]].concat();
            for app_cursor in [false, true] {
                for (c1_mode, expected) in [
                    (C1Mode::SevenBit, sequence),
                    (C1Mode::EightBit, eight_bit_sequence.as_slice()),
                ] {
                    assert_eq!(
                        legacy_encode_named(
                            key,
                            ModifiersState::empty(),
                            app_cursor,
                            c1_mode,
                            false
                        )
                        .as_deref(),
                        Some(expected),
                        "{key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_f13_through_f20_merge_implicit_shift_with_held_modifiers() {
        use ModifiersState as M;

        for (mods, f15, f20) in [
            (M::SHIFT, b"\x1b[1;2R", b"\x1b[19;2~"),
            (M::ALT, b"\x1b[1;4R", b"\x1b[19;4~"),
            (M::CONTROL, b"\x1b[1;6R", b"\x1b[19;6~"),
            (M::ALT | M::CONTROL, b"\x1b[1;8R", b"\x1b[19;8~"),
            (M::all(), b"\x1b[1;8R", b"\x1b[19;8~"),
            (M::SUPER, b"\x1b[1;2R", b"\x1b[19;2~"),
        ] {
            for (key, expected) in [
                (NamedKey::F15, f15.as_slice()),
                (NamedKey::F20, f20.as_slice()),
            ] {
                assert_eq!(
                    legacy_encode_named(key, mods, false, C1Mode::SevenBit, false).as_deref(),
                    Some(expected),
                    "{key:?} with {mods:?}"
                );
            }
        }
    }

    #[test]
    fn legacy_f3_matches_xterm_terminfo_modifier_sequences() {
        use ModifiersState as M;

        for (modifiers, sequence) in [
            (M::empty(), b"\x1bOR".as_slice()),
            (M::SHIFT, b"\x1b[1;2R"),
            (M::ALT, b"\x1b[1;3R"),
            (M::SHIFT | M::ALT, b"\x1b[1;4R"),
            (M::CONTROL, b"\x1b[1;5R"),
            (M::SHIFT | M::CONTROL, b"\x1b[1;6R"),
            (M::ALT | M::CONTROL, b"\x1b[1;7R"),
            (M::SHIFT | M::ALT | M::CONTROL, b"\x1b[1;8R"),
        ] {
            let mut eight_bit = vec![if modifiers.is_empty() { 0x8f } else { 0x9b }];
            eight_bit.extend_from_slice(&sequence[2..]);
            for app_cursor in [false, true] {
                for (mode, expected) in
                    [(C1Mode::SevenBit, sequence), (C1Mode::EightBit, &eight_bit)]
                {
                    let bytes =
                        legacy_encode_named(NamedKey::F3, modifiers, app_cursor, mode, false);
                    assert_eq!(
                        bytes.as_deref(),
                        Some(expected),
                        "{modifiers:?} {app_cursor} {mode:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_modified_direct_keys_follow_kitty_compatibility_table() {
        let alt_shift = ModifiersState::ALT | ModifiersState::SHIFT;
        for (key, mods, expected) in [
            (NamedKey::Enter, alt_shift, b"\x1b\r".as_slice()),
            (NamedKey::Backspace, ModifiersState::CONTROL, b"\x08"),
            (NamedKey::Tab, alt_shift, b"\x1b\x1b[Z"),
        ] {
            let bytes = legacy_encode_named(key, mods, false, C1Mode::SevenBit, false);
            assert_eq!(bytes.as_deref(), Some(expected), "{key:?}");
        }
    }
}
