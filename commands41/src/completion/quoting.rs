use crate::EditorSettings;
use crate::ShellSyntax;
use crate::shell_words::CompletionWord;
use crate::shell_words::current_completion_word;
use crate::shell_words::first_shell_word;

pub(super) fn word_completion_quote_edit(
    text: &str,
    word: &CompletionWord<'_>,
    settings: &EditorSettings,
) -> Option<ClosingQuoteEdit> {
    let Some(quote) = word.closing_quote else {
        return Some(ClosingQuoteEdit::Keep);
    };
    let edit = closing_quote_edit(text, quote, settings)?;
    (edit.insertion_text(text) != word.prefix).then_some(edit)
}

fn closing_quote_edit(
    text: &str,
    quote: char,
    settings: &EditorSettings,
) -> Option<ClosingQuoteEdit> {
    let syntax = settings.syntax;
    if let Some(before_quote) = text.strip_suffix(quote)
        && current_completion_word(text, before_quote.len(), syntax)
            .is_some_and(|word| word.closing_quote == Some(quote))
    {
        return Some(ClosingQuoteEdit::Reuse(quote.len_utf8()));
    }
    if first_shell_word(text, syntax) == Some(text) {
        // A complete word can have its closing quote before an unquoted tail.
        return Some(ClosingQuoteEdit::Replace(quote.len_utf8()));
    }
    let with_quote = format!("{text}{quote}");
    (first_shell_word(&with_quote, syntax) == Some(with_quote.as_str()))
        .then_some(ClosingQuoteEdit::Keep)
}

pub(super) fn encode_executable_path(
    path: &str,
    settings: &EditorSettings,
    explicit_call: bool,
) -> String {
    if settings.syntax == ShellSyntax::PowerShell {
        let operator = if explicit_call { "" } else { "& " };
        return format!("{operator}'{}'", escape_powershell_single_quoted(path));
    }
    encode_executable_name(path, settings)
}

pub(super) fn escape_powershell_single_quoted(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        escaped.push(ch);
        if crate::shell_lexer::powershell_single_quote(ch) {
            escaped.push(ch);
        }
    }
    escaped
}

pub(super) fn encode_executable_name(
    name: &str,
    settings: &EditorSettings,
) -> String {
    let plain = |ch: char| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+');
    if settings.syntax == crate::ShellSyntax::Nushell && !name.chars().all(plain) {
        return format!("^\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    }
    let mut word = String::new();
    for ch in name.chars() {
        if !plain(ch) {
            word.push(settings.syntax.escape_character());
        }
        word.push(ch);
    }
    word
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClosingQuoteEdit {
    Keep,
    Reuse(usize),
    Replace(usize),
}

impl ClosingQuoteEdit {
    pub(super) fn insertion_text(
        self,
        text: &str,
    ) -> &str {
        match self {
            Self::Reuse(bytes) => &text[..text.len() - bytes],
            _ => text,
        }
    }
}
