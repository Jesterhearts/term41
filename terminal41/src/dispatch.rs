#![allow(clippy::too_many_arguments)]

use config41::ColorPalette;
use smol_str::SmolStr;
use vtepp::Action;
use vtepp::Intermediates;
use vtepp::Params;

use crate::C1Mode;
use crate::DecColorSpace;
use crate::DecColorState;
use crate::FeaturePermissions;
use crate::TerminalEffects;
use crate::TerminalModes;
use crate::Vt52CursorAddr;
use crate::conformance;
use crate::dec::color::TEXT_COLOR_ASSIGNMENT_CLASS;
use crate::dec::color::assign_color;
use crate::dec_assign_alternate_text_color;
use crate::dec_select_lookup_table;
use crate::dynamic_color::RuntimeColorOverrides;
use crate::dynamic_color::effective_runtime_palette;
use crate::osc::handle_osc;
use crate::parser::ParsedCsiAction;
use crate::parser::ParsedEscAction;
use crate::parser::csi_parse;
use crate::parser::current_row_display_cols;
use crate::parser::esc_parse;
use crate::parser::execute_status;
use crate::parser::execute_with_scrollback_policy;
use crate::parser::put_8bit_byte_with_scrollback_policy;
use crate::parser::put_ascii_run_with_scrollback_policy;
use crate::parser::put_grapheme_text;
use crate::parser::put_printable_with_scrollback_policy_and_emoji_compat;
use crate::parser::put_status_8bit_byte;
use crate::parser::put_status_ascii_run;
use crate::parser::put_status_printable;
use crate::parser::put_status_text_run;
use crate::parser::put_text_run_with_scrollback_policy_and_emoji_compat;
use crate::report;
use crate::report_color_table;
use crate::screen;
use crate::screen::Screen;
use crate::screen::grid::Viewport;
use crate::screen::palette_sync::apply_palette_to_screens;

#[derive(Debug)]
pub(super) enum SpecialCsi {
    InvokeMacro(u16),
    AssignDecColor { item: u16, fg: u16, bg: u16 },
    AssignDecAlternateTextColor { item: u16, fg: u16, bg: u16 },
    SelectDecLookupTable(u16),
    ReportTerminalState,
    ReportColorTable(DecColorSpace),
}

