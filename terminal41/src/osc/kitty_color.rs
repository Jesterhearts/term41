use std::fmt::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use config41::ColorPalette;
use palette::Srgb;
use palette::Srgba;

use super::color_query::IntensityRange;
use super::color_query::clamp_intensity;
use super::color_query::parse_color_with_intensity;
use super::color_query::parse_finite_intensity;
use super::color_query::write_color_reply;
use crate::BackgroundColor;
use crate::Screen;
use crate::control::TerminalColors;
use crate::dynamic_color::RuntimeColorOverrides;
use crate::dynamic_color::SpecialColor;
use crate::dynamic_color::{
    self,
};

mod names;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Target {
    Indexed(u8),
    Foreground,
    Background,
    Cursor,
    CursorText,
    SelectionFg,
    SelectionBg,
    Bell,
    Transparent(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Assignment {
    target: Target,
    setting: Setting,
}

impl Assignment {
    pub(super) fn opaque(
        target: Target,
        color: Srgb<u8>,
    ) -> Self {
        Self {
            target,
            setting: Setting::Color {
                color,
                opacity: Some(1.),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Setting {
    Inherit,
    Dynamic,
    Color {
        color: Srgb<u8>,
        opacity: Option<f64>,
    },
}

fn target(key: &str) -> Option<Target> {
    Some(match key {
        "foreground" => Target::Foreground,
        "background" => Target::Background,
        "cursor" => Target::Cursor,
        "cursor_text" => Target::CursorText,
        "selection_foreground" => Target::SelectionFg,
        "selection_background" => Target::SelectionBg,
        "visual_bell" => Target::Bell,
        _ if key.bytes().all(|b| b.is_ascii_digit()) => Target::Indexed(key.parse().ok()?),
        _ => {
            let [slot @ b'1'..=b'7'] = key.strip_prefix("transparent_background_color")?.as_bytes()
            else {
                return None;
            };
            Target::Transparent(usize::from(slot - b'1'))
        }
    })
}

fn rgb(text: &str) -> Option<Srgb<u8>> {
    parse_color_with_intensity(text, IntensityRange::Clamped).or_else(|| {
        let name = text.to_ascii_lowercase();
        let index = names::COLORS
            .binary_search_by_key(&name.as_str(), |(key, _)| *key)
            .ok()?;
        let [r, g, b] = names::COLORS[index].1;
        Some(Srgb::new(r, g, b))
    })
}

fn parse_setting(value: Option<&str>) -> Option<Setting> {
    Some(match value {
        None => Setting::Inherit,
        Some("") => Setting::Dynamic,
        Some(text) => {
            let (name, opacity) = match text.split_once('@') {
                Some((name, opacity)) => (name, Some(parse_finite_intensity(opacity)?)),
                None => (text, None),
            };
            Setting::Color {
                color: rgb(name)?,
                opacity,
            }
        }
    })
}

fn update(
    colors: &mut RuntimeColorOverrides,
    Assignment { target, setting }: Assignment,
) {
    let setting = match setting {
        Setting::Inherit => SpecialColor::Inherit,
        Setting::Dynamic => SpecialColor::Dynamic,
        Setting::Color { color, opacity } => {
            let rgba = Srgba::new(
                color.red,
                color.green,
                color.blue,
                clamp_intensity(opacity.unwrap_or(1.)),
            );
            if let Target::Transparent(i) = target {
                let background = if opacity.is_none_or(f64::is_sign_negative) {
                    BackgroundColor::Window(color)
                } else {
                    BackgroundColor::Explicit(rgba)
                };
                colors.transparent[i] = Some(background);
                return;
            }
            SpecialColor::Color(rgba)
        }
    };
    match target {
        Target::Cursor => colors.cursor = setting.into(),
        Target::CursorText => colors.cursor_text = setting,
        Target::SelectionFg => colors.selection_fg = setting,
        Target::SelectionBg => colors.selection_bg = setting,
        Target::Bell => colors.visual_bell = setting,
        Target::Transparent(i) => colors.transparent[i] = None,
        Target::Indexed(_) | Target::Foreground | Target::Background => {
            let slot = match target {
                Target::Indexed(i) => &mut colors.indexed[usize::from(i)],
                Target::Foreground => &mut colors.foreground,
                _ => &mut colors.background,
            };
            match setting {
                SpecialColor::Color(color) => *slot = Some(color),
                // These targets cannot be dynamic. Kitty clears the override.
                _ => *slot = None,
            }
        }
    }
}

pub(super) fn apply_assignment(
    assignment: Assignment,
    colors: TerminalColors<'_>,
    screens: [&mut Screen; 2],
) {
    let mut next = (**colors.overrides).clone();
    update(&mut next, assignment);
    dynamic_color::commit(colors, screens, next);
}

fn query(
    p: &ColorPalette,
    c: &RuntimeColorOverrides,
    dec: &crate::DecColorState,
    target: Target,
) -> Option<BackgroundColor> {
    let (color, setting) = match target {
        Target::Indexed(i) => (p.indexed_color(i), c.indexed(i)),
        Target::Foreground => (p.fg, c.dec(dec.text.fg)),
        Target::Background => (p.bg, c.dec(dec.text.bg)),
        Target::Cursor => (p.cursor?, c.cursor()),
        Target::CursorText => (p.cursor_text?, c.cursor_text()),
        Target::SelectionFg => (p.selection_fg?, c.selection_fg()),
        Target::SelectionBg => (p.selection_bg?, c.selection_bg()),
        Target::Bell => return c.visual_bell().map(BackgroundColor::Explicit),
        Target::Transparent(i) => return c.transparent[i],
    };
    Some(BackgroundColor::Explicit(Srgba::new(
        color.red,
        color.green,
        color.blue,
        setting.map_or(255, |s| s.alpha),
    )))
}

pub(super) fn apply(
    data: &[u8],
    colors: TerminalColors<'_>,
    screens: [&mut Screen; 2],
    c1_mode: crate::C1Mode,
    terminator: vtepp::OscTerminator,
    output: &mut Vec<u8>,
) {
    // OSC also carries large file transfers. Bound both work and reply size
    // here.
    if data.len() > 64 * 1024 {
        return;
    }
    let mut next = None;
    let mut reply = String::new();
    let mut preview = None;
    let mut dirty = false;
    for field in data
        .split(|&b| b == b';')
        .take(1024)
        .filter(|s| !s.is_empty())
    {
        let (key, value) = match field.iter().position(|&b| b == b'=') {
            Some(i) => (&field[..i], Some(&field[i + 1..])),
            None => (field, None),
        };
        // An echoed error field must not generate another error reply.
        if key == b"unknown" && value.is_some_and(|value| value != b"?") {
            continue;
        }
        let Some(target) = std::str::from_utf8(key).ok().and_then(target) else {
            reply.push_str(";unknown=");
            STANDARD_NO_PAD.encode_string(key, &mut reply);
            continue;
        };
        if value != Some(b"?".as_slice()) {
            let value = match value.map(std::str::from_utf8).transpose() {
                Ok(value) => value,
                Err(_) => continue,
            };
            if let Some(setting) = parse_setting(value) {
                let next = next.get_or_insert_with(|| (**colors.overrides).clone());
                update(next, Assignment { target, setting });
                dirty = true;
            }
            continue;
        }
        // Queries see earlier writes, but screens only see the final palette.
        if dirty {
            preview = next.as_ref().map(|next| {
                dynamic_color::rebase_palette(
                    colors.base,
                    &mut (**colors.dec).clone(),
                    colors.overrides,
                    next,
                )
            });
            dirty = false;
        }
        reply.push(';');
        reply.push_str(std::str::from_utf8(key).expect("validated key"));
        reply.push('=');
        let palette = preview.as_ref().unwrap_or(colors.palette);
        let overrides = next.as_ref().unwrap_or(colors.overrides);
        if let Some(answer) = query(palette, overrides, colors.dec, target) {
            let color = answer.rgb();
            write!(
                reply,
                "rgb:{:02x}/{:02x}/{:02x}",
                color.red, color.green, color.blue
            )
            .unwrap();
            match answer {
                BackgroundColor::Window(_) => reply.push_str("@-1"),
                BackgroundColor::Explicit(rgba)
                    if rgba.alpha != 255 || matches!(target, Target::Transparent(_)) =>
                {
                    write!(reply, "@{}", f32::from(rgba.alpha) / 255.).unwrap();
                }
                _ => {}
            }
        }
    }
    if let Some(next) = next {
        dynamic_color::commit(colors, screens, next);
    }
    if !reply.is_empty() {
        write_color_reply(output, c1_mode, terminator, format_args!("21{reply}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn batch_observes_writes_resets_and_dynamic_settings_in_order() {
        let mut term = TestTerm::new_80x24();
        let mut theme = term.colors.base_palette.clone();
        theme.cursor = Some(Srgb::new(1, 2, 3));
        term.set_palette(theme);
        term.process(
            b"\x1b]21;cursor=;cursor=?;cursor;cursor=?;foreground=Green;foreground=?;\
            nonsense=?;255=rgbi:3/-2/0.5;255=?;255=;255=?\x1b\\",
        );
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]21;cursor=;cursor=rgb:01/02/03;foreground=rgb:00/ff/00;\
            unknown=bm9uc2Vuc2U;255=rgb:ff/00/80;255=rgb:ee/ee/ee\x1b\\"
        );
    }

    #[test]
    fn mixed_case_rgbi_clamps_only_in_kitty_color() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]21;9=RgBi:3/-2/0.5;9=?\x07");
        assert_eq!(term.take_pending_output(), b"\x1b]21;9=rgb:ff/00/80\x07");
        term.process(b"\x1b]4;9;RgBi:0/2/0\x07\x1b]4;9;?\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]4;9;rgb:ffff/0000/8080\x07"
        );
        term.process(b"\x1b]4;9;rGbI:0/0.5/1\x07\x1b]4;9;?\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]4;9;rgb:0000/8080/ffff\x07"
        );
    }

    #[test]
    fn invalid_fields_do_not_replace_colors_or_swallow_following_queries() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]21;5=blue;5=red@NaN;256=?;5=?;cursor=red@2;cursor=?;bogus=red\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]21;unknown=MjU2;5=rgb:00/00/ff;cursor=rgb:ff/00/00;unknown=Ym9ndXM\x07"
        );
        term.process(b"\x1b[11#P\x1b[1;2#P\x1b[#Q\x1b[#R");
        assert_eq!(term.take_pending_output(), b"\x1b[?0;0#Q");
    }

