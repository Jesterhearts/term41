use super::HistoryConfirmation;
use super::HistoryConfirmationView;
#[cfg(test)]
use super::RenderRuntime;
use super::ViewId;
use super::WindowHost;
use super::WindowMessage;
use super::history_deletion::HistoryDeletionLoad;
use super::history_deletion::HistoryDeletionPreview;
use super::history_deletion::HistoryDeletionState;
use super::history_deletion::HistoryFilterJob;
use super::history_deletion::HistoryFilterResult;
use super::history_deletion::apply_history_filter_matches;
use super::history_deletion::filter_history_deletion;
use super::history_deletion::history_deletion_preview;
use super::history_deletion::scroll_history_deletion_rows;
use super::state::Confirmation;
use super::state::HistoryDeletionSlot;
#[cfg(test)]
use crate::history_runtime;
use crate::window_host::CommandMessage;
use crate::window_host::interaction::show_toast;

#[cfg(test)]
pub(crate) fn history_deletion_is_open(render: &RenderRuntime) -> bool {
    matches!(
        render.input_state.lock().history_deletion,
        Some(HistoryDeletionSlot::Open(_))
    )
}

pub(super) fn history_deletion_is_opening(host: &WindowHost) -> bool {
    host.modals.history_deletion_opening
}

pub(super) fn publish_history_deletion(host: &mut WindowHost) {
    let view = host
        .modals
        .history_deletion
        .as_ref()
        .map(|history| HistoryDeletionSlot::Open(history.render_view()));
    host.set_history_deletion_view(view);
}

pub(crate) fn update_history_deletion_query(
    host: &mut WindowHost,
    update: impl FnOnce(&mut String),
) {
    let Some(history) = host.modals.history_deletion.as_mut() else {
        return;
    };
    let mut query = history.query().to_owned();
    update(&mut query);
    if query == history.query() {
        return;
    }
    history.set_pending_query(query);
    if matches!(
        history.load,
        HistoryDeletionLoad::Ready | HistoryDeletionLoad::Filtering(_)
    ) {
        let generation = host.modals.invalidate_history_lookup();
        host.modals.history_deletion.as_mut().unwrap().load =
            HistoryDeletionLoad::Filtering(generation);
    }
    start_history_deletion_filter(host);
    publish_history_deletion(host);
}

fn start_history_deletion_filter(host: &mut WindowHost) {
    // Keep only the latest requested query while a job runs. The slot is
    // released by the reply even if the user closes or refreshes the dialog.
    if host.modals.history_filter_in_flight.is_some() {
        return;
    }
    let Some(history) = host.modals.history_deletion.as_mut() else {
        return;
    };
    let HistoryDeletionLoad::Filtering(generation) = history.load else {
        return;
    };
    let job = HistoryFilterJob::new(history);
    let scorer = host.modals.history_filter_scorer.take();
    let proxy = host.render.event_proxy.clone();
    match runtime41::spawn_blocking_owned((job, scorer), move |(job, scorer)| {
        let result = filter_history_deletion(job, scorer);
        proxy.send_event(WindowMessage::Command(
            CommandMessage::HistoryDeletionFiltered(generation, result),
        ));
    }) {
        Ok(_) => host.modals.history_filter_in_flight = Some(generation),
        Err((error, (_, scorer))) => {
            debug!("could not start history filter: {error}");
            host.modals.history_filter_scorer = scorer;
            history.load = HistoryDeletionLoad::Stale;
            publish_history_deletion(host);
            show_toast(host, "Could not schedule persistent history filtering");
        }
    }
}

pub(super) fn finish_history_deletion_filter(
    host: &mut WindowHost,
    generation: u64,
    filtered: HistoryFilterResult,
) {
    if host.modals.history_filter_in_flight != Some(generation) {
        return;
    }
    host.modals.history_filter_in_flight = None;
    host.modals.history_filter_scorer = filtered.scorer;
    if !host
        .modals
        .history_deletion
        .as_ref()
        .is_some_and(|history| history.load == HistoryDeletionLoad::Filtering(generation))
    {
        start_history_deletion_filter(host);
        return;
    }
    let history = host.modals.history_deletion.as_mut().unwrap();
    match filtered.matches {
        Ok(matches) => {
            let truncated = matches.truncated;
            apply_history_filter_matches(history, matches);
            publish_history_deletion(host);
            if truncated {
                show_toast(
                    host,
                    "Showing the best 4,000 matches. Narrow the filter to find others.",
                );
            }
        }
        Err(error) => {
            debug!("persistent command history query failed: {error}");
            history.load = HistoryDeletionLoad::Stale;
            publish_history_deletion(host);
            show_toast(host, "Could not load persistent history");
        }
    }
}

