use super::private_modes::PrivateModeOperation;
use super::private_modes::apply_private_modes;
use super::private_modes::query_private_mode_by_id;
use crate::TerminalEffects;
use crate::TerminalModes;
use crate::conformance;
use crate::control::ControlState;
use crate::io::keyboard::handle_kitty_keyboard_groups;
use crate::mode;
use crate::parser::ModeAction;

pub(super) fn apply(
    state: ControlState<'_>,
    action: ModeAction<'_>,
    effects: &mut TerminalEffects,
) {
    let modes = &mut *state.modes;
    let pending_output = &mut effects.host_bytes;
    match action {
        ModeAction::SetAnsiModes {
            enable,
            modes: mode_ids,
        } => {
            for m in mode_ids
                .iter()
                .filter_map(|group| mode::AnsiMode::try_from(group[0]).ok())
            {
                match m {
                    mode::AnsiMode::Irm => modes.insert_mode = enable,
                    mode::AnsiMode::Kam => modes.keyboard_locked = enable,
                    mode::AnsiMode::Srm => modes.local_echo = !enable,
                    mode::AnsiMode::Lnm => modes.newline_mode = enable,
                }
            }
        }
        ModeAction::SetPrivateModes { enable, modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Set(enable), effects);
        }
        ModeAction::SavePrivateModes { modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Save, effects);
        }
        ModeAction::RestorePrivateModes { modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Restore, effects);
        }
        ModeAction::ShiftEscape(enable) => {
            modes.shift_escape = modes.allow_shift_escape && enable;
        }
        ModeAction::ModifyOtherKeys(Some(level)) => modes.legacy_keys.modify_other_keys = level,
        ModeAction::ModifyOtherKeys(None) => {
            let level = modes.legacy_keys.modify_other_keys as u8;
            conformance::write_csi(pending_output, modes.c1_mode, format_args!(">4;{level}m"));
        }
        ModeAction::KittyKeyboard {
            intermediate,
            params,
        } => {
            handle_kitty_keyboard_groups(
                intermediate,
                params,
                state.keyboard,
                modes.c1_mode,
                pending_output,
            );
        }
    }
}

fn query_ansi_mode(
    modes: &TerminalModes,
    mode: mode::AnsiMode,
) -> u8 {
    let enabled = match mode {
        mode::AnsiMode::Kam => modes.keyboard_locked,
        mode::AnsiMode::Irm => modes.insert_mode,
        mode::AnsiMode::Srm => !modes.local_echo,
        mode::AnsiMode::Lnm => modes.newline_mode,
    };
    if enabled { 1 } else { 2 }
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

pub(super) fn report_private(
    state: ControlState<'_>,
    ps: u16,
    output: &mut Vec<u8>,
) {
    let screen = state.screens.active;
    let modes = state.modes;
    let pm = query_private_mode_by_id(
        modes,
        screen,
        screen.is_alternate,
        state.colors.dec,
        state.cursor.current,
        ps,
    );
    conformance::write_csi(output, modes.c1_mode, format_args!("?{ps};{pm}$y"));
}

pub(super) fn report_ansi(
    modes: &TerminalModes,
    ps: u16,
    output: &mut Vec<u8>,
) {
    let pm = query_ansi_mode_by_id(modes, ps);
    conformance::write_csi(output, modes.c1_mode, format_args!("{ps};{pm}$y"));
}
