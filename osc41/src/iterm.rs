use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;

use super::directory;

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

/// Parse OSC 1337 metadata and queries after `1337;`. Image commands are
/// unsupported here.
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
