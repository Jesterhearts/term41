use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use config41::FeaturePermissions;

use super::ParsedOscAction;
use super::directory::{
    self,
};
use crate::C1Mode;
use crate::conformance;

const MAX_USER_VARS: usize = 256;
const MAX_USER_VAR_NAME_BYTES: usize = 256;
const MAX_USER_VAR_VALUE_BYTES: usize = 4096;
const MAX_USER_VAR_BASE64_BYTES: usize = MAX_USER_VAR_VALUE_BYTES.div_ceil(3) * 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ItermQuery {
    ReportCellSize,
    ReportCapabilities,
}

pub(super) fn parse(rest: &[u8]) -> ParsedOscAction<'_> {
    if rest == b"ReportCellSize" {
        return ParsedOscAction::ItermQuery(ItermQuery::ReportCellSize);
    }
    if rest == b"Capabilities" {
        return ParsedOscAction::ItermQuery(ItermQuery::ReportCapabilities);
    }
    if let Some(path) = rest.strip_prefix(b"CurrentDir=") {
        return directory::parse_absolute_or_file(path)
            .map_or(ParsedOscAction::Unsupported, ParsedOscAction::SetDirectory);
    }
    if let Some(assignment) = rest.strip_prefix(b"SetUserVar=") {
        return parse_user_var(assignment).unwrap_or(ParsedOscAction::Unsupported);
    }
    ParsedOscAction::Unsupported
}

fn parse_user_var(assignment: &[u8]) -> Option<ParsedOscAction<'_>> {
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
    Some(ParsedOscAction::SetUserVar { name, value })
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
