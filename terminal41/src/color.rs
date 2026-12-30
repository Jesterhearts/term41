use config41::ColorPalette;
use font41::attrs::CellAttrs;
use palette::Srgb;
#[cfg(test)]
use vtepp::Params;

use crate::parser::BorrowedParams;

/// Origin of a resolved terminal color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSource {
    /// The terminal's current default foreground or background.
    Default,
    /// An xterm indexed palette entry.
    Indexed(u8),
    /// A DEC color-table entry.
    Dec(u8),
    /// A direct RGB color that must not follow palette changes.
    Direct,
}

/// Colors and text attributes applied to newly written cells.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PenState {
    pub(crate) fg: Srgb<u8>,
    pub(crate) fg_index: ColorSource,
    pub(crate) bg: Srgb<u8>,
    pub(crate) bg_index: ColorSource,
    pub(crate) attrs: CellAttrs,
    pub(crate) underline_color: Option<Srgb<u8>>,
    pub(crate) underline_index: ColorSource,
}

impl PenState {
    pub(crate) fn new(
        fg: Srgb<u8>,
        bg: Srgb<u8>,
    ) -> Self {
        Self {
            fg,
            fg_index: ColorSource::Default,
            bg,
            bg_index: ColorSource::Default,
            attrs: CellAttrs::default(),
            underline_color: None,
            underline_index: ColorSource::Direct,
        }
    }
}

/// Offset from a standard ANSI color (0..=7) to its bright variant (8..=15).
const BRIGHT_OFFSET: u8 = 8;

const SGR_FG_START: u16 = 30;
const SGR_FG_END: u16 = 37;
const SGR_BG_START: u16 = 40;
const SGR_BG_END: u16 = 47;
const SGR_BRIGHT_FG_START: u16 = 90;
const SGR_BRIGHT_FG_END: u16 = 97;
const SGR_BRIGHT_BG_START: u16 = 100;
const SGR_BRIGHT_BG_END: u16 = 107;

/// Look up a 256-color palette index.
pub(super) fn palette_color(
    palette: &ColorPalette,
    index: u8,
) -> Srgb<u8> {
    palette.indexed_color(index)
}

/// Apply SGR (Select Graphic Rendition) parameters to the current fg/bg
/// colors, underline state, and text attributes. `CSI m` with no params
/// (or param 0) is a full reset - colors go back to defaults and every
/// attribute flag clears.
///
/// Sub-parameters (colon-separated, e.g. `4:3` for curly underline) are
/// preserved through the group iterator; the legacy semicolon form
/// (`38;5;N`) is still supported by consuming subsequent groups.
#[cfg(test)]
pub(super) fn apply_sgr(
    fg: &mut Srgb<u8>,
    bg: &mut Srgb<u8>,
    attrs: &mut CellAttrs,
    underline_color: &mut Option<Srgb<u8>>,
    params: &Params,
    palette: &ColorPalette,
) {
    let mut pen = PenState {
        attrs: *attrs,
        underline_color: *underline_color,
        ..PenState::new(*fg, *bg)
    };
    apply_sgr_groups(&mut pen, BorrowedParams::from_vte(params), palette);
    (*fg, *bg, *attrs, *underline_color) = (pen.fg, pen.bg, pen.attrs, pen.underline_color);
}

pub(super) fn apply_sgr_groups(
    pen: &mut PenState,
    groups: BorrowedParams,
    palette: &ColorPalette,
) {
    apply_sgr_groups_with_defaults(pen, groups, palette, (palette.fg, palette.bg));
}