#[derive(Debug)]
pub(super) enum TerminalAction<'a> {
    Ignore,
    Basic(BasicAction<'a>),
    Vt52(Vt52Action<'a>),
    Csi(CsiAction<'a>),
    Esc(EscAction),
    Osc(OscAction),
    Apc(ApcAction),
}

#[derive(Debug)]
pub(super) enum BasicAction<'a> {
    PrintAscii(&'a [u8]),
    PrintText(&'a str),
    Print(SmolStr),
    Print8Bit(u8),
    Execute(u8),
}

#[derive(Debug)]
pub(super) enum Vt52Action<'a> {
    AwaitCursorColumn,
    CursorPosition {
        row: u32,
        col: u32,
        trailing_ascii: &'a [u8],
        grapheme_mode: bool,
    },
}

#[derive(Debug)]
pub(super) enum CsiAction<'a> {
    Ignore,
    Special(SpecialCsi),
    ColorStack(crate::dynamic_color::StackAction),
    Parsed(ParsedCsiAction<'a>),
}

#[derive(Debug)]
pub(super) enum EscAction {
    Parsed(ParsedEscAction),
}

pub(super) enum OscAction {
    Standard(Vec<u8>, vtepp::OscTerminator),
    ItermGraphics(ItermGraphics),
    TextSizing(Vec<u8>),
}

const ITERM_OSC_PREFIX: &[u8] = b"1337;";

pub(super) struct ItermGraphics(Vec<u8>);

impl ItermGraphics {
    pub(super) fn payload(&self) -> &[u8] {
        &self.0[ITERM_OSC_PREFIX.len()..]
    }
}

impl std::fmt::Debug for OscAction {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match self {
            Self::Standard(bytes, terminator) => {
                let (command, rest) = crate::osc::split_osc(bytes);
                match crate::osc::osc_number(command) {
                    Some(52) => {
                        let (_, payload) = crate::osc::split_osc(rest);
                        let operation = if payload == b"?" { "read" } else { "write" };
                        debug_clipboard(f, operation, payload.len())
                    }
                    Some(5522) => f
                        .debug_struct("KittyClipboard")
                        .field("payload_bytes", &rest.len())
                        .finish(),
                    Some(1337) if let Some(payload) = rest.strip_prefix(b"Copy=:") => {
                        debug_clipboard(f, "write", payload.len())
                    }
                    _ => f
                        .debug_tuple("Standard")
                        .field(bytes)
                        .field(terminator)
                        .finish(),
                }
            }
            Self::ItermGraphics(graphics) => f
                .debug_struct("ItermGraphics")
                .field("payload_bytes", &graphics.payload().len())
                .finish(),
            Self::TextSizing(bytes) => f.debug_tuple("TextSizing").field(bytes).finish(),
        }
    }
}

fn debug_clipboard(
    f: &mut std::fmt::Formatter<'_>,
    operation: &str,
    payload_bytes: usize,
) -> std::fmt::Result {
    f.debug_struct("Clipboard")
        .field("operation", &operation)
        .field("payload_bytes", &payload_bytes)
        .finish()
}

#[derive(Debug)]
pub(super) enum ApcAction {
    Glyph(Vec<u8>),
    KittyGraphics(Vec<u8>),
    Cancel,
}

pub(crate) enum PendingApplication {
    None,
    ResetTextEncoding,
    Macro(u16),
    Repeat { status_line: bool, remaining: u16 },
}

pub(super) fn classify_action<'action, 'data>(
    screen: &Screen,
    modes: &TerminalModes,
    drcs: &crate::drcs::DrcsStore,
    vt52_cursor_addr: &mut Vt52CursorAddr,
    action: &'action mut Action<'data>,
) -> TerminalAction<'action>
where
    'data: 'action,
{
    if let Some(vt52_action) =
        classify_vt52_cursor_action(vt52_cursor_addr, action, modes.grapheme_mode)
    {
        return TerminalAction::Vt52(vt52_action);
    }

    if modes.vt52_mode && matches!(action, Action::CsiDispatch { .. }) {
        return TerminalAction::Ignore;
    }

    match action {
        Action::PrintAscii(run) => TerminalAction::Basic(BasicAction::PrintAscii(run)),
        Action::PrintText(run) => TerminalAction::Basic(BasicAction::PrintText(run)),
        Action::Print(text) => TerminalAction::Basic(BasicAction::Print(text.clone())),
        Action::Print8Bit(byte) => TerminalAction::Basic(BasicAction::Print8Bit(*byte)),
        Action::Execute(byte @ (0x84 | 0x85 | 0x88 | 0x8D | 0x8E | 0x8F)) if !modes.vt52_mode => {
            TerminalAction::Esc(EscAction::Parsed(esc_parse(modes, drcs, &[], *byte - 0x40)))
        }
        Action::Execute(byte) => TerminalAction::Basic(BasicAction::Execute(*byte)),
        Action::CsiDispatch {
            params,
            intermediates,
            action,
        } => TerminalAction::Csi(classify_csi_action(
            screen,
            modes,
            params,
            intermediates,
            *action,
        )),
        Action::EscDispatch {
            intermediates,
            byte,
        } => TerminalAction::Esc(EscAction::Parsed(esc_parse(
            modes,
            drcs,
            intermediates.as_slice(),
            *byte,
        ))),
        Action::OscDispatch(data, terminator) => {
            TerminalAction::Osc(classify_osc_action(std::mem::take(data), *terminator))
        }
        Action::ApcDispatch(data) if data.starts_with(b"25a1;") => {
            TerminalAction::Apc(ApcAction::Glyph(std::mem::take(data)))
        }
        Action::ApcDispatch(data) => {
            TerminalAction::Apc(ApcAction::KittyGraphics(std::mem::take(data)))
        }
        Action::CancelApc => TerminalAction::Apc(ApcAction::Cancel),
        Action::Hook { .. }
        | Action::Put(_)
        | Action::Unhook
        | Action::CancelDcs
        | Action::CancelOsc => TerminalAction::Ignore,
    }
}

pub(super) fn apply_basic_action(
    action: BasicAction<'_>,
    active: &mut Screen,
    viewport: &Viewport,
    insert_mode: bool,
    newline_mode: bool,
    bell_pending: &mut bool,
    preserve_top_origin_scrollback: bool,
    legacy_emoji_compatibility: crate::apply::EmojiPolicy,
    grapheme_mode: bool,
    grapheme_widths: Option<&mut font41::GraphemeWidths>,
) {
    if grapheme_mode {
        let text = match &action {
            BasicAction::PrintAscii(run) => Some(str::from_utf8(run).unwrap()),
            BasicAction::PrintText(run) => Some(*run),
            BasicAction::Print(text) => Some(text.as_str()),
            BasicAction::Print8Bit(_) | BasicAction::Execute(_) => None,
        };
        if let Some(text) = text {
            let view = screen::screen_viewport(active, viewport);
            put_grapheme_text(
                active,
                &view,
                text,
                insert_mode,
                preserve_top_origin_scrollback,
                grapheme_widths,
            );
            return;
        }
    }
    // The writer decides whether a raw byte is ignored or ends a grapheme.
    if !matches!(action, BasicAction::Print8Bit(_)) {
        active.grapheme_continuation = false;
    }
    if screen::status_line_selected(active) {
        match action {
            BasicAction::PrintAscii(run) => {
                put_status_ascii_run(active, viewport, run, insert_mode)
            }
            BasicAction::PrintText(run) => put_status_text_run(
                active,
                viewport,
                run,
                insert_mode,
                legacy_emoji_compatibility,
            ),
            BasicAction::Print(text) => put_status_printable(
                active,
                viewport,
                text,
                insert_mode,
                legacy_emoji_compatibility,
            ),
            BasicAction::Print8Bit(byte) => {
                put_status_8bit_byte(active, viewport, byte, insert_mode)
            }
            BasicAction::Execute(byte) => execute_status(active, byte, bell_pending, newline_mode),
        }
        return;
    }
    let view = screen::screen_viewport(active, viewport);
    match action {
        BasicAction::PrintAscii(run) => put_ascii_run_with_scrollback_policy(
            active,
            &view,
            run,
            insert_mode,
            preserve_top_origin_scrollback,
        ),
        BasicAction::PrintText(run) => put_text_run_with_scrollback_policy_and_emoji_compat(
            active,
            &view,
            run,
            insert_mode,
            preserve_top_origin_scrollback,
            legacy_emoji_compatibility,
        ),
        BasicAction::Print(text) => put_printable_with_scrollback_policy_and_emoji_compat(
            active,
            &view,
            text,
            insert_mode,
            preserve_top_origin_scrollback,
            legacy_emoji_compatibility,
        ),
        BasicAction::Print8Bit(byte) => put_8bit_byte_with_scrollback_policy(
            active,
            &view,
            byte,
            insert_mode,
            preserve_top_origin_scrollback,
        ),
        BasicAction::Execute(byte) => execute_with_scrollback_policy(
            active,
            &view,
            byte,
            bell_pending,
            newline_mode,
            preserve_top_origin_scrollback,
        ),
    }
}

pub(super) fn apply_vt52_action(
    action: Vt52Action<'_>,
    active: &mut Screen,
    viewport: &Viewport,
    insert_mode: bool,
    preserve_top_origin_scrollback: bool,
) {
    let Vt52Action::CursorPosition {
        row,
        col,
        trailing_ascii,
        grapheme_mode,
    } = action
    else {
        return;
    };
    if screen::status_line_selected(active) {
        let status = active.status_line.as_mut().expect("selected status line");
        status.cursor.row = 0;
        status.cursor.col = col.min(status.row.len().saturating_sub(1));
        status.last_char = None;
    } else {
        active.cursor.row = row.min(viewport.rows.saturating_sub(1));
        let cols = current_row_display_cols(active, viewport);
        active.cursor.col = col.min(cols.saturating_sub(1));
        // Addressing just outside a margin must not trigger wrapping.
        active.last_char = None;
    }
    if trailing_ascii.is_empty() {
        return;
    }
    if grapheme_mode {
        let view = screen::screen_viewport(active, viewport);
        // Only non-ASCII ambiguous characters need cached font widths.
        put_grapheme_text(
            active,
            &view,
            str::from_utf8(trailing_ascii).unwrap(),
            insert_mode,
            preserve_top_origin_scrollback,
            None,
        );
    } else if screen::status_line_selected(active) {
        put_status_ascii_run(active, viewport, trailing_ascii, insert_mode);
    } else {
        let view = screen::screen_viewport(active, viewport);
        put_ascii_run_with_scrollback_policy(
            active,
            &view,
            trailing_ascii,
            insert_mode,
            preserve_top_origin_scrollback,
        );
    }
}

pub(super) fn apply_osc_action(
    action: OscAction,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
) {
    match action {
        OscAction::TextSizing(data) => {
            let terminal = access.terminal();
            let active = &mut terminal.active;
            let view = screen::screen_viewport(active, &terminal.viewport);
            let preserve_scrollback = !terminal.on_alt_screen;
            crate::parser::write::put_sized_text(
                active,
                &view,
                &data,
                terminal.modes.insert_mode,
                preserve_scrollback,
                terminal.modes.grapheme_mode,
            );
        }
        OscAction::Standard(data, terminator) => handle_osc(&data, terminator, access, effects),
        OscAction::ItermGraphics(_) => {
            unreachable!("image actions are dispatched before OSC application")
        }
    }
}

#[bon::builder]
pub(super) fn apply_special_csi(
    special: SpecialCsi,
    active: &mut Screen,
    stash: &mut Screen,
    palette: &mut ColorPalette,
    base_palette: &ColorPalette,
    dec_color: &mut DecColorState,
    runtime_colors: &RuntimeColorOverrides,
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    feature_permissions: &FeaturePermissions,
) -> PendingApplication {
    match special {
        SpecialCsi::InvokeMacro(id)
            if crate::feature::macro_feature_enabled(feature_permissions) =>
        {
            PendingApplication::Macro(id)
        }
        SpecialCsi::InvokeMacro(_) => PendingApplication::None,
        SpecialCsi::AssignDecColor { item, fg, bg } => {
            assign_dec_color(
                active,
                stash,
                palette,
                base_palette,
                dec_color,
                runtime_colors,
                item,
                fg,
                bg,
            );
            PendingApplication::None
        }
        SpecialCsi::AssignDecAlternateTextColor { item, fg, bg } => {
            dec_assign_alternate_text_color(dec_color, item, fg, bg);
            PendingApplication::None
        }
        SpecialCsi::SelectDecLookupTable(selection) => {
            dec_select_lookup_table(dec_color, selection);
            PendingApplication::None
        }
        SpecialCsi::ReportTerminalState => {
            write_terminal_state_report(active, pending_output, c1_mode);
            PendingApplication::None
        }
        SpecialCsi::ReportColorTable(space) => {
            write_color_table_report(dec_color, pending_output, c1_mode, space);
            PendingApplication::None
        }
    }
}

fn classify_vt52_cursor_action<'a>(
    vt52_cursor_addr: &mut Vt52CursorAddr,
    action: &Action<'a>,
    grapheme_mode: bool,
) -> Option<Vt52Action<'a>> {
    if *vt52_cursor_addr == Vt52CursorAddr::Idle {
        return None;
    }

    let byte_opt = match action {
        Action::PrintAscii(run) => run.first().copied(),
        // In a VT52 address, DEL is a space-offset coordinate.
        Action::Print8Bit(0x7f) => Some(0x7f),
        // CAN and SUB cancel the address instead of supplying a coordinate.
        Action::Execute(0x18 | 0x1a) => None,
        Action::Execute(byte) => Some(*byte),
        _ => None,
    };

    match (*vt52_cursor_addr, byte_opt) {
        (Vt52CursorAddr::AwaitingRow, Some(byte)) => {
            *vt52_cursor_addr = Vt52CursorAddr::AwaitingCol(byte.saturating_sub(0x20));
            if let Action::PrintAscii(run) = action
                && run.len() >= 2
            {
                *vt52_cursor_addr = Vt52CursorAddr::Idle;
                return Some(Vt52Action::CursorPosition {
                    row: byte.saturating_sub(0x20) as u32,
                    col: run[1].saturating_sub(0x20) as u32,
                    trailing_ascii: &run[2..],
                    grapheme_mode,
                });
            }
            Some(Vt52Action::AwaitCursorColumn)
        }
        (Vt52CursorAddr::AwaitingCol(row), Some(byte)) => {
            *vt52_cursor_addr = Vt52CursorAddr::Idle;
            let trailing_ascii = match action {
                Action::PrintAscii(run) if run.len() > 1 => &run[1..],
                _ => &[],
            };
            Some(Vt52Action::CursorPosition {
                row: row as u32,
                col: byte.saturating_sub(0x20) as u32,
                trailing_ascii,
                grapheme_mode,
            })
        }
        _ => {
            *vt52_cursor_addr = Vt52CursorAddr::Idle;
            None
        }
    }
}

