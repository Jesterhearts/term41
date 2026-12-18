use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;
use std::time::SystemTime;

use super::CompletionDirection;
use crate::CommandEditor;
use crate::EditorSettings;
use crate::PathCompletionSyntax;
use crate::shell_words::current_completion_word;
use crate::shell_words::double_quoted_char_needs_escape;
use crate::shell_words::double_quoted_escape_consumes;
use crate::shell_words::fish_single_quoted_escape;
use crate::shell_words::is_path_separator;
use crate::shell_words::powershell_single_quote;
use crate::shell_words::shell_assignment_value;
use crate::shell_words::shell_segment_words_before;

const POSIX_SINGLE_QUOTED_APOSTROPHE: &str = "'\\''";
const POSIX_DOUBLE_QUOTED_BANG: &str = "\"'!'\"";

/// One bounded directory listing shared by background workers. Replace it at
/// the original refresh deadline, even if more prefixes have matched since.
#[derive(Default)]
pub struct PathCompletionCache {
    listing: OnceLock<DirectoryListing>,
}

struct DirectoryListing {
    directory: PathBuf,
    stamp: DirectoryStamp,
    // Two flat allocations keep eviction cheap on the input thread.
    names: String,
    entries: Vec<(usize, fs::FileType)>,
}

#[derive(PartialEq, Eq)]
struct DirectoryStamp {
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn directory_stamp(directory: &Path) -> Option<DirectoryStamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::metadata(directory).ok()?;
    Some(DirectoryStamp {
        modified: metadata.modified().ok()?,
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    })
}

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
        self.scan_with_deadline(None, None)
    }

    pub fn scan_until(
        self,
        deadline: Instant,
    ) -> PathCompletionResult {
        self.scan_with_deadline(Some(deadline), None)
    }

    /// Reuse raw entries only. Recheck directory metadata and resolve matching
    /// symlinks on the worker for each request.
    pub fn scan_until_cached(
        self,
        deadline: Instant,
        cache: &PathCompletionCache,
    ) -> PathCompletionResult {
        self.scan_with_deadline(Some(deadline), Some(cache))
    }

    fn scan_with_deadline(
        self,
        deadline: Option<Instant>,
        cache: Option<&PathCompletionCache>,
    ) -> PathCompletionResult {
        const MAX_DIRECTORY_ENTRIES: usize = 100_000;
        const MAX_PATH_CANDIDATES: usize = 256;
        let candidates = path_completion_candidates(
            &self,
            MAX_DIRECTORY_ENTRIES,
            MAX_PATH_CANDIDATES,
            deadline,
            cache,
        );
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
            path_completion_candidates(&request, usize::MAX, usize::MAX, None, None)?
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
    let word = current_completion_word(buffer, cursor, escape_character, syntax)?;
    let (start, raw) = (word.start, word.prefix);
    if let Some(quote) = raw.chars().next().filter(|ch| *ch == '\'' || *ch == '"') {
        let quote_len = quote.len_utf8();
        let inner = &raw[quote_len..];
        if quoted_literal_escape(&buffer[cursor..], quote, escape_character, syntax).is_some() {
            // The cursor is before an escaped quote, inside the word.
            return None;
        }
        let (decoded, raw_dir_end) =
            decode_path_spelling(inner, Some(quote), escape_character, syntax)?;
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

    let escape = (syntax != PathCompletionSyntax::Nushell).then_some(escape_character);
    if has_unescaped_char(raw, escape, |_, ch| {
        matches!(ch, '\'' | '"') || (escape == Some('`') && ch == ',')
    }) {
        // PowerShell treats a bare comma as a list separator. A suffix cannot
        // escape a separator already in the word.
        return None;
    }
    if syntax == PathCompletionSyntax::ShellEscapes
        && escape == Some('\\')
        && bash_assignment_has_active_tilde(raw)
    {
        return None;
    }
    let (decoded, raw_dir_end) = decode_path_spelling(raw, None, escape_character, syntax)?;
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
    mut matches: impl FnMut(usize, char) -> bool,
) -> bool {
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if Some(ch) == escape {
            chars.next();
        } else if matches(index, ch) {
            return true;
        }
    }
    false
}

fn bash_assignment_has_active_tilde(raw: &str) -> bool {
    let Some(value) = shell_assignment_value(raw, PathCompletionSyntax::ShellEscapes) else {
        return false;
    };
    // Bash expands a tilde after the equals sign or a colon in an
    // assignment-like argument, even after the command name.
    value.starts_with('~')
        || has_unescaped_char(value, Some('\\'), |index, ch| {
            ch == ':' && value[index + 1..].starts_with('~')
        })
}