pub(super) fn apply_sgr_groups_with_defaults(
    pen: &mut PenState,
    groups: BorrowedParams<'_>,
    palette: &ColorPalette,
    defaults: (Srgb<u8>, Srgb<u8>),
) {
    if groups.is_empty() {
        reset_all(pen, defaults);
        return;
    }

    let mut i = 0;
    while i < groups.len() {
        let g = &groups[i];
        if let Some(&code) = g.first() {
            match code {
                0 => reset_all(pen, defaults),
                1 => pen.attrs.insert(CellAttrs::BOLD),
                2 => pen.attrs.insert(CellAttrs::DIM),
                3 => pen.attrs.insert(CellAttrs::ITALIC),
                4 => {
                    // Sub-parameter determines style: bare `4` or `4:1` =
                    // single, `4:0` = none, `4:2` = double,
                    // `4:3` = curly, etc.
                    let sub = g.get(1).copied().unwrap_or(1);
                    pen.attrs &= !CellAttrs::UNDERLINE_MASK;
                    pen.attrs.insert(CellAttrs::underline_from_sgr(sub));
                }
                5 => pen.attrs.insert(CellAttrs::BLINK),
                6 => pen.attrs.insert(CellAttrs::RAPID_BLINK),
                7 => pen.attrs.insert(CellAttrs::REVERSE),
                8 => pen.attrs.insert(CellAttrs::HIDDEN),
                9 => pen.attrs.insert(CellAttrs::STRIKETHROUGH),
                21 => {
                    pen.attrs &= !CellAttrs::UNDERLINE_MASK;
                    pen.attrs.insert(CellAttrs::DOUBLE_UNDERLINE);
                }
                22 => pen.attrs.remove(CellAttrs::BOLD | CellAttrs::DIM),
                23 => pen.attrs.remove(CellAttrs::ITALIC),
                24 => pen.attrs &= !CellAttrs::UNDERLINE_MASK,
                25 => pen.attrs.remove(CellAttrs::BLINK | CellAttrs::RAPID_BLINK),
                27 => pen.attrs.remove(CellAttrs::REVERSE),
                28 => pen.attrs.remove(CellAttrs::HIDDEN),
                29 => pen.attrs.remove(CellAttrs::STRIKETHROUGH),
                53 => pen.attrs.insert(CellAttrs::OVERLINE),
                55 => pen.attrs.remove(CellAttrs::OVERLINE),
                n @ SGR_FG_START..=SGR_FG_END => {
                    let index = (n - SGR_FG_START) as u8;
                    pen.fg = palette_color(palette, index);
                    pen.fg_index = ColorSource::Indexed(index);
                }
                38 => {
                    if let Some(color) = parse_extended_color(groups, g, &mut i, palette) {
                        pen.fg = color.value;
                        pen.fg_index = color.index;
                    }
                }
                39 => {
                    pen.fg = defaults.0;
                    pen.fg_index = ColorSource::Default;
                }
                n @ SGR_BG_START..=SGR_BG_END => {
                    let index = (n - SGR_BG_START) as u8;
                    pen.bg = palette_color(palette, index);
                    pen.bg_index = ColorSource::Indexed(index);
                }
                48 => {
                    if let Some(color) = parse_extended_color(groups, g, &mut i, palette) {
                        pen.bg = color.value;
                        pen.bg_index = color.index;
                    }
                }
                49 => {
                    pen.bg = defaults.1;
                    pen.bg_index = ColorSource::Default;
                }
                58 => {
                    if let Some(color) = parse_extended_color(groups, g, &mut i, palette) {
                        pen.underline_color = Some(color.value);
                        pen.underline_index = color.index;
                    }
                }
                59 => {
                    pen.underline_color = None;
                    pen.underline_index = ColorSource::Direct;
                }
                n @ SGR_BRIGHT_FG_START..=SGR_BRIGHT_FG_END => {
                    let index = (n - SGR_BRIGHT_FG_START) as u8 + BRIGHT_OFFSET;
                    pen.fg = palette_color(palette, index);
                    pen.fg_index = ColorSource::Indexed(index);
                }
                n @ SGR_BRIGHT_BG_START..=SGR_BRIGHT_BG_END => {
                    let index = (n - SGR_BRIGHT_BG_START) as u8 + BRIGHT_OFFSET;
                    pen.bg = palette_color(palette, index);
                    pen.bg_index = ColorSource::Indexed(index);
                }
                _ => {}
            }
        }
        i += 1;
    }
}

