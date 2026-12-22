use std::collections::HashMap;

use config41::FeaturePermissions;

use super::ParsedOscAction;
use crate::C1Mode;
use crate::conformance;

const MAX_USER_VARS: usize = 256;

pub(super) use osc41::iterm::ItermQuery;

pub(super) fn parse(rest: &[u8]) -> ParsedOscAction<'_> {
    use osc41::iterm::Action;
    match osc41::iterm::parse(rest) {
        Action::Unsupported => ParsedOscAction::Unsupported,
        Action::SetMark => ParsedOscAction::SetMark,
        Action::SetDirectory(dir) => ParsedOscAction::SetDirectory(dir),
        Action::SetUserVar { name, value } => ParsedOscAction::SetUserVar { name, value },
        Action::ItermQuery(query) => ParsedOscAction::ItermQuery(query),
    }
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
