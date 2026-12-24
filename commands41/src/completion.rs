pub(crate) mod path;

use std::collections::BTreeMap;
use std::sync::Arc;

use nucleo_matcher::Config as NucleoConfig;
use nucleo_matcher::Matcher;
use nucleo_matcher::Utf32Str;
use nucleo_matcher::pattern::AtomKind;
use nucleo_matcher::pattern::CaseMatching;
use nucleo_matcher::pattern::Normalization;
use nucleo_matcher::pattern::Pattern;

use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorSettings;
use crate::ShellSyntax;
use crate::TextBuffer;
use crate::history;
use crate::shell_words::CompletionWord;
use crate::shell_words::current_completion_word;
use crate::shell_words::first_command_word;
use crate::shell_words::first_shell_word;
use crate::shell_words::is_path_separator;
use crate::shell_words::shell_segment_words_before;

const MAX_COMPLETION_CANDIDATES: usize = 5;
const MAX_FUZZY_QUERY_BYTES: usize = 4 * 1024;
const MAX_FUZZY_WORK_PER_CANDIDATE: usize = 256 * 1024;
const MAX_FUZZY_WORK_PER_LOOKUP: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) enum CompletionOffer {
    Path(path::PathCompletionCycle),
    Ranked(CompletionMatches),
}

impl CompletionOffer {
    fn replacement(&self) -> Option<(usize, &CompletionCandidate)> {
        let Self::Ranked(matches) = self else {
            return None;
        };
        let candidate = matches.candidates.first()?;
        (!candidate.is_fuzzy()
            && (candidate.literal_executable
                || matches!(candidate.closing_quote, ClosingQuoteEdit::Replace(_))))
        .then_some((matches.replacement_start, candidate))
    }

