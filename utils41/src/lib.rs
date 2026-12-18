#![forbid(unsafe_code)]

//! The epnonymous "utils" module. This is a grab-bag for small helper functions
//! and types that don't fit anywhere else. Is any project really complete
//! without one of these?

use palette::Srgb;

/// Whether command text can be replayed by the command editor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayEligibility {
    Blank,
    SingleLine,
    Multiline,
    UnsupportedControl,
}

/// Tabs require the same replay support as newlines. Other control characters
/// cannot be replayed, even if the text consists entirely of whitespace.
pub fn replay_eligibility(command: &str) -> ReplayEligibility {
    let mut single_line = true;
    let mut has_text = false;
    for ch in command.chars() {
        match ch {
            '\n' | '\t' => single_line = false,
            ch if ch.is_control() => return ReplayEligibility::UnsupportedControl,
            _ => has_text = has_text || !ch.is_whitespace(),
        }
    }
    match (has_text, single_line) {
        (false, _) => ReplayEligibility::Blank,
        (true, true) => ReplayEligibility::SingleLine,
        (true, false) => ReplayEligibility::Multiline,
    }
}

#[test]
fn replay_eligibility_distinguishes_blank_text_from_unsupported_controls() {
    use ReplayEligibility::*;

    for (text, eligibility) in [
        (" \t\n\u{00a0}", Blank),
        ("écho 世界", SingleLine),
        ("echo\tone", Multiline),
        ("echo\none", Multiline),
        ("echo\n\x1b", UnsupportedControl),
        ("\r", UnsupportedControl),
        ("\u{009b}", UnsupportedControl),
    ] {
        assert_eq!(replay_eligibility(text), eligibility, "text: {text:?}");
    }
}

/// Linear interpolation between two `f32` values.
pub fn lerp(
    start: f32,
    end: f32,
    t: f32,
) -> f32 {
    start + (end - start) * t
}

/// Linear interpolation between two `u8` values, with rounding and clamping.
pub fn lerp_u8(
    start: u8,
    end: u8,
    t: f32,
) -> u8 {
    lerp(start as f32, end as f32, t).round().clamp(0.0, 255.0) as u8
}

pub fn blend_colors(
    a: Srgb<u8>,
    b: Srgb<u8>,
    t: f32,
) -> Srgb<u8> {
    Srgb::new(
        lerp_u8(a.red, b.red, t),
        lerp_u8(a.green, b.green, t),
        lerp_u8(a.blue, b.blue, t),
    )
}
