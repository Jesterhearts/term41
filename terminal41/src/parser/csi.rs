use vte_mode41::C1Mode;
use vte_mode41::ConformanceLevel;
use vtepp::Params;

use crate::TerminalEffects;
use crate::apply::ActionPlan;
use crate::apply::pane_search_rows;
use crate::apply::run_pane_action;
use crate::control::ControlState;
use crate::dispatch::PendingApplication;
use crate::dynamic_color::StackAction;
use crate::io::keyboard::handle_kitty_keyboard_groups;
use crate::metadata::TitleTarget;
use crate::mode;
use crate::parser::BorrowedParams;
use crate::parser::status;
use crate::parser::write::repeat_main_cell;
use crate::parser::write::repeat_status_cell;
use crate::processing::TerminalAccess;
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
mod modes;
pub(crate) mod private_modes;
mod query;
pub(super) mod rect;
pub(super) mod resize;
mod screen_edit;

use cursor::PageNavigation;
use private_modes::PrivateModeOperation;
use resize::ResizeAction;
use resize::valid_page_lines;

fn is_device_attributes_request(params: &BorrowedParams<'_>) -> bool {
    params.len() <= 1 && matches!(params.get(0), None | Some([0]))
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

fn run_csi(
    access: &mut TerminalAccess<'_, '_>,
    plan: ActionPlan,
    cancel_wrap: bool,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    apply_fn: impl FnOnce(ControlState<'_>, &mut TerminalEffects) -> PendingApplication,
) -> PendingApplication {
    run_pane_action(
        access,
        plan,
        effects,
        trusted_prompt_before,
        |pane, views, _dirty_scope, effects| {
            if cancel_wrap {
                pane.active.cursor.col = visible_cursor_column(&pane.active, &pane.viewport);
                pane.active.last_char = None;
            }
            apply_fn(ControlState::new(pane, views), effects)
        },
    )
}

fn run_state(
    access: &mut TerminalAccess<'_, '_>,
    search: SearchDirtyScope,
    cancel_wrap: bool,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
    apply_fn: impl FnOnce(ControlState<'_>),
) -> PendingApplication {
    run_csi(
        access,
        ActionPlan::csi(SnapshotDirtyScope::All, search),
        cancel_wrap,
        effects,
        trusted_prompt_before,
        |state, _effects| {
            apply_fn(state);
            PendingApplication::None
        },
    )
}

fn run_resize(
    access: &mut TerminalAccess<'_, '_>,
    plan: ActionPlan,
    action: ResizeAction,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> PendingApplication {
    run_csi(
        access,
        plan,
        false,
        effects,
        trusted_prompt_before,
        |state, effects| {
            apply_resize(state, action, effects);
            PendingApplication::None
        },
    )
}

fn ignore_csi(access: &mut TerminalAccess<'_, '_>) -> PendingApplication {
    access.pane().active.grapheme_continuation = false;
    PendingApplication::None
}

fn run_query(
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    query_fn: impl FnOnce(ControlState<'_>, &mut Vec<u8>),
) -> PendingApplication {
    let (pane, views) = access.parts();
    pane.active.grapheme_continuation = false;
    query_fn(ControlState::new(pane, views), &mut effects.host_bytes);
    PendingApplication::None
}

pub(crate) fn apply_resize(
    state: ControlState<'_>,
    action: ResizeAction,
    effects: &mut TerminalEffects,
) {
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

fn push_or_pop_title(
    state: ControlState<'_>,
    target: TitleTarget,
    push: bool,
) {
    let crate::metadata::TerminalMetadata {
        title_stack,
        current_title,
        icon_title,
        icon_title_stack,
        ..
    } = state.metadata;
    if push {
        if target != TitleTarget::Icon && title_stack.len() < 16 {
            title_stack.push(current_title.clone());
        }
        if target != TitleTarget::Window && icon_title_stack.len() < 16 {
            icon_title_stack.push(icon_title.clone());
        }
    } else {
        if target != TitleTarget::Icon
            && let Some(title) = title_stack.pop()
        {
            *current_title = title;
        }
        if target != TitleTarget::Window
            && let Some(title) = icon_title_stack.pop()
        {
            *icon_title = title;
        }
    }
}

fn synchronized_update_index(modes: BorrowedParams<'_>) -> Option<usize> {
    modes
        .iter()
        .position(|group| group.first() == Some(&(mode::PrivateMode::SynchronizedUpdate as u16)))
}

fn apply_private_mode_chunk(
    access: &mut TerminalAccess<'_, '_>,
    modes: BorrowedParams<'_>,
    operation: PrivateModeOperation,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) {
    let has_deccolm = !matches!(operation, PrivateModeOperation::Save)
        && modes
            .iter()
            .any(|param| param.first() == Some(&(mode::PrivateMode::Deccolm as u16)));
    let search = if private_modes_preserve_search(&modes) {
        SearchDirtyScope::None
    } else {
        SearchDirtyScope::Snapshot
    };
    let plan = if has_deccolm {
        ActionPlan {
            search,
            ..ActionPlan::csi_resize()
        }
    } else {
        ActionPlan::csi(SnapshotDirtyScope::All, search)
    };
    run_csi(
        access,
        plan,
        false,
        effects,
        trusted_prompt_before,
        |state, effects| {
            private_modes::apply_private_modes(state, modes, operation, effects);
            PendingApplication::None
        },
    );
}

fn apply_private_mode_csi(
    access: &mut TerminalAccess<'_, '_>,
    modes: BorrowedParams<'_>,
    operation: PrivateModeOperation,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> PendingApplication {
    let split_sync = match operation {
        PrivateModeOperation::Set(true) => true,
        PrivateModeOperation::Restore => {
            access
                .pane()
                .saved_private_modes
                .get(&mode::PrivateMode::SynchronizedUpdate)
                == Some(&true)
        }
        _ => false,
    };
    if !split_sync {
        apply_private_mode_chunk(access, modes, operation, effects, trusted_prompt_before);
        return PendingApplication::None;
    }
    let mut remaining = modes;
    while let Some(index) = synchronized_update_index(remaining) {
        let (before, rest) = remaining.split_at(index);
        if !before.is_empty() {
            apply_private_mode_chunk(access, before, operation, effects, trusted_prompt_before);
        }
        // The captured scene includes earlier modes in this CSI, after their
        // screen changes and snapshot invalidation have settled.
        let (pane, views) = access.parts();
        crate::processing::prepare_synchronized_update(pane, views);
        let (begin, after) = rest.split_at(1);
        apply_private_mode_chunk(access, begin, operation, effects, trusted_prompt_before);
        if after.is_empty() {
            return PendingApplication::None;
        }
        remaining = after;
    }
    apply_private_mode_chunk(access, remaining, operation, effects, trusted_prompt_before);
    PendingApplication::None
}

fn apply_plain_csi(
    access: &mut TerminalAccess<'_, '_>,
    params: BorrowedParams<'_>,
    action: char,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> PendingApplication {
    use SearchDirtyScope::CursorRows as SearchRows;
    use SearchDirtyScope::None as SearchNone;
    use SearchDirtyScope::Snapshot as SearchSnap;

    let first = |default| params.group_first(0).unwrap_or(default);
    let tp = trusted_prompt_before;
    match action {
        'b' => {
            let search = {
                let pane = access.pane();
                pane_search_rows(&pane.active, &pane.viewport)
            };
            let count = first(1).max(1);
            run_csi(
                access,
                ActionPlan::csi(SnapshotDirtyScope::All, search),
                false,
                effects,
                tp,
                |_state, _effects| PendingApplication::Repeat {
                    status_line: false,
                    remaining: count,
                },
            )
        }
        'A' | 'B' | 'C' | 'D' | 'E' | 'F' | 'H' | 'f' | 'd' | 'G' | '`' | 'a' | 'e' | 'I' | 'Z' => {
            run_state(access, SearchNone, action != 'D', effects, tp, |state| {
                cursor::move_cursor(state, action, params);
            })
        }
        's' if access.pane().modes.declrmm => {
            run_state(access, SearchSnap, false, effects, tp, |state| {
                screen_edit::set_left_right_margins(state, first(1), params.group_first(1));
            })
        }
        's' => run_state(access, SearchNone, false, effects, tp, cursor::save_cursor),
        'u' => run_state(
            access,
            SearchNone,
            false,
            effects,
            tp,
            cursor::restore_cursor,
        ),
        'U' | 'V' => {
            let nav = if action == 'U' {
                PageNavigation::Next(first(1))
            } else {
                PageNavigation::Previous(first(1))
            };
            run_state(access, SearchSnap, false, effects, tp, |state| {
                cursor::select_page_and_home(state, nav);
            })
        }
        'g' => run_state(access, SearchNone, false, effects, tp, |state| {
            cursor::tab_clear(state, first(0));
        }),
        'J' => {
            let mode = first(0);
            let clear_history = mode == 3 && {
                let active = &access.pane().active;
                !active.is_alternate() && !screen::page_memory_active(active)
            };
            let plan = ActionPlan {
                clear_history,
                ..ActionPlan::csi(SnapshotDirtyScope::All, SearchSnap)
            };
            run_csi(access, plan, true, effects, tp, |state, _effects| {
                screen_edit::erase_in_display(state, mode);
                PendingApplication::None
            })
        }
        'K' => run_state(access, SearchRows, true, effects, tp, |state| {
            screen_edit::erase_in_line(state, first(0));
        }),
        'L' | 'M' | 'S' | 'T' => {
            run_state(
                access,
                SearchSnap,
                false,
                effects,
                tp,
                |state| match action {
                    'L' => screen_edit::insert_lines(state, first(1)),
                    'M' => screen_edit::delete_lines(state, first(1)),
                    'S' => screen_edit::scroll_up(state, first(1)),
                    _ => screen_edit::scroll_down(state, first(1)),
                },
            )
        }
        'P' | '@' | 'X' => run_state(
            access,
            SearchRows,
            true,
            effects,
            tp,
            |state| match action {
                'P' => screen_edit::delete_chars(state, first(1)),
                '@' => screen_edit::insert_chars(state, first(1)),
                _ => screen_edit::erase_chars(state, first(1)),
            },
        ),
        'r' => run_state(access, SearchSnap, false, effects, tp, |state| {
            screen_edit::set_scroll_region(state, first(1), params.group_first(1));
        }),
        'h' | 'l' => run_state(access, SearchSnap, false, effects, tp, |state| {
            modes::set_ansi_modes(state.modes, action == 'h', params);
        }),
        'c' if is_device_attributes_request(&params) => {
            run_query(access, effects, query::report_primary_device_attrs)
        }
        'n' => run_query(access, effects, |state, output| {
            query::device_status_report(state, first(0), output);
        }),
        't' => {
            let ps = first(0);
            if params.len() <= 1 && valid_page_lines(ps).is_some() {
                run_resize(
                    access,
                    ActionPlan::csi_resize(),
                    ResizeAction::WindowLines(ps),
                    effects,
                    tp,
                )
            } else {
                match ps {
                    8 if params.len() == 3 => run_resize(
                        access,
                        ActionPlan::csi(SnapshotDirtyScope::All, SearchSnap),
                        ResizeAction::RequestGrid {
                            rows: params.group_first(1).unwrap_or(0),
                            cols: params.group_first(2).unwrap_or(0),
                        },
                        effects,
                        tp,
                    ),
                    14 | 16 | 18 => run_query(access, effects, |state, output| {
                        query::report_window_metric(state, ps, output);
                    }),
                    19 if params.len() == 1 => run_query(access, effects, |state, output| {
                        query::report_window_metric(state, 19, output);
                    }),
                    22 | 23 => {
                        let Some(target) = TitleTarget::parse(params.group_first(1).unwrap_or(0))
                            .filter(|_| params.len() <= 2)
                        else {
                            return ignore_csi(access);
                        };
                        run_state(access, SearchSnap, false, effects, tp, |state| {
                            push_or_pop_title(state, target, ps == 22);
                        })
                    }
                    _ => ignore_csi(access),
                }
            }
        }
        'y' if first(0) == 4 => run_csi(
            access,
            ActionPlan::csi(SnapshotDirtyScope::All, SearchSnap),
            false,
            effects,
            tp,
            |state, _effects| crate::control::self_test(state, params),
        ),
        _ => ignore_csi(access),
    }
}

pub(crate) fn apply_csi(
    access: &mut TerminalAccess<'_, '_>,
    params: &Params,
    intermediates: &[u8],
    action: char,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> PendingApplication {
    use SearchDirtyScope::CursorRows as SearchRows;
    use SearchDirtyScope::None as SearchNone;
    use SearchDirtyScope::Snapshot as SearchSnap;
    use SnapshotDirtyScope::All;

    if intermediates.is_empty() && action == 'm' {
        let pane = access.pane();
        apply_sgr(
            &mut pane.active,
            &pane.colors.palette,
            &pane.colors.dec_color,
            BorrowedParams::from_vte(params),
        );
        return PendingApplication::None;
    }
    if params.has_subparams() {
        return ignore_csi(access);
    }
    let params = BorrowedParams::from_vte(params);
    let tp = trusted_prompt_before;
    if screen::status_line_selected(&access.pane().active)
        && (intermediates.is_empty() || (intermediates == b"?" && matches!(action, 'J' | 'K')))
    {
        return status::apply_csi(access, params, intermediates, action, effects, tp);
    }
    if intermediates.is_empty() {
        return apply_plain_csi(access, params, action, effects, tp);
    }

    let first = |default| params.group_first(0).unwrap_or(default);
    let triplet = || {
        Some((
            params.group_first(0)?,
            params.group_first(1)?,
            params.group_first(2)?,
        ))
    };
    match (intermediates, action) {
        (b"#", 'P' | 'Q' | 'R') => {
            let slot = usize::from(first(0));
            if params.len() > 1 || slot > crate::dynamic_color::MAX_COLOR_STACK_SLOTS {
                return ignore_csi(access);
            }
            match action {
                'R' if slot == 0 => run_query(access, effects, |state, output| {
                    let mut tmp = TerminalEffects::default();
                    crate::dynamic_color::apply_stack(StackAction::Report, state, &mut tmp);
                    output.extend_from_slice(&tmp.host_bytes);
                }),
                'P' | 'Q' => {
                    let stack_action = if action == 'P' {
                        StackAction::Push(slot)
                    } else {
                        StackAction::Pop(slot)
                    };
                    run_csi(
                        access,
                        ActionPlan::csi(All, SearchSnap),
                        false,
                        effects,
                        tp,
                        |state, effects| {
                            crate::dynamic_color::apply_stack(stack_action, state, effects);
                            PendingApplication::None
                        },
                    )
                }
                _ => ignore_csi(access),
            }
        }
        (b"*", 'z') => {
            let id = first(0);
            run_csi(
                access,
                ActionPlan::csi(All, SearchSnap),
                false,
                effects,
                tp,
                |state, _effects| {
                    if state.protocol.macro_feature_enabled() {
                        PendingApplication::Macro(id)
                    } else {
                        PendingApplication::None
                    }
                },
            )
        }
        (b",", '|') if let Some((item, fg, bg)) = triplet() => run_pane_action(
            access,
            ActionPlan::csi(All, SearchNone),
            effects,
            tp,
            |pane, views, dirty_scope, _effects| {
                let text_before = pane.colors.dec_color.text;
                let frame_before = pane.colors.dec_color.window_frame;
                let state = ControlState::new(pane, views);
                crate::dynamic_color::assign_dec_color(
                    state.colors,
                    [state.screens.active, state.screens.stash],
                    (item, fg, bg),
                );
                if pane.colors.dec_color.text == text_before
                    && pane.colors.dec_color.window_frame == frame_before
                {
                    *dirty_scope = SnapshotDirtyScope::None;
                }
                PendingApplication::None
            },
        ),
        (b",", '}') if let Some((item, fg, bg)) = triplet() => {
            run_state(access, SearchSnap, false, effects, tp, |state| {
                crate::dec_assign_alternate_text_color(
                    std::sync::Arc::make_mut(state.colors.dec),
                    item,
                    fg,
                    bg,
                );
            })
        }
        (b")", '{') => run_state(access, SearchSnap, false, effects, tp, |state| {
            crate::dec_select_lookup_table(std::sync::Arc::make_mut(state.colors.dec), first(0));
        }),
        (b"$", 'u') => match params.group_first(0) {
            Some(1) => run_query(access, effects, query::report_terminal_state),
            Some(2) => {
                let Some(space) = params
                    .group_first(1)
                    .and_then(|space| crate::DecColorSpace::from_param(Some(space)))
                else {
                    return ignore_csi(access);
                };
                run_query(access, effects, |state, output| {
                    query::report_color_table(state, space, output);
                })
            }
            _ => ignore_csi(access),
        },
        (b"?", 'h' | 'l' | 's' | 'r') => {
            let op = match action {
                'h' => PrivateModeOperation::Set(true),
                'l' => PrivateModeOperation::Set(false),
                's' => PrivateModeOperation::Save,
                _ => PrivateModeOperation::Restore,
            };
            apply_private_mode_csi(access, params, op, effects, tp)
        }
        (b"?", 'J') => run_state(access, SearchSnap, true, effects, tp, |state| {
            screen_edit::selective_erase_display(state, first(0));
        }),
        (b"?", 'K') => run_state(access, SearchRows, true, effects, tp, |state| {
            screen_edit::selective_erase_line(state, first(0));
        }),
        (b"?", 'm') if params.len() == 1 && params.get(0) == Some(&[4][..]) => {
            run_query(access, effects, |state, output| {
                modes::report_modify_other_keys(state.modes, output);
            })
        }
        (b"?", 'u') => run_query(access, effects, |state, output| {
            handle_kitty_keyboard_groups(b'?', params, state.keyboard, state.modes.c1_mode, output);
        }),
        (b"?", 'n') => match (params.get(0), params.get(1), params.len()) {
            (Some(&[selector]), None, 1) => run_query(access, effects, |state, output| {
                query::private_device_status_report(state, selector, 0, output);
            }),
            (Some([63]), Some(&[request_id]), 2) => run_query(access, effects, |state, output| {
                query::private_device_status_report(state, 63, request_id, output);
            }),
            _ => ignore_csi(access),
        },
        (b"?$", 'p') => run_query(access, effects, |state, output| {
            query::report_private_mode(state, first(0), output);
        }),
        (b"$", '}') => run_state(access, SearchSnap, false, effects, tp, |state| {
            status::select_display(state.screens.active, first(0));
        }),
        (b"$", '~') => run_resize(
            access,
            ActionPlan::csi_resize(),
            ResizeAction::StatusDisplay(first(0)),
            effects,
            tp,
        ),
        (b"$", 'w') => run_query(access, effects, |state, output| {
            query::report_status(state, first(0), output);
        }),
        (b"$", 'p') => run_query(access, effects, |state, output| {
            query::report_ansi_mode(state, first(0), output);
        }),
        (b"$", '|') => run_resize(
            access,
            ActionPlan::csi_resize(),
            ResizeAction::Columns(first(80)),
            effects,
            tp,
        ),
        (b"$", _) if let Some(rect_action) = rect::parse(action, params) => {
            run_state(access, SearchSnap, false, effects, tp, |state| {
                rect::apply(state.screens.active, state.screens.viewport, rect_action);
            })
        }
        (b"#", 'y') if params.len() <= 1 => {
            run_state(access, SearchSnap, false, effects, tp, |state| {
                if state.protocol.feature_permissions.screen_checksums {
                    state.modes.checksum_flags = first(0);
                }
            })
        }
        (b"*", 'y') if params.len() <= 6 => run_query(access, effects, |state, output| {
            query::rectangle_checksum(state, params, output);
        }),
        (b"*", '|') => run_resize(
            access,
            ActionPlan::csi_resize(),
            ResizeAction::ScreenLines(first(24)),
            effects,
            tp,
        ),
        (b"*", '}') => run_state(access, SearchSnap, false, effects, tp, |state| {
            if state.protocol.feature_permissions.udks.allow() {
                state.protocol.udks.set_local_function_keys(params);
            }
        }),
        (b"*", 'x')
            if let Some(extent) = match first(0) {
                2 => Some(grid::AttrChangeExtent::Rectangle),
                0 | 1 => Some(grid::AttrChangeExtent::Stream),
                _ => None,
            } =>
        {
            run_state(access, SearchSnap, false, effects, tp, |state| {
                state.screens.active.attr_change_extent = extent;
            })
        }
        (b" ", 'q') => run_state(access, SearchNone, false, effects, tp, |state| {
            cursor::set_cursor_style(state, first(0));
        }),
        (b" ", '@' | 'A') => run_state(access, SearchSnap, false, effects, tp, |state| {
            screen_edit::scroll_horizontal(state, first(1), action == '@');
        }),
        (b" ", 'P' | 'Q' | 'R') => {
            let nav = match action {
                'P' => PageNavigation::Select(first(1)),
                'Q' => PageNavigation::Next(first(1)),
                _ => PageNavigation::Previous(first(1)),
            };
            run_state(access, SearchSnap, false, effects, tp, |state| {
                cursor::select_page(state, nav);
            })
        }
        (b"\"", 'p') if let Some(level) = ConformanceLevel::from_decscl(first(0)) => {
            let ps2 = params.group_first(1).unwrap_or(0);
            let c1_mode = if level.supports_c1_negotiation() {
                C1Mode::from_decscl(Some(ps2))
            } else {
                C1Mode::SevenBit
            };
            run_csi(
                access,
                ActionPlan::csi(All, SearchSnap),
                false,
                effects,
                tp,
                |state, _effects| crate::control::soft_reset(state, Some((level, c1_mode))),
            )
        }
        (b"\"", 'q') => run_state(access, SearchSnap, false, effects, tp, |state| {
            status::set_character_protection(state.screens.active, first(0));
        }),
        (b"'", '}' | '~') => run_state(access, SearchSnap, true, effects, tp, |state| {
            screen_edit::edit_columns(state, first(1), action == '}');
        }),
        (b"'", _) if let Some(command) = crate::locator::parse(action, params) => run_csi(
            access,
            ActionPlan::csi(All, SearchSnap),
            false,
            effects,
            tp,
            |state, effects| {
                crate::locator::apply(
                    state.modes,
                    command,
                    crate::report::current_page_number(state.screens.active),
                    &mut effects.host_bytes,
                );
                PendingApplication::None
            },
        ),
        (b"!", 'p') => run_csi(
            access,
            ActionPlan::csi(All, SearchSnap),
            false,
            effects,
            tp,
            |state, _effects| crate::control::soft_reset(state, None),
        ),
        (b"&", 'u') => run_query(access, effects, query::report_upss),
        (b"+", 'p') => {
            let confirmation_param = params.get(0).and_then(|group| group.first().copied());
            run_csi(
                access,
                ActionPlan::csi(All, SearchSnap),
                false,
                effects,
                tp,
                |state, effects| {
                    crate::control::reset_with_confirmation(
                        state,
                        confirmation_param,
                        &mut effects.host_bytes,
                    )
                },
            )
        }
        (b"+", 'q') => run_state(access, SearchSnap, false, effects, tp, |state| {
            if state.protocol.feature_permissions.udks.allow() {
                state.protocol.udks.set_local_functions(params);
            }
        }),
        (b"+", 'r') => run_state(access, SearchSnap, false, effects, tp, |state| {
            if state.protocol.feature_permissions.udks.allow() {
                state.protocol.udks.set_modifier_keys(params);
            }
        }),
        ([intermediate @ (b'>' | b'<' | b'=')], 'u') => run_csi(
            access,
            ActionPlan::csi(All, SearchSnap),
            false,
            effects,
            tp,
            |state, effects| {
                handle_kitty_keyboard_groups(
                    *intermediate,
                    params,
                    state.keyboard,
                    state.modes.c1_mode,
                    &mut effects.host_bytes,
                );
                PendingApplication::None
            },
        ),
        (b">", 'm' | 'n') if params.get(0) == Some(&[4][..]) => {
            use crate::ModifyOtherKeys;
            let level = match (action, params.get(1)) {
                ('n', _) | (_, None) | ('m', Some([0])) => ModifyOtherKeys::Off,
                ('m', Some([1])) => ModifyOtherKeys::ExceptLegacy,
                ('m', Some([2])) => ModifyOtherKeys::All,
                _ => return ignore_csi(access),
            };
            run_state(access, SearchSnap, false, effects, tp, |state| {
                state.modes.legacy_keys.modify_other_keys = level;
            })
        }
        (b">", 's') => {
            let enable = match (params.len(), params.get(0)) {
                (0, None) | (1, Some([0])) => false,
                (1, Some([1])) => true,
                _ => return ignore_csi(access),
            };
            run_state(access, SearchSnap, false, effects, tp, |state| {
                state.modes.shift_escape = state.modes.allow_shift_escape && enable;
            })
        }
        (b">", 'q') => run_query(access, effects, query::report_xtversion),
        (b">", 'c') if is_device_attributes_request(&params) => {
            run_query(access, effects, query::report_secondary_device_attrs)
        }
        (b"=", 'c') if is_device_attributes_request(&params) => {
            run_query(access, effects, query::report_tertiary_device_attrs)
        }
        _ => ignore_csi(access),
    }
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