pub(crate) enum HistoryDeletionScroll {
    Lines(isize),
    Page { forward: bool },
    Text(renderer41::HistoryDeletionPan),
}

pub(crate) fn scroll_host_history_deletion(
    host: &mut WindowHost,
    scroll: HistoryDeletionScroll,
) {
    let Some(history) = host
        .modals
        .history_deletion
        .as_mut()
        .filter(|history| history.load == HistoryDeletionLoad::Ready)
    else {
        return;
    };
    let mut state = host.render.input_state.lock();
    let geometry = super::consent_geometry(&state, host.metrics.window_size);
    let Some(HistoryDeletionSlot::Open(view)) = state.history_deletion.as_mut() else {
        return;
    };
    let visible_rows = renderer41::overlay::history_deletion_visible_rows(geometry);
    match scroll {
        HistoryDeletionScroll::Text(pan) => {
            if !view.pan_text(geometry, pan) {
                return;
            }
        }
        HistoryDeletionScroll::Lines(delta) => {
            scroll_history_deletion_rows(view, delta, visible_rows)
        }
        HistoryDeletionScroll::Page { forward } => {
            let rows = visible_rows as isize;
            scroll_history_deletion_rows(view, if forward { rows } else { -rows }, visible_rows);
        }
    }
    // Keep the published acknowledgment, which a resize may have invalidated.
    history.render = view.clone();
    drop(state);
    super::mouse::cancel_overlay_mouse_press(&mut host.mouse);
    host.notify_interaction_changed();
}

pub(crate) fn open_clear_all_history_confirmation(host: &mut WindowHost) {
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearAll));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        "Clear all history?".to_owned(),
        "Enter clears all persistent command history. Escape cancels.".to_owned(),
    )));
}

pub(crate) fn open_clear_directory_history_confirmation(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let Some((cwd, physical)) = target
        .terminal
        .lock()
        .shell_prompt_directory()
        .map(|(logical, physical)| (logical.to_owned(), physical.to_owned()))
    else {
        show_toast(host, "Verified local directory is not available");
        return;
    };
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearDirectory(
        history41::DirectoryKey::from_physical_path(&physical),
    )));
    // Path debug formatting escapes invalid bytes without conflating them.
    let directory = if cwd == physical {
        format!("{cwd:?}")
    } else {
        format!("{cwd:?} ({physical:?})")
    };
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        "Clear directory history?".to_owned(),
        format!("Enter clears persistent history for {directory}. Escape cancels."),
    )));
}

pub(crate) fn open_history_deletion(host: &mut WindowHost) {
    host.modals.history_deletion = None;
    host.set_history_deletion_view(Some(HistoryDeletionSlot::Opening));
    let generation = host.modals.invalidate_history_lookup();
    if !queue_history_deletion_load(host, generation) {
        host.dismiss_history_deletion();
        show_toast(host, "Could not schedule persistent history lookup");
    }
}

fn queue_history_deletion_load(
    host: &WindowHost,
    generation: u64,
) -> bool {
    let proxy = host.render.event_proxy.clone();
    host.command.history_writer.submit(move |store| {
        let preview = store
            .map_err(|error| format!("Persistent history is not available: {error}"))
            .and_then(|store| {
                history_deletion_preview(store).map_err(|error| {
                    debug!("persistent command history query failed: {error}");
                    "Could not load persistent history".to_owned()
                })
            });
        proxy.send_event(WindowMessage::Command(CommandMessage::AllHistoryLoaded(
            generation, preview,
        )));
    })
}

pub(crate) fn refresh_history_deletion(host: &mut WindowHost) {
    if history_deletion_is_opening(host) {
        open_history_deletion(host);
        return;
    }
    if host.modals.history_deletion.is_none() {
        return;
    }
    let generation = host.modals.invalidate_history_lookup();
    let queued = queue_history_deletion_load(host, generation);
    host.modals.history_deletion.as_mut().unwrap().load = if queued {
        HistoryDeletionLoad::Pending(generation)
    } else {
        HistoryDeletionLoad::Stale
    };
    publish_history_deletion(host);
    if matches!(
        host.modals.confirmation,
        Some(Confirmation::History(HistoryConfirmation::DeleteEntries(_)))
    ) {
        host.modals.confirmation = None;
        host.set_history_confirmation_view(None);
        crate::window_host::modals::advance_pending_modals(host);
    }
    if !queued {
        show_toast(host, "Could not schedule persistent history lookup");
    }
}

