/// A logical key and any text already resolved by the platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key<'a> {
    Character(&'a str),
    Named(NamedKey),
    Unidentified,
    Dead,
}

impl<'a> Key<'a> {
    /// Return the approximate text for a key, when it has a text equivalent.
    pub fn to_text(self) -> Option<&'a str> {
        match self {
            Self::Character(text) => Some(text),
            Self::Named(NamedKey::Enter) => Some("\r"),
            Self::Named(NamedKey::Backspace) => Some("\x08"),
            Self::Named(NamedKey::Tab) => Some("\t"),
            Self::Named(NamedKey::Space) => Some(" "),
            Self::Named(NamedKey::Escape) => Some("\x1b"),
            _ => None,
        }
    }
}

macro_rules! key_values {
    ($(#[$doc:meta])* $name:ident, $winit_key:ident, $unknown:ident, $($key:ident),+ $(,)?) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($key,)+
            $unknown,
        }

        impl $name {
            /// Convert a DOM keyboard key or code name.
            pub fn from_name(name: &str) -> Self {
                match name {
                    $(stringify!($key) => Self::$key,)+
                    _ => Self::$unknown,
                }
            }
        }

        #[cfg(feature = "winit")]
        impl From<winit::keyboard::$winit_key> for $name {
            fn from(key: winit::keyboard::$winit_key) -> Self {
                match key {
                    $(winit::keyboard::$winit_key::$key => Self::$key,)+
                    _ => Self::$unknown,
                }
            }
        }
    };
}

key_values!(
    /// A named logical key used by the terminal keyboard protocols.
    NamedKey,
    NamedKey,
    Other,
    Alt,
    AltGraph,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    Backspace,
    CapsLock,
    Clear,
    ContextMenu,
    Control,
    Delete,
    End,
    Enter,
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    F26,
    F27,
    F28,
    F29,
    F30,
    F31,
    F32,
    F33,
    F34,
    F35,
    Home,
    Hyper,
    Insert,
    MediaFastForward,
    MediaPause,
    MediaPlay,
    MediaPlayPause,
    MediaRecord,
    MediaRewind,
    MediaStop,
    MediaTrackNext,
    MediaTrackPrevious,
    Meta,
    NumLock,
    PageDown,
    PageUp,
    Pause,
    PrintScreen,
    ScrollLock,
    Shift,
    Space,
    Super,
    Tab,
);

key_values!(
    /// A physical position used for layout fallback or keypad encoding.
    PhysicalKey,
    KeyCode,
    Unidentified,
    ArrowDown,
    ArrowUp,
    Backquote,
    Backslash,
    Backspace,
    BracketLeft,
    BracketRight,
    Comma,
    Delete,
    End,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Enter,
    Equal,
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F12,
    F13,
    F20,
    F21,
    F35,
    Home,
    Insert,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Minus,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMultiply,
    NumpadSubtract,
    PageDown,
    PageUp,
    Period,
    Quote,
    Semicolon,
    Slash,
    Tab,
);

/// Location distinguishes keypad keys and the two sides of a keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyLocation {
    #[default]
    Standard,
    Left,
    Right,
    Numpad,
}

bitflags::bitflags! {
    /// Held keyboard modifiers. Lock states travel separately.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Modifiers: u8 {
        const SHIFT = 1 << 0;
        const ALT = 1 << 1;
        const CONTROL = 1 << 2;
        const SUPER = 1 << 3;
    }
}

impl Modifiers {
    pub fn shift_key(self) -> bool {
        self.contains(Self::SHIFT)
    }

    pub fn alt_key(self) -> bool {
        self.contains(Self::ALT)
    }

    pub fn control_key(self) -> bool {
        self.contains(Self::CONTROL)
    }

    pub fn super_key(self) -> bool {
        self.contains(Self::SUPER)
    }
}
