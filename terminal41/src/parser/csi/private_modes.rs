#![allow(clippy::too_many_arguments)]

use std::time::Instant;

use crate::ColorPalette;
use crate::CursorStyle;
use crate::DecColorState;
use crate::MouseEncoding;
use crate::MouseTracking;
use crate::Screen;
use crate::TerminalModes;
use crate::Viewport;
use crate::charset;
use crate::io::mouse::apply_mouse_mode;
use crate::mode;
use crate::parser::sync_screen_erase_defaults;
use crate::report::TextAreaSize;
use crate::report::write_visibility_report;
use crate::screen;

pub(super) fn set_left_right_margin_mode(
    modes: &mut TerminalModes,
    screens: [&mut Screen; 2],
    viewport: &Viewport,
    enable: bool,
) {
    modes.declrmm = enable;
    if !enable {
        for screen in screens {
            screen.left_margin = 0;
            screen.right_margin = viewport.cols.saturating_sub(1);
        }
    }
}

pub(super) fn set_national_replacement_mode(
    modes: &mut TerminalModes,
    screens: [&mut Screen; 2],
    enable: bool,
) {
    modes.decnrcm = enable;
    for screen in screens {
        screen.nrc_mode = enable;
        screen.charset = charset::CharsetState::new();
    }
}

pub(super) fn apply_private_mode(
    modes: &mut TerminalModes,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    on_alt_screen: &mut bool,
    saved_alt_cursor_style: &mut Option<CursorStyle>,
    cursor_style: &mut CursorStyle,
    dec_color: &mut DecColorState,
    palette: &ColorPalette,
    mode: mode::PrivateMode,
    enable: bool,
    view_hidden: bool,
    cell_dimensions: (u32, u32),
    output: &mut Vec<u8>,
) {
    if mode == mode::PrivateMode::Decanm {
        modes.vt52_mode = !enable;
    } else if mode == mode::PrivateMode::Decscnm {
        modes.screen_reverse = enable;
    } else if mode == mode::PrivateMode::Decarm {
        modes.decarm = enable;
    } else if mode == mode::PrivateMode::Att610Blink {
        cursor_style.blink = enable;
    } else if mode == mode::PrivateMode::Decncsm {
        modes.decncsm = enable;
    } else if mode == mode::PrivateMode::Declrmm {
        set_left_right_margin_mode(modes, [screen, stash], viewport, enable);
    } else if mode == mode::PrivateMode::Decnrcm {
        set_national_replacement_mode(modes, [screen, stash], enable);
    } else if mode == mode::PrivateMode::BracketedPaste {
        modes.bracketed_paste = enable;
    } else if mode == mode::PrivateMode::AlternateScroll {
        modes.alternate_scroll = enable;
    } else if mode == mode::PrivateMode::FocusReporting {
        modes.focus_reporting = enable;
    } else if mode == mode::PrivateMode::SynchronizedUpdate {
        if enable {
            modes
                .synchronized_update_since
                .get_or_insert_with(Instant::now);
        } else {
            modes.synchronized_update_since = None;
        }
    } else if mode == mode::PrivateMode::Grapheme {
        modes.grapheme_mode = enable;
    } else if mode == mode::PrivateMode::ColorSchemeReporting {
        modes.color_scheme_reporting = enable;
    } else if mode == mode::PrivateMode::VisibilityReporting {
        modes.visibility_reporting = enable;
        if enable {
            write_visibility_report(output, modes.c1_mode, view_hidden);
        }
    } else if mode == mode::PrivateMode::InBandResize {
        modes.in_band_resize = enable.then(|| TextAreaSize::new(viewport, cell_dimensions));
        if let Some(size) = modes.in_band_resize {
            size.write_resize_report(modes.c1_mode, output);
        }
    } else if mode == mode::PrivateMode::AllowDeccolm {
        modes.allow_deccolm = enable;
    } else if mode == mode::PrivateMode::Decatcum {
        dec_color.alternate_underline_text = enable;
    } else if mode == mode::PrivateMode::Decatcbm {
        dec_color.alternate_blink_text = enable;
    } else if mode == mode::PrivateMode::Decbbsm {
        dec_color.bold_blink_affects_background = enable;
    } else if mode == mode::PrivateMode::Dececm {
        dec_color.erase_to_screen = enable;
        for screen in [&mut *screen, &mut *stash] {
            sync_screen_erase_defaults(screen, dec_color);
        }
    } else if mode == mode::PrivateMode::Deccolm {
    } else if !apply_mouse_mode(
        mode,
        enable,
        &mut modes.mouse_tracking,
        &mut modes.mouse_encoding,
    ) {
        apply_screen_private_mode(
            mode,
            enable,
            screen,
            stash,
            viewport,
            on_alt_screen,
            saved_alt_cursor_style,
            cursor_style,
            palette,
        );
        for screen in [&mut *screen, &mut *stash] {
            sync_screen_erase_defaults(screen, dec_color);
        }
    }
}

