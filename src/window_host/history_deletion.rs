use std::sync::Arc;

use nucleo_matcher::Config as NucleoConfig;
use nucleo_matcher::Matcher;
use nucleo_matcher::Utf32Str;
use nucleo_matcher::pattern::AtomKind;
use nucleo_matcher::pattern::CaseMatching;
use nucleo_matcher::pattern::Normalization;
use nucleo_matcher::pattern::Pattern;

struct HistoryDeletionMatch {
    idx: usize,
    score: u32,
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

#[derive(Clone)]
pub(crate) struct HistoryDeletionView {
    pub(crate) load: HistoryDeletionLoad,
    pub(crate) entries: Arc<[HistoryDeletionEntry]>,
    pub(crate) displayed: Arc<Vec<usize>>,
    render: renderer41::HistoryDeletionView,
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

impl HistoryDeletionView {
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

    pub(crate) fn was_presented_at(
        &self,
        geometry: renderer41::card::ConsentGeometry,
    ) -> bool {
        self.load == HistoryDeletionLoad::Ready && self.render.was_presented_at(geometry)
    }

    pub(crate) fn pan_text(
        &mut self,
        geometry: renderer41::card::ConsentGeometry,
        pan: renderer41::HistoryDeletionPan,
    ) -> bool {
        self.render.pan_text(geometry, pan)
    }

    pub(crate) fn invalidate_presentation(&mut self) {
        self.render.invalidate_presentation();
    }
}

pub(crate) fn history_deletion_view(
    entries: Vec<history41::StoredHistoryEntry>
) -> HistoryDeletionView {
    let entries = entries
        .into_iter()
        .map(|entry| {
            let cwd = entry.directory_label();
            let logical_cwd = entry.cwd.to_string_lossy();
            let search_text = format!("{} {cwd}", entry.command);
            let logical_search_text =
                (logical_cwd != cwd).then(|| format!("{} {logical_cwd}", entry.command));
            let row = Arc::new(renderer41::HistoryDeletionRow::new(&entry.command, &cwd));
            HistoryDeletionEntry {
                search_text,
                logical_search_text,
                sort_key: entry.command.to_ascii_lowercase(),
                row,
                #[cfg(test)]
                command: entry.command,
                #[cfg(test)]
                cwd,
                key: entry.key,
            }
        })
        .collect();
    let mut view = HistoryDeletionView {
        load: HistoryDeletionLoad::Ready,
        entries,
        displayed: Arc::default(),
        render: renderer41::HistoryDeletionView::new(String::new(), Arc::default()),
    };
    set_history_deletion_query(&mut view, String::new());
    view
}

pub(crate) fn set_history_deletion_query(
    view: &mut HistoryDeletionView,
    query: String,
) {
    let displayed = history_deletion_displayed_entries(&query, &view.entries);
    let rows = displayed
        .iter()
        .map(|&idx| Arc::clone(&view.entries[idx].row))
        .collect();
    view.displayed = Arc::new(displayed);
    view.render = renderer41::HistoryDeletionView::new(query, rows);
    view.load = HistoryDeletionLoad::Ready;
}

fn history_deletion_displayed_entries(
    query: &str,
    entries: &[HistoryDeletionEntry],
) -> Vec<usize> {
    if query.is_empty() {
        return (0..entries.len()).collect();
    }
    fuzzy_history_deletion_entries(query, entries)
}

fn fuzzy_history_deletion_entries(
    query: &str,
    entries: &[HistoryDeletionEntry],
) -> Vec<usize> {
    let pattern = Pattern::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut matcher = history_deletion_matcher();
    let mut utf32_buf = Vec::new();
    let mut matches: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let mut score_path =
                |text: &str| pattern.score(Utf32Str::new(text, &mut utf32_buf), &mut matcher);
            // Match the full query against one spelling at a time.
            let mut score = score_path(&entry.search_text);
            if let Some(logical_text) = &entry.logical_search_text {
                score = score.max(score_path(logical_text));
            }
            score.map(|score| HistoryDeletionMatch { idx, score })
        })
        .collect();
    matches.sort_by(|left, right| history_deletion_match_order(left, right, entries));
    matches.into_iter().map(|matched| matched.idx).collect()
}

fn history_deletion_matcher() -> Matcher {
    let mut config = NucleoConfig::DEFAULT;
    config.prefer_prefix = true;
    Matcher::new(config)
}

fn history_deletion_match_order(
    left: &HistoryDeletionMatch,
    right: &HistoryDeletionMatch,
    entries: &[HistoryDeletionEntry],
) -> std::cmp::Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| entries[left.idx].sort_key.cmp(&entries[right.idx].sort_key))
}

pub(crate) fn scroll_history_deletion_view(
    view: &mut HistoryDeletionView,
    delta: isize,
    visible_rows: usize,
) {
    if visible_rows == 0 {
        return;
    }
    let max_scroll = view.displayed.len().saturating_sub(visible_rows);
    view.render.scroll = view.render.scroll.min(max_scroll);
    if delta < 0 {
        view.render.scroll = view.render.scroll.saturating_sub(delta.unsigned_abs());
    } else {
        view.render.scroll = view
            .render
            .scroll
            .saturating_add(delta as usize)
            .min(max_scroll);
    }
}

#[cfg(test)]
pub(super) fn finish_pending_history_filters(
    host: &mut super::WindowHost,
    events: &std::sync::mpsc::Receiver<crate::app::AppEvent>,
) {
    while host.modals.history_filter_in_flight.is_some() {
        let crate::app::AppEvent::Window(
            _,
            message @ super::WindowMessage::HistoryDeletionFiltered(..),
        ) = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
        else {
            panic!("expected a history filter reply");
        };
        host.handle_message(message).unwrap();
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
        input_state.lock().history_deletion = Some(view);
        super::super::history_actions::update_history_deletion_query(&mut host, |query| {
            assert!(input_state.try_lock().is_some());
            *query = "build".into();
        });
        finish_pending_history_filters(&mut host, &events);

        let state = input_state.lock();
        let view = state.history_deletion.as_ref().unwrap();
        let filtered = view.render_view();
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

    fn history_deletion_test_view() -> HistoryDeletionView {
        let root = std::env::temp_dir().join(format!(
            "term41-history-deletion-view-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        let store = history41::open(&root.join("history.sqlite3")).unwrap();
        for (idx, command) in ["cargo test", "cargo build"].into_iter().enumerate() {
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
