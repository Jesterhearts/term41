use terminal41::C1Mode;
use terminal41::KittyFlags;
use terminal41::KittyKeys;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

pub(crate) fn ctrl_byte(c: &str) -> Option<u8> {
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

pub(crate) fn latin_shortcut_letter(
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
    char::from_u32(kitty_base_layout_code(physical)?).filter(char::is_ascii_alphabetic)
}

const LOCK_MODIFIERS: u8 = KittyKeys::CAPS_LOCK.bits() | KittyKeys::NUM_LOCK.bits();

fn kitty_modifier_bits(
    mods: ModifiersState,
    lock_keys: KittyKeys,
) -> u8 {
    let mut b = lock_keys.bits() & LOCK_MODIFIERS;
    if mods.shift_key() {
        b |= KittyKeys::SHIFT.bits();
    }
    if mods.alt_key() {
        b |= KittyKeys::ALT.bits();
    }
    if mods.control_key() {
        b |= KittyKeys::CTRL.bits();
    }
    if mods.super_key() {
        b |= KittyKeys::SUPER.bits();
    }
    b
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KittyKeyEventType {
    Press = 1,
    Repeat = 2,
    Release = 3,
}

pub(crate) struct KittyInput<'a> {
    pub(crate) key: &'a Key,
    pub(crate) key_without_modifiers: &'a Key,
    pub(crate) text: Option<&'a str>,
    pub(crate) location: KeyLocation,
    pub(crate) physical: PhysicalKey,
    pub(crate) modifiers: ModifiersState,
    pub(crate) lock_keys: KittyKeys,
    pub(crate) event_type: KittyKeyEventType,
}

impl<'a> KittyInput<'a> {
    pub(crate) fn with_native_option(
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

pub(crate) fn kitty_encode_input(
    input: KittyInput<'_>,
    flags: KittyFlags,
    c1_mode: C1Mode,
) -> Option<Vec<u8>> {
    kitty_encode_event(input, flags, c1_mode).map(|(bytes, _)| bytes)
}

pub(crate) fn kitty_encode_press(
    input: KittyInput<'_>,
    flags: KittyFlags,
    c1_mode: C1Mode,
) -> Option<(Vec<u8>, Option<KittyKeyIdentity>)> {
    let (bytes, identity) = kitty_encode_event(input, flags, c1_mode)?;
    Some((
        bytes,
        flags
            .contains(KittyFlags::REPORT_EVENT_TYPES)
            .then_some(identity),
    ))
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

    let mod_bits = kitty_modifier_bits(input.modifiers, input.lock_keys);
    let all_as_escape = flags.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    let disambiguate = all_as_escape || flags.contains(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    let report_events = flags.contains(KittyFlags::REPORT_EVENT_TYPES);
    let report_alternates = flags.contains(KittyFlags::REPORT_ALTERNATE_KEYS);
    let report_text = all_as_escape
        && flags.contains(KittyFlags::REPORT_ASSOCIATED_TEXT)
        && input.event_type != KittyKeyEventType::Release;
    let produces_text = input
        .text
        .is_some_and(|text| text.chars().any(is_associated_text_codepoint));

    let (identity, accepts_text) = match input.key {
        Key::Character(text) => {
            if disambiguate
                && let Some(code) = kitty_numpad_physical_code(input.physical)
                && (all_as_escape
                    || report_events
                    || !produces_text
                    || matches!(code, 57399..=57408))
            {
                (KittyKeyIdentity::csi_u(code), true)
            } else {
                let has_non_shift_modifier =
                    mod_bits & !(KittyKeys::SHIFT.bits() | LOCK_MODIFIERS) != 0;
                if !(all_as_escape
                    || disambiguate && has_non_shift_modifier
                    || report_events && !produces_text)
                {
                    return None;
                }

                let primary = key_character(input.key_without_modifiers)
                    .and_then(|ch| ch.to_lowercase().next())
                    .or_else(|| text.to_lowercase().chars().next())?
                    as u32;
                let shifted = report_alternates
                    .then(|| shifted_key_code(input.key, input.modifiers))
                    .flatten()
                    .filter(|code| *code != primary);
                let base = report_alternates
                    .then(|| kitty_base_layout_code(input.physical))
                    .flatten()
                    .filter(|code| *code != primary);
                (
                    KittyKeyIdentity(KittyKeyForm::Character(KittyKeyCodes {
                        primary,
                        shifted,
                        base,
                    })),
                    true,
                )
            }
        }
        Key::Named(named) => kitty_named_identity(
            *named,
            input.location,
            input.physical,
            produces_text,
            mod_bits,
            flags,
        )?,
        Key::Unidentified(_)
            if disambiguate && input.physical == PhysicalKey::Code(KeyCode::Numpad5) =>
        {
            (KittyKeyIdentity(KittyKeyForm::Letter('E')), false)
        }
        _ => return None,
    };
    let text = if report_text && accepts_text {
        input.text
    } else {
        None
    };
    Some((
        identity.encode(
            mod_bits,
            report_events.then_some(input.event_type),
            text,
            c1_mode,
        ),
        identity,
    ))
}

#[derive(Clone, Copy)]
pub(crate) struct KittyKeyIdentity(KittyKeyForm);

#[derive(Clone, Copy)]
enum KittyKeyForm {
    Character(KittyKeyCodes),
    CsiU(u32),
    Letter(char),
    Tilde(u32),
}

impl KittyKeyIdentity {
    fn csi_u(code: u32) -> Self {
        Self(KittyKeyForm::CsiU(code))
    }

    fn encode(
        self,
        mod_bits: u8,
        event: Option<KittyKeyEventType>,
        text: Option<&str>,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        let mut codes = match self.0 {
            KittyKeyForm::Character(codes) => codes,
            KittyKeyForm::CsiU(code) => KittyKeyCodes::new(code),
            KittyKeyForm::Letter(action) if mod_bits == 0 && event.is_none() => {
                return encode_csi_bytes(format_args!("{action}"), c1_mode);
            }
            KittyKeyForm::Letter(action) => {
                return format_legacy_function_key(1, mod_bits, event, action, c1_mode);
            }
            KittyKeyForm::Tilde(code) => {
                return format_legacy_tilde_key(code, mod_bits, event, c1_mode);
            }
        };
        if mod_bits & KittyKeys::SHIFT.bits() == 0 {
            codes.shifted = None;
        }
        format_csi_u(codes, mod_bits, event, text, c1_mode)
    }

    pub(crate) fn repeat(
        mut self,
        input: KittyInput<'_>,
        flags: KittyFlags,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        if let KittyKeyForm::Character(codes) = &mut self.0 {
            codes.shifted = flags
                .contains(KittyFlags::REPORT_ALTERNATE_KEYS)
                .then(|| shifted_key_code(input.key, input.modifiers))
                .flatten()
                .filter(|code| *code != codes.primary);
        }
        let report_text = flags.contains(
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | KittyFlags::REPORT_ASSOCIATED_TEXT,
        );
        self.encode(
            kitty_modifier_bits(input.modifiers, input.lock_keys),
            Some(KittyKeyEventType::Repeat),
            input.text.filter(|_| report_text),
            c1_mode,
        )
    }

    pub(crate) fn release(
        self,
        modifiers: ModifiersState,
        lock_keys: KittyKeys,
        c1_mode: C1Mode,
    ) -> Vec<u8> {
        self.encode(
            kitty_modifier_bits(modifiers, lock_keys),
            Some(KittyKeyEventType::Release),
            None,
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

    let safe_text = text.filter(|text| text.chars().any(is_associated_text_codepoint));
    if let Some(text) = safe_text {
        out.push(b';');
        let mut first = true;
        for ch in text.chars().filter(|ch| is_associated_text_codepoint(*ch)) {
            if !first {
                out.push(b':');
            }
            first = false;
            out.write_fmt(format_args!("{}", ch as u32))
                .expect("write to Vec is infallible");
        }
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
pub(crate) fn kitty_encode_ime_commit(
    text: &str,
    c1_mode: C1Mode,
) -> Vec<u8> {
    format_csi_u(KittyKeyCodes::new(0), 0, None, Some(text), c1_mode)
}

fn kitty_named_identity(
    named: NamedKey,
    location: KeyLocation,
    physical: PhysicalKey,
    produces_text: bool,
    mod_bits: u8,
    flags: KittyFlags,
) -> Option<(KittyKeyIdentity, bool)> {
    let all_as_escape = flags.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    let disambiguate = all_as_escape || flags.contains(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    let report_events = flags.contains(KittyFlags::REPORT_EVENT_TYPES);
    let numpad_form = kitty_named_numpad_form(named, location, physical);

    if disambiguate && let Some(form) = numpad_form {
        return Some((KittyKeyIdentity(form), false));
    }

    let direct_code = match named {
        NamedKey::Enter => Some(13u32),
        NamedKey::Tab => Some(9),
        NamedKey::Backspace => Some(127),
        NamedKey::Escape => Some(27),
        NamedKey::Space => Some(32),
        _ => None,
    };
    if let Some(cp) = direct_code {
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
        return Some((KittyKeyIdentity::csi_u(cp), true));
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
        return (all_as_escape || report_events || (disambiguate && mod_bits != 0))
            .then_some((KittyKeyIdentity(form), false));
    }

    if is_modifier_key(named) && !all_as_escape {
        return None;
    }
    let form = numpad_form.or_else(|| kitty_named_code(named, location).map(KittyKeyForm::CsiU))?;
    (all_as_escape || report_events || disambiguate).then_some((KittyKeyIdentity(form), false))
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

fn format_legacy_function_key(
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

fn format_legacy_tilde_key(
    code: u32,
    mod_bits: u8,
    event_type: Option<KittyKeyEventType>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    if mod_bits == 0 && event_type.is_none() {
        return encode_csi_bytes(format_args!("{code}~"), c1_mode);
    }
    format_legacy_function_key(code, mod_bits, event_type, '~', c1_mode)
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

fn kitty_base_layout_code(physical: PhysicalKey) -> Option<u32> {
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

fn kitty_named_numpad_form(
    named: NamedKey,
    location: KeyLocation,
    physical: PhysicalKey,
) -> Option<KittyKeyForm> {
    let physical_code = kitty_numpad_physical_code(physical);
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
        NamedKey::Clear => return Some(KittyKeyForm::Letter('E')),
        _ => physical_code?,
    };
    Some(KittyKeyForm::CsiU(code))
}

fn kitty_numpad_physical_code(physical: PhysicalKey) -> Option<u32> {
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    Some(match code {
        KeyCode::Numpad0 => 57399,
        KeyCode::Numpad1 => 57400,
        KeyCode::Numpad2 => 57401,
        KeyCode::Numpad3 => 57402,
        KeyCode::Numpad4 => 57403,
        KeyCode::Numpad5 => 57404,
        KeyCode::Numpad6 => 57405,
        KeyCode::Numpad7 => 57406,
        KeyCode::Numpad8 => 57407,
        KeyCode::Numpad9 => 57408,
        KeyCode::NumpadDecimal => 57409,
        KeyCode::NumpadDivide => 57410,
        KeyCode::NumpadMultiply => 57411,
        KeyCode::NumpadSubtract => 57412,
        KeyCode::NumpadAdd => 57413,
        KeyCode::NumpadEnter => 57414,
        KeyCode::NumpadEqual => 57415,
        KeyCode::NumpadComma => 57416,
        _ => return None,
    })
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

/// Encode a named key for legacy (non-Kitty) mode, using xterm-style
/// modifier encoding. Plain keys use standard VT/xterm sequences;
/// modified keys use the `CSI 1;mod X` (arrows/Home/End) or
/// `CSI code;mod ~` (F-keys/Ins/Del/PgUp/PgDn) format where
/// mod = 1 + Shift(1) + Alt(2) + Ctrl(4).
pub(crate) fn legacy_encode_named(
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
pub(crate) fn function_key_tilde_code(key: NamedKey) -> Option<u16> {
    Some(match key {
        NamedKey::F6 => 17,
        NamedKey::F7 => 18,
        NamedKey::F8 => 19,
        NamedKey::F9 => 20,
        NamedKey::F10 => 21,
        NamedKey::F11 => 23,
        NamedKey::F12 => 24,
        NamedKey::F13 => 25,
        NamedKey::F14 => 26,
        NamedKey::F15 => 28,
        NamedKey::F16 => 29,
        NamedKey::F17 => 31,
        NamedKey::F18 => 32,
        NamedKey::F19 => 33,
        NamedKey::F20 => 34,
        _ => return None,
    })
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

fn application_keypad_final(code: KeyCode) -> Option<char> {
    Some(match code {
        KeyCode::Numpad0 => 'p',
        KeyCode::Numpad1 => 'q',
        KeyCode::Numpad2 => 'r',
        KeyCode::Numpad3 => 's',
        KeyCode::Numpad4 => 't',
        KeyCode::Numpad5 => 'u',
        KeyCode::Numpad6 => 'v',
        KeyCode::Numpad7 => 'w',
        KeyCode::Numpad8 => 'x',
        KeyCode::Numpad9 => 'y',
        KeyCode::NumpadDecimal => 'n',
        KeyCode::NumpadComma => 'l',
        KeyCode::NumpadDivide => 'o',
        KeyCode::NumpadMultiply => 'j',
        KeyCode::NumpadSubtract => 'm',
        KeyCode::NumpadAdd => 'k',
        KeyCode::NumpadEnter => 'M',
        KeyCode::NumpadEqual => 'X',
        _ => return None,
    })
}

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

    let code = match physical {
        PhysicalKey::Code(code) => code,
        _ if location == KeyLocation::Numpad && *key == Key::Named(NamedKey::Enter) => {
            KeyCode::NumpadEnter
        }
        _ => return None,
    };
    let final_byte = application_keypad_final(code)?;
    if app_keypad
        && (!num_lock
            || code == KeyCode::NumpadEnter
            || vt52_mode && !matches!(key, Key::Character(_)))
    {
        return Some(if vt52_mode {
            vec![0x1b, b'?', final_byte as u8]
        } else {
            encode_ss3_bytes(final_byte, c1_mode)
        });
    }

    let text = match key {
        Key::Character(text) => text.as_str(),
        _ if vt52_mode || code == KeyCode::NumpadEnter => "",
        _ => return None,
    };
    Some(numeric_keypad_bytes(code, text))
}

fn numeric_keypad_bytes(
    code: KeyCode,
    text: &str,
) -> Vec<u8> {
    match code {
        KeyCode::Numpad0 => b"0".to_vec(),
        KeyCode::Numpad1 => b"1".to_vec(),
        KeyCode::Numpad2 => b"2".to_vec(),
        KeyCode::Numpad3 => b"3".to_vec(),
        KeyCode::Numpad4 => b"4".to_vec(),
        KeyCode::Numpad5 => b"5".to_vec(),
        KeyCode::Numpad6 => b"6".to_vec(),
        KeyCode::Numpad7 => b"7".to_vec(),
        KeyCode::Numpad8 => b"8".to_vec(),
        KeyCode::Numpad9 => b"9".to_vec(),
        KeyCode::NumpadDecimal | KeyCode::NumpadComma
            if text.chars().count() == 1
                && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace()) =>
        {
            text.as_bytes().to_vec()
        }
        KeyCode::NumpadDecimal => b".".to_vec(),
        KeyCode::NumpadComma => b",".to_vec(),
        KeyCode::NumpadDivide => b"/".to_vec(),
        KeyCode::NumpadMultiply => b"*".to_vec(),
        KeyCode::NumpadSubtract => b"-".to_vec(),
        KeyCode::NumpadAdd => b"+".to_vec(),
        KeyCode::NumpadEnter => b"\r".to_vec(),
        KeyCode::NumpadEqual => b"=".to_vec(),
        _ => text.as_bytes().to_vec(),
    }
}

/// Compute the xterm modifier parameter: 1 + (shift | alt | ctrl).
/// Returns 0 when no modifiers are held, meaning the plain (unmodified)
/// sequence should be used.
fn legacy_modifier_param(mods: ModifiersState) -> u8 {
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
mod kitty_encode_tests {
    use winit::keyboard::Key;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::NamedKey;
    use winit::keyboard::SmolStr;

    use super::*;

    fn char_key(s: &str) -> Key {
        Key::Character(SmolStr::new(s))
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
            flags,
            mode,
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
            identity.release(ModifiersState::empty(), KittyKeys::empty(), mode),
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
            flags,
            mode,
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
            identity.release(ModifiersState::empty(), KittyKeys::empty(), mode),
            b"\x1b[49;1:3u"
        );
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
        // with ':'. 啊 = U+554A (0x554A = 21834),
        // 不 = U+4E0D (0x4E0D = 19981).
        let bytes = kitty_encode_ime_commit("啊不", C1Mode::SevenBit);
        assert_eq!(bytes, b"\x1b[0;1;21834:19981u");
    }

    #[test]
    fn ime_commit_single_codepoint() {
        let bytes = kitty_encode_ime_commit("é", C1Mode::SevenBit);
        // é = U+00E9 = 233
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
    fn enhanced_unmodified_function_keys_use_csi() {
        let arrow = Key::Named(NamedKey::ArrowUp);
        let bytes = encode(
            &arrow,
            &arrow,
            PhysicalKey::Code(KeyCode::ArrowUp),
            ModifiersState::empty(),
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            KittyKeyEventType::Press,
        )
        .expect("arrow encoded");
        assert_eq!(bytes, b"\x1b[A");

        let f1 = Key::Named(NamedKey::F1);
        let bytes = encode(
            &f1,
            &f1,
            PhysicalKey::Code(KeyCode::F1),
            ModifiersState::empty(),
            KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            KittyKeyEventType::Press,
        )
        .expect("F1 encoded");
        assert_eq!(bytes, b"\x1b[P");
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
            let (press, identity) =
                kitty_encode_press(input(KittyKeyEventType::Press), flags, mode).unwrap();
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
                identity.release(ModifiersState::empty(), KittyKeys::NUM_LOCK, mode),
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
            let (press, identity) =
                kitty_encode_press(input(KittyKeyEventType::Press), flags, mode).unwrap();
            let identity = identity.unwrap();
            assert_eq!(press, format!("\x1b[{code};1:1u").as_bytes());
            assert_eq!(
                identity.repeat(input(KittyKeyEventType::Repeat), flags, mode),
                format!("\x1b[{code};1:2u").as_bytes()
            );
            assert_eq!(
                identity.release(ModifiersState::empty(), KittyKeys::empty(), mode),
                format!("\x1b[{code};1:3u").as_bytes()
            );
        }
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
                flags,
                mode,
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
                identity.release(ModifiersState::empty(), KittyKeys::empty(), mode),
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
            flags,
            C1Mode::SevenBit,
        )
        .unwrap();
        assert_eq!(press, b"\x1b[223:63:45;2:1;63u");
        assert_eq!(
            release.unwrap().release(
                ModifiersState::empty(),
                KittyKeys::CAPS_LOCK,
                C1Mode::SevenBit
            ),
            b"\x1b[223::45;65:3u"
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
    fn extended_function_key_boundaries_in_legacy_vt52_and_kitty_modes() {
        for (named, physical, unmodified, modified) in [
            (NamedKey::F5, KeyCode::F5, b"\x1b[15~", b"\x1b[15;5~"),
            (NamedKey::F6, KeyCode::F6, b"\x1b[17~", b"\x1b[17;5~"),
            (NamedKey::F12, KeyCode::F12, b"\x1b[24~", b"\x1b[24;5~"),
        ] {
            let key = Key::Named(named);
            let kitty_press = |mods| {
                encode(
                    &key,
                    &key,
                    PhysicalKey::Code(physical),
                    mods,
                    KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
                    KittyKeyEventType::Press,
                )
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
            let key = Key::Named(key);
            assert_eq!(
                encode(
                    &key,
                    &key,
                    PhysicalKey::Code(physical),
                    ModifiersState::CONTROL,
                    KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
                    KittyKeyEventType::Press,
                )
                .as_deref(),
                Some(expected.as_slice())
            );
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
            for app_cursor in [false, true] {
                assert_eq!(
                    legacy_encode_named(
                        NamedKey::F3,
                        modifiers,
                        app_cursor,
                        C1Mode::SevenBit,
                        false
                    )
                    .unwrap(),
                    sequence
                );
                let mut eight_bit = vec![if modifiers.is_empty() { 0x8f } else { 0x9b }];
                eight_bit.extend_from_slice(&sequence[2..]);
                assert_eq!(
                    legacy_encode_named(
                        NamedKey::F3,
                        modifiers,
                        app_cursor,
                        C1Mode::EightBit,
                        false
                    )
                    .unwrap(),
                    eight_bit
                );
            }
        }
    }

    #[test]
    fn enhanced_f3_keeps_the_kitty_cursor_report_disambiguation() {
        let f3 = Key::Named(NamedKey::F3);
        assert_eq!(
            encode(
                &f3,
                &f3,
                PhysicalKey::Code(KeyCode::F3),
                ModifiersState::SHIFT,
                KittyFlags::DISAMBIGUATE_ESCAPE_CODES,
                KittyKeyEventType::Press,
            )
            .unwrap(),
            b"\x1b[13;2~"
        );
    }

    #[test]
    fn legacy_modified_direct_keys_follow_kitty_compatibility_table() {
        assert_eq!(
            legacy_encode_named(
                NamedKey::Enter,
                ModifiersState::ALT | ModifiersState::SHIFT,
                false,
                C1Mode::SevenBit,
                false,
            ),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            legacy_encode_named(
                NamedKey::Backspace,
                ModifiersState::CONTROL,
                false,
                C1Mode::SevenBit,
                false,
            ),
            Some(b"\x08".to_vec())
        );
        assert_eq!(
            legacy_encode_named(
                NamedKey::Tab,
                ModifiersState::ALT | ModifiersState::SHIFT,
                false,
                C1Mode::SevenBit,
                false,
            ),
            Some(b"\x1b\x1b[Z".to_vec())
        );
    }

    #[test]
    fn kitty_disambiguates_modified_enter_tab_and_backspace() {
        for (named, physical, modifiers, expected) in [
            (
                NamedKey::Enter,
                KeyCode::Enter,
                ModifiersState::SHIFT,
                b"\x1b[13;2u".as_slice(),
            ),
            (
                NamedKey::Tab,
                KeyCode::Tab,
                ModifiersState::CONTROL,
                b"\x1b[9;5u".as_slice(),
            ),
            (
                NamedKey::Backspace,
                KeyCode::Backspace,
                ModifiersState::ALT,
                b"\x1b[127;3u".as_slice(),
            ),
        ] {
            let key = Key::Named(named);
            let flags = KittyFlags::DISAMBIGUATE_ESCAPE_CODES;
            assert_eq!(
                encode(
                    &key,
                    &key,
                    PhysicalKey::Code(physical),
                    modifiers,
                    flags,
                    KittyKeyEventType::Press
                )
                .as_deref(),
                Some(expected)
            );
            assert_eq!(
                encode(
                    &key,
                    &key,
                    PhysicalKey::Code(physical),
                    ModifiersState::empty(),
                    flags,
                    KittyKeyEventType::Press
                ),
                None
            );
        }
    }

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
            &char_key("7"),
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
    fn legacy_numeric_keypad_uses_physical_numpad_digit_even_if_logical_key_varies() {
        let bytes = legacy_encode_keypad(
            &char_key("Home"),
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
