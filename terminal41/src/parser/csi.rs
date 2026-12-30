use vte_mode41::C1Mode;
use vte_mode41::ConformanceLevel;
use vtepp::Params;

use crate::TerminalModes;
use crate::control::ControlState;
use crate::dispatch::PendingApplication;
use crate::metadata::TitleTarget;
use crate::mode;
use crate::parser::BorrowedParams;
use crate::parser::CursorAction;
use crate::parser::CursorMove;
use crate::parser::DecExtension;
use crate::parser::ModeAction;
use crate::parser::ParsedCsiAction;
use crate::parser::QueryReport;
use crate::parser::ResetAction;
use crate::parser::ScreenEdit;
use crate::parser::status;
use crate::parser::write::repeat_main_cell;
use crate::parser::write::repeat_status_cell;
use crate::screen::grid;
use crate::screen::visible_cursor_column;
use crate::screen::{
    self,
};
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;
#[cfg(test)]
use crate::test_support::TestTerm;

mod cursor;
mod extension;
mod modes;
pub(crate) mod private_modes;
mod query;
pub(super) mod rect;
pub(super) mod resize;
mod screen_edit;

use resize::ResizeAction;
use resize::valid_page_lines;

fn is_device_attributes_request(params: &BorrowedParams<'_>) -> bool {
    params.len() <= 1 && matches!(params.get(0), None | Some([0]))
}

