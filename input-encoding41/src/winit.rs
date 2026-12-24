use winit::keyboard;

use crate::Key;
use crate::KeyLocation;
use crate::Modifiers;
use crate::PhysicalKey;

impl<'a> From<&'a keyboard::Key> for Key<'a> {
    fn from(key: &'a keyboard::Key) -> Self {
        match key {
            keyboard::Key::Character(text) => Self::Character(text.as_str()),
            keyboard::Key::Named(named) => Self::Named((*named).into()),
            keyboard::Key::Unidentified(_) => Self::Unidentified,
            keyboard::Key::Dead(_) => Self::Dead,
        }
    }
}

impl From<keyboard::PhysicalKey> for PhysicalKey {
    fn from(key: keyboard::PhysicalKey) -> Self {
        match key {
            keyboard::PhysicalKey::Code(code) => code.into(),
            keyboard::PhysicalKey::Unidentified(_) => Self::Unidentified,
        }
    }
}

impl From<keyboard::KeyLocation> for KeyLocation {
    fn from(location: keyboard::KeyLocation) -> Self {
        match location {
            keyboard::KeyLocation::Standard => Self::Standard,
            keyboard::KeyLocation::Left => Self::Left,
            keyboard::KeyLocation::Right => Self::Right,
            keyboard::KeyLocation::Numpad => Self::Numpad,
        }
    }
}

impl From<keyboard::ModifiersState> for Modifiers {
    fn from(modifiers: keyboard::ModifiersState) -> Self {
        let mut result = Self::empty();
        result.set(Self::SHIFT, modifiers.shift_key());
        result.set(Self::ALT, modifiers.alt_key());
        result.set(Self::CONTROL, modifiers.control_key());
        result.set(Self::SUPER, modifiers.super_key());
        result
    }
}