fn apply_screen_private_mode(
    mode: mode::PrivateMode,
    enable: bool,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    on_alt_screen: &mut bool,
    saved_alt_cursor_style: &mut Option<CursorStyle>,
    cursor_style: &mut CursorStyle,
    palette: &ColorPalette,
) {
    if mode != mode::PrivateMode::AltScreenSave {
        screen::set_private_mode(
            mode,
            enable,
            screen,
            stash,
            viewport,
            on_alt_screen,
            palette,
        );
        return;
    }

    if enable && !*on_alt_screen {
        *saved_alt_cursor_style = Some(*cursor_style);
    }
    let saved = (!enable && *on_alt_screen)
        .then(|| saved_alt_cursor_style.take())
        .flatten();
    screen::set_private_mode(
        mode,
        enable,
        screen,
        stash,
        viewport,
        on_alt_screen,
        palette,
    );
    if let Some(style) = saved {
        *cursor_style = style;
    }
}

pub(super) fn query_private_mode(
    modes: &TerminalModes,
    screen: &Screen,
    on_alt_screen: bool,
    dec_color: &DecColorState,
    cursor_style: &CursorStyle,
    mode: mode::PrivateMode,
) -> u8 {
    let enabled = match mode {
        mode::PrivateMode::Decanm => !modes.vt52_mode,
        mode::PrivateMode::Decscnm => modes.screen_reverse,
        mode::PrivateMode::Decarm => modes.decarm,
        mode::PrivateMode::Att610Blink => cursor_style.blink,
        mode::PrivateMode::Declrmm => modes.declrmm,
        mode::PrivateMode::Decnrcm => modes.decnrcm,
        mode::PrivateMode::Decncsm => modes.decncsm,
        mode::PrivateMode::Decckm => screen.app_cursor_keys,
        mode::PrivateMode::Decom => screen.origin_mode,
        mode::PrivateMode::Decawm => screen.autowrap,
        mode::PrivateMode::AllowDeccolm => modes.allow_deccolm,
        mode::PrivateMode::Deccolm => modes.deccolm_saved_cols.is_some(),
        mode::PrivateMode::Decatcum => dec_color.alternate_underline_text,
        mode::PrivateMode::Decatcbm => dec_color.alternate_blink_text,
        mode::PrivateMode::Decbbsm => dec_color.bold_blink_affects_background,
        mode::PrivateMode::Dececm => dec_color.erase_to_screen,
        mode::PrivateMode::Dectcem => screen.cursor_visible,
        mode::PrivateMode::Decnkm => screen.app_keypad,
        mode::PrivateMode::AltScreen
        | mode::PrivateMode::AltScreenClear
        | mode::PrivateMode::AltScreenSave => on_alt_screen,
        mode::PrivateMode::X10Mouse => modes.mouse_tracking == MouseTracking::X10,
        mode::PrivateMode::NormalMouse => modes.mouse_tracking == MouseTracking::Normal,
        mode::PrivateMode::ButtonEventMouse => modes.mouse_tracking == MouseTracking::ButtonEvent,
        mode::PrivateMode::AnyEventMouse => modes.mouse_tracking == MouseTracking::AnyEvent,
        mode::PrivateMode::FocusReporting => modes.focus_reporting,
        mode::PrivateMode::Utf8Mouse => modes.mouse_encoding == MouseEncoding::Utf8,
        mode::PrivateMode::SgrMouse => modes.mouse_encoding == MouseEncoding::Sgr,
        mode::PrivateMode::AlternateScroll => modes.alternate_scroll,
        mode::PrivateMode::UrxvtMouse => modes.mouse_encoding == MouseEncoding::Urxvt,
        mode::PrivateMode::SgrPixelsMouse => modes.mouse_encoding == MouseEncoding::SgrPixels,
        mode::PrivateMode::SaveCursor => screen.saved_cursor.is_some(),
        mode::PrivateMode::BracketedPaste => modes.bracketed_paste,
        mode::PrivateMode::SynchronizedUpdate => {
            crate::host::synchronized_update_active(modes.synchronized_update_since)
        }
        mode::PrivateMode::Grapheme => modes.grapheme_mode,
        mode::PrivateMode::ColorSchemeReporting => modes.color_scheme_reporting,
        mode::PrivateMode::VisibilityReporting => modes.visibility_reporting,
        mode::PrivateMode::InBandResize => modes.in_band_resize.is_some(),
    };
    if enabled { 1 } else { 2 }
}

pub(super) fn query_private_mode_by_id(
    modes: &TerminalModes,
    screen: &Screen,
    on_alt_screen: bool,
    dec_color: &DecColorState,
    cursor_style: &CursorStyle,
    ps: u16,
) -> u8 {
    if ps == 60 {
        return 4;
    }
    let Ok(mode) = mode::PrivateMode::try_from(ps) else {
        return 0;
    };
    query_private_mode(modes, screen, on_alt_screen, dec_color, cursor_style, mode)
}

fn query_ansi_mode(
    modes: &TerminalModes,
    mode: mode::AnsiMode,
) -> u8 {
    match mode {
        mode::AnsiMode::Irm => {
            if modes.insert_mode {
                1
            } else {
                2
            }
        }
        mode::AnsiMode::Lnm => {
            if modes.newline_mode {
                1
            } else {
                2
            }
        }
    }
}

pub(super) fn query_ansi_mode_by_id(
    modes: &TerminalModes,
    ps: u16,
) -> u8 {
    // These recognized modes are permanently reset.
    if matches!(ps, 1 | 5 | 7 | 10 | 11 | 13 | 14 | 15 | 16 | 17 | 18 | 19) {
        return 4;
    }
    let Ok(mode) = mode::AnsiMode::try_from(ps) else {
        return 0;
    };
    query_ansi_mode(modes, mode)
}