pub(crate) fn show_history_deletion(
    host: &mut WindowHost,
    generation: u64,
    loaded: Result<HistoryDeletionPreview, String>,
) {
    if let Some(history) = host.modals.history_deletion.as_mut() {
        if history.load != HistoryDeletionLoad::Pending(generation) {
            return;
        }
        let mut refreshed = match loaded {
            Ok(refreshed) => HistoryDeletionState::from(refreshed),
            Err(message) => {
                history.load = HistoryDeletionLoad::Stale;
                publish_history_deletion(host);
                show_toast(host, message);
                return;
            }
        };
        if !history.query().is_empty() {
            refreshed.set_pending_query(history.query().to_owned());
            refreshed.load =
                HistoryDeletionLoad::Filtering(host.modals.invalidate_history_lookup());
        }
        host.modals.history_deletion = Some(refreshed);
        start_history_deletion_filter(host);
        publish_history_deletion(host);
        host.notify_interaction_changed();
        return;
    }
    if !history_deletion_is_opening(host) || generation != host.modals.history_lookup_generation {
        return;
    }
    match loaded {
        Ok(preview) if !preview.is_empty() => {
            let history = HistoryDeletionState::from(preview);
            let has_older_entries = history.has_older_entries();
            host.modals.history_deletion = Some(history);
            publish_history_deletion(host);
            if has_older_entries {
                show_toast(
                    host,
                    "Showing the newest 4,000 entries. Type to search all history.",
                );
            }
        }
        Ok(_) => {
            host.dismiss_history_deletion();
            show_toast(host, "Persistent history is empty");
        }
        Err(message) => {
            host.dismiss_history_deletion();
            show_toast(host, message);
        }
    }
}

pub(crate) fn close_history_deletion(host: &mut WindowHost) {
    host.dismiss_history_deletion();
}

pub(crate) fn submit_history_mutation(
    host: &mut WindowHost,
    confirmation: HistoryConfirmation,
) {
    let proxy = host.render.event_proxy.clone();
    let cancel_cleanup = host.command.history_writer.cleanup_cancellation();
    let queued = host.command.history_writer.submit(move |store| {
        let result = store
            .map_err(|error| format!("Persistent history is not available: {error}"))
            .and_then(|store| mutate_history(store, confirmation, cancel_cleanup));
        if result.is_ok() {
            proxy.history_changed();
        }
        proxy.send_event(WindowMessage::Command(
            CommandMessage::HistoryMutationFinished(result),
        ));
    });
    if !queued {
        show_toast(host, "Could not schedule persistent history change");
    }
}

fn mutate_history(
    store: &history41::HistoryStore,
    confirmation: HistoryConfirmation,
    cancel_cleanup: impl FnMut() -> bool + Send + 'static,
) -> Result<String, String> {
    let deleting_entries = matches!(&confirmation, HistoryConfirmation::DeleteEntries(_));
    let result = match confirmation {
        HistoryConfirmation::ClearAll => {
            history41::clear_all_with_cleanup_cancel(store, cancel_cleanup)
        }
        HistoryConfirmation::ClearDirectory(key) => history41::clear_directory(store, &key),
        HistoryConfirmation::DeleteEntries(selection) => {
            history41::delete_entries(store, &selection.into_keys())
        }
    };
    let outcome = result.map_err(|error| {
        debug!("persistent command history change failed: {error}");
        "Could not change persistent history".to_owned()
    })?;
    let message = if deleting_entries {
        format!("Deleted {} history entries", outcome.deleted_entries)
    } else {
        "History cleared".to_owned()
    };
    if let Some(error) = outcome.cleanup_error {
        debug!("persistent history cleanup failed after deletion: {error}");
        return Ok(format!("{message}, but database cleanup failed"));
    }
    Ok(message)
}

