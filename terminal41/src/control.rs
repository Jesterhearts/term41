//! Borrowed state groups for terminal control-sequence application.

use std::collections::HashMap;

use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalModes;
use crate::TerminalProtocolState;
use crate::metadata::TerminalMetadata;
use crate::mode::PrivateMode;

pub(crate) struct ScreenBuffers<'a> {
    pub active: &'a mut crate::Screen,
    pub stash: &'a mut crate::Screen,
    pub viewport: &'a mut crate::Viewport,
    pub on_alt_screen: &'a mut bool,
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
    pub palette: &'a mut crate::ColorPalette,
    pub base: &'a crate::ColorPalette,
    pub dec: &'a mut crate::DecColorState,
    pub overrides: &'a mut crate::RuntimeColorOverrides,
}

pub(crate) struct ControlState<'a> {
    pub screens: ScreenBuffers<'a>,
    pub cursor: CursorStyles<'a>,
    pub colors: TerminalColors<'a>,
    pub modes: &'a mut TerminalModes,
    pub view_hidden: bool,
    pub keyboard: &'a mut crate::KittyKeyboardState,
    pub metadata: &'a mut TerminalMetadata,
    pub protocol: &'a mut TerminalProtocolState,
    activity: &'a mut crate::activity::TerminalActivity,
    iterm_chunked: &'a mut image41::iterm::ChunkedTransmission,
    kitty_chunked: &'a mut image41::kitty::ChunkedTransmission,
    screen_epoch: &'a mut u64,
    pub saved_modes: &'a mut HashMap<PrivateMode, bool>,
    pub vt52_cursor_addr: &'a mut crate::Vt52CursorAddr,
}

impl<'a> ControlState<'a> {
    pub fn new(terminal: &'a mut Terminal) -> Self {
        Self {
            screens: ScreenBuffers {
                active: &mut terminal.active,
                stash: &mut terminal.stash,
                viewport: &mut terminal.viewport,
                on_alt_screen: &mut terminal.on_alt_screen,
                default_status_display: &mut terminal.default_status_display,
                cell_width: terminal.cell_width,
                cell_height: terminal.cell_height,
            },
            cursor: CursorStyles {
                default: terminal.default_cursor_style,
                current: &mut terminal.cursor_style,
                saved_alt: &mut terminal.saved_alt_cursor_style,
            },
            colors: TerminalColors {
                palette: &mut terminal.palette,
                base: &terminal.base_palette,
                dec: &mut terminal.dec_color,
                overrides: &mut terminal.runtime_colors,
            },
            modes: &mut terminal.modes,
            view_hidden: terminal.view_hidden,
            keyboard: &mut terminal.kitty_keyboard,
            metadata: &mut terminal.metadata,
            protocol: &mut terminal.protocol,
            activity: &mut terminal.activity,
            iterm_chunked: &mut terminal.images.iterm_chunked,
            kitty_chunked: &mut terminal.images.kitty_chunked,
            screen_epoch: &mut terminal.images.screen_epoch,
            saved_modes: &mut terminal.saved_private_modes,
            vt52_cursor_addr: &mut terminal.vt52_cursor_addr,
        }
    }

    pub(crate) fn hard_reset(self) {
        *self.activity = Default::default();
        self.iterm_chunked.cancel();
        self.protocol.kitty_transfers = Default::default();
        self.kitty_chunked.clear();
        *self.screen_epoch = self.screen_epoch.wrapping_add(1);
        crate::parser::apply_hard_reset_state()
            .screen(self.screens.active)
            .stash(self.screens.stash)
            .viewport(self.screens.viewport)
            .on_alt_screen(self.screens.on_alt_screen)
            .modes(self.modes)
            .kitty_keyboard(self.keyboard)
            .default_cursor_style(self.cursor.default)
            .cursor_style(self.cursor.current)
            .saved_alt_cursor_style(self.cursor.saved_alt)
            .current_title(&mut self.metadata.current_title)
            .title_stack(&mut self.metadata.title_stack)
            .saved_modes(self.saved_modes)
            .current_prompt_row(&mut self.metadata.current_prompt_row)
            .shell_integration_phase(&mut self.metadata.shell_integration_phase)
            .vt52_cursor_addr(self.vt52_cursor_addr)
            .palette(self.colors.palette)
            .base_palette(self.colors.base)
            .dec_color(self.colors.dec)
            .runtime_colors(self.colors.overrides)
            .default_status_display(self.screens.default_status_display)
            .macros(&mut self.protocol.macros)
            .udks(&mut self.protocol.udks)
            .drcs(&mut self.protocol.drcs)
            .conformance_level(crate::ConformanceLevel::Level4)
            .c1_mode(crate::C1Mode::SevenBit)
            .call();
    }
}