fn classify_csi_action<'a>(
    screen: &Screen,
    modes: &TerminalModes,
    params: &'a Params,
    intermediates: &Intermediates,
    action: char,
) -> CsiAction<'a> {
    if !(intermediates.as_slice().is_empty() && action == 'm')
        && params.iter().any(|group| group.len() > 1)
    {
        return CsiAction::Ignore;
    }
    let special = match (intermediates.as_slice(), action) {
        (b"#", 'P' | 'Q' | 'R') => {
            use crate::dynamic_color::StackAction;
            let mut groups = params.iter();
            let slot = match groups.next() {
                None => 0,
                Some(&[slot])
                    if usize::from(slot) <= crate::dynamic_color::MAX_COLOR_STACK_SLOTS =>
                {
                    usize::from(slot)
                }
                _ => return CsiAction::Ignore,
            };
            if groups.next().is_some() {
                return CsiAction::Ignore;
            }
            return CsiAction::ColorStack(match action {
                'P' => StackAction::Push(slot),
                'Q' => StackAction::Pop(slot),
                _ if slot == 0 => StackAction::Report,
                _ => return CsiAction::Ignore,
            });
        }
        (b"*", 'z') => SpecialCsi::InvokeMacro(first_param(params)),
        (b",", '|') => {
            let Some((item, fg, bg)) = first_triplet(params) else {
                return CsiAction::Ignore;
            };
            SpecialCsi::AssignDecColor { item, fg, bg }
        }
        (b",", '}') => {
            let Some((item, fg, bg)) = first_triplet(params) else {
                return CsiAction::Ignore;
            };
            SpecialCsi::AssignDecAlternateTextColor { item, fg, bg }
        }
        (b")", '{') => SpecialCsi::SelectDecLookupTable(first_param(params)),
        (b"$", 'u') => match first_param(params) {
            1 => SpecialCsi::ReportTerminalState,
            2 => {
                let space = params
                    .iter()
                    .nth(1)
                    .and_then(|group| group.first().copied())
                    .and_then(|space| DecColorSpace::from_param(Some(space)));
                let Some(space) = space else {
                    return CsiAction::Ignore;
                };
                SpecialCsi::ReportColorTable(space)
            }
            _ => return CsiAction::Ignore,
        },
        _ => {
            return CsiAction::Parsed(csi_parse(
                screen,
                modes,
                params,
                intermediates.as_slice(),
                action,
            ));
        }
    };
    CsiAction::Special(special)
}

