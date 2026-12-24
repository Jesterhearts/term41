//! Hex component decoding shared by OSC color formats.

pub fn parse_scaled_hex_component(component: &str) -> Option<u8> {
    let value = parse_hex_component(component)?;
    let max = (1u32 << (component.len() * 4)) - 1;
    Some(((u32::from(value) * 65_535 / max) >> 8) as u8)
}

pub fn parse_high_bits_hex_component(component: &str) -> Option<u8> {
    let value = parse_hex_component(component)?;
    let sixteen_bit = value << (4 * (4 - component.len()));
    Some((sixteen_bit >> 8) as u8)
}

fn parse_hex_component(component: &str) -> Option<u16> {
    if component.is_empty()
        || component.len() > 4
        || !component.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    u16::from_str_radix(component, 16).ok()
}

/// A terminal color that an OSC command can address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorTarget {
    Indexed(u8),
    Foreground,
    Background,
    CursorBackground,
    CursorForeground,
    SelectionForeground,
    SelectionBackground,
    Bell,
    Transparent(usize),
}