pub(crate) fn delete_displayed_history_entries(host: &mut WindowHost) {
    let Some(view) = host.modals.history_deletion.as_ref() else {
        return;
    };
    match view.load {
        HistoryDeletionLoad::Ready => {}
        HistoryDeletionLoad::Pending(_) | HistoryDeletionLoad::Filtering(_) => return,
        HistoryDeletionLoad::Stale => {
            refresh_history_deletion(host);
            return;
        }
    }
    if view.query().trim().is_empty() {
        show_toast(host, "Type a filter before reviewing history deletion");
        return;
    }
    if view.displayed.is_empty() {
        show_toast(host, "No matching history entries");
        return;
    }
    let (geometry, presented) = {
        let state = host.render.input_state.lock();
        let geometry = super::consent_geometry(&state, host.metrics.window_size);
        let presented = matches!(&state.history_deletion,
            Some(HistoryDeletionSlot::Open(view)) if view.was_presented_at(geometry));
        (geometry, presented)
    };
    if !presented {
        let message = if renderer41::overlay::history_deletion_visible_rows(geometry) == 0 {
            "Resize the window to review matching history entries"
        } else {
            "Review the matching history entries before pressing Enter"
        };
        show_toast(host, message);
        return;
    }
    let selection = view.displayed_selection();
    let truncated = view.truncated_matches;
    let count = selection.len();
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::DeleteEntries(
        selection,
    )));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        format!("Delete {count} history entries?"),
        if truncated {
            "Enter deletes only the listed matches. More matches remain. Escape cancels."
        } else {
            "Enter deletes the listed matches. Escape cancels."
        }
        .to_owned(),
    )));
}

