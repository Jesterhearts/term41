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

    fn apply(input: &[u8]) -> (Srgb<u8>, Srgb<u8>) {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(input),
            &pal,
        );
        (fg, bg)
    }

    fn apply_with_attrs(
        input: &[u8],
        attrs: &mut CellAttrs,
    ) -> (Srgb<u8>, Srgb<u8>) {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            attrs,
            &mut ul_color,
            &parse_sgr(input),
            &pal,
        );
        (fg, bg)
    }

    /// Like `apply_with_attrs` but also returns underline state.
    fn apply_full(input: &[u8]) -> (CellAttrs, Option<Srgb<u8>>) {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(input),
            &pal,
        );
        (attrs, ul_color)
    }

    #[test]
    fn truncated_extended_colors_do_not_apply_their_parameters_as_sgr() {
        for input in [
            b"\x1b[1;48;5m".as_slice(),
            b"\x1b[1;38;2;10;20m",
            b"\x1b[1;58;2;0;5m",
        ] {
            let mut attrs = CellAttrs::empty();
            let (fg, bg) = apply_with_attrs(input, &mut attrs);
            assert_eq!(attrs, CellAttrs::BOLD, "{input:?}");
            assert_eq!((fg, bg), (default_fg(), default_bg()));
        }
    }

    #[test]
    fn default_colors_are_light_gray_on_black() {
        assert_eq!(default_fg(), Srgb::new(204, 204, 204));
        assert_eq!(default_bg(), Srgb::new(0, 0, 0));
    }

    #[test]
    fn empty_sgr_resets_to_defaults() {
        let pal = ColorPalette::default();
        let mut fg = Srgb::new(1, 2, 3);
        let mut bg = Srgb::new(4, 5, 6);
        let mut attrs = CellAttrs::BOLD | CellAttrs::SINGLE_UNDERLINE;
        let mut ul_color = Some(Srgb::new(255, 0, 0));
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[m"),
            &pal,
        );
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
        assert_eq!(attrs, CellAttrs::default());
        assert_eq!(ul_color, None);
    }

    #[test]
    fn sgr_0_resets_to_defaults() {
        let pal = ColorPalette::default();
        let mut fg = Srgb::new(1, 2, 3);
        let mut bg = Srgb::new(4, 5, 6);
        let mut attrs = CellAttrs::BOLD | CellAttrs::CURLY_UNDERLINE;
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[0m"),
            &pal,
        );
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
        assert_eq!(attrs, CellAttrs::default());
    }

    #[test]
    fn sgr_30_through_37_sets_foreground() {
        let (fg, _) = apply(b"\x1b[31m");
        assert_eq!(fg, ColorPalette::default().ansi[1]);
        let (fg, _) = apply(b"\x1b[37m");
        assert_eq!(fg, ColorPalette::default().ansi[7]);
    }

    #[test]
    fn sgr_39_restores_default_foreground() {
        let (fg, bg) = apply(b"\x1b[31;42;39m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, ColorPalette::default().ansi[2]);
    }

    #[test]
    fn sgr_40_through_47_sets_background() {
        let (_, bg) = apply(b"\x1b[42m");
        assert_eq!(bg, ColorPalette::default().ansi[2]);
        let (_, bg) = apply(b"\x1b[47m");
        assert_eq!(bg, ColorPalette::default().ansi[7]);
    }

    #[test]
    fn sgr_49_restores_default_background() {
        let (fg, bg) = apply(b"\x1b[31;42;49m");
        assert_eq!(fg, ColorPalette::default().ansi[1]);
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_90_through_97_sets_bright_foreground() {
        let (fg, _) = apply(b"\x1b[90m");
        assert_eq!(fg, ColorPalette::default().ansi[8]);
        let (fg, _) = apply(b"\x1b[97m");
        assert_eq!(fg, ColorPalette::default().ansi[15]);
    }

    #[test]
    fn sgr_100_through_107_sets_bright_background() {
        let (_, bg) = apply(b"\x1b[100m");
        assert_eq!(bg, ColorPalette::default().ansi[8]);
        let (_, bg) = apply(b"\x1b[107m");
        assert_eq!(bg, ColorPalette::default().ansi[15]);
    }

    #[test]
    fn sgr_38_5_sets_indexed_foreground() {
        let (fg, _) = apply(b"\x1b[38;5;196m");
        assert_eq!(fg, ColorPalette::default().indexed_color(196));
    }

    #[test]
    fn sgr_48_5_sets_indexed_background() {
        let (_, bg) = apply(b"\x1b[48;5;21m");
        assert_eq!(bg, ColorPalette::default().indexed_color(21));
    }

    #[test]
    fn sgr_38_2_sets_truecolor_foreground() {
        let (fg, _) = apply(b"\x1b[38;2;10;20;30m");
        assert_eq!(fg, Srgb::new(10, 20, 30));
    }

    #[test]
    fn sgr_48_2_sets_truecolor_background() {
        let (_, bg) = apply(b"\x1b[48;2;200;100;50m");
        assert_eq!(bg, Srgb::new(200, 100, 50));
    }

    #[test]
    fn sgr_chained_parameters_apply_in_order() {
        let (fg, bg) = apply(b"\x1b[31;42m");
        assert_eq!(fg, ColorPalette::default().ansi[1]);
        assert_eq!(bg, ColorPalette::default().ansi[2]);
    }

    #[test]
    fn sgr_reset_then_colors_applies_colors_after_reset() {
        let (fg, bg) = apply(b"\x1b[0;36;44m");
        assert_eq!(fg, ColorPalette::default().ansi[6]);
        assert_eq!(bg, ColorPalette::default().ansi[4]);
    }

    #[test]
    fn sgr_1_sets_bold() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[1m", &mut attrs);
        assert!(attrs.contains(CellAttrs::BOLD));
        assert!(!attrs.contains(CellAttrs::ITALIC));
    }

    #[test]
    fn sgr_3_sets_italic_and_4_sets_underline() {
        let (attrs, _) = apply_full(b"\x1b[3;4m");
        assert!(attrs.contains(CellAttrs::ITALIC | CellAttrs::SINGLE_UNDERLINE));
    }

    #[test]
    fn sgr_22_23_24_clear_individual_attrs() {
        let pal = ColorPalette::default();
        let (attrs, _) = apply_full(b"\x1b[1;3;4m");
        assert!(attrs.contains(CellAttrs::BOLD));
        assert!(attrs.contains(CellAttrs::ITALIC));
        assert!(attrs.contains(CellAttrs::SINGLE_UNDERLINE));

        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = attrs;
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[22m"),
            &pal,
        );
        assert!(!attrs.contains(CellAttrs::BOLD));
        assert!(attrs.contains(CellAttrs::ITALIC));
        assert!(attrs.contains(CellAttrs::SINGLE_UNDERLINE));

        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[23;24m"),
            &pal,
        );
        assert_eq!(attrs, CellAttrs::default());
    }

    #[test]
    fn sgr_0_clears_attrs() {
        let (attrs, _) = apply_full(b"\x1b[1;3;4m");
        assert_eq!(
            attrs,
            CellAttrs::BOLD | CellAttrs::ITALIC | CellAttrs::SINGLE_UNDERLINE
        );
        let (attrs, _) = apply_full(b"\x1b[0m");
        assert_eq!(attrs, CellAttrs::default());
    }

    #[test]
    fn sgr_38_without_subtype_is_ignored() {
        let (fg, bg) = apply(b"\x1b[38m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_truncated_truecolor_is_ignored() {
        let (fg, bg) = apply(b"\x1b[38;2;10;20m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_truncated_indexed_is_ignored() {
        let (fg, bg) = apply(b"\x1b[48;5m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_out_of_range_color_components_are_ignored() {
        let (fg, bg) = apply(b"\x1b[38;5;256;48;2;0;0;256m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_color_then_reset_returns_to_defaults() {
        let (fg, bg) = apply(b"\x1b[31;42;0m");
        assert_eq!(fg, default_fg());
        assert_eq!(bg, default_bg());
    }

    #[test]
    fn sgr_2_sets_dim() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[2m", &mut attrs);
        assert!(attrs.contains(CellAttrs::DIM));
        assert!(!attrs.contains(CellAttrs::BOLD));
    }

    #[test]
    fn sgr_7_sets_reverse() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[7m", &mut attrs);
        assert!(attrs.contains(CellAttrs::REVERSE));
    }

    #[test]
    fn sgr_27_clears_reverse() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[7m", &mut attrs);
        assert!(attrs.contains(CellAttrs::REVERSE));
        apply_with_attrs(b"\x1b[27m", &mut attrs);
        assert!(!attrs.contains(CellAttrs::REVERSE));
    }

    #[test]
    fn sgr_22_clears_both_bold_and_dim() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[1;2m", &mut attrs);
        assert!(attrs.contains(CellAttrs::BOLD));
        assert!(attrs.contains(CellAttrs::DIM));
        apply_with_attrs(b"\x1b[22m", &mut attrs);
        assert!(!attrs.contains(CellAttrs::BOLD));
        assert!(!attrs.contains(CellAttrs::DIM));
    }

    #[test]
    fn sgr_0_clears_reverse_and_dim() {
        let mut attrs = CellAttrs::default();
        apply_with_attrs(b"\x1b[2;7m", &mut attrs);
        apply_with_attrs(b"\x1b[0m", &mut attrs);
        assert_eq!(attrs, CellAttrs::default());
    }

    #[test]
    fn sgr_0_preserves_protected_attribute() {
        let mut attrs = CellAttrs::PROTECTED | CellAttrs::REVERSE | CellAttrs::DIM;
        apply_with_attrs(b"\x1b[0m", &mut attrs);
        assert_eq!(attrs, CellAttrs::PROTECTED);
    }

    // -- strikethrough -------------------------------------------------------

    #[test]
    fn sgr_9_sets_strikethrough() {
        let (attrs, _) = apply_full(b"\x1b[9m");
        assert!(attrs.contains(CellAttrs::STRIKETHROUGH));
    }

    #[test]
    fn sgr_29_clears_strikethrough() {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[9m"),
            &pal,
        );
        assert!(attrs.contains(CellAttrs::STRIKETHROUGH));
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[29m"),
            &pal,
        );
        assert!(!attrs.contains(CellAttrs::STRIKETHROUGH));
    }

    // -- curly / styled underline --------------------------------------------

    #[test]
    fn sgr_4_bare_sets_single_underline() {
        let (attrs, _) = apply_full(b"\x1b[4m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::SINGLE_UNDERLINE
        );
    }

    #[test]
    fn sgr_4_colon_0_clears_underline() {
        let (attrs, _) = apply_full(b"\x1b[4:0m");
        assert_eq!(attrs & CellAttrs::UNDERLINE_MASK, CellAttrs::empty());
    }

    #[test]
    fn sgr_4_colon_1_sets_single() {
        let (attrs, _) = apply_full(b"\x1b[4:1m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::SINGLE_UNDERLINE
        );
    }

    #[test]
    fn sgr_4_colon_2_sets_double() {
        let (attrs, _) = apply_full(b"\x1b[4:2m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::DOUBLE_UNDERLINE
        );
    }

    #[test]
    fn sgr_4_colon_3_sets_curly() {
        let (attrs, _) = apply_full(b"\x1b[4:3m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::CURLY_UNDERLINE
        );
    }

    #[test]
    fn sgr_4_colon_4_sets_dotted() {
        let (attrs, _) = apply_full(b"\x1b[4:4m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::DOTTED_UNDERLINE
        );
    }

    #[test]
    fn sgr_4_colon_5_sets_dashed() {
        let (attrs, _) = apply_full(b"\x1b[4:5m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::DASHED_UNDERLINE
        );
    }

    #[test]
    fn sgr_21_sets_double_underline() {
        let (attrs, _) = apply_full(b"\x1b[21m");
        assert_eq!(
            attrs & CellAttrs::UNDERLINE_MASK,
            CellAttrs::DOUBLE_UNDERLINE
        );
    }

    #[test]
    fn sgr_24_clears_underline() {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = CellAttrs::CURLY_UNDERLINE;
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[24m"),
            &pal,
        );
        assert_eq!(attrs & CellAttrs::UNDERLINE_MASK, CellAttrs::empty());
    }

    // -- underline color (SGR 58 / 59) ---------------------------------------

    #[test]
    fn sgr_58_5_sets_indexed_underline_color() {
        let (_, ul_color) = apply_full(b"\x1b[58;5;196m");
        assert_eq!(ul_color, Some(ColorPalette::default().indexed_color(196)));
    }

    #[test]
    fn sgr_58_2_sets_truecolor_underline_color() {
        let (_, ul_color) = apply_full(b"\x1b[58;2;10;20;30m");
        assert_eq!(ul_color, Some(Srgb::new(10, 20, 30)));
    }

    #[test]
    fn sgr_58_colon_5_sets_indexed_underline_color() {
        let (_, ul_color) = apply_full(b"\x1b[58:5:196m");
        assert_eq!(ul_color, Some(ColorPalette::default().indexed_color(196)));
    }

    #[test]
    fn sgr_58_colon_2_sets_truecolor_underline_color() {
        let (_, ul_color) = apply_full(b"\x1b[58:2:10:20:30m");
        assert_eq!(ul_color, Some(Srgb::new(10, 20, 30)));
    }

    #[test]
    fn sgr_59_resets_underline_color() {
        let pal = ColorPalette::default();
        let mut fg = default_fg();
        let mut bg = default_bg();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[58;5;196m"),
            &pal,
        );
        assert!(ul_color.is_some());
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[59m"),
            &pal,
        );
        assert_eq!(ul_color, None);
    }

    // -- colon-form extended colors ------------------------------------------

    #[test]
    fn sgr_38_colon_5_sets_indexed_foreground() {
        let (fg, _) = apply(b"\x1b[38:5:196m");
        assert_eq!(fg, ColorPalette::default().indexed_color(196));
    }

    #[test]
    fn sgr_38_colon_2_sets_truecolor_foreground() {
        let (fg, _) = apply(b"\x1b[38:2:10:20:30m");
        assert_eq!(fg, Srgb::new(10, 20, 30));
    }

    #[test]
    fn sgr_38_colon_2_with_colorspace_sets_truecolor_foreground() {
        // 38:2:0:10:20:30 - the 0 is the color-space id, skipped.
        let (fg, _) = apply(b"\x1b[38:2:0:10:20:30m");
        assert_eq!(fg, Srgb::new(10, 20, 30));
    }

    // -- overline (SGR 53/55) ------------------------------------------------

    #[test]
    fn sgr_53_sets_overline() {
        let (attrs, _) = apply_full(b"\x1b[53m");
        assert!(attrs.contains(CellAttrs::OVERLINE));
    }

    #[test]
    fn sgr_55_clears_overline() {
        let pal = ColorPalette::default();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        let mut fg = default_fg();
        let mut bg = default_bg();
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[53m"),
            &pal,
        );
        assert!(attrs.contains(CellAttrs::OVERLINE));
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[55m"),
            &pal,
        );
        assert!(!attrs.contains(CellAttrs::OVERLINE));
    }

    // -- hidden text (SGR 8/28) ----------------------------------------------

    #[test]
    fn sgr_8_sets_hidden() {
        let (attrs, _) = apply_full(b"\x1b[8m");
        assert!(attrs.contains(CellAttrs::HIDDEN));
    }

    #[test]
    fn sgr_28_clears_hidden() {
        let pal = ColorPalette::default();
        let mut attrs = CellAttrs::default();
        let mut ul_color = None;
        let mut fg = default_fg();
        let mut bg = default_bg();
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[8m"),
            &pal,
        );
        assert!(attrs.contains(CellAttrs::HIDDEN));
        apply_sgr(
            &mut fg,
            &mut bg,
            &mut attrs,
            &mut ul_color,
            &parse_sgr(b"\x1b[28m"),
            &pal,
        );
        assert!(!attrs.contains(CellAttrs::HIDDEN));
    }
}
