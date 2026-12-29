//! Kitty OSC 66 text sizing.
use std::borrow::Cow;

/// Match the terminal framing limit, including the metadata before the text.
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024;
/// Maximum text length in bytes, before and after lossy UTF-8 decoding.
pub const MAX_TEXT_BYTES: usize = 4096;
const _: () = assert!(MAX_TEXT_BYTES <= u16::MAX as usize);

/// Text geometry relative to the grid, before scaling to pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSize {
    columns_per_cell: u8,
    rows: u8,
    numerator: u8,
    denominator: u8,
    horizontal: Alignment,
    vertical: Alignment,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Alignment {
    #[default]
    Start,
    End,
    Center,
}

impl Alignment {
    fn offset(
        self,
        spare: f32,
    ) -> f32 {
        match self {
            Self::Start => 0.0,
            Self::End => spare,
            Self::Center => spare / 2.0,
        }
    }
}

impl TextSize {
    /// Construct an integral grid size. Panics if either dimension is zero.
    pub const fn integral(
        columns_per_cell: u8,
        rows: u8,
    ) -> Self {
        assert!(columns_per_cell > 0 && rows > 0);
        Self {
            columns_per_cell,
            rows,
            numerator: 1,
            denominator: 1,
            horizontal: Alignment::Start,
            vertical: Alignment::Start,
        }
    }

    pub fn columns_per_cell(self) -> u8 {
        self.columns_per_cell
    }

    pub fn rows(self) -> u8 {
        self.rows
    }

    fn fraction(self) -> f32 {
        f32::from(self.numerator) / f32::from(self.denominator)
    }

    /// Horizontal offset in grid cells and scale relative to the base font.
    pub fn horizontal_layout(
        self,
        columns: usize,
    ) -> (f32, f32) {
        let fraction = self.fraction();
        (
            self.horizontal.offset(columns as f32 * (1.0 - fraction)),
            f32::from(self.columns_per_cell) * fraction,
        )
    }

    /// Vertical offset in grid rows and scale relative to the base font.
    pub fn vertical_layout(
        self,
        row_offset: u8,
    ) -> (f32, f32) {
        let height = f32::from(self.rows);
        let scale = height * self.fraction();
        (
            self.vertical.offset(height - scale) - f32::from(row_offset),
            scale,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SizedText<'a> {
    pub size: TextSize,
    pub width: u8,
    pub text: Cow<'a, str>,
}

/// Parse a complete OSC payload including `66;`, without its terminator.
pub fn parse(payload: &[u8]) -> Option<SizedText<'_>> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return None;
    }
    let args = payload.strip_prefix(b"66;")?;
    let separator = args.iter().position(|&byte| byte == b';')?;
    let text = &args[separator + 1..];
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return None;
    }
    let metadata = std::str::from_utf8(&args[..separator]).ok()?;
    let (mut scale, mut width, mut n, mut d) = (1, 0, 0, 0);
    let (mut horizontal, mut vertical) = (Alignment::Start, Alignment::Start);
    for field in metadata.split(':').filter(|field| !field.is_empty()) {
        let (key, value) = field.split_once('=')?;
        match key {
            "s" => scale = number(value, 1, 7)?,
            "w" => width = number(value, 0, 7)?,
            "n" => n = number(value, 0, 15)?,
            "d" => d = number(value, 0, 15)?,
            "h" => horizontal = alignment(value)?,
            "v" => vertical = alignment(value)?,
            _ => {}
        }
    }
    if d != 0 && n >= d {
        return None;
    }
    let mut size = TextSize::integral(scale, scale);
    if n != 0 && d != 0 {
        size.numerator = n;
        size.denominator = d;
        size.horizontal = horizontal;
        size.vertical = vertical;
    }
    let text = String::from_utf8_lossy(text);
    if text.len() > MAX_TEXT_BYTES {
        return None;
    }
    let text = if text.chars().any(invalid_text_char) {
        Cow::Owned(text.chars().filter(|&ch| !invalid_text_char(ch)).collect())
    } else {
        text
    };
    (!text.is_empty()).then_some(SizedText { size, width, text })
}

fn invalid_text_char(ch: char) -> bool {
    let code = ch as u32;
    ch.is_control() || (0xfdd0..=0xfdef).contains(&code) || code & 0xffff >= 0xfffe
}

fn number(
    value: &str,
    min: u8,
    max: u8,
) -> Option<u8> {
    let number = value.parse().ok()?;
    (min..=max).contains(&number).then_some(number)
}

fn alignment(value: &str) -> Option<Alignment> {
    match value {
        "0" => Some(Alignment::Start),
        "1" => Some(Alignment::End),
        "2" => Some(Alignment::Center),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic]
    fn zero_height_is_invalid() {
        TextSize::integral(1, 0);
    }

    #[test]
    fn validates_geometry_and_filters_controls() {
        let command = parse(b"66;s=2:w=3:n=1:d=2:h=2;A\nB").unwrap();
        assert_eq!(command.size.horizontal_layout(6), (1.5, 1.0));
        assert_eq!(command.width, 3);
        assert_eq!(command.text, "AB");
        assert!(parse(b"66;n=2:d=2;x").is_none());
        assert!(parse(b"66;s=8;x").is_none());
    }

    #[test]
    fn bounds_both_metadata_and_text() {
        let mut payload = format!("66;{};x", ":".repeat(MAX_PAYLOAD_BYTES - 5));
        assert!(parse(payload.as_bytes()).is_some());
        payload.push('x');
        assert!(parse(payload.as_bytes()).is_none());
        let mut text = format!("66;;{}", "x".repeat(MAX_TEXT_BYTES));
        assert!(parse(text.as_bytes()).is_some());
        text.push('x');
        assert!(parse(text.as_bytes()).is_none());
    }

    #[test]
    fn bounds_lossy_text_in_both_width_modes() {
        let replacements = MAX_TEXT_BYTES / 3;
        let expected = format!("{}x", "\u{fffd}".repeat(replacements));
        assert_eq!(expected.len(), MAX_TEXT_BYTES);

        for (width, prefix) in [(0, b"66;w=0;"), (3, b"66;w=3;")] {
            let mut payload = prefix.to_vec();
            payload.extend(std::iter::repeat_n(0xff, replacements));
            payload.push(b'x');
            let command = parse(&payload).unwrap();
            assert_eq!(command.width, width);
            assert_eq!(command.text, expected);

            payload.push(b'x');
            assert!(parse(&payload).is_none(), "width {width}");
        }
    }
}
