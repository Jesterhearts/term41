use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use config41::FeaturePermissions;

use super::ParsedOscAction;
use crate::C1Mode;
use crate::conformance;

const MAX_USER_VARS: usize = 256;

pub(super) use osc41::iterm::ItermQuery;

pub(super) fn parse(rest: &[u8]) -> ParsedOscAction<'_> {
    use osc41::iterm::Action;
    if let Some(shape) = rest.strip_prefix(b"CursorShape=") {
        return ParsedOscAction::CursorShape(match shape {
            b"0" => config41::CursorShape::Block,
            b"1" => config41::CursorShape::Beam,
            b"2" => config41::CursorShape::Underline,
            _ => return ParsedOscAction::Unsupported,
        });
    }
    if let Some(fields) = rest.strip_prefix(b"Notification=") {
        return notification(fields).map_or(ParsedOscAction::Unsupported, ParsedOscAction::Notify);
    }
    if let Some(setting) = rest.strip_prefix(b"SetColors=") {
        return color(setting).map_or(ParsedOscAction::Unsupported, ParsedOscAction::ItermColor);
    }
    match osc41::iterm::parse(rest) {
        Action::Unsupported => ParsedOscAction::Unsupported,
        Action::SetMark => ParsedOscAction::SetMark,
        Action::SetDirectory(dir) => ParsedOscAction::SetDirectory(dir),
        Action::SetUserVar { name, value } => ParsedOscAction::SetUserVar { name, value },
        Action::ItermQuery(query) => ParsedOscAction::ItermQuery(query),
    }
}

fn notification(fields: &[u8]) -> Option<String> {
    if fields.len() > 8192 {
        return None;
    }
    let mut parts = [String::new(), String::new(), String::new()];
    for field in std::str::from_utf8(fields).ok()?.split(';') {
        let (key, value) = field.split_once('=')?;
        let index = match key {
            "title" => 0,
            "subtitle" => 1,
            "message" => 2,
            // Attachment paths refer to the local machine.
            _ => continue,
        };
        let data = STANDARD
            .decode(value)
            .or_else(|_| STANDARD_NO_PAD.decode(value))
            .ok()?;
        parts[index] = super::bounded_metadata(
            std::str::from_utf8(&data).ok()?,
            if index == 2 { 512 } else { 128 },
        );
    }
    Some(
        parts
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(": "),
    )
}

// Translate only validated RGB assignments. Never pass arbitrary OSC 1337
// fields to the more expressive OSC 21 parser.
fn color(setting: &[u8]) -> Option<String> {
    const COLORS: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let (key, value) = std::str::from_utf8(setting).ok()?.split_once('=')?;
    let rgb = value
        .strip_prefix("srgb:")
        .or_else(|| value.strip_prefix("rgb:"))
        .unwrap_or(value);
    if !matches!(rgb.len(), 3 | 6) || !rgb.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let target = match key {
        "fg" => "foreground".to_owned(),
        "bg" => "background".to_owned(),
        "curbg" => "cursor".to_owned(),
        "curfg" => "cursor_text".to_owned(),
        "selbg" => "selection_background".to_owned(),
        "selfg" => "selection_foreground".to_owned(),
        _ => {
            let (offset, name) = key.strip_prefix("br_").map_or((0, key), |name| (8, name));
            (offset + COLORS.iter().position(|&s| s == name)?).to_string()
        }
    };
    let hex = if rgb.len() == 3 {
        rgb.chars().flat_map(|c| [c, c]).collect()
    } else {
        rgb.to_owned()
    };
    Some(format!("{target}=#{hex}"))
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
    let packet = b"\x1b]1337;Notification=message=RG9uZQ==;image=L3RtcA==;title=QnVpbGQ=\x07";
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
