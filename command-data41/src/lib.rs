#![forbid(unsafe_code)]

//! Command editor view data, completion data, and replay rules.

pub mod replay_retention;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSelection {
    pub anchor: usize,
    pub head: usize,
}

impl EditorSelection {
    pub fn ordered(self) -> (usize, usize) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLineView {
    pub text: String,
    pub cursor: usize,
    pub cursor_style: CommandEditorCursorStyle,
    pub spans: Vec<HighlightSpan>,
    pub selection: Option<EditorSelection>,
    pub completion: Option<String>,
    pub candidates: Vec<String>,
    pub candidate_index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandEditorCursorStyle {
    Beam,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightKind {
    Plain,
    Command,
    Keyword,
    Builtin,
    String,
    Variable,
    Operator,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub kind: HighlightKind,
}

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

/// Whether command text can be replayed by the command editor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayEligibility {
    Blank,
    SingleLine,
    Multiline,
    UnsupportedControl,
}

/// Tabs require the same replay support as newlines. Other control characters
/// cannot be replayed, even if the text consists entirely of whitespace.
pub fn replay_eligibility(command: &str) -> ReplayEligibility {
    let mut single_line = true;
    let mut has_text = false;
    for ch in command.chars() {
        match ch {
            '\n' | '\t' => single_line = false,
            ch if ch.is_control() => return ReplayEligibility::UnsupportedControl,
            _ => has_text = has_text || !ch.is_whitespace(),
        }
    }
    match (has_text, single_line) {
        (false, _) => ReplayEligibility::Blank,
        (true, true) => ReplayEligibility::SingleLine,
        (true, false) => ReplayEligibility::Multiline,
    }
}

#[test]
fn replay_eligibility_distinguishes_blank_text_from_unsupported_controls() {
    use ReplayEligibility::*;

    for (text, eligibility) in [
        (" \t\n\u{00a0}", Blank),
        ("écho 世界", SingleLine),
        ("echo\tone", Multiline),
        ("echo\none", Multiline),
        ("echo\n\x1b", UnsupportedControl),
        ("\r", UnsupportedControl),
        ("\u{009b}", UnsupportedControl),
    ] {
        assert_eq!(replay_eligibility(text), eligibility, "text: {text:?}");
    }
}
