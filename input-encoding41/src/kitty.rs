use vte_mode41::C1Mode;
use vte_mode41::KeyboardModes;
use vte_mode41::KittyFlags;
use vte_mode41::KittyKeys;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use crate::direct_named_code;
use crate::encode_csi_bytes;
use crate::format_csi_function_key;
use crate::format_csi_tilde_key;
use crate::function_key_tilde_code;
use crate::keypad::KittyKeypadForm;
use crate::keypad::KittyKeypadKey;
use crate::keypad::kitty_named_numpad_form;
use crate::keypad::kitty_numpad_key;
use crate::shortcuts::base_layout_code;
use crate::xterm_modifier_bits;

const LOCK_MODIFIERS: u8 = KittyKeys::CAPS_LOCK.bits() | KittyKeys::NUM_LOCK.bits();

fn kitty_modifier_bits(
    mods: ModifiersState,
    lock_keys: KittyKeys,
) -> u8 {
    xterm_modifier_bits(mods)
        | (lock_keys.bits() & LOCK_MODIFIERS)
        | (u8::from(mods.super_key()) * KittyKeys::SUPER.bits())
}

/// Event numbers used by the Kitty keyboard protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyKeyEventType {
    Press = 1,
    Repeat = 2,
    Release = 3,
}

/// A keyboard event with both the logical key and the physical key position.
#[derive(Clone, Copy)]
pub struct KittyInput<'a> {
    pub key: &'a Key,
    pub key_without_modifiers: &'a Key,
    pub text: Option<&'a str>,
    pub location: KeyLocation,
    pub physical: PhysicalKey,
    pub modifiers: ModifiersState,
    pub lock_keys: KittyKeys,
    pub event_type: KittyKeyEventType,
}

impl<'a> KittyInput<'a> {
    /// Treat the character produced by Option as text and clear the Alt
    /// modifier.
    pub fn with_native_option(
        mut self,
        key: &'a Key,
    ) -> Self {
        self.modifiers.remove(ModifiersState::ALT);
        self.key = key;
        self.key_without_modifiers = key;
        self.text = key.to_text();
        self
    }
}

/// Encode an event, returning `None` when the active flags provide no encoding.
pub(crate) fn kitty_encode_input(
    input: KittyInput<'_>,
    flags: KittyFlags,
    c1_mode: C1Mode,
) -> Option<Vec<u8>> {
    kitty_encode_event(input, flags, c1_mode).map(|(bytes, _)| bytes)
}

/// Encode a press and retain its identity if the application requested event
/// types. Returns `None` when the caller should try legacy encoding.
pub fn kitty_encode_press(
    input: KittyInput<'_>,
    modes: &KeyboardModes,
) -> Option<(Vec<u8>, Option<KittyKeyIdentity>)> {
    if modes.vt52 {
        return None;
    }
    let flags = modes.kitty;
    let (bytes, identity) = kitty_encode_event(input, flags, modes.c1)?;
    Some((
        bytes,
        flags
            .contains(KittyFlags::REPORT_EVENT_TYPES)
            .then_some(identity),
    ))
}

/// Repeat a reported key, or start reporting with a press if its original
/// press was sent as raw bytes. Only a new report returns a new identity.
pub fn kitty_encode_repeat(
    mut input: KittyInput<'_>,
    press: Option<KittyKeyIdentity>,
    modes: &KeyboardModes,
) -> Option<(Vec<u8>, Option<KittyKeyIdentity>)> {
    if modes.vt52 {
        return None;
    }
    if let Some(identity) = press
        && modes.kitty.contains(KittyFlags::REPORT_EVENT_TYPES)
    {
        return Some((identity.repeat(input, modes.kitty, modes.c1), None));
    }
    input.event_type = KittyKeyEventType::Press;
    kitty_encode_press(input, modes)
}

/// Release a previously reported key if the current mode still reports events.
pub fn kitty_encode_release(
    press: KittyKeyIdentity,
    modifiers: ModifiersState,
    lock_keys: KittyKeys,
    modes: &KeyboardModes,
) -> Option<Vec<u8>> {
    if modes.vt52 || !modes.kitty.contains(KittyFlags::REPORT_EVENT_TYPES) {
        return None;
    }
    Some(press.release(modifiers, lock_keys, modes.kitty, modes.c1))
}

