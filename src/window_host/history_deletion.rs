use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::fuzzy::FuzzyScorer;

const HISTORY_DELETION_PREVIEW_LIMIT: usize = 4_000;
const HISTORY_DELETION_MATCH_LIMIT: usize = 4_000;

fn history_deletion_rank<S: AsRef<str>>(
    score: u32,
    sort_key: S,
    index: usize,
) -> (Reverse<u32>, S, usize) {
    (Reverse(score), sort_key, index)
}

#[derive(Clone)]
struct HistoryDeletionSource {
    store: history41::HistoryStore,
    preview: Arc<[HistoryDeletionEntry]>,
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct HistoryDeletionEntry {
    #[cfg(test)]
    pub(crate) command: String,
    #[cfg(test)]
    pub(crate) cwd: String,
    search_text: String,
    logical_search_text: Option<String>,
    sort_key: String,
    row: Arc<renderer41::HistoryDeletionRow>,
    pub(crate) key: history41::HistoryEntryKey,
}

pub(crate) struct HistoryDeletionState {
    pub(crate) load: HistoryDeletionLoad,
    pub(crate) entries: Arc<[HistoryDeletionEntry]>,
    pub(crate) displayed: Arc<Vec<usize>>,
    source: Option<HistoryDeletionSource>,
    pub(super) truncated_matches: bool,
    pub(super) render: renderer41::HistoryDeletionView,
}

pub(crate) struct HistoryDeletionSelection {
    entries: Arc<[HistoryDeletionEntry]>,
    displayed: Arc<Vec<usize>>,
}

impl HistoryDeletionSelection {
    pub(super) fn len(&self) -> usize {
        self.displayed.len()
    }

