use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Deserializer;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde::de::value::MapAccessDeserializer;
use utils41::blend_colors;

use crate::palette_crate::Srgb;

const EXTENDED_COLOR_COUNT: usize = 240;
const EXTENDED_COLOR_START: u8 = 16;

pub const fn default_fg() -> Srgb<u8> {
    Srgb::new(204, 204, 204)
}

pub const fn default_bg() -> Srgb<u8> {
    Srgb::new(0, 0, 0)
}

/// Runtime color palette. Stores the 16 ANSI colors, default fg/bg,
/// cursor colors, and selection colors. Built from the `[colors]` config
/// section (Rio palette format), falling back to the hardcoded defaults
/// for any value not overridden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorPalette {
    /// Default foreground (SGR 39 / row clear).
    pub fg: Srgb<u8>,
    /// Default background (SGR 49 / row clear / wallpaper transparency).
    pub bg: Srgb<u8>,
    /// Configured status foreground. `None` follows the active foreground.
    pub status_line_fg_override: Option<Srgb<u8>>,
    /// Configured status background. `None` uses the active color blend.
    pub status_line_bg_override: Option<Srgb<u8>>,
    /// Cursor color. `None` = use cell foreground (current behavior).
    pub cursor: Option<Srgb<u8>>,
    /// Text color used under a block cursor. `None` = invert against the
    /// cell background (current behavior).
    pub cursor_text: Option<Srgb<u8>>,
    /// Selection background. `None` = invert (current behavior).
    pub selection_bg: Option<Srgb<u8>>,
    /// Selection text color. `None` = invert (current behavior).
    pub selection_fg: Option<Srgb<u8>>,
    /// The 16 ANSI colors: indices 0-7 are normal, 8-15 are bright.
    pub ansi: [Srgb<u8>; 16],
    /// The xterm color cube and grayscale ramp for indices 16-255.
    pub extended: [Srgb<u8>; EXTENDED_COLOR_COUNT],
}

impl ColorPalette {
    pub fn status_line_fg(&self) -> Srgb<u8> {
        self.status_line_fg_override.unwrap_or(self.fg)
    }

    pub fn status_line_bg(&self) -> Srgb<u8> {
        self.status_line_bg_override
            .unwrap_or_else(|| blend_colors(self.bg, self.status_line_fg(), 0.25))
    }

    pub fn indexed_color(
        &self,
        index: u8,
    ) -> Srgb<u8> {
        if index < EXTENDED_COLOR_START {
            self.ansi[index as usize]
        } else {
            self.extended[(index - EXTENDED_COLOR_START) as usize]
        }
    }

    pub fn set_indexed_color(
        &mut self,
        index: u8,
        color: Srgb<u8>,
    ) {
        if index < EXTENDED_COLOR_START {
            self.ansi[index as usize] = color;
        } else {
            self.extended[(index - EXTENDED_COLOR_START) as usize] = color;
        }
    }
}

impl Default for ColorPalette {
    fn default() -> Self {
        let fg = default_fg();
        let bg = default_bg();
        Self {
            fg,
            bg,
            status_line_fg_override: None,
            status_line_bg_override: None,
            cursor: None,
            cursor_text: None,
            selection_bg: None,
            selection_fg: None,
            ansi: [
                Srgb::new(0, 0, 0),       // 0  black           rgb(0, 0, 0)
                Srgb::new(205, 0, 0),     // 1  red             rgb(205, 0, 0)
                Srgb::new(0, 205, 0),     // 2  green           rgb(0, 205, 0)
                Srgb::new(205, 205, 0),   // 3  yellow          rgb(205, 205, 0)
                Srgb::new(0, 0, 238),     // 4  blue            rgb(0, 0, 238)
                Srgb::new(205, 0, 205),   // 5  magenta         rgb(205, 0, 205)
                Srgb::new(0, 205, 205),   // 6  cyan            rgb(0, 205, 205)
                Srgb::new(229, 229, 229), // 7  white           rgb(229, 229, 229)
                Srgb::new(127, 127, 127), // 8  bright black    rgb(127, 127, 127)
                Srgb::new(255, 0, 0),     // 9  bright red      rgb(255, 0, 0)
                Srgb::new(0, 255, 0),     // 10 bright green    rgb(0, 255, 0)
                Srgb::new(255, 255, 0),   // 11 bright yellow   rgb(255, 255, 0)
                Srgb::new(92, 92, 255),   // 12 bright blue     rgb(92, 92, 255)
                Srgb::new(255, 0, 255),   // 13 bright magenta  rgb(255, 0, 255)
                Srgb::new(0, 255, 255),   // 14 bright cyan     rgb(0, 255, 255)
                Srgb::new(255, 255, 255), // 15 bright white    rgb(255, 255, 255)
            ],
            extended: std::array::from_fn(|offset| {
                default_extended_color(offset as u8 + EXTENDED_COLOR_START)
            }),
        }
    }
}

