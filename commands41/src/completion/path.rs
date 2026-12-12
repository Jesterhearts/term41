use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use super::CompletionDirection;
use crate::CommandEditor;
use crate::EditorSettings;
use crate::PathCompletionSyntax;
use crate::shell_words::current_completion_word;
use crate::shell_words::is_command_completion_word;
use crate::shell_words::is_path_separator;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCompletionRequest {
    buffer: String,
    cursor: usize,
    current_dir: PathBuf,
    word: String,
    directory: PathBuf,
    entry_prefix: String,
    typed_entry_prefix: String,
    completed_prefix: String,
    quote: Option<char>,
    escape_character: char,
    syntax: PathCompletionSyntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCompletionResult {
    request: PathCompletionRequest,
    candidates: Option<Vec<PathCompletionCandidate>>,
}

impl PathCompletionRequest {
    /// Resolve a completion off the input thread with bounded work and results.
    pub fn scan(self) -> PathCompletionResult {
        self.scan_with_deadline(None)
    }

    pub fn scan_until(
        self,
        deadline: Instant,
    ) -> PathCompletionResult {
        self.scan_with_deadline(Some(deadline))
    }

    fn scan_with_deadline(
        self,
        deadline: Option<Instant>,
    ) -> PathCompletionResult {
        const MAX_DIRECTORY_ENTRIES: usize = 100_000;
        const MAX_PATH_CANDIDATES: usize = 256;
        let candidates =
            path_completion_candidates(&self, MAX_DIRECTORY_ENTRIES, MAX_PATH_CANDIDATES, deadline);
        PathCompletionResult {
            request: self,
            candidates,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn unavailable(self) -> PathCompletionResult {
        PathCompletionResult {
            request: self,
            candidates: None,
        }
    }
}

impl PathCompletionResult {
    /// Whether the scan succeeded but found no candidates.
    pub fn is_empty(&self) -> bool {
        self.candidates.as_ref().is_some_and(Vec::is_empty)
    }

    /// A failed directory scan may succeed if retried.
    pub fn scan_failed(&self) -> bool {
        self.candidates.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathCompletionCandidate {
    pub(crate) completed_word: String,
    pub(crate) is_dir: bool,
}

impl Ord for PathCompletionCandidate {
    fn cmp(
        &self,
        other: &Self,
    ) -> Ordering {
        other
            .is_dir
            .cmp(&self.is_dir)
            .then_with(|| self.completed_word.cmp(&other.completed_word))
    }
}

impl PartialOrd for PathCompletionCandidate {
    fn partial_cmp(
        &self,
        other: &Self,
    ) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
struct PathCompletionWord {
    start: usize,
    raw: String,
    decoded: String,
    raw_dir_end: usize,
    quote: Option<char>,
    escape_character: char,
    syntax: PathCompletionSyntax,
}

#[derive(Debug, Clone)]
pub(crate) struct PathCompletionCycle {
    pub(crate) base: String,
    pub(crate) cursor: usize,
    request: PathCompletionRequest,
    explicit: bool,
    pub(crate) candidates: Vec<PathCompletionCandidate>,
    pub(crate) index: usize,
}

impl PathCompletionCycle {
    pub(super) fn is_explicit(&self) -> bool {
        self.explicit
    }

    pub(super) fn matches_request(
        &self,
        editor: &CommandEditor,
        settings: &EditorSettings,
    ) -> bool {
        editor.path_completion_request(settings).as_ref() == Some(&self.request)
    }

    pub(super) fn is_displayed_offer_current(
        &self,
        editor: &CommandEditor,
        settings: &EditorSettings,
    ) -> bool {
        self.matches_request(editor, settings)
            && match &settings.path_completion {
                crate::PathCompletionSource::Inline => true,
                crate::PathCompletionSource::Background(result) => {
                    result.as_ref().is_some_and(|result| {
                        result.request == self.request
                            && result.candidates.as_ref() == Some(&self.candidates)
                    })
                }
            }
    }

    pub(super) fn current_suffix(&self) -> Option<&str> {
        let candidate = self.candidates.get(self.index)?;
        Some(&candidate.completed_word[self.request.word.len()..])
    }

    pub(super) fn advance(&mut self) -> bool {
        self.step(CompletionDirection::Next)
    }

    pub(super) fn step(
        &mut self,
        direction: CompletionDirection,
    ) -> bool {
        if self.candidates.len() <= 1 {
            return false;
        }
        let len = self.candidates.len();
        self.index = match direction {
            CompletionDirection::Next => (self.index + 1) % len,
            CompletionDirection::Previous => (self.index + len - 1) % len,
        };
        true
    }
}

pub(super) fn background_path_completion_pending(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> bool {
    let crate::PathCompletionSource::Background(result) = &settings.path_completion else {
        return false;
    };
    editor
        .path_completion_request(settings)
        .is_some_and(|request| {
            result
                .as_ref()
                .is_none_or(|result| result.request != request)
        })
}

pub(super) fn path_completion_offer(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> Option<PathCompletionCycle> {
    let request = editor.path_completion_request(settings)?;
    let candidates = match &settings.path_completion {
        crate::PathCompletionSource::Inline => {
            path_completion_candidates(&request, usize::MAX, usize::MAX, None)?
        }
        crate::PathCompletionSource::Background(result) => {
            let result = result.as_ref().filter(|result| result.request == request)?;
            result.candidates.clone()?
        }
    };
    if candidates.is_empty() {
        return None;
    }
    Some(PathCompletionCycle {
        base: editor.buffer.clone(),
        cursor: editor.cursor,
        explicit: request.quote.is_some() || is_explicit_path(&request.word),
        request,
        candidates,
        index: 0,
    })
}

pub(crate) fn editor_path_completion_request(
    buffer: &str,
    cursor: usize,
    settings: &EditorSettings,
) -> Option<PathCompletionRequest> {
    let current_dir = settings.current_dir.as_deref()?;
    let word = current_path_completion_word(buffer, cursor, settings)?;
    if word.decoded.is_empty()
        || !path_completion_allowed(
            buffer,
            word.start,
            &word.decoded,
            word.quote,
            word.escape_character,
            word.syntax,
        )
    {
        return None;
    }

    path_completion_request(
        buffer,
        cursor,
        current_dir,
        settings.home_dir.as_deref(),
        &word,
    )
}

fn current_path_completion_word(
    buffer: &str,
    cursor: usize,
    settings: &EditorSettings,
) -> Option<PathCompletionWord> {
    let escape_character = settings.escape_character;
    let syntax = settings.path_completion_syntax;
    let (start, raw) = current_completion_word(buffer, cursor, escape_character)?;
    if let Some(quote) = raw.chars().next().filter(|ch| *ch == '\'' || *ch == '"') {
        let quote_len = quote.len_utf8();
        let inner = &raw[quote_len..];
        let escape = (quote == '"').then_some(escape_character);
        if has_unescaped_char(inner, escape, |ch| ch == quote) {
            return None;
        }
        let (decoded, raw_dir_end) = decode_path_spelling(inner, escape, Some(quote), syntax)?;
        return Some(PathCompletionWord {
            start: start + quote_len,
            raw: inner.to_owned(),
            decoded,
            raw_dir_end,
            quote: Some(quote),
            escape_character,
            syntax,
        });
    }

    let escape = (syntax == PathCompletionSyntax::ShellEscapes).then_some(escape_character);
    if has_unescaped_char(raw, escape, |ch| matches!(ch, '\'' | '"')) {
        return None;
    }
    let (decoded, raw_dir_end) = decode_path_spelling(raw, escape, None, syntax)?;
    Some(PathCompletionWord {
        start,
        raw: raw.to_owned(),
        decoded,
        raw_dir_end,
        quote: None,
        escape_character,
        syntax,
    })
}

fn has_unescaped_char(
    text: &str,
    escape: Option<char>,
    mut matches: impl FnMut(char) -> bool,
) -> bool {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if Some(ch) == escape {
            chars.next();
        } else if matches(ch) {
            return true;
        }
    }
    false
}

fn decode_path_spelling(
    raw: &str,
    escape: Option<char>,
    quote: Option<char>,
    syntax: PathCompletionSyntax,
) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut raw_dir_end = 0;
    let mut chars = raw.char_indices().peekable();
    while let Some((mut offset, mut ch)) = chars.next() {
        if Some(ch) == escape {
            let &(_, next) = chars.peek()?;
            let escapes_next = match (syntax, quote, ch) {
                (PathCompletionSyntax::Nushell, Some('"'), _) => matches!(next, '\\' | '"'),
                (_, Some('"'), '\\') => {
                    next == '\n' || double_quoted_path_char_needs_escape(next, ch)
                }
                _ => true,
            };
            if escapes_next {
                (offset, ch) = chars.next()?;
                if ch == '\n' {
                    continue;
                }
            }
        }
        if is_path_separator(ch) {
            raw_dir_end = offset + ch.len_utf8();
        }
        out.push(ch);
    }
    Some((out, raw_dir_end))
}

pub(super) fn accept_path_cycle(editor: &mut CommandEditor) -> bool {
    let Some(cycle) = editor.path_cycle.take() else {
        return false;
    };
    editor.completion_selection = None;
    if cycle.cursor != editor.cursor || cycle.base != editor.buffer {
        return false;
    }
    let Some(suffix) = cycle.current_suffix() else {
        return false;
    };
    super::insert_completion_suffix(editor, suffix);
    true
}

fn path_completion_allowed(
    buffer: &str,
    word_start: usize,
    word: &str,
    quote: Option<char>,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> bool {
    quote.is_some()
        || is_explicit_path(word)
        || !is_command_completion_word(buffer, word_start, escape_character, syntax)
}

fn is_explicit_path(word: &str) -> bool {
    word.contains(is_path_separator)
        || word.starts_with('.')
        || word.starts_with('~')
        || word.starts_with(std::path::MAIN_SEPARATOR)
}

fn path_completion_request(
    buffer: &str,
    cursor: usize,
    current_dir: &Path,
    home: Option<&Path>,
    word: &PathCompletionWord,
) -> Option<PathCompletionRequest> {
    if path_has_active_glob(word) {
        return None;
    }
    let (decoded_dir, entry_prefix) = split_path_completion_word(&word.decoded);
    let raw_dir = &word.raw[..word.raw_dir_end];
    let expand_tilde = word.quote.is_none()
        && raw_dir
            .strip_prefix('~')
            .is_some_and(|rest| rest.starts_with(is_path_separator));
    let directory = path_completion_directory(current_dir, decoded_dir, expand_tilde, home)?;
    let typed_entry_prefix = word.raw[raw_dir.len()..].to_owned();
    if word.quote.is_none() && raw_dir.is_empty() && typed_entry_prefix.starts_with('#') {
        return None;
    }
    Some(PathCompletionRequest {
        buffer: buffer.to_owned(),
        cursor,
        current_dir: current_dir.to_owned(),
        word: word.raw.clone(),
        directory,
        entry_prefix: entry_prefix.to_owned(),
        typed_entry_prefix,
        completed_prefix: raw_dir.to_owned(),
        quote: word.quote,
        escape_character: word.escape_character,
        syntax: word.syntax,
    })
}

fn is_glob_char(ch: char) -> bool {
    matches!(ch, '*' | '?' | '[' | ']')
}

fn path_has_active_glob(word: &PathCompletionWord) -> bool {
    if word.escape_character == '`' {
        return word.decoded.contains(is_glob_char);
    }
    if word.quote.is_some() {
        return false;
    }
    let escape =
        (word.syntax == PathCompletionSyntax::ShellEscapes).then_some(word.escape_character);
    has_unescaped_char(&word.raw, escape, is_glob_char)
}

fn split_path_completion_word(word: &str) -> (&str, &str) {
    word.rfind(is_path_separator)
        .map(|idx| {
            let end = idx + word[idx..].chars().next().map_or(0, char::len_utf8);
            (&word[..end], &word[end..])
        })
        .unwrap_or(("", word))
}

fn path_completion_directory(
    current_dir: &Path,
    typed_dir: &str,
    expand_tilde: bool,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if typed_dir.is_empty() {
        return Some(current_dir.to_owned());
    }
    #[cfg(windows)]
    let normalized_dir = typed_dir.replace('\\', "/");
    #[cfg(windows)]
    let typed_dir = normalized_dir.as_str();
    if expand_tilde && let Some(rest) = typed_dir.strip_prefix("~/") {
        return home.map(|home| home.join(rest.trim_start_matches('/')));
    }
    let typed_path = Path::new(typed_dir);
    if typed_path.is_absolute() {
        Some(typed_path.to_owned())
    } else {
        Some(current_dir.join(typed_path))
    }
}

fn path_completion_candidates(
    request: &PathCompletionRequest,
    max_entries: usize,
    max_candidates: usize,
    deadline: Option<Instant>,
) -> Option<Vec<PathCompletionCandidate>> {
    let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    if expired() {
        return None;
    }
    let mut entries = fs::read_dir(&request.directory).ok()?.take(max_entries);
    let mut candidates = BinaryHeap::new();
    loop {
        if expired() {
            return None;
        }
        let Some(entry) = entries.next() else { break };
        let entry = entry.ok()?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(&request.entry_prefix) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if expired() {
            return None;
        }
        let is_dir = file_type.is_dir() || (file_type.is_symlink() && entry.path().is_dir());
        let suffix = if is_dir { format!("{name}/") } else { name };
        let Some(remainder) = suffix.strip_prefix(&request.entry_prefix) else {
            continue;
        };
        let Some(encoded) = encode_path_completion_text(remainder, request) else {
            continue;
        };
        let completed_word = format!(
            "{}{}{encoded}",
            request.completed_prefix, request.typed_entry_prefix
        );
        if completed_word == request.word || !completed_word.starts_with(&request.word) {
            continue;
        }
        let candidate = PathCompletionCandidate {
            completed_word,
            is_dir,
        };
        if candidates.len() < max_candidates {
            candidates.push(candidate);
        } else if let Some(mut last) = candidates.peek_mut()
            && candidate < *last
        {
            *last = candidate;
        }
    }
    (!expired()).then(|| candidates.into_sorted_vec())
}

fn encode_path_completion_text(
    text: &str,
    request: &PathCompletionRequest,
) -> Option<String> {
    let escape_character = request.escape_character;
    if request.syntax == PathCompletionSyntax::Nushell {
        return encode_nushell_path(text, request.quote);
    }
    // PowerShell cmdlets can expand wildcard arguments even when quoted.
    // A path-only completion cannot choose the cmdlet's -LiteralPath parameter.
    if escape_character == '`' && text.contains(is_glob_char) {
        return None;
    }
    Some(match request.quote {
        Some('"') => escape_double_quoted_path_text(text, escape_character),
        Some('\'') if escape_character == '`' => super::escape_powershell_single_quoted(text),
        Some('\'') => text.replace('\'', "'\\''"),
        None if escape_character == '\\' => {
            let mut output = String::new();
            for ch in text.chars() {
                if ch == '\n' {
                    output.push_str("'\n'");
                } else {
                    if unquoted_path_char_needs_escape(ch, escape_character) {
                        output.push(escape_character);
                    }
                    output.push(ch);
                }
            }
            output
        }
        None => escape_unquoted_path_text(text, escape_character),
        Some(_) => text.to_owned(),
    })
}

fn encode_nushell_path(
    text: &str,
    quote: Option<char>,
) -> Option<String> {
    match quote {
        Some('"') => Some(text.replace('\\', "\\\\").replace('"', "\\\"")),
        Some('\'') => (!text.contains('\'')).then(|| text.to_owned()),
        // Inline completion can append to a quoted word, but cannot add
        // the opening quote needed to make a bare wildcard literal.
        _ => (!text.contains(|ch| unquoted_path_char_needs_escape(ch, '\\')))
            .then(|| text.to_owned()),
    }
}

fn escape_unquoted_path_text(
    text: &str,
    escape_character: char,
) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if unquoted_path_char_needs_escape(ch, escape_character) {
            out.push(escape_character);
        }
        out.push(ch);
    }
    out
}

fn unquoted_path_char_needs_escape(
    ch: char,
    escape_character: char,
) -> bool {
    ch.is_whitespace()
        || ch == escape_character
        || (ch == ',' && escape_character == '`')
        || (escape_character == '`'
            && (crate::shell_words::powershell_single_quote(ch)
                || matches!(ch, '\u{201c}'..='\u{201f}')))
        || is_glob_char(ch)
        || matches!(
            ch,
            '\'' | '"'
                | '$'
                | '`'
                | '!'
                | '&'
                | ';'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '#'
        )
}

fn escape_double_quoted_path_text(
    text: &str,
    escape_character: char,
) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch == '!' && escape_character == '\\' {
            // Bash keeps the backslash in "\!". Quote the character separately.
            out.push_str("\"'!'\"");
            continue;
        }
        if double_quoted_path_char_needs_escape(ch, escape_character) {
            out.push(escape_character);
        }
        out.push(ch);
    }
    out
}

fn double_quoted_path_char_needs_escape(
    ch: char,
    escape_character: char,
) -> bool {
    ch == '"'
        || ch == '$'
        || ch == escape_character
        || (escape_character == '`' && matches!(ch, '\u{201c}'..='\u{201f}'))
        || (escape_character == '\\' && ch == '`')
}