    pub(super) fn into_keys(self) -> Vec<history41::HistoryEntryKey> {
        self.displayed
            .iter()
            .map(|&index| self.entries[index].key.clone())
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryDeletionLoad {
    Ready,
    Pending(u64),
    Filtering(u64),
    Stale,
}

impl HistoryDeletionState {
    pub(super) fn has_older_entries(&self) -> bool {
        self.source.is_some()
    }

    // Keep indices paired with the exact entry snapshot the user reviewed.
    pub(super) fn displayed_selection(&self) -> HistoryDeletionSelection {
        HistoryDeletionSelection {
            entries: Arc::clone(&self.entries),
            displayed: Arc::clone(&self.displayed),
        }
    }

    pub(crate) fn render_view(&self) -> renderer41::HistoryDeletionView {
        let mut render = self.render.clone();
        if self.load != HistoryDeletionLoad::Ready {
            render.mark_pending();
        }
        render
    }

    pub(crate) fn query(&self) -> &str {
        self.render.query()
    }

    pub(super) fn set_pending_query(
        &mut self,
        query: String,
    ) {
        self.render.set_pending_query(query);
    }
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct HistoryDeletionPreview {
    matches: HistoryFilterMatches,
    source: Option<HistoryDeletionSource>,
}

impl HistoryDeletionPreview {
    pub(super) fn is_empty(&self) -> bool {
        self.matches.entries.is_empty()
    }
}

pub(super) fn history_deletion_preview(
    store: &history41::HistoryStore
) -> Result<HistoryDeletionPreview, history41::HistoryError> {
    let mut entries = history41::list_commands(store, HISTORY_DELETION_PREVIEW_LIMIT + 1)?;
    let has_older_entries = entries.len() > HISTORY_DELETION_PREVIEW_LIMIT;
    entries.truncate(HISTORY_DELETION_PREVIEW_LIMIT);
    let entries = collect_history_entries(entries);
    let source = has_older_entries.then(|| HistoryDeletionSource {
        store: store.clone(),
        preview: Arc::clone(&entries),
    });
    Ok(HistoryDeletionPreview {
        matches: HistoryFilterMatches::all(entries, false),
        source,
    })
}

impl From<HistoryDeletionPreview> for HistoryDeletionState {
    fn from(preview: HistoryDeletionPreview) -> Self {
        let HistoryFilterMatches {
            entries,
            displayed,
            rows,
            ..
        } = preview.matches;
        Self {
            load: HistoryDeletionLoad::Ready,
            entries,
            displayed,
            source: preview.source,
            truncated_matches: false,
            render: renderer41::HistoryDeletionView::new(String::new(), rows),
        }
    }
}

#[cfg(test)]
pub(crate) fn history_deletion_view(
    entries: Vec<history41::StoredHistoryEntry>
) -> HistoryDeletionState {
    HistoryDeletionPreview {
        matches: HistoryFilterMatches::all(collect_history_entries(entries), false),
        source: None,
    }
    .into()
}

fn collect_history_entries(
    entries: Vec<history41::StoredHistoryEntry>
) -> Arc<[HistoryDeletionEntry]> {
    entries
        .into_iter()
        .map(|entry| {
            let sort_key = entry.command.to_ascii_lowercase();
            history_deletion_entry(history_deletion_text(entry), sort_key)
        })
        .collect()
}

struct HistoryDeletionText {
    entry: history41::StoredHistoryEntry,
    cwd: String,
    search_text: String,
    logical_search_text: Option<String>,
}

fn history_deletion_text(entry: history41::StoredHistoryEntry) -> HistoryDeletionText {
    let cwd = entry.directory_label();
    let logical_cwd = entry.cwd.to_string_lossy();
    let search_text = format!("{} {cwd}", entry.command);
    let logical_search_text =
        (logical_cwd != cwd).then(|| format!("{} {logical_cwd}", entry.command));
    HistoryDeletionText {
        entry,
        cwd,
        search_text,
        logical_search_text,
    }
}

fn history_deletion_entry(
    text: HistoryDeletionText,
    sort_key: String,
) -> HistoryDeletionEntry {
    let HistoryDeletionText {
        entry,
        cwd,
        search_text,
        logical_search_text,
    } = text;
    let row = Arc::new(renderer41::HistoryDeletionRow::new(&entry.command, &cwd));
    HistoryDeletionEntry {
        search_text,
        logical_search_text,
        sort_key,
        row,
        #[cfg(test)]
        command: entry.command,
        #[cfg(test)]
        cwd,
        key: entry.key,
    }
}

pub(super) struct HistoryFilterJob {
    query: String,
    entries: Arc<[HistoryDeletionEntry]>,
    store: Option<history41::HistoryStore>,
}

pub(crate) struct HistoryFilterResult {
    pub(super) scorer: Option<FuzzyScorer>,
    pub(super) matches: Result<HistoryFilterMatches, history41::HistoryError>,
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct HistoryFilterMatches {
    entries: Arc<[HistoryDeletionEntry]>,
    displayed: Arc<Vec<usize>>,
    rows: Arc<[Arc<renderer41::HistoryDeletionRow>]>,
    pub(super) truncated: bool,
}

impl HistoryFilterMatches {
    fn new(
        entries: Arc<[HistoryDeletionEntry]>,
        displayed: Vec<usize>,
        truncated: bool,
    ) -> Self {
        let rows = displayed
            .iter()
            .map(|&index| Arc::clone(&entries[index].row))
            .collect();
        Self {
            entries,
            displayed: Arc::new(displayed),
            rows,
            truncated,
        }
    }

    fn all(
        entries: Arc<[HistoryDeletionEntry]>,
        truncated: bool,
    ) -> Self {
        let displayed = (0..entries.len()).collect();
        Self::new(entries, displayed, truncated)
    }
}

impl HistoryFilterJob {
    pub(super) fn new(view: &HistoryDeletionState) -> Self {
        let (entries, store) = match &view.source {
            Some(source) => (Arc::clone(&source.preview), Some(source.store.clone())),
            None => (Arc::clone(&view.entries), None),
        };
        Self {
            query: view.query().to_owned(),
            entries,
            store,
        }
    }
}

pub(super) fn filter_history_deletion(
    job: HistoryFilterJob,
    mut scorer: Option<FuzzyScorer>,
) -> HistoryFilterResult {
    let matches = if job.query.trim().is_empty() {
        Ok(HistoryFilterMatches::all(job.entries, false))
    } else {
        let scorer = scorer.get_or_insert_with(FuzzyScorer::new);
        scorer.set_query(&job.query);
        if let Some(store) = job.store {
            scan_history_deletion_matches(&store, scorer)
        } else {
            let displayed = fuzzy_history_deletion_entries(scorer, &job.entries);
            Ok(HistoryFilterMatches::new(job.entries, displayed, false))
        }
    };
    HistoryFilterResult { scorer, matches }
}

fn scan_history_deletion_matches(
    store: &history41::HistoryStore,
    scorer: &mut FuzzyScorer,
) -> Result<HistoryFilterMatches, history41::HistoryError> {
    let mut best = BTreeMap::new();
    let mut index = 0;
    let mut truncated = false;
    history41::visit_command_pages(store, |page| {
        for entry in page {
            let text = history_deletion_text(entry);
            if let Some(score) = score_history_text(
                scorer,
                &text.search_text,
                text.logical_search_text.as_deref(),
            ) {
                let rank =
                    history_deletion_rank(score, text.entry.command.to_ascii_lowercase(), index);
                best.insert(rank, text);
                if best.len() > HISTORY_DELETION_MATCH_LIMIT {
                    truncated = true;
                    best.pop_last();
                }
            }
            index += 1;
        }
    })?;
    let entries = best
        .into_iter()
        .map(|((_, sort_key, _), text)| history_deletion_entry(text, sort_key))
        .collect();
    Ok(HistoryFilterMatches::all(entries, truncated))
}

pub(super) fn apply_history_filter_matches(
    view: &mut HistoryDeletionState,
    matches: HistoryFilterMatches,
) {
    let query = view.query().to_owned();
    view.entries = matches.entries;
    view.truncated_matches = matches.truncated;
    view.displayed = matches.displayed;
    view.render = renderer41::HistoryDeletionView::new(query, matches.rows);
    view.load = HistoryDeletionLoad::Ready;
}

#[cfg(test)]
pub(crate) fn set_history_deletion_query(
    view: &mut HistoryDeletionState,
    query: String,
) {
    view.set_pending_query(query);
    let job = HistoryFilterJob::new(view);
    apply_history_filter_matches(view, filter_history_deletion(job, None).matches.unwrap());
}

fn fuzzy_history_deletion_entries(
    scorer: &mut FuzzyScorer,
    entries: &[HistoryDeletionEntry],
) -> Vec<usize> {
    let mut matches: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            score_history_text(
                scorer,
                &entry.search_text,
                entry.logical_search_text.as_deref(),
            )
            .map(|score| history_deletion_rank(score, entry.sort_key.as_str(), index))
        })
        .collect();
    matches.sort_unstable();
    matches.into_iter().map(|(_, _, index)| index).collect()
}

fn score_history_text(
    scorer: &mut FuzzyScorer,
    text: &str,
    logical_text: Option<&str>,
) -> Option<u32> {
    // Match the full query against one spelling at a time.
    let score = scorer.score(text);
    score.max(logical_text.and_then(|text| scorer.score(text)))
}

#[cfg(test)]
pub(crate) fn scroll_history_deletion_view(
    view: &mut HistoryDeletionState,
    delta: isize,
    visible_rows: usize,
) {
    scroll_history_deletion_rows(&mut view.render, delta, visible_rows);
}

pub(super) fn scroll_history_deletion_rows(
    view: &mut renderer41::HistoryDeletionView,
    delta: isize,
    visible_rows: usize,
) {
    if visible_rows == 0 {
        return;
    }
    let max_scroll = view.rows().len().saturating_sub(visible_rows);
    view.scroll = view.scroll.min(max_scroll);
    if delta < 0 {
        view.scroll = view.scroll.saturating_sub(delta.unsigned_abs());
    } else {
        view.scroll = view.scroll.saturating_add(delta as usize).min(max_scroll);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn history_deletion_empty_query_displays_entries_without_deleting_by_selection() {
        let view = history_deletion_test_view();

        assert!(view.query().is_empty());
        assert_eq!(view.displayed.len(), 2);
    }

    #[test]
    fn history_deletion_whitespace_query_keeps_recency_order() {
        let mut view = history_deletion_test_view();
        assert_eq!(view.entries[0].command, "cargo test");
        assert_eq!(view.entries[1].command, "cargo build");

        set_history_deletion_query(&mut view, " \t ".into());

        assert_eq!(view.displayed.as_slice(), [0, 1]);
    }

    #[test]
    fn history_deletion_query_fuzzy_filters_entries() {
        let mut view = history_deletion_test_view();

        set_history_deletion_query(&mut view, "bld".to_owned());

        let labels: Vec<_> = view
            .displayed
            .iter()
            .map(|idx| view.entries[*idx].command.as_str())
            .collect();
        assert_eq!(labels, ["cargo build"]);
    }

    #[test]
    fn filtering_a_bounded_preview_finds_an_older_command() {
        let root = tempfile::tempdir().unwrap();
        let store = history41::open(&root.path().join("history.sqlite3")).unwrap();
        let command = "marker only-old-sentinel";
        for index in 0..=HISTORY_DELETION_PREVIEW_LIMIT {
            history41::store_command(
                &store,
                history41::StoreCommandRequest {
                    cwd: root.path().join(index.to_string()),
                    command: if index == 0 { command } else { "marker pwd" }.to_owned(),
                    retention: history41::HistoryRetention {
                        max_entries_per_cwd: 1,
                        max_global_entries: 1,
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let mut view = HistoryDeletionState::from(history_deletion_preview(&store).unwrap());
        assert_eq!(view.displayed.len(), HISTORY_DELETION_PREVIEW_LIMIT);
        assert!(view.entries.iter().all(|entry| entry.command != command));

        let mut reference = history_deletion_view(history41::all_commands(&store).unwrap());
        set_history_deletion_query(&mut reference, "marker".into());
        set_history_deletion_query(&mut view, "marker".into());
        assert!(view.truncated_matches);
        assert_eq!(
            view.displayed_selection().into_keys(),
            reference.displayed_selection().into_keys()[..HISTORY_DELETION_MATCH_LIMIT],
        );

        set_history_deletion_query(&mut view, String::new());
        assert!(!view.truncated_matches);
        assert!(view.entries.iter().all(|entry| entry.command != command));

        set_history_deletion_query(&mut view, command.to_owned());
        assert_eq!(view.displayed.len(), 1);
        assert_eq!(view.entries[view.displayed[0]].command, command);
        let outcome =
            history41::delete_entries(&store, &view.displayed_selection().into_keys()).unwrap();
        assert_eq!(outcome.deleted_entries, 1);
        assert_eq!(outcome.deleted_rows, 1);
    }

    #[test]
    fn history_deletion_does_not_match_across_duplicate_paths() {
        let root = tempfile::tempdir().unwrap();
        let store = history41::open(&root.path().join("history.sqlite3")).unwrap();
        for command in ["echo hello", "pwd"] {
            history41::store_command(
                &store,
                history41::StoreCommandRequest {
                    command: command.into(),
                    cwd: "/home/alice".into(),
                    submitted_at: std::time::UNIX_EPOCH,
                    retention: history41::HistoryRetention::default(),
                    ignore_leading_space: true,
                },
            )
            .unwrap();
        }
        let mut view = history_deletion_view(history41::all_commands(&store).unwrap());

        set_history_deletion_query(&mut view, "echo".into());

        let [idx] = view.displayed.as_slice() else {
            panic!("expected only the matching command");
        };
        assert_eq!(view.entries[*idx].command, "echo hello");
    }

    #[test]
    fn history_deletion_scroll_clamps_to_visible_entries() {
        let mut view = history_deletion_test_view();

        scroll_history_deletion_view(&mut view, 100, 1);
        assert_eq!(view.render.scroll, 1);
        scroll_history_deletion_view(&mut view, -100, 1);
        assert_eq!(view.render.scroll, 0);
    }

    #[test]
    fn scrolling_a_large_match_set_reuses_the_rendered_rows() {
        let mut view = history_deletion_test_view();
        view.entries = view.entries.iter().cloned().cycle().take(10_000).collect();
        set_history_deletion_query(&mut view, "cargo".into());

        let first = view.render_view();
        scroll_history_deletion_view(&mut view, 10, 4);
        let scrolled = view.render_view();
        assert_eq!(scrolled.scroll, 10);
        assert!(std::ptr::eq(scrolled.rows(), first.rows()));
        assert_eq!(scrolled.rows().len(), 10_000);
        assert_eq!(view.displayed.len(), 10_000);
        assert_eq!(view.entries[view.displayed[4_999]].command, "cargo build");
        assert_eq!(view.entries[view.displayed[5_000]].command, "cargo test");

        let (mut host, events) = super::super::test_support::headless_host();
        let input_state = Arc::clone(&host.render.input_state);
        let entries = Arc::clone(&view.entries);
        host.modals.history_deletion.open(view);
        crate::window_host::history_actions::publish_history_deletion(&mut host);
        super::super::history_actions::update_history_deletion_query(&mut host, |query| {
            assert!(input_state.try_lock().is_some());
            *query = "build".into();
        });
        super::super::history_actions::finish_pending_history_filters(&mut host, &events);

        let state = input_state.lock();
        let view = host.modals.history_deletion.state().unwrap();
        let Some(super::super::state::HistoryDeletionSlot::Open(filtered)) =
            &state.modals.history_deletion
        else {
            panic!("expected history deletion results");
        };
        assert!(Arc::ptr_eq(&entries, &view.entries));
        assert_eq!(view.displayed.len(), 5_000);
        assert_eq!(filtered.rows().len(), view.displayed.len());
        for (row, &idx) in filtered.rows().iter().zip(view.displayed.iter()) {
            assert_eq!(view.entries[idx].command, "cargo build");
            assert!(Arc::ptr_eq(row, &view.entries[idx].row));
        }
        assert_eq!(filtered.scroll, 0);
    }

    #[cfg(unix)]
    #[test]
    fn history_deletion_matches_the_logical_alias_and_keeps_the_physical_key() {
        let dir = tempfile::tempdir().unwrap();
        let physical = dir.path().join("physical");
        let alias = dir.path().join("submitted-alias");
        std::fs::create_dir(&physical).unwrap();
        std::os::unix::fs::symlink(&physical, &alias).unwrap();
        let store = history41::open(&dir.path().join("history.sqlite3")).unwrap();
        history41::store_command(
            &store,
            history41::StoreCommandRequest {
                command: "cargo build".into(),
                cwd: alias,
                submitted_at: std::time::SystemTime::now(),
                retention: history41::HistoryRetention::default(),
                ignore_leading_space: true,
            },
        )
        .unwrap();

        let mut view = history_deletion_view(history41::all_commands(&store).unwrap());
        set_history_deletion_query(&mut view, "physical submitted-alias".into());
        assert!(view.displayed.is_empty());
        set_history_deletion_query(&mut view, "cargo submitted-alias".into());
        let [idx] = view.displayed.as_slice() else {
            panic!("expected one reviewed command")
        };
        let entry = &view.entries[*idx];
        assert!(entry.cwd.ends_with("/physical"));
        assert_eq!(
            history41::delete_entries(&store, std::slice::from_ref(&entry.key))
                .unwrap()
                .deleted_entries,
            1
        );
        assert!(history41::all_commands(&store).unwrap().is_empty());
    }

    fn history_deletion_test_view() -> HistoryDeletionState {
        let root = std::env::temp_dir().join(format!(
            "term41-history-deletion-view-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        let store = history41::open(&root.join("history.sqlite3")).unwrap();
        for (idx, command) in ["cargo build", "cargo test"].into_iter().enumerate() {
            history41::store_command(
                &store,
                history41::StoreCommandRequest {
                    command: command.to_owned(),
                    cwd: root.join("a"),
                    submitted_at: std::time::UNIX_EPOCH + Duration::from_secs(idx as u64 + 1),
                    retention: history41::HistoryRetention::default(),
                    ignore_leading_space: true,
                },
            )
            .unwrap();
        }
        let entries = history41::all_commands(&store).unwrap();
        let _ = std::fs::remove_dir_all(root);
        history_deletion_view(entries)
    }
}