fn default_extended_color(index: u8) -> Srgb<u8> {
    if index < 232 {
        let offset = index - EXTENDED_COLOR_START;
        let channel = |value: u8| if value == 0 { 0 } else { 55 + 40 * value };
        Srgb::new(
            channel(offset / 36),
            channel((offset % 36) / 6),
            channel(offset % 6),
        )
    } else {
        let value = 8 + 10 * (index - 232);
        Srgb::new(value, value, value)
    }
}

/// Top-level `[colors]` table in the config file.
#[derive(Deserialize, Default)]
pub(crate) struct ColorsConfig {
    /// Cursor color override, either `cursor = "#009fff"` or
    /// `[colors.cursor] cursor = "#009fff" text = "#000000"`.
    cursor: Option<CursorColorsConfig>,
    /// `[colors.primary]` - default foreground / background.
    primary: Option<PrimaryColors>,
    /// `[colors.selection]` - selection highlight colors.
    selection: Option<SelectionColors>,
    /// `[colors.status_line]` - DEC status line default colors.
    status_line: Option<StatusLineColors>,
    /// `[colors.normal]` - the 8 standard ANSI colors.
    normal: Option<AnsiColors>,
    /// `[colors.bright]` - the 8 bright ANSI colors.
    bright: Option<AnsiColors>,
}

enum CursorColorsConfig {
    Color(String),
    Table(CursorColors),
}

impl<'de> Deserialize<'de> for CursorColorsConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CursorColorsVisitor;

        impl<'de> Visitor<'de> for CursorColorsVisitor {
            type Value = CursorColorsConfig;

            fn expecting(
                &self,
                formatter: &mut fmt::Formatter<'_>,
            ) -> fmt::Result {
                formatter.write_str("a cursor color string or a cursor colors table")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                color: &str,
            ) -> Result<Self::Value, E> {
                Ok(CursorColorsConfig::Color(color.to_owned()))
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                CursorColors::deserialize(MapAccessDeserializer::new(map))
                    .map(CursorColorsConfig::Table)
            }
        }

        // An untagged enum buffers the table, hiding its ignored fields from
        // serde_ignored.
        deserializer.deserialize_any(CursorColorsVisitor)
    }
}

#[derive(Deserialize, Default)]
struct CursorColors {
    cursor: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize, Default)]
struct PrimaryColors {
    foreground: Option<String>,
    background: Option<String>,
}

#[derive(Deserialize, Default)]
struct SelectionColors {
    background: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize, Default)]
struct StatusLineColors {
    foreground: Option<String>,
    background: Option<String>,
}

#[derive(Deserialize, Default)]
struct AnsiColors {
    black: Option<String>,
    red: Option<String>,
    green: Option<String>,
    yellow: Option<String>,
    blue: Option<String>,
    magenta: Option<String>,
    cyan: Option<String>,
    white: Option<String>,
}

/// Try to parse a hex color, logging a warning on failure and returning the
/// provided fallback.
fn parse_color_or_default(
    s: &Option<String>,
    fallback: Srgb<u8>,
    label: &str,
) -> Srgb<u8> {
    match s {
        Some(string) => match parse_ascii_color(string) {
            Some(c) => c,
            None => {
                warn!("invalid color for {label}: {string:?}; using default");
                fallback
            }
        },
        None => fallback,
    }
}

fn parse_color_optional(
    s: &str,
    label: &str,
) -> Option<Srgb<u8>> {
    parse_ascii_color(s).or_else(|| {
        warn!("invalid color for {label}: {s:?}; ignoring");
        None
    })
}

fn parse_ascii_color(s: &str) -> Option<Srgb<u8>> {
    if !s.is_ascii() {
        return None;
    }
    Srgb::from_str(s)
        .ok()
        .or_else(|| crate::palette_crate::named::from_str(s))
}