    #[test]
    fn echoed_unknown_color_errors_do_not_generate_replies() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]21;unknown=?;=?\x07");
        let reply = term.take_pending_output();
        assert_eq!(reply, b"\x1b]21;unknown=dW5rbm93bg;unknown=\x07");
        term.process(&reply);
        assert!(term.take_pending_output().is_empty());

        term.process(b"\x1b]21;unknown=dW5rbm93bg;5=blue;5=?\x07");
        assert_eq!(term.take_pending_output(), b"\x1b]21;5=rgb:00/00/ff\x07");
    }

    #[test]
    fn empty_assignments_restore_configured_defaults_and_indices() {
        let mut term = TestTerm::new_80x24();
        term.process(
            b"\x1b]21;foreground=red;background=blue;5=green;foreground=;background=;5=\x07",
        );
        assert_eq!(*term.colors.palette, term.colors.base_palette);
    }

    #[test]
    fn batch_queries_follow_dec_text_assignment() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1;2;3,|\x1b]21;2=red@0;foreground=?;cursor=;foreground=?\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]21;foreground=rgb:ff/00/00@0;foreground=rgb:ff/00/00@0\x07"
        );
        assert_eq!(term.colors.palette.fg, Srgb::new(255, 0, 0));
    }

    #[test]
    fn transparent_rules_and_special_colors_round_trip_over_split_input() {
        let mut term = TestTerm::new_80x24();
        let bytes = b"\x1b]21;transparent_background_color1=#123456@-1;\
            transparent_background_color7=red@1;selection_foreground=gray50;\
            selection_background=blue;cursor_text=white;visual_bell=red@0;\
            transparent_background_color1=?;transparent_background_color7=?;\
            selection_foreground=?;selection_background=?;cursor_text=?;visual_bell=?\x07";
        for byte in bytes {
            term.process(&[*byte]);
        }
        assert_eq!(term.take_pending_output(),
            b"\x1b]21;transparent_background_color1=rgb:12/34/56@-1;\
            transparent_background_color7=rgb:ff/00/00@1;selection_foreground=rgb:7f/7f/7f;\
            selection_background=rgb:00/00/ff;cursor_text=rgb:ff/ff/ff;visual_bell=rgb:ff/00/00@0\x07");
    }

    #[test]
    fn invalid_transparent_opacity_preserves_the_previous_rule() {
        let mut term = TestTerm::new_80x24();
        term.process(
            b"\x1b]21;transparent_background_color1=blue@0.5;transparent_background_color1=?\x07",
        );
        let expected = term.take_pending_output();
        assert_eq!(
            expected,
            b"\x1b]21;transparent_background_color1=rgb:00/00/ff@0.5019608\x07"
        );

        for invalid in ["NaN", "-inf", "-invalid", ""] {
            term.process(
                format!(
                    "\x1b]21;transparent_background_color1=red@{invalid};\
                     transparent_background_color1=?\x07"
                )
                .as_bytes(),
            );
            assert_eq!(term.take_pending_output(), expected);
        }
    }

    #[test]
    fn stack_shares_numbered_slots_and_preserves_inheritance() {
        let mut term = TestTerm::new_80x24();
        term.process(
            b"\x1b]21;1=red@0.5;cursor=;selection_background=blue\x07\
            \x1b]30001\x07\x1b]4;1;#ffffff\x07\x1b[2#P\x1b[#R",
        );
        assert_eq!(term.take_pending_output(), b"\x1b[?0;1#Q");
        let mut theme = term.colors.base_palette.clone();
        theme.bg = Srgb::new(11, 22, 33);
        term.set_palette(theme);
        term.process(b"\x1b]21;background=red;selection_background;cursor=green\x07\x1b[#Q");
        assert_eq!(
            term.colors.runtime_colors.indexed(1),
            Some(Srgba::new(255, 0, 0, 128))
        );
        assert_eq!(term.colors.palette.bg, Srgb::new(11, 22, 33));
        assert_eq!(term.colors.palette.selection_bg, Some(Srgb::new(0, 0, 255)));
        assert_eq!(term.colors.palette.cursor, None);
        term.process(b"\x1b[2#Q\x1b[#P\x1b]21;1=red\x07\x1b]30101\x07\x1b[#R");
        assert_eq!(
            term.colors.palette.indexed_color(1),
            Srgb::new(255, 255, 255)
        );
        assert_eq!(term.take_pending_output(), b"\x1b[?0;0#Q");
    }

    #[test]
    fn stack_report_uses_private_prefix_with_eight_bit_csi() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b G\x1b[#P\x1b[#R");
        assert_eq!(term.take_pending_output(), b"\x9b?0;1#Q");
    }

    #[test]
    fn stack_discards_oldest_and_hard_reset_clears_slots() {
        let mut term = TestTerm::new_80x24();
        for i in 0..11 {
            term.process(format!("\x1b]21;2=#0000{i:02x}\x07\x1b[#P").as_bytes());
        }
        term.process(b"\x1b[#R\x1b[1#Q");
        assert_eq!(term.take_pending_output(), b"\x1b[?9;10#Q");
        assert_eq!(term.colors.palette.indexed_color(2), Srgb::new(0, 0, 1));
        term.process(b"\x1bc\x1b[1#Q\x1b]30101\x07\x1b[#R");
        assert_eq!(term.take_pending_output(), b"\x1b[?0;0#Q");
        assert_eq!(
            term.colors.palette.indexed_color(2),
            term.colors.base_palette.indexed_color(2)
        );
    }
}
