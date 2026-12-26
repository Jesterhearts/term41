use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use commands41::EditorSettings;
use commands41::PathCompletionCache;
use commands41::PathCompletionRequest;
use commands41::PathCompletionResult;
use commands41::PathCompletionSource;

use super::ViewId;
use super::WindowHost;
use super::WindowMessage;
use crate::window_host::CommandMessage;
use crate::window_host::command_runtime::refresh_command_editor_view;

pub(super) fn path_completion_request(
    host: &WindowHost,
    id: ViewId,
    settings: &EditorSettings,
) -> Option<PathCompletionRequest> {
    host.input
        .endpoints
        .get(&id)?
        .shell_editor
        .editor
        .path_completion_request(settings.into())
}

const MAX_PATH_SCANS: usize = 8;
const MAX_PATH_SCAN_FAILURES: u8 = 6;
const PATH_COMPLETION_BUDGET: Duration = Duration::from_millis(150);
const PATH_COMPLETION_ADMISSION_RETRY: Duration = Duration::from_millis(20);
const PATH_COMPLETION_REFRESH: Duration = Duration::from_secs(1);

static PATH_SCAN_DIRECTORIES: parking_lot::Mutex<Vec<PathBuf>> =
    parking_lot::Mutex::new(Vec::new());

struct PathScanSlot<'a> {
    scans: &'a parking_lot::Mutex<Vec<PathBuf>>,
    directory: PathBuf,
}

impl<'a> PathScanSlot<'a> {
    fn acquire(
        scans: &'a parking_lot::Mutex<Vec<PathBuf>>,
        directory: &Path,
    ) -> Option<Self> {
        let mut running = scans.lock();
        if running.len() >= MAX_PATH_SCANS || running.iter().any(|path| path == directory) {
            return None;
        }
        running.push(directory.to_owned());
        Some(Self {
            scans,
            directory: directory.to_owned(),
        })
    }
}

impl Drop for PathScanSlot<'_> {
    fn drop(&mut self) {
        let mut running = self.scans.lock();
        if let Some(index) = running.iter().position(|path| *path == self.directory) {
            running.swap_remove(index);
        }
    }
}

#[derive(Default)]
pub(crate) struct PathCompletions {
    desired: Option<(ViewId, PathCompletionRequest)>,
    listing: Option<(Instant, Arc<PathCompletionCache>)>,
    generation: u64,
    in_flight: Option<(u64, Instant)>,
    pending_until: Option<Instant>,
    unavailable: Option<Arc<PathCompletionResult>>,
    result: Option<Arc<PathCompletionResult>>,
    retries: u8,
    scan_at: Option<Instant>,
}

impl PathCompletions {
    pub(super) fn update(
        &mut self,
        id: ViewId,
        request: Option<PathCompletionRequest>,
    ) {
        let desired = request.map(|request| (id, request));
        if self.desired != desired {
            let same_directory = matches!((&self.desired, &desired),
                (Some((old_tab, old)), Some((tab, new)))
                    if old_tab == tab && old.directory() == new.directory());
            let listing = self.listing.take();
            self.clear();
            if same_directory {
                self.listing = listing;
            }
            if let Some((_, request)) = &desired {
                let now = Instant::now();
                self.unavailable = Some(Arc::new(request.clone().unavailable()));
                self.pending_until = Some(now + PATH_COMPLETION_BUDGET);
                self.scan_at = Some(now);
            }
            self.desired = desired;
        }
    }

    pub(super) fn clear(&mut self) {
        self.desired = None;
        self.listing = None;
        self.in_flight = None;
        self.pending_until = None;
        self.unavailable = None;
        self.result = None;
        self.retries = 0;
        self.scan_at = None;
    }

    pub(crate) fn source(
        &self,
        id: ViewId,
    ) -> PathCompletionSource {
        self.source_at(id, Instant::now())
    }

    fn source_at(
        &self,
        id: ViewId,
        now: Instant,
    ) -> PathCompletionSource {
        if self.desired.as_ref().is_none_or(|(tab, _)| *tab != id) {
            return PathCompletionSource::Background(None);
        }
        let result = self
            .result
            .as_ref()
            .filter(|_| self.scan_at.is_some_and(|at| at > now))
            .cloned()
            .or_else(|| {
                self.unavailable
                    .as_ref()
                    .filter(|_| self.pending_until.is_none_or(|until| now >= until))
                    .cloned()
            });
        PathCompletionSource::Background(result)
    }