#[cfg(test)]
pub(super) fn finish_pending_history_filters(
    host: &mut WindowHost,
    events: &std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
) {
    while host.modals.history_filter_in_flight.is_some() {
        let crate::app_events::AppEvent::Window(
            _,
            message @ WindowMessage::Command(CommandMessage::HistoryDeletionFiltered(..)),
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
    use std::path::Path;

    use config41::CommandEditorConfig;

    use super::super::history_deletion_view;
    use super::super::set_history_deletion_query;
    use super::*;
    #[test]
    fn history_scroll_and_text_pan_survive_republishing() {
        let (mut host, _) = super::super::headless_host();
        let root = tempfile::tempdir().unwrap();
        let store = history41::open(&root.path().join("history.sqlite3")).unwrap();
        for index in 0..20 {
            history41::store_command(
                &store,
                history41::StoreCommandRequest {
                    command: format!("echo {index} {}", "long argument ".repeat(12)),
                    cwd: root.path().to_owned(),
                    submitted_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(index + 1),
                    retention: history41::HistoryRetention::default(),
                    ignore_leading_space: true,
                },
            )
            .unwrap();
        }
        host.metrics.window_size = (320, 224);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        host.modals.history_deletion = Some(history_deletion_view(
            history41::all_commands(&store).unwrap(),
        ));
        publish_history_deletion(&mut host);

        scroll_host_history_deletion(&mut host, HistoryDeletionScroll::Lines(2));
        scroll_host_history_deletion(
            &mut host,
            HistoryDeletionScroll::Text(renderer41::HistoryDeletionPan::Columns(8)),
        );
        let offsets = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let Some(HistoryDeletionSlot::Open(view)) = &state.history_deletion else {
                panic!("history deletion view should be open");
            };
            (
                view.scroll,
                view.clone().pan_text(
                    super::super::geometry::consent_geometry(&state, host.metrics.window_size),
                    renderer41::HistoryDeletionPan::Edge { forward: false },
                ),
            )
        };
        assert_eq!(offsets(&host), (2, true));

        publish_history_deletion(&mut host);
        assert_eq!(offsets(&host), (2, true));
    }

    #[test]
    fn refreshing_stale_history_wakes_the_renderer_while_loading() {
        let (mut host, _) = super::super::headless_host();
        let directory = tempfile::tempdir().unwrap();
        let (events, _) = std::sync::mpsc::channel();
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                directory.path().join("history.sqlite3"),
                crate::app_events::WindowEventSender::Headless(events),
            );
        let mut history = history_deletion_view(Vec::new());
        history.load = HistoryDeletionLoad::Stale;
        host.modals.history_deletion = Some(history);
        publish_history_deletion(&mut host);
        host.render.thread_handle.take_redraw();

        refresh_history_deletion(&mut host);
        assert!(matches!(
            host.modals
                .history_deletion
                .as_ref()
                .map(|history| history.load),
            Some(HistoryDeletionLoad::Pending(_))
        ));
        assert!(host.render.thread_handle.take_redraw());
        host.command.history_writer.drain_and_join_for_test();
    }

    #[cfg(all(test, unix))]
    #[test]
    fn clearing_directory_history_requires_a_verified_local_report() {
        use terminal41::test_support::TestTerm;

        let root =
            std::env::temp_dir().join(format!("term41-clear-history-{}", std::process::id()));
        let cwd = root.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let store = history41::open(&root.join("history.sqlite3")).unwrap();
        history41::store_command(
            &store,
            history_runtime::store_request(
                "keep me".into(),
                cwd.clone(),
                &CommandEditorConfig::default(),
            ),
        )
        .unwrap();
        let (mut host, _) = super::super::test_support::headless_host();
        let id = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        term.process(format!("\x1b]7;file://remote{}\x07", cwd.display()).as_bytes());
        term.process(b"\x1b]133;A\x07\x1b]133;B;term41=test-token\x07");
        let (endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, term.inner, "exec cat");
        let terminal = endpoint.terminal.clone();
        host.input.endpoints.insert(id, endpoint);
        open_clear_directory_history_confirmation(&mut host, id);
        assert!(host.modals.confirmation.is_none());
        assert_eq!(history41::all_commands(&store).unwrap().len(), 1);

        let local = root.join("local-link");
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        history41::store_command(
            &store,
            history_runtime::store_request(
                "other directory".into(),
                other.clone(),
                &CommandEditorConfig::default(),
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&cwd, &local).unwrap();
        terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal.lock(),
            format!(
            "\x1b]7;file://localhost{}\x07\x1b]133;P;term41=test-token;file://localhost{}\x07\
             \x1b]133;A\x07\x1b]133;B;term41=test-token\x07",
            local.display(),
            std::fs::canonicalize(&cwd).unwrap().display()
        )
            .as_bytes(),
        );
        std::fs::remove_file(&local).unwrap();
        std::os::unix::fs::symlink(&other, &local).unwrap();
        open_clear_directory_history_confirmation(&mut host, id);
        let Some(Confirmation::History(confirmation)) = host.modals.confirmation.take() else {
            panic!("expected a confirmation for the local prompt directory");
        };
        mutate_history(&store, confirmation, || false).unwrap();
        let remaining = history41::all_commands(&store).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].command, "other directory");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(all(test, unix))]
    #[test]
    fn clearing_directory_history_displays_invalid_path_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        use terminal41::test_support::TestTerm;

        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let (mut host, _) = super::super::test_support::headless_host();
        for (id, name, uri_name, escaped) in [
            (ViewId(1), b"dir\xfe", "dir%FE", r"dir\xFE"),
            (ViewId(2), b"dir\xff", "dir%FF", r"dir\xFF"),
        ] {
            std::fs::create_dir(root.join(OsStr::from_bytes(name))).unwrap();
            let uri = format!("file://localhost{}/{uri_name}", root.display());
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("test-token"));
            term.process(
                format!(
                    "\x1b]7;{uri}\x07\x1b]133;P;term41=test-token;{uri}\x07\x1b]133;A\x07\x1b]133;\
                     B;term41=test-token\x07"
                )
                .as_bytes(),
            );
            let (endpoint, _pty, _reader) =
                super::super::test_support::test_pty(id, term.inner, "exec cat");
            host.input.endpoints.insert(id, endpoint);
            open_clear_directory_history_confirmation(&mut host, id);
            let state = host.render.input_state.lock();
            let confirmation = state.history_confirmation.as_ref().unwrap();
            assert!(
                confirmation
                    .message()
                    .ends_with(&format!("/{escaped}\". Escape cancels.")),
                "{}",
                confirmation.message(),
            );
        }
    }

    #[cfg(test)]
    #[test]
    fn history_mutation_uses_the_selected_snapshot_after_refiltering() {
        let dir = tempfile::tempdir().unwrap();
        let store = history41::open(&dir.path().join("history.sqlite3")).unwrap();
        let cwd = Path::new("/work");
        let directory_key = history41::DirectoryKey::from_physical_path(cwd);
        for command in ["cargo build", "cargo test"] {
            history41::store_command_in_directory(
                &store,
                history_runtime::store_request(
                    command.into(),
                    cwd.to_owned(),
                    &CommandEditorConfig::default(),
                ),
                directory_key.clone(),
            )
            .unwrap();
        }
        let mut view = history_deletion_view(history41::all_commands(&store).unwrap());
        set_history_deletion_query(&mut view, "build".into());
        let selection = view.displayed_selection();
        assert_eq!(selection.len(), 1);
        set_history_deletion_query(&mut view, "test".into());
        drop(view);

        let confirmation = HistoryConfirmation::DeleteEntries(selection);
        assert_eq!(
            mutate_history(&store, confirmation, || false).unwrap(),
            "Deleted 1 history entries"
        );
        let remaining = history41::all_commands(&store).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].command, "cargo test");
    }
}
