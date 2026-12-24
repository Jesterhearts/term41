use std::ops::Index;

use config41::ColorPalette;
use config41::CursorStyle;
use font41::attrs::CellAttrs;
use smol_str::SmolStr;
use vtepp::Params;

use crate::C1Mode;
use crate::ConformanceLevel;
use crate::ShellIntegrationPhase;
use crate::TerminalModes;
use crate::charset;
use crate::charset::CharacterSet;
use crate::charset::GraphicSetSlot;
use crate::dec::color::DecColorState;
use crate::dec::color::effective_palette;
use crate::dec::r#macro::MacroStore;
use crate::dec::udk::UdkState;
use crate::dec_color_state_from_palette;
use crate::drcs::DrcsStore;
use crate::io::keyboard::KittyKeyboardState;
use crate::mode;
use crate::screen;
use crate::screen::ActiveDisplay;
use crate::screen::Screen;
use crate::screen::StatusDisplayKind;
use crate::screen::grid;
use crate::screen::grid::Viewport;
use crate::screen::palette_sync::apply_screen_palette;
use crate::screen::palette_sync::sync_screen_erase_defaults;
use crate::screen::row::LineAttr;

mod csi;
mod esc;
mod status;
mod text;
pub(crate) mod write;

pub(crate) fn requested_columns(
    action: &vtepp::Action<'_>,
    screen: &Screen,
    modes: &TerminalModes,
) -> Option<u16> {
    let vtepp::Action::CsiDispatch {
        params,
        intermediates,
        action: '|',
    } = action
    else {
        return None;
    };
    if modes.vt52_mode
        || intermediates.as_slice() != b"$"
        || params.iter().any(|group| group.len() > 1)
    {
        return None;
    }
    match csi_parse(screen, modes, params, b"$", '|') {
        ParsedCsiAction::Resize(csi::resize::ResizeCsiAction::Columns(cols @ (80 | 132))) => {
            Some(cols)
        }
        _ => None,
    }
}

pub(crate) use self::csi::CsiPreparation;
pub(crate) use self::csi::csi_apply;
pub(crate) use self::csi::csi_parse;
pub(crate) use self::csi::csi_preparation;
pub(crate) use self::csi::resize::ResizeCsiAction;
pub(crate) use self::esc::esc_apply;
pub(crate) use self::esc::esc_parse;
pub(crate) use self::status::apply_status_line_csi;
pub(crate) use self::status::execute_status;
pub(crate) use self::text::execute_with_scrollback_policy;
pub(crate) use self::write::put_8bit_byte_with_scrollback_policy;
pub(crate) use self::write::put_ascii_run_with_scrollback_policy;
pub(crate) use self::write::put_grapheme_text;
pub(crate) use self::write::put_printable_with_scrollback_policy_and_emoji_compat;
pub(crate) use self::write::put_status_8bit_byte;
pub(crate) use self::write::put_status_ascii_run;
pub(crate) use self::write::put_status_printable;
pub(crate) use self::write::put_status_text_run;
pub(crate) use self::write::put_text_run_with_scrollback_policy_and_emoji_compat;

const fn ascii_cell(byte: u8) -> SmolStr {
    match byte {
        0x20..=0x7E => SmolStr::new_inline(unsafe {
            std::str::from_utf8_unchecked(std::slice::from_ref(&byte))
        }),
        _ => unreachable!(),
    }
}

