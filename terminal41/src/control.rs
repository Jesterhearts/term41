//! Borrowed state groups for terminal control-sequence application.

use std::collections::HashMap;
use std::sync::Arc;

use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalModes;
use crate::TerminalProtocolState;
use crate::metadata::TerminalMetadata;
use crate::mode::PrivateMode;
use crate::screen;

pub(crate) struct ScreenBuffers<'a> {
    pub active: &'a mut crate::Screen,
    pub stash: &'a mut crate::Screen,
    pub viewport: &'a mut crate::Viewport,
    pub primary_scroll_offset: Option<&'a mut u32>,
    pub default_status_display: &'a mut crate::StatusDisplayKind,
    pub cell_width: u32,
    pub cell_height: u32,
}

pub(crate) struct CursorStyles<'a> {
    pub default: crate::CursorStyle,
    pub current: &'a mut crate::CursorStyle,
    pub saved_alt: &'a mut Option<crate::CursorStyle>,
}

pub(crate) struct TerminalColors<'a> {
    pub stack: &'a mut crate::dynamic_color::ColorStack,
    pub palette: &'a mut Arc<crate::ColorPalette>,
    pub base: &'a crate::ColorPalette,
    pub dec: &'a mut Arc<crate::DecColorState>,
    pub overrides: &'a mut Arc<crate::RuntimeColorOverrides>,
}

pub(crate) struct ControlState<'a> {
    pub screens: ScreenBuffers<'a>,
    pub cursor: CursorStyles<'a>,
    pub colors: TerminalColors<'a>,
    pub modes: &'a mut TerminalModes,
    pub legacy_emoji_compatibility: crate::apply::EmojiPolicy,
    pub view_hidden: bool,
    pub keyboard: &'a mut crate::KittyKeyboardState,
    pub metadata: &'a mut TerminalMetadata,
    pub protocol: &'a mut TerminalProtocolState,
    shell_prompt_trust: &'a mut crate::prompt::trust::ShellPromptTrust,
    activity: &'a mut crate::activity::TerminalActivity,
    pub(crate) images: &'a mut crate::TerminalImageState,
    pub saved_modes: &'a mut HashMap<PrivateMode, bool>,
    pub vt52_cursor_addr: &'a mut crate::Vt52CursorAddr,
}

impl<'a> ControlState<'a> {
    pub fn new(terminal: &'a mut Terminal) -> Self {
        terminal.sync_scrollback_reset_epoch();
        let legacy_emoji_compatibility = crate::apply::emoji_policy(terminal);
        Self {
            screens: ScreenBuffers {
                active: &mut terminal.active,
                stash: &mut terminal.stash,
                viewport: &mut terminal.viewport,
                primary_scroll_offset: Some(&mut terminal.viewport_offset),
                default_status_display: &mut terminal.default_status_display,
                cell_width: terminal.metrics.cell_width,
                cell_height: terminal.metrics.cell_height,
            },
            cursor: CursorStyles {
                default: terminal.default_cursor_style,
                current: &mut terminal.cursor_style,
                saved_alt: &mut terminal.saved_alt_cursor_style,
            },
            colors: TerminalColors {
                stack: &mut terminal.colors.color_stack,
                palette: &mut terminal.colors.palette,
                base: &terminal.colors.base_palette,
                dec: &mut terminal.colors.dec_color,
                overrides: &mut terminal.colors.runtime_colors,
            },
            modes: &mut terminal.modes,
            legacy_emoji_compatibility,
            view_hidden: terminal.view_hidden,
            keyboard: &mut terminal.kitty_keyboard,
            metadata: &mut terminal.metadata,
            protocol: &mut terminal.protocol,
            shell_prompt_trust: &mut terminal.shell_prompt_trust,
            activity: &mut terminal.activity,
            images: &mut terminal.images,
            saved_modes: &mut terminal.saved_private_modes,
            vt52_cursor_addr: &mut terminal.vt52_cursor_addr,
        }
    }

