#![allow(clippy::too_many_arguments)]

use std::time::Instant;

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
use crate::io::mouse::set_encoding_mode;
use crate::io::mouse::set_tracking_mode;
use crate::metadata::TerminalMetadata;
use crate::mode;
use crate::mode::PrivateMode;
use crate::parser::BorrowedParams;
use crate::parser::sync_screen_erase_defaults;
use crate::report::TextAreaSize;
use crate::report::write_visibility_report;
use crate::screen;
use crate::screen::ScreenPrivateMode;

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
        apply_private_mode(&mut state, mode, enable, effects);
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
    effects: &mut TerminalEffects,
) {
    let modes = &mut *state.modes;
    let screens = &mut state.screens;
    let dec_color = &mut *state.colors.dec;
    match mode {
        PrivateMode::Decanm => modes.vt52_mode = !enable,
        PrivateMode::Deccolm => {
            if state.protocol.feature_permissions.host_resize {
                apply_deccolm(
                    screens,
                    modes,
                    state.metadata,
                    enable,
                    &mut effects.resize_request,
                );
            }
        }
        PrivateMode::Decscnm => modes.screen_reverse = enable,
        PrivateMode::Decarm => modes.decarm = enable,
        PrivateMode::Att610Blink => state.cursor.current.blink = enable,
        PrivateMode::Decncsm => modes.decncsm = enable,
        PrivateMode::Declrmm => {
            set_left_right_margin_mode(
                modes,
                [screens.active, screens.stash],
                screens.viewport,
                enable,
            );
        }
        PrivateMode::Decnrcm => {
            set_national_replacement_mode(modes, [screens.active, screens.stash], enable);
        }
        PrivateMode::BracketedPaste => modes.bracketed_paste = enable,
        PrivateMode::AlternateScroll => modes.alternate_scroll = enable,
        PrivateMode::FocusReporting => modes.focus_reporting = enable,
        PrivateMode::SynchronizedUpdate => {
            if enable {
                modes
                    .synchronized_update_since
                    .get_or_insert_with(Instant::now);
            } else {
                modes.synchronized_update_since = None;
            }
        }
        PrivateMode::Grapheme => modes.grapheme_mode = enable,
        PrivateMode::ColorSchemeReporting => modes.color_scheme_reporting = enable,
        PrivateMode::VisibilityReporting => {
            modes.visibility_reporting = enable;
            if enable {
                write_visibility_report(&mut effects.host_bytes, modes.c1_mode, state.view_hidden);
            }
        }
        PrivateMode::InBandResize => {
            modes.in_band_resize = enable.then(|| {
                TextAreaSize::new(screens.viewport, (screens.cell_width, screens.cell_height))
            });
            if let Some(size) = modes.in_band_resize {
                size.write_resize_report(modes.c1_mode, &mut effects.host_bytes);
            }
        }
        PrivateMode::AllowDeccolm => modes.allow_deccolm = enable,
        PrivateMode::Decatcum => dec_color.alternate_underline_text = enable,
        PrivateMode::Decatcbm => dec_color.alternate_blink_text = enable,
        PrivateMode::Decbbsm => dec_color.bold_blink_affects_background = enable,
        PrivateMode::Dececm => {
            dec_color.erase_to_screen = enable;
            sync_erase_defaults(screens, dec_color);
        }
        PrivateMode::X10Mouse => {
            set_tracking_mode(&mut modes.mouse_tracking, MouseTracking::X10, enable)
        }
        PrivateMode::NormalMouse => {
            set_tracking_mode(&mut modes.mouse_tracking, MouseTracking::Normal, enable)
        }
        PrivateMode::ButtonEventMouse => set_tracking_mode(
            &mut modes.mouse_tracking,
            MouseTracking::ButtonEvent,
            enable,
        ),
        PrivateMode::AnyEventMouse => {
            set_tracking_mode(&mut modes.mouse_tracking, MouseTracking::AnyEvent, enable)
        }
        PrivateMode::Utf8Mouse => {
            set_encoding_mode(&mut modes.mouse_encoding, MouseEncoding::Utf8, enable)
        }
        PrivateMode::SgrMouse => {
            set_encoding_mode(&mut modes.mouse_encoding, MouseEncoding::Sgr, enable)
        }
        PrivateMode::UrxvtMouse => {
            set_encoding_mode(&mut modes.mouse_encoding, MouseEncoding::Urxvt, enable)
        }
        PrivateMode::SgrPixelsMouse => {
            set_encoding_mode(&mut modes.mouse_encoding, MouseEncoding::SgrPixels, enable)
        }
        PrivateMode::Decckm => {
            apply_screen_private_mode(state, ScreenPrivateMode::CursorKeys, enable)
        }
        PrivateMode::Decom => apply_screen_private_mode(state, ScreenPrivateMode::Origin, enable),
        PrivateMode::Decawm => {
            apply_screen_private_mode(state, ScreenPrivateMode::Autowrap, enable)
        }
        PrivateMode::Decnkm => apply_screen_private_mode(state, ScreenPrivateMode::Keypad, enable),
        PrivateMode::Dectcem => {
            apply_screen_private_mode(state, ScreenPrivateMode::CursorVisible, enable)
        }
        PrivateMode::AltScreen => {
            apply_screen_private_mode(state, ScreenPrivateMode::AltScreen, enable)
        }
        PrivateMode::AltScreenClear => {
            apply_screen_private_mode(state, ScreenPrivateMode::AltScreenClear, enable)
        }
        PrivateMode::SaveCursor => {
            apply_screen_private_mode(state, ScreenPrivateMode::SaveCursor, enable)
        }
        PrivateMode::AltScreenSave => {
            apply_screen_private_mode(state, ScreenPrivateMode::AltScreenSave, enable)
        }
    }
}

fn sync_erase_defaults(
    screens: &mut ScreenBuffers<'_>,
    dec_color: &DecColorState,
) {
    for screen in [&mut *screens.active, &mut *screens.stash] {
        sync_screen_erase_defaults(screen, dec_color);
    }
}

fn apply_screen_private_mode(
    state: &mut ControlState<'_>,
    mode: ScreenPrivateMode,
    enable: bool,
) {
    let screens = &mut state.screens;
    let switching_with_cursor_save = mode == ScreenPrivateMode::AltScreenSave;
    if switching_with_cursor_save && enable && !*screens.on_alt_screen {
        *state.cursor.saved_alt = Some(*state.cursor.current);
    }
    let saved = if switching_with_cursor_save && !enable && *screens.on_alt_screen {
        state.cursor.saved_alt.take()
    } else {
        None
    };

    screen::set_private_mode(
        mode,
        enable,
        screens.active,
        screens.stash,
        screens.viewport,
        screens.on_alt_screen,
        state.colors.palette,
    );
    if let Some(style) = saved {
        *state.cursor.current = style;
    }
    sync_erase_defaults(screens, state.colors.dec);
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
