use crate::EditorSelection;
use crate::undo::UndoHistory;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySource {
    External,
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
}

#[derive(Debug, Clone, Default)]
pub(super) struct EditorHistory {
    local: Vec<String>,
    pub(super) draft: Option<Draft>,
    candidates: std::cell::RefCell<Option<CachedHistory>>,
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

#[derive(Debug, Clone)]
struct CachedHistory {
    external: Vec<HistoryEntry>,
    limit: usize,
    entries: std::sync::Arc<[String]>,
    words: std::sync::Arc<[String]>,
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
    external: &[HistoryEntry],
    limit: usize,
) -> Option<HistoryNavigation> {
    let commands = commands(history, external, limit);
    if is_navigating(history) {
        return match commands
            .iter()
            .position(|command| command == current_buffer)
        {
            Some(pos) => pos
                .checked_sub(1)
                .map(|pos| HistoryNavigation::Command(commands[pos].clone())),
            None => history.draft.take().map(HistoryNavigation::Draft),
        };
    }
    commands.last().cloned().map(HistoryNavigation::Command)
}

pub(super) fn next(
    history: &mut EditorHistory,
    current_buffer: &str,
    external: &[HistoryEntry],
    limit: usize,
) -> Option<HistoryNavigation> {
    history.draft.as_ref()?;
    let commands = commands(history, external, limit);
    commands
        .iter()
        .position(|command| command == current_buffer)
        .and_then(|pos| commands.get(pos + 1).cloned())
        .map(HistoryNavigation::Command)
        .or_else(|| history.draft.take().map(HistoryNavigation::Draft))
}

pub(super) fn push(
    history: &mut EditorHistory,
    command: &str,
    max_history: usize,
) {
    let trimmed = command.trim();
    if trimmed.is_empty() || history.local.last().is_some_and(|last| last == command) {
        return;
    }
    history.local.push(command.to_owned());
    history.candidates.get_mut().take();
    let max_history = max_history.max(1);
    let excess = history.local.len().saturating_sub(max_history);
    if excess > 0 {
        history.local.drain(0..excess);
    }
}

pub(super) fn command_candidates(
    history: &EditorHistory,
    external: &[HistoryEntry],
    limit: usize,
) -> Vec<String> {
    commands(history, external, limit)
        .iter()
        .rev()
        .cloned()
        .collect()
}

pub(super) fn command_word_candidates(
    history: &EditorHistory,
    external: &[HistoryEntry],
    limit: usize,
) -> Vec<String> {
    ensure_candidates(history, external, limit);
    history
        .candidates
        .borrow()
        .as_ref()
        .expect("history cached")
        .words
        .to_vec()
}

fn commands(
    history: &EditorHistory,
    external: &[HistoryEntry],
    limit: usize,
) -> std::sync::Arc<[String]> {
    ensure_candidates(history, external, limit);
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
    external: &[HistoryEntry],
    limit: usize,
) {
    let mut cache = history.candidates.borrow_mut();
    if cache
        .as_ref()
        .is_some_and(|cache| cache.limit == limit && cache.external == external)
    {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<_> = history
        .local
        .iter()
        .rev()
        .chain(external.iter().rev().map(|entry| &entry.command))
        .filter(|command| !command.trim().is_empty() && seen.insert(command.as_str()))
        .take(limit)
        .cloned()
        .collect();
    entries.reverse();
    seen.clear();
    let words = entries
        .iter()
        .rev()
        .filter_map(|command| command.split_whitespace().next())
        .filter(|word| seen.insert(word))
        .map(str::to_owned)
        .collect();
    *cache = Some(CachedHistory {
        external: external.to_vec(),
        limit,
        entries: entries.into(),
        words,
    });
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
            history_entries: entries.to_vec(),
            ..Default::default()
        };
        apply_input(editor, input, &settings);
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
    fn later_duplicate_commands_win() {
        let external = [
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo test"),
        ];
        let mut history = EditorHistory::default();
        push(&mut history, "cargo check", 20);

        assert_eq!(
            command_candidates(&history, &external, 20),
            ["cargo check", "cargo test"]
        );
        assert_eq!(command_candidates(&history, &external, 1), ["cargo check"]);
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
