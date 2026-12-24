use std::collections::BTreeMap;
use std::sync::Arc;

use nucleo_matcher::Config as NucleoConfig;
use nucleo_matcher::Matcher;
use nucleo_matcher::Utf32Str;
use nucleo_matcher::pattern::AtomKind;
use nucleo_matcher::pattern::CaseMatching;
use nucleo_matcher::pattern::Normalization;
use nucleo_matcher::pattern::Pattern;

use super::MAX_COMPLETION_CANDIDATES;
use super::quoting::ClosingQuoteEdit;
use super::quoting::encode_executable_name;
use super::quoting::encode_executable_path;
use super::quoting::word_completion_quote_edit;
use crate::CommandEditor;
use crate::EditorSettings;
use crate::ShellSyntax;
use crate::history;
use crate::shell_words::CompletionWord;
use crate::shell_words::current_completion_word;
use crate::shell_words::first_command_word;
use crate::shell_words::shell_segment_words_before;

const MAX_FUZZY_QUERY_BYTES: usize = 4 * 1024;
const MAX_FUZZY_WORK_PER_CANDIDATE: usize = 256 * 1024;
const MAX_FUZZY_WORK_PER_LOOKUP: usize = 16 * 1024 * 1024;

pub(super) fn history_matches(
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

pub(super) fn word_matches(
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

pub(super) fn visible_completion_candidates(
    matches: CompletionMatches
) -> Vec<CompletionCandidate> {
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
    pub(super) allow_multiline_history: bool,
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
    pub(super) fn matches_configured_words(
        &self,
        settings: &EditorSettings,
    ) -> bool {
        arc_eq(&self.words, &settings.completion_words)
            && arc_eq(&self.commands, &settings.command_completions)
    }

    pub(super) fn matches_ranked_words(
        &self,
        settings: &EditorSettings,
    ) -> bool {
        self.syntax == settings.syntax
            && arc_eq(&self.executable_names, &settings.command_words)
            && arc_eq(&self.executable_paths, &settings.command_paths)
            && self.matches_configured_words(settings)
    }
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
    pub(super) history: bool,
    pub(super) replacement_start: usize,
    pub(super) query: String,
    pub(super) candidates: Vec<CompletionCandidate>,
}

#[derive(Debug, Clone)]
pub(super) struct CompletionCandidate {
    pub(super) text: String,
    kind: CompletionCandidateKind,
    pub(super) literal_executable: bool,
    pub(super) closing_quote: ClosingQuoteEdit,
}

impl CompletionCandidate {
    pub(super) fn insertion_text(&self) -> &str {
        self.closing_quote.insertion_text(&self.text)
    }

    pub(super) fn is_fuzzy(&self) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandCompletion;
    use crate::HistoryEntry;
    use crate::test_support::command_settings;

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
}