    pub(crate) fn retry_exhausted_request(
        &mut self,
        id: ViewId,
    ) {
        if self.desired.as_ref().is_some_and(|(tab, _)| *tab == id)
            && self.retries == MAX_PATH_SCAN_FAILURES
        {
            let now = Instant::now();
            self.retries = 0;
            self.pending_until = Some(now + PATH_COMPLETION_BUDGET);
            self.scan_at = Some(now);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.scan_at
            .into_iter()
            .chain(self.in_flight.map(|(_, deadline)| deadline))
            .min()
    }

    fn expire(
        &mut self,
        now: Instant,
    ) -> bool {
        if self.pending_until.is_some_and(|until| now >= until)
            || self.in_flight.is_some_and(|(_, deadline)| now >= deadline)
        {
            self.defer_retry(now);
            true
        } else {
            false
        }
    }

    fn start(
        &mut self,
        now: Instant,
        scan: impl FnOnce(PathCompletionRequest, Instant, &PathCompletionCache) -> PathCompletionResult
        + Send
        + 'static,
        deliver: impl FnOnce(ViewId, u64, PathCompletionResult) + Send + 'static,
    ) -> std::io::Result<()> {
        self.expire(now);
        let Some((id, request)) = &self.desired else {
            return Ok(());
        };
        if self.scan_at.is_none_or(|at| at > now) {
            return Ok(());
        }
        self.result = None;
        let Some(slot) = PathScanSlot::acquire(&PATH_SCAN_DIRECTORIES, request.directory()) else {
            if let Some(until) = self.pending_until {
                self.scan_at = Some(until.min(now + PATH_COMPLETION_ADMISSION_RETRY));
            } else {
                self.defer_retry(now);
            }
            return Ok(());
        };
        let deadline = self.pending_until.unwrap_or(now + PATH_COMPLETION_BUDGET);
        // A worker must have its full budget before the listing expires.
        if self
            .listing
            .as_ref()
            .is_some_and(|(expires, _)| *expires < deadline)
        {
            self.listing = None;
        }
        let (_, cache) = self
            .listing
            .get_or_insert_with(|| (now + PATH_COMPLETION_REFRESH, Arc::default()));
        let cache = Arc::clone(cache);
        self.generation = self.generation.wrapping_add(1);
        let (id, generation, request) = (*id, self.generation, request.clone());
        runtime41::spawn_blocking(move || {
            let result = scan(request, deadline, &cache);
            drop(slot);
            deliver(id, generation, result);
        })?;
        self.scan_at = None;
        self.in_flight = Some((generation, deadline));
        Ok(())
    }

    fn finish(
        &mut self,
        id: ViewId,
        generation: u64,
        result: PathCompletionResult,
        now: Instant,
    ) -> bool {
        let Some((current_generation, deadline)) = self.in_flight else {
            return false;
        };
        if current_generation != generation
            || !self.desired.as_ref().is_some_and(|(tab, _)| *tab == id)
        {
            return false;
        }
        if now >= deadline || result.scan_failed() {
            self.defer_retry(now);
        } else {
            let refresh_at = self
                .listing
                .as_ref()
                .map_or(now + PATH_COMPLETION_REFRESH, |(expires, _)| *expires);
            self.in_flight = None;
            // Tab can arrive after the result expires but before the worker
            // starts.
            self.pending_until = Some(refresh_at + PATH_COMPLETION_BUDGET);
            self.retries = 0;
            self.scan_at = Some(refresh_at);
            self.result = Some(Arc::new(result));
        }
        true
    }

    fn defer_retry(
        &mut self,
        now: Instant,
    ) {
        self.in_flight = None;
        self.pending_until = None;
        self.result = None;
        self.listing = None;
        let delay = Duration::from_millis(100 << self.retries);
        self.retries += 1;
        self.scan_at = (self.retries < MAX_PATH_SCAN_FAILURES).then(|| now + delay);
    }
}

pub(super) fn start_path_completion(
    host: &mut WindowHost,
    now: Instant,
) {
    let proxy = host.render.event_proxy.clone();
    if let Err(error) = host.command.path_completions.start(
        now,
        PathCompletionRequest::scan_until_cached,
        move |tab_id, generation, result| {
            proxy.send_event(WindowMessage::Command(
                CommandMessage::PathCompletionLoaded {
                    tab_id,
                    generation,
                    result,
                },
            ));
        },
    ) {
        warn!("could not start path completion: {error}");
        host.command.path_completions.defer_retry(now);
    }
}

pub(super) fn tick_path_completion(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let paths = &mut host.command.path_completions;
    if paths.deadline().is_some_and(|at| at <= now) {
        let refresh = paths.expire(now) || paths.result.is_some();
        start_path_completion(host, now);
        if refresh {
            refresh_command_editor_view(host);
        }
    }
    host.command.path_completions.deadline()
}

pub(crate) fn finish_path_completion(
    host: &mut WindowHost,
    id: ViewId,
    generation: u64,
    result: PathCompletionResult,
) {
    if host
        .command
        .path_completions
        .finish(id, generation, result, Instant::now())
    {
        refresh_command_editor_view(host);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use commands41::CommandEditor;
    use commands41::apply_input;
    #[cfg(unix)]
    use config41::CommandEditorConfig;
    #[cfg(unix)]
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::NamedKey;

    use super::super::command_editor_view;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;
    #[cfg(unix)]
    use crate::window_host::command_editor::command_editor_view_context;
    #[cfg(unix)]
    use crate::window_host::command_runtime::command_editor_config;
    #[cfg(unix)]
    use crate::window_host::command_runtime::command_editor_settings_for_view;
    #[cfg(unix)]
    use crate::window_host::command_runtime::prepare_command_editor_settings;
    #[cfg(all(test, unix))]
    #[test]
    fn fish_path_completion_uses_the_same_quoting_for_the_scan_and_editor() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(r"file-\\name"), b"").unwrap();
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("path-test"));
        term.process(
            format!(
            "\x1b]7;file://localhost{0}\x07\x1b]133;P;term41=path-test;file://localhost{0}\x07\
             \x1b]133;A\x07\x1b]133;B;term41=path-test\x07",
            root.path().display()
        )
            .as_bytes(),
        );
        let context = command_editor_view_context(&term.inner).unwrap();
        let (mut host, _events) = super::super::test_support::headless_host();
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, term.inner, "exec cat");
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        commands41::apply_input(
            &mut endpoint.shell_editor.editor,
            commands41::EditorInput::Insert("cat 'file-".into()),
            &EditorSettings::default(),
        );
        host.input.endpoints.insert(id, endpoint);

        let mut settings = prepare_command_editor_settings(
            &mut host,
            id,
            &CommandEditorConfig::default(),
            context,
            false,
        )
        .unwrap();
        let request = path_completion_request(&host, id, &settings).unwrap();
        settings.path_completion = PathCompletionSource::Background(Some(Arc::new(request.scan())));
        assert_eq!(
            host.input.endpoints[&id]
                .shell_editor
                .editor
                .view(&settings)
                .completion
                .as_deref(),
            Some(r"\\\\name")
        );
    }

    #[cfg(all(test, unix))]
    #[test]
    fn relative_completion_uses_the_directory_captured_before_a_link_swap() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        use terminal41::test_support::TestTerm;

        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        for (dir, name) in [(&first, "one"), (&second, "two")] {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join(format!("file-{name}")), b"").unwrap();
            let tool = dir.join("bin").join(format!("tool-{name}"));
            std::fs::write(&tool, b"").unwrap();
            std::fs::set_permissions(tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let logical = root.path().join("current");
        symlink(&first, &logical).unwrap();
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("path-test"));
        term.process(
            format!(
            "\x1b]7;file://localhost{}\x07\x1b]133;P;term41=path-test;file://localhost{}\x07\
             \x1b]133;A\x07\x1b]133;B;term41=path-test\x07",
            logical.display(),
            first.display(),
        )
            .as_bytes(),
        );
        std::fs::remove_file(&logical).unwrap();
        symlink(&second, &logical).unwrap();

        let (mut host, events) = super::super::test_support::headless_host();
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, term.inner, "exec cat");
        endpoint.launch.environment = Some(vec![("PATH".into(), "bin".into())].into());
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                root.path().join("history.sqlite3"),
                crate::app_events::WindowEventSender::discarded_for_test(),
            );
        commands41::apply_input(
            &mut endpoint.shell_editor.editor,
            commands41::EditorInput::Insert("cat ./file-".into()),
            &EditorSettings::default(),
        );
        host.input.endpoints.insert(id, endpoint);
        let context =
            command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
        let scan_settings = prepare_command_editor_settings(
            &mut host,
            id,
            &CommandEditorConfig::default(),
            context,
            false,
        )
        .unwrap();
        let request = path_completion_request(&host, id, &scan_settings).unwrap();
        let completions = request.scan();
        let context =
            command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
        let settings = EditorSettings {
            current_dir: Some(first.clone()),
            path_completion: PathCompletionSource::Background(Some(Arc::new(completions))),
            ..EditorSettings::default()
        };
        assert_eq!(
            host.input.endpoints[&id]
                .shell_editor
                .editor
                .view(&settings)
                .completion
                .as_deref(),
            Some("one"),
        );

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&id].terminal.lock(),
            format!(
            "\x1b]7;file://localhost{0}\x07\x1b]133;P;term41=path-test;file://localhost{0}\x07\
             \x1b]133;A\x07\x1b]133;B;term41=path-test\x07",
            second.display()
        )
            .as_bytes(),
        );
        let current =
            command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
        assert_eq!(current.filesystem_dir(), Some(second.as_path()));
        let config = CommandEditorConfig {
            deep_history_integration: false,
            ..Default::default()
        };
        let settings =
            prepare_command_editor_settings(&mut host, id, &config, context.clone(), false)
                .unwrap();
        assert_eq!(settings.current_dir.as_deref(), Some(first.as_path()));
        let mut catalog = None;
        for _ in 0..2 {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                crate::app_events::AppEvent::Window(
                    _,
                    WindowMessage::Command(CommandMessage::CatalogLoaded(loaded)),
                ) => {
                    catalog = Some(loaded);
                }
                crate::app_events::AppEvent::Window(
                    _,
                    WindowMessage::Command(CommandMessage::RecentHistoryLoaded { key, entries }),
                ) => {
                    assert_eq!(key.cwd, first);
                    assert!(key.physical);
                    host.handle_message(WindowMessage::Command(
                        CommandMessage::RecentHistoryLoaded { key, entries },
                    ))
                    .unwrap();
                }
                _ => panic!("expected a command catalog or history result"),
            }
        }
        let catalog = catalog.unwrap();
        assert!(catalog.names().iter().any(|name| name == "tool-one"));
        assert!(!catalog.names().iter().any(|name| name == "tool-two"));
        host.handle_message(WindowMessage::Command(CommandMessage::CatalogLoaded(
            catalog,
        )))
        .unwrap();
        let cached =
            prepare_command_editor_settings(&mut host, id, &config, context, false).unwrap();
        assert!(cached.command_words.iter().any(|name| name == "tool-one"));
    }

    #[cfg(test)]
    #[track_caller]
    fn start_test_scan(
        paths: &mut PathCompletions,
        now: Instant,
    ) -> std::sync::mpsc::Receiver<(ViewId, u64, PathCompletionResult)> {
        let (send, receive) = std::sync::mpsc::channel();
        paths
            .start(
                now,
                PathCompletionRequest::scan_until_cached,
                move |id, generation, result| {
                    send.send((id, generation, result)).unwrap();
                },
            )
            .unwrap();
        receive
    }

    #[cfg(test)]
    #[test]
    fn path_scan_reuses_a_listing_without_extending_its_refresh_deadline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha"), []).unwrap();
        let settings = EditorSettings {
            current_dir: Some(dir.path().to_owned()),
            path_completion: PathCompletionSource::Background(None),
            ..Default::default()
        };
        let mut editor = commands41::CommandEditor::new();
        let mut paths = PathCompletions::default();
        let id = ViewId(1);
        let run = |paths: &mut PathCompletions| {
            let now = paths.scan_at.unwrap();
            let receive = start_test_scan(paths, now);
            let (id, generation, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!result.scan_failed() && !result.is_empty());
            assert!(paths.finish(id, generation, result, now));
        };
        commands41::apply_input(
            &mut editor,
            commands41::EditorInput::Insert("cat ./a".into()),
            &settings,
        );
        paths.update(id, editor.path_completion_request((&settings).into()));
        run(&mut paths);
        let (expires, cache) = paths.listing.clone().unwrap();
        commands41::apply_input(
            &mut editor,
            commands41::EditorInput::Insert("l".into()),
            &settings,
        );
        paths.update(id, editor.path_completion_request((&settings).into()));
        assert!(matches!(
            paths.source(id),
            PathCompletionSource::Background(None)
        ));
        run(&mut paths);
        assert!(Arc::ptr_eq(&cache, &paths.listing.as_ref().unwrap().1));
        assert_eq!(paths.scan_at, Some(expires));
        run(&mut paths);
        assert!(!Arc::ptr_eq(&cache, &paths.listing.as_ref().unwrap().1));
    }

    #[cfg(test)]
    #[test]
    fn a_path_scan_can_recover_without_changing_the_request() {
        use commands41::CommandEditor;
        use commands41::EditorInput;
        use commands41::apply_input;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("missing");
        let settings = EditorSettings {
            current_dir: Some(directory.clone()),
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./f".into()),
            &settings,
        );
        let request = editor.path_completion_request((&settings).into()).unwrap();
        let id = ViewId(1);
        let mut paths = PathCompletions::default();
        paths.update(id, Some(request.clone()));
        for _ in 0..MAX_PATH_SCAN_FAILURES {
            let now = paths.scan_at.unwrap();
            let receive = start_test_scan(&mut paths, now);
            let (id, generation, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(result.scan_failed());
            assert!(paths.finish(id, generation, result, now));
        }
        assert!(paths.scan_at.is_none());
        let failed_settings = EditorSettings {
            path_completion: paths.source(id),
            ..settings.clone()
        };
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &failed_settings),
            commands41::EditOutcome::NoCompletion
        );
        paths
            .start(
                Instant::now(),
                |_, _, _| panic!("automatic retries are exhausted"),
                |_, _, _| {},
            )
            .unwrap();
        assert!(paths.in_flight.is_none());

        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("file"), b"").unwrap();
        paths.retry_exhausted_request(id);
        let now = paths.scan_at.unwrap();
        let retry_settings = EditorSettings {
            path_completion: paths.source_at(id, now),
            ..settings.clone()
        };
        assert_eq!(
            apply_input(&mut editor, EditorInput::Complete, &retry_settings),
            commands41::EditOutcome::CompletionPending
        );
        let receive = start_test_scan(&mut paths, now);
        let (id, generation, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!result.scan_failed());
        assert!(paths.finish(id, generation, result, now));
        let recovered_settings = EditorSettings {
            path_completion: paths.source_at(id, now),
            ..settings
        };
        assert_eq!(
            editor.view(&recovered_settings).completion.as_deref(),
            Some("ile")
        );
    }

    #[cfg(test)]
    #[test]
    fn a_path_scan_refreshes_after_a_rename_without_resetting_an_active_cycle() {
        use commands41::CommandEditor;
        use commands41::EditorInput;
        use commands41::apply_input;

        let dir = tempfile::tempdir().unwrap();
        let mut settings = EditorSettings {
            current_dir: Some(dir.path().to_owned()),
            ..Default::default()
        };
        for name in ["food", "foot"] {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cat ./foo".into()),
            &settings,
        );
        let mut paths = PathCompletions::default();
        let id = ViewId(1);
        let request = editor.path_completion_request((&settings).into()).unwrap();
        paths.update(id, Some(request.clone()));
        let now = Instant::now();
        let receive = start_test_scan(&mut paths, now);
        let (id, generation, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(paths.finish(id, generation, result, now));
        assert_eq!(paths.scan_at, Some(now + PATH_COMPLETION_REFRESH));
        settings.path_completion = paths.source_at(id, now);
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("d")
        );
        apply_input(&mut editor, EditorInput::Complete, &settings);
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("t")
        );

        std::fs::rename(dir.path().join("foot"), dir.path().join("foo-new")).unwrap();
        paths.update(id, Some(request));
        let refresh_at = paths.scan_at.unwrap();
        let mut fresh_editor = editor.clone();
        fresh_editor.invalidate_completions();
        settings.path_completion = paths.source_at(id, refresh_at);
        assert_eq!(
            apply_input(&mut fresh_editor, EditorInput::Complete, &settings),
            commands41::EditOutcome::CompletionPending,
        );
        let receive = start_test_scan(&mut paths, refresh_at);
        settings.path_completion = paths.source_at(id, refresh_at);
        assert_eq!(
            apply_input(&mut fresh_editor, EditorInput::Complete, &settings),
            commands41::EditOutcome::CompletionPending,
        );
        settings.path_completion = paths.source_at(id, refresh_at + PATH_COMPLETION_BUDGET);
        assert_eq!(
            apply_input(&mut fresh_editor, EditorInput::Complete, &settings),
            commands41::EditOutcome::NoCompletion,
        );
        let (id, generation, result) = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(paths.finish(id, generation, result, refresh_at));
        settings.path_completion = paths.source_at(id, refresh_at);
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("t")
        );
        editor.invalidate_completions();
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("-new")
        );
    }

    fn editor_key(
        editor: &mut CommandEditor,
        settings: &EditorSettings,
        key: Key,
    ) {
        let input =
            super::super::command_editor_input(&key, ModifiersState::empty(), false).unwrap();
        apply_input(editor, input, settings);
    }

    #[cfg(unix)]
    #[test]
    fn persistent_history_change_keeps_the_selected_path_completion() {
        use winit::keyboard::KeyCode;

        use super::super::test_support::press_test_key;

        let dir = tempfile::tempdir().unwrap();
        for name in ["food.txt", "foot.txt"] {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        let mut terminal = TestTerm::new_80x24();
        terminal.set_shell_prompt_token(Some("test"));
        terminal.process(
            format!(
                "\x1b]7;file://localhost{}\x07\x1b]133;A\x07\x1b]133;B;term41=test\x07",
                dir.path().display(),
            )
            .as_bytes(),
        );
        let (mut host, _events) = headless_host();
        let tab = ViewId(1);
        let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
        host.input.active_tab = Some(tab);
        host.input.endpoints.insert(tab, endpoint);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        super::super::input::handle_ime_commit(&mut host, "cat ./foo");
        let config = command_editor_config(&host.render);
        let settings = command_editor_settings_for_view(&mut host, tab, &config).unwrap();
        let request = path_completion_request(&host, tab, &settings).unwrap();
        host.command.path_completions = PathCompletions {
            desired: Some((tab, request.clone())),
            result: Some(Arc::new(request.scan())),
            scan_at: Some(Instant::now() + PATH_COMPLETION_REFRESH),
            ..PathCompletions::default()
        };
        refresh_command_editor_view(&mut host);
        press_test_key(&mut host, Key::Named(NamedKey::Tab), KeyCode::Tab, false);
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab]
                .completion
                .as_deref(),
            Some("t.txt")
        );

        host.invalidate_persistent_history();
        press_test_key(
            &mut host,
            Key::Named(NamedKey::ArrowRight),
            KeyCode::ArrowRight,
            false,
        );
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab].text,
            "cat ./foot.txt"
        );
    }

    #[test]
    fn a_stalled_scan_times_out_and_does_not_block_another_tabs_directory() {
        let timeout = Duration::from_secs(5);
        let root = tempfile::tempdir().unwrap();
        let first_dir = root.path().join("one");
        let second_dir = root.path().join("two");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        std::fs::write(first_dir.join("alpha.txt"), []).unwrap();
        std::fs::write(second_dir.join("beta.txt"), []).unwrap();
        let mut paths = PathCompletions::default();
        let mut first = CommandEditor::new();
        let mut second = CommandEditor::new();
        let first_tab = ViewId(1);
        let second_tab = ViewId(2);
        let mut settings_one = EditorSettings {
            current_dir: Some(first_dir),
            path_completion: paths.source(first_tab),
            ..EditorSettings::default()
        };
        let mut settings_two = EditorSettings {
            current_dir: Some(second_dir),
            path_completion: paths.source(second_tab),
            ..EditorSettings::default()
        };
        editor_key(&mut first, &settings_one, Key::Character("cat ./a".into()));
        paths.update(
            first_tab,
            first.path_completion_request((&settings_one).into()),
        );
        let (reading, started) = mpsc::sync_channel(0);
        let (release, waiting) = mpsc::channel();
        let (send_old, receive_old) = mpsc::channel();
        let now = Instant::now();
        paths
            .start(
                now,
                move |request, _, _| {
                    reading.send(()).unwrap();
                    waiting.recv_timeout(timeout).unwrap();
                    request.scan()
                },
                move |id, generation, result| send_old.send((id, generation, result)).unwrap(),
            )
            .unwrap();
        let deadline = paths.deadline().unwrap();
        assert!(deadline > now && deadline <= now + PATH_COMPLETION_BUDGET);
        settings_one.path_completion = paths.source_at(first_tab, now);
        assert_eq!(
            apply_input(&mut first, commands41::EditorInput::Complete, &settings_one),
            commands41::EditOutcome::CompletionPending
        );
        started.recv_timeout(timeout).unwrap();
        settings_one.path_completion = paths.source_at(first_tab, deadline);
        assert_eq!(
            apply_input(&mut first, commands41::EditorInput::Complete, &settings_one),
            commands41::EditOutcome::NoCompletion
        );
        assert_eq!(first.view(&settings_one).text, "cat ./a");
        assert!(paths.expire(deadline));
        editor_key(&mut first, &settings_one, Key::Character("l".into()));
        paths.update(
            first_tab,
            first.path_completion_request((&settings_one).into()),
        );
        let now = paths.scan_at.unwrap();
        paths
            .start(
                now,
                |_, _, _| panic!("same directory still occupies a slot"),
                |_, _, _| {},
            )
            .unwrap();
        assert!(paths.in_flight.is_none());
        assert!(paths.deadline().is_some_and(|at| at > now));
        settings_one.path_completion = paths.source_at(first_tab, now + PATH_COMPLETION_BUDGET);
        assert_eq!(
            apply_input(&mut first, commands41::EditorInput::Complete, &settings_one),
            commands41::EditOutcome::NoCompletion
        );

        editor_key(&mut second, &settings_two, Key::Character("cat ./b".into()));
        paths.update(
            second_tab,
            second.path_completion_request((&settings_two).into()),
        );
        editor_key(&mut second, &settings_two, Key::Character("e".into()));
        paths.update(
            second_tab,
            second.path_completion_request((&settings_two).into()),
        );
        assert_eq!(second.view(&settings_two).text, "cat ./be");
        let now = Instant::now();
        let receive = start_test_scan(&mut paths, now);
        let next = receive.recv_timeout(timeout).unwrap();
        assert_eq!(next.0, second_tab);
        release.send(()).unwrap();
        let (id, generation, result) = receive_old.recv_timeout(timeout).unwrap();
        assert!(!result.scan_failed());
        assert!(!paths.finish(id, generation, result, now));
        assert!(paths.finish(next.0, next.1, next.2, now));

        settings_two.path_completion = paths.source_at(second_tab, now);
        let view = command_editor_view(&mut second, &settings_two, false);
        assert_eq!(view.completion.as_deref(), Some("ta.txt"));
        editor_key(&mut second, &settings_two, Key::Named(NamedKey::ArrowRight));
        assert_eq!(second.view(&settings_two).text, "cat ./beta.txt");
    }

    #[test]
    fn path_scan_slots_are_bounded_and_reusable() {
        let scans = parking_lot::Mutex::new(Vec::new());
        let mut slots: Vec<_> = (0..MAX_PATH_SCANS)
            .map(|index| PathScanSlot::acquire(&scans, Path::new(&index.to_string())).unwrap())
            .collect();
        let extra = Path::new("extra");
        assert!(PathScanSlot::acquire(&scans, extra).is_none());
        drop(slots.pop());
        assert!(PathScanSlot::acquire(&scans, Path::new("0")).is_none());
        assert!(PathScanSlot::acquire(&scans, extra).is_some());
    }
}
