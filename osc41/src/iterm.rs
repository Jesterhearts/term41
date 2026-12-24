use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;

use super::color::parse_scaled_hex_component;
use super::directory;

#[derive(Debug, PartialEq, Eq)]
pub enum Command<'a> {
    Metadata(Action<'a>),
    CursorShape(CursorShape),
    Notification(Notification),
    SetColor(ColorTarget, [u8; 3]),
    /// Encoded clipboard data. The caller checks permissions before decoding.
    Copy(&'a [u8]),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Beam,
    Underline,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub subtitle: String,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ColorTarget {
    Foreground,
    Background,
    CursorBackground,
    CursorForeground,
    SelectionBackground,
    SelectionForeground,
    Indexed(u8),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action<'a> {
    Unsupported,
    SetMark,
    SetDirectory(directory::DirectoryAction),
    SetUserVar {
        name: &'a str,
        value: Option<String>,
    },
    ItermQuery(ItermQuery),
}
const MAX_USER_VAR_NAME_BYTES: usize = 256;
const MAX_USER_VAR_VALUE_BYTES: usize = 4096;
const MAX_USER_VAR_BASE64_BYTES: usize = MAX_USER_VAR_VALUE_BYTES.div_ceil(3) * 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItermQuery {
    ReportCellSize,
    ReportCapabilities,
}

/// Parse non-image OSC 1337 commands after `1337;`.
pub fn parse_command(rest: &[u8]) -> Command<'_> {
    const UNSUPPORTED: Command<'static> = Command::Metadata(Action::Unsupported);
    if let Some(shape) = rest.strip_prefix(b"CursorShape=") {
        return Command::CursorShape(match shape {
            b"0" => CursorShape::Block,
            b"1" => CursorShape::Beam,
            b"2" => CursorShape::Underline,
            _ => return UNSUPPORTED,
        });
    }
    if let Some(fields) = rest.strip_prefix(b"Notification=") {
        return parse_notification(fields).map_or(UNSUPPORTED, Command::Notification);
    }
    if let Some(setting) = rest.strip_prefix(b"SetColors=") {
        return match parse_color(setting) {
            Some((target, rgb)) => Command::SetColor(target, rgb),
            None => UNSUPPORTED,
        };
    }
    if let Some(data) = copy_payload(rest) {
        return Command::Copy(data);
    }
    Command::Metadata(parse(rest))
}

pub(super) fn copy_payload(rest: &[u8]) -> Option<&[u8]> {
    rest.strip_prefix(b"Copy=:").filter(|data| !data.is_empty())
}

/// Parse OSC 1337 directory, mark, user variable and query commands.
/// Use [`parse_command`] for all non-image commands.
pub fn parse(rest: &[u8]) -> Action<'_> {
    if rest == b"SetMark" {
        return Action::SetMark;
    }
    if rest == b"ReportCellSize" {
        return Action::ItermQuery(ItermQuery::ReportCellSize);
    }
    if rest == b"Capabilities" {
        return Action::ItermQuery(ItermQuery::ReportCapabilities);
    }
    if let Some(path) = rest.strip_prefix(b"CurrentDir=") {
        return directory::parse_absolute_or_file(path)
            .map_or(Action::Unsupported, Action::SetDirectory);
    }
    if let Some(assignment) = rest.strip_prefix(b"SetUserVar=") {
        return parse_user_var(assignment).unwrap_or(Action::Unsupported);
    }
    Action::Unsupported
}

fn parse_notification(fields: &[u8]) -> Option<Notification> {
    if fields.len() > 8192 {
        return None;
    }
    let mut notification = Notification::default();
    for field in std::str::from_utf8(fields).ok()?.split(';') {
        let (key, value) = field.split_once('=')?;
        let (part, limit) = match key {
            "title" => (&mut notification.title, 128),
            "subtitle" => (&mut notification.subtitle, 128),
            "message" => (&mut notification.message, 512),
            // Ignore attachments, whose paths refer to the local machine.
            _ => continue,
        };
        let data = STANDARD
            .decode(value)
            .or_else(|_| STANDARD_NO_PAD.decode(value))
            .ok()?;
        let mut text = String::from_utf8(data).ok()?;
        text.truncate(text.floor_char_boundary(limit.min(text.len())));
        *part = text;
    }
    Some(notification)
}

fn parse_color(setting: &[u8]) -> Option<(ColorTarget, [u8; 3])> {
    const COLORS: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let (key, value) = std::str::from_utf8(setting).ok()?.split_once('=')?;
    let rgb = value
        .strip_prefix("srgb:")
        .or_else(|| value.strip_prefix("rgb:"))
        .unwrap_or(value);
    if !matches!(rgb.len(), 3 | 6) || !rgb.is_ascii() {
        return None;
    }
    let width = rgb.len() / 3;
    let color = [
        parse_scaled_hex_component(&rgb[..width])?,
        parse_scaled_hex_component(&rgb[width..2 * width])?,
        parse_scaled_hex_component(&rgb[2 * width..])?,
    ];
    let target = match key {
        "fg" => ColorTarget::Foreground,
        "bg" => ColorTarget::Background,
        "curbg" => ColorTarget::CursorBackground,
        "curfg" => ColorTarget::CursorForeground,
        "selbg" => ColorTarget::SelectionBackground,
        "selfg" => ColorTarget::SelectionForeground,
        _ => {
            let (offset, name) = key.strip_prefix("br_").map_or((0, key), |name| (8, name));
            ColorTarget::Indexed(offset + COLORS.iter().position(|&s| s == name)? as u8)
        }
    };
    Some((target, color))
}

fn parse_user_var(assignment: &[u8]) -> Option<Action<'_>> {
    if assignment.len() > MAX_USER_VAR_NAME_BYTES + 1 + MAX_USER_VAR_BASE64_BYTES {
        return None;
    }
    let (name, encoded) = match super::split_key_value(assignment) {
        Some((name, encoded)) => (name, Some(encoded)),
        None => (assignment, None),
    };
    if name.is_empty() || name.len() > MAX_USER_VAR_NAME_BYTES {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?;
    // iTerm2 reserves dots for qualified variable names.
    if name.contains('.') || !name.chars().all(super::is_metadata_character) {
        return None;
    }

    let value = match encoded {
        Some(encoded) => Some(decode_user_var(encoded)?),
        None => None,
    };
    Some(Action::SetUserVar { name, value })
}

fn decode_user_var(encoded: &[u8]) -> Option<String> {
    if encoded.len() > MAX_USER_VAR_BASE64_BYTES {
        return None;
    }
    let engine = if encoded.ends_with(b"=") {
        &STANDARD
    } else {
        &STANDARD_NO_PAD
    };
    let decoded = engine.decode(encoded).ok()?;
    if decoded.len() > MAX_USER_VAR_VALUE_BYTES {
        return None;
    }
    String::from_utf8(decoded).ok()
}
