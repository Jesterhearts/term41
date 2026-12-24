use std::collections::HashMap;

use clip41::ClipboardKind;
use config41::ClipboardPermissions;
use config41::FeaturePermissions;
use osc41::iterm::Action;
use osc41::iterm::ColorTarget;
use osc41::iterm::Command;
use osc41::iterm::CursorShape;
use osc41::iterm::Notification;
use palette::Srgb;

use super::ParsedOscAction;
use super::clipboard;
use super::kitty_color::Assignment;
use super::kitty_color::Target;
use crate::C1Mode;
use crate::conformance;

const MAX_USER_VARS: usize = 256;

pub(super) use osc41::iterm::ItermQuery;

pub(super) fn prepare<'a>(
    command: Command<'a>,
    clipboard_permissions: &ClipboardPermissions,
) -> ParsedOscAction<'a> {
    match command {
        Command::Metadata(action) => match action {
            Action::Unsupported => ParsedOscAction::Unsupported,
            Action::SetMark => ParsedOscAction::SetMark,
            Action::SetDirectory(dir) => ParsedOscAction::SetDirectory(dir),
            Action::SetUserVar { name, value } => ParsedOscAction::SetUserVar { name, value },
            Action::ItermQuery(query) => ParsedOscAction::ItermQuery(query),
        },
        Command::CursorShape(shape) => ParsedOscAction::CursorShape(match shape {
            CursorShape::Block => config41::CursorShape::Block,
            CursorShape::Beam => config41::CursorShape::Beam,
            CursorShape::Underline => config41::CursorShape::Underline,
        }),
        Command::Notification(notification) => {
            ParsedOscAction::Notify(notification_text(notification))
        }
        Command::SetColor(target, rgb) => {
            ParsedOscAction::ItermColor(color_assignment(target, rgb))
        }
        Command::Copy(data) => {
            clipboard::parse_write(data, vec![ClipboardKind::Clipboard], clipboard_permissions)
                .map_or(ParsedOscAction::Unsupported, ParsedOscAction::Clipboard)
        }
    }
}

fn notification_text(notification: Notification) -> String {
    [
        notification.title,
        notification.subtitle,
        notification.message,
    ]
    .iter()
    .map(|part| crate::single_line_display_text(part, None))
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(": ")
}

fn color_assignment(
    target: ColorTarget,
    [red, green, blue]: [u8; 3],
) -> Assignment {
    let target = match target {
        ColorTarget::Foreground => Target::Foreground,
        ColorTarget::Background => Target::Background,
        ColorTarget::CursorBackground => Target::Cursor,
        ColorTarget::CursorForeground => Target::CursorText,
        ColorTarget::SelectionBackground => Target::SelectionBg,
        ColorTarget::SelectionForeground => Target::SelectionFg,
        ColorTarget::Indexed(index) => Target::Indexed(index),
    };
    Assignment::opaque(target, Srgb::new(red, green, blue))
}

#[test]
fn set_colors_updates_the_same_targets_as_kitty_color() {
    use crate::test_support::TestTerm;
    let mut term = TestTerm::new_80x24();
    term.process(
        b"\x1b]1337;SetColors=fg=rgb:abc\x07\x1b]1337;SetColors=bg=123456\x07\
          \x1b]1337;SetColors=curfg=123\x07\x1b]1337;SetColors=curbg=456\x07\
          \x1b]1337;SetColors=selfg=789\x07\x1b]1337;SetColors=selbg=def\x07\
          \x1b]1337;SetColors=red=abc\x07\x1b]1337;SetColors=br_red=def\x07\
          \x1b]1337;SetColors=fg=fff@0\x07\x1b]1337;SetColors=fg=?\x07",
    );
    assert!(term.take_pending_output().is_empty());
    term.process(
        b"\x1b]21;foreground=?;background=?;cursor_text=?;cursor=?;selection_foreground=?;\
          selection_background=?;1=?;9=?\x07",
    );
    assert_eq!(
        term.take_pending_output(),
        b"\x1b]21;foreground=rgb:aa/bb/cc;background=rgb:12/34/56;\
          cursor_text=rgb:11/22/33;cursor=rgb:44/55/66;selection_foreground=rgb:77/88/99;\
          selection_background=rgb:dd/ee/ff;1=rgb:aa/bb/cc;9=rgb:dd/ee/ff\x07"
    );
}

#[test]
fn iterm_commands_reuse_runtime_colors_and_notification_policy() {
    use crate::test_support::TestTerm;
    let mut t = TestTerm::new_80x24();
    let blink = t.cursor_style.blink;
    t.process(b"\x1b]1337;CursorShape=1\x07\x1b]1337;CursorShape=3\x07");
    assert_eq!(t.cursor_style.shape, config41::CursorShape::Beam);
    assert_eq!(t.cursor_style.blink, blink);
    t.process(b"\x1b]1337;SetColors=br_red=srgb:abc\x07\x1b]1337;SetColors=fg=111;9=000\x07\x1b]21;9=?\x07");
    assert_eq!(t.take_pending_output(), b"\x1b]21;9=rgb:aa/bb/cc\x07");
    let packet = b"\x1b]1337;Notification=message=RG9uZQo=;image=L3RtcA==;title=QnVpbGQ=\x07";
    t.process(packet);
    assert!(t.effects.notification.is_none());
    t.protocol.feature_permissions.notifications = true;
    t.process(packet);
    assert_eq!(t.effects.notification.as_deref(), Some("Build: Done"));
}

pub(super) fn apply_user_var(
    user_vars: &mut HashMap<String, String>,
    name: &str,
    value: Option<String>,
) {
    match value {
        Some(value) if user_vars.len() < MAX_USER_VARS || user_vars.contains_key(name) => {
            user_vars.insert(name.to_owned(), value);
        }
        None => {
            user_vars.remove(name);
        }
        Some(_) => {}
    }
}

pub(super) fn reply(
    query: ItermQuery,
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    feature_permissions: &FeaturePermissions,
    cell_width: u32,
    cell_height: u32,
) {
    match query {
        ItermQuery::ReportCellSize => {
            conformance::write_osc(
                pending_output,
                c1_mode,
                format_args!("1337;ReportCellSize={cell_height};{cell_width}"),
            );
        }
        ItermQuery::ReportCapabilities => {
            let features = crate::iterm_features::term_features(feature_permissions);
            conformance::write_osc(
                pending_output,
                c1_mode,
                format_args!("1337;Capabilities={features}"),
            );
        }
    }
}