fn parse_main_plain_csi<'a>(
    modes: &TerminalModes,
    params: BorrowedParams<'a>,
    action: char,
) -> ParsedCsiAction<'a> {
    let position_or_count = || params.group_first(0).unwrap_or(1);
    let mode = || params.group_first(0).unwrap_or(0);
    let move_cursor = |movement| ParsedCsiAction::Cursor(CursorAction::MoveCursor(movement));
    match action {
        'y' => {
            let mut groups = params.iter();
            let selector = groups.next().and_then(|g| g.first().copied()).unwrap_or(0);
            if selector != 4 {
                return ParsedCsiAction::Unsupported;
            }
            ParsedCsiAction::Reset(ResetAction::SelfTest {
                requested_tests: groups.flat_map(|g| g.iter().copied()).collect(),
            })
        }
        'c' if is_device_attributes_request(&params) => {
            ParsedCsiAction::Query(QueryReport::ReportPrimaryDeviceAttrs)
        }
        'n' => ParsedCsiAction::Query(QueryReport::DeviceStatusReport { selector: mode() }),
        't' => {
            let ps = mode();
            if params.len() <= 1 && valid_page_lines(ps).is_some() {
                ParsedCsiAction::Resize(ResizeAction::WindowLines(ps))
            } else {
                match ps {
                    8 if params.len() == 3 => ParsedCsiAction::Resize(ResizeAction::RequestGrid {
                        rows: params.group_first(1).unwrap_or(0),
                        cols: params.group_first(2).unwrap_or(0),
                    }),
                    14 => ParsedCsiAction::Query(QueryReport::ReportPixelSize),
                    16 => ParsedCsiAction::Query(QueryReport::ReportCellSize),
                    18 => ParsedCsiAction::Query(QueryReport::ReportTextSize),
                    19 if params.len() == 1 => {
                        ParsedCsiAction::Query(QueryReport::ReportScreenSize)
                    }
                    22 | 23 => {
                        let Some(target) = TitleTarget::parse(params.group_first(1).unwrap_or(0))
                            .filter(|_| params.len() <= 2)
                        else {
                            return ParsedCsiAction::Unsupported;
                        };
                        ParsedCsiAction::Extension(if ps == 22 {
                            DecExtension::PushTitle(target)
                        } else {
                            DecExtension::PopTitle(target)
                        })
                    }
                    _ => ParsedCsiAction::Unsupported,
                }
            }
        }
        'b' => ParsedCsiAction::Screen(ScreenEdit::RepeatLastChar {
            count: position_or_count(),
        }),
        'A' => move_cursor(CursorMove::Up(position_or_count())),
        'B' => move_cursor(CursorMove::Down(position_or_count())),
        'C' => move_cursor(CursorMove::Forward(position_or_count())),
        'D' => move_cursor(CursorMove::Backward(position_or_count())),
        'E' => move_cursor(CursorMove::NextLine(position_or_count())),
        'F' => move_cursor(CursorMove::PreviousLine(position_or_count())),
        'H' | 'f' => move_cursor(CursorMove::Position {
            row: position_or_count(),
            col: params.group_first(1).unwrap_or(1),
        }),
        'J' => ParsedCsiAction::Screen(ScreenEdit::EraseInDisplay { mode: mode() }),
        'K' => ParsedCsiAction::Screen(ScreenEdit::EraseInLine { mode: mode() }),
        'm' => ParsedCsiAction::Screen(ScreenEdit::SetGraphicsRendition { params }),
        'd' => move_cursor(CursorMove::LineAbsolute(position_or_count())),
        'G' | '`' => move_cursor(CursorMove::HorizontalAbsolute(position_or_count())),
        'a' => move_cursor(CursorMove::ForwardRelative(position_or_count())),
        'e' => move_cursor(CursorMove::VerticalRelative(position_or_count())),
        'L' => ParsedCsiAction::Screen(ScreenEdit::InsertLines {
            count: position_or_count(),
        }),
        'M' => ParsedCsiAction::Screen(ScreenEdit::DeleteLines {
            count: position_or_count(),
        }),
        'P' => ParsedCsiAction::Screen(ScreenEdit::DeleteChars {
            count: position_or_count(),
        }),
        '@' => ParsedCsiAction::Screen(ScreenEdit::InsertChars {
            count: position_or_count(),
        }),
        'X' => ParsedCsiAction::Screen(ScreenEdit::EraseChars {
            count: position_or_count(),
        }),
        'S' => ParsedCsiAction::Screen(ScreenEdit::ScrollUp {
            count: position_or_count(),
        }),
        'T' => ParsedCsiAction::Screen(ScreenEdit::ScrollDown {
            count: position_or_count(),
        }),
        'r' => ParsedCsiAction::Screen(ScreenEdit::SetScrollRegion {
            top: position_or_count(),
            bottom: params.group_first(1),
        }),
        's' if modes.declrmm => ParsedCsiAction::Screen(ScreenEdit::SetLeftRightMargins {
            left: position_or_count(),
            right: params.group_first(1),
        }),
        's' => ParsedCsiAction::Cursor(CursorAction::SaveCursor),
        'u' => ParsedCsiAction::Cursor(CursorAction::RestoreCursor),
        'U' => ParsedCsiAction::Cursor(CursorAction::NextPageHome {
            count: position_or_count(),
        }),
        'V' => ParsedCsiAction::Cursor(CursorAction::PrevPageHome {
            count: position_or_count(),
        }),
        'I' => move_cursor(CursorMove::ForwardTab(position_or_count())),
        'Z' => move_cursor(CursorMove::BackwardTab(position_or_count())),
        'g' => ParsedCsiAction::Cursor(CursorAction::TabClear { mode: mode() }),
        'h' => ParsedCsiAction::Mode(ModeAction::SetAnsiModes {
            enable: true,
            modes: params,
        }),
        'l' => ParsedCsiAction::Mode(ModeAction::SetAnsiModes {
            enable: false,
            modes: params,
        }),
        _ => ParsedCsiAction::Unsupported,
    }
}