fn classify_osc_action(
    data: Vec<u8>,
    terminator: vtepp::OscTerminator,
) -> OscAction {
    if data.starts_with(b"66;") {
        return OscAction::TextSizing(data);
    }
    if classify_iterm_graphics(&data).is_some() {
        return OscAction::ItermGraphics(ItermGraphics(data));
    }
    OscAction::Standard(data, terminator)
}

pub(super) fn classify_iterm_graphics(data: &[u8]) -> Option<image41::iterm::FileCommand<'_>> {
    image41::iterm::classify_file_command(data.strip_prefix(ITERM_OSC_PREFIX)?)
}

fn write_terminal_state_report(
    active: &Screen,
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
) {
    let payload = report::dectsr_payload(active);
    conformance::push_dcs_prefix(pending_output, c1_mode);
    pending_output.extend_from_slice(b"1$s");
    pending_output.extend_from_slice(&payload);
    conformance::push_st(pending_output, c1_mode);
}

fn write_color_table_report(
    dec_color: &DecColorState,
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    space: DecColorSpace,
) {
    let report = report_color_table(dec_color, space);
    conformance::write_dcs(pending_output, c1_mode, format_args!("2$s{report}"));
}

fn assign_dec_color(
    active: &mut Screen,
    stash: &mut Screen,
    palette: &mut ColorPalette,
    base_palette: &ColorPalette,
    dec_color: &mut DecColorState,
    runtime_colors: &RuntimeColorOverrides,
    item: u16,
    fg: u16,
    bg: u16,
) {
    if !assign_color(dec_color, item, fg, bg) || item != TEXT_COLOR_ASSIGNMENT_CLASS {
        return;
    }
    let updated = effective_runtime_palette(base_palette, runtime_colors, dec_color);
    if *palette == updated {
        return;
    }
    *palette = updated;
    apply_palette_to_screens(active, stash, palette, dec_color);
}

