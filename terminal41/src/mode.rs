//! Named constants for DEC private modes, ANSI modes, and xterm extensions.
//!
//! The canonical representation is typed enums with explicit `u16`
//! discriminants and `TryFrom<u16>` conversion.

macro_rules! terminal_modes {
    ($name:ident { $($mode:ident = $number:literal,)* }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u16)]
        pub enum $name {
            $($mode = $number,)*
        }

        impl TryFrom<u16> for $name {
            type Error = ();

            fn try_from(value: u16) -> Result<Self, Self::Error> {
                match value {
                    $($number => Ok(Self::$mode),)*
                    _ => Err(()),
                }
            }
        }
    };
}

terminal_modes!(PrivateMode {
    Decckm = 1,
    Decanm = 2,
    Deccolm = 3,
    Decsclm = 4,
    Decscnm = 5,
    Decom = 6,
    Decawm = 7,
    Decarm = 8,
    X10Mouse = 9,
    Att610Blink = 12,
    Dectcem = 25,
    AllowDeccolm = 40,
    Decnrcm = 42,
    ReverseWrap = 45,
    AltScreen = 47,
    Decnkm = 66,
    Decbkm = 67,
    Declrmm = 69,
    Decncsm = 95,
    NormalMouse = 1000,
    ButtonEventMouse = 1002,
    AnyEventMouse = 1003,
    FocusReporting = 1004,
    Utf8Mouse = 1005,
    SgrMouse = 1006,
    AlternateScroll = 1007,
    UrxvtMouse = 1015,
    SgrPixelsMouse = 1016,
    NumLock = 1035,
    MetaEscape = 1036,
    AltEscape = 1039,
    ExtendedReverseWrap = 1045,
    AltScreenClear = 1047,
    SaveCursor = 1048,
    AltScreenSave = 1049,
    Decatcum = 114,
    Decatcbm = 115,
    Decbbsm = 116,
    Dececm = 117,
    BracketedPaste = 2004,
    SynchronizedUpdate = 2026,
    Grapheme = 2027,
    ColorSchemeReporting = 2031,
    VisibilityReporting = 2033,
    InBandResize = 2048,
    PasteEvents = 5522,
});

terminal_modes!(AnsiMode {
    Kam = 2,
    Irm = 4,
    Srm = 12,
    Lnm = 20,
});