pub(crate) fn csi_parse<'a>(
    modes: &TerminalModes,
    params: &'a Params,
    intermediates: &[u8],
    action: char,
) -> ParsedCsiAction<'a> {
    if params.has_subparams() && !(intermediates.is_empty() && action == 'm') {
        return ParsedCsiAction::Unsupported;
    }
    let params = BorrowedParams::from_vte(params);
    let first = |default| params.group_first(0).unwrap_or(default);
    let triplet = || {
        Some((
            params.group_first(0)?,
            params.group_first(1)?,
            params.group_first(2)?,
        ))
    };
    use crate::dynamic_color::StackAction;
    match (intermediates, action) {
        (b"#", 'P' | 'Q' | 'R') => {
            let slot = usize::from(params.group_first(0).unwrap_or(0));
            if params.len() > 1 || slot > crate::dynamic_color::MAX_COLOR_STACK_SLOTS {
                return ParsedCsiAction::Unsupported;
            }
            return ParsedCsiAction::Extension(DecExtension::ColorStack(match action {
                'P' => StackAction::Push(slot),
                'Q' => StackAction::Pop(slot),
                _ if slot == 0 => StackAction::Report,
                _ => return ParsedCsiAction::Unsupported,
            }));
        }
        (b"*", 'z') => {
            return ParsedCsiAction::Extension(DecExtension::InvokeMacro(
                params.group_first(0).unwrap_or(0),
            ));
        }
        (b",", '|') => {
            return match triplet() {
                Some((item, fg, bg)) => {
                    ParsedCsiAction::Extension(DecExtension::AssignDecColor { item, fg, bg })
                }
                None => ParsedCsiAction::Unsupported,
            };
        }
        (b",", '}') => {
            return match triplet() {
                Some((item, fg, bg)) => {
                    ParsedCsiAction::Extension(DecExtension::AssignDecAlternateTextColor {
                        item,
                        fg,
                        bg,
                    })
                }
                None => ParsedCsiAction::Unsupported,
            };
        }
        (b")", '{') => {
            return ParsedCsiAction::Extension(DecExtension::SelectDecLookupTable(
                params.group_first(0).unwrap_or(0),
            ));
        }
        (b"$", 'u') => {
            return match params.group_first(0) {
                Some(1) => ParsedCsiAction::Query(QueryReport::ReportTerminalState),
                Some(2) => params
                    .group_first(1)
                    .and_then(|space| crate::DecColorSpace::from_param(Some(space)))
                    .map_or(ParsedCsiAction::Unsupported, |space| {
                        ParsedCsiAction::Query(QueryReport::ReportColorTable(space))
                    }),
                _ => ParsedCsiAction::Unsupported,
            };
        }
        _ => {}
    }
    match intermediates {
        b"?" => match action {
            'h' => ParsedCsiAction::Mode(ModeAction::SetPrivateModes {
                enable: true,
                modes: params,
            }),
            'l' => ParsedCsiAction::Mode(ModeAction::SetPrivateModes {
                enable: false,
                modes: params,
            }),
            's' => ParsedCsiAction::Mode(ModeAction::SavePrivateModes { modes: params }),
            'r' => ParsedCsiAction::Mode(ModeAction::RestorePrivateModes { modes: params }),
            'J' => ParsedCsiAction::Screen(ScreenEdit::SelectiveEraseDisplay { mode: first(0) }),
            'K' => ParsedCsiAction::Screen(ScreenEdit::SelectiveEraseLine { mode: first(0) }),
            'm' if params.len() == 1 && params.get(0) == Some(&[4][..]) => {
                ParsedCsiAction::Mode(ModeAction::ModifyOtherKeys(None))
            }
            'u' => ParsedCsiAction::Mode(ModeAction::KittyKeyboard {
                intermediate: b'?',
                params,
            }),
            'n' => match (params.get(0), params.get(1), params.len()) {
                (Some(&[selector]), None, 1) => {
                    ParsedCsiAction::Query(QueryReport::PrivateDeviceStatusReport {
                        selector,
                        request_id: 0,
                    })
                }
                (Some([63]), Some(&[request_id]), 2) => {
                    ParsedCsiAction::Query(QueryReport::PrivateDeviceStatusReport {
                        selector: 63,
                        request_id,
                    })
                }
                _ => ParsedCsiAction::Unsupported,
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b"?$" if action == 'p' => {
            ParsedCsiAction::Query(QueryReport::QueryPrivateMode { mode: first(0) })
        }
        b"$" => match action {
            '}' => ParsedCsiAction::Extension(DecExtension::SelectActiveDisplay { mode: first(0) }),
            '~' => ParsedCsiAction::Resize(ResizeAction::StatusDisplay(first(0))),
            'w' => ParsedCsiAction::Query(QueryReport::ReportStatus { selector: first(0) }),
            'p' => ParsedCsiAction::Query(QueryReport::QueryAnsiMode { mode: first(0) }),
            '|' => ParsedCsiAction::Resize(ResizeAction::Columns(first(80))),
            _ => rect::parse(action, params)
                .map_or(ParsedCsiAction::Unsupported, ParsedCsiAction::Rectangle),
        },
        b"#" if action == 'y' && params.len() <= 1 => {
            ParsedCsiAction::Extension(DecExtension::ChecksumFlags(first(0)))
        }
        b"*" => match action {
            'y' if params.len() <= 6 => {
                ParsedCsiAction::Query(QueryReport::RectangleChecksum(params))
            }
            '|' => ParsedCsiAction::Resize(ResizeAction::ScreenLines(first(24))),
            '}' => ParsedCsiAction::Extension(DecExtension::SetLocalFunctionKeys { params }),
            'x' => match first(0) {
                2 => ParsedCsiAction::Extension(DecExtension::SetAttrChangeExtent {
                    extent: grid::AttrChangeExtent::Rectangle,
                }),
                0 | 1 => ParsedCsiAction::Extension(DecExtension::SetAttrChangeExtent {
                    extent: grid::AttrChangeExtent::Stream,
                }),
                _ => ParsedCsiAction::Unsupported,
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b" " => match action {
            'q' => ParsedCsiAction::Cursor(CursorAction::SetCursorStyle { style: first(0) }),
            '@' => ParsedCsiAction::Screen(ScreenEdit::ScrollLeft { count: first(1) }),
            'A' => ParsedCsiAction::Screen(ScreenEdit::ScrollRight { count: first(1) }),
            'P' => ParsedCsiAction::Cursor(CursorAction::SelectPage { page: first(1) }),
            'Q' => ParsedCsiAction::Cursor(CursorAction::NextPage { count: first(1) }),
            'R' => ParsedCsiAction::Cursor(CursorAction::PrevPage { count: first(1) }),
            _ => ParsedCsiAction::Unsupported,
        },
        b"\"" => match action {
            'p' => {
                let ps1 = first(0);
                let Some(level) = ConformanceLevel::from_decscl(ps1) else {
                    return ParsedCsiAction::Unsupported;
                };
                let ps2 = params.group_first(1).unwrap_or(0);
                let c1_mode = if level.supports_c1_negotiation() {
                    C1Mode::from_decscl(Some(ps2))
                } else {
                    C1Mode::SevenBit
                };
                ParsedCsiAction::Reset(ResetAction::SetConformanceLevel { level, c1_mode })
            }
            'q' => {
                ParsedCsiAction::Extension(DecExtension::SetCharacterProtection { mode: first(0) })
            }
            _ => ParsedCsiAction::Unsupported,
        },
        b"'" => match action {
            '}' => ParsedCsiAction::Screen(ScreenEdit::InsertColumns { count: first(1) }),
            '~' => ParsedCsiAction::Screen(ScreenEdit::DeleteColumns { count: first(1) }),
            _ => crate::locator::parse(action, params)
                .map_or(ParsedCsiAction::Unsupported, |command| {
                    ParsedCsiAction::Extension(DecExtension::Locator(command))
                }),
        },
        b"!" if action == 'p' => ParsedCsiAction::Reset(ResetAction::SoftReset),
        b"&" if action == 'u' => {
            ParsedCsiAction::Query(QueryReport::ReportUserPreferredSupplementalSet)
        }
        b"+" if action == 'p' => ParsedCsiAction::Reset(ResetAction::ResetWithConfirmation {
            confirmation_param: params.get(0).and_then(|group| group.first().copied()),
        }),
        b"+" if action == 'q' => {
            ParsedCsiAction::Extension(DecExtension::SetLocalFunctions { params })
        }
        b"+" if action == 'r' => {
            ParsedCsiAction::Extension(DecExtension::SetModifierKeyReporting { params })
        }
        [b'>' | b'<' | b'='] => match (intermediates[0], action) {
            (b'>' | b'<' | b'=', 'u') => ParsedCsiAction::Mode(ModeAction::KittyKeyboard {
                intermediate: intermediates[0],
                params,
            }),
            (b'>', 'm' | 'n') if params.get(0) == Some(&[4][..]) => {
                use crate::ModifyOtherKeys;
                let level = match (action, params.get(1)) {
                    ('n', _) | (_, None) | ('m', Some([0])) => ModifyOtherKeys::Off,
                    ('m', Some([1])) => ModifyOtherKeys::ExceptLegacy,
                    ('m', Some([2])) => ModifyOtherKeys::All,
                    _ => return ParsedCsiAction::Unsupported,
                };
                ParsedCsiAction::Mode(ModeAction::ModifyOtherKeys(Some(level)))
            }
            (b'>', 's') => match (params.len(), params.get(0)) {
                (0, None) | (1, Some([0])) => ParsedCsiAction::Mode(ModeAction::ShiftEscape(false)),
                (1, Some([1])) => ParsedCsiAction::Mode(ModeAction::ShiftEscape(true)),
                _ => ParsedCsiAction::Unsupported,
            },
            (b'>', 'q') => ParsedCsiAction::Query(QueryReport::ReportXtVersion),
            (b'>', 'c') if is_device_attributes_request(&params) => {
                ParsedCsiAction::Query(QueryReport::ReportSecondaryDeviceAttrs)
            }
            (b'=', 'c') if is_device_attributes_request(&params) => {
                ParsedCsiAction::Query(QueryReport::ReportTertiaryDeviceAttrs)
            }
            _ => ParsedCsiAction::Unsupported,
        },
        b"" => parse_main_plain_csi(modes, params, action),
        _ => ParsedCsiAction::Unsupported,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CsiPreparation {
    None,
    CancelWrap,
    Resize,
}

#[derive(Clone, Copy)]
pub(crate) struct CsiPlan {
    pub(crate) preparation: CsiPreparation,
    pub(crate) targets_status: bool,
    pub(crate) snapshot: SnapshotDirtyScope,
    pub(crate) search: SearchDirtyScope,
    pub(crate) clear_history: bool,
    pub(crate) preserve_grapheme: bool,
    pub(crate) checks_dec_color_change: bool,
}

impl Default for CsiPlan {
    fn default() -> Self {
        Self {
            preparation: CsiPreparation::None,
            targets_status: false,
            snapshot: SnapshotDirtyScope::All,
            search: SearchDirtyScope::Snapshot,
            clear_history: false,
            preserve_grapheme: false,
            checks_dec_color_change: false,
        }
    }
}

fn private_modes_preserve_search(params: &BorrowedParams<'_>) -> bool {
    use mode::PrivateMode;
    params.iter().all(|group| {
        group
            .first()
            .and_then(|&value| PrivateMode::try_from(value).ok())
            .is_none_or(|mode| {
                matches!(
                    mode,
                    PrivateMode::Dectcem
                        | PrivateMode::Att610Blink
                        | PrivateMode::SaveCursor
                        | PrivateMode::SynchronizedUpdate
                        | PrivateMode::Decawm
                        | PrivateMode::Decckm
                        | PrivateMode::Decom
                        | PrivateMode::Decnkm
                        | PrivateMode::Decarm
                        | PrivateMode::Decscnm
                        | PrivateMode::Decsclm
                        | PrivateMode::BracketedPaste
                        | PrivateMode::FocusReporting
                        | PrivateMode::X10Mouse
                        | PrivateMode::NormalMouse
                        | PrivateMode::ButtonEventMouse
                        | PrivateMode::AnyEventMouse
                        | PrivateMode::Utf8Mouse
                        | PrivateMode::SgrMouse
                        | PrivateMode::UrxvtMouse
                        | PrivateMode::SgrPixelsMouse
                )
            })
    })
}

pub(crate) fn csi_plan(
    action: &ParsedCsiAction<'_>,
    status_selected: bool,
    search_rows: SearchDirtyScope,
    can_clear_history: bool,
) -> CsiPlan {
    use CsiPreparation::CancelWrap;
    use CsiPreparation::None;
    use CsiPreparation::Resize;

    let preparation = match action {
        ParsedCsiAction::Cursor(CursorAction::MoveCursor(CursorMove::Backward(_))) => None,
        ParsedCsiAction::Cursor(CursorAction::MoveCursor(_)) => CancelWrap,
        ParsedCsiAction::Screen(edit) if screen_edit::cancels_wrap(edit) => CancelWrap,
        ParsedCsiAction::Resize(ResizeAction::RequestGrid { .. }) => None,
        ParsedCsiAction::Resize(_) => Resize,
        ParsedCsiAction::Mode(
            ModeAction::SetPrivateModes { modes, .. } | ModeAction::RestorePrivateModes { modes },
        ) if modes
            .iter()
            .any(|param| param.first() == Some(&(mode::PrivateMode::Deccolm as u16))) =>
        {
            Resize
        }
        _ => None,
    };
    let targets_status = status::targets_status(action);
    let mut plan = CsiPlan {
        preparation,
        targets_status,
        ..CsiPlan::default()
    };
    match action {
        ParsedCsiAction::Screen(ScreenEdit::SetGraphicsRendition { .. }) => {
            plan.preserve_grapheme = true;
            plan.snapshot = SnapshotDirtyScope::None;
            plan.search = SearchDirtyScope::None;
        }
        ParsedCsiAction::Unsupported
        | ParsedCsiAction::Query(_)
        | ParsedCsiAction::Extension(DecExtension::ColorStack(
            crate::dynamic_color::StackAction::Report,
        )) => {
            plan.snapshot = SnapshotDirtyScope::None;
            plan.search = SearchDirtyScope::None;
        }
        _ if status_selected && targets_status => {
            plan.snapshot = SnapshotDirtyScope::CursorRows;
            plan.search = SearchDirtyScope::None;
        }
        ParsedCsiAction::Screen(ScreenEdit::EraseInDisplay { mode: 3 }) => {
            plan.clear_history = can_clear_history;
        }
        ParsedCsiAction::Screen(ScreenEdit::RepeatLastChar { .. }) => {
            plan.search = search_rows;
        }
        ParsedCsiAction::Screen(
            ScreenEdit::EraseInLine { .. }
            | ScreenEdit::SelectiveEraseLine { .. }
            | ScreenEdit::EraseChars { .. }
            | ScreenEdit::DeleteChars { .. }
            | ScreenEdit::InsertChars { .. },
        ) => {
            plan.search = SearchDirtyScope::CursorRows;
        }
        ParsedCsiAction::Cursor(
            CursorAction::MoveCursor(_)
            | CursorAction::SaveCursor
            | CursorAction::RestoreCursor
            | CursorAction::TabClear { .. }
            | CursorAction::SetCursorStyle { .. },
        ) => {
            plan.search = SearchDirtyScope::None;
        }
        ParsedCsiAction::Mode(
            ModeAction::SetPrivateModes { modes, .. }
            | ModeAction::SavePrivateModes { modes }
            | ModeAction::RestorePrivateModes { modes },
        ) if private_modes_preserve_search(modes) => {
            plan.search = SearchDirtyScope::None;
        }
        ParsedCsiAction::Extension(DecExtension::AssignDecColor { .. }) => {
            plan.search = SearchDirtyScope::None;
            plan.checks_dec_color_change = true;
        }
        _ => {}
    }
    plan
}

pub(crate) fn apply_sgr(
    screen: &mut crate::Screen,
    palette: &config41::ColorPalette,
    dec_color: &crate::DecColorState,
    params: BorrowedParams<'_>,
) {
    if screen::status_line_selected(screen) {
        if let Some(status) = status::status_line_mut(screen) {
            let defaults = (palette.status_line_fg(), palette.status_line_bg());
            crate::color::apply_sgr_groups_with_defaults(
                &mut status.pen,
                params,
                palette,
                defaults,
            );
        }
    } else {
        crate::color::apply_sgr_groups(&mut screen.pen, params, palette);
        crate::screen::palette_sync::sync_screen_erase_defaults(screen, dec_color);
    }
}

pub(crate) fn apply_repeat(
    state: crate::control::ControlState<'_>,
    status_line: bool,
    count: u16,
) {
    let screen = state.screens.active;
    if status_line {
        repeat_status_cell(
            screen,
            state.screens.viewport,
            count,
            state.modes.insert_mode,
            state.modes.grapheme_mode,
            state.legacy_emoji_compatibility,
        );
    } else {
        let viewport = screen::screen_viewport(screen, state.screens.viewport);
        repeat_main_cell(
            screen,
            &viewport,
            count,
            state.modes.insert_mode,
            !screen.is_alternate,
            state.modes.grapheme_mode,
            state.legacy_emoji_compatibility,
        );
    }
}

pub(crate) fn csi_apply(
    mut state: ControlState<'_>,
    action: ParsedCsiAction<'_>,
    plan: CsiPlan,
    effects: &mut crate::TerminalEffects,
) -> PendingApplication {
    if let ParsedCsiAction::Screen(ScreenEdit::RepeatLastChar { count }) = action {
        return PendingApplication::Repeat {
            status_line: screen::status_line_selected(state.screens.active),
            remaining: count.max(1),
        };
    }
    if status::route_csi(&mut state, &action, plan.targets_status) {
        return PendingApplication::None;
    }
    if plan.preparation == CsiPreparation::CancelWrap {
        let screen = &mut *state.screens.active;
        screen.cursor.col = visible_cursor_column(screen, state.screens.viewport);
        screen.last_char = None;
    }
    match action {
        ParsedCsiAction::Unsupported => {}
        ParsedCsiAction::Screen(edit) => screen_edit::apply(state, edit),
        ParsedCsiAction::Cursor(action) => cursor::apply(state, action),
        ParsedCsiAction::Mode(action) => modes::apply(state, action, effects),
        ParsedCsiAction::Query(report) => query::apply(state, report, effects),
        ParsedCsiAction::Resize(action) => {
            if let Some(size) = resize::apply(
                action,
                state.screens,
                state.modes,
                state.colors.palette,
                state.metadata,
                state.protocol,
            ) {
                effects.resize_request = Some(size);
            }
        }
        ParsedCsiAction::Rectangle(action) => {
            rect::apply(state.screens.active, state.screens.viewport, action)
        }
        ParsedCsiAction::Extension(action) => return extension::apply(state, action, effects),
        ParsedCsiAction::Reset(action) => {
            return crate::control::apply_reset(state, action, &mut effects.host_bytes);
        }
    }
    PendingApplication::None
}
#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn da1_and_da3_require_an_omitted_or_zero_parameter() {
    let mut term = TestTerm::new_80x24();
    for (request, reply) in [
        (
            b"\x1b[c".as_slice(),
            b"\x1b[?63;4;6;7;9;15;21;22;28c".as_slice(),
        ),
        (b"\x1b[0c", b"\x1b[?63;4;6;7;9;15;21;22;28c"),
        (b"\x1b[=c", b"\x1bP!|00000000\x1b\\"),
        (b"\x1b[=0c", b"\x1bP!|00000000\x1b\\"),
    ] {
        term.process(request);
        assert_eq!(term.take_pending_output(), reply, "{request:?}");
    }

    for non_request in [
        b"\x1b[1c".as_slice(),
        b"\x1b[0;0c",
        b"\x1b[0:0c",
        b"\x1b[=1c",
        b"\x1b[=0;0c",
        b"\x1b[=0:0c",
    ] {
        term.process(non_request);
        assert!(term.take_pending_output().is_empty(), "{non_request:?}");
    }
}

#[cfg(test)]
#[test]
fn da2_responds_to_requests_but_ignores_replies() {
    let mut term = TestTerm::new_80x24();
    for request in [b"\x1b[>c".as_slice(), b"\x1b[>0c"] {
        term.process(request);
        let reply = term.take_pending_output();
        assert_eq!(reply, b"\x1b[>41;0;0c");
        term.process(&reply);
        assert!(term.take_pending_output().is_empty());
    }

    for non_request in [b"\x1b[>1c".as_slice(), b"\x1b[>0;0;0c", b"\x1b[>0:0c"] {
        term.process(non_request);
        assert!(term.take_pending_output().is_empty(), "{non_request:?}");
    }
}

#[cfg(test)]
mod preparation_tests {
    use crate::test_support::TestTerm;

    #[test]
    fn cursor_movement_cancels_pending_wrap_before_moving() {
        for (sequence, row, col) in [
            (b"\x1b[A".as_slice(), 0, 9),
            (b"\x1b[B", 2, 9),
            (b"\x1b[C", 1, 9),
            (b"\x1b[D", 1, 8),
            (b"\x1b[E", 2, 0),
            (b"\x1b[F", 0, 0),
            (b"\x1b[3;4H", 2, 3),
            (b"\x1b[3d", 2, 9),
            (b"\x1b[4G", 1, 3),
            (b"\x1b[a", 1, 9),
            (b"\x1b[e", 2, 9),
            (b"\x1b[I", 1, 9),
            (b"\x1b[Z", 1, 8),
        ] {
            let mut term = TestTerm::new(10, 4, 100, 16, 8);
            term.process(b"\x1b[2;1Habcdefghij");
            assert_eq!(term.cursor(), (1, 10));

            term.process(sequence);
            assert_eq!(term.cursor(), (row, col), "{sequence:?}");
            term.process(b"\x1b[b");
            assert_eq!(term.cursor(), (row, col), "{sequence:?}");
            term.process(b"X");
            assert_eq!(term.cell_char(row, col), 'X', "{sequence:?}");
        }
    }
}

#[cfg(test)]
mod page_tests {
    use crate::test_support::TestTerm;

    #[test]
    fn page_navigation_bounds_and_position_policies() {
        for (sequence, expected_page, home) in [
            (b"\x1b[0U".as_slice(), 3, true),
            (b"\x1b[65535V", 0, true),
            (b"\x1b[65535 Q", 3, false),
            (b"\x1b[0 R", 1, false),
            (b"\x1b[0 P", 0, false),
            (b"\x1b[65535 P", 3, false),
        ] {
            let mut term = TestTerm::new(10, 6, 100, 16, 8);
            term.allow_host_resize();
            term.process(b"\x1b[1 P\x1b[36t\x1b[3 P\x1b[6;4H\n");
            let page = term.pane.active.page_memory.as_ref().unwrap();
            assert_eq!((page.active_page, page.display_top), (2, 1));
            assert_eq!(term.cursor(), (5, 3));

            term.process(sequence);

            let page = term.pane.active.page_memory.as_ref().unwrap();
            assert_eq!(page.active_page, expected_page, "{sequence:?}");
            assert_eq!(page.display_top, u32::from(!home), "{sequence:?}");
            assert_eq!(
                term.cursor(),
                if home { (0, 0) } else { (5, 3) },
                "{sequence:?}"
            );
        }
    }
}