    pub(crate) fn hard_reset(self) -> crate::C1Mode {
        self.shell_prompt_trust.reset_prompt();
        self.metadata.shell_revision += 1;
        self.metadata.right_prompt = Default::default();
        *self.colors.stack = Default::default();
        *self.activity = Default::default();
        self.images.cancel_iterm_upload();
        self.protocol.kitty_transfers.clear();
        self.protocol.notifications.clear();
        self.protocol.kitty_clipboard = Default::default();
        self.protocol.paste_grant = None;
        self.images.cancel_kitty_upload();
        self.images.screen_epoch = self.images.screen_epoch.wrapping_add(1);
        self.metadata.current_title = None;
        self.metadata.title_stack.clear();
        self.metadata.icon_title = None;
        self.metadata.icon_title_stack.clear();

        let ScreenBuffers {
            active,
            stash,
            viewport,
            default_status_display,
            ..
        } = self.screens;
        let TerminalColors {
            palette,
            base,
            dec,
            overrides,
            ..
        } = self.colors;
        let total_rows = viewport.rows + screen::status_line_rows(active);
        if active.is_alternate {
            std::mem::swap(active, stash);
        }
        crate::dynamic_color::reset_palette(base, overrides, dec, palette, [active, stash]);
        for screen in [&mut *active, stash] {
            screen::deactivate_page_memory(screen, viewport);
            screen.active_command_block_started = false;
            screen.cursor = screen::grid::Cursor::default();
            screen.note_scrollback_reset();
            screen.active_display = screen::ActiveDisplay::Main;
            screen.status_display = crate::StatusDisplayKind::None;
            screen.status_line = None;
            crate::apply_status_display_mode(
                screen,
                total_rows,
                viewport.cols,
                *default_status_display,
                palette,
                None,
                None,
            );
            let rows = total_rows
                .saturating_sub(screen::status_line_rows(screen))
                .max(1);
            let view = crate::Viewport { rows, ..*viewport };
            screen::reset_soft_state(screen, &view, palette, dec);
            screen::clear_visible(screen, &view);
        }
        viewport.rows = total_rows.saturating_sub(screen::status_line_rows(active));
        let modes = &mut *self.modes;
        *modes = TerminalModes {
            default_pointer: modes.default_pointer,
            grabbed_pointer: modes.grabbed_pointer,
            pointer: modes.default_pointer,
            s8c1t: modes.s8c1t,
            allow_shift_escape: modes.allow_shift_escape,
            alternate_scroll: modes.alternate_scroll,
            legacy_keys: crate::LegacyKeys {
                backspace_sends_bs: false,
                modify_other_keys: crate::ModifyOtherKeys::Off,
                ..modes.legacy_keys
            },
            ..TerminalModes::new()
        };
        modes.conformance_level = crate::ConformanceLevel::Level4;
        modes.select_c1(crate::C1Mode::SevenBit);
        *self.keyboard = crate::KittyKeyboardState::new();
        reset_modes_and_cursor(modes, self.cursor.current, self.cursor.default);
        *self.cursor.saved_alt = None;
        self.saved_modes.clear();
        self.metadata.current_prompt_row = None;
        self.metadata.shell_integration_phase = crate::ShellIntegrationPhase::None;
        *self.vt52_cursor_addr = crate::Vt52CursorAddr::Idle;
        self.protocol.macros.clear();
        self.protocol.udks.clear();
        self.protocol.drcs.clear();
        self.modes.c1_mode
    }
}

fn reset_modes_and_cursor(
    modes: &mut TerminalModes,
    cursor: &mut crate::CursorStyle,
    default_cursor: crate::CursorStyle,
) {
    modes.insert_mode = false;
    modes.keyboard_locked = false;
    modes.checksum_flags = 0;
    crate::locator::reset(modes);
    modes.legacy_keys.modify_other_keys = crate::ModifyOtherKeys::Off;
    modes.shift_escape = false;
    *cursor = default_cursor;
}

