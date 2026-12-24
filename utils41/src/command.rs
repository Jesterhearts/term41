//! Command completion data and shell text checks shared by configuration and
//! editors.

use crate::ReplayEligibility;
use crate::replay_eligibility;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCompletion {
    pub command: String,
    pub subcommands: Vec<SubcommandCompletion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubcommandCompletion {
    pub name: String,
    pub arguments: Vec<String>,
}

/// Check whether text contains controls other than literal newlines or tabs.
pub fn has_unsupported_shell_controls(text: &str) -> bool {
    replay_eligibility(text) == ReplayEligibility::UnsupportedControl
}
