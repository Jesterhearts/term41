use super::MAX_COMPLETION_CANDIDATES;
use super::catalog::CompletionCandidate;
use super::catalog::CompletionMatches;
use super::catalog::CompletionSources;
use super::catalog::history_matches;
use super::catalog::visible_completion_candidates;
use super::catalog::word_matches;
use super::path;
use super::quoting::ClosingQuoteEdit;
use crate::CommandEditor;
use crate::EditOutcome;
use crate::EditorSettings;
use crate::shell_words::is_path_separator;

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
pub(super) struct DisplayedCompletion {
    pub(super) buffer: String,
    pub(super) cursor: usize,
    pub(super) offer: Option<CompletionOffer>,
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

fn current_completion_offer(
    editor: &CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionOffer> {
    if let Some(displayed) = &editor.completion.displayed_completion
        && displayed.cursor == editor.line.cursor
        && displayed.buffer == editor.line.text
    {
        return displayed
            .offer
            .as_ref()
            .filter(|offer| match offer {
                CompletionOffer::Path(cycle) => cycle.is_displayed_offer_current(editor, settings),
                CompletionOffer::Ranked(_) => true,
            })
            .cloned();
    }
    completion_offer(editor, settings)
}

fn take_completion_offer(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> Option<CompletionOffer> {
    let offer = current_completion_offer(editor, settings);
    editor.completion.displayed_completion = None;
    offer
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

fn current_completion_selection_mut(
    editor: &mut CommandEditor
) -> Option<&mut CompletionSelection> {
    editor
        .completion
        .completion_selection
        .as_mut()
        .filter(|selection| {
            selection.cursor == editor.line.cursor && selection.base == editor.line.text
        })
}

pub(crate) fn cycle_completion_selection(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
    direction: CompletionDirection,
) -> Option<EditOutcome> {
    if let Some(cycle) = editor.completion.path_cycle.as_mut()
        && cycle.matches_line(&editor.line.text, editor.line.cursor)
    {
        return cycle.step(direction).then_some(EditOutcome::Updated);
    }
    let selection = if let Some(selection) = current_completion_selection_mut(editor) {
        selection
    } else {
        let offer = current_completion_offer(editor, settings)?;
        let matches = match offer {
            CompletionOffer::Path(mut cycle) => {
                return cycle.step(direction).then(|| {
                    editor.completion.displayed_completion = None;
                    editor.completion.path_cycle = Some(cycle);
                    EditOutcome::Updated
                });
            }
            CompletionOffer::Ranked(matches) => matches,
        };
        let candidates = visible_completion_candidates(matches.clone());
        if candidates.is_empty() {
            return None;
        }
        editor.completion.displayed_completion = None;
        editor.completion.path_cycle = None;
        editor.completion.completion_selection = Some(CompletionSelection {
            base: editor.line.text.clone(),
            cursor: editor.line.cursor,
            replacement_start: matches.replacement_start,
            query: matches.query,
            history: matches.history,
            candidates,
            index: 0,
        });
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

/// Advance through prefix-then-fuzzy completion candidates once recent history
/// navigation reaches the oldest entry.
pub(crate) fn advance_history_completion_selection(
    editor: &mut CommandEditor,
    settings: &EditorSettings,
) -> Option<EditOutcome> {
    if let Some(selection) = current_completion_selection_mut(editor) {
        let next = selection.index + 1;
        return Some(if next < selection.candidates.len() {
            selection.index = next;
            EditOutcome::Updated
        } else {
            EditOutcome::Ignored
        });
    }
    let CompletionOffer::Ranked(matches) = current_completion_offer(editor, settings)? else {
        return None;
    };
    let candidates = visible_completion_candidates(matches.clone());
    // Prefix candidate 0 is already highlighted and acceptable with Tab/Right,
    // so advance directly to the next candidate when one exists.
    let index = if candidates.first()?.is_fuzzy() {
        0
    } else if candidates.len() > 1 {
        1
    } else {
        return None;
    };
    editor.completion.displayed_completion = None;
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
    Some(EditOutcome::Updated)
}

/// Step back through a history fallback completion selection before returning
/// to newer history entries.
pub(crate) fn retreat_history_completion_selection(
    editor: &mut CommandEditor
) -> Option<EditOutcome> {
    let selection = current_completion_selection_mut(editor)?;
    if let Some(prev) = selection.index.checked_sub(1) {
        selection.index = prev;
        Some(EditOutcome::Updated)
    } else {
        editor.completion.completion_selection = None;
        None
    }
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