// Reduce platform key data to the identities used by the protocol.
enum ProtocolKey {
    Character {
        primary: u32,
        shifted: Option<u32>,
        base: Option<u32>,
    },
    Named(NamedKey, KeyLocation),
    UnidentifiedFive,
}
struct ProtocolEvent<'a> {
    key: ProtocolKey,
    keypad: Option<KittyKeypadKey>,
    text: Option<&'a str>,
    mod_bits: u8,
    event_type: KittyKeyEventType,
}
fn kitty_encode_event(
    input: KittyInput<'_>,
    flags: KittyFlags,
    c1_mode: C1Mode,
) -> Option<(Vec<u8>, KittyKeyIdentity)> {
    if flags.is_empty()
        || (input.event_type == KittyKeyEventType::Release
            && !flags.contains(KittyFlags::REPORT_EVENT_TYPES))
    {
        return None;
    }

    let key = match input.key {
        Key::Character(text) => ProtocolKey::Character {
            primary: key_character(input.key_without_modifiers)
                .or_else(|| text.chars().next())?
                .to_lowercase()
                .next()? as u32,
            shifted: shifted_key_code(input.key, input.modifiers),
            base: base_layout_code(input.physical),
        },
        Key::Named(named) => ProtocolKey::Named(*named, input.location),
        Key::Unidentified(_) if input.physical == PhysicalKey::Code(KeyCode::Numpad5) => {
            ProtocolKey::UnidentifiedFive
        }
        _ => return None,
    };
    let event = ProtocolEvent {
        key,
        keypad: kitty_numpad_key(input.key, input.location, input.physical),
        text: input.text,
        mod_bits: kitty_modifier_bits(input.modifiers, input.lock_keys),
        event_type: input.event_type,
    };
    encode_protocol_event(event, flags, c1_mode)
}
fn encode_protocol_event(
    input: ProtocolEvent<'_>,
    flags: KittyFlags,
    c1_mode: C1Mode,
) -> Option<(Vec<u8>, KittyKeyIdentity)> {
    let mod_bits = input.mod_bits;
    let all_as_escape = flags.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    let disambiguate = all_as_escape || flags.contains(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    let report_events = flags.contains(KittyFlags::REPORT_EVENT_TYPES);
    let report_text = all_as_escape
        && flags.contains(KittyFlags::REPORT_ASSOCIATED_TEXT)
        && input.event_type != KittyKeyEventType::Release;
    let produces_text = input
        .text
        .is_some_and(|text| text.chars().any(is_associated_text_codepoint));

    let identity = match input.key {
        ProtocolKey::Character {
            primary,
            shifted,
            base,
        } => {
            let has_non_shift_modifier =
                mod_bits & !(KittyKeys::SHIFT.bits() | LOCK_MODIFIERS) != 0;
            if disambiguate
                && let Some(keypad) = input.keypad
                && (all_as_escape
                    || report_events
                    || has_non_shift_modifier
                    || !produces_text
                    || keypad.is_digit)
            {
                KittyKeyIdentity::new(KittyKeyForm::CsiU(keypad.code), true)
            } else {
                if !(all_as_escape
                    || disambiguate && has_non_shift_modifier
                    || report_events && !produces_text)
                {
                    return None;
                }

                KittyKeyIdentity::new(
                    KittyKeyForm::Character(KittyKeyCodes {
                        primary,
                        shifted,
                        base,
                    }),
                    true,
                )
            }
        }
        ProtocolKey::Named(named, location) => kitty_named_identity(
            named,
            location,
            input.keypad,
            produces_text,
            mod_bits,
            flags,
        )?,
        ProtocolKey::UnidentifiedFive if disambiguate => {
            KittyKeyIdentity::new(KittyKeyForm::Letter('E'), false)
        }
        _ => return None,
    };
    let text = if report_text && identity.accepts_text {
        input.text
    } else {
        None
    };
    Some((
        identity.encode(
            mod_bits,
            report_events.then_some(input.event_type),
            text,
            flags,
            c1_mode,
        ),
        identity,
    ))
}

/// The key reported at press time, used to match repeats and releases.
#[derive(Clone, Copy)]
pub struct KittyKeyIdentity {
    form: KittyKeyForm,
    accepts_text: bool,
}

#[derive(Clone, Copy)]
enum KittyKeyForm {
    Character(KittyKeyCodes),
    CsiU(u32),
    Letter(char),
    Tilde(u32),
}

impl KittyKeyIdentity {
    fn new(
        form: KittyKeyForm,
        accepts_text: bool,
    ) -> Self {
        Self { form, accepts_text }
    }

    fn encode(
        self,
        mod_bits: u8,
        event: Option<KittyKeyEventType>,
        text: Option<&str>,
        flags: KittyFlags,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        let mut codes = match self.form {
            KittyKeyForm::Character(codes) => codes,
            KittyKeyForm::CsiU(code) => KittyKeyCodes::new(code),
            KittyKeyForm::Letter(action) if mod_bits == 0 && event.is_none() => {
                return encode_csi_bytes(format_args!("{action}"), c1_mode);
            }
            KittyKeyForm::Letter(action) => {
                return format_csi_function_key(1, mod_bits, event, action, c1_mode);
            }
            KittyKeyForm::Tilde(code) => {
                // Tilde keys use the compact default press form in kitty
                // and Ghostty. Repeats and releases still need an event.
                let event = event.filter(|kind| *kind != KittyKeyEventType::Press);
                return format_csi_tilde_key(code, mod_bits, event, c1_mode);
            }
        };
        let report_alternates = flags.contains(KittyFlags::REPORT_ALTERNATE_KEYS);
        codes.shifted = codes.shifted.filter(|code| {
            report_alternates && mod_bits & KittyKeys::SHIFT.bits() != 0 && *code != codes.primary
        });
        codes.base = codes
            .base
            .filter(|code| report_alternates && *code != codes.primary);
        format_csi_u(codes, mod_bits, event, text, c1_mode)
    }

    /// Encode a repeat using the current modifiers and text.
    pub(crate) fn repeat(
        mut self,
        input: KittyInput<'_>,
        flags: KittyFlags,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        if let KittyKeyForm::Character(codes) = &mut self.form {
            codes.shifted = shifted_key_code(input.key, input.modifiers);
        }
        let report_text = flags.contains(
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | KittyFlags::REPORT_ASSOCIATED_TEXT,
        );
        self.encode(
            kitty_modifier_bits(input.modifiers, input.lock_keys),
            Some(KittyKeyEventType::Repeat),
            input.text.filter(|_| report_text && self.accepts_text),
            flags,
            c1_mode,
        )
    }

    /// Encode a release with the current modifiers and flags, and no associated
    /// text.
    pub(crate) fn release(
        self,
        modifiers: ModifiersState,
        lock_keys: KittyKeys,
        flags: KittyFlags,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        self.encode(
            kitty_modifier_bits(modifiers, lock_keys),
            Some(KittyKeyEventType::Release),
            None,
            flags,
            c1_mode,
        )
    }
}

#[derive(Clone, Copy)]
struct KittyKeyCodes {
    primary: u32,
    shifted: Option<u32>,
    base: Option<u32>,
}

impl KittyKeyCodes {
    fn new(primary: u32) -> Self {
        Self {
            primary,
            shifted: None,
            base: None,
        }
    }
}

/// Emit the canonical CSI-u form, including optional alternate key codes,
/// event type, and safe associated text.
fn format_csi_u(
    codes: KittyKeyCodes,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    text: Option<&str>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    use std::io::Write as _;

    let mut out = encode_csi_bytes(format_args!("{}", codes.primary), c1_mode);
    if codes.shifted.is_some() || codes.base.is_some() {
        out.push(b':');
        if let Some(shifted) = codes.shifted {
            out.write_fmt(format_args!("{shifted}"))
                .expect("write to Vec is infallible");
        }
        if let Some(base) = codes.base {
            out.write_fmt(format_args!(":{base}"))
                .expect("write to Vec is infallible");
        }
    }

    out.write_fmt(format_args!(";{}", u16::from(mod_bits) + 1))
        .expect("write to Vec is infallible");
    if let Some(event_type) = event_type {
        out.write_fmt(format_args!(":{}", event_type as u8))
            .expect("write to Vec is infallible");
    }

    let mut separator = b';';
    for ch in text
        .into_iter()
        .flat_map(str::chars)
        .filter(|&ch| is_associated_text_codepoint(ch))
    {
        out.push(separator);
        separator = b':';
        out.write_fmt(format_args!("{}", ch as u32))
            .expect("write to Vec is infallible");
    }
    out.push(b'u');
    out
}

fn is_associated_text_codepoint(ch: char) -> bool {
    !matches!(ch as u32, 0x00..=0x1f | 0x7f..=0x9f)
}

/// Encode an IME commit as a synthetic key event under the kitty protocol.
/// Key code 0 is the spec's sentinel for "this wasn't a physical key" -
/// editors read that plus the text param and can treat the string as a
/// single input block instead of N individual keystrokes. Callers should
/// only route through here when `REPORT_ASSOCIATED_TEXT` is set; without it,
/// the bytes go straight to the PTY unchanged.
pub fn kitty_encode_ime_commit(
    text: &str,
    c1_mode: C1Mode,
) -> Vec<u8> {
    format_csi_u(KittyKeyCodes::new(0), 0, None, Some(text), c1_mode)
}

fn kitty_named_identity(
    named: NamedKey,
    location: KeyLocation,
    physical: Option<KittyKeypadKey>,
    produces_text: bool,
    mod_bits: u8,
    flags: KittyFlags,
) -> Option<KittyKeyIdentity> {
    let all_as_escape = flags.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    let disambiguate = all_as_escape || flags.contains(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    let report_events = flags.contains(KittyFlags::REPORT_EVENT_TYPES);
    let numpad_form = kitty_named_numpad_form(named, location, physical).map(|key| match key {
        KittyKeypadForm::CsiU(code) => KittyKeyForm::CsiU(code),
        KittyKeypadForm::Begin => KittyKeyForm::Letter('E'),
    });

    if disambiguate && let Some(form) = numpad_form {
        return Some(KittyKeyIdentity::new(form, false));
    }

    if let Some(cp) = direct_named_code(named) {
        let reset_key = matches!(named, NamedKey::Enter | NamedKey::Tab | NamedKey::Backspace);
        let modified_reset_key = reset_key && mod_bits & !LOCK_MODIFIERS != 0;
        let space_needs_disambiguation =
            named == NamedKey::Space && mod_bits & !(KittyKeys::SHIFT.bits() | LOCK_MODIFIERS) != 0;
        let encode = all_as_escape
            || ((!reset_key || modified_reset_key)
                && ((report_events && !produces_text)
                    || (disambiguate
                        && (named == NamedKey::Escape
                            || space_needs_disambiguation
                            || modified_reset_key))));
        if !encode {
            return None;
        }
        return Some(KittyKeyIdentity::new(KittyKeyForm::CsiU(cp), true));
    }

    let legacy_form = match named {
        NamedKey::ArrowUp => Some(KittyKeyForm::Letter('A')),
        NamedKey::ArrowDown => Some(KittyKeyForm::Letter('B')),
        NamedKey::ArrowRight => Some(KittyKeyForm::Letter('C')),
        NamedKey::ArrowLeft => Some(KittyKeyForm::Letter('D')),
        NamedKey::Home => Some(KittyKeyForm::Letter('H')),
        NamedKey::End => Some(KittyKeyForm::Letter('F')),
        NamedKey::Insert => Some(KittyKeyForm::Tilde(2)),
        NamedKey::Delete => Some(KittyKeyForm::Tilde(3)),
        NamedKey::PageUp => Some(KittyKeyForm::Tilde(5)),
        NamedKey::PageDown => Some(KittyKeyForm::Tilde(6)),
        NamedKey::F1 => Some(KittyKeyForm::Letter('P')),
        NamedKey::F2 => Some(KittyKeyForm::Letter('Q')),
        NamedKey::F3 => Some(KittyKeyForm::Tilde(13)),
        NamedKey::F4 => Some(KittyKeyForm::Letter('S')),
        NamedKey::F5 => Some(KittyKeyForm::Tilde(15)),
        NamedKey::F6
        | NamedKey::F7
        | NamedKey::F8
        | NamedKey::F9
        | NamedKey::F10
        | NamedKey::F11
        | NamedKey::F12 => function_key_tilde_code(named)
            .map(u32::from)
            .map(KittyKeyForm::Tilde),
        _ => None,
    };
    if let Some(form) = legacy_form {
        // Legacy cursor keys and F1-F4 can use SS3 instead of CSI.
        let needs_csi = matches!(form, KittyKeyForm::Letter(_) | KittyKeyForm::Tilde(13));
        return (all_as_escape || report_events || (disambiguate && (mod_bits != 0 || needs_csi)))
            .then_some(KittyKeyIdentity::new(form, false));
    }

    if is_modifier_key(named) && !all_as_escape {
        return None;
    }
    let form = numpad_form.or_else(|| kitty_named_code(named, location).map(KittyKeyForm::CsiU))?;
    (all_as_escape || report_events || disambiguate).then_some(KittyKeyIdentity::new(form, false))
}

fn is_modifier_key(named: NamedKey) -> bool {
    matches!(
        named,
        NamedKey::Alt
            | NamedKey::AltGraph
            | NamedKey::Control
            | NamedKey::Hyper
            | NamedKey::Meta
            | NamedKey::Shift
            | NamedKey::Super
    )
}

fn key_character(key: &Key) -> Option<char> {
    match key {
        Key::Character(text) => text.chars().next(),
        Key::Named(NamedKey::Space) => Some(' '),
        _ => None,
    }
}

fn shifted_key_code(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<u32> {
    if !modifiers.shift_key() {
        return None;
    }
    key_character(key).map(|ch| ch as u32)
}

fn kitty_named_code(
    named: NamedKey,
    location: KeyLocation,
) -> Option<u32> {
    Some(match named {
        NamedKey::CapsLock => 57358,
        NamedKey::ScrollLock => 57359,
        NamedKey::NumLock => 57360,
        NamedKey::PrintScreen => 57361,
        NamedKey::Pause => 57362,
        NamedKey::ContextMenu => 57363,
        NamedKey::F13 => 57376,
        NamedKey::F14 => 57377,
        NamedKey::F15 => 57378,
        NamedKey::F16 => 57379,
        NamedKey::F17 => 57380,
        NamedKey::F18 => 57381,
        NamedKey::F19 => 57382,
        NamedKey::F20 => 57383,
        NamedKey::F21 => 57384,
        NamedKey::F22 => 57385,
        NamedKey::F23 => 57386,
        NamedKey::F24 => 57387,
        NamedKey::F25 => 57388,
        NamedKey::F26 => 57389,
        NamedKey::F27 => 57390,
        NamedKey::F28 => 57391,
        NamedKey::F29 => 57392,
        NamedKey::F30 => 57393,
        NamedKey::F31 => 57394,
        NamedKey::F32 => 57395,
        NamedKey::F33 => 57396,
        NamedKey::F34 => 57397,
        NamedKey::F35 => 57398,
        NamedKey::MediaPlay => 57428,
        NamedKey::MediaPause => 57429,
        NamedKey::MediaPlayPause => 57430,
        NamedKey::MediaStop => 57432,
        NamedKey::MediaFastForward => 57433,
        NamedKey::MediaRewind => 57434,
        NamedKey::MediaTrackNext => 57435,
        NamedKey::MediaTrackPrevious => 57436,
        NamedKey::MediaRecord => 57437,
        NamedKey::AudioVolumeDown => 57438,
        NamedKey::AudioVolumeUp => 57439,
        NamedKey::AudioVolumeMute => 57440,
        NamedKey::Shift => match location {
            KeyLocation::Right => 57447,
            _ => 57441,
        },
        NamedKey::Control => match location {
            KeyLocation::Right => 57448,
            _ => 57442,
        },
        NamedKey::Alt => match location {
            KeyLocation::Right => 57449,
            _ => 57443,
        },
        NamedKey::Super => match location {
            KeyLocation::Right => 57450,
            _ => 57444,
        },
        NamedKey::Hyper => match location {
            KeyLocation::Right => 57451,
            _ => 57445,
        },
        NamedKey::Meta => match location {
            KeyLocation::Right => 57452,
            _ => 57446,
        },
        NamedKey::AltGraph => 57453,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use winit::keyboard::NativeKeyCode;
    use winit::keyboard::SmolStr;

    use super::*;

    fn keyboard_modes(
        kitty: KittyFlags,
        c1: C1Mode,
    ) -> KeyboardModes {
        KeyboardModes {
            legacy: vte_mode41::LegacyKeys::DEFAULT,
            kitty,
            app_cursor_keys: false,
            app_keypad: false,
            c1,
            newline: false,
            vt52: false,
        }
    }

    #[test]
    fn tracked_repeat_omits_associated_text_for_non_text_keys() {
        let modes = keyboard_modes(
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                | KittyFlags::REPORT_EVENT_TYPES
                | KittyFlags::REPORT_ASSOCIATED_TEXT,
            C1Mode::SevenBit,
        );
        let key = Key::Named(NamedKey::F13);
        let press = KittyInput {
            key: &key,
            key_without_modifiers: &key,
            text: Some("a"),
            location: KeyLocation::Standard,
            physical: PhysicalKey::Code(KeyCode::F13),
            modifiers: ModifiersState::empty(),
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        let (bytes, identity) = kitty_encode_press(press, &modes).unwrap();
        assert_eq!(bytes, b"\x1b[57376;1:1u");
        let repeat = KittyInput {
            event_type: KittyKeyEventType::Repeat,
            ..press
        };
        let (bytes, _) = kitty_encode_repeat(repeat, identity, &modes).unwrap();
        assert_eq!(bytes, b"\x1b[57376;1:2u");
        assert!(
            kitty_encode_press(
                press,
                &KeyboardModes {
                    vt52: true,
                    ..modes
                }
            )
            .is_none()
        );
    }
    use crate::ctrl_byte;
    use crate::legacy_encode_named;

    fn char_key(s: &str) -> Key {
        Key::Character(SmolStr::new(s))
    }

    fn encode_named_press(
        named: NamedKey,
        physical: KeyCode,
        modifiers: ModifiersState,
        flags: KittyFlags,
    ) -> Option<Vec<u8>> {
        let key = Key::Named(named);
        encode(
            &key,
            &key,
            PhysicalKey::Code(physical),
            modifiers,
            flags,
            KittyKeyEventType::Press,
        )
    }

    fn encode(
        key: &Key,
        key_without_modifiers: &Key,
        physical: PhysicalKey,
        mods: ModifiersState,
        flags: KittyFlags,
        event_type: KittyKeyEventType,
    ) -> Option<Vec<u8>> {
        let produced_text = match key {
            Key::Character(text) if mods.control_key() => {
                ctrl_byte(text).map(char::from).map(|ch| ch.to_string())
            }
            Key::Character(text) => Some(text.to_string()),
            Key::Named(NamedKey::Space) if mods.control_key() => Some("\0".to_string()),
            Key::Named(NamedKey::Space) => Some(" ".to_string()),
            Key::Named(NamedKey::Enter) => Some("\r".to_string()),
            Key::Named(NamedKey::Tab) => Some("\t".to_string()),
            _ => None,
        };
        kitty_encode_input(
            KittyInput {
                key,
                key_without_modifiers,
                text: produced_text.as_deref(),
                location: KeyLocation::Standard,
                physical,
                modifiers: mods,
                lock_keys: KittyKeys::empty(),
                event_type,
            },
            flags,
            C1Mode::SevenBit,
        )
    }

    #[test]
    fn native_option_text_is_not_a_kitty_alt_shortcut() {
        let base = char_key("a");
        let produced = char_key("å");
        let input = |event_type| KittyInput {
            key: &produced,
            key_without_modifiers: &base,
            text: Some("å"),
            location: KeyLocation::Standard,
            physical: PhysicalKey::Code(KeyCode::KeyA),
            modifiers: ModifiersState::ALT,
            lock_keys: KittyKeys::empty(),
            event_type,
        };
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES;
        let mode = C1Mode::SevenBit;
        for event in [KittyKeyEventType::Press, KittyKeyEventType::Repeat] {
            assert!(
                kitty_encode_input(input(event).with_native_option(&produced), flags, mode)
                    .is_none()
            );
        }
        assert_eq!(
            kitty_encode_input(input(KittyKeyEventType::Press), flags, mode).unwrap(),
            b"\x1b[97;3:1u"
        );
        let all_keys = flags | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        assert_eq!(
            kitty_encode_input(
                input(KittyKeyEventType::Press).with_native_option(&produced),
                all_keys,
                mode,
            )
            .unwrap(),
            b"\x1b[229;1:1u"
        );
        let flags =
            all_keys | KittyFlags::REPORT_ALTERNATE_KEYS | KittyFlags::REPORT_ASSOCIATED_TEXT;
        let (press, identity) = kitty_encode_press(
            input(KittyKeyEventType::Press).with_native_option(&produced),
            &keyboard_modes(flags, mode),
        )
        .unwrap();
        let identity = identity.unwrap();
        assert_eq!(press, b"\x1b[229::97;1:1;229u");
        assert_eq!(
            identity.repeat(
                KittyInput {
                    key: &base,
                    modifiers: ModifiersState::empty(),
                    text: Some("a"),
                    ..input(KittyKeyEventType::Repeat)
                },
                flags,
                mode,
            ),
            b"\x1b[229::97;1:2;97u"
        );
        assert_eq!(
            identity.release(ModifiersState::empty(), KittyKeys::empty(), flags, mode),
            b"\x1b[229::97;1:3u"
        );
    }

    #[test]
    fn recorded_repeat_uses_the_current_shifted_key_without_changing_press_identity() {
        let base = char_key("1");
        let shifted = char_key("!");
        let input = |key, modifiers, event_type| KittyInput {
            key,
            key_without_modifiers: &base,
            text: None,
            location: KeyLocation::Standard,
            physical: PhysicalKey::Code(KeyCode::Digit1),
            modifiers,
            lock_keys: KittyKeys::empty(),
            event_type,
        };
        let flags = KittyFlags::REPORT_EVENT_TYPES
            | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | KittyFlags::REPORT_ALTERNATE_KEYS;
        let mode = C1Mode::SevenBit;
        let (press, identity) = kitty_encode_press(
            input(&base, ModifiersState::empty(), KittyKeyEventType::Press),
            &keyboard_modes(flags, mode),
        )
        .unwrap();
        assert_eq!(press, b"\x1b[49;1:1u");
        let identity = identity.unwrap();
        for (key, modifiers, expected) in [
            (
                &shifted,
                ModifiersState::SHIFT,
                b"\x1b[49:33;2:2u".as_slice(),
            ),
            (&base, ModifiersState::empty(), b"\x1b[49;1:2u".as_slice()),
        ] {
            assert_eq!(
                identity.repeat(
                    input(key, modifiers, KittyKeyEventType::Repeat),
                    flags,
                    mode
                ),
                expected
            );
        }
        assert_eq!(
            identity.release(ModifiersState::empty(), KittyKeys::empty(), flags, mode),
            b"\x1b[49;1:3u"
        );
    }

    #[test]
    fn recorded_key_reports_alternates_using_live_flags() {
        let key = char_key("?");
        let unmodified = char_key("ß");
        let press = KittyInput {
            key: &key,
            key_without_modifiers: &unmodified,
            text: Some("?"),
            location: KeyLocation::Standard,
            physical: PhysicalKey::Code(KeyCode::Minus),
            modifiers: ModifiersState::SHIFT,
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        let repeat_key = char_key("_");
        let repeat = KittyInput {
            key: &repeat_key,
            event_type: KittyKeyEventType::Repeat,
            ..press
        };
        let without = KittyFlags::REPORT_EVENT_TYPES | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        let with = without | KittyFlags::REPORT_ALTERNATE_KEYS;
        let mode = C1Mode::SevenBit;
        for (press_flags, live_flags, expected_repeat, expected_release) in [
            (
                with,
                without,
                b"\x1b[223;2:2u".as_slice(),
                b"\x1b[223;2:3u".as_slice(),
            ),
            (
                without,
                with,
                b"\x1b[223:95:45;2:2u".as_slice(),
                b"\x1b[223:63:45;2:3u".as_slice(),
            ),
        ] {
            let (_, identity) =
                kitty_encode_press(press, &keyboard_modes(press_flags, mode)).unwrap();
            let identity = identity.unwrap();
            assert_eq!(identity.repeat(repeat, live_flags, mode), expected_repeat);
            assert_eq!(
                identity.release(press.modifiers, press.lock_keys, live_flags, mode),
                expected_release
            );
        }
    }

    #[test]
    fn ctrl_letter_without_text_flag() {
        let key = char_key("a");
        let bytes = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::CONTROL,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
            KittyKeyEventType::Press,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1b[97;5u");
    }

    #[test]
    fn ctrl_letter_with_text_flag_omits_control_text() {
        let key = char_key("a");
        let bytes = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::CONTROL,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES
                | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                | KittyFlags::REPORT_ASSOCIATED_TEXT,
            KittyKeyEventType::Press,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1b[97;5u");
    }

    #[test]
    fn shift_a_with_all_as_escape_and_text() {
        // Plain "A" (shift+a) normally emits no CSI u. With REPORT_ALL_KEYS
        // the key code is the unmodified base ("a" = 97), modifier param is
        // 2 (shift = bit 0 + 1), text param carries the actual produced
        // character so apps can distinguish a true "A" from a synth one.
        let key = char_key("A");
        let unmodified = char_key("a");
        let bytes = encode(
            &key,
            &unmodified,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::SHIFT,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES
                | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                | KittyFlags::REPORT_ASSOCIATED_TEXT,
            KittyKeyEventType::Press,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1b[97;2;65u");
    }

    #[test]
    fn plain_text_without_all_as_escape_is_not_encoded() {
        // Just REPORT_ASSOCIATED_TEXT shouldn't force plain text into CSI u;
        // the raw byte path still handles it.
        assert!(
            encode(
                &char_key("a"),
                &char_key("a"),
                PhysicalKey::Code(KeyCode::KeyA),
                ModifiersState::empty(),
                KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_ASSOCIATED_TEXT,
                KittyKeyEventType::Press,
            )
            .is_none()
        );
    }

    #[test]
    fn enter_associated_text_omits_control_code() {
        let bytes = encode(
            &Key::Named(NamedKey::Enter),
            &Key::Named(NamedKey::Enter),
            PhysicalKey::Code(KeyCode::Enter),
            ModifiersState::empty(),
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | KittyFlags::REPORT_ASSOCIATED_TEXT,
            KittyKeyEventType::Press,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1b[13;1u");
    }

    #[test]
    fn escape_with_text_flag_has_no_text_param() {
        // Escape is a control action, not a text-producing key.
        let bytes = encode(
            &Key::Named(NamedKey::Escape),
            &Key::Named(NamedKey::Escape),
            PhysicalKey::Code(KeyCode::Escape),
            ModifiersState::CONTROL,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_ASSOCIATED_TEXT,
            KittyKeyEventType::Press,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x1b[27;5u");
    }

    #[test]
    fn ime_commit_uses_zero_key_and_no_modifiers() {
        // Spec sentinel: key code 0 means "not a physical key". The modifier
        // parameter is offset by one, so no modifiers is 1. Codepoints join
        // with ':'. U+554A is 21834,
        // and U+4E0D is 19981.
        let bytes = kitty_encode_ime_commit("啊不", C1Mode::SevenBit);
        assert_eq!(bytes, b"\x1b[0;1;21834:19981u");
    }

    #[test]
    fn ime_commit_single_codepoint() {
        let bytes = kitty_encode_ime_commit("é", C1Mode::SevenBit);
        // U+00E9 is 233.
        assert_eq!(bytes, b"\x1b[0;1;233u");
    }

    #[test]
    fn kitty_encode_uses_8bit_csi_when_requested() {
        let key = char_key("a");
        let bytes = kitty_encode_input(
            KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: Some("a"),
                location: KeyLocation::Standard,
                physical: PhysicalKey::Code(KeyCode::KeyA),
                modifiers: ModifiersState::CONTROL,
                lock_keys: KittyKeys::empty(),
                event_type: KittyKeyEventType::Press,
            },
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
            C1Mode::EightBit,
        )
        .expect("encoded");
        assert_eq!(bytes, b"\x9b97;5u");
    }

    #[test]
    fn locking_modifiers_are_reported_without_disambiguating_ordinary_text() {
        let key = char_key("A");
        let base = char_key("a");
        let encode = |flags| {
            kitty_encode_input(
                KittyInput {
                    key: &key,
                    key_without_modifiers: &base,
                    text: Some("A"),
                    location: KeyLocation::Standard,
                    physical: PhysicalKey::Code(KeyCode::KeyA),
                    modifiers: ModifiersState::empty(),
                    lock_keys: KittyKeys::CAPS_LOCK | KittyKeys::NUM_LOCK,
                    event_type: KittyKeyEventType::Press,
                },
                flags,
                C1Mode::SevenBit,
            )
        };
        assert!(encode(KittyFlags::DISAMBIGUATE_ESCAPE_CODES).is_none());
        assert_eq!(
            encode(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES).unwrap(),
            b"\x1b[97;193u"
        );
    }

    #[test]
    fn kitty_disambiguation_reports_lock_keys_on_arrows() {
        let key = Key::Named(NamedKey::ArrowUp);
        let encode = |flags, modifiers| {
            kitty_encode_input(
                KittyInput {
                    key: &key,
                    key_without_modifiers: &key,
                    text: None,
                    location: KeyLocation::Standard,
                    physical: PhysicalKey::Code(KeyCode::ArrowUp),
                    modifiers,
                    lock_keys: KittyKeys::CAPS_LOCK,
                    event_type: KittyKeyEventType::Press,
                },
                flags,
                C1Mode::SevenBit,
            )
        };
        assert!(encode(KittyFlags::empty(), ModifiersState::empty()).is_none());
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES;
        assert_eq!(
            encode(flags, ModifiersState::empty()).unwrap(),
            b"\x1b[1;65A"
        );
        assert_eq!(encode(flags, ModifiersState::SHIFT).unwrap(), b"\x1b[1;66A");
    }

    #[test]
    fn repeat_and_release_events_are_encoded() {
        let key = Key::Named(NamedKey::ArrowUp);
        let flags = KittyFlags::REPORT_EVENT_TYPES;
        let repeat = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::ArrowUp),
            ModifiersState::empty(),
            flags,
            KittyKeyEventType::Repeat,
        )
        .expect("repeat encoded");
        let release = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::ArrowUp),
            ModifiersState::empty(),
            flags,
            KittyKeyEventType::Release,
        )
        .expect("release encoded");
        assert_eq!(repeat, b"\x1b[1;1:2A");
        assert_eq!(release, b"\x1b[1;1:3A");
    }

    #[test]
    fn report_events_encodes_non_text_control_character_keys() {
        let key = char_key("a");
        let bytes = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::CONTROL,
            KittyFlags::REPORT_EVENT_TYPES,
            KittyKeyEventType::Repeat,
        )
        .expect("repeat encoded");
        assert_eq!(bytes, b"\x1b[97;5:2u");
    }

    #[test]
    fn disambiguation_uses_csi_and_tilde_presses_omit_the_default_event() {
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES;
        for (named, physical, expected) in [
            (NamedKey::F1, KeyCode::F1, b"\x1b[P".as_slice()),
            (NamedKey::F2, KeyCode::F2, b"\x1b[Q"),
            (NamedKey::F3, KeyCode::F3, b"\x1b[13~"),
            (NamedKey::F4, KeyCode::F4, b"\x1b[S"),
        ] {
            assert_eq!(
                encode_named_press(named, physical, ModifiersState::empty(), flags).as_deref(),
                Some(expected)
            );
        }
        let key = Key::Named(NamedKey::Delete);
        for (event, expected) in [
            (KittyKeyEventType::Press, b"\x1b[3;5~".as_slice()),
            (KittyKeyEventType::Repeat, b"\x1b[3;5:2~"),
            (KittyKeyEventType::Release, b"\x1b[3;5:3~"),
        ] {
            assert_eq!(
                encode(
                    &key,
                    &key,
                    PhysicalKey::Code(KeyCode::Delete),
                    ModifiersState::CONTROL,
                    flags | KittyFlags::REPORT_EVENT_TYPES,
                    event
                )
                .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn enhanced_unmodified_function_keys_use_csi() {
        for (named, physical, expected) in [
            (NamedKey::ArrowUp, KeyCode::ArrowUp, b"\x1b[A"),
            (NamedKey::F1, KeyCode::F1, b"\x1b[P"),
        ] {
            let bytes = encode_named_press(
                named,
                physical,
                ModifiersState::empty(),
                KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            );
            assert_eq!(bytes.as_deref(), Some(expected.as_slice()), "{named:?}");
        }
    }

    #[test]
    fn disambiguated_printable_numpad_digits_are_distinct_from_number_row() {
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES;
        let mode = C1Mode::SevenBit;
        for (digit, numpad, row, code) in [
            ("0", KeyCode::Numpad0, KeyCode::Digit0, 57399),
            ("1", KeyCode::Numpad1, KeyCode::Digit1, 57400),
            ("2", KeyCode::Numpad2, KeyCode::Digit2, 57401),
            ("3", KeyCode::Numpad3, KeyCode::Digit3, 57402),
            ("4", KeyCode::Numpad4, KeyCode::Digit4, 57403),
            ("5", KeyCode::Numpad5, KeyCode::Digit5, 57404),
            ("6", KeyCode::Numpad6, KeyCode::Digit6, 57405),
            ("7", KeyCode::Numpad7, KeyCode::Digit7, 57406),
            ("8", KeyCode::Numpad8, KeyCode::Digit8, 57407),
            ("9", KeyCode::Numpad9, KeyCode::Digit9, 57408),
        ] {
            let key = char_key(digit);
            let input = |physical, event_type| KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: Some(digit),
                location: KeyLocation::Standard,
                physical: PhysicalKey::Code(physical),
                modifiers: ModifiersState::empty(),
                lock_keys: KittyKeys::NUM_LOCK,
                event_type,
            };
            let expected = format!("\x1b[{code};129u");
            for event_type in [KittyKeyEventType::Press, KittyKeyEventType::Repeat] {
                assert_eq!(
                    kitty_encode_input(input(numpad, event_type), flags, mode).as_deref(),
                    Some(expected.as_bytes())
                );
                assert_eq!(
                    kitty_encode_input(input(row, event_type), flags, mode),
                    None
                );
            }
            assert_eq!(
                kitty_encode_input(input(numpad, KittyKeyEventType::Release), flags, mode),
                None
            );
            assert_eq!(
                kitty_encode_input(
                    input(numpad, KittyKeyEventType::Press),
                    KittyFlags::empty(),
                    mode
                ),
                None
            );
        }
    }

    #[test]
    fn printable_numpad_event_types_preserve_identity_and_gate_associated_text() {
        let key = char_key("7");
        let input = |event_type| KittyInput {
            key: &key,
            key_without_modifiers: &key,
            text: Some("7"),
            location: KeyLocation::Numpad,
            physical: PhysicalKey::Code(KeyCode::Numpad7),
            modifiers: ModifiersState::empty(),
            lock_keys: KittyKeys::empty(),
            event_type,
        };
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyFlags::REPORT_EVENT_TYPES
            | KittyFlags::REPORT_ASSOCIATED_TEXT;
        let mode = C1Mode::SevenBit;
        for (flags, expected_press, expected_repeat) in [
            (
                flags,
                b"\x1b[57406;1:1u".as_slice(),
                b"\x1b[57406;1:2u".as_slice(),
            ),
            (
                flags | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
                b"\x1b[57406;1:1;55u".as_slice(),
                b"\x1b[57406;1:2;55u".as_slice(),
            ),
        ] {
            let (press, identity) = kitty_encode_press(
                input(KittyKeyEventType::Press),
                &keyboard_modes(flags, mode),
            )
            .unwrap();
            assert_eq!(press, expected_press);
            assert_eq!(
                kitty_encode_input(input(KittyKeyEventType::Repeat), flags, mode).as_deref(),
                Some(expected_repeat)
            );
            let identity = identity.unwrap();
            assert_eq!(
                identity.repeat(input(KittyKeyEventType::Repeat), flags, mode),
                expected_repeat
            );
            assert_eq!(
                identity.release(ModifiersState::empty(), KittyKeys::NUM_LOCK, flags, mode),
                b"\x1b[57406;129:3u"
            );
        }
    }

    #[test]
    fn printable_numpad_operators_keep_their_identity_for_all_events() {
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES;
        let mode = C1Mode::SevenBit;
        for (text, physical, code) in [
            (".", KeyCode::NumpadDecimal, 57409),
            ("/", KeyCode::NumpadDivide, 57410),
            ("*", KeyCode::NumpadMultiply, 57411),
            ("-", KeyCode::NumpadSubtract, 57412),
            ("+", KeyCode::NumpadAdd, 57413),
            ("=", KeyCode::NumpadEqual, 57415),
            (",", KeyCode::NumpadComma, 57416),
        ] {
            let key = char_key(text);
            let input = |event_type| KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: Some(text),
                location: KeyLocation::Numpad,
                physical: PhysicalKey::Code(physical),
                modifiers: ModifiersState::empty(),
                lock_keys: KittyKeys::empty(),
                event_type,
            };
            assert_eq!(
                kitty_encode_input(
                    input(KittyKeyEventType::Press),
                    KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
                    mode,
                ),
                None
            );
            let (press, identity) = kitty_encode_press(
                input(KittyKeyEventType::Press),
                &keyboard_modes(flags, mode),
            )
            .unwrap();
            let identity = identity.unwrap();
            assert_eq!(press, format!("\x1b[{code};1:1u").as_bytes());
            assert_eq!(
                identity.repeat(input(KittyKeyEventType::Repeat), flags, mode),
                format!("\x1b[{code};1:2u").as_bytes()
            );
            assert_eq!(
                identity.release(ModifiersState::empty(), KittyKeys::empty(), flags, mode),
                format!("\x1b[{code};1:3u").as_bytes()
            );
        }
    }

    #[test]
    fn disambiguated_control_numpad_add_uses_keypad_identity_with_or_without_text() {
        let key = char_key("+");
        for text in [None, Some("+")] {
            let input = KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text,
                location: KeyLocation::Numpad,
                physical: PhysicalKey::Code(KeyCode::NumpadAdd),
                modifiers: ModifiersState::CONTROL,
                lock_keys: KittyKeys::empty(),
                event_type: KittyKeyEventType::Press,
            };
            assert_eq!(
                kitty_encode_input(
                    input,
                    KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
                    C1Mode::SevenBit
                )
                .as_deref(),
                Some(b"\x1b[57413;5u".as_slice())
            );
        }
    }

    #[test]
    fn numpad_enter_without_physical_code_keeps_its_event_identity() {
        let enter = Key::Named(NamedKey::Enter);
        let press = KittyInput {
            key: &enter,
            key_without_modifiers: &enter,
            text: Some("\r"),
            location: KeyLocation::Numpad,
            physical: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
            modifiers: ModifiersState::empty(),
            lock_keys: KittyKeys::empty(),
            event_type: KittyKeyEventType::Press,
        };
        let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES;
        let mode = C1Mode::SevenBit;
        let (bytes, identity) = kitty_encode_press(press, &keyboard_modes(flags, mode)).unwrap();
        assert_eq!(bytes, b"\x1b[57414;1:1u");
        let identity = identity.unwrap();
        let repeat = KittyInput {
            event_type: KittyKeyEventType::Repeat,
            ..press
        };
        assert_eq!(identity.repeat(repeat, flags, mode), b"\x1b[57414;1:2u");
        assert_eq!(
            identity.release(press.modifiers, press.lock_keys, flags, mode),
            b"\x1b[57414;1:3u"
        );
        assert!(
            kitty_encode_input(
                KittyInput {
                    location: KeyLocation::Standard,
                    ..press
                },
                flags,
                mode,
            )
            .is_none()
        );
    }

    #[test]
    fn disambiguated_numpad_navigation_uses_navigation_code() {
        let key = Key::Named(NamedKey::ArrowLeft);
        let bytes = kitty_encode_input(
            KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: None,
                location: KeyLocation::Numpad,
                physical: PhysicalKey::Code(KeyCode::Numpad4),
                modifiers: ModifiersState::empty(),
                lock_keys: KittyKeys::empty(),
                event_type: KittyKeyEventType::Press,
            },
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
            C1Mode::SevenBit,
        )
        .expect("numpad key encoded");
        assert_eq!(bytes, b"\x1b[57417;1u");
    }

    #[test]
    fn kitty_keypad_begin_uses_csi_e_for_named_and_unidentified_keys() {
        let disambiguate = KittyFlags::DISAMBIGUATE_ESCAPE_CODES;
        let report_events = KittyFlags::REPORT_EVENT_TYPES;
        let mode = C1Mode::SevenBit;
        for (key, flags) in [
            (Key::Named(NamedKey::Clear), disambiguate | report_events),
            (
                Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
                disambiguate | report_events,
            ),
            (Key::Named(NamedKey::Clear), report_events),
        ] {
            let input = |event_type, modifiers| KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: None,
                location: KeyLocation::Numpad,
                physical: PhysicalKey::Code(KeyCode::Numpad5),
                modifiers,
                lock_keys: KittyKeys::empty(),
                event_type,
            };
            assert_eq!(
                kitty_encode_input(
                    input(KittyKeyEventType::Press, ModifiersState::empty()),
                    disambiguate,
                    mode,
                )
                .as_deref(),
                Some(b"\x1b[E".as_slice())
            );
            let (press, identity) = kitty_encode_press(
                input(KittyKeyEventType::Press, ModifiersState::SHIFT),
                &keyboard_modes(flags, mode),
            )
            .unwrap();
            let identity = identity.unwrap();
            assert_eq!(press, b"\x1b[1;2:1E");
            assert_eq!(
                identity.repeat(
                    input(KittyKeyEventType::Repeat, ModifiersState::SHIFT),
                    flags,
                    mode,
                ),
                b"\x1b[1;2:2E"
            );
            assert_eq!(
                identity.release(ModifiersState::empty(), KittyKeys::empty(), flags, mode),
                b"\x1b[1;1:3E"
            );
        }
    }

    #[test]
    fn shifted_and_base_layout_alternates_are_encoded() {
        let shifted = char_key("A");
        let unmodified = char_key("a");
        let bytes = encode(
            &shifted,
            &unmodified,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::SHIFT,
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | KittyFlags::REPORT_ALTERNATE_KEYS,
            KittyKeyEventType::Press,
        )
        .expect("shifted alternate encoded");
        assert_eq!(bytes, b"\x1b[97:65;2u");

        let shifted = char_key("?");
        let unmodified = char_key("ß");
        let bytes = encode(
            &shifted,
            &unmodified,
            PhysicalKey::Code(KeyCode::Minus),
            ModifiersState::SHIFT,
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | KittyFlags::REPORT_ALTERNATE_KEYS,
            KittyKeyEventType::Press,
        )
        .expect("layout shift-level alternate encoded");
        assert_eq!(bytes, b"\x1b[223:63:45;2u");

        let cyrillic = char_key("с");
        let bytes = encode(
            &cyrillic,
            &cyrillic,
            PhysicalKey::Code(KeyCode::KeyC),
            ModifiersState::CONTROL,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_ALTERNATE_KEYS,
            KittyKeyEventType::Press,
        )
        .expect("base-layout alternate encoded");
        assert_eq!(bytes, b"\x1b[1089::99;5u");
    }

    #[test]
    fn alt_shift_reports_the_shifted_layout_character() {
        let bytes = encode(
            &char_key("?"),
            &char_key("ß"),
            PhysicalKey::Code(KeyCode::Minus),
            ModifiersState::ALT | ModifiersState::SHIFT,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_ALTERNATE_KEYS,
            KittyKeyEventType::Press,
        )
        .expect("Alt+Shift encoded");
        assert_eq!(bytes, b"\x1b[223:63:45;4u");
    }

    #[test]
    fn text_key_release_requires_all_keys_mode() {
        let key = char_key("a");
        assert!(
            encode(
                &key,
                &key,
                PhysicalKey::Code(KeyCode::KeyA),
                ModifiersState::empty(),
                KittyFlags::REPORT_EVENT_TYPES,
                KittyKeyEventType::Release,
            )
            .is_none()
        );
        let bytes = encode(
            &key,
            &key,
            PhysicalKey::Code(KeyCode::KeyA),
            ModifiersState::empty(),
            KittyFlags::REPORT_EVENT_TYPES | KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            KittyKeyEventType::Release,
        )
        .expect("release encoded");
        assert_eq!(bytes, b"\x1b[97;1:3u");
    }

    #[test]
    fn reported_control_key_release_survives_modifier_release_order() {
        let key = char_key("a");
        let bytes = kitty_encode_input(
            KittyInput {
                key: &key,
                key_without_modifiers: &key,
                text: None,
                location: KeyLocation::Standard,
                physical: PhysicalKey::Code(KeyCode::KeyA),
                modifiers: ModifiersState::empty(),
                lock_keys: KittyKeys::empty(),
                event_type: KittyKeyEventType::Release,
            },
            KittyFlags::REPORT_EVENT_TYPES,
            C1Mode::SevenBit,
        )
        .expect("owned release encoded");
        assert_eq!(bytes, b"\x1b[97;1:3u");
    }

    #[test]
    fn kitty_release_preserves_primary_and_base_codes_but_omits_unheld_shift() {
        let key = char_key("?");
        let unmodified = char_key("ß");
        let flags = KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | KittyFlags::REPORT_EVENT_TYPES
            | KittyFlags::REPORT_ALTERNATE_KEYS
            | KittyFlags::REPORT_ASSOCIATED_TEXT;
        let (press, release) = kitty_encode_press(
            KittyInput {
                key: &key,
                key_without_modifiers: &unmodified,
                text: Some("?"),
                location: KeyLocation::Standard,
                physical: PhysicalKey::Code(KeyCode::Minus),
                modifiers: ModifiersState::SHIFT,
                lock_keys: KittyKeys::empty(),
                event_type: KittyKeyEventType::Press,
            },
            &keyboard_modes(flags, C1Mode::SevenBit),
        )
        .unwrap();
        assert_eq!(press, b"\x1b[223:63:45;2:1;63u");
        assert_eq!(
            release.unwrap().release(
                ModifiersState::empty(),
                KittyKeys::CAPS_LOCK,
                flags,
                C1Mode::SevenBit
            ),
            b"\x1b[223::45;65:3u"
        );
    }

    #[test]
    fn extended_function_key_boundaries_in_legacy_vt52_and_kitty_modes() {
        for (named, physical, unmodified, modified) in [
            (NamedKey::F5, KeyCode::F5, b"\x1b[15~", b"\x1b[15;5~"),
            (NamedKey::F6, KeyCode::F6, b"\x1b[17~", b"\x1b[17;5~"),
            (NamedKey::F12, KeyCode::F12, b"\x1b[24~", b"\x1b[24;5~"),
        ] {
            let kitty_press = |mods| {
                encode_named_press(named, physical, mods, KittyFlags::DISAMBIGUATE_ESCAPE_CODES)
            };
            assert_eq!(kitty_press(ModifiersState::empty()), None);
            assert_eq!(
                kitty_press(ModifiersState::CONTROL).as_deref(),
                Some(modified.as_slice())
            );
            assert_eq!(
                legacy_encode_named(
                    named,
                    ModifiersState::empty(),
                    false,
                    C1Mode::SevenBit,
                    false,
                )
                .as_deref(),
                Some(unmodified.as_slice())
            );
        }

        for (key, expected) in [(NamedKey::F13, b"\x1b[25~"), (NamedKey::F20, b"\x1b[34~")] {
            assert_eq!(
                legacy_encode_named(key, ModifiersState::empty(), false, C1Mode::SevenBit, true)
                    .as_deref(),
                Some(expected.as_slice())
            );
        }

        for key in [NamedKey::F21, NamedKey::F24, NamedKey::F25, NamedKey::F35] {
            for mods in [ModifiersState::empty(), ModifiersState::all()] {
                assert_eq!(
                    legacy_encode_named(key, mods, false, C1Mode::SevenBit, false),
                    None
                );
            }
        }

        for (key, physical, expected) in [
            (NamedKey::F13, KeyCode::F13, b"\x1b[57376;5u"),
            (NamedKey::F20, KeyCode::F20, b"\x1b[57383;5u"),
            (NamedKey::F21, KeyCode::F21, b"\x1b[57384;5u"),
            (NamedKey::F35, KeyCode::F35, b"\x1b[57398;5u"),
        ] {
            let bytes = encode_named_press(
                key,
                physical,
                ModifiersState::CONTROL,
                KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
            );
            assert_eq!(bytes.as_deref(), Some(expected.as_slice()), "{key:?}");
        }
    }

    #[test]
    fn enhanced_f3_keeps_the_kitty_cursor_report_disambiguation() {
        let bytes = encode_named_press(
            NamedKey::F3,
            KeyCode::F3,
            ModifiersState::SHIFT,
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
        );
        assert_eq!(bytes.unwrap(), b"\x1b[13;2~");
    }

    #[test]
    fn kitty_disambiguates_modified_enter_tab_and_backspace() {
        use ModifiersState as M;

        for (named, physical, modifiers, expected) in [
            (
                NamedKey::Enter,
                KeyCode::Enter,
                M::SHIFT,
                b"\x1b[13;2u".as_slice(),
            ),
            (NamedKey::Tab, KeyCode::Tab, M::CONTROL, b"\x1b[9;5u"),
            (
                NamedKey::Backspace,
                KeyCode::Backspace,
                M::ALT,
                b"\x1b[127;3u",
            ),
        ] {
            let press = |mods| {
                encode_named_press(named, physical, mods, KittyFlags::DISAMBIGUATE_ESCAPE_CODES)
            };
            assert_eq!(press(modifiers).as_deref(), Some(expected), "{named:?}");
            assert_eq!(press(M::empty()), None, "{named:?}");
        }
    }
}