fn row_display_cols(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> u32 {
    let row_index = screen::visible_row_index(screen, viewport, row);
    let line_attr = screen
        .grid
        .rows
        .get(row_index)
        .map(|row| row.line_attr)
        .unwrap_or(LineAttr::Normal);
    line_attr.display_cols(viewport.cols)
}

pub(crate) fn current_row_display_cols(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    row_display_cols(screen, viewport, screen.cursor.row)
}

fn clamp_cursor_to_row_width(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    screen::ensure_cursor_row_exists(screen, viewport);
    let cols = current_row_display_cols(screen, viewport);
    if screen.cursor.col >= cols {
        screen.cursor.col = cols.saturating_sub(1);
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BorrowedParams<'a> {
    params: &'a Params,
    start: usize,
    len: usize,
}

impl<'a> BorrowedParams<'a> {
    pub(crate) fn from_vte(params: &'a Params) -> Self {
        Self {
            params,
            start: 0,
            len: params.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &'a [u16]> + '_ {
        (self.start..self.start + self.len).map(|index| self.params.get(index).unwrap())
    }

    pub(crate) fn get(
        &self,
        idx: usize,
    ) -> Option<&'a [u16]> {
        if idx >= self.len {
            return None;
        }
        self.params.get(self.start + idx)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn split_at(
        self,
        index: usize,
    ) -> (Self, Self) {
        assert!(index <= self.len);
        (
            Self { len: index, ..self },
            Self {
                start: self.start + index,
                len: self.len - index,
                ..self
            },
        )
    }
}

impl Index<usize> for BorrowedParams<'_> {
    type Output = [u16];

    fn index(
        &self,
        index: usize,
    ) -> &Self::Output {
        self.get(index).expect("index in range")
    }
}

#[derive(Debug, Clone)]
pub(super) enum ParsedCsiAction<'a> {
    Unsupported,
    SetPrivateModes {
        enable: bool,
        modes: BorrowedParams<'a>,
    },
    SavePrivateModes {
        modes: BorrowedParams<'a>,
    },
    RestorePrivateModes {
        modes: BorrowedParams<'a>,
    },
    SelectiveEraseDisplay {
        mode: u16,
    },
    SelectiveEraseLine {
        mode: u16,
    },
    ModifyOtherKeys(Option<crate::ModifyOtherKeys>),
    ShiftEscape(bool),
    ChecksumFlags(u16),
    Locator(crate::locator::Command<'a>),
    RectangleChecksum(BorrowedParams<'a>),
    KittyKeyboard {
        intermediate: u8,
        params: BorrowedParams<'a>,
    },
    PrivateDeviceStatusReport {
        selector: u16,
        request_id: u16,
    },
    QueryPrivateMode {
        mode: u16,
    },
    SelectActiveDisplay {
        mode: u16,
    },
    ReportStatus {
        selector: u16,
    },
    QueryAnsiMode {
        mode: u16,
    },
    Rectangle(csi::rect::RectAction),
    Resize(csi::resize::ResizeCsiAction),
    SetAttrChangeExtent {
        extent: grid::AttrChangeExtent,
    },
    SetCursorStyle {
        style: u16,
    },
    ScrollLeft {
        count: u16,
    },
    ScrollRight {
        count: u16,
    },
    SelectPage {
        page: u16,
    },
    NextPage {
        count: u16,
    },
    PrevPage {
        count: u16,
    },
    SetConformanceLevel {
        level: ConformanceLevel,
        c1_mode: C1Mode,
    },
    SetCharacterProtection {
        mode: u16,
    },
    InsertColumns {
        count: u16,
    },
    DeleteColumns {
        count: u16,
    },
    SoftReset,
    ReportUserPreferredSupplementalSet,
    ResetWithConfirmation {
        confirmation_param: Option<u16>,
    },
    SelfTest {
        requested_tests: Vec<u16>,
    },
    SetLocalFunctions {
        params: BorrowedParams<'a>,
    },
    SetLocalFunctionKeys {
        params: BorrowedParams<'a>,
    },
    SetModifierKeyReporting {
        params: BorrowedParams<'a>,
    },
    ReportXtVersion,
    ReportSecondaryDeviceAttrs,
    ReportTertiaryDeviceAttrs,
    Main(MainCsiAction<'a>),
    StatusLine(StatusLineCsiAction<'a>),
}

#[derive(Debug, Clone)]
pub(super) enum MainCsiAction<'a> {
    ReportPrimaryDeviceAttrs,
    DeviceStatusReport {
        selector: u16,
    },
    PushTitle(crate::metadata::TitleTarget),
    PopTitle(crate::metadata::TitleTarget),
    ReportPixelSize,
    ReportCellSize,
    ReportTextSize,
    ReportScreenSize,
    RequestGrid {
        rows: u16,
        cols: u16,
    },
    RepeatLastChar {
        count: u16,
    },
    MoveCursor(CursorMove),
    EraseInDisplay {
        mode: u16,
    },
    EraseInLine {
        mode: u16,
    },
    SetGraphicsRendition {
        params: BorrowedParams<'a>,
    },
    InsertLines {
        count: u16,
    },
    DeleteLines {
        count: u16,
    },
    DeleteChars {
        count: u16,
    },
    InsertChars {
        count: u16,
    },
    EraseChars {
        count: u16,
    },
    ScrollUp {
        count: u16,
    },
    ScrollDown {
        count: u16,
    },
    SetScrollRegion {
        top: u16,
        bottom: Option<u16>,
    },
    SetLeftRightMargins {
        left: u16,
        right: Option<u16>,
    },
    SaveCursor,
    RestoreCursor,
    NextPage {
        count: u16,
    },
    PrevPage {
        count: u16,
    },
    TabClear {
        mode: u16,
    },
    SetAnsiModes {
        enable: bool,
        modes: Vec<mode::AnsiMode>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) enum CursorMove {
    Up(u16),
    Down(u16),
    Forward(u16),
    Backward(u16),
    NextLine(u16),
    PreviousLine(u16),
    Position { row: u16, col: u16 },
    LineAbsolute(u16),
    HorizontalAbsolute(u16),
    ForwardRelative(u16),
    VerticalRelative(u16),
    ForwardTab(u16),
    BackwardTab(u16),
}

#[derive(Debug, Clone)]
pub(super) enum StatusLineCsiAction<'a> {
    SetGraphicsRendition { params: BorrowedParams<'a> },
    InsertChars { count: u16 },
    HomeRow,
    CursorForward { count: u16 },
    CursorBackward { count: u16 },
    CursorHorizontalAbsolute { col: u16 },
    CursorPosition { col: u16 },
    EraseInLine { mode: u16 },
    DeleteChars { count: u16 },
    EraseChars { count: u16 },
    RepeatLastChar { count: u16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Vt52EscAction {
    CursorUp,
    CursorDown,
    CursorRight,
    CursorLeft,
    EnterDecSpecialGraphics,
    ExitDecSpecialGraphics,
    CursorHome,
    ReverseIndex,
    EraseToEndOfScreen,
    EraseToEndOfLine,
    DirectCursorAddressStart,
    Identify,
    ExitVt52Mode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedEscAction {
    Unsupported,
    Vt52(Vt52EscAction),
    UseSevenBitC1Controls,
    UseEightBitC1Controls,
    DesignateCharset {
        slot: GraphicSetSlot,
        charset: CharacterSet,
    },
    ScreenAlignmentTest,
    SetDoubleHeightTopLine,
    SetDoubleHeightBottomLine,
    SetSingleWidthLine,
    SetDoubleWidthLine,
    HardReset,
    SaveCursor,
    RestoreCursor,
    Index,
    NextLine,
    SetTabStop,
    ReverseIndex,
    EnableApplicationKeypad,
    DisableApplicationKeypad,
    SingleShiftG2,
    SingleShiftG3,
    LockingShiftG2ToGl,
    LockingShiftG3ToGl,
    LockingShiftG1ToGr,
    LockingShiftG2ToGr,
    LockingShiftG3ToGr,
    BackIndex,
    ForwardIndex,
}

// C0 control bytes (ECMA-48 / ASCII).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AsciiControlBytes {
    Nul = 0x00,
    Bell = 0x07,
    Backspace = 0x08,
    HorizontalTab = 0x09,
    LineFeed = 0x0A,
    VerticalTab = 0x0B,
    FormFeed = 0x0C,
    CarriageReturn = 0x0D,
    ShiftOut = 0x0E,
    ShiftIn = 0x0F,
}

impl TryFrom<u8> for AsciiControlBytes {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Nul),
            0x07 => Ok(Self::Bell),
            0x08 => Ok(Self::Backspace),
            0x09 => Ok(Self::HorizontalTab),
            0x0A => Ok(Self::LineFeed),
            0x0B => Ok(Self::VerticalTab),
            0x0C => Ok(Self::FormFeed),
            0x0D => Ok(Self::CarriageReturn),
            0x0E => Ok(Self::ShiftOut),
            0x0F => Ok(Self::ShiftIn),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum DsrParameters {
    Ok = 5,
    Cpr = 6,
}

impl TryFrom<u16> for DsrParameters {
    type Error = ();

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            5 => Ok(Self::Ok),
            6 => Ok(Self::Cpr),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum WinManipulationAction {
    RequestGrid = 8,
    ReportScreenSize = 19,
    TitlePush = 22,
    TitlePop = 23,
    ReportPixels = 14,
    ReportCellSize = 16,
    ReportTextSize = 18,
}

impl TryFrom<u16> for WinManipulationAction {
    type Error = ();

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            22 => Ok(Self::TitlePush),
            23 => Ok(Self::TitlePop),
            14 => Ok(Self::ReportPixels),
            16 => Ok(Self::ReportCellSize),
            18 => Ok(Self::ReportTextSize),
            8 => Ok(Self::RequestGrid),
            19 => Ok(Self::ReportScreenSize),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum TabClearMode {
    Current = 0,
    All = 3,
}

impl TryFrom<u16> for TabClearMode {
    type Error = ();

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Current),
            3 => Ok(Self::All),
            _ => Err(()),
        }
    }
}

fn can_negotiate_c1(modes: &TerminalModes) -> bool {
    !modes.vt52_mode && modes.conformance_level.supports_c1_negotiation()
}

#[bon::builder]
pub(crate) fn apply_hard_reset_state(
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    on_alt_screen: &mut bool,
    modes: &mut TerminalModes,
    kitty_keyboard: &mut KittyKeyboardState,
    default_cursor_style: CursorStyle,
    cursor_style: &mut CursorStyle,
    saved_alt_cursor_style: &mut Option<CursorStyle>,
    saved_modes: &mut std::collections::HashMap<mode::PrivateMode, bool>,
    current_prompt_row: &mut Option<u64>,
    shell_integration_phase: &mut ShellIntegrationPhase,
    vt52_cursor_addr: &mut crate::Vt52CursorAddr,
    palette: &mut ColorPalette,
    base_palette: &ColorPalette,
    dec_color: &mut DecColorState,
    runtime_colors: &mut crate::RuntimeColorOverrides,
    default_status_display: &StatusDisplayKind,
    macros: &mut MacroStore,
    udks: &mut UdkState,
    drcs: &mut DrcsStore,
    conformance_level: ConformanceLevel,
    c1_mode: C1Mode,
) {
    crate::dynamic_color::clear_indexed(runtime_colors);
    let reset_palette = crate::dynamic_color::runtime_palette(base_palette, runtime_colors);
    *dec_color = dec_color_state_from_palette(&reset_palette);
    *palette = effective_palette(&reset_palette, dec_color);
    let total_rows = viewport.rows + screen::status_line_rows(screen);
    if *on_alt_screen {
        std::mem::swap(screen, stash);
        *on_alt_screen = false;
    }
    for s in [&mut *screen, &mut *stash] {
        apply_screen_palette(s, palette, dec_color);
        screen::deactivate_page_memory(s, viewport);
        s.active_command_block_started = false;
        s.cursor = grid::Cursor::default();
        s.fg = palette.fg;
        s.fg_index = crate::color::ColorSource::Default;
        s.bg = palette.bg;
        s.bg_index = crate::color::ColorSource::Default;
        s.attrs = CellAttrs::default();
        s.underline_color = None;
        s.underline_index = crate::color::ColorSource::Direct;
        s.scroll_top = 0;
        s.scroll_bottom = viewport.rows.saturating_sub(1);
        s.left_margin = 0;
        s.right_margin = viewport.cols.saturating_sub(1);
        s.offset = 0;
        s.saved_cursor = None;
        s.cursor_save_mode = false;
        s.current_hyperlink = None;
        s.cursor_visible = true;
        s.last_char = None;
        s.tab_stops = screen::init_tab_stops(viewport.cols);
        s.origin_mode = false;
        s.nrc_mode = false;
        s.upss = charset::UserPreferredSupplementalSet::DecSupplemental;
        s.autowrap = true;
        s.reverse_wrap = false;
        s.extended_reverse_wrap = false;
        s.app_cursor_keys = false;
        s.attr_change_extent = grid::AttrChangeExtent::Stream;
        s.app_keypad = false;
        s.charset = charset::CharsetState::new();
        s.active_display = ActiveDisplay::Main;
        s.status_display = StatusDisplayKind::None;
        s.status_line = None;
        crate::apply_status_display_mode(
            s,
            total_rows,
            viewport.cols,
            *default_status_display,
            palette,
            None,
        );
        sync_screen_erase_defaults(s, dec_color);
        let rows = total_rows
            .saturating_sub(screen::status_line_rows(s))
            .max(1);
        s.scroll_bottom = rows - 1;
        screen::clear_visible(s, &Viewport { rows, ..*viewport });
    }
    viewport.rows = total_rows.saturating_sub(screen::status_line_rows(screen));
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
    modes.conformance_level = conformance_level;
    modes.select_c1(c1_mode);
    *kitty_keyboard = KittyKeyboardState::new();
    *cursor_style = default_cursor_style;
    *saved_alt_cursor_style = None;
    saved_modes.clear();
    *current_prompt_row = None;
    *shell_integration_phase = ShellIntegrationPhase::None;
    *vt52_cursor_addr = crate::Vt52CursorAddr::Idle;
    macros.clear();
    udks.clear();
    drcs.clear();
}

/// Forward-scan tab stops from `start_col + 1`. Returns the column of the
/// next set tab stop, or `cols - 1` if none is found.
fn next_tab_stop(
    tab_stops: &[bool],
    start_col: u32,
    cols: u32,
) -> u32 {
    let start = start_col as usize + 1;
    let end = cols as usize;
    if let Some(offset) = tab_stops
        .get(start..end)
        .and_then(|s| s.iter().position(|&v| v))
    {
        (start + offset) as u32
    } else {
        cols - 1
    }
}

/// Backward-scan tab stops from `start_col - 1`. Returns the column of the
/// previous set tab stop, or 0 if none is found.
fn prev_tab_stop(
    tab_stops: &[bool],
    start_col: u32,
    left: u32,
) -> u32 {
    for c in (left as usize..start_col as usize).rev() {
        if tab_stops[c] {
            return c as u32;
        }
    }
    left
}

pub(crate) fn visible_cursor_column(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen
        .cursor
        .col
        .min(write::main_print_cols(screen, viewport) - 1)
}

fn move_backward(
    screen: &mut Screen,
    viewport: &Viewport,
    count: u16,
) {
    let mut count = u32::from(count.max(1));
    let visible = visible_cursor_column(screen, viewport);
    let reverse = screen.autowrap && (screen.reverse_wrap || screen.extended_reverse_wrap);
    let mut first_wrap = None;
    // In reverse-wrap mode the first step consumes a pending wrap.
    if reverse && screen.cursor.col > visible {
        count -= 1;
    }
    screen.cursor.col = visible;
    screen.last_char = None;
    while count > 0 {
        let (left, _) = cursor_tab_columns(screen, viewport);
        let steps = count.min(screen.cursor.col - left);
        screen.cursor.col -= steps;
        count -= steps;
        if count == 0 || !reverse {
            break;
        }
        let previous = if screen.extended_reverse_wrap && screen.cursor.row == screen.scroll_top {
            // Row widths can vary. Measure one full circuit before skipping
            // repeats.
            if let Some(start) = first_wrap {
                count = 1 + (count - 1) % (start - count);
            } else {
                first_wrap = Some(count);
            }
            screen.scroll_bottom
        } else if screen.cursor.row == 0 {
            break;
        } else {
            screen.cursor.row - 1
        };
        if !screen.extended_reverse_wrap {
            let index = screen::visible_row_index(screen, viewport, previous);
            if previous < screen.scroll_top
                || !screen.grid.rows.get(index).is_some_and(|row| row.wrapped)
            {
                break;
            }
        }
        screen.cursor.row = previous;
        screen.cursor.col = screen
            .right_margin
            .min(row_display_cols(screen, viewport, previous) - 1);
        count -= 1;
    }
}

fn cursor_tab_columns(
    screen: &Screen,
    viewport: &Viewport,
) -> (u32, u32) {
    let cols = current_row_display_cols(screen, viewport);
    let col = visible_cursor_column(screen, viewport);
    let left = if col >= screen.left_margin {
        screen.left_margin.min(cols - 1)
    } else {
        0
    };
    let right = if col <= screen.right_margin {
        cols.min(screen.right_margin + 1)
    } else {
        cols
    };
    (left, right)
}

/// Fast path for a batched run of printable ASCII bytes (0x20..=0x7E).
///
/// Skips the grapheme/width machinery `put_char` needs - every byte is
/// width-1 and can't fold into a neighbour. Breaks wide-anchor invariants at
/// only the run's two edges (interior cells are entirely overwritten, so any
/// anchors they held are destroyed outright).
#[cfg(test)]
pub(super) mod test_support {
    use config41::default_bg;
    use config41::default_fg;
    use vtepp::Action;
    use vtepp::Parser;

    use super::*;
    use crate::screen::Screen;
    use crate::test_support::TestTerm;

    pub(super) const TEST_COLS: u32 = 10;
    pub(super) const TEST_ROWS: u32 = 4;

    pub(super) fn setup_term() -> TestTerm {
        TestTerm::new(TEST_COLS, TEST_ROWS, 100, 16, 8)
    }

    pub(super) fn setup() -> (Screen, Viewport) {
        let screen = Screen::new(
            TEST_COLS,
            TEST_ROWS,
            100,
            default_fg(),
            default_bg(),
            default_fg(),
            default_bg(),
        );
        let viewport = Viewport {
            rows: TEST_ROWS,
            cols: TEST_COLS,
            top: 0,
        };
        (screen, viewport)
    }

    pub(super) fn with_csi_action<R>(
        input: &[u8],
        f: impl for<'a> FnOnce(ParsedCsiAction<'a>) -> R,
    ) -> R {
        let (screen, _) = setup();
        let modes = TerminalModes::new();
        with_csi_action_and(input, &screen, &modes, f)
    }

    pub(super) fn with_csi_action_and<R>(
        input: &[u8],
        screen: &Screen,
        modes: &TerminalModes,
        f: impl for<'a> FnOnce(ParsedCsiAction<'a>) -> R,
    ) -> R {
        let mut parser = Parser::new();
        for action in parser.parse(input) {
            if let Action::CsiDispatch {
                params,
                intermediates,
                action,
            } = action
            {
                return f(csi_parse(
                    screen,
                    modes,
                    &params,
                    intermediates.as_slice(),
                    action,
                ));
            }
        }
        panic!("no CSI dispatch from input {input:?}");
    }

    pub(super) fn parse_esc_action(
        input: &[u8],
        modes: &TerminalModes,
    ) -> ParsedEscAction {
        let drcs = DrcsStore::default();
        parse_esc_action_with(input, modes, &drcs)
    }

    pub(super) fn parse_esc_action_with(
        input: &[u8],
        modes: &TerminalModes,
        drcs: &DrcsStore,
    ) -> ParsedEscAction {
        let mut parser = Parser::new();
        for action in parser.parse(input) {
            if let Action::EscDispatch {
                intermediates,
                byte,
            } = action
            {
                return esc_parse(modes, drcs, intermediates.as_slice(), byte);
            }
        }
        panic!("no ESC dispatch from input {input:?}");
    }
}

#[cfg(test)]
mod integration_tests {
    use config41::ProgramAllowlist;

    use crate::ConformanceLevel;
    use crate::FeaturePermissions;
    use crate::TerminalLimits;
    use crate::settings;
    use crate::test_support::TestTerm;

    fn visible_text(term: &TestTerm) -> String {
        let mut s = String::new();
        for row in 0..term.viewport.rows {
            let row = term.visible_row(row);
            for cell in &row.cells {
                s.push_str(cell);
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn bel_byte_sets_bell_pending() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        assert!(!term.take_bell_pending());
        term.process(b"\x07");
        assert!(term.take_bell_pending());
        assert!(!term.take_bell_pending());
    }

    #[test]
    fn bel_inside_text_is_caught() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"hi\x07there");
        assert!(term.take_bell_pending());
    }

    #[test]
    fn bel_does_not_advance_cursor() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x07");
        assert_eq!(term.active.cursor.col, 0);
        assert_eq!(term.active.cursor.row, 0);
    }

    #[test]
    fn da1_reports_lower_conformance_by_default() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[c");
        assert_eq!(term.take_pending_output(), b"\x1b[?63;4;6;7;9;15;21;22;28c");
    }

    #[test]
    fn designated_graphics_set_resolves_unchanged_positions_in_gr() {
        let mut term = TestTerm::new(20, 3, 0, 16, 8);
        term.process(b"\x1b%@\x1b)0\x0e\x1b~Aq\xc1\xf1\x1b%G");
        term.process("\u{00c1}".as_bytes());
        assert_eq!(
            term.visible_row(0).cells[..5].concat(),
            "A\u{2500}A\u{2500}\u{00c1}"
        );
    }

    #[test]
    fn mixed_utf8_uses_gl_for_ascii_and_gr_only_for_raw_bytes() {
        for (select_gl, expected) in [
            (b"".as_slice(), "\u{00f1}qAB\u{03bb}XY\u{2500}"),
            (b"\x0e", "\u{00f1}\u{2500}AB\u{03bb}XY\u{2500}"),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b)0\x1b~");
            term.process(select_gl);
            term.process("\u{00f1}qAB\u{03bb}XY".as_bytes());
            term.process(b"\x1b%@\xf1\x1b%G");
            assert_eq!(term.visible_row(0).cells[..8].concat(), expected);
        }
    }

    #[test]
    fn da1_with_zero_param_also_replies() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[0c");
        assert_eq!(term.take_pending_output(), b"\x1b[?63;4;6;7;9;15;21;22;28c");
    }

    #[test]
    fn da2_replies_as_vt420_compatible() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>c");
        assert_eq!(term.take_pending_output(), b"\x1b[>41;0;0c");
    }

    #[test]
    fn decscl_level1_changes_da1_prefix_without_resetting_screen() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"hello\x1b[1m\x1b[2;3r\x1b[61\"p");
        assert_eq!(term.modes.conformance_level, ConformanceLevel::Level1);
        assert_eq!(term.modes.c1_mode, crate::C1Mode::SevenBit);
        assert!(term.active.attrs.is_empty());
        assert_eq!((term.active.scroll_top, term.active.scroll_bottom), (0, 2));
        term.process(b"\x1b[c");
        assert_eq!(term.take_pending_output(), b"\x1b[?61;4;6;7;9;15;21;22;28c");
        let row_text: String = term
            .visible_row(0)
            .cells
            .iter()
            .map(|c| c.as_str())
            .collect();
        assert!(row_text.starts_with("hello"), "row text was {row_text:?}");
    }

    #[test]
    fn decscl_with_8bit_controls_switches_reply_encoding() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[64;2\"p\x1b[>c");
        assert_eq!(term.modes.conformance_level, ConformanceLevel::Level4);
        assert_eq!(term.modes.c1_mode, crate::C1Mode::EightBit);
        assert_eq!(term.take_pending_output(), b"\x9b>41;0;0c");
    }

    #[test]
    fn raw_c1_input_requires_eight_bit_control_mode() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x84");
        assert_eq!(term.active.cursor.row, 0);

        term.process(b"\x1b[64;2\"p\x84");
        assert_eq!(term.active.cursor.row, 1);
    }

    #[test]
    fn s8c1t_policy_controls_input_and_replies_across_resets_and_reload() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        let mut config = config41::Config::default();
        config.compatibility.s8c1t = config41::S8C1T::On;
        term.apply_settings((&config).into());
        term.process(b"\x1b F\x1bc\x1b[64;1\"p\x9b2;3H\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x9b2;3R");
        term.process(b"\x1b[61\"p\x1b[5n\x1b[64;1\"p\x1b[5n");
        assert_eq!(term.take_pending_output(), b"\x1b[0n\x9b0n");
        config.compatibility.s8c1t = config41::S8C1T::Off;
        term.apply_settings((&config).into());
        term.process(b"\x1bc\x1b[64;2\"p\x1b G\x9b2;3HX\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;7R");
        config.compatibility.s8c1t = config41::S8C1T::Auto;
        term.apply_settings((&config).into());
        term.process(b"\x1b G");
        term.apply_settings((&config).into());
        term.process(b"\x1b[5n");
        assert_eq!(term.take_pending_output(), b"\x9b0n");
    }

    #[test]
    fn s8c1t_is_ignored_in_level1_mode() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[61\"p\x1b G\x1b[>c");
        assert_eq!(term.modes.conformance_level, ConformanceLevel::Level1);
        assert_eq!(term.modes.c1_mode, crate::C1Mode::SevenBit);
        assert_eq!(term.take_pending_output(), b"\x1b[>41;0;0c");
    }

    #[test]
    fn da1_advertises_udks_only_when_allowlisted() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                udks: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1b[c");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?64;4;6;7;8;9;15;21;22;28c"
        );
    }

    #[test]
    fn da1_tracks_permissions_and_zero_resource_limits() {
        let mut term = TestTerm::new_80x24();
        term.protocol.feature_permissions = FeaturePermissions {
            host_resize: true,
            macros: ProgramAllowlist::AllowAll,
            udks: ProgramAllowlist::AllowAll,
            ..FeaturePermissions::default()
        };
        term.process(b"\x1b G\x1b[c");
        assert_eq!(
            term.take_pending_output(),
            b"\x9b?64;1;4;6;7;8;9;15;21;22;28;32c"
        );
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                inline_graphics_decoded_bytes: 0,
                drcs_payload_bytes: 0,
                udk_storage_bytes: 0,
                macro_invocation_depth: 0,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1b[c\x1b[?25n\x1b[?62n");
        assert_eq!(
            term.take_pending_output(),
            b"\x9b?63;1;6;9;15;21;22;28c\x9b?21n\x9b0*{"
        );
    }

    #[test]
    fn decudk_is_default_denied() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1bP0;1|17/414243\x1b\\");
        assert_eq!(term.user_defined_key(17), None);
    }

    #[test]
    fn decudk_loads_when_allowlisted() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                udks: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1bP0;1|17/414243\x1b\\");
        assert_eq!(term.user_defined_key(17), Some(b"ABC".to_vec()));
    }

    #[test]
    fn decudk_payload_limit_rejects_oversized_loads() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                udks: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                decudk_payload_bytes: 4,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP0;1|17/414243\x1b\\");
        assert_eq!(term.user_defined_key(17), None);
    }

    #[test]
    fn private_dsr_reports_udk_lock_state_when_allowlisted() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                udks: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1b[?25n");
        assert_eq!(term.take_pending_output(), b"\x1b[?20n");
        term.process(b"\x1bP0;0|17/41\x1b\\");
        term.process(b"\x1b[?25n");
        assert_eq!(term.take_pending_output(), b"\x1b[?21n");
    }

    #[test]
    fn private_dsr_reports_devices_and_hides_denied_features() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?15n\x1b[?25n\x1b[?26n\x1b[?55n\x1b[?56n\x1b[?75n\x1b[?85n");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?13n\x1b[?21n\x1b[?27;0;0;0n\x1b[?50n\x1b[?57;0n\x1b[?70n\x1b[?83n"
        );
        term.process(b"\x1b G\x9b?62n\x9b?63;42n");
        assert_eq!(term.take_pending_output(), b"\x9b0*{\x9042!~0000\x9c");
        term.process(b"\x9b?53n\x9b?15;1n\x9b?63;2;3n\x9b?63:1n\x9b?63;1:2n");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn macro_reports_follow_decoded_storage_replacement_deletion_and_reset() {
        let mut term = TestTerm::new_80x24();
        term.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                macro_storage_bytes: 32,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP1;0;1!z4142\x1b\\\x1b[?62n\x1b[?63;7n");
        assert_eq!(term.take_pending_output(), b"\x1b[1*{\x1bP7!~FF7D\x1b\\");
        term.process(b"\x1bP1;0;0!zA\x1b\\\x1b[?63n");
        assert_eq!(term.take_pending_output(), b"\x1bP0!~FFBF\x1b\\");
        term.process(b"\x1bP1;0;0!z\x1b\\\x1b[?62n\x1b[?63n");
        assert_eq!(term.take_pending_output(), b"\x1b[2*{\x1bP0!~0000\x1b\\");
        term.process(b"\x1bP1;0;0!zABC\x1b\\\x1bc\x1b[?63n");
        assert_eq!(term.take_pending_output(), b"\x1bP0!~0000\x1b\\");
    }

    #[test]
    fn zero_macro_storage_disables_macros_and_clears_definitions() {
        let mut term = TestTerm::new_80x24();
        term.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
        let limits = TerminalLimits {
            macro_storage_bytes: 32,
            ..TerminalLimits::default()
        };
        settings::set_terminal_limits(&mut term.inner.protocol, limits);
        term.process(b"\x1bP1;0;0!zA\x1b\\\x1b[1*z\x1b[c");
        assert_eq!(visible_text(&term).trim(), "A");
        assert!(term.take_pending_output().ends_with(b";32c"));

        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                macro_storage_bytes: 0,
                ..limits
            },
        );
        term.process(b"\x1b[c");
        assert!(!term.take_pending_output().ends_with(b";32c"));
        term.process(b"\x1bP2;0;0!zB\x1b\\\x1b[?62n\x1b[?63n\x1b[1*z\x1b[2*z");
        assert_eq!(term.take_pending_output(), b"\x1b[0*{\x1bP0!~0000\x1b\\");
        assert_eq!(visible_text(&term).trim(), "A");

        settings::set_terminal_limits(&mut term.inner.protocol, limits);
        term.process(b"\x1b[?62n\x1b[?63n\x1b[1*z\x1b[2*z");
        assert_eq!(term.take_pending_output(), b"\x1b[2*{\x1bP0!~0000\x1b\\");
        assert_eq!(visible_text(&term).trim(), "A");
    }

    #[test]
    fn dec_keyboard_controls_are_default_denied() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[1;3*}\x1b[1;2+r");
        assert_eq!(term.local_function_key_control(1), None);
        assert_eq!(
            term.dec_modifier_key_report(crate::DecModifierKey::LeftShift, true),
            None
        );
    }

    #[test]
    fn dec_keyboard_controls_apply_when_allowlisted() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                udks: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1b[1;3*}\x1b[1;2+r");
        assert_eq!(
            term.local_function_key_control(1),
            Some(crate::LocalFunctionKeyControl::Disabled)
        );
        assert_eq!(
            term.dec_modifier_key_report(crate::DecModifierKey::LeftShift, true),
            Some(b"\x1b_:0011\x1b\\".to_vec())
        );
    }

    #[test]
    fn ris_clears_stored_macros() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        let macros = ProgramAllowlist::AllowAll;
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                macros,
                ..FeaturePermissions::default()
            },
        );
        term.process(b"\x1bP1;1;1!z414243\x1b\\");
        term.process(b"\x1bc");
        term.process(b"\x1b[1*z");
        assert!(visible_text(&term).trim().is_empty());
    }

    #[test]
    fn macro_replay_inherits_the_callers_text_encoding() {
        for mode in *b"@G" {
            let mut term = TestTerm::new(20, 3, 100, 16, 8);
            settings::set_feature_permissions(
                &mut term.inner.protocol,
                FeaturePermissions {
                    macros: ProgramAllowlist::AllowAll,
                    ..FeaturePermissions::default()
                },
            );
            term.process(b"\x1bP1;1;1!zC3A9\x1b\\");
            term.process(&[b'\x1b', b'%', mode]);
            term.process(b"\xc3\xa9");
            let direct = term.row_text(0);
            term.process(b"\r\x1b[K\x1b[1*z");
            assert_eq!(term.row_text(0), direct);
        }
    }

    #[test]
    fn reset_in_a_nested_macro_restores_the_callers_utf8_decoder() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
        term.process(b"\x1bP1;1;1!z1B63\x1b\\\x1bP2;0;1!z1B5B312A7A\x1b\\");
        assert_eq!(term.protocol.macros.get(1), Some(b"\x1bc".as_slice()));
        assert_eq!(term.protocol.macros.get(2), Some(b"\x1b[1*z".as_slice()));
        term.process(b"\x1b%@\x1b[2*z\xc3\xa9");
        assert!(
            term.protocol.macros.get(1).is_none(),
            "the hard reset clears macros"
        );
        assert_eq!(term.cell_char(0, 0), '\u{e9}');
        assert_eq!(term.cursor(), (0, 1));
    }

    #[test]
    fn macro_storage_limit_rejects_oversized_definitions() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                macros: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                macro_storage_bytes: 2,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP1;1;1!z414243\x1b\\");
        term.process(b"\x1b[1*z");
        assert!(visible_text(&term).trim().is_empty());
    }

    #[test]
    fn macro_invocation_depth_limit_blocks_expansion() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        settings::set_feature_permissions(
            &mut term.inner.protocol,
            FeaturePermissions {
                macros: ProgramAllowlist::AllowAll,
                ..FeaturePermissions::default()
            },
        );
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                macro_invocation_depth: 0,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1bP1;1;1!z414243\x1b\\");
        term.process(b"\x1b[1*z");
        assert!(visible_text(&term).trim().is_empty());
    }

    #[test]
    fn independent_macro_invocations_do_not_share_a_read_budget() {
        let run = |chunked| {
            let mut term = TestTerm::new(300, 3, 100, 16, 8);
            settings::set_feature_permissions(
                &mut term.inner.protocol,
                FeaturePermissions {
                    macros: ProgramAllowlist::AllowAll,
                    ..FeaturePermissions::default()
                },
            );
            term.process(b"\x1bP1;1;1!z41\x1b\\");
            let invocations = b"\x1b[1*z".repeat(280);
            if chunked {
                for chunk in invocations.chunks(17) {
                    term.process(chunk);
                }
            } else {
                term.process(&invocations);
            }
            visible_text(&term).trim().to_owned()
        };
        let expected = "A".repeat(280);
        assert_eq!(run(true), expected);
        assert_eq!(run(false), expected);
    }

    #[test]
    fn decrqm_reports_vt525_color_private_modes() {
        let mut term = TestTerm::new(10, 3, 10, 16, 8);
        term.process(b"\x1b[?114h\x1b[?115h\x1b[?116h\x1b[?117h");
        term.process(b"\x1b[?114$p\x1b[?115$p\x1b[?116$p\x1b[?117$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?114;1$y\x1b[?115;1$y\x1b[?116;1$y\x1b[?117;1$y"
        );
    }

    #[test]
    fn color_scheme_query_uses_configured_background() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[996n\x1b[?996n");
        assert_eq!(term.take_pending_output(), b"\x1b[?997;1n");

        let mut config = config41::Config::default();
        config.palette.bg = palette::Srgb::new(240, 240, 240);
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.process(b"\x1b G\x1b[?996n");
        assert_eq!(term.take_pending_output(), b"\x9b?997;2n");
    }

    #[test]
    fn color_scheme_reporting_mode_can_be_queried_saved_and_reset() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2031$p\x1b[?2031h\x1b[?2031$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2031;2$y\x1b[?2031;1$y");

        term.process(b"\x1b[?2031s\x1b[?2031l\x1b[?2031$p\x1b[?2031r\x1b[?2031$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2031;2$y\x1b[?2031;1$y");

        term.process(b"\x1bc\x1b[?2031$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2031;2$y");
    }

    #[test]
    fn color_scheme_reports_configured_palette_changes_only_while_subscribed() {
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.palette.bg = palette::Srgb::new(240, 240, 240);
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.process(b"\x1b[?2031h");
        assert!(term.take_pending_output().is_empty());

        term.process(b"\x1b]11;#000000\x1b\\\x1b[?996n\x1b]111\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b[?997;2n");

        config.palette.ansi[1] = palette::Srgb::new(100, 0, 0);
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b[?997;2n");

        config.palette.bg = palette::Srgb::new(0, 0, 0);
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.process(b"\x1b[?2031l\x1b[?2031$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?997;1n\x1b[?2031;2$y");

        config.palette.bg = palette::Srgb::new(240, 240, 240);
        term.apply_settings(settings::RuntimeSettings::from(&config));
        term.process(b"");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn visibility_reports_on_query_and_every_enable() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[998n\x1b[?998n\x1b[?2033$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?999;1n\x1b[?2033;2$y");

        assert!(!term.set_view_hidden(true));
        term.process(b"\x1b[?2033;2004h\x1b[?2033$p\x1b[?2033h");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?999;2n\x1b[?2033;1$y\x1b[?999;2n"
        );
        assert!(term.modes.bracketed_paste);
    }

    #[test]
    fn visibility_reports_only_transitions_until_disabled() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b G\x1b[?2033h\x1b[?2033s");
        assert_eq!(term.take_pending_output(), b"\x9b?999;1n");

        assert!(term.set_view_hidden(true));
        assert!(!term.set_view_hidden(true));
        assert!(term.set_view_hidden(false));
        term.process(b"\x1b[?2033l\x1b[?2033$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x9b?999;2n\x9b?999;1n\x9b?2033;2$y"
        );

        assert!(!term.set_view_hidden(true));
        term.process(b"\x1b[?998n\x1b[?2033r\x1b[?2033r");
        assert_eq!(term.take_pending_output(), b"\x9b?999;2n\x9b?999;2n");
    }

    #[test]
    fn hard_reset_disables_visibility_reports_but_soft_reset_keeps_them() {
        let mut term = TestTerm::new_80x24();
        assert!(!term.set_view_hidden(true));
        term.process(b"\x1b[?2033h");
        assert_eq!(term.take_pending_output(), b"\x1b[?999;2n");
        for (reset, expect) in [
            (b"\x1b[!p".as_slice(), b"\x1b[?2033;1$y\x1b[?999;2n"),
            (b"\x1bc".as_slice(), b"\x1b[?2033;2$y\x1b[?999;2n"),
        ] {
            term.process(reset);
            term.process(b"\x1b[?2033$p\x1b[?998n");
            assert_eq!(term.take_pending_output(), expect);
        }
    }

    #[test]
    fn in_band_resize_reports_on_every_enable_and_resets() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2048$p\x1b[?2048;2004h\x1b[?2048$p\x1b[?2048h");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?2048;2$y\x1b[48;24;80;384;640t\x1b[?2048;1$y\x1b[48;24;80;384;640t"
        );
        assert!(term.modes.bracketed_paste);

        term.process(b"\x1b[?2048l\x1b[?2048$p\x1b[?2048h\x1bc\x1b[?2048$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[?2048;2$y\x1b[48;24;80;384;640t\x1b[?2048;2$y"
        );

        term.process(b"\x1b G\x1b[?2048h\x1b[?2048s\x1b[?2048l\x1b[?2048r");
        assert_eq!(
            term.take_pending_output(),
            b"\x9b48;24;80;384;640t\x9b48;24;80;384;640t"
        );
    }

    #[test]
    fn in_band_resize_reports_committed_grid_and_pixel_changes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2048h");
        assert_eq!(term.take_pending_output(), b"\x1b[48;24;80;384;640t");
        term.process(b"\x1b[1$~");
        assert_eq!(term.take_pending_output(), b"\x1b[48;23;80;368;640t");

        term.resize(100, 31);
        term.queue_resize_report();
        term.process(b"\x1b[?2048$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[48;30;100;480;800t\x1b[?2048;1$y"
        );

        term.set_cell_dimensions(9, 18);
        term.queue_resize_report();
        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b[48;30;100;540;900t");

        term.queue_resize_report();
        term.process(b"");
        assert!(term.take_pending_output().is_empty());

        term.allow_host_resize();
        term.process(b"\x1b[132$|");
        assert_eq!(term.take_pending_output(), b"\x1b[48;30;132;540;1188t");
        assert_eq!(term.take_pending_host_resize(), Some((132, 31)));
        term.resize(132, 31);
        term.queue_resize_report();
        term.process(b"");
        assert!(term.take_pending_output().is_empty());

        term.resize(90, 25);
        term.queue_resize_report();
        term.resize(80, 24);
        term.queue_resize_report();
        term.process(b"\x1b[?2048l\x1b[?2048$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[48;23;80;414;720t\x1b[?2048;2$y"
        );

        term.resize(90, 25);
        term.queue_resize_report();
        term.process(b"");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn soft_reset_changes_text_decoding_only_when_accepted() {
        for (level, expected) in [(61, "\u{c3}\u{a9}"), (64, "\u{e9}")] {
            let mut term = TestTerm::new_80x24();
            let mut input = format!("\x1b[{level}\"p\x1b%@\x1b[!p").into_bytes();
            input.extend([0xc3, 0xa9]);
            term.process(&input);
            if level == 61 {
                let mut control = TestTerm::new_80x24();
                control.process(b"\x1b[61\"p\x1b%@\xc3\xa9");
                assert_eq!(term.row_text(0), control.row_text(0));
                assert_eq!(term.row_text(0).trim_end().chars().count(), 2);
            } else {
                assert_eq!(term.row_text(0).trim_end(), expected);
            }
        }
    }

    #[test]
    fn origin_mode_cursor_motions_keep_output_in_the_margin_rectangle() {
        let mut term = TestTerm::new_80x24();
        term.process(
            b"\x1b[1;1Htop\x1b[5;1Hbottom\x1b[4;9HR\
                       \x1b[?69h\x1b[3;8s\x1b[2;4r\x1b[?6h\
                       \x1b[99Ex\x1b[99`y\x1b[1`\x1b[99az\x1b[99Fw",
        );
        assert_eq!(&term.row_text(0)[..3], "top");
        assert_eq!(&term.row_text(4)[..6], "bottom");
        assert_eq!(&term.row_text(1)[2..3], "w");
        assert_eq!(&term.row_text(3)[2..3], "x");
        assert_eq!(&term.row_text(3)[7..9], "zR");
    }

    #[test]
    fn default_horizontal_margins_home_without_replacing_the_saved_cursor() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[4;12H\x1b7\x1b[?69h\x1b[3;8s\x1b[5;5H\x1b[s\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;1R");
        assert_eq!((term.active.left_margin, term.active.right_margin), (0, 79));
        term.process(b"\x1b[3;8s\x1b[0;0s\x1b8\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[4;12R");
        assert_eq!((term.active.left_margin, term.active.right_margin), (0, 79));
    }

    #[test]
    fn page_memory_keeps_one_page_in_a_tall_viewport() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[U");
        term.resize(80, 150);
        term.process(b"\x1b[Vx");
        assert_eq!(term.active.page_memory.as_ref().unwrap().page_count(), 1);
        assert_eq!(term.cell_char(0, 0), 'x');
    }

    #[test]
    fn decrqm_reports_permanent_mode_states() {
        let mut term = TestTerm::new(16, 4, 10, 16, 8);
        term.process(b"\x1b[10$p\x1b[20$p\x1b[?60$p");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[10;4$y\x1b[20;2$y\x1b[?60;4$y"
        );
    }

    #[test]
    fn dectst_power_up_self_test_resets_terminal_state() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b[?1004h\x1b(0hello");
        term.process(b"\x1b[4;1y");

        assert!(!term.modes.focus_reporting);
        assert_eq!(
            term.active
                .charset
                .designated(crate::charset::GraphicSetSlot::G0),
            crate::charset::CharacterSet::Ascii
        );
        assert_eq!(term.active.cursor.row, 0);
        assert_eq!(term.active.cursor.col, 0);
        for r in term.active.grid.rows.iter().rev().take(3) {
            assert_eq!(r.content_len(), 0);
        }
    }

    #[test]
    fn ordinary_and_private_cursor_reports_agree_at_pending_wrap() {
        let mut term = TestTerm::new(5, 3, 5, 16, 8);
        term.process(b"12345\x1b[6n\x1b[?6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;5R\x1b[?1;5;1R");
        term.process(b"X");
        assert_eq!(term.cell_char(1, 0), 'X');
    }

    #[test]
    fn hard_reset_preserves_bells_already_received() {
        let mut together = TestTerm::new_80x24();
        together.process(b"\x07\x1bc");
        let mut split = TestTerm::new_80x24();
        split.process(b"\x07");
        split.process(b"\x1bc");
        assert!(together.take_bell_pending());
        assert!(split.take_bell_pending());
    }

    #[test]
    fn hard_reset_on_an_alternate_screen_preserves_the_host_height() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049h\x1b[2$~");
        assert!(term.status_line_visible());
        assert_eq!(term.viewport.rows, 23);
        term.process(b"\x1bc");
        assert!(!term.on_alt_screen());
        assert!(!term.status_line_visible());
        assert_eq!(term.total_rows(), 24);
    }

    #[test]
    fn hard_reset_restores_utf8_for_all_reset_commands() {
        for reset in [b"\x1bc".as_slice(), b"\x1b[41+p", b"\x1b[4;1y"] {
            let mut term = TestTerm::new_80x24();
            let data = [b"\x1b%@".as_slice(), reset, "\u{e9}".as_bytes()].concat();
            term.process(&data);
            assert_eq!(term.cell_char(0, 0), '\u{e9}');
            assert_eq!(term.cursor(), (0, 1));
        }
    }

    #[test]
    fn single_shifts_are_equivalent_in_seven_and_eight_bit_forms() {
        for (designate, esc, c1) in [(b'*', b'N', 0x8e), (b'+', b'O', 0x8f)] {
            let mut seven = TestTerm::new_80x24();
            seven.process(&[0x1b, designate, b'0', 0x1b, esc, b'q', b'q']);
            let mut eight = TestTerm::new_80x24();
            eight.process(b"\x1b G");
            eight.process(&[0x1b, designate, b'0', c1, b'q', b'q']);
            assert_eq!(seven.cell_char(0, 0), '\u{2500}');
            assert_eq!(seven.cell_char(0, 1), 'q');
            assert_eq!(seven.row_text(0), eight.row_text(0));
        }
    }
}