fn reset_all(
    pen: &mut PenState,
    (fg, bg): (Srgb<u8>, Srgb<u8>),
) {
    let protected = pen.attrs & CellAttrs::PROTECTED;
    *pen = PenState {
        attrs: protected,
        ..PenState::new(fg, bg)
    };
}

#[derive(Clone, Copy)]
struct ParsedColor {
    value: Srgb<u8>,
    index: ColorSource,
}

/// Parse an extended color from either the colon sub-parameter form
/// (`38:5:N` or `38:2:R:G:B`) or the legacy semicolon form (`38;5;N`
/// or `38;2;R;G;B`). In the colon form all values sit in one group; in
/// the semicolon form subsequent groups are consumed and `i` is advanced.
fn parse_extended_color(
    groups: BorrowedParams,
    group: &[u16],
    i: &mut usize,
    palette: &ColorPalette,
) -> Option<ParsedColor> {
    if let [_, mode, values @ ..] = group {
        // The full form is `2:CS:R:G:B`; the shorter form omits CS.
        let values = if *mode == 2 && values.len() >= 4 {
            &values[1..]
        } else {
            values
        };
        return decode_extended_color(*mode, values, palette);
    }

    let start = *i + 1;
    if start >= groups.len() {
        return None;
    }
    let mode = *groups[start].first()?;
    let count = match mode {
        5 => 1,
        2 => 3,
        _ => return None,
    };
    let end = start + count;
    // Consume recognized parameters even when the color is incomplete.
    // Color modes 2 and 5 are also standalone SGR codes.
    *i = end.min(groups.len() - 1);
    if end >= groups.len() {
        return None;
    }
    let mut values = [0; 3];
    for (offset, value) in values[..count].iter_mut().enumerate() {
        *value = *groups[start + 1 + offset].first()?;
    }
    decode_extended_color(mode, &values[..count], palette)
}

