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
    draft: Option<String>,
    candidates: std::cell::RefCell<Option<CachedHistory>>,
}

#[derive(Debug, Clone)]
struct CachedHistory {
    external: Vec<HistoryEntry>,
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
) -> Option<String> {
    let commands = commands(history, external);
    if is_navigating(history) {
        return match commands
            .iter()
            .position(|command| command == current_buffer)
        {
            Some(pos) => pos.checked_sub(1).map(|pos| commands[pos].clone()),
            None => history.draft.take(),
        };
    }
    let command = commands.last()?.clone();
    history.draft = Some(current_buffer.to_owned());
    Some(command)
}

pub(super) fn next(
    history: &mut EditorHistory,
    current_buffer: &str,
    external: &[HistoryEntry],
) -> Option<String> {
    history.draft.as_ref()?;
    let commands = commands(history, external);
    commands
        .iter()
        .position(|command| command == current_buffer)
        .and_then(|pos| commands.get(pos + 1).cloned())
        .or_else(|| history.draft.take())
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
) -> Vec<String> {
    commands(history, external).iter().rev().cloned().collect()
}

pub(super) fn command_word_candidates(
    history: &EditorHistory,
    external: &[HistoryEntry],
) -> Vec<String> {
    ensure_candidates(history, external);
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
) -> std::sync::Arc<[String]> {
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
    external: &[HistoryEntry],
) {
    let mut cache = history.candidates.borrow_mut();
    if cache
        .as_ref()
        .is_some_and(|cache| cache.external == external)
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
        entries: entries.into(),
        words,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_merges_external_and_local_with_local_as_newest() {
        let external = [
            HistoryEntry::external("cargo check"),
            HistoryEntry::external("cargo test"),
        ];
        let mut history = EditorHistory::default();
        push(&mut history, "cargo clippy", 20);

        assert_eq!(
            previous(&mut history, "draft", &external),
            Some("cargo clippy".to_owned())
        );
        assert_eq!(
            previous(&mut history, "cargo clippy", &external),
            Some("cargo test".to_owned())
        );
        assert_eq!(
            next(&mut history, "cargo test", &external),
            Some("cargo clippy".to_owned())
        );
        assert_eq!(
            next(&mut history, "cargo clippy", &external),
            Some("draft".to_owned())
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
            command_candidates(&history, &external),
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
        let mut history = EditorHistory::default();
        assert_eq!(
            previous(&mut history, "draft", &external).as_deref(),
            Some("newest")
        );
        assert_eq!(previous(&mut history, "newest", &external[2..]), None);
        assert_eq!(
            next(&mut history, "newest", &external[2..]).as_deref(),
            Some("draft")
        );
        assert_eq!(
            previous(&mut history, "draft", &external).as_deref(),
            Some("newest")
        );
        assert_eq!(
            previous(&mut history, "newest", &external[..2]).as_deref(),
            Some("draft")
        );
    }
}