fn first_param(params: &Params) -> u16 {
    params
        .iter()
        .next()
        .and_then(|group| group.first().copied())
        .unwrap_or(0)
}

fn first_triplet(params: &Params) -> Option<(u16, u16, u16)> {
    let mut groups = params.iter();
    let item = groups.next().and_then(|group| group.first().copied())?;
    let fg = groups.next().and_then(|group| group.first().copied())?;
    let bg = groups.next().and_then(|group| group.first().copied())?;
    Some((item, fg, bg))
}

#[cfg(test)]
mod tests {
    use config41::default_bg;
    use config41::default_fg;

    use super::*;
    use crate::parser::MainCsiAction;
    use crate::screen::Screen;

    fn screen() -> Screen {
        Screen::new(
            10,
            4,
            100,
            default_fg(),
            default_bg(),
            default_fg(),
            default_bg(),
        )
    }

    #[test]
    fn classify_standard_csi_as_csi_dispatch() {
        let mut parser = vtepp::Parser::new();
        let mut action = parser.parse(b"\x1b[31m").next().expect("parsed action");
        let modes = TerminalModes::new();
        let drcs = crate::drcs::DrcsStore::default();
        let screen = screen();
        let classified = classify_action(
            &screen,
            &modes,
            &drcs,
            &mut Vt52CursorAddr::Idle,
            &mut action,
        );
        assert!(matches!(
            classified,
            TerminalAction::Csi(CsiAction::Parsed(ParsedCsiAction::Main(
                MainCsiAction::SetGraphicsRendition { .. }
            )))
        ));
    }