fn decode_extended_color(
    mode: u16,
    values: &[u16],
    palette: &ColorPalette,
) -> Option<ParsedColor> {
    let byte = |i| u8::try_from(*values.get(i)?).ok();
    match mode {
        5 => {
            let index = byte(0)?;
            Some(ParsedColor {
                value: palette_color(palette, index),
                index: ColorSource::Indexed(index),
            })
        }
        2 => Some(ParsedColor {
            value: Srgb::new(byte(0)?, byte(1)?, byte(2)?),
            index: ColorSource::Direct,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use config41::default_bg;
    use config41::default_fg;
    use vtepp::Action;
    use vtepp::Parser;

    use super::*;

    /// Drive the VTE parser over `input` and return the `Params` from the
    /// first CSI `m` dispatch it produces.
    fn parse_sgr(input: &[u8]) -> Params {
        let mut parser = Parser::new();
        let mut actions = parser.parse(input);
        while let Some(action) = actions.next_action() {
            if let Action::CsiDispatch {
                params,
                action: 'm',
                ..
            } = action
            {
                return *params;
            }
        }
        panic!("input did not produce a CSI 'm' dispatch");
    }

    struct SgrState {
        fg: Srgb<u8>,
        bg: Srgb<u8>,
        attrs: CellAttrs,
        ul_color: Option<Srgb<u8>>,
        pal: ColorPalette,
    }

    impl SgrState {
        fn new() -> Self {
            Self {
                fg: default_fg(),
                bg: default_bg(),
                attrs: CellAttrs::default(),
                ul_color: None,
                pal: ColorPalette::default(),
            }
        }

        fn apply(
            &mut self,
            input: &[u8],
        ) -> &mut Self {
            apply_sgr(
                &mut self.fg,
                &mut self.bg,
                &mut self.attrs,
                &mut self.ul_color,
                &parse_sgr(input),
                &self.pal,
            );
            self
        }
    }

    #[test]
    fn default_colors_are_light_gray_on_black() {
        assert_eq!(default_fg(), Srgb::new(204, 204, 204));
        assert_eq!(default_bg(), Srgb::new(0, 0, 0));
    }

    #[test]
    fn sgr_resets_restore_defaults_and_preserve_protected() {
        for (input, initial_attrs, expected_attrs) in [
            (
                b"\x1b[m".as_slice(),
                CellAttrs::BOLD | CellAttrs::SINGLE_UNDERLINE,
                CellAttrs::default(),
            ),
            (
                b"\x1b[0m",
                CellAttrs::BOLD | CellAttrs::CURLY_UNDERLINE,
                CellAttrs::default(),
            ),
            (b"\x1b[2;7;0m", CellAttrs::default(), CellAttrs::default()),
            (
                b"\x1b[0m",
                CellAttrs::PROTECTED | CellAttrs::REVERSE | CellAttrs::DIM,
                CellAttrs::PROTECTED,
            ),
        ] {
            let mut s = SgrState::new();
            s.fg = Srgb::new(1, 2, 3);
            s.bg = Srgb::new(4, 5, 6);
            s.attrs = initial_attrs;
            s.ul_color = Some(Srgb::new(255, 0, 0));
            s.apply(input);
            assert_eq!(s.fg, default_fg(), "{input:?}");
            assert_eq!(s.bg, default_bg(), "{input:?}");
            assert_eq!(s.attrs, expected_attrs, "{input:?}");
            assert_eq!(s.ul_color, None, "{input:?}");
        }
    }

    #[test]
    fn sgr_foreground_and_background_colors() {
        let pal = ColorPalette::default();
        let (dfg, dbg) = (default_fg(), default_bg());
        for (input, expected_fg, expected_bg) in [
            (b"\x1b[31m".as_slice(), pal.ansi[1], dbg),
            (b"\x1b[37m", pal.ansi[7], dbg),
            (b"\x1b[31;42;39m", dfg, pal.ansi[2]),
            (b"\x1b[42m", dfg, pal.ansi[2]),
            (b"\x1b[47m", dfg, pal.ansi[7]),
            (b"\x1b[31;42;49m", pal.ansi[1], dbg),
            (b"\x1b[90m", pal.ansi[8], dbg),
            (b"\x1b[97m", pal.ansi[15], dbg),
            (b"\x1b[100m", dfg, pal.ansi[8]),
            (b"\x1b[107m", dfg, pal.ansi[15]),
            (b"\x1b[38;5;196m", pal.indexed_color(196), dbg),
            (b"\x1b[48;5;21m", dfg, pal.indexed_color(21)),
            (b"\x1b[38;2;10;20;30m", Srgb::new(10, 20, 30), dbg),
            (b"\x1b[48;2;200;100;50m", dfg, Srgb::new(200, 100, 50)),
            (b"\x1b[38:5:196m", pal.indexed_color(196), dbg),
            (b"\x1b[38:2:10:20:30m", Srgb::new(10, 20, 30), dbg),
            // 38:2:0:10:20:30 skips the color-space id.
            (b"\x1b[38:2:0:10:20:30m", Srgb::new(10, 20, 30), dbg),
            (b"\x1b[31;42m", pal.ansi[1], pal.ansi[2]),
            (b"\x1b[0;36;44m", pal.ansi[6], pal.ansi[4]),
            (b"\x1b[31;42;0m", dfg, dbg),
            // Malformed or out-of-range extended color specs are ignored.
            (b"\x1b[38m", dfg, dbg),
            (b"\x1b[38;2;10;20m", dfg, dbg),
            (b"\x1b[48;5m", dfg, dbg),
            (b"\x1b[38;5;256;48;2;0;0;256m", dfg, dbg),
        ] {
            let mut s = SgrState::new();
            s.apply(input);
            assert_eq!((s.fg, s.bg), (expected_fg, expected_bg), "{input:?}");
        }
    }

    #[test]
    fn truncated_extended_colors_do_not_apply_their_parameters_as_sgr() {
        for input in [
            b"\x1b[1;48;5m".as_slice(),
            b"\x1b[1;38;2;10;20m",
            b"\x1b[1;58;2;0;5m",
        ] {
            let mut s = SgrState::new();
            s.apply(input);
            assert_eq!(s.attrs, CellAttrs::BOLD, "{input:?}");
            assert_eq!((s.fg, s.bg), (default_fg(), default_bg()), "{input:?}");
        }
    }

    #[test]
    fn sgr_attributes_set_and_clear() {
        for (set, expected, clear, after_clear) in [
            (
                b"\x1b[1m".as_slice(),
                CellAttrs::BOLD,
                b"\x1b[22m".as_slice(),
                CellAttrs::empty(),
            ),
            (b"\x1b[2m", CellAttrs::DIM, b"\x1b[22m", CellAttrs::empty()),
            (
                b"\x1b[1;2m",
                CellAttrs::BOLD | CellAttrs::DIM,
                b"\x1b[22m",
                CellAttrs::empty(),
            ),
            (
                b"\x1b[3;4m",
                CellAttrs::ITALIC | CellAttrs::SINGLE_UNDERLINE,
                b"\x1b[23;24m",
                CellAttrs::empty(),
            ),
            (
                b"\x1b[1;3;4m",
                CellAttrs::BOLD | CellAttrs::ITALIC | CellAttrs::SINGLE_UNDERLINE,
                b"\x1b[22m",
                CellAttrs::ITALIC | CellAttrs::SINGLE_UNDERLINE,
            ),
            (
                b"\x1b[7m",
                CellAttrs::REVERSE,
                b"\x1b[27m",
                CellAttrs::empty(),
            ),
            (
                b"\x1b[8m",
                CellAttrs::HIDDEN,
                b"\x1b[28m",
                CellAttrs::empty(),
            ),
            (
                b"\x1b[9m",
                CellAttrs::STRIKETHROUGH,
                b"\x1b[29m",
                CellAttrs::empty(),
            ),
            (
                b"\x1b[53m",
                CellAttrs::OVERLINE,
                b"\x1b[55m",
                CellAttrs::empty(),
            ),
        ] {
            let mut s = SgrState::new();
            s.apply(set);
            assert_eq!(s.attrs, expected, "set {set:?}");
            s.apply(clear);
            assert_eq!(s.attrs, after_clear, "clear {clear:?}");
        }
    }

    #[test]
    fn sgr_underline_styles_and_clear() {
        for (input, expected) in [
            (b"\x1b[4m".as_slice(), CellAttrs::SINGLE_UNDERLINE),
            (b"\x1b[4:0m", CellAttrs::empty()),
            (b"\x1b[4:1m", CellAttrs::SINGLE_UNDERLINE),
            (b"\x1b[4:2m", CellAttrs::DOUBLE_UNDERLINE),
            (b"\x1b[4:3m", CellAttrs::CURLY_UNDERLINE),
            (b"\x1b[4:4m", CellAttrs::DOTTED_UNDERLINE),
            (b"\x1b[4:5m", CellAttrs::DASHED_UNDERLINE),
            (b"\x1b[21m", CellAttrs::DOUBLE_UNDERLINE),
        ] {
            let mut s = SgrState::new();
            s.apply(input);
            assert_eq!(s.attrs & CellAttrs::UNDERLINE_MASK, expected, "{input:?}");
        }
        let mut s = SgrState::new();
        s.attrs = CellAttrs::CURLY_UNDERLINE;
        s.apply(b"\x1b[24m");
        assert_eq!(s.attrs & CellAttrs::UNDERLINE_MASK, CellAttrs::empty());
    }

    #[test]
    fn sgr_underline_color_sets_and_resets() {
        let pal = ColorPalette::default();
        for (input, expected) in [
            (b"\x1b[58;5;196m".as_slice(), pal.indexed_color(196)),
            (b"\x1b[58;2;10;20;30m", Srgb::new(10, 20, 30)),
            (b"\x1b[58:5:196m", pal.indexed_color(196)),
            (b"\x1b[58:2:10:20:30m", Srgb::new(10, 20, 30)),
        ] {
            let mut s = SgrState::new();
            s.apply(input);
            assert_eq!(s.ul_color, Some(expected), "{input:?}");
            s.apply(b"\x1b[59m");
            assert_eq!(s.ul_color, None, "reset after {input:?}");
        }
    }
}