pub(crate) fn apply_csi(
    state: ControlState<'_>,
    action: crate::CsiAction<'_>,
    effects: &mut TerminalEffects,
) -> crate::dispatch::PendingApplication {
    match action {
        crate::CsiAction::Ignore => crate::dispatch::PendingApplication::None,
        crate::CsiAction::Special(special) => crate::dispatch::apply_special_csi()
            .special(special)
            .active(state.screens.active)
            .stash(state.screens.stash)
            .palette(state.colors.palette)
            .base_palette(state.colors.base)
            .dec_color(state.colors.dec)
            .runtime_colors(state.colors.overrides)
            .pending_output(&mut effects.host_bytes)
            .c1_mode(state.modes.c1_mode)
            .feature_permissions(&state.protocol.feature_permissions)
            .call(),
        crate::CsiAction::Parsed(action) => {
            use crate::parser::MainCsiAction;
            use crate::parser::ParsedCsiAction;
            use crate::parser::StatusLineCsiAction;

            match &action {
                ParsedCsiAction::ResetWithConfirmation { confirmation_param } => {
                    state.hard_reset();
                    if let Some(value) = confirmation_param {
                        crate::conformance::write_csi(
                            &mut effects.host_bytes,
                            crate::C1Mode::SevenBit,
                            format_args!("{value}*q"),
                        );
                    }
                    return crate::dispatch::PendingApplication::ResetTextEncoding;
                }
                ParsedCsiAction::Main(MainCsiAction::SelfTest { requested_tests }) => {
                    if requested_tests.is_empty()
                        || requested_tests.iter().any(|test| matches!(test, 0 | 1))
                    {
                        state.hard_reset();
                        return crate::dispatch::PendingApplication::ResetTextEncoding;
                    }
                    return crate::dispatch::PendingApplication::None;
                }
                _ => {}
            }
            let repeat = match action {
                ParsedCsiAction::Main(MainCsiAction::RepeatLastChar { count }) => {
                    Some((false, count.max(1)))
                }
                ParsedCsiAction::StatusLine(StatusLineCsiAction::RepeatLastChar { count }) => {
                    Some((true, count))
                }
                _ => None,
            };
            if let Some((status_line, remaining)) = repeat {
                return crate::dispatch::PendingApplication::Repeat {
                    status_line,
                    remaining,
                };
            }
            let reset_encoding = matches!(action, ParsedCsiAction::SetConformanceLevel { .. })
                || (matches!(action, ParsedCsiAction::SoftReset)
                    && !state.modes.vt52_mode
                    && state.modes.conformance_level.supports_c1_negotiation());
            crate::parser::csi_apply(state, action, effects);
            if reset_encoding {
                crate::dispatch::PendingApplication::ResetTextEncoding
            } else {
                crate::dispatch::PendingApplication::None
            }
        }
    }
}

pub(crate) fn apply_esc(
    terminal: &mut Terminal,
    action: crate::parser::ParsedEscAction,
    effects: &mut TerminalEffects,
) -> crate::dispatch::PendingApplication {
    if matches!(action, crate::parser::ParsedEscAction::HardReset) {
        terminal.shell_prompt_trust.reset_prompt();
        ControlState::new(terminal).hard_reset();
        return crate::dispatch::PendingApplication::ResetTextEncoding;
    }
    crate::parser::esc_apply(
        action,
        &mut terminal.active,
        &terminal.viewport,
        terminal.on_alt_screen,
        &mut terminal.modes,
        &terminal.palette,
        &terminal.dec_color,
        &mut effects.host_bytes,
        &mut terminal.vt52_cursor_addr,
    );
    crate::dispatch::PendingApplication::None
}
