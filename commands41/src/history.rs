use std::sync::Arc;

use utils41::ReplayEligibility;
use utils41::replay_eligibility;
use utils41::replay_retention::RetentionLimit;

use crate::EditorSelection;
use crate::undo::UndoHistory;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySource {
    External,
    Shell,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub command: String,
    pub source: HistorySource,
}

impl HistoryEntry {
    pub fn external(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            source: HistorySource::External,
        }
    }

    pub fn shell(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            source: HistorySource::Shell,
        }
    }
}

impl crate::CommandEditor {
    /// Number of local history entries that can overlap with external history.
    pub fn retained_history_len(&self) -> usize {
        self.history.local.len()
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct EditorHistory {
    local: Arc<Vec<String>>,
    pub(super) draft: Option<Draft>,
    candidates: std::cell::RefCell<Option<Arc<CachedHistory>>>,
}

impl EditorHistory {
    pub(super) fn update_checkpoint(
        &self,
        checkpoint: &mut Self,
    ) {
        let Self {
            local,
            draft,
            candidates,
        } = self;
        checkpoint.local.clone_from(local);
        match (&mut checkpoint.draft, draft) {
            (
                Some(old),
                Some(Draft {
                    buffer,
                    cursor,
                    selection,
                    undo,
                }),
            ) => {
                crate::copy_checkpoint_text(&mut old.buffer, buffer);
                old.cursor = *cursor;
                old.selection = *selection;
                old.undo.clone_from(undo);
            }
            (old, current) => old.clone_from(current),
        }
        checkpoint.candidates.clone_from(candidates);
    }
}

#[derive(Debug, Clone)]
pub(super) struct Draft {
    pub(super) buffer: String,
    pub(super) cursor: usize,
    pub(super) selection: Option<EditorSelection>,
    pub(super) undo: UndoHistory,
}

pub(super) enum HistoryNavigation {
    Command(String),
    Draft(Draft),
}

#[derive(Debug)]
struct CachedHistory {
    external: Arc<[HistoryEntry]>,
    entries: Arc<[Candidate]>,
}

#[derive(Debug)]
pub(super) struct Candidate {
    pub(super) command: String,
    pub(super) characters: u32,
    shell_only: bool,
    single_line: bool,
}

// Fuzzy matches must contain each query letter and digit. Sharing six bits
// among ten digits only sends extra candidates to the full matcher.
pub(super) fn ascii_mask(text: &str) -> u32 {
    text.bytes().fold(0, |mask, byte| {
        let bit = match byte.to_ascii_lowercase() {
            letter @ b'a'..=b'z' => letter - b'a',
            digit @ b'0'..=b'9' => 26 + (digit - b'0') % 6,
            _ => return mask,
        };
        mask | (1 << bit)
    })
}

pub(super) fn clear(history: &mut EditorHistory) {
    history.draft = None;
}

pub(super) fn is_navigating(history: &EditorHistory) -> bool {
    history.draft.is_some()
}

pub(super) fn previous(
    history: &mut EditorHistory,
    current_buffer: &str,
    external: &Arc<[HistoryEntry]>,
    limit: usize,
    allow_multiline: bool,
) -> Option<HistoryNavigation> {
    let candidates = commands(history, external);
    let commands = recall_commands(&candidates, limit, allow_multiline);
    let index = if is_navigating(history) {
        match commands
            .iter()
            .position(|command| *command == current_buffer)
        {
            Some(pos) => pos + 1,
            None => return history.draft.take().map(HistoryNavigation::Draft),
        }
    } else {
        0
    };
    commands
        .get(index)
        .map(|command| HistoryNavigation::Command((*command).to_owned()))
}

pub(super) fn next(
    history: &mut EditorHistory,
    current_buffer: &str,
    external: &Arc<[HistoryEntry]>,
    limit: usize,
    allow_multiline: bool,
) -> Option<HistoryNavigation> {
    history.draft.as_ref()?;
    let candidates = commands(history, external);
    let commands = recall_commands(&candidates, limit, allow_multiline);
    commands
        .iter()
        .position(|command| *command == current_buffer)
        .and_then(|pos| pos.checked_sub(1))
        .map(|pos| HistoryNavigation::Command(commands[pos].to_owned()))
        .or_else(|| history.draft.take().map(HistoryNavigation::Draft))
}

pub(super) fn eligible_candidates(
    candidates: &[Candidate],
    allow_multiline: bool,
) -> impl Iterator<Item = &Candidate> + Clone {
    candidates
        .iter()
        .filter(move |entry| allow_multiline || entry.single_line)
}

/// Check whether text contains controls other than literal newlines or tabs.
pub fn has_unsupported_shell_controls(text: &str) -> bool {
    replay_eligibility(text) == ReplayEligibility::UnsupportedControl
}

fn recall_commands(
    candidates: &[Candidate],
    limit: usize,
    allow_multiline: bool,
) -> Vec<&str> {
    let eligible = eligible_candidates(candidates, allow_multiline);
    let shell = eligible.clone().filter(|entry| entry.shell_only);
    let shell_reservation = shell.clone().take(limit / 2).count();
    eligible
        .filter(|entry| !entry.shell_only)
        .take(limit - shell_reservation)
        .chain(shell)
        .take(limit)
        .map(|entry| entry.command.as_str())
        .collect()
}

pub(super) fn push(
    history: &mut EditorHistory,
    command: &str,
    max_history: usize,
) {
    if matches!(
        replay_eligibility(command),
        ReplayEligibility::Blank | ReplayEligibility::UnsupportedControl
    ) || history.local.last().is_some_and(|last| last == command)
    {
        return;
    }
    let local = Arc::make_mut(&mut history.local);
    local.retain(|previous| previous != command);
    local.push(command.to_owned());
    history.candidates.get_mut().take();
    let max_history = max_history.max(1);
    if local.len() > max_history {
        // Keep enough older single-line commands to fill recall even when a
        // later prompt cannot replay the newer multiline commands.
        local.reverse();
        let limit = RetentionLimit::replay(max_history);
        let mut count = limit.count();
        local.retain(|command| {
            let Some(kind) = limit.classify(command).filter(|&kind| count.needs(kind)) else {
                return false;
            };
            count.record(kind);
            true
        });
        local.reverse();
    }
}

pub(super) fn commands(
    history: &EditorHistory,
    external: &Arc<[HistoryEntry]>,
) -> Arc<[Candidate]> {
    ensure_candidates(history, external);
    history
        .candidates
        .borrow()
        .as_ref()
        .expect("history cached")
        .entries
        .clone()
}

fn ensure_candidates(
    history: &EditorHistory,
    external: &Arc<[HistoryEntry]>,
) {
    let mut cache = history.candidates.borrow_mut();
    if cache
        .as_ref()
        .is_some_and(|cache| Arc::ptr_eq(&cache.external, external))
    {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    let entries: Vec<_> = history
        .local
        .iter()
        .rev()
        .map(|command| (command, false))
        .chain(
            external
                .iter()
                .rev()
                .map(|entry| (&entry.command, entry.source == HistorySource::Shell)),
        )
        .filter_map(|(command, shell_only)| {
            let single_line = match replay_eligibility(command) {
                ReplayEligibility::SingleLine => true,
                ReplayEligibility::Multiline => false,
                ReplayEligibility::Blank | ReplayEligibility::UnsupportedControl => return None,
            };
            seen.insert(command.as_str())
                .then_some((command, shell_only, single_line))
        })
        .map(|(command, shell_only, single_line)| Candidate {
            // Unicode normalization can match ASCII letters absent from the raw
            // text.
            characters: if command.is_ascii() {
                ascii_mask(command)
            } else {
                u32::MAX
            },
            command: command.clone(),
            shell_only,
            single_line,
        })
        .collect();
    *cache = Some(Arc::new(CachedHistory {
        external: external.clone(),
        entries: entries.into(),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandEditor;
    use crate::EditorInput;
    use crate::EditorSettings;
    use crate::apply_input;

    fn navigate(
        editor: &mut CommandEditor,
        input: EditorInput,
        entries: &[HistoryEntry],
    ) {
        let settings = EditorSettings {
            history_entries: entries.into(),
            ..Default::default()
        };
        apply_input(editor, input, &settings);
    }

    #[test]
    fn shared_history_reuses_candidates_until_an_entry_changes() {
        let history = EditorHistory::default();
        let mut entries: Arc<[_]> = [HistoryEntry::external("old")].into();
        let first = commands(&history, &entries);
        assert!(Arc::ptr_eq(&first, &commands(&history, &entries.clone())));
        Arc::make_mut(&mut entries)[0] = HistoryEntry::shell("new");
        let next = commands(&history, &entries);
        assert_eq!(first[0].command, "old");
        assert_eq!(next[0].command, "new");
        assert!(next[0].shell_only);
    }

    #[test]
    fn previous_merges_external_and_local_with_local_as_newest() {
        let external = [
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo test"),
        ];
        let mut editor = CommandEditor::new();
        push(&mut editor.history, "cargo clippy", 20);
        navigate(&mut editor, EditorInput::Insert("draft".into()), &external);
        for (input, expected) in [
            (EditorInput::HistoryPrevious, "cargo clippy"),
            (EditorInput::HistoryPrevious, "cargo test"),
            (EditorInput::HistoryNext, "cargo clippy"),
            (EditorInput::HistoryNext, "draft"),
        ] {
            navigate(&mut editor, input, &external);
            assert_eq!(editor.buffer, expected);
        }
    }

    #[test]
    fn recall_skips_controls_without_hiding_older_commands_or_the_draft() {
        let entries = [
            HistoryEntry::external("echo older"),
            HistoryEntry::external("echo \u{009b}"),
            HistoryEntry::shell("echo older shell"),
            HistoryEntry::shell("echo \x1b[201~"),
        ];
        let mut editor = CommandEditor::new();
        navigate(&mut editor, EditorInput::Insert("draft".into()), &entries);
        for (input, expected) in [
            (EditorInput::HistoryPrevious, "echo older"),
            (EditorInput::HistoryPrevious, "echo older shell"),
            (EditorInput::HistoryNext, "echo older"),
            (EditorInput::HistoryNext, "draft"),
        ] {
            navigate(&mut editor, input, &entries);
            assert_eq!(editor.buffer, expected);
        }
    }

    #[test]
    fn local_history_keeps_older_single_lines_for_recall() {
        let mut editor = CommandEditor::new();
        for command in [
            "first",
            "second",
            "second",
            "third\nline",
            "fourth\tword",
            "bad\x1b",
        ] {
            editor.record_submission(command, 2);
        }
        for (allow_multiline_history, expected) in [
            (false, ["second", "first"]),
            (true, ["fourth\tword", "third\nline"]),
        ] {
            let settings = EditorSettings {
                max_history: 2,
                allow_multiline_history,
                ..Default::default()
            };
            let mut editor = editor.clone();
            for command in expected.into_iter().chain([expected[1]]) {
                apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
                assert_eq!(editor.buffer, command);
            }
        }
    }

    #[test]
    fn full_persistent_history_leaves_room_to_recall_unique_shell_commands() {
        let settings = EditorSettings {
            history_entries: [
                HistoryEntry::shell("old shell"),
                HistoryEntry::shell("recent shell"),
                HistoryEntry::shell("shell-only"),
                HistoryEntry::shell("unsafe\ncommand"),
                HistoryEntry::shell("shared"),
                HistoryEntry::external("global fallback"),
                HistoryEntry::external("older directory entry"),
                HistoryEntry::external("newer directory entry"),
                HistoryEntry::external("shared"),
            ]
            .into(),
            max_history: 4,
            allow_multiline_history: false,
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(&mut editor, EditorInput::Insert("draft".into()), &settings);
        for (input, expected) in [
            (EditorInput::HistoryPrevious, "shared"),
            (EditorInput::HistoryPrevious, "newer directory entry"),
            (EditorInput::HistoryPrevious, "shell-only"),
            (EditorInput::HistoryPrevious, "recent shell"),
            (EditorInput::HistoryPrevious, "recent shell"),
            (EditorInput::HistoryNext, "shell-only"),
            (EditorInput::HistoryNext, "newer directory entry"),
            (EditorInput::HistoryNext, "shared"),
            (EditorInput::HistoryNext, "draft"),
        ] {
            apply_input(&mut editor, input, &settings);
            assert_eq!(editor.buffer, expected);
        }
    }

    #[test]
    fn recall_backfills_unused_reservations_and_prefers_local_at_limit_one() {
        let external = [
            HistoryEntry::shell("shell-only"),
            HistoryEntry::external("older directory entry"),
            HistoryEntry::external("newer directory entry"),
        ];
        let mut history = EditorHistory::default();
        push(&mut history, "local", 4);
        let candidates = commands(&history, &external.into());
        assert_eq!(recall_commands(&candidates, 1, true), ["local"]);
        assert_eq!(
            recall_commands(&candidates, 4, true),
            [
                "local",
                "newer directory entry",
                "older directory entry",
                "shell-only"
            ]
        );

        let candidates = commands(
            &EditorHistory::default(),
            &[
                HistoryEntry::shell("older shell"),
                HistoryEntry::shell("newer shell"),
            ]
            .into(),
        );
        assert_eq!(recall_commands(&candidates, 1, true), ["newer shell"]);
        assert_eq!(
            recall_commands(&candidates, 2, true),
            ["newer shell", "older shell"]
        );
    }

    #[test]
    fn later_duplicate_commands_win() {
        let external = [
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo test"),
        ];
        let mut history = EditorHistory::default();
        push(&mut history, "cargo check", 20);

        assert_eq!(
            commands(&history, &external.into())
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn navigation_rebases_after_entries_are_deleted_and_restores_draft() {
        let external = [
            HistoryEntry::external("oldest"),
            HistoryEntry::external("older"),
            HistoryEntry::external("newest"),
        ];
        let mut editor = CommandEditor::new();
        navigate(&mut editor, EditorInput::Insert("draft".into()), &external);
        for (input, entries, expected) in [
            (EditorInput::HistoryPrevious, &external[..], "newest"),
            (EditorInput::HistoryPrevious, &external[2..], "newest"),
            (EditorInput::HistoryNext, &external[2..], "draft"),
            (EditorInput::HistoryPrevious, &external[..], "newest"),
            (EditorInput::HistoryPrevious, &external[..2], "draft"),
        ] {
            navigate(&mut editor, input, entries);
            assert_eq!(editor.buffer, expected);
        }
    }

    #[test]
    fn navigation_restores_draft_cursor_and_undo() {
        let mut editor = CommandEditor::new();
        let entries = [HistoryEntry::external("history")];
        for input in [
            EditorInput::Insert("first".into()),
            EditorInput::Insert(" second".into()),
            EditorInput::MoveLeft,
            EditorInput::HistoryPrevious,
            EditorInput::HistoryNext,
        ] {
            navigate(&mut editor, input, &entries);
        }
        assert_eq!(editor.buffer, "first second");
        assert_eq!(editor.cursor, 11);
        navigate(&mut editor, EditorInput::Undo, &entries);
        assert_eq!(editor.buffer, "first");
        navigate(&mut editor, EditorInput::Redo, &entries);
        assert_eq!(editor.buffer, "first second");
        assert_eq!(editor.cursor, 11);
    }
}