    #[test]
    fn classify_special_csi_as_special_variant() {
        let mut parser = vtepp::Parser::new();
        let mut action = parser.parse(b"\x1b[1$u").next().expect("parsed action");
        let modes = TerminalModes::new();
        let drcs = crate::drcs::DrcsStore::default();
        let screen = screen();
        let classified = classify_action(
            &screen,
            &modes,
            &drcs,
            &mut Vt52CursorAddr::Idle,
            &mut action,
        );
        assert!(matches!(
            classified,
            TerminalAction::Csi(CsiAction::Special(SpecialCsi::ReportTerminalState))
        ));
    }

    #[test]
    fn classified_clipboard_actions_redact_all_wire_forms() {
        for (command, rest, expected) in [
            (
                "52",
                "c;cHJpdmF0ZQ==",
                "Clipboard { operation: \"write\", payload_bytes: 12 }",
            ),
            (
                "52",
                "private-selector;?",
                "Clipboard { operation: \"read\", payload_bytes: 1 }",
            ),
            (
                "5522",
                "type=write:id=private",
                "KittyClipboard { payload_bytes: 21 }",
            ),
            (
                "5522",
                "type=wdata;secret",
                "KittyClipboard { payload_bytes: 17 }",
            ),
            (
                "5522",
                "type=walias;secret",
                "KittyClipboard { payload_bytes: 18 }",
            ),
            (
                "5522",
                "type=read;secret",
                "KittyClipboard { payload_bytes: 16 }",
            ),
            ("5522", "type=wdata", "KittyClipboard { payload_bytes: 10 }"),
            (
                "1337",
                "Copy=:cHJpdmF0ZQ==",
                "Clipboard { operation: \"write\", payload_bytes: 12 }",
            ),
        ] {
            for prefix in ["", "0", "+", "+00"] {
                let bytes = format!("{prefix}{command};{rest}").into_bytes();
                for terminator in [
                    vtepp::OscTerminator::Bell,
                    vtepp::OscTerminator::Esc,
                    vtepp::OscTerminator::C1,
                ] {
                    let action = classify_osc_action(bytes.clone(), terminator);
                    assert_eq!(format!("{action:?}"), expected);
                }
            }
        }
    }

