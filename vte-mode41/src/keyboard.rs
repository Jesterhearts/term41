use crate::C1Mode;

// Table order is the function-key number, starting with F6.
const UDK_FUNCTION_KEYS: [(u16, &str); 15] = [
    (17, "F6"),
    (18, "F7"),
    (19, "F8"),
    (20, "F9"),
    (21, "F10"),
    (23, "F11"),
    (24, "F12"),
    (25, "F13"),
    (26, "F14"),
    (28, "F15"),
    (29, "F16"),
    (31, "F17"),
    (32, "F18"),
    (33, "F19"),
    (34, "F20"),
];

/// Return the DEC UDK selector for a function-key number from 6 to 20.
pub fn udk_selector(function_key: u8) -> Option<u16> {
    let index = usize::from(function_key.checked_sub(6)?);
    UDK_FUNCTION_KEYS.get(index).map(|&(selector, _)| selector)
}

/// Return the function-key label for a programmable DEC UDK selector.
pub fn udk_selector_label(selector: u16) -> Option<&'static str> {
    UDK_FUNCTION_KEYS
        .iter()
        .find_map(|&(code, label)| (code == selector).then_some(label))
}

/// Active terminal modes that affect keyboard event encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardModes {
    pub legacy: LegacyKeys,
    pub kitty: KittyFlags,
    pub app_cursor_keys: bool,
    pub app_keypad: bool,
    pub c1: C1Mode,
    pub newline: bool,
    pub vt52: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyKeys {
    pub backspace_sends_bs: bool,
    pub num_lock: bool,
    pub meta_escape: bool,
    /// Winit exposes Alt as the traditional Meta key. An explicit Alt
    /// setting overrides that fallback until the terminal resets.
    pub alt_escape: Option<bool>,
    pub modify_other_keys: ModifyOtherKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyOtherKeys {
    Off = 0,
    ExceptLegacy = 1,
    All = 2,
}

impl LegacyKeys {
    pub const DEFAULT: Self = Self {
        backspace_sends_bs: false,
        num_lock: true,
        meta_escape: true,
        alt_escape: None,
        modify_other_keys: ModifyOtherKeys::Off,
    };
}

bitflags::bitflags! {
    /// Modifier bits carried by Kitty keyboard protocol reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct KittyKeys: u8 {
        /// Shift key.
        const SHIFT = 0b0000_0001;
        /// Alt/Meta key.
        const ALT   = 0b0000_0010;
        /// Control key.
        const CTRL  = 0b0000_0100;
        /// Super/Command/Windows key.
        const SUPER = 0b0000_1000;
        /// Caps Lock is active.
        const CAPS_LOCK = 0b0100_0000;
        /// Num Lock is active.
        const NUM_LOCK = 0b1000_0000;
    }
}

bitflags::bitflags! {
    /// Flags advertised by the kitty keyboard protocol. Each bit toggles a
    /// distinct extension; apps OR together what they want.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct KittyFlags: u8 {
        /// Disambiguate keys whose legacy xterm encoding clashes (Ctrl+I vs
        /// Tab, Ctrl+M vs Enter, Esc, Ctrl+letter outside a-z, ...) by emitting
        /// `CSI codepoint ; modifiers u` for the modified form.
        const DISAMBIGUATE_ESCAPE_CODES = 0b0000_0001;
        /// Report key release and repeat as well as press.
        const REPORT_EVENT_TYPES        = 0b0000_0010;
        /// Include the shifted/base layout key codes alongside the primary one.
        const REPORT_ALTERNATE_KEYS     = 0b0000_0100;
        /// Report every key - including pure-text input - as a CSI sequence
        /// instead of the bare codepoint.
        const REPORT_ALL_KEYS_AS_ESCAPE_CODES = 0b0000_1000;
        /// Echo the text the key would produce as extra params.
        const REPORT_ASSOCIATED_TEXT    = 0b0001_0000;
    }
}