/// Build a [`ColorPalette`] from the deserialized `[colors]` config,
/// falling back to hardcoded defaults for any value not specified.
pub(crate) fn build_palette(colors: Option<ColorsConfig>) -> ColorPalette {
    let mut pal = ColorPalette::default();
    let Some(c) = colors else {
        return pal;
    };

    if let Some(ref p) = c.primary {
        pal.fg = parse_color_or_default(&p.foreground, pal.fg, "colors.primary.foreground");
        pal.bg = parse_color_or_default(&p.background, pal.bg, "colors.primary.background");
    }

    if let Some(ref status) = c.status_line {
        pal.status_line_fg_override = status
            .foreground
            .as_deref()
            .and_then(|s| parse_color_optional(s, "colors.status_line.foreground"));
        pal.status_line_bg_override = status
            .background
            .as_deref()
            .and_then(|s| parse_color_optional(s, "colors.status_line.background"));
    }

    if let Some(ref cursor) = c.cursor {
        match cursor {
            CursorColorsConfig::Color(s) => {
                pal.cursor = parse_color_optional(s, "colors.cursor");
            }
            CursorColorsConfig::Table(table) => {
                pal.cursor = table
                    .cursor
                    .as_ref()
                    .and_then(|s| parse_color_optional(s, "colors.cursor.cursor"));
                pal.cursor_text = table
                    .text
                    .as_ref()
                    .and_then(|s| parse_color_optional(s, "colors.cursor.text"));
            }
        }
    }

    if let Some(ref sel) = c.selection {
        pal.selection_bg = sel
            .background
            .as_deref()
            .and_then(|s| parse_color_optional(s, "colors.selection.background"));
        pal.selection_fg = sel
            .text
            .as_deref()
            .and_then(|s| parse_color_optional(s, "colors.selection.text"));
    }

    if let Some(ref n) = c.normal {
        let names = [
            "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
        ];
        let fields = [
            &n.black, &n.red, &n.green, &n.yellow, &n.blue, &n.magenta, &n.cyan, &n.white,
        ];
        for (i, (field, name)) in fields.iter().zip(names.iter()).enumerate() {
            pal.ansi[i] =
                parse_color_or_default(field, pal.ansi[i], &format!("colors.normal.{name}"));
        }
    }

    if let Some(ref b) = c.bright {
        let names = [
            "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
        ];
        let fields = [
            &b.black, &b.red, &b.green, &b.yellow, &b.blue, &b.magenta, &b.cyan, &b.white,
        ];
        for (i, (field, name)) in fields.iter().zip(names.iter()).enumerate() {
            pal.ansi[8 + i] =
                parse_color_or_default(field, pal.ansi[8 + i], &format!("colors.bright.{name}"));
        }
    }

    pal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_unicode_selection_colors_are_ignored() {
        let invalid = "background = \"#\u{e9}1234\"\ntext = \"#\u{e9}1234\"";
        let palette = build_palette(Some(
            toml::from_str(&format!("[selection]\n{invalid}")).unwrap(),
        ));
        assert_eq!(palette.selection_bg, None);
        assert_eq!(palette.selection_fg, None);

        let valid = "[selection]\nbackground = \"#123456\"\ntext = \"white\"";
        let palette = build_palette(Some(toml::from_str(valid).unwrap()));
        assert_eq!(palette.selection_bg, Some(Srgb::new(0x12, 0x34, 0x56)));
        assert_eq!(palette.selection_fg, Some(Srgb::new(255, 255, 255)));
    }

    #[test]
    fn default_extended_palette_matches_xterm_boundaries() {
        let palette = ColorPalette::default();
        assert_eq!(palette.indexed_color(16), Srgb::new(0, 0, 0));
        assert_eq!(palette.indexed_color(21), Srgb::new(0, 0, 255));
        assert_eq!(palette.indexed_color(196), Srgb::new(255, 0, 0));
        assert_eq!(palette.indexed_color(231), Srgb::new(255, 255, 255));
        assert_eq!(palette.indexed_color(232), Srgb::new(8, 8, 8));
        assert_eq!(palette.indexed_color(255), Srgb::new(238, 238, 238));
    }

    #[test]
    fn indexed_palette_mutation_covers_ansi_and_extended_colors() {
        let mut palette = ColorPalette::default();
        let color = Srgb::new(1, 2, 3);
        palette.set_indexed_color(15, color);
        palette.set_indexed_color(16, color);
        palette.set_indexed_color(255, color);
        assert_eq!(palette.indexed_color(15), color);
        assert_eq!(palette.indexed_color(16), color);
        assert_eq!(palette.indexed_color(255), color);
    }
}