fn soft_reset(
    state: ControlState<'_>,
    conformance: Option<(crate::ConformanceLevel, crate::C1Mode)>,
) {
    let ScreenBuffers {
        active,
        stash,
        viewport,
        ..
    } = state.screens;
    if !active.autowrap {
        // The insertion column past the edge was not a pending wrap.
        active.cursor.col = screen::visible_cursor_column(active, viewport);
    }
    screen::deactivate_page_memory(active, viewport);
    crate::parser::set_left_right_margin_mode(state.modes, [active, stash], viewport, false);
    crate::parser::set_national_replacement_mode(state.modes, [active, stash], false);
    screen::reset_soft_state(active, viewport, state.colors.palette, state.colors.dec);
    // DECAUPSS assigns the same set to both screens.
    stash.upss = active.upss;
    reset_modes_and_cursor(state.modes, state.cursor.current, state.cursor.default);
    if let Some((level, c1_mode)) = conformance {
        state.modes.conformance_level = level;
        state.modes.select_c1(c1_mode);
        state.modes.vt52_mode = false;
    }
}

pub(crate) fn apply_reset(
    state: ControlState<'_>,
    action: crate::parser::ResetAction,
    output: &mut Vec<u8>,
) -> crate::dispatch::PendingApplication {
    use crate::dispatch::PendingApplication;
    use crate::parser::ResetAction;

    match action {
        ResetAction::SoftReset
            if state.modes.vt52_mode
                || !state.modes.conformance_level.supports_c1_negotiation() =>
        {
            return PendingApplication::None;
        }
        ResetAction::SoftReset => soft_reset(state, None),
        ResetAction::SetConformanceLevel { level, c1_mode } => {
            soft_reset(state, Some((level, c1_mode)))
        }
        ResetAction::ResetWithConfirmation { confirmation_param } => {
            let mode = state.hard_reset();
            if let Some(value) = confirmation_param {
                crate::conformance::write_csi(output, mode, format_args!("{value}*q"));
            }
        }
        ResetAction::SelfTest { requested_tests }
            if requested_tests.is_empty()
                || requested_tests.iter().any(|test| matches!(test, 0 | 1)) =>
        {
            state.hard_reset();
        }
        ResetAction::SelfTest { .. } => return PendingApplication::None,
    }
    PendingApplication::ResetTextEncoding
}

pub(crate) fn apply_esc(
    terminal: &mut Terminal,
    action: crate::parser::ParsedEscAction,
    effects: &mut TerminalEffects,
) -> crate::dispatch::PendingApplication {
    if matches!(action, crate::parser::ParsedEscAction::HardReset) {
        ControlState::new(terminal).hard_reset();
        return crate::dispatch::PendingApplication::ResetTextEncoding;
    }
    let on_alt_screen = terminal.on_alt_screen();
    crate::parser::esc_apply(
        action,
        &mut terminal.active,
        &terminal.viewport,
        on_alt_screen,
        &mut terminal.modes,
        &terminal.colors.palette,
        &terminal.colors.dec_color,
        &mut effects.host_bytes,
        &mut terminal.vt52_cursor_addr,
    );
    crate::dispatch::PendingApplication::None
}

#[cfg(test)]
#[test]
fn hard_reset_discards_pending_authenticated_prompt_execution() {
    use crate::test_support::TestTerm;

    for reset in [b"\x1bc".as_slice(), b"\x1b[41+p", b"\x1b[4;1y"] {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07");
        assert!(term.shell_prompt_awaiting_execution().is_some());

        term.process(reset);
        assert_eq!(term.shell_prompt_awaiting_execution(), None, "{reset:?}");
        term.process(b"\x1b]133;C;term41=local\x07");
        assert_eq!(term.last_executed_shell_prompt(), None);
    }
}