    #[test]
    fn classify_iterm_osc_as_iterm_graphics() {
        for payload in [
            "File=name=test:aGVsbG8=",
            "MultipartFile=",
            "FilePart=YQ==",
            "FileEnd",
        ] {
            let input = format!("\x1b]1337;{payload}\x07");
            let mut parser = vtepp::Parser::new();
            let mut action = parser
                .parse(input.as_bytes())
                .next()
                .expect("parsed action");
            let modes = TerminalModes::new();
            let drcs = crate::drcs::DrcsStore::default();
            let screen = screen();
            let classified = classify_action(
                &screen,
                &modes,
                &drcs,
                &mut Vt52CursorAddr::Idle,
                &mut action,
            );
            let TerminalAction::Osc(OscAction::ItermGraphics(graphics)) = classified else {
                panic!("unexpected action: {classified:?}");
            };
            assert_eq!(graphics.payload(), payload.as_bytes());
        }
    }

    #[test]
    fn classify_vt52_cursor_bytes_as_vt52_action() {
        let mut state = Vt52CursorAddr::AwaitingRow;
        let modes = TerminalModes::new();
        let drcs = crate::drcs::DrcsStore::default();
        let screen = screen();
        let mut action = Action::PrintAscii(b"!\"rest");
        let classified = classify_action(&screen, &modes, &drcs, &mut state, &mut action);
        match classified {
            TerminalAction::Vt52(Vt52Action::CursorPosition {
                row,
                col,
                trailing_ascii,
                ..
            }) => {
                assert_eq!(row, 1);
                assert_eq!(col, 2);
                assert_eq!(trailing_ascii, b"rest");
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(state, Vt52CursorAddr::Idle);
    }

    #[test]
    fn vt52_cursor_address_routes_trailing_text_to_the_selected_display() {
        use crate::test_support::TestTerm;

        let input = b"\x1b[3;6H\x1b[2$~\x1b[1$}ABC\x1b[?2l\x1bY  X";
        for grapheme_mode in [false, true] {
            for split in [input.len(), input.len() - 1, input.len() - 2] {
                let mut term = TestTerm::new_80x24();
                if grapheme_mode {
                    term.process(b"\x1b[?2027h");
                }
                term.process(&input[..split]);
                term.process(&input[split..]);
                let expected = if grapheme_mode {
                    term.process("\u{0301}".as_bytes());
                    "X\u{0301}"
                } else {
                    "X"
                };
                let status = term.active.status_line.as_ref().unwrap();
                assert_eq!(status.row.cells[0].as_str(), expected);
                assert_eq!(status.row.cells[1].as_str(), "B");
                assert_eq!(term.cursor(), (2, 5));
                assert_eq!(term.cell_char(0, 0), ' ');
            }
        }
    }

    #[test]
    fn vt52_cursor_address_clamps_to_the_destination_row_width() {
        use crate::test_support::TestTerm;

        for grapheme_mode in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[2;1H\x1b#6\x1b[H");
            if grapheme_mode {
                term.process(b"\x1b[?2027h");
            }
            // Address row 2, column 60 with VT52's zero-based, space-offset
            // bytes.
            term.process(b"\x1b[?2l\x1bY![");
            assert_eq!(term.cursor(), (1, 39));
            term.process(b"X");
            assert_eq!(term.cell_char(1, 39), 'X');
            assert_eq!(term.cell_char(2, 0), ' ');
        }
    }

    #[test]
    fn vt52_cursor_address_accepts_del_as_column_96() {
        use crate::test_support::TestTerm;

        let input = b"\x1bY!\x7fX";
        for split in 0..=input.len() {
            let mut term = TestTerm::new(132, 24, 100, 16, 8);
            term.process(b"\x1b[?2l");
            term.process(&input[..split]);
            term.process(&input[split..]);
            assert_eq!(term.cell_char(1, 95), 'X', "split at {split}");
            assert_eq!(term.cursor(), (1, 96), "split at {split}");
        }
    }

    #[test]
    fn vt52_cursor_address_can_be_canceled_before_either_coordinate() {
        use crate::test_support::TestTerm;

        for cancel in [b"\x18".as_slice(), b"\x1a"] {
            for row in [b"".as_slice(), b"!"] {
                let mut term = TestTerm::new_80x24();
                term.process(b"\x1b[3;6H\x1b[?2l");
                let input = [b"\x1bY".as_slice(), row, cancel, b"AB"].concat();
                term.process(&input);
                assert_eq!(term.cursor(), (2, 7));
                assert_eq!(term.cell_char(2, 5), 'A');
                assert_eq!(term.cell_char(2, 6), 'B');
            }
        }
    }

    #[test]
    fn classify_standard_esc_as_parsed_esc_action() {
        let mut parser = vtepp::Parser::new();
        let mut action = parser.parse(b"\x1bc").next().expect("parsed action");
        let modes = TerminalModes::new();
        let drcs = crate::drcs::DrcsStore::default();
        let screen = screen();
        let classified = classify_action(
            &screen,
            &modes,
            &drcs,
            &mut Vt52CursorAddr::Idle,
            &mut action,
        );
        assert!(matches!(
            classified,
            TerminalAction::Esc(EscAction::Parsed(ParsedEscAction::HardReset))
        ));
    }
}