    fn suffix(&self) -> Option<&str> {
        match self {
            Self::Ranked(matches) => matches
                .candidates
                .first()
                .filter(|candidate| !candidate.is_fuzzy())
                .and_then(|candidate| candidate.insertion_text().strip_prefix(&matches.query)),
            Self::Path(cycle) => cycle.current_suffix(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CompletionState {
    path_cycle: Option<path::PathCompletionCycle>,
    completion_selection: Option<CompletionSelection>,
    displayed_completion: Option<DisplayedCompletion>,
    completion_catalog: std::cell::RefCell<CommandCatalog>,
    completion_sources: CompletionSources,
}

impl CompletionState {
    pub(crate) fn update_checkpoint(
        &self,
        checkpoint: &mut Self,
    ) {
        checkpoint.path_cycle.clone_from(&self.path_cycle);
        checkpoint
            .completion_selection
            .clone_from(&self.completion_selection);
        match (
            &mut checkpoint.displayed_completion,
            &self.displayed_completion,
        ) {
            (Some(old), Some(current)) => {
                crate::copy_checkpoint_text(&mut old.buffer, &current.buffer);
                old.cursor = current.cursor;
                old.offer.clone_from(&current.offer);
            }
            (old, current) => old.clone_from(current),
        }
        checkpoint
            .completion_catalog
            .clone_from(&self.completion_catalog);
        checkpoint
            .completion_sources
            .clone_from(&self.completion_sources);
    }

    pub(crate) fn clear(&mut self) {
        self.path_cycle = None;
        self.completion_selection = None;
        self.displayed_completion = None;
    }

    pub(crate) fn invalidate_history(&mut self) {
        self.completion_selection = None;
        let offer = self
            .displayed_completion
            .as_ref()
            .and_then(|displayed| displayed.offer.as_ref());
        if !matches!(offer, Some(CompletionOffer::Path(_))) {
            self.displayed_completion = None;
        }
    }

    pub(crate) fn set_displayed(
        &mut self,
        line: &TextBuffer,
        offer: Option<CompletionOffer>,
    ) {
        self.displayed_completion = Some(DisplayedCompletion {
            buffer: line.text.clone(),
            cursor: line.cursor,
            offer,
        });
    }
}

pub(crate) enum CompletionEdit {
    Insert(String),
    Replace {
        range: std::ops::Range<usize>,
        text: String,
    },
}

pub(crate) enum CompletionAction {
    Edit(CompletionEdit),
    Outcome(EditOutcome),
}

#[derive(Debug, Clone)]
struct DisplayedCompletion {
    buffer: String,
    cursor: usize,
    offer: Option<CompletionOffer>,
}

pub(crate) fn discard_paths_for_other_request(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) {
    if editor
        .completion
        .path_cycle
        .as_ref()
        .is_some_and(|cycle| !cycle.matches_request(editor, settings))
    {
        editor.completion.path_cycle = None;
    }
}

pub(crate) fn completion_preview(
    editor: &CommandEditor,
    settings: &EditorSettings,
    offer: Option<&CompletionOffer>,
) -> Option<String> {
    if let Some(selection) = valid_completion_selection(editor, settings) {
        selection.current_suffix()
    } else if let Some(cycle) = valid_path_cycle(editor) {
        cycle.current_suffix().map(str::to_owned)
    } else {
        offer.and_then(CompletionOffer::suffix).map(str::to_owned)
    }
}

fn valid_path_cycle(editor: &CommandEditor) -> Option<&path::PathCompletionCycle> {
    editor
        .completion
        .path_cycle
        .as_ref()
        .filter(|cycle| cycle.matches_line(&editor.line.text, editor.line.cursor))
}

pub(crate) fn completion_candidate_view(
    editor: &CommandEditor,
    settings: &EditorSettings,
    offer: Option<&CompletionOffer>,
) -> (Vec<String>, usize) {
    if let Some(selection) = valid_completion_selection(editor, settings) {
        let candidates = selection
            .candidates
            .iter()
            .map(|candidate| candidate.text.clone())
            .collect::<Vec<_>>();
        let index = selection.index.min(candidates.len().saturating_sub(1));
        return (candidates, index);
    }

    let path_offer = match offer {
        Some(CompletionOffer::Path(cycle)) => Some(cycle),
        _ => None,
    };
    if let Some(cycle) = valid_path_cycle(editor).or(path_offer) {
        if cycle.candidates().len() <= 1 {
            return (Vec::new(), 0);
        }
        let start = cycle.index.saturating_sub(MAX_COMPLETION_CANDIDATES - 1);
        let candidates = cycle.candidates()[start..]
            .iter()
            .take(MAX_COMPLETION_CANDIDATES)
            .map(|candidate| cycle.completed_word(candidate))
            .collect();
        return (candidates, cycle.index - start);
    }

    let candidates = match offer {
        Some(CompletionOffer::Ranked(matches)) => visible_completion_candidates(matches.clone())
            .into_iter()
            .map(|candidate| candidate.text)
            .collect(),
        _ => Vec::new(),
    };
    (candidates, 0)
}

pub(crate) fn complete_current_prefix(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> CompletionAction {
    if let Some(edit) = accept_selected_completion_step(editor) {
        return CompletionAction::Edit(edit);
    }

    if let Some(cycle) = editor.completion.path_cycle.as_mut()
        && cycle.matches_line(&editor.line.text, editor.line.cursor)
        && cycle.advance()
    {
        return CompletionAction::Outcome(EditOutcome::Updated);
    }

    let Some(offer) = take_completion_offer(editor, settings) else {
        return CompletionAction::Outcome(
            if path::background_path_completion_pending(editor, settings) {
                EditOutcome::CompletionPending
            } else {
                EditOutcome::NoCompletion
            },
        );
    };
    let offer = match offer {
        CompletionOffer::Path(mut cycle) => {
            if cycle.advance() {
                editor.completion.path_cycle = Some(cycle);
                return CompletionAction::Outcome(EditOutcome::Updated);
            }
            CompletionOffer::Path(cycle)
        }
        offer => offer,
    };
    if let Some((start, candidate)) = offer.replacement() {
        return CompletionAction::Edit(replacement_edit(editor.line.cursor, start, candidate));
    }
    let Some(suffix) = offer.suffix() else {
        return CompletionAction::Outcome(EditOutcome::Ignored);
    };
    let suffix = if matches!(offer, CompletionOffer::Ranked(ref matches) if matches.history) {
        &suffix[..next_completion_step_end(suffix).unwrap_or(suffix.len())]
    } else {
        suffix
    };
    CompletionAction::Edit(CompletionEdit::Insert(suffix.to_owned()))
}

pub(crate) fn completion_offer(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionOffer> {
    if valid_completion_selection(editor, settings).is_some() || valid_path_cycle(editor).is_some()
    {
        return None;
    }
    let history = history_matches(editor, settings);
    if history
        .as_ref()
        .is_some_and(|matches| !matches.candidates[0].is_fuzzy())
    {
        return history.map(CompletionOffer::Ranked);
    }
    let (words, structured) = word_matches(editor, settings);
    if let Some(path) = path::path_completion_offer(editor, settings)
        && (words.is_none() || !structured || path.is_explicit())
    {
        return Some(CompletionOffer::Path(path));
    }
    if words
        .as_ref()
        .is_some_and(|matches| !matches.candidates[0].is_fuzzy())
    {
        return words.map(CompletionOffer::Ranked);
    }
    history.or(words).map(CompletionOffer::Ranked)
}

fn take_completion_offer(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionOffer> {
    if let Some(displayed) = editor.completion.displayed_completion.take()
        && displayed.cursor == editor.line.cursor
        && displayed.buffer == editor.line.text
    {
        return displayed.offer.filter(|offer| match offer {
            CompletionOffer::Path(cycle) => cycle.is_displayed_offer_current(editor, settings),
            CompletionOffer::Ranked(_) => true,
        });
    }
    completion_offer(editor, settings)
}

fn next_completion_step_end(text: &str) -> Option<usize> {
    let mut saw_segment_text = false;
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if saw_segment_text {
                break;
            }
        } else if is_path_separator(ch) {
            end = idx + ch.len_utf8();
            if saw_segment_text {
                return Some(end);
            }
            continue;
        } else {
            saw_segment_text = true;
        }
        end = idx + ch.len_utf8();
    }
    saw_segment_text.then_some(end)
}

fn history_matches(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionMatches> {
    let buffer = &editor.line.text;
    let cursor = editor.line.cursor;
    if cursor == buffer.len() && !buffer.is_empty() {
        let candidates = command_history_completion_candidates(editor, settings, buffer);
        if !candidates.is_empty() {
            return Some(CompletionMatches {
                history: true,
                replacement_start: 0,
                query: buffer.to_owned(),
                candidates,
            });
        }
    }
    None
}

fn word_matches(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> (Option<CompletionMatches>, bool) {
    let buffer = &editor.line.text;
    let cursor = editor.line.cursor;
    let Some(word) = current_completion_word(buffer, cursor, settings.syntax) else {
        return (None, false);
    };
    let (word_start, prefix) = (word.start, word.prefix);
    if prefix.is_empty() {
        return (None, false);
    }
    let segment = shell_segment_words_before(buffer, word_start, settings.syntax);
    let structured = if segment.redirect_target {
        None
    } else {
        structured_completion_candidates(settings, &segment.words)
    };
    let (candidates, structured) = if let Some(candidates) = structured {
        (
            prefix_completion_candidates(&word, settings, candidates),
            true,
        )
    } else if !segment.redirect_target && segment.words.is_empty() {
        let explicit_call = settings.syntax == ShellSyntax::PowerShell
            && buffer[..word_start]
                .trim_end_matches([' ', '\t'])
                .ends_with('&')
            && !buffer[..word_start]
                .trim_end_matches([' ', '\t'])
                .ends_with("&&");
        let mut candidates =
            command_word_completion_matches(editor, settings, prefix, explicit_call);
        if word.closing_quote.is_some() {
            candidates.retain_mut(|candidate| {
                if let Some(edit) = word_completion_quote_edit(&candidate.text, &word, settings) {
                    candidate.closing_quote = edit;
                    true
                } else {
                    false
                }
            });
        }
        (candidates, false)
    } else {
        (
            prefix_completion_candidates(
                &word,
                settings,
                settings.completion_words.iter().map(String::as_str),
            ),
            false,
        )
    };
    let matches = (!candidates.is_empty()).then_some(CompletionMatches {
        history: false,
        replacement_start: word_start,
        query: prefix.to_owned(),
        candidates,
    });
    (matches, structured)
}

fn word_completion_quote_edit(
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

fn command_history_completion_candidates(
    editor: &CommandEditor,
    settings: &EditorSettings,
    query: &str,
) -> Vec<CompletionCandidate> {
    let entries = history::commands(&editor.history, &settings.history_entries);
    let limit = settings.max_history.min(MAX_COMPLETION_CANDIDATES);
    let mut catalog = editor.completion.completion_catalog.borrow_mut();
    if let Some(previous) = &catalog.history
        && Arc::ptr_eq(&previous.entries, &entries)
        && previous.allow_multiline == settings.allow_multiline_history
        && previous.limit == limit
        && previous.query == query
    {
        return previous.matches.clone();
    }
    let required = if query.is_ascii() {
        history::ascii_mask(query)
    } else {
        0
    };
    let candidates = history::eligible_candidates(&entries, settings.allow_multiline_history)
        .filter(|entry| entry.characters & required == required)
        .map(|entry| CommandWord::authored(&entry.command));
    let matches = prefix_then_fuzzy_completion_candidates(
        &mut catalog.fuzzy,
        query,
        candidates,
        limit,
        |_| false,
    );
    catalog.history = Some(Arc::new(HistoryMatches {
        entries,
        allow_multiline: settings.allow_multiline_history,
        limit,
        query: query.to_owned(),
        matches: matches.clone(),
    }));
    matches
}

fn command_word_completion_matches(
    editor: &CommandEditor,
    settings: &EditorSettings,
    query: &str,
    explicit_call: bool,
) -> Vec<CompletionCandidate> {
    let entries = history::commands(&editor.history, &settings.history_entries);
    let mut catalog = editor.completion.completion_catalog.borrow_mut();
    let (words, scratch) = catalog.words(entries, settings);
    let mut candidates = prefix_then_fuzzy_completion_candidates(
        scratch,
        query,
        words,
        MAX_COMPLETION_CANDIDATES,
        |candidate| {
            if let Some(path) = settings.command_paths.get(candidate.text) {
                encode_executable_path(path, settings, explicit_call) != query
            } else {
                candidate.literal_executable
                    && encode_executable_name(candidate.text, settings) != query
            }
        },
    );
    for candidate in &mut candidates {
        if let Some(path) = settings.command_paths.get(&candidate.text) {
            candidate.text = encode_executable_path(path, settings, explicit_call);
            candidate.literal_executable = true;
        } else if candidate.literal_executable {
            candidate.text = encode_executable_name(&candidate.text, settings);
        }
    }
    candidates
}

fn command_words(
    entries: Arc<[history::Candidate]>,
    settings: &EditorSettings,
    sorted: &[usize],
) -> CombinedWords {
    let mut seen = std::collections::HashSet::new();
    let authored = history::eligible_candidates(&entries, settings.allow_multiline_history)
        .filter_map(|entry| first_command_word(&entry.command, settings.syntax))
        .chain(settings.completion_words.iter().map(String::as_str))
        .chain(
            settings
                .command_completions
                .iter()
                .map(|entry| entry.command.as_str()),
        )
        .filter(|&text| {
            !text.is_empty() && !crate::has_unsupported_shell_controls(text) && seen.insert(text)
        })
        .map(str::to_owned)
        .collect();
    let executables = sorted
        .iter()
        .copied()
        .filter(|&index| !seen.contains(settings.command_words[index].as_str()))
        .collect();
    CombinedWords {
        entries,
        completion_words: settings.completion_words.clone(),
        commands: settings.command_completions.clone(),
        allow_multiline_history: settings.allow_multiline_history,
        syntax: settings.syntax,
        authored,
        executables,
    }
}

fn encode_executable_path(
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

fn escape_powershell_single_quoted(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        escaped.push(ch);
        if crate::shell_lexer::powershell_single_quote(ch) {
            escaped.push(ch);
        }
    }
    escaped
}

fn encode_executable_name(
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

fn prefix_completion_candidates<'a>(
    word: &CompletionWord<'_>,
    settings: &EditorSettings,
    candidates: impl Iterator<Item = &'a str>,
) -> Vec<CompletionCandidate> {
    let mut seen = std::collections::HashSet::new();
    candidates
        .filter(|text| *text != word.prefix && text.starts_with(word.prefix))
        .filter(|text| !crate::has_unsupported_shell_controls(text))
        .filter_map(|text| Some((text, word_completion_quote_edit(text, word, settings)?)))
        .filter(|&(text, _)| seen.insert(text))
        .take(MAX_COMPLETION_CANDIDATES)
        .map(|(text, closing_quote)| CompletionCandidate {
            text: text.to_owned(),
            kind: CompletionCandidateKind::Prefix,
            literal_executable: false,
            closing_quote,
        })
        .collect()
}

fn prefix_then_fuzzy_completion_candidates<'a>(
    scratch: &mut FuzzyScratch,
    query: &str,
    candidates: impl Iterator<Item = CommandWord<'a>> + Clone,
    limit: usize,
    keep_exact: impl Fn(CommandWord<'a>) -> bool,
) -> Vec<CompletionCandidate> {
    let mut out = candidates
        .clone()
        .filter(|candidate| {
            candidate.text.starts_with(query) && (candidate.text != query || keep_exact(*candidate))
        })
        .take(limit)
        .map(|candidate| candidate.into_candidate(CompletionCandidateKind::Prefix))
        .collect::<Vec<_>>();
    let missing = limit - out.len();
    if missing != 0 {
        out.extend(fuzzy_completion_candidates(
            scratch, query, candidates, missing,
        ));
    }
    out
}

fn fuzzy_completion_candidates<'a>(
    scratch: &mut FuzzyScratch,
    query: &str,
    candidates: impl Iterator<Item = CommandWord<'a>>,
    limit: usize,
) -> Vec<CompletionCandidate> {
    if query.is_empty() || query.len() > MAX_FUZZY_QUERY_BYTES {
        return Vec::new();
    }

    // The scorer can visit the candidate once per query term and also do
    // work proportional to each term's length. Use the byte lengths as a
    // conservative work estimate before converting or scoring text.
    let max_candidate_bytes = MAX_FUZZY_WORK_PER_CANDIDATE / query.len();
    let pattern = Pattern::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let FuzzyScratch { matcher, utf32_buf } = scratch;
    let mut remaining_work = MAX_FUZZY_WORK_PER_LOOKUP;
    let mut matches = Vec::new();
    for candidate in candidates {
        let text = candidate.text;
        if text.len() > max_candidate_bytes || text.starts_with(query) {
            continue;
        }
        let work = text.len() * query.len();
        if work > remaining_work {
            break;
        }
        remaining_work -= work;
        let matcher = matcher.get_or_insert_with(fuzzy_completion_matcher);
        if let Some(score) = pattern.score(Utf32Str::new(text, utf32_buf), matcher) {
            matches.push(ScoredCompletionCandidate { candidate, score });
        }
    }
    if matches.len() > limit {
        matches.select_nth_unstable_by(limit, fuzzy_completion_match_order);
        matches.truncate(limit);
    }
    matches.sort_unstable_by(fuzzy_completion_match_order);
    matches
        .into_iter()
        .map(|matched| {
            matched
                .candidate
                .into_candidate(CompletionCandidateKind::Fuzzy)
        })
        .collect()
}

fn fuzzy_completion_matcher() -> Matcher {
    let mut config = NucleoConfig::DEFAULT;
    config.prefer_prefix = true;
    Matcher::new(config)
}

fn fuzzy_completion_match_order(
    left: &ScoredCompletionCandidate<'_>,
    right: &ScoredCompletionCandidate<'_>,
) -> std::cmp::Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| left.candidate.text.cmp(right.candidate.text))
}

fn visible_completion_candidates(matches: CompletionMatches) -> Vec<CompletionCandidate> {
    let candidates = dedupe_completion_candidates(matches.candidates);
    if candidates.len() == 1
        && !candidates[0].is_fuzzy()
        && !matches!(candidates[0].closing_quote, ClosingQuoteEdit::Replace(_))
        && candidates[0].text.starts_with(&matches.query)
    {
        return Vec::new();
    }
    candidates
        .into_iter()
        .take(MAX_COMPLETION_CANDIDATES)
        .collect()
}

fn dedupe_completion_candidates(
    mut candidates: Vec<CompletionCandidate>
) -> Vec<CompletionCandidate> {
    let mut seen = std::collections::HashSet::new();
    candidates
        .retain(|candidate| !candidate.text.is_empty() && seen.insert(candidate.text.clone()));
    candidates
}

#[derive(Debug, Default)]
struct FuzzyScratch {
    matcher: Option<Matcher>,
    utf32_buf: Vec<char>,
}

impl Clone for FuzzyScratch {
    fn clone(&self) -> Self {
        Self::default()
    }

    fn clone_from(
        &mut self,
        _source: &Self,
    ) {
        // A checkpoint can keep its own workspace; it has no effect on scores.
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CommandCatalog {
    fuzzy: FuzzyScratch,
    history: Option<Arc<HistoryMatches>>,
    source: Arc<[String]>,
    sorted: Arc<[usize]>,
    combined: Option<Arc<CombinedWords>>,
}

#[derive(Debug)]
struct HistoryMatches {
    entries: Arc<[history::Candidate]>,
    allow_multiline: bool,
    limit: usize,
    query: String,
    matches: Vec<CompletionCandidate>,
}

#[derive(Debug)]
struct CombinedWords {
    entries: Arc<[history::Candidate]>,
    completion_words: Arc<[String]>,
    commands: Arc<[crate::CommandCompletion]>,
    allow_multiline_history: bool,
    syntax: crate::ShellSyntax,
    authored: Vec<String>,
    executables: Vec<usize>,
}

impl CombinedWords {
    fn matches(
        &self,
        entries: &Arc<[history::Candidate]>,
        settings: &EditorSettings,
    ) -> bool {
        Arc::ptr_eq(&self.entries, entries)
            && self.allow_multiline_history == settings.allow_multiline_history
            && self.syntax == settings.syntax
            && Arc::ptr_eq(&self.completion_words, &settings.completion_words)
            && Arc::ptr_eq(&self.commands, &settings.command_completions)
    }
}

impl CommandCatalog {
    fn words(
        &mut self,
        entries: Arc<[history::Candidate]>,
        settings: &EditorSettings,
    ) -> (
        impl Iterator<Item = CommandWord<'_>> + Clone,
        &mut FuzzyScratch,
    ) {
        // Keep indices into the immutable source so history changes never copy
        // or re-sort the executable names.
        if !Arc::ptr_eq(&self.source, &settings.command_words) {
            self.source = settings.command_words.clone();
            let mut sorted: Vec<_> = (0..self.source.len())
                .filter(|&index| {
                    let name = &self.source[index];
                    !name.is_empty() && !name.chars().any(char::is_control)
                })
                .collect();
            sorted.sort_unstable_by_key(|&index| {
                let name = &self.source[index];
                (name.len(), name)
            });
            sorted.dedup_by_key(|index| &self.source[*index]);
            self.sorted = sorted.into();
            self.combined = None;
        }
        if self
            .combined
            .as_ref()
            .is_some_and(|words| !words.matches(&entries, settings))
        {
            self.combined = None;
        }
        let words = self
            .combined
            .get_or_insert_with(|| Arc::new(command_words(entries, settings, &self.sorted)));
        let source = &self.source;
        let candidates = words
            .authored
            .iter()
            .map(|text| CommandWord::authored(text))
            .chain(words.executables.iter().map(|&index| CommandWord {
                text: &source[index],
                literal_executable: true,
            }));
        (candidates, &mut self.fuzzy)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CompletionSources {
    words: Arc<[String]>,
    commands: Arc<[crate::CommandCompletion]>,
    executable_names: Arc<[String]>,
    executable_paths: Arc<BTreeMap<String, String>>,
    allow_multiline_history: bool,
    syntax: crate::ShellSyntax,
}

impl From<&EditorSettings> for CompletionSources {
    fn from(settings: &EditorSettings) -> Self {
        Self {
            words: settings.completion_words.clone(),
            commands: settings.command_completions.clone(),
            executable_names: settings.command_words.clone(),
            executable_paths: settings.command_paths.clone(),
            allow_multiline_history: settings.allow_multiline_history,
            syntax: settings.syntax,
        }
    }
}

fn arc_eq<T: ?Sized + PartialEq>(
    a: &Arc<T>,
    b: &Arc<T>,
) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

impl CompletionSources {
    fn matches_configured_words(
        &self,
        settings: &EditorSettings,
    ) -> bool {
        arc_eq(&self.words, &settings.completion_words)
            && arc_eq(&self.commands, &settings.command_completions)
    }

    fn matches_ranked_words(
        &self,
        settings: &EditorSettings,
    ) -> bool {
        self.syntax == settings.syntax
            && arc_eq(&self.executable_names, &settings.command_words)
            && arc_eq(&self.executable_paths, &settings.command_paths)
            && self.matches_configured_words(settings)
    }
}

pub(crate) fn sync_completion_sources(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) {
    let previous = &editor.completion.completion_sources;
    let history_policy_changed =
        previous.allow_multiline_history != settings.allow_multiline_history;
    let configured_words_changed = !previous.matches_configured_words(settings);
    if history_policy_changed {
        editor.completion.clear();
    } else if configured_words_changed {
        // A full command from history does not depend on word lookup or shell
        // escaping. Keep the one the user saw, even if history also changed.
        editor.completion.path_cycle = None;
        editor
            .completion
            .completion_selection
            .take_if(|selection| !selection.history);
        editor.completion.displayed_completion.take_if(|displayed| {
            !matches!(&displayed.offer, Some(CompletionOffer::Ranked(matches)) if matches.history)
        });
    }
    // Input can arrive after a catalog refresh but before the next display.
    // Keep the source snapshot for the offer or selection still on screen.
    if history_policy_changed
        || configured_words_changed
        || (editor.completion.displayed_completion.is_none()
            && editor.completion.completion_selection.is_none())
    {
        editor.completion.completion_sources = CompletionSources::from(settings);
    }
    discard_paths_for_other_request(editor, settings);
}

pub(crate) fn refresh_completion_display(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) {
    sync_completion_sources(editor, settings);
    if valid_completion_selection(editor, settings).is_none() {
        editor.completion.completion_selection = None;
    }
    editor.completion.completion_sources = CompletionSources::from(settings);
}

fn structured_completion_candidates<'a>(
    settings: &'a EditorSettings,
    words: &[String],
) -> Option<impl Iterator<Item = &'a str> + use<'a>> {
    let command = words.first()?.as_str();
    let command = if settings.syntax == crate::ShellSyntax::Nushell {
        command.strip_prefix('^').unwrap_or(command)
    } else {
        command
    };
    let completion = settings.command_completions.iter().find(|completion| {
        completion.command == command
            || settings
                .command_paths
                .get(&completion.command)
                .map(String::as_str)
                == Some(command)
    })?;

    let (subcommands, arguments) = if let Some(name) = words.get(1) {
        let subcommand = completion
            .subcommands
            .iter()
            .find(|subcommand| &subcommand.name == name)?;
        (&[][..], subcommand.arguments.as_slice())
    } else {
        (completion.subcommands.as_slice(), &[][..])
    };
    Some(
        subcommands
            .iter()
            .map(|subcommand| subcommand.name.as_str())
            .chain(arguments.iter().map(String::as_str)),
    )
}

#[derive(Debug, Clone)]
pub(crate) struct CompletionMatches {
    history: bool,
    replacement_start: usize,
    query: String,
    candidates: Vec<CompletionCandidate>,
}

#[derive(Debug, Clone)]
struct CompletionCandidate {
    text: String,
    kind: CompletionCandidateKind,
    literal_executable: bool,
    closing_quote: ClosingQuoteEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosingQuoteEdit {
    Keep,
    Reuse(usize),
    Replace(usize),
}

impl ClosingQuoteEdit {
    fn insertion_text(
        self,
        text: &str,
    ) -> &str {
        match self {
            Self::Reuse(bytes) => &text[..text.len() - bytes],
            _ => text,
        }
    }
}

impl CompletionCandidate {
    fn insertion_text(&self) -> &str {
        self.closing_quote.insertion_text(&self.text)
    }

    fn is_fuzzy(&self) -> bool {
        self.kind == CompletionCandidateKind::Fuzzy
    }
}

#[derive(Debug, Clone, Copy)]
struct CommandWord<'a> {
    text: &'a str,
    literal_executable: bool,
}

impl<'a> CommandWord<'a> {
    fn authored(text: &'a str) -> Self {
        Self {
            text,
            literal_executable: false,
        }
    }

    fn into_candidate(
        self,
        kind: CompletionCandidateKind,
    ) -> CompletionCandidate {
        CompletionCandidate {
            text: self.text.to_owned(),
            kind,
            literal_executable: self.literal_executable,
            closing_quote: ClosingQuoteEdit::Keep,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionCandidateKind {
    Prefix,
    Fuzzy,
}

#[derive(Debug)]
struct ScoredCompletionCandidate<'a> {
    candidate: CommandWord<'a>,
    score: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionDirection {
    Previous,
    Next,
}

#[derive(Debug, Clone)]
pub(crate) struct CompletionSelection {
    base: String,
    cursor: usize,
    replacement_start: usize,
    query: String,
    history: bool,
    candidates: Vec<CompletionCandidate>,
    index: usize,
}

impl CompletionSelection {
    fn current_suffix(&self) -> Option<String> {
        let candidate = self.candidates.get(self.index)?;
        if candidate.is_fuzzy() {
            return None;
        }
        candidate
            .insertion_text()
            .strip_prefix(&self.query)
            .map(str::to_owned)
    }

    fn current_candidate(&self) -> Option<&CompletionCandidate> {
        self.candidates.get(self.index)
    }
}

fn valid_completion_selection<'a>(
    editor: &'a CommandEditor,
    settings: &EditorSettings,
) -> Option<&'a CompletionSelection> {
    let selection = editor.completion.completion_selection.as_ref()?;
    if selection.cursor == editor.line.cursor
        && selection.base == editor.line.text
        && editor.completion.completion_sources.allow_multiline_history
            == settings.allow_multiline_history
        && (selection.history
            || editor
                .completion
                .completion_sources
                .matches_ranked_words(settings))
    {
        Some(selection)
    } else {
        None
    }
}

pub(crate) fn cycle_completion_selection(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
    direction: CompletionDirection,
) -> Option<EditOutcome> {
    let browsing_history = history::is_navigating(&editor.history);
    if !browsing_history
        && let Some(cycle) = editor.completion.path_cycle.as_mut()
        && cycle.matches_line(&editor.line.text, editor.line.cursor)
    {
        return cycle.step(direction).then_some(EditOutcome::Updated);
    }
    let selection = if let Some(selection) = editor.completion.completion_selection.as_mut()
        && selection.cursor == editor.line.cursor
        && selection.base == editor.line.text
    {
        if browsing_history {
            // Keep both history directions reachable from a recalled line.
            let next = match direction {
                CompletionDirection::Previous => selection.index.checked_sub(1),
                CompletionDirection::Next => Some(selection.index + 1),
            };
            if let Some(next) = next.filter(|next| *next < selection.candidates.len()) {
                selection.index = next;
                return Some(EditOutcome::Updated);
            }
            editor.completion.completion_selection = None;
            return None;
        }
        selection
    } else {
        let offer = take_completion_offer(editor, settings)?;
        let matches = match offer {
            CompletionOffer::Path(_) if browsing_history => return None,
            CompletionOffer::Path(mut cycle) => {
                return cycle.step(direction).then(|| {
                    editor.completion.path_cycle = Some(cycle);
                    EditOutcome::Updated
                });
            }
            CompletionOffer::Ranked(matches) => matches,
        };
        let candidates = visible_completion_candidates(matches.clone());
        // Keep history navigation over offers that can already be accepted
        // without first selecting a candidate.
        if candidates.is_empty()
            || (browsing_history && !candidates.iter().any(CompletionCandidate::is_fuzzy))
        {
            return None;
        }
        let index = if browsing_history && matches!(direction, CompletionDirection::Previous) {
            candidates.len() - 1
        } else {
            0
        };
        editor.completion.path_cycle = None;
        editor.completion.completion_selection = Some(CompletionSelection {
            base: editor.line.text.clone(),
            cursor: editor.line.cursor,
            replacement_start: matches.replacement_start,
            query: matches.query,
            history: matches.history,
            candidates,
            index,
        });
        if browsing_history {
            return Some(EditOutcome::Updated);
        }
        editor
            .completion
            .completion_selection
            .as_mut()
            .expect("selection set")
    };

    selection.index = match direction {
        CompletionDirection::Previous => {
            (selection.index + selection.candidates.len() - 1) % selection.candidates.len()
        }
        CompletionDirection::Next => (selection.index + 1) % selection.candidates.len(),
    };
    Some(EditOutcome::Updated)
}

pub(crate) fn accept_selected_completion(editor: &mut CommandEditor) -> Option<CompletionEdit> {
    let selection = take_current_selection(editor)?;
    Some(replacement_edit(
        editor.line.cursor,
        selection.replacement_start,
        selection.current_candidate()?,
    ))
}

fn take_current_selection(editor: &mut CommandEditor) -> Option<CompletionSelection> {
    editor
        .completion
        .completion_selection
        .take()
        .filter(|selection| {
            selection.cursor == editor.line.cursor && selection.base == editor.line.text
        })
}

fn accept_selected_completion_step(editor: &mut CommandEditor) -> Option<CompletionEdit> {
    let selection = take_current_selection(editor)?;
    if selection.history
        && let Some(mut suffix) = selection.current_suffix()
        && let Some(end) = next_completion_step_end(&suffix)
    {
        suffix.truncate(end);
        return Some(CompletionEdit::Insert(suffix));
    }
    Some(replacement_edit(
        editor.line.cursor,
        selection.replacement_start,
        selection.current_candidate()?,
    ))
}

fn replacement_edit(
    cursor: usize,
    start: usize,
    candidate: &CompletionCandidate,
) -> CompletionEdit {
    let end = cursor
        + match candidate.closing_quote {
            ClosingQuoteEdit::Replace(bytes) => bytes,
            _ => 0,
        };
    CompletionEdit::Replace {
        range: start..end,
        text: candidate.insertion_text().to_owned(),
    }
}

pub(crate) fn accept_path_cycle(editor: &mut CommandEditor) -> Option<CompletionEdit> {
    let cycle = editor.completion.path_cycle.take()?;
    editor.completion.completion_selection = None;
    if !cycle.matches_line(&editor.line.text, editor.line.cursor) {
        return None;
    }
    Some(CompletionEdit::Insert(cycle.current_suffix()?.to_owned()))
}

pub(crate) fn accept_displayed_completion(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionEdit> {
    let offer = take_completion_offer(editor, settings)?;
    if let Some((start, candidate)) = offer.replacement() {
        return Some(replacement_edit(editor.line.cursor, start, candidate));
    }
    Some(CompletionEdit::Insert(offer.suffix()?.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::CommandCompletion;
    use crate::CommandEditor;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::HistoryEntry;
    use crate::ShellSyntax;
    use crate::SubcommandCompletion;
    use crate::apply_input;
    use crate::set_cursor;
    use crate::test_support::command_settings;

    #[test]
    fn configured_commands_exclude_controls_before_prefix_and_fuzzy_ranking() {
        let settings = EditorSettings {
            completion_words: ["zup\x7f".into(), "z-up\u{0085}".into(), "z-up".into()].into(),
            command_completions: [
                CommandCompletion {
                    command: "zup\x1b".into(),
                    subcommands: vec![],
                },
                CommandCompletion {
                    command: "zupp".into(),
                    subcommands: vec![],
                },
            ]
            .into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("zup".into()), &settings);
        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some("p"));
        assert_eq!(view.candidates, ["zupp", "z-up"]);
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "zupp");
    }

    #[test]
    fn configured_word_completion_limits_only_unique_eligible_matches() {
        let candidates = [
            "'pre",
            "'pre'",
            "'pre' invalid",
            "'pre-one",
            "'pre-one",
            "'pre\x1b",
            "'pre-two",
            "'pre-three",
            "'pre-four",
            "'pre-five",
            "'pre_six",
        ];
        let settings = EditorSettings {
            completion_words: candidates.map(str::to_owned).into(),
            command_completions: [
                CommandCompletion {
                    command: "tool".into(),
                    subcommands: vec![SubcommandCompletion {
                        name: "run".into(),
                        arguments: candidates.map(str::to_owned).into(),
                    }],
                },
                CommandCompletion {
                    command: "tasks".into(),
                    subcommands: candidates
                        .map(|name| SubcommandCompletion {
                            name: name.into(),
                            arguments: vec![],
                        })
                        .into(),
                },
            ]
            .into(),
            ..Default::default()
        };
        for start in ["echo ", "echo > ", "tool run ", "tasks "] {
            let mut editor = CommandEditor::new();
            apply_input(
                &mut editor,
                EditorInput::Insert(format!("{start}'pre'")),
                &settings,
            );
            set_cursor(&mut editor, start.len() + "'pre".len());
            let view = editor.displayed_view(&settings);
            assert_eq!(view.completion.as_deref(), Some("-one"), "{start}");
            assert_eq!(
                view.candidates,
                [
                    "'pre-one",
                    "'pre-two",
                    "'pre-three",
                    "'pre-four",
                    "'pre-five"
                ],
                "{start}"
            );
            apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(editor.view(&settings).text, format!("{start}'pre-one'"));
        }
    }

    #[test]
    fn history_filter_preserves_full_ranking_across_edits_and_source_changes() {
        let mut settings = EditorSettings {
            history_entries: [
                "cargo test",
                "CARGO TEST",
                "cargo\ttest",
                "cat tree",
                "checkout",
                "ct prefix",
                "ct",
                "caf\u{e9} test",
                "cafe\u{301} test",
                "git checkout",
                "module-39",
                "module-93",
            ]
            .map(HistoryEntry::external)
            .into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        let check = |editor: &CommandEditor, settings: &EditorSettings, query| {
            let entries = super::history::commands(&editor.history, &settings.history_entries);
            let all =
                super::history::eligible_candidates(&entries, settings.allow_multiline_history)
                    .map(|entry| super::CommandWord::authored(&entry.command));
            let expected = super::prefix_then_fuzzy_completion_candidates(
                &mut super::FuzzyScratch::default(),
                query,
                all,
                settings.max_history.min(super::MAX_COMPLETION_CANDIDATES),
                |_| false,
            );
            let ranked = |items: Vec<super::CompletionCandidate>| {
                items
                    .into_iter()
                    .map(|item| (item.is_fuzzy(), item.text))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                ranked(super::command_history_completion_candidates(
                    editor, settings, query
                )),
                ranked(expected),
                "{query}"
            );
        };
        for query in [
            "ct", "ct", "cte", "ct", "c t", "cet", "c\u{e9}t", "xyz", "m39", "m90", "ct",
        ] {
            check(&editor, &settings, query);
        }
        settings.allow_multiline_history = false;
        check(&editor, &settings, "ct");
        settings.max_history = 1;
        check(&editor, &settings, "ct");
        settings.history_entries = [HistoryEntry::external("cut")].into();
        check(&editor, &settings, "ct");
        super::history::push(&mut editor.history, "ct local", 1);
        check(&editor, &settings, "ct");
    }

    fn command_names(
        editor: &CommandEditor,
        settings: &EditorSettings,
    ) -> Vec<String> {
        super::command_word_completion_matches(editor, settings, "zz", false)
            .into_iter()
            .map(|candidate| candidate.text)
            .collect()
    }

    #[test]
    fn equivalent_config_reload_preserves_the_displayed_history_offer() {
        let settings = |command: &str| EditorSettings {
            completion_words: ["other".into()].into(),
            command_completions: [CommandCompletion {
                command: "tool".into(),
                subcommands: vec![],
            }]
            .into(),
            history_entries: [HistoryEntry::external(command)].into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        let original = settings("cargo test");
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &original);
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some("test")
        );
        let updated = settings("cargo check");
        apply_input(&mut editor, EditorInput::MoveRight, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test");
    }

    #[test]
    fn changing_ranked_word_sources_replaces_displayed_and_selected_candidates() {
        let settings = || {
            let mut settings = command_settings(&["zz alpha", "zz bravo"]);
            settings.command_paths = Arc::new([("zz alpha".into(), "/old path".into())].into());
            settings
        };
        type ChangeSettings = fn(&mut EditorSettings);
        let cases: [(ChangeSettings, [&str; 2]); 4] = [
            (
                |settings| {
                    Arc::make_mut(&mut settings.command_paths)
                        .insert("zz alpha".into(), "/new path".into());
                },
                [r"\/new\ path", r"zz\ bravo"],
            ),
            (
                |settings| {
                    settings.command_words = ["zz charlie".into(), "zz delta".into()].into();
                },
                [r"zz\ delta", r"zz\ charlie"],
            ),
            (
                |settings| settings.syntax = ShellSyntax::PowerShell,
                ["& '/old path'", "zz` bravo"],
            ),
            (
                |settings| settings.syntax = ShellSyntax::Nushell,
                [r#"^"/old path""#, r#"^"zz bravo""#],
            ),
        ];

        for (change, expected) in cases {
            for select in [false, true] {
                let original = settings();
                let mut updated = original.clone();
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
                assert_eq!(
                    editor.displayed_view(&original).candidates,
                    [r"\/old\ path", r"zz\ bravo"]
                );
                if select {
                    apply_input(&mut editor, EditorInput::HistoryNext, &original);
                    assert_eq!(editor.displayed_view(&original).candidate_index, 1);
                }

                change(&mut updated);
                assert_eq!(
                    apply_input(&mut editor, EditorInput::Insert(String::new()), &updated),
                    crate::EditOutcome::Ignored
                );
                let preview = editor.view(&updated);
                assert_eq!(preview.candidates, expected);
                assert_eq!(preview.candidate_index, 0);
                let view = editor.displayed_view(&updated);
                assert_eq!(view.candidates, expected);
                assert_eq!(view.candidate_index, 0);
                apply_input(&mut editor, EditorInput::Complete, &updated);
                assert_eq!(editor.view(&updated).text, expected[0]);
            }
        }
    }

    #[test]
    fn equivalent_executable_catalogs_keep_the_selected_candidate() {
        let settings = || {
            let mut settings = command_settings(&["zz alpha", "zz bravo"]);
            settings.command_paths = Arc::new([("zz bravo".into(), "/tools/bravo".into())].into());
            settings
        };
        let mut editor = CommandEditor::new();
        let original = settings();
        apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
        apply_input(&mut editor, EditorInput::HistoryNext, &original);
        assert_eq!(editor.displayed_view(&original).candidate_index, 1);

        let equivalent = settings();
        assert_eq!(editor.view(&equivalent).candidate_index, 1);
        assert_eq!(editor.displayed_view(&equivalent).candidate_index, 1);
        apply_input(&mut editor, EditorInput::Complete, &equivalent);
        assert_eq!(editor.view(&equivalent).text, r"\/tools\/bravo");
    }

    #[test]
    fn an_executable_catalog_refresh_does_not_accept_an_unseen_offer() {
        let mut editor = CommandEditor::new();
        let original = command_settings(&[]);
        apply_input(&mut editor, EditorInput::Insert("zz".into()), &original);
        let view = editor.displayed_view(&original);
        assert!(view.completion.is_none());
        assert!(view.candidates.is_empty());

        let updated = command_settings(&["zzz"]);
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &updated),
            crate::EditOutcome::NoCompletion
        );
        assert_eq!(editor.view(&updated).text, "zz");
    }

    #[test]
    fn changed_word_sources_keep_the_displayed_history_offer() {
        let mut original = command_settings(&["cargo-one"]);
        original.history_entries = [HistoryEntry::external("cargo test")].into();
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &original);
        assert_eq!(
            editor.displayed_view(&original).completion.as_deref(),
            Some("test")
        );

        let mut updated = command_settings(&["cargo-two"]);
        updated.command_paths = Arc::new([("cargo".into(), "/new cargo".into())].into());
        updated.syntax = ShellSyntax::PowerShell;
        updated.history_entries = [HistoryEntry::external("cargo check")].into();
        apply_input(&mut editor, EditorInput::MoveRight, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test");
    }

    #[test]
    fn replacing_a_nested_argument_discards_the_previous_offer() {
        let mut settings = EditorSettings {
            command_completions: [CommandCompletion {
                command: "cargo".into(),
                subcommands: vec![SubcommandCompletion {
                    name: "test".into(),
                    arguments: vec!["--lib".into()],
                }],
            }]
            .into(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo test --".into()),
            &settings,
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("lib")
        );
        Arc::make_mut(&mut settings.command_completions)[0].subcommands[0].arguments[0] =
            "--doc".into();
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cargo test --doc");
    }

    #[test]
    fn combined_catalog_reuses_ordered_words_until_command_sources_change() {
        let editor = CommandEditor::new();
        let mut settings = command_settings(&["zzb", "zza", "zza", "zz tool", "zz\nbad"]);
        settings.history_entries = [HistoryEntry::external("zzhistory arg")].into();
        settings.completion_words = ["zzhistory".into(), "zz tool".into()].into();
        settings.command_completions = [CommandCompletion {
            command: "zzstructured".into(),
            subcommands: vec![],
        }]
        .into();
        assert_eq!(
            command_names(&editor, &settings),
            ["zzhistory", "zz tool", "zzstructured", "zza", "zzb"]
        );
        let cached = editor
            .completion
            .completion_catalog
            .borrow()
            .combined
            .clone()
            .unwrap();
        let matches = super::command_word_completion_matches(&editor, &settings, "zzs", false);
        assert_eq!(matches[0].text, "zzstructured");
        assert!(std::sync::Arc::ptr_eq(
            &cached,
            editor
                .completion
                .completion_catalog
                .borrow()
                .combined
                .as_ref()
                .unwrap()
        ));

        Arc::make_mut(&mut settings.completion_words)[1] = "zzother".into();
        assert_eq!(command_names(&editor, &settings)[1], "zzother");
        Arc::make_mut(&mut settings.command_completions)[0].command = "zzchanged".into();
        assert_eq!(command_names(&editor, &settings)[2], "zzchanged");
        settings.command_words = vec!["zz tool".into(), "zzc".into()].into();
        assert_eq!(
            command_names(&editor, &settings),
            ["zzhistory", "zzother", "zzchanged", "zzc", r"zz\ tool"]
        );
    }

    #[test]
    fn combined_catalog_tracks_history_replacement_and_shell_parsing() {
        let mut editor = CommandEditor::new();
        let mut settings = EditorSettings {
            history_entries: [HistoryEntry::external("zzold arg")].into(),
            ..EditorSettings::default()
        };
        assert_eq!(command_names(&editor, &settings), ["zzold"]);
        Arc::make_mut(&mut settings.history_entries)[0] = HistoryEntry::external("X=1 zznew\narg");
        assert_eq!(command_names(&editor, &settings), ["zznew"]);
        settings.allow_multiline_history = false;
        assert!(command_names(&editor, &settings).is_empty());
        settings.allow_multiline_history = true;
        assert_eq!(command_names(&editor, &settings), ["zznew"]);
        settings.syntax = ShellSyntax::Nushell;
        assert!(command_names(&editor, &settings).is_empty());
        settings.syntax = ShellSyntax::Posix;
        assert_eq!(command_names(&editor, &settings), ["zznew"]);
        settings.syntax = ShellSyntax::PowerShell;
        assert!(command_names(&editor, &settings).is_empty());
        editor.record_submission("zzlocal arg", 1);
        assert_eq!(command_names(&editor, &settings), ["zzlocal"]);
        editor.record_submission("zzlater arg", 1);
        assert_eq!(command_names(&editor, &settings), ["zzlater"]);
    }

    #[test]
    fn quoted_history_word_completion_preserves_the_existing_closing_quote() {
        for select_candidate in [false, true] {
            let mut entries = vec![HistoryEntry::external("'custom command' --help")];
            if select_candidate {
                entries.push(HistoryEntry::external("'custard' --help"));
            }
            let settings = EditorSettings {
                history_entries: entries.into(),
                ..EditorSettings::default()
            };
            for input in [EditorInput::Complete, EditorInput::MoveRight] {
                let mut editor = CommandEditor::new();
                apply_input(
                    &mut editor,
                    EditorInput::Insert("echo ok; 'cust'".into()),
                    &settings,
                );
                set_cursor(&mut editor, "echo ok; 'cust".len());
                if select_candidate {
                    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
                    let view = editor.view(&settings);
                    assert_eq!(view.candidates[view.candidate_index], "'custom command'");
                }
                let preview = editor.displayed_view(&settings);
                apply_input(&mut editor, input, &settings);
                assert_eq!(editor.view(&settings).text, "echo ok; 'custom command'");
                assert_eq!(preview.completion.as_deref(), Some("om command"));
            }
        }
    }

    #[test]
    fn quoted_history_word_completion_replaces_a_quote_before_the_unquoted_tail() {
        let settings = EditorSettings {
            history_entries: [HistoryEntry::external(r#""$HOME"/bin/tool --help"#)].into(),
            ..EditorSettings::default()
        };
        for input in [EditorInput::Complete, EditorInput::MoveRight] {
            for select_candidate in [false, true] {
                let mut editor = CommandEditor::new();
                apply_input(
                    &mut editor,
                    EditorInput::Insert(r#"echo ok; "$H" arg"#.into()),
                    &settings,
                );
                set_cursor(&mut editor, r#"echo ok; "$H"#.len());
                if select_candidate {
                    apply_input(&mut editor, EditorInput::HistoryNext, &settings);
                }
                let view = editor.displayed_view(&settings);
                assert_eq!(view.candidates, [r#""$HOME"/bin/tool"#]);
                apply_input(&mut editor, input.clone(), &settings);
                let view = editor.view(&settings);
                assert_eq!(view.text, r#"echo ok; "$HOME"/bin/tool arg"#);
                assert_eq!(view.cursor, r#"echo ok; "$HOME"/bin/tool"#.len());
            }
        }
    }

    #[test]
    fn shell_comments_do_not_affect_completion_on_the_next_line() {
        let mut settings = command_settings(&["cargo"]);
        for syntax in [ShellSyntax::Posix, ShellSyntax::Fish] {
            settings.syntax = syntax;
            for comment in [
                "# don't forget",
                "echo x # don't forget",
                "echo x;# don't forget",
                "echo x \\\n# don't forget",
                "# don't forget \\",
            ] {
                let mut editor = CommandEditor::new();
                let text = format!("{comment}\ncar");
                apply_input(&mut editor, EditorInput::Insert(text), &settings);
                assert_eq!(
                    editor.displayed_view(&settings).completion.as_deref(),
                    Some("go"),
                    "{syntax:?}: {comment}"
                );
                apply_input(&mut editor, EditorInput::Complete, &settings);
                assert_eq!(editor.view(&settings).text, format!("{comment}\ncargo"));
            }

            for text in ["# car", "echo x # car", "echo x \\\n# car"] {
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(text.into()), &settings);
                assert!(editor.displayed_view(&settings).completion.is_none());
            }
        }
    }

    #[test]
    fn history_completes_command_words_after_leading_assignments_and_redirections() {
        for (command, prefix, expected) in [
            ("RUST_LOG=debug mytool test", "myt", "mytool"),
            ("RUSTFLAGS+=-g mytool test", "myt", "mytool"),
            (
                r#"2>>"my logs" RUST_LOG=debug <input mytool test"#,
                "myt",
                "mytool",
            ),
            (
                r#"RUST_LOG="debug trace" &>log 2>&1 'my tool' test"#,
                "'my",
                "'my tool'",
            ),
            (r#">"my logs" my\ tool test"#, "my", r"my\ tool"),
        ] {
            let settings = EditorSettings {
                history_entries: [HistoryEntry::external(command)].into(),
                ..EditorSettings::default()
            };
            let input = format!("echo ok; {prefix}");
            let mut editor = CommandEditor::new();
            apply_input(&mut editor, EditorInput::Insert(input), &settings);
            assert_eq!(
                editor.displayed_view(&settings).completion.as_deref(),
                expected.strip_prefix(prefix),
                "{command}"
            );
            apply_input(&mut editor, EditorInput::Complete, &settings);
            assert_eq!(editor.view(&settings).text, format!("echo ok; {expected}"));
        }
    }

    #[test]
    fn tab_accepts_the_entire_selected_static_completion() {
        let settings = EditorSettings {
            completion_words: ["foo/bar".into(), "foo/baz".into()].into(),
            ..EditorSettings::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cat f".into()), &settings);
        apply_input(&mut editor, EditorInput::HistoryNext, &settings);
        let selected = editor.view(&settings);
        assert_eq!(selected.candidates[selected.candidate_index], "foo/baz");

        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cat foo/baz");
    }

    #[test]
    fn history_completion_respects_recall_limit_and_prefix_priority() {
        let mut settings = EditorSettings {
            history_entries: [
                "xxca a",
                "ca old",
                "xxca c",
                "xxca b",
                "ca recent",
                "ca\tblocked",
                "ca\nblocked",
                "ca",
            ]
            .into_iter()
            .map(HistoryEntry::external)
            .collect(),
            max_history: 3,
            allow_multiline_history: false,
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("ca".into()), &settings);

        let view = editor.displayed_view(&settings);
        assert_eq!(view.completion.as_deref(), Some(" recent"));
        assert_eq!(view.candidates, ["ca recent", "ca old", "xxca a"]);

        settings.max_history = 2;
        let view = editor.displayed_view(&settings);
        assert_eq!(view.candidates, ["ca recent", "ca old"]);
    }

    #[test]
    fn history_invalidation_discards_the_selected_history_completion() {
        let mut settings = EditorSettings {
            history_entries: ["cargo check", "cargo test"]
                .into_iter()
                .map(HistoryEntry::external)
                .collect(),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("cargo ".into()), &settings);
        apply_input(&mut editor, EditorInput::HistoryNext, &settings);
        let selected = editor.displayed_view(&settings);
        assert_eq!(selected.candidates[selected.candidate_index], "cargo check");

        settings.history_entries = [HistoryEntry::external("cargo build")].into();
        editor.invalidate_history_completions();
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(editor.view(&settings).text, "cargo build");
    }

    #[test]
    fn executable_path_preserves_backslashes_for_structured_completion() {
        let mut settings = command_settings(&["cargo"]);
        settings.command_completions = [CommandCompletion {
            command: "cargo".into(),
            subcommands: vec![SubcommandCompletion {
                name: "build".into(),
                arguments: vec!["--release".into()],
            }],
        }]
        .into();
        for (syntax, executable, path) in [
            (
                ShellSyntax::Posix,
                r#""/tools\local/cargo""#,
                r"/tools\local/cargo",
            ),
            (
                ShellSyntax::Posix,
                "\"/tools\\\\local\\$\\`\\\"\\\n/cargo\"",
                "/tools\\local$`\"/cargo",
            ),
            (
                ShellSyntax::PowerShell,
                r#"& "C:\tools`$local\cargo""#,
                r"C:\tools$local\cargo",
            ),
            (
                ShellSyntax::Nushell,
                r#"^"/tools\\local/cargo""#,
                r"/tools\local/cargo",
            ),
            (
                ShellSyntax::Nushell,
                r"^C:\tools\cargo.exe",
                r"C:\tools\cargo.exe",
            ),
        ] {
            settings.syntax = syntax;
            settings.command_paths = std::sync::Arc::new([("cargo".into(), path.into())].into());
            for (prefix, suffix) in [(" bu", "ild"), (" build --r", "elease")] {
                let input = format!("{executable}{prefix}");
                let mut editor = CommandEditor::new();
                apply_input(&mut editor, EditorInput::Insert(input.clone()), &settings);
                assert_eq!(
                    editor.view(&settings).completion.as_deref(),
                    Some(suffix),
                    "{input:?}"
                );
            }
        }
    }
}
