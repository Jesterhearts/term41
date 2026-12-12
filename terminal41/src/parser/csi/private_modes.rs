#![allow(clippy::too_many_arguments)]

use std::time::Instant;

use crate::ColorPalette;
use crate::CursorStyle;
use crate::DecColorState;
use crate::MouseEncoding;
use crate::MouseTracking;
use crate::Screen;
use crate::TerminalEffects;
use crate::TerminalModes;
use crate::Viewport;
use crate::charset;
use crate::control::ControlState;
use crate::control::ScreenBuffers;
use crate::io::mouse::apply_mouse_mode;
use crate::metadata::TerminalMetadata;
use crate::mode;
use crate::mode::PrivateMode;
use crate::parser::BorrowedParams;
use crate::parser::sync_screen_erase_defaults;
use crate::report::TextAreaSize;
use crate::report::write_visibility_report;
use crate::screen;

pub(super) enum PrivateModeOperation {
    Set(bool),
    Save,
    Restore,
}

pub(super) fn apply_private_modes(
    mut state: ControlState<'_>,
    params: BorrowedParams<'_>,
    operation: PrivateModeOperation,
    effects: &mut TerminalEffects,
) {
    let modes = params
        .iter()
        .filter_map(|group| group.first())
        .filter_map(|&value| PrivateMode::try_from(value).ok());
    for mode in modes {
        let enable = match operation {
            PrivateModeOperation::Set(enable) => enable,
            PrivateModeOperation::Save => {
                let enabled = private_mode_enabled(&state, mode);
                state.saved_modes.insert(mode, enabled);
                continue;
            }
            PrivateModeOperation::Restore => {
                let Some(enable) = private_mode_to_restore(&state, mode) else {
                    continue;
                };
                enable
            }
        };
        if mode == PrivateMode::Deccolm {
            if state.protocol.feature_permissions.host_resize {
                apply_deccolm(
                    &mut state.screens,
                    state.modes,
                    state.metadata,
                    enable,
                    &mut effects.resize_request,
                );
            }
        } else {
            apply_private_mode(&mut state, mode, enable, &mut effects.host_bytes);
        }
    }
}

fn private_mode_enabled(
    state: &ControlState<'_>,
    mode: PrivateMode,
) -> bool {
    is_private_mode_enabled(
        state.modes,
        state.screens.active,
        *state.screens.on_alt_screen,
        state.colors.dec,
        state.cursor.current,
        mode,
    )
}

fn private_mode_to_restore(
    state: &ControlState<'_>,
    mode: PrivateMode,
) -> Option<bool> {
    let saved = *state.saved_modes.get(&mode)?;
    let needs_restore = match mode {
        // Reapplying these modes can switch buffers, clear text, or emit a
        // report.
        PrivateMode::AltScreen
        | PrivateMode::AltScreenClear
        | PrivateMode::AltScreenSave
        | PrivateMode::VisibilityReporting => saved != private_mode_enabled(state, mode),
        _ => true,
    };
    needs_restore.then_some(saved)
}

fn apply_deccolm(
    screens: &mut ScreenBuffers<'_>,
    modes: &mut TerminalModes,
    metadata: &mut TerminalMetadata,
    enable: bool,
    pending_resize: &mut Option<(u32, u32)>,
) {
    if !modes.allow_deccolm || enable == modes.deccolm_saved_cols.is_some() {
        return;
    }
    let ScreenBuffers {
        active: screen,
        stash,
        viewport,
        on_alt_screen,
        ..
    } = screens;
    let old_cols = viewport.cols;
    let new_cols = if enable {
        modes.deccolm_saved_cols = Some(old_cols);
        132
    } else {
        modes.deccolm_saved_cols.take().unwrap_or(old_cols)
    };
    let rows = viewport.rows;
    let host_rows = rows + screen::status_line_rows(screen);
    let primary_is_active = !**on_alt_screen;
    for (screen, primary) in [
        (&mut **screen, primary_is_active),
        (&mut **stash, !primary_is_active),
    ] {
        let screen_rows = host_rows.saturating_sub(screen::status_line_rows(screen));
        screen::resize_screen(
            screen,
            old_cols,
            screen_rows,
            new_cols,
            screen_rows,
            primary.then_some(&mut *metadata),
        );
    }
    viewport.cols = new_cols;
    *pending_resize = Some((new_cols, host_rows));
    if !modes.decncsm {
        screen::clear_visible(screen, viewport);
    }
    screen.scroll_top = 0;
    screen.scroll_bottom = rows.saturating_sub(1);
    screen.left_margin = 0;
    screen.right_margin = new_cols.saturating_sub(1);
    screen.cursor = screen::grid::Cursor::default();
}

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

fn apply_private_mode(
    state: &mut ControlState<'_>,
    mode: PrivateMode,
    enable: bool,
    output: &mut Vec<u8>,
) {
    let modes = &mut *state.modes;
    let ScreenBuffers {
        active: screen,
        stash,
        viewport,
        on_alt_screen,
        cell_width,
        cell_height,
        ..
    } = &mut state.screens;
    let cursor_style = &mut *state.cursor.current;
    let saved_alt_cursor_style = &mut *state.cursor.saved_alt;
    let dec_color = &mut *state.colors.dec;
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
            write_visibility_report(output, modes.c1_mode, state.view_hidden);
        }
    } else if mode == mode::PrivateMode::InBandResize {
        modes.in_band_resize =
            enable.then(|| TextAreaSize::new(viewport, (*cell_width, *cell_height)));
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
        for screen in [&mut **screen, &mut **stash] {
            sync_screen_erase_defaults(screen, dec_color);
        }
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
            state.colors.palette,
        );
        for screen in [&mut **screen, &mut **stash] {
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

fn is_private_mode_enabled(
    modes: &TerminalModes,
    screen: &Screen,
    on_alt_screen: bool,
    dec_color: &DecColorState,
    cursor_style: &CursorStyle,
    mode: mode::PrivateMode,
) -> bool {
    match mode {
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
    }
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
    if is_private_mode_enabled(modes, screen, on_alt_screen, dec_color, cursor_style, mode) {
        1
    } else {
        2
    }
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