fn decode_path_spelling(
    raw: &str,
    quote: Option<char>,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Option<(String, usize)> {
    let escapes = match quote {
        Some(quote) => quote == '"',
        None => syntax != PathCompletionSyntax::Nushell,
    };
    let powershell = syntax == PathCompletionSyntax::ShellEscapes && escape_character == '`';
    let bash_expansions = syntax == PathCompletionSyntax::ShellEscapes
        && escape_character == '\\'
        && quote != Some('\'');
    let bash_braces = bash_expansions && quote.is_none();
    let mut brace_groups: Vec<BraceGroup> = Vec::new();
    let mut out = String::new();
    let mut raw_dir_end = 0;
    let mut chars = raw.char_indices().peekable();
    while let Some((mut offset, mut ch)) = chars.next() {
        if let Some(quote) = quote {
            if let Some((literal, len)) =
                quoted_literal_escape(&raw[offset..], quote, escape_character, syntax)
            {
                let end = offset + len;
                while chars.peek().is_some_and(|&(next, _)| next < end) {
                    chars.next();
                }
                if is_path_separator(literal) {
                    raw_dir_end = end;
                }
                out.push(literal);
                continue;
            }
            if ch == quote || (quote == '\'' && powershell && powershell_single_quote(ch)) {
                return None;
            }
        }
        // A suffix can activate a trailing dollar or bang. The path preview
        // cannot escape characters already in the buffer, including backticks
        // that start Bash command substitution.
        if (ch == '$' && quote != Some('\'') && syntax != PathCompletionSyntax::Nushell)
            || (matches!(ch, '!' | '`') && bash_expansions)
        {
            return None;
        }
        let mut escaped = false;
        if escapes && ch == escape_character {
            let &(_, next) = chars.peek()?;
            let escapes_next =
                quote != Some('"') || double_quoted_escape_consumes(next, ch, syntax);
            if quote == Some('"') && bash_expansions && next == '!' {
                // Bash suppresses history expansion here but keeps the
                // backslash.
                out.push(ch);
                (offset, ch) = chars.next()?;
            } else if escapes_next {
                (offset, ch) = chars.next()?;
                if ch == '\n' {
                    continue;
                }
                escaped = true;
            }
        }
        if bash_braces && active_bash_brace_expansion(&mut brace_groups, &out, ch, escaped) {
            return None;
        }
        if is_path_separator(ch) {
            raw_dir_end = offset + ch.len_utf8();
        }
        out.push(ch);
    }
    Some((out, raw_dir_end))
}

struct BraceGroup {
    has_comma: bool,
    range_start: Option<usize>,
}

fn active_bash_brace_expansion(
    groups: &mut Vec<BraceGroup>,
    decoded: &str,
    ch: char,
    escaped: bool,
) -> bool {
    match (escaped, ch) {
        (false, '}') => groups.pop().is_some_and(|group| {
            group.has_comma
                || group
                    .range_start
                    .is_some_and(|start| is_bash_brace_range(&decoded[start..]))
        }),
        (false, '{') => {
            // A range cannot contain a nested group, and only commas at
            // this group's depth separate its alternatives.
            if let Some(parent) = groups.last_mut() {
                parent.range_start = None;
            }
            groups.push(BraceGroup {
                has_comma: false,
                range_start: Some(decoded.len() + 1),
            });
            false
        }
        _ => {
            if let Some(group) = groups.last_mut() {
                group.has_comma |= !escaped && ch == ',';
                if escaped {
                    group.range_start = None;
                }
            }
            false
        }
    }
}

fn is_bash_brace_range(text: &str) -> bool {
    let mut parts = text.split("..");
    let (Some(first), Some(last)) = (parts.next(), parts.next()) else {
        return false;
    };
    let integer = |part: &str| part.parse::<i64>().is_ok();
    let letter = |part: &str| matches!(part.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z']);
    ((integer(first) && integer(last)) || (letter(first) && letter(last)))
        && parts.next().is_none_or(integer)
        && parts.next().is_none()
}

fn quoted_literal_escape(
    text: &str,
    quote: char,
    escape_character: char,
    syntax: PathCompletionSyntax,
) -> Option<(char, usize)> {
    if syntax == PathCompletionSyntax::Nushell {
        return None;
    }
    if syntax == PathCompletionSyntax::Fish && quote == '\'' {
        return fish_single_quoted_escape(text).map(|literal| (literal, 2));
    }
    match (quote, escape_character) {
        ('\'', '\\') if text.starts_with(POSIX_SINGLE_QUOTED_APOSTROPHE) => {
            Some(('\'', POSIX_SINGLE_QUOTED_APOSTROPHE.len()))
        }
        ('"', '\\')
            if syntax == PathCompletionSyntax::ShellEscapes
                && text.starts_with(POSIX_DOUBLE_QUOTED_BANG) =>
        {
            Some(('!', POSIX_DOUBLE_QUOTED_BANG.len()))
        }
        ('\'', '`') => {
            let mut chars = text.chars();
            let ch = chars.next()?;
            let next = chars.next()?;
            (powershell_single_quote(ch) && next == ch).then_some((ch, 2 * ch.len_utf8()))
        }
        _ => None,
    }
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
    if quote.is_some() || is_explicit_path(word) {
        return true;
    }
    let segment = shell_segment_words_before(buffer, word_start, escape_character, syntax);
    segment.redirect_target || !segment.words.is_empty()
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
    // An unquoted ~name can expand to a home directory. A suffix cannot
    // make a leading tilde already typed by the user literal.
    if word.syntax != PathCompletionSyntax::Nushell
        && word.escape_character == '\\'
        && word.quote.is_none()
        && word.raw.starts_with('~')
        && !expand_tilde
    {
        return None;
    }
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
    let escape = (word.syntax != PathCompletionSyntax::Nushell).then_some(word.escape_character);
    has_unescaped_char(&word.raw, escape, |_, ch| is_glob_char(ch))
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
    cache: Option<&PathCompletionCache>,
) -> Option<Vec<PathCompletionCandidate>> {
    const MAX_CACHED_NAME_BYTES: usize = 4 * 1024 * 1024;
    let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    if expired() {
        return None;
    }
    let mut candidates = BinaryHeap::new();
    let stamp = cache.and_then(|_| directory_stamp(&request.directory));
    if let Some(listing) = cache.and_then(|cache| cache.listing.get())
        && listing.directory == request.directory
        && Some(&listing.stamp) == stamp.as_ref()
    {
        let mut start = 0;
        for &(end, file_type) in &listing.entries {
            if expired() {
                return None;
            }
            let name = &listing.names[start..end];
            start = end;
            if name.starts_with(&request.entry_prefix) {
                add_path_candidate(request, name, file_type, &mut candidates, max_candidates);
            }
        }
        return (!expired()).then(|| candidates.into_sorted_vec());
    }
    let mut listing = stamp
        .filter(|_| cache.is_some_and(|cache| cache.listing.get().is_none()))
        .map(|stamp| DirectoryListing {
            directory: request.directory.clone(),
            stamp,
            names: String::new(),
            entries: Vec::new(),
        });
    if expired() {
        return None;
    }
    let mut entries = fs::read_dir(&request.directory).ok()?.take(max_entries);
    loop {
        if expired() {
            return None;
        }
        let Some(entry) = entries.next() else { break };
        let entry = entry.ok()?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let matches = name.starts_with(&request.entry_prefix);
        if (!matches && listing.is_none()) || crate::has_unsupported_shell_controls(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            listing = None;
            continue;
        };
        if expired() {
            return None;
        }
        if let Some(snapshot) = &mut listing {
            if snapshot.names.len() + name.len() <= MAX_CACHED_NAME_BYTES {
                snapshot.names.push_str(&name);
                snapshot.entries.push((snapshot.names.len(), file_type));
            } else {
                // Keep scanning for this prefix without caching a partial
                // listing.
                listing = None;
            }
        }
        if matches {
            add_path_candidate(request, &name, file_type, &mut candidates, max_candidates);
        }
    }
    if let (Some(cache), Some(listing)) = (cache, listing)
        && !expired()
        && directory_stamp(&request.directory).as_ref() == Some(&listing.stamp)
        && !expired()
    {
        let _ = cache.listing.set(listing);
    }
    (!expired()).then(|| candidates.into_sorted_vec())
}

fn add_path_candidate(
    request: &PathCompletionRequest,
    name: &str,
    file_type: fs::FileType,
    candidates: &mut BinaryHeap<PathCompletionCandidate>,
    max_candidates: usize,
) {
    let is_dir =
        file_type.is_dir() || (file_type.is_symlink() && request.directory.join(name).is_dir());
    let remainder = &name[request.entry_prefix.len()..];
    let directory_suffix;
    let remainder = if is_dir {
        directory_suffix = format!("{remainder}/");
        &directory_suffix
    } else {
        remainder
    };
    let Some(encoded) = encode_path_completion_text(remainder, request) else {
        return;
    };
    let completed_word = format!(
        "{}{}{encoded}",
        request.completed_prefix, request.typed_entry_prefix
    );
    if completed_word == request.word || !completed_word.starts_with(&request.word) {
        return;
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
        Some('"') => escape_double_quoted_path_text(text, escape_character, request.syntax),
        Some('\'') if request.syntax == PathCompletionSyntax::Fish => {
            let mut encoded = text.replace('\\', "\\\\").replace('\'', "\\'");
            let trailing_backslashes = request
                .word
                .bytes()
                .rev()
                .take_while(|&byte| byte == b'\\')
                .count();
            // A lone backslash at the end of an open quote is literal. Pair
            // it before appending more text so it cannot escape the suffix.
            if !trailing_backslashes.is_multiple_of(2) {
                encoded.insert(0, '\\');
            }
            encoded
        }
        Some('\'') if escape_character == '`' => super::escape_powershell_single_quoted(text),
        Some('\'') => text.replace('\'', POSIX_SINGLE_QUOTED_APOSTROPHE),
        None if escape_character == '\\' => {
            let mut output = String::new();
            for ch in text.chars() {
                if ch == '\n' {
                    output.push_str("'\n'");
                } else {
                    if unquoted_path_char_needs_escape(ch, escape_character)
                        || (ch == '~' && request.syntax == PathCompletionSyntax::ShellEscapes)
                    {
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
    syntax: PathCompletionSyntax,
) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch == '!' && escape_character == '\\' && syntax == PathCompletionSyntax::ShellEscapes {
            // Bash keeps the backslash in "\!". Quote the character separately.
            out.push_str(POSIX_DOUBLE_QUOTED_BANG);
            continue;
        }
        if double_quoted_char_needs_escape(ch, escape_character, syntax) {
            out.push(escape_character);
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::CommandCompletion;
    use crate::CommandEditor;
    use crate::EditOutcome;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::HistoryEntry;
    use crate::PathCompletionSource;
    use crate::PathCompletionSyntax;
    use crate::SubcommandCompletion;
    use crate::apply_input;
    use crate::set_cursor;
    use crate::test_support::editor_settings;

    fn path_settings(current_dir: PathBuf) -> EditorSettings {
        EditorSettings {
            current_dir: Some(current_dir),
            ..editor_settings()
        }
    }

    fn powershell_path_settings(current_dir: PathBuf) -> EditorSettings {
        EditorSettings {
            escape_character: '`',
            ..path_settings(current_dir)
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_completion_skips_filenames_with_unsupported_shell_controls() {
        let dir = unique_test_dir("unsupported-controls");
        fs::create_dir_all(&dir).unwrap();
        for name in ["file\u{1b}", "file\u{85}", "file-ok", "file-other"] {
            fs::write(dir.join(name), []).unwrap();
        }
        let settings = path_settings(dir.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./file".into()),
            &settings,
        );
        let view = editor.displayed_view(&settings);
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(view.candidates, ["./file-ok", "./file-other"]);
        assert_eq!(view.completion.as_deref(), Some("-ok"));
    }

    #[test]
    fn tilde_completion_uses_the_supplied_home() {
        let root = unique_test_dir("session-home");
        for (name, completion) in [("first", "sample"), ("second", "subject")] {
            let home = root.join(name);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join(completion), []).unwrap();
            let settings = EditorSettings {
                home_dir: Some(home),
                ..powershell_path_settings(root.clone())
            };
            for word in ["cat ~/s", "cat ~//s"]
                .into_iter()
                .chain(cfg!(windows).then_some("cat ~\\s"))
            {
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(word.into()), &settings);
                assert_eq!(
                    editor.view(&settings).completion.as_deref(),
                    completion.get(1..)
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_tilde_paths_require_a_literal_prefix_in_unix_shells() {
        let dir = unique_test_dir("local-tilde");
        fs::create_dir_all(dir.join("~root")).unwrap();
        fs::write(dir.join("~root/file"), []).unwrap();
        let settings = path_settings(dir.clone());
        for (word, expected) in [
            ("cat ~r", None),
            ("cat ~root/f", None),
            ("cat ./~r", Some("oot/")),
            ("cat \\~r", Some("oot/")),
            ("cat '~r", Some("oot/")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(word.into()), &settings);
            assert_eq!(
                editor.view(&settings).completion.as_deref(),
                expected,
                "{word}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bash_path_completion_keeps_tildes_in_assignment_like_arguments_literal() {
        let root = unique_test_dir("assignment-tilde");
        fs::create_dir_all(root.join("foo=~")).unwrap();
        fs::write(root.join("foo=~/file"), []).unwrap();
        fs::create_dir_all(root.join("bar=x:~")).unwrap();
        let settings = path_settings(root.clone());
        for (typed, suffix) in [
            ("cat foo", Some("=\\~/")),
            ("cat foo=~", None),
            ("cat foo=~/f", None),
            ("cat foo=\\~/f", Some("ile")),
            ("cat ./foo=~/f", Some("ile")),
            ("cat 'foo=~/f", Some("ile")),
            ("cat bar=x:", Some("\\~/")),
            ("cat bar=x:~", None),
            ("cat bar=x\\:~", Some("/")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{typed}"
            );
            assert_eq!(
                apply_input(&mut editor, EditorInput::MoveRight, &settings),
                if suffix.is_some() {
                    EditOutcome::Updated
                } else {
                    EditOutcome::Ignored
                },
                "{typed}"
            );
            assert_eq!(
                editor.view(&settings).text,
                format!("{typed}{}", suffix.unwrap_or_default())
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bash_path_completion_rejects_active_braces_and_keeps_literals() {
        let root = unique_test_dir("brace-expansion");
        for dir in ["{a,b}", "{1..3}", "{a..z..2}", "{{a,b}}", "{a}", "{a,b"] {
            let dir = root.join("logs").join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("report"), []).unwrap();
        }
        let settings = path_settings(root.clone());
        for (typed, suffix) in [
            ("cat ./logs/{a,b}/re", None),
            ("cat ./logs/{1..3}/re", None),
            ("cat ./logs/{a..z..2}/re", None),
            ("cat ./logs/{{a,b}}/re", None),
            ("cat ./logs/{a,\\\nb}/re", None),
            ("cat ./logs/{1.\\\n.3}/re", None),
            (r"cat ./logs/\{a,b\}/re", Some("port")),
            (r"cat ./logs/{a\,b}/re", Some("port")),
            (r"cat ./logs/{\1..3}/re", Some("port")),
            ("cat './logs/{a,b}/re", Some("port")),
            ("cat \"./logs/{a,b}/re", Some("port")),
            ("cat ./logs/{a}/re", Some("port")),
            ("cat ./logs/{a,b/re", Some("port")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                editor.path_completion_request(&settings).is_some(),
                suffix.is_some(),
                "{typed}"
            );
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{typed}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_path_scan_keeps_the_best_candidates_when_full() {
        let dir = unique_test_dir("bounded-path-results");
        std::fs::create_dir_all(dir.join("a-dir")).unwrap();
        for index in (0..300).rev() {
            std::fs::write(dir.join(format!("a-{index:03}")), []).unwrap();
        }
        let mut editor = CommandEditor::new();
        let mut settings = path_settings(dir.clone());
        settings.path_completion = PathCompletionSource::Background(None);
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./a-".into()),
            &settings,
        );
        let cache = super::PathCompletionCache::default();
        let request = editor.path_completion_request(&settings).unwrap();
        let scan = request.clone().scan_with_deadline(None, Some(&cache));
        assert_eq!(scan, request.scan());
        assert_eq!(cache.listing.get().unwrap().entries.len(), 301);
        settings.path_completion = PathCompletionSource::Background(Some(scan.into()));
        assert_eq!(
            editor.view(&settings).candidates,
            ["./a-dir/", "./a-000", "./a-001", "./a-002", "./a-003"],
        );
        apply_input(&mut editor, EditorInput::Insert("29".into()), &settings);
        let narrower = editor.path_completion_request(&settings).unwrap();
        let scan = narrower.clone().scan_with_deadline(None, Some(&cache));
        assert_eq!(scan, narrower.clone().scan());
        assert_eq!(scan.candidates.unwrap()[0].completed_word, "./a-290");
        assert!(
            narrower
                .scan_until_cached(super::Instant::now(), &cache)
                .scan_failed()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cached_paths_recheck_symlink_targets_and_quote_for_the_current_word() {
        let root = unique_test_dir("cached-symlink");
        let dir = root.join("links");
        fs::create_dir_all(&dir).unwrap();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("some link")).unwrap();
        let cache = super::PathCompletionCache::default();
        let scan = |text: &str| {
            let settings = path_settings(dir.clone());
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(text.into()), &settings);
            let request = editor.path_completion_request(&settings).unwrap();
            let result = request.clone().scan_with_deadline(None, Some(&cache));
            assert_eq!(result, request.scan());
            result.candidates.unwrap()[0].completed_word.clone()
        };
        assert_eq!(scan("cat ./s"), "./some\\ link/");
        fs::remove_dir(target).unwrap();
        assert_eq!(scan("cat './so"), "./some link");
        fs::rename(&dir, root.join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("something"), []).unwrap();
        assert_eq!(scan("cat ./som"), "./something");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_distinguishes_pending_paths_from_completed_scans_without_matches() {
        let root = unique_test_dir("pending-tab");
        fs::create_dir_all(&root).unwrap();
        let mut settings = EditorSettings {
            path_completion: PathCompletionSource::Background(None),
            ..path_settings(root.clone())
        };
        let mut editor = CommandEditor::new();
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::NoCompletion
        );
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./old".into()),
            &settings,
        );
        let old_result = editor.path_completion_request(&settings).unwrap().scan();
        apply_input(&mut editor, EditorInput::Insert("er".into()), &settings);
        for result in [None, Some(old_result.into())] {
            settings.path_completion = PathCompletionSource::Background(result);
            assert!(editor.displayed_view(&settings).completion.is_none());
            assert_eq!(
                apply_input(&mut editor, EditorInput::Complete, &settings),
                EditOutcome::CompletionPending
            );
        }
        let request = editor.path_completion_request(&settings).unwrap();
        let empty = request.clone().scan();
        assert!(empty.is_empty());
        settings.path_completion = PathCompletionSource::Background(Some(empty.into()));
        assert!(editor.displayed_view(&settings).completion.is_none());
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::NoCompletion
        );
        assert_eq!(editor.view(&settings).text, "cat ./older");

        fs::write(root.join("older-file"), []).unwrap();
        settings.path_completion = PathCompletionSource::Background(Some(request.scan().into()));
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("-file")
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat ./older-file");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn expired_background_path_offer_does_not_consume_tab() {
        let root = unique_test_dir("expired-path-offer");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file"), []).unwrap();
        let mut settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./f".into()),
            &settings,
        );
        let request = editor.path_completion_request(&settings).unwrap();
        let result = request.clone().scan();
        settings.path_completion = PathCompletionSource::Background(Some(result.into()));
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("ile")
        );

        let expired = request.scan_until(std::time::Instant::now());
        assert!(expired.scan_failed());
        settings.path_completion = PathCompletionSource::Background(Some(expired.into()));
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::NoCompletion
        );
        assert_eq!(editor.view(&settings).text, "cat ./f");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_accepts_the_displayed_history_match_instead_of_cycling_paths() {
        let root = unique_test_dir("history-and-path-offers");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("food.txt"), "").unwrap();
        fs::write(root.join("foot.txt"), "").unwrap();
        let settings = EditorSettings {
            history_entries: [HistoryEntry::external("cat food.txt")].into(),
            ..path_settings(root.clone())
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );

        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("d.txt")
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat food.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completed_path_scan_keeps_subcommands_and_explicit_paths_available() {
        let root = unique_test_dir("structured-path-scan");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("build.rs"), "").unwrap();
        let mut settings = path_settings(root.clone());
        settings.command_completions = [CommandCompletion {
            command: "cargo".into(),
            subcommands: vec![SubcommandCompletion {
                name: "build".into(),
                arguments: Vec::new(),
            }],
        }]
        .into();
        for (input, expected) in [
            ("cargo bu", "cargo build"),
            ("cargo ./bu", "cargo ./build.rs"),
        ] {
            let mut editor = CommandEditor::new();
            settings.path_completion = PathCompletionSource::Background(None);
            apply_input(&mut editor, EditorInput::Insert(input.into()), &settings);
            let request = editor.path_completion_request(&settings).unwrap();
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                (input == "cargo bu").then_some("ild")
            );
            settings.path_completion =
                PathCompletionSource::Background(Some(request.scan().into()));
            let _ = editor.displayed_view(&settings);
            apply_input(&mut editor, EditorInput::MoveRight, &settings);
            assert_eq!(editor.view(&settings).text, expected);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_matches_relative_file_path() {
        let root = unique_test_dir("relative-file");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("README.md"), "").expect("write temp file");
        fs::write(root.join("ROADMAP.md"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat REA".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("DME.md"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_marks_directory_with_trailing_slash() {
        let root = unique_test_dir("directory");
        fs::create_dir_all(root.join("src")).expect("create temp dir");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cd sr".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("c/"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_matches_nested_path_prefix() {
        let root = unique_test_dir("nested");
        fs::create_dir_all(root.join("src")).expect("create temp dir");
        fs::write(root.join("src/main.rs"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("vim src/ma".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn completion_keeps_the_shell_meaning_of_an_unquoted_backslash() {
        let root = unique_test_dir("unix-escape");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "").unwrap();
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert(r"printf '%s' src\ma".to_owned()),
            &settings,
        );
        assert_eq!(editor.view(&settings).completion, None);

        fs::write(root.join("srcmain.rs"), "").unwrap();
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        let output = std::process::Command::new("sh")
            .args(["-c", &editor.view(&settings).text])
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"srcmain.rs");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn completion_matches_nested_backslash_path_prefix() {
        let root = unique_test_dir("nested-backslash");
        fs::create_dir_all(root.join("src")).expect("create temp dir");
        fs::write(root.join("src/main.rs"), "").expect("write temp file");
        let settings = EditorSettings {
            escape_character: '`',
            ..path_settings(root.clone())
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("vim src\\ma".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("in.rs"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "vim src\\main.rs");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_ignores_cursor_inside_unquoted_path_word() {
        let root = unique_test_dir("middle-path");
        fs::create_dir_all(root.join("some")).expect("create temp dir");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat so/dir".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "cat so".len());

        assert_eq!(editor.view(&settings).completion, None);
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "cat so/dir");
        assert_eq!(view.cursor, "cat so/".len());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_matches_path_inside_double_quotes() {
        let root = unique_test_dir("double-quoted-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat \"foo b".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat \"foo bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn completion_preserves_literal_backslashes_inside_double_quotes() {
        let root = unique_test_dir("double-quoted-backslash-path");
        fs::create_dir_all(root.join(r"tools\local")).unwrap();
        fs::write(root.join(r"tools\local/cargo"), "").unwrap();
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert(r#"cat "tools\local/car"#.into()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("go"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, r#"cat "tools\local/cargo"#);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fish_double_quoted_completion_preserves_literal_backticks() {
        let root = unique_test_dir("fish-double-quoted-path");
        fs::create_dir_all(root.join(r"tools\`local")).unwrap();
        fs::write(root.join(r"tools\`local/cargo`build!.txt"), []).unwrap();
        let settings = EditorSettings {
            path_completion_syntax: PathCompletionSyntax::Fish,
            ..path_settings(root.clone())
        };
        let mut editor = CommandEditor::new();
        let prefix = r#"cat "tools\`local/cargo"#;
        apply_input(
            &mut editor,
            EditorInput::Insert(format!("{prefix}\"")),
            &settings,
        );
        set_cursor(&mut editor, prefix.len());

        let preview = editor.displayed_view(&settings);
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(
            editor.view(&settings).text,
            r#"cat "tools\`local/cargo`build!.txt""#
        );
        assert_eq!(preview.completion.as_deref(), Some("`build!.txt"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_matches_path_inside_single_quotes() {
        let root = unique_test_dir("single-quoted-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat 'foo b".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat 'foo bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn leading_redirection_still_completes_the_target_as_a_path() {
        let root = unique_test_dir("leading-redirection-target");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("output"), []).unwrap();
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert(">out".into()), &settings);
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("put")
        );
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, ">output");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fish_single_quoted_completion_preserves_literal_backslashes() {
        let root = unique_test_dir("fish-quoted-path");
        let dir = root.join(r"foo\\b'ar");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file.txt"), []).unwrap();
        let settings = EditorSettings {
            path_completion_syntax: PathCompletionSyntax::Fish,
            ..path_settings(root.clone())
        };
        let completed_dir = r"cat 'foo\\\\b\'ar/";
        for (prefix, tail) in [
            ("cat 'foo", "' tail"),
            (r"cat 'foo\\\\b", "' tail"),
            (r"cat 'foo\", ""),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{prefix}{tail}")),
                &settings,
            );
            set_cursor(&mut editor, prefix.len());
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                completed_dir.strip_prefix(prefix)
            );
            apply_input(&mut editor, EditorInput::MoveRight, &settings);
            assert_eq!(
                editor.view(&settings).text,
                format!("{completed_dir}{tail}")
            );
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                Some("file.txt")
            );
            apply_input(&mut editor, EditorInput::MoveRight, &settings);
            assert_eq!(
                editor.view(&settings).text,
                format!("{completed_dir}file.txt{tail}")
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_completion_requires_the_closing_quote_to_end_the_word() {
        let root = unique_test_dir("contiguous-quoted-path");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("food"), []).unwrap();
        for settings in [
            path_settings(root.clone()),
            powershell_path_settings(root.clone()),
        ] {
            for quote in ['\'', '"'] {
                let prefix = format!("cat {quote}fo");
                for (tail, preview) in [
                    ("bar", None),
                    ("'bar'", None),
                    (" bar", Some("od")),
                    ("", Some("od")),
                ] {
                    let mut editor = CommandEditor::new();
                    let input = format!("{prefix}{quote}{tail}");
                    apply_input(&mut editor, EditorInput::Insert(input.clone()), &settings);
                    set_cursor(&mut editor, prefix.len());
                    assert_eq!(
                        editor.displayed_view(&settings).completion.as_deref(),
                        preview,
                        "{input}"
                    );
                    if preview.is_none() {
                        assert_eq!(
                            apply_input(&mut editor, EditorInput::Complete, &settings),
                            EditOutcome::NoCompletion
                        );
                        assert_eq!(editor.view(&settings).text, input);
                    }
                }
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn quoted_directory_completions_can_be_extended_after_literal_escapes() {
        let root = unique_test_dir("quoted-directory-escape");
        for name in ["O'Brien", "S\u{2019}Neill", "Wow!"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("file.txt"), []).unwrap();
        }

        for (settings, quote, prefix, encoded_dir) in [
            (path_settings(root.clone()), '\'', "O", r"O'\''Brien"),
            (
                powershell_path_settings(root.clone()),
                '\'',
                "O",
                "O''Brien",
            ),
            (
                powershell_path_settings(root.clone()),
                '\'',
                "S",
                "S\u{2019}\u{2019}Neill",
            ),
            (path_settings(root.clone()), '"', "Wow", r#"Wow"'!'""#),
        ] {
            let typed = format!("cat {quote}{prefix}");
            let completed_dir = format!("cat {quote}{encoded_dir}/");
            for tail in [String::new(), format!("{quote} other")] {
                let mut editor = CommandEditor::new();
                apply_input(
                    &mut editor,
                    EditorInput::Insert(format!("{typed}{tail}")),
                    &settings,
                );
                set_cursor(&mut editor, typed.len());

                assert_eq!(
                    editor.displayed_view(&settings).completion.as_deref(),
                    completed_dir.strip_prefix(&typed)
                );
                assert_eq!(
                    apply_input(&mut editor, EditorInput::MoveRight, &settings),
                    EditOutcome::Updated
                );
                assert_eq!(
                    editor.view(&settings).text,
                    format!("{completed_dir}{tail}")
                );
                set_cursor(&mut editor, typed.len());
                assert!(editor.path_completion_request(&settings).is_none());
                set_cursor(&mut editor, completed_dir.len());
                assert_eq!(
                    editor.view(&settings).completion.as_deref(),
                    Some("file.txt")
                );
                assert_eq!(
                    apply_input(&mut editor, EditorInput::MoveRight, &settings),
                    EditOutcome::Updated
                );
                assert_eq!(
                    editor.view(&settings).text,
                    format!("{completed_dir}file.txt{tail}")
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_ignores_cursor_before_escaped_whitespace() {
        let root = unique_test_dir("escaped-space-middle-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo\\ bar.txt".to_owned()),
            &settings,
        );
        set_cursor(&mut editor, "cat foo\\".len());

        assert_eq!(editor.view(&settings).completion, None);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::NoCompletion
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        let view = editor.view(&settings);
        assert_eq!(view.text, "cat foo\\ bar.txt");
        assert_eq!(view.cursor, "cat foo\\ ".len());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_escapes_spaces_in_unquoted_paths() {
        let root = unique_test_dir("unquoted-space-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );

        assert_eq!(
            editor.view(&settings).completion.as_deref(),
            Some("\\ bar.txt")
        );
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo\\ bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn completion_escapes_globs_only_where_the_shell_would_expand_them() {
        let root = unique_test_dir("glob-path");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/data*?[1].txt"), "").unwrap();
        let settings = path_settings(root.clone());

        for (typed, completed) in [
            ("cat dir/data", "cat dir/data\\*\\?\\[1\\].txt"),
            ("cat dir/data\\*", "cat dir/data\\*\\?\\[1\\].txt"),
            ("cat 'dir/data", "cat 'dir/data*?[1].txt"),
            ("cat \"dir/data", "cat \"dir/data*?[1].txt"),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                apply_input(&mut editor, EditorInput::MoveRight, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.view(&settings).text, completed);
        }
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat dir/data*".into()),
            &settings,
        );
        assert_eq!(editor.view(&settings).completion, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_preserves_literal_punctuation_in_typed_path_prefixes() {
        let root = unique_test_dir("literal-prefix-path");
        fs::create_dir_all(&root).unwrap();
        for name in ["#file.txt", "a#b.txt", "a~b.txt", "a{b}.txt"] {
            fs::write(root.join(name), "").unwrap();
        }
        let settings = path_settings(root.clone());
        for typed in ["cat ./#file", "cat a#b", "cat a~b", "cat a{b}"] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(editor.view(&settings).completion.as_deref(), Some(".txt"));
            apply_input(&mut editor, EditorInput::MoveRight, &settings);
            assert_eq!(editor.view(&settings).text, format!("{typed}.txt"));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bash_path_completion_requires_a_literal_dollar_in_the_typed_prefix() {
        let root = unique_test_dir("dollar-path");
        fs::create_dir_all(root.join("dir$final")).unwrap();
        fs::write(root.join("dir$final/file.txt"), []).unwrap();
        fs::write(root.join("report$final.txt"), []).unwrap();
        let settings = path_settings(root.clone());
        for (typed, suffix) in [
            ("cat ./report$", None),
            ("cat \"./report$", None),
            ("cat ./dir$final/f", None),
            ("cat ./report", Some("\\$final.txt")),
            ("cat ./report\\$", Some("final.txt")),
            ("cat \"./report\\$", Some("final.txt")),
            ("cat './report$", Some("final.txt")),
            ("cat ./dir\\$final/f", Some("ile.txt")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{typed}"
            );
            if suffix.is_none() {
                assert_eq!(
                    apply_input(&mut editor, EditorInput::Complete, &settings),
                    EditOutcome::NoCompletion
                );
                assert_eq!(editor.view(&settings).text, typed);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bash_path_completion_requires_literal_backticks_in_the_typed_prefix() {
        let root = unique_test_dir("backtick-path");
        fs::create_dir_all(root.join("dir`name`")).unwrap();
        fs::write(root.join("dir`name`/file.txt"), []).unwrap();
        fs::write(root.join("report`name`.txt"), []).unwrap();
        let settings = path_settings(root.clone());

        for (typed, suffix) in [
            ("cat ./report`", None),
            ("cat \"./report`", None),
            ("cat ./report`name`", None),
            ("cat ./dir`name`/f", None),
            ("cat ./report", Some("\\`name\\`.txt")),
            ("cat ./report\\`", Some("name\\`.txt")),
            ("cat \"./report\\`", Some("name\\`.txt")),
            ("cat './report`", Some("name`.txt")),
            ("cat ./dir\\`name\\`/f", Some("ile.txt")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{typed}"
            );
            if suffix.is_none() {
                assert_eq!(
                    apply_input(&mut editor, EditorInput::Complete, &settings),
                    EditOutcome::NoCompletion
                );
                assert_eq!(editor.view(&settings).text, typed);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bash_path_completion_requires_literal_bangs_in_the_typed_prefix() {
        let root = unique_test_dir("bang-path");
        fs::create_dir_all(root.join("dir!42")).unwrap();
        fs::write(root.join("dir!42/file.txt"), []).unwrap();
        fs::write(root.join("report!42.txt"), []).unwrap();
        let mut settings = path_settings(root.clone());
        for (syntax, typed, suffix) in [
            (PathCompletionSyntax::ShellEscapes, "cat ./report!", None),
            (PathCompletionSyntax::ShellEscapes, "cat \"./report!", None),
            (PathCompletionSyntax::ShellEscapes, "cat ./dir!42/f", None),
            (
                PathCompletionSyntax::ShellEscapes,
                "cat ./report",
                Some("\\!42.txt"),
            ),
            (
                PathCompletionSyntax::ShellEscapes,
                "cat ./report\\!",
                Some("42.txt"),
            ),
            (
                PathCompletionSyntax::ShellEscapes,
                "cat './report!",
                Some("42.txt"),
            ),
            (PathCompletionSyntax::Fish, "cat ./report!", Some("42.txt")),
            (
                PathCompletionSyntax::Fish,
                "cat \"./report!",
                Some("42.txt"),
            ),
            (
                PathCompletionSyntax::Nushell,
                "cat ./report!",
                Some("42.txt"),
            ),
        ] {
            settings.path_completion_syntax = syntax;
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{syntax:?}: {typed}"
            );
            let outcome = apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(
                outcome,
                if suffix.is_some() {
                    EditOutcome::Updated
                } else {
                    EditOutcome::NoCompletion
                }
            );
            assert_eq!(
                editor.view(&settings).text,
                format!("{typed}{}", suffix.unwrap_or_default())
            );
        }
        if cfg!(unix) {
            fs::write(root.join(r"report\!42.txt"), []).unwrap();
            settings.path_completion_syntax = PathCompletionSyntax::ShellEscapes;
            let mut editor = CommandEditor::new();
            let prefix = r#"cat "./report\!"#;
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{prefix}\" tail")),
                &settings,
            );
            set_cursor(&mut editor, prefix.len());
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                Some("42.txt")
            );
            apply_input(&mut editor, EditorInput::MoveRight, &settings);
            assert_eq!(
                editor.view(&settings).text,
                format!("{prefix}42.txt\" tail")
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn completion_does_not_treat_a_closed_quote_as_protecting_a_glob() {
        let root = unique_test_dir("closed-quote-glob-path");
        fs::create_dir_all(root.join("dir\"*")).unwrap();
        fs::write(root.join("dir\"*/file"), "").unwrap();
        let settings = path_settings(root.clone());

        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat \"dir\"*/fi".into()),
            &settings,
        );
        assert_eq!(editor.view(&settings).completion, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn powershell_completion_escapes_commas_only_outside_quotes() {
        let root = unique_test_dir("powershell-comma-path");
        fs::create_dir_all(root.join("dir,sub")).unwrap();
        fs::write(root.join("report,final.csv"), "").unwrap();
        fs::write(root.join("dir,sub/file"), "").unwrap();
        let settings = powershell_path_settings(root.clone());
        for (prefix, suffix) in [
            ("Get-Item rep", Some("ort`,final.csv")),
            ("Get-Item 'rep", Some("ort,final.csv")),
            ("Get-Item \"rep", Some("ort,final.csv")),
            ("Get-Item report,f", None),
            ("Get-Item report`,f", Some("inal.csv")),
            ("Get-Item 'report,f", Some("inal.csv")),
            ("Get-Item \"report,f", Some("inal.csv")),
            ("Get-Item dir,sub/f", None),
            ("Get-Item dir`,sub/f", Some("ile")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(prefix.into()), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                suffix,
                "{prefix}"
            );
            assert_eq!(
                apply_input(&mut editor, EditorInput::Complete, &settings),
                if suffix.is_some() {
                    EditOutcome::Updated
                } else {
                    EditOutcome::NoCompletion
                },
                "{prefix}"
            );
            assert_eq!(
                editor.view(&settings).text,
                format!("{prefix}{}", suffix.unwrap_or_default())
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn powershell_completion_omits_wildcard_paths() {
        let root = unique_test_dir("powershell-wildcard-path");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data[1].txt"), "").unwrap();
        let settings = powershell_path_settings(root.clone());

        for typed in ["cat data", "cat 'data", "cat \"data"] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(editor.view(&settings).completion, None);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn nushell_completion_requires_quotes_for_wildcard_paths() {
        let root = unique_test_dir("nushell-wildcard-path");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data[1].txt"), "").unwrap();
        let settings = EditorSettings {
            path_completion_syntax: PathCompletionSyntax::Nushell,
            ..path_settings(root.clone())
        };

        for (typed, expected) in [
            ("ls data", None),
            ("ls 'data", Some("[1].txt")),
            ("ls \"data", Some("[1].txt")),
        ] {
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(typed.into()), &settings);
            assert_eq!(editor.view(&settings).completion.as_deref(), expected);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_uses_configured_escape_for_unquoted_paths() {
        let root = unique_test_dir("powershell-unquoted-space-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = powershell_path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );

        assert_eq!(
            editor.view(&settings).completion.as_deref(),
            Some("` bar.txt")
        );
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo` bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn completion_unescapes_typed_unquoted_path_prefix() {
        let root = unique_test_dir("unescaped-prefix-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo\\ b".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo\\ bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bash_path_completion_keeps_nonbreaking_spaces_inside_the_word() {
        let root = unique_test_dir("nonbreaking-space");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("report\u{a0}2026.pdf"), []).unwrap();
        fs::write(root.join("2026.txt"), []).unwrap();
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat report\u{a0}202".into()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(
            editor.view(&settings).text.replace("\\\u{a0}", "\u{a0}"),
            "cat report\u{a0}2026.pdf"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_decodes_configured_escape_in_unquoted_path_prefix() {
        let root = unique_test_dir("powershell-unescaped-prefix-path");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo bar.txt"), "").expect("write temp file");
        let settings = powershell_path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo` b".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("ar.txt"));
        apply_input(&mut editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo` bar.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tab_cycles_multiple_path_matches_without_inserting() {
        let root = unique_test_dir("cycle");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat foo");
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("t.txt"));

        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tab_cycles_paths_without_losing_the_history_draft_or_its_undo() {
        let root = unique_test_dir("history-draft-cycle");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("food.txt"), "").unwrap();
        fs::write(root.join("foot.txt"), "").unwrap();
        let settings = EditorSettings {
            history_entries: [HistoryEntry::external("cat foo")].into(),
            ..path_settings(root.clone())
        };

        for (tabs, expected_suffix) in [(1, "t.txt"), (2, "d.txt")] {
            let mut editor = CommandEditor::new();
            for input in [
                EditorInput::Insert("draft".into()),
                EditorInput::Insert(" text".into()),
                EditorInput::HistoryPrevious,
            ] {
                assert_eq!(
                    apply_input(&mut editor, input, &settings),
                    EditOutcome::Updated
                );
            }
            assert_eq!(editor.displayed_view(&settings).text, "cat foo");

            for _ in 0..tabs {
                assert_eq!(
                    apply_input(&mut editor, EditorInput::Complete, &settings),
                    EditOutcome::Updated
                );
            }
            let view = editor.displayed_view(&settings);
            assert_eq!(view.text, "cat foo");
            assert_eq!(view.completion.as_deref(), Some(expected_suffix));

            assert_eq!(
                apply_input(&mut editor, EditorInput::HistoryNext, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.view(&settings).text, "draft text");
            assert_eq!(
                apply_input(&mut editor, EditorInput::Undo, &settings),
                EditOutcome::Updated
            );
            assert_eq!(editor.view(&settings).text, "draft");
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_cycles_the_paths_that_were_displayed_before_directory_changes() {
        let root = unique_test_dir("displayed-cycle");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("d.txt")
        );
        fs::remove_file(root.join("foot.txt")).expect("remove changed completion candidate");

        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &settings),
            EditOutcome::Updated
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("t.txt")
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat foot.txt");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn path_candidate_list_keeps_the_active_choice_visible() {
        let root = unique_test_dir("displayed-path-list");
        fs::create_dir_all(&root).unwrap();
        for number in 0..7 {
            fs::write(root.join(format!("file{number}")), "").unwrap();
        }
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat file".to_owned()),
            &settings,
        );
        editor.displayed_view(&settings);
        for _ in 0..6 {
            apply_input(&mut editor, EditorInput::Complete, &settings);
        }
        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some("6"));
        assert_eq!(view.candidates[view.candidate_index], "file6");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn right_arrow_accepts_active_path_cycle() {
        let root = unique_test_dir("cycle-accept");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::Complete, &settings);

        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat foot.txt");
        assert_eq!(editor.view(&settings).completion, None);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn right_arrow_accepts_a_path_at_a_word_boundary_without_replacing_later_arguments() {
        let root = unique_test_dir("visible-accept-before-tail");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("report.txt"), "").unwrap();
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat rep tail".into()),
            &settings,
        );
        set_cursor(&mut editor, "cat rep".len());
        assert_eq!(
            editor.view(&settings).completion.as_deref(),
            Some("ort.txt")
        );
        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat report.txt tail");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn right_arrow_accepts_visible_path_completion_without_tab() {
        let root = unique_test_dir("visible-accept");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

        assert_eq!(
            apply_input(&mut editor, EditorInput::MoveRight, &settings),
            EditOutcome::Updated
        );
        assert_eq!(editor.view(&settings).text, "cat food.txt");
        assert_eq!(editor.view(&settings).completion, None);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn typing_resets_active_path_cycle() {
        let root = unique_test_dir("cycle-reset");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );
        apply_input(&mut editor, EditorInput::Complete, &settings);
        apply_input(&mut editor, EditorInput::Insert("d".to_owned()), &settings);

        assert_eq!(editor.view(&settings).text, "cat food");
        assert_eq!(editor.view(&settings).completion.as_deref(), Some(".txt"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tab_cycle_skips_exact_file_match() {
        let root = unique_test_dir("cycle-exact");
        fs::create_dir_all(&root).expect("create temp dir");
        fs::write(root.join("foo"), "").expect("write temp file");
        fs::write(root.join("food.txt"), "").expect("write temp file");
        fs::write(root.join("foot.txt"), "").expect("write temp file");
        let settings = path_settings(root.clone());
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat foo".to_owned()),
            &settings,
        );

        assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("t.txt"));
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).completion.as_deref(), Some("d.txt"));

        let _ = fs::remove_dir_all(root);
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("commands41-{label}-{nonce}"))
    }
}
