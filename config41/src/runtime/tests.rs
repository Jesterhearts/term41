#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use notify::EventKind;
#[cfg(target_os = "linux")]
use notify::event::AccessKind;
#[cfg(target_os = "linux")]
use notify::event::AccessMode;
#[cfg(target_os = "linux")]
use notify::event::CreateKind;
use notify::event::DataChange;
use notify::event::ModifyKind;
use notify::event::RemoveKind;
use notify::event::RenameMode;

use super::installation::MAX_CONFIG_BYTES;
use super::installation::load_from;
#[cfg(unix)]
use super::watch_paths::collect_link_paths;
use super::watch_paths::completion_watch_paths;
use super::*;

pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const QUIET_PERIOD: Duration = Duration::from_millis(350);

#[track_caller]
pub(super) fn receive<T>(channel: &mpsc::Receiver<T>) -> T {
    channel.recv_timeout(TEST_TIMEOUT).unwrap()
}

#[cfg(unix)]
#[test]
fn watch_paths_bound_long_symlink_chains() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    for index in 0..128 {
        symlink(
            format!("link-{}", index + 1),
            root.join(format!("link-{index}")),
        )
        .unwrap();
    }
    let mut links = BTreeSet::new();
    collect_link_paths(&root.join("link-0"), &mut links);
    assert_eq!(
        links,
        (0..=64)
            .map(|index| root.join(format!("link-{index}")))
            .collect()
    );
}

#[cfg(unix)]
#[test]
fn watch_paths_keep_each_link_in_a_symlink_cycle() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let first = root.join("first");
    let second = root.join("second");
    symlink("second", &first).unwrap();
    symlink("first", &second).unwrap();
    let mut links = BTreeSet::new();
    collect_link_paths(&first, &mut links);
    assert_eq!(links, BTreeSet::from([first, second]));
}

#[cfg(target_os = "windows")]
#[test]
fn each_windows_rename_can_retry_after_its_writer_closes() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.toml");
    let path = dir.path().join("config.toml");
    let mut publication = ConfigPublication::default();

    for save in 1..=10 {
        let mut writer = std::fs::File::create(&staging).unwrap();
        write!(
            writer,
            "[command_editor]\nmax_persistent_history_per_dir = {save}"
        )
        .unwrap();
        std::fs::rename(&staging, &path).unwrap();

        let now = Instant::now();
        publication.saved(EventKind::Modify(ModifyKind::Name(RenameMode::To)), now);
        assert!(publication.flush(&path, now).is_none());
        let retry_at = publication.deadline().unwrap();
        assert!(retry_at >= now + WATCH_DEBOUNCE);
        assert!(retry_at <= Instant::now() + WATCH_DEBOUNCE);

        write!(writer, "00").unwrap();
        drop(writer);
        let (replacement, confidence) = publication.flush(&path, retry_at).unwrap();
        assert_eq!(confidence, ConfigReload::Confirmed);
        assert_eq!(
            replacement.unwrap().configured_limits.per_directory,
            Some(save * 100)
        );
        assert_eq!(publication.deadline(), None);
    }
}

#[test]
fn due_reload_keeps_its_place_in_a_busy_event_queue() {
    let (sender, mut events) = watch_event_channel();
    let now = Instant::now();
    let config = PathBuf::from("config.toml");
    let unrelated = PathBuf::from("unrelated");
    let kind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    let send = |path: &Path| {
        sender
            .send(WatchMessage::Event(Ok(
                Event::new(kind).add_path(path.to_owned())
            )))
            .unwrap();
    };
    let recv = |events: &mut WatchEvents| events.recv(now, Some(now), Some(now)).unwrap();
    let assert_path = |message, path: &Path| match message {
        WatchMessage::Event(Ok(event)) => assert_eq!(event.paths, [path]),
        other => panic!("expected filesystem event, got {other:?}"),
    };

    send(&unrelated);
    send(&config);
    assert_path(recv(&mut events), &unrelated);
    send(&unrelated);
    assert_path(recv(&mut events), &config);
    send(&unrelated);
    assert!(matches!(recv(&mut events), WatchMessage::Flush(at) if at == now));
    assert_path(events.receiver.try_recv().unwrap(), &unrelated);
    assert_path(events.receiver.try_recv().unwrap(), &unrelated);
    assert!(matches!(
        events.receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn a_stalled_script_scan_coalesces_requests_without_blocking_config_events() {
    let (sender, events) = watch_event_channel();
    let mut scan = ScriptPathScan {
        requested: true,
        ..Default::default()
    };
    let (started, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let scripts = Path::new("scripts");
    scan.start(scripts, &events, move |path| {
        assert_eq!(path, scripts);
        started.send(()).unwrap();
        receive(&wait);
        ScriptWatchPaths::default()
    });
    receive(&start);
    scan.requested = true;
    scan.start(scripts, &events, |_| panic!("scan should still be running"));
    assert!(scan.requested);

    let config = PathBuf::from("config.toml");
    let event = Event::new(EventKind::Any).add_path(config.clone());
    sender.send(WatchMessage::Event(Ok(event))).unwrap();
    assert!(matches!(
        receive(&events.receiver),
        WatchMessage::Event(Ok(event)) if event.paths == [config],
    ));

    release.send(()).unwrap();
    assert!(matches!(
        receive(&events.receiver),
        WatchMessage::ScriptPaths(_)
    ));
}

#[test]
fn script_path_scan_keeps_pending_work_during_spawn_backoff() {
    let mut scan = ScriptPathScan {
        requested: true,
        ..Default::default()
    };
    let mut now = Instant::now();
    for delay_ms in [100, 200, 400, 800, 1000, 1000] {
        assert!(scan.ready(now));
        scan.defer_start(now);
        let deadline = now + Duration::from_millis(delay_ms);
        assert!(scan.requested);
        assert!(!scan.ready(now));
        assert_eq!(scan.retry_at, Some(deadline));
        now = deadline;
    }
    assert!(scan.ready(now));
}

#[test]
fn native_watcher_reads_the_completed_split_save() {
    with_watched_config("split-save", |path, current, changes| {
        std::fs::write(path, "scrollback_lines = 50000\n").unwrap();
        receive(changes);
        assert_eq!(
            current.lock().as_ref().unwrap().config.scrollback_lines,
            50_000
        );
        let mut draft = std::fs::File::create(path).unwrap();
        writeln!(draft, "font_size = 23").unwrap();
        draft.flush().unwrap();
        let interim = changes.recv_timeout(QUIET_PERIOD);
        if cfg!(target_os = "linux") {
            assert_eq!(interim, Err(mpsc::RecvTimeoutError::Timeout));
        }
        writeln!(draft, "scrollback_lines = 50000").unwrap();
        writeln!(draft, "opacity = 0.7").unwrap();
        drop(draft);
        wait_for_config(
            current,
            changes,
            "opacity 0.7 after a split save",
            |config| {
                let saved = config.opacity == 0.7;
                if saved {
                    assert_eq!(config.scrollback_lines, 50_000);
                }
                saved
            },
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_watcher_reads_config_and_catalog_installed_by_hard_link() {
    with_watched_config_events("hard-linked-files", |path, current, changes, delivery| {
        std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
        receive(changes);
        let staged = path.parent().unwrap().with_file_name("staged");
        std::fs::create_dir(&staged).unwrap();
        let catalog = path.with_file_name("commands.json");
        let staged_config = staged.join("config.toml");
        std::fs::write(
            &staged_config,
            format!(
                "opacity = 0.7\nscrollback_lines = 12000\nfont_size = \
                 25\n[command_editor]\ncompletion_files = ['{}']",
                catalog.display()
            ),
        )
        .unwrap();
        {
            // The watcher must see the new name after it is the only link.
            let _delivery = delivery.lock();
            std::fs::remove_file(path).unwrap();
            std::fs::hard_link(&staged_config, path).unwrap();
            std::fs::remove_file(staged_config).unwrap();
        }
        wait_for_config(current, changes, "hard-linked config", |config| {
            config.opacity == 0.7 && config.scrollback_lines == 12_000 && config.font_size == 25.0
        });

        let staged_catalog = staged.join("commands.json");
        std::fs::write(&staged_catalog, r#"{"command":"linked"}"#).unwrap();
        {
            let _delivery = delivery.lock();
            std::fs::hard_link(&staged_catalog, &catalog).unwrap();
            std::fs::remove_file(staged_catalog).unwrap();
        }
        wait_for_first_catalog_command(current, changes, "linked");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_watcher_applies_debounced_fields_on_direct_symlink_publication() {
    with_watched_config("published-symlink", |path, current, changes| {
        let initial_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
        receive(changes);
        let target = path.parent().unwrap().with_file_name("target.toml");
        std::fs::write(
            &target,
            "scrollback_lines = 12000\nfont_size = 25\ngutter = false\nstatus_line = \
             'indicator'\n[command_editor]\nmax_history = 2\nmax_persistent_history_per_dir = 3",
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
        std::os::unix::fs::symlink("../target.toml", path).unwrap();
        wait_for_config(current, changes, "symlinked config", |config| {
            config.font_size == 25.0
        });
        let config = current.lock();
        let config = &config.as_ref().unwrap().config;
        assert_eq!(config.scrollback_lines, 12_000);
        assert_eq!(config.font_size, 25.0);
        assert!(!config.gutter);
        assert_eq!(config.status_line, crate::StatusLineMode::Indicator);
        // Debounced reloads defer destructive command and persistent history
        // reductions until explicitly approved.
        assert_eq!(
            config.command_editor.max_history,
            Config::default().command_editor.max_history
        );
        assert_eq!(config.pending_limits.commands, Some(2));
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            initial_limit
        );
        assert_eq!(config.pending_limits.per_directory, Some(3));
        assert_eq!(config.pending_limits.scrollback, Some(12_000));
    });
}

#[cfg(target_os = "linux")]
struct SyntheticEvents<'a> {
    config_path: &'a Path,
    sender: Arc<mpsc::Sender<WatchMessage>>,
}

#[cfg(target_os = "linux")]
impl SyntheticEvents<'_> {
    fn report(
        &self,
        kind: EventKind,
        path: &Path,
    ) {
        self.event(Event::new(kind).add_path(path.to_owned()));
    }

    fn event(
        &self,
        event: Event,
    ) {
        self.sender.send(WatchMessage::Event(Ok(event))).unwrap();
    }

    fn flush(&self) {
        self.sender
            .send(WatchMessage::Flush(
                Instant::now() + Duration::from_secs(30),
            ))
            .unwrap();
    }
}

#[cfg(target_os = "linux")]
struct SyntheticWatcher<'a> {
    watcher: RecommendedWatcher,
    events: WatchEvents,
    input: SyntheticEvents<'a>,
    startup: Option<ConfigObservation>,
}

#[cfg(target_os = "linux")]
impl<'a> SyntheticWatcher<'a> {
    fn new(config_path: &'a Path) -> Self {
        let watcher = watch_config_dir(config_path, |_| {}).unwrap();
        let (sender, events) = watch_event_channel();
        let input = SyntheticEvents {
            config_path,
            sender,
        };
        Self {
            watcher,
            events,
            input,
            startup: None,
        }
    }

    fn start<'scope>(
        self,
        scope: &'scope std::thread::Scope<'scope, '_>,
        current: &'scope ConfigRuntime,
    ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
    where
        'a: 'scope,
    {
        self.start_with_script_resolver(scope, current, ScriptWatchPaths::resolve)
    }

    fn start_with_script_resolver<'scope>(
        self,
        scope: &'scope std::thread::Scope<'scope, '_>,
        current: &'scope ConfigRuntime,
        resolve: impl Fn(&Path) -> ScriptWatchPaths + Clone + Send + 'static,
    ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
    where
        'a: 'scope,
    {
        let Self {
            watcher,
            events,
            input,
            startup,
        } = self;
        let config_path = input.config_path;
        let (changed, changes) = mpsc::channel();
        scope.spawn(move || {
            watch_config_events(
                watcher,
                events,
                config_path,
                current,
                WatchPaths::default(),
                startup,
                resolve,
                |change| {
                    let _ = changed.send(change);
                },
            );
        });
        (input, changes)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn watcher_catches_up_only_when_startup_config_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "opacity = 0.5").unwrap();
    for replace in [false, true] {
        let startup = load_startup_config(&path);
        let current = ConfigRuntime::with_snapshot(startup.config);
        let initial = current.published.load_full();
        assert_eq!(initial.opacity, 0.5);
        if replace {
            let staged = dir.path().join("staged.toml");
            std::fs::write(&staged, "opacity = 0.7").unwrap();
            std::fs::rename(staged, &path).unwrap();
        }
        let mut watcher = SyntheticWatcher::new(&path);
        watcher.startup = Some(startup.observed);
        std::thread::scope(|scope| {
            let (_input, changes) = watcher.start(scope, &current);
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
            if replace {
                assert!(receive(&changes).settings_changed);
                assert_eq!(current.published.load().opacity, 0.7);
                assert_eq!(initial.opacity, 0.5);
            } else {
                assert_eq!(
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert!(Arc::ptr_eq(&initial, &current.published.load_full()));
            }
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn watcher_combines_settings_and_script_changes_but_identifies_catalog_results() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("config.toml");
    let script = base.path().join("scripts/command.lua");
    let catalog = base.path().join("catalog.json");
    let current = ConfigRuntime::with_config(Config::default());
    let watcher = SyntheticWatcher::new(&path);
    std::fs::write(&catalog, r#"{"command":"example"}"#).unwrap();
    std::fs::write(
        &path,
        format!(
            "[command_editor]\ncompletion_files = [{}]",
            toml::Value::try_from(&catalog).unwrap()
        ),
    )
    .unwrap();
    let saved = EventKind::Access(AccessKind::Close(AccessMode::Write));
    watcher.input.report(saved, &path);
    watcher.input.report(saved, &script);
    watcher.input.flush();

    std::thread::scope(|scope| {
        let (_input, changes) = watcher.start(scope, &current);
        assert_eq!(
            receive(&changes),
            ConfigChange {
                scripts_changed: true,
                ..ConfigChange::SETTINGS
            }
        );
        assert_eq!(receive(&changes), ConfigChange::CATALOGS);
        let config = current.lock();
        let entries = &config
            .as_ref()
            .unwrap()
            .config
            .command_editor
            .command_completions;
        assert_eq!(entries[0].command, "example");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn script_edits_and_deletions_notify_while_watch_path_resolution_is_stalled() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("config.toml");
    let script = base.path().join("scripts").join("script.lua");
    let current = ConfigRuntime::with_config(Config::default());
    std::thread::scope(|scope| {
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let (started, start) = mpsc::channel();
        let (input, changes) =
            SyntheticWatcher::new(&path).start_with_script_resolver(scope, &current, move |_| {
                let _ = started.send(());
                let _ = wait.lock().recv();
                ScriptWatchPaths::default()
            });
        receive(&start);

        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Remove(RemoveKind::File),
        ] {
            input.report(kind, &script);
            input.flush();
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
        }
        drop(release);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn config_reloads_while_an_external_directory_update_is_pending() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let base = root.join("config");
    let path = base.join("config.toml");
    let scripts = base.join("scripts");
    let external = root.join("external");
    let catalog = external.join("commands.json");
    let script = external.join("example.lua");
    fs::create_dir_all(&scripts).unwrap();
    fs::create_dir(&external).unwrap();
    fs::write(&script, "return true").unwrap();
    symlink(&script, scripts.join("example.lua")).unwrap();
    let original = format!(
        "opacity = 0.5\n[command_editor]\ncompletion_files = ['{}']",
        catalog.display(),
    );
    fs::write(&path, original).unwrap();
    let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
    let watcher = watch_config_dir(&path, |_| {}).unwrap();
    let (_sender, events) = watch_event_channel();
    let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
    refresh_watches(&mut state.paths, &mut state.watcher, &path, &current);
    state
        .paths
        .completions
        .insert(catalog.clone(), completion_watch_paths(&catalog));
    state.script_scan.requested = false;
    assert!(apply_script_paths(
        &mut state,
        &path,
        &scripts,
        &current,
        ScriptWatchPaths::resolve(&scripts)
    ));

    let receive_update = |events: &WatchEvents| loop {
        if let WatchMessage::ExternalDirectoriesUpdated(result) = receive(&events.receiver) {
            break result;
        }
    };
    state.external_watches.start_pending(&state.events);
    let directories = BTreeSet::from([external.clone()]);
    assert!(state.external_watches.awaiting(&directories));

    fs::write(&path, "opacity = 0.7").unwrap();
    let saved =
        Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write))).add_path(path.clone());
    handle_fs_event(&mut state, &path, &base, &scripts, &current, saved);
    let due = state.publication.deadline().unwrap();
    assert_eq!(
        handle_flush(&mut state, &path, &current, due),
        Some(ConfigChange::SETTINGS)
    );
    assert_eq!(current.published.load().opacity, 0.7);
    assert!(!state.paths.completions.contains_key(&catalog));

    let pending = receive_update(&state.events);
    fs::rename(&external, root.join("retired")).unwrap();
    fs::create_dir(&external).unwrap();
    let replaced = Event::new(EventKind::Create(CreateKind::Folder)).add_path(external);
    handle_fs_event(&mut state, &path, &base, &scripts, &current, replaced);
    finish_external_directory_update(&mut state, &current, pending);
    assert!(state.external_watches.awaiting(&directories));

    state.external_watches.start_pending(&state.events);
    let replacement = receive_update(&state.events);
    finish_external_directory_update(&mut state, &current, replacement);
    assert!(!state.external_watches.awaiting(&directories));
    fs::write(&script, "return false").unwrap();
    loop {
        if let WatchMessage::ExternalDirectoryEvent(Ok(event)) = receive(&state.events.receiver)
            && event.paths == [script.clone()]
        {
            break;
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn catalog_saves_reload_across_directory_watch_handoffs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let base = root.join("config");
    let path = base.join("config.toml");
    let scripts = base.join("scripts");
    let external = root.join("external");
    let target = external.join("config.toml");
    let catalog = external.join("commands.json");
    let staged = base.join("staged.toml");
    fs::create_dir(&external).unwrap();
    fs::write(&target, "").unwrap();
    fs::write(&catalog, r#"{"command":"initial"}"#).unwrap();

    let current = ConfigRuntime::with_config(Config {
        command_editor: crate::CommandEditorConfig {
            completion_files: vec![catalog.clone()],
            ..Default::default()
        },
        ..Config::default()
    });
    let watcher = watch_config_dir(&path, |_| {}).unwrap();
    fs::write(&path, "").unwrap();
    let (_sender, events) = watch_event_channel();
    let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
    refresh_watches(&mut state.paths, &mut state.watcher, &path, &current);
    state
        .paths
        .completions
        .insert(catalog.clone(), completion_watch_paths(&catalog));
    update_external_watches(&mut state, &path, &current);

    let update_directories = |state: &mut WatcherState| {
        state.external_watches.start_pending(&state.events);
        loop {
            if let WatchMessage::ExternalDirectoriesUpdated(result) =
                receive(&state.events.receiver)
            {
                finish_external_directory_update(state, &current, result);
                break;
            }
        }
    };
    let check_catalog = |state: &mut WatcherState, command: &str| {
        let config = current.published.load();
        state.catalog_events.flush(
            &mut state.loads,
            Some(&config.command_editor.completion_files),
            Instant::now() + TEST_TIMEOUT,
            false,
        );
        while has_work(&state.loads) {
            state.loads.start_pending(
                &state.paths.completions,
                Instant::now() + TEST_TIMEOUT,
                read_catalog,
            );
            loop {
                if let WatchMessage::CatalogLoaded(result) = receive(&state.events.receiver) {
                    handle_catalog_result(state, &path, &current, result);
                    break;
                }
            }
        }
        assert_eq!(
            current.published.load().command_editor.command_completions[0].command,
            command
        );
    };
    let report_config_rename = |state: &mut WatcherState| {
        let renamed =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To))).add_path(path.clone());
        handle_fs_event(state, &path, &base, &scripts, &current, renamed);
    };
    update_directories(&mut state);
    check_catalog(&mut state, "initial");

    // Deliver the data write before the handoff, then hold the external close
    // notification until the config watch takes over.
    symlink(&target, &staged).unwrap();
    fs::rename(&staged, &path).unwrap();
    fs::write(&catalog, r#"{"command":"main"}"#).unwrap();
    let mut saw_data_write = false;
    let queued_save = loop {
        if let WatchMessage::ExternalDirectoryEvent(Ok(event)) = receive(&state.events.receiver)
            && event.paths == [catalog.clone()]
        {
            if matches!(event.kind, EventKind::Modify(ModifyKind::Data(_))) {
                handle_external_directory_event(&mut state, &path, &base, &scripts, event);
                saw_data_write = true;
            } else if event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write)) {
                break event;
            }
        }
    };
    assert!(saw_data_write);
    assert_eq!(state.catalog_events.deadline(), None);
    report_config_rename(&mut state);
    assert!(state.paths.external_config_dirs.contains(&external));
    let handoff_deadline = state.catalog_events.deadline();
    assert!(handoff_deadline.is_some());
    handle_external_directory_event(&mut state, &path, &base, &scripts, queued_save);
    assert_eq!(state.catalog_events.deadline(), handoff_deadline);
    update_directories(&mut state);
    check_catalog(&mut state, "main");

    // Save after the config watch detaches and before the worker attaches.
    fs::write(&staged, "").unwrap();
    fs::rename(&staged, &path).unwrap();
    report_config_rename(&mut state);
    assert!(!state.paths.external_config_dirs.contains(&external));
    fs::write(&catalog, r#"{"command":"worker"}"#).unwrap();
    update_directories(&mut state);
    check_catalog(&mut state, "worker");
}

#[test]
fn script_edits_and_deletions_settle_independently_of_continuous_saves() {
    let base = Path::new("config");
    let config = base.join("config.toml");
    let scripts = base.join("scripts");
    let saved = EventKind::Modify(ModifyKind::Name(RenameMode::To));
    let paths = WatchPaths::default();
    for kind in [saved, EventKind::Remove(RemoveKind::File)] {
        let mut events = ScriptEvents::default();
        let deadline = Instant::now() + WATCH_DEBOUNCE;
        for (kind, name, at) in [
            (kind, "quiet.lua", deadline),
            (saved, "busy.lua", deadline + WATCH_DEBOUNCE / 2),
            (saved, "busy.lua", deadline + WATCH_DEBOUNCE),
        ] {
            let event = Event::new(kind).add_path(scripts.join(name));
            let impact = classify_watch_event(&event, &paths, &config, base, &scripts);
            events.record(&event, &impact, at);
        }

        assert_eq!(events.deadline(), Some(deadline));
        assert!(events.flush(deadline));
        assert!(!events.flush(deadline));
        assert_eq!(events.deadline(), Some(deadline + WATCH_DEBOUNCE));
        assert!(events.flush(deadline + WATCH_DEBOUNCE));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn config_publishes_before_continuous_script_changes_settle() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("config.toml");
    let script = base.path().join("scripts").join("command.lua");
    let current = ConfigRuntime::with_config(Config::default());
    let watcher = SyntheticWatcher::new(&path);
    let saved = EventKind::Access(AccessKind::Close(AccessMode::Write));
    std::fs::write(&path, "opacity = 0.5").unwrap();
    watcher.input.report(saved, &path);
    watcher.input.report(saved, &script);

    std::thread::scope(|scope| {
        let (input, changes) = watcher.start(scope, &current);
        let wait_until = Instant::now() + Duration::from_secs(2);
        let config_change = loop {
            input.report(saved, &script);
            match changes.recv_timeout(WATCH_DEBOUNCE / 10) {
                Ok(change) => break change,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < wait_until => {}
                Err(error) => panic!("config did not publish during script changes: {error}"),
            }
        };
        assert_eq!(config_change, ConfigChange::SETTINGS);
        assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.5);
        assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_watcher_recovers_after_config_is_replaced_with_a_fifo() {
    with_watched_config("fifo-replacement", |path, current, changes| {
        std::fs::write(path, "font_size = 31").unwrap();
        receive(changes);
        let fifo = path.with_file_name("staged-fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::rename(fifo, path).unwrap();
        assert_eq!(
            changes.recv_timeout(QUIET_PERIOD),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        assert_eq!(current.lock().as_ref().unwrap().config.font_size, 31.0);

        let replacement = path.with_file_name("staged-config");
        std::fs::write(&replacement, "font_size = 32").unwrap();
        std::fs::rename(replacement, path).unwrap();
        receive(changes);
        assert_eq!(current.lock().as_ref().unwrap().config.font_size, 32.0);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn config_uses_complete_writes_and_recovers_its_directory_watch() {
    with_watched_config("replace-directory", |path, current, changes| {
        // An in-place split save to an existing file waits for Close(Write).
        std::fs::write(path, "font_size = 19\n").unwrap();
        receive(changes);
        let mut draft = std::fs::File::create(path).unwrap();
        writeln!(draft, "font_size = 23").unwrap();
        assert_eq!(
            changes.recv_timeout(QUIET_PERIOD),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        writeln!(draft, "opacity = 0.7").unwrap();
        drop(draft);
        receive(changes);
        assert_eq!(current.lock().as_ref().unwrap().config.font_size, 23.0);
        assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);

        let base = path.parent().unwrap();
        let staged = base.with_file_name("staged");
        std::fs::create_dir(&staged).unwrap();
        std::fs::write(staged.join("config.toml"), "font_size = 28").unwrap();
        std::fs::rename(base, base.with_file_name("retired")).unwrap();
        std::fs::rename(staged, base).unwrap();
        wait_for_config(current, changes, "replaced config directory", |config| {
            config.font_size == 28.0
        });
        for size in [33, 34] {
            std::fs::write(path, format!("font_size = {size}")).unwrap();
            wait_for_config(current, changes, "subsequent save", |config| {
                config.font_size == size as f32
            });
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_watcher_reloads_empty_config_published_by_link() {
    for kind in ["symlink", "hard link"] {
        with_watched_config("empty-link", |path, current, changes| {
            std::fs::write(path, "opacity = 0.7").unwrap();
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);

            let target = path.parent().unwrap().with_file_name("empty-config.toml");
            std::fs::write(&target, "").unwrap();
            std::fs::remove_file(path).unwrap();
            if kind == "symlink" {
                symlink(&target, path).unwrap();
            } else {
                std::fs::hard_link(&target, path).unwrap();
            }
            wait_for_config(
                current,
                changes,
                &format!("default opacity after empty {kind}"),
                |config| config.opacity == Config::default().opacity,
            );
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_the_config_ancestor_preserves_config_and_script_watches() {
    with_watched_config_setup(
        "config-ancestor",
        |path| {
            fs::create_dir_all(path.with_file_name("scripts")).unwrap();
            fs::write(path, "font_size = 23").unwrap();
        },
        |path, current, changes, _| {
            let ancestor = path.parent().unwrap().parent().unwrap();
            let staging = tempfile::tempdir().unwrap();
            let replacement = staging.path().join("replacement");
            let base = replacement.join("config");
            fs::create_dir_all(base.join("scripts")).unwrap();
            fs::write(base.join("scripts/test.lua"), "return true").unwrap();
            fs::write(
                base.join("config.toml"),
                "font_size = 28\nopacity = 0.7\nbackground_opacity = 0.6\n",
            )
            .unwrap();
            fs::rename(ancestor, staging.path().join("retired")).unwrap();
            fs::rename(replacement, ancestor).unwrap();

            wait_for_config(
                current,
                changes,
                "completed config after ancestor swap",
                |config| {
                    config.font_size == 28.0
                        && config.opacity == 0.7
                        && config.background_opacity == 0.6
                        && config.reload == ConfigReload::Debounced
                },
            );

            for size in [33, 34] {
                fs::write(path, format!("font_size = {size}")).unwrap();
                wait_for_config(
                    current,
                    changes,
                    "subsequent debounced config save",
                    |config| {
                        config.font_size == size as f32 && config.reload == ConfigReload::Debounced
                    },
                );
            }

            let script = path.with_file_name("scripts").join("test.lua");
            for text in ["return false", "return 42"] {
                fs::write(&script, text).unwrap();
                receive(changes);
            }

            // The immediate parent watch must also follow the new inode.
            let next_config_dir = staging.path().join("next-config");
            fs::create_dir(&next_config_dir).unwrap();
            fs::write(next_config_dir.join("config.toml"), "font_size = 39").unwrap();
            let config_dir = path.parent().unwrap();
            fs::rename(config_dir, staging.path().join("retired-config")).unwrap();
            fs::rename(next_config_dir, config_dir).unwrap();
            wait_for_config(current, changes, "replacement config directory", |config| {
                config.font_size == 39.0
            });
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn follows_a_completion_entry_replaced_by_a_symlink() {
    with_watched_config("completion-entry", |path, current, changes| {
        let external = path.parent().unwrap().with_file_name("external");
        std::fs::create_dir(&external).unwrap();
        let entry = path.with_file_name("commands.json");
        let target = external.join("commands.json");
        std::fs::write(&entry, r#"{"command":"initial"}"#).unwrap();
        std::fs::write(&target, r#"{"command":"linked"}"#).unwrap();
        std::fs::write(
            path,
            format!(
                "[command_editor]\ncompletion_files = ['{}']",
                entry.display()
            ),
        )
        .unwrap();
        let wait_for = |command| wait_for_first_catalog_command(current, changes, command);
        wait_for("initial");
        std::fs::remove_file(&entry).unwrap();
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        wait_for("linked");
        for command in ["first-save", "second-save"] {
            let replacement = target.with_file_name("replacement");
            std::fs::write(&replacement, format!(r#"{{"command":"{command}"}}"#)).unwrap();
            std::fs::rename(&replacement, &target).unwrap();
            wait_for(command);
        }
    });
}

#[test]
#[cfg(target_os = "linux")]
fn follows_catalog_directory_replacement_and_subsequent_saves() {
    with_watched_config("completion-directory", |path, current, changes| {
        let workspace = path.parent().unwrap().with_file_name("external");
        let project = workspace.join("project");
        let staged = project.with_file_name("replacement");
        let directory = project.join("config/catalogs");
        let staged_directory = staged.join("config/catalogs");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::create_dir_all(&staged_directory).unwrap();
        let catalog = directory.join("commands.json");
        std::fs::write(&catalog, r#"{"command":"old"}"#).unwrap();
        std::fs::write(
            path,
            format!(
                "[command_editor]\ncompletion_files = ['{}']",
                catalog.display()
            ),
        )
        .unwrap();
        let wait_for = |command| wait_for_catalog_command(current, changes, command);
        wait_for("old");
        std::fs::write(
            staged_directory.join("commands.json"),
            r#"{"command":"replaced"}"#,
        )
        .unwrap();
        std::fs::rename(&project, project.with_file_name("retired")).unwrap();
        std::fs::rename(&staged, &project).unwrap();
        wait_for("replaced");
        for command in ["first-save", "second-save"] {
            std::fs::write(&catalog, format!(r#"{{"command":"{command}"}}"#)).unwrap();
            wait_for(command);
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
fn follows_external_config_ancestor_replacement_and_subsequent_saves() {
    with_watched_config("external-config-ancestor", |path, current, changes| {
        let workspace = path.parent().unwrap().with_file_name("external");
        let project = workspace.join("project");
        let staged = project.with_file_name("replacement");
        let target = project.join("settings/local/config.toml");
        let staged_target = staged.join("settings/local/config.toml");
        for (file, size) in [(&target, 25), (&staged_target, 28)] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, format!("font_size = {size}")).unwrap();
        }
        std::os::unix::fs::symlink(&target, path).unwrap();
        let wait_for_size = |size| {
            wait_for_config(current, changes, "debounced external config", |config| {
                config.font_size == size && config.reload == ConfigReload::Debounced
            });
        };
        wait_for_size(25.0);

        std::fs::rename(&project, project.with_file_name("retired")).unwrap();
        std::fs::rename(&staged, &project).unwrap();
        wait_for_size(28.0);
        std::fs::write(&target, "font_size = 30").unwrap();
        wait_for_size(30.0);
    });
}

#[test]
fn invalid_catalog_retains_its_entries_alongside_other_updates() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.json");
    let second = dir.path().join("second.json");
    std::fs::write(&first, r#"{"command":"first"}"#).unwrap();
    std::fs::write(&second, r#"{"command":"second"}"#).unwrap();
    let mut editor = crate::CommandEditorConfig {
        completion_files: vec![first.clone(), second.clone()],
        ..Default::default()
    };
    let mut catalogs = CompletionCatalogs::default();
    catalogs.refresh(&mut editor, |_| true);
    std::fs::write(&first, "{").unwrap();
    std::fs::write(&second, r#"{"command":"updated"}"#).unwrap();
    catalogs.refresh(&mut editor, |_| true);
    let commands = |editor: &crate::CommandEditorConfig| {
        editor
            .command_completions
            .iter()
            .map(|entry| entry.command.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(commands(&editor), ["first", "updated"]);
    editor.completion_files.remove(0);
    catalogs.refresh(&mut editor, |_| true);
    assert_eq!(commands(&editor), ["updated"]);
}

#[cfg(target_os = "linux")]
#[test]
fn native_watcher_notifies_about_a_script_published_by_hard_link() {
    with_watched_config_setup(
        "hard-linked-script",
        |path| std::fs::create_dir_all(path.with_file_name("scripts")).unwrap(),
        |path, _, changes, delivery| {
            let staged = path.parent().unwrap().with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            let source = staged.join("draft.lua");
            std::fs::write(&source, "return 'published'").unwrap();
            {
                let _delivery = delivery.lock();
                let script = path.with_file_name("scripts").join("example.lua");
                std::fs::hard_link(&source, &script).unwrap();
                // A scan must still happen if the published name is already
                // the only link.
                std::fs::remove_file(source).unwrap();
            }

            receive(changes);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reloads_external_script_targets_after_each_atomic_save() {
    let external_dir = |path: &Path| path.parent().unwrap().with_file_name("external");
    with_watched_config_setup(
        "external-script",
        |path| {
            let scripts = path.with_file_name("scripts");
            let external = external_dir(path);
            std::fs::create_dir_all(&scripts).unwrap();
            std::fs::create_dir(&external).unwrap();
            let target = external.join("example.lua");
            std::fs::write(&target, "return 'initial'").unwrap();
            std::os::unix::fs::symlink(&target, scripts.join("example.lua")).unwrap();
        },
        |path, _, changes, _| {
            // Watch installation requests discovery to catch up on any
            // external changes it did not have a watch for at startup.
            receive(changes);
            let external = external_dir(path);
            let target = external.join("example.lua");
            for text in ["return 'first'", "return 'second'"] {
                let replacement = external.join("replacement");
                std::fs::write(&replacement, text).unwrap();
                std::fs::rename(&replacement, &target).unwrap();
                receive(changes);
            }
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reloads_external_scripts_when_a_directory_containing_a_link_is_replaced() {
    with_watched_config_setup(
        "external-script-directory",
        |path| {
            let scripts = path.with_file_name("scripts");
            let root = path.parent().unwrap().parent().unwrap();
            std::fs::create_dir_all(&scripts).unwrap();
            for (routing, source) in [("routing", "old"), ("next", "new")] {
                std::fs::create_dir(root.join(routing)).unwrap();
                std::fs::create_dir(root.join(source)).unwrap();
                std::fs::write(root.join(source).join("example.lua"), "return true").unwrap();
                std::os::unix::fs::symlink(root.join(source), root.join(routing).join("current"))
                    .unwrap();
            }
            std::os::unix::fs::symlink(
                root.join("routing/current/example.lua"),
                scripts.join("example.lua"),
            )
            .unwrap();
        },
        |path, _, changes, _| {
            receive(changes);
            let root = path.parent().unwrap().parent().unwrap();
            let routing = root.join("routing");
            std::fs::rename(&routing, root.join("retired")).unwrap();
            std::fs::rename(root.join("next"), routing).unwrap();
            receive(changes);

            // Let any notifications from the replacement settle before
            // checking that the new external target is watched.
            while changes.recv_timeout(QUIET_PERIOD).is_ok() {}
            std::fs::write(root.join("new/example.lua"), "return false").unwrap();
            receive(changes);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn follows_external_scripts_ancestor_replacement_and_subsequent_saves() {
    let workspace = |path: &Path| path.parent().unwrap().with_file_name("external");
    with_watched_config_setup(
        "external-scripts-ancestor",
        |path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let workspace = workspace(path);
            for (project, script) in [("project", "return true"), ("staged", "return false")] {
                let dir = workspace.join(project).join("settings/local/scripts");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("example.lua"), script).unwrap();
            }
            std::os::unix::fs::symlink(
                workspace.join("project/settings/local/scripts"),
                path.with_file_name("scripts"),
            )
            .unwrap();
        },
        |path, _, changes, _| {
            // The initial notification follows installation of the external
            // watches.
            receive(changes);
            let workspace = workspace(path);
            let project = workspace.join("project");
            std::fs::rename(&project, workspace.join("retired")).unwrap();
            std::fs::rename(workspace.join("staged"), &project).unwrap();
            receive(changes);

            while changes.recv_timeout(QUIET_PERIOD).is_ok() {}
            let script = project.join("settings/local/scripts/example.lua");
            std::fs::write(script, "return 42").unwrap();
            receive(changes);
        },
    );
}

fn with_watched_config(
    name: &str,
    exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>),
) {
    with_watched_config_events(name, |path, current, changes, _| {
        exercise(path, current, changes);
    });
}

fn with_watched_config_events(
    name: &str,
    exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>, &Mutex<()>),
) {
    with_watched_config_setup(name, |_| {}, exercise);
}

fn with_watched_config_setup(
    name: &str,
    setup: impl FnOnce(&Path),
    exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>, &Mutex<()>),
) {
    let root = tempfile::Builder::new()
        .prefix(&format!("term41-{name}-"))
        .tempdir()
        .unwrap();
    let base = root.path().join("config");
    let path = base.join("config.toml");
    setup(&path);
    let current = ConfigRuntime::default();
    with_native_watcher(
        &path,
        &current,
        |paths, watcher| {
            paths.refresh(watcher, &path, None);
            current.publish(
                &mut current.lock(),
                LiveConfig::new(load_startup_config(&path).config),
            );
        },
        |changes, delivery| exercise(&path, &current, &changes, delivery),
    );
}

fn with_native_watcher(
    path: &Path,
    current: &ConfigRuntime,
    setup: impl FnOnce(&mut WatchPaths, &mut RecommendedWatcher),
    exercise: impl FnOnce(mpsc::Receiver<()>, &Mutex<()>),
) {
    let delivery = Arc::new(Mutex::new(()));
    std::thread::scope(|scope| {
        // Dropping the sender must stop the worker even when a test panics.
        let (sender, events) = watch_event_channel();
        let weak = Arc::downgrade(&sender);
        let event_delivery = delivery.clone();
        let mut watcher = watch_config_dir(path, move |message| {
            let _delivery = event_delivery.lock();
            if let Some(sender) = weak.upgrade() {
                let _ = sender.send(message);
            }
        })
        .unwrap();
        let mut paths = WatchPaths::default();
        setup(&mut paths, &mut watcher);
        let (changed, changes) = mpsc::channel();
        scope.spawn(move || {
            watch_config_events(
                watcher,
                events,
                path,
                current,
                paths,
                None,
                ScriptWatchPaths::resolve,
                |_| {
                    let _ = changed.send(());
                },
            );
        });
        exercise(changes, &delivery);
    });
}

#[track_caller]
fn wait_for_config(
    current: &ConfigRuntime,
    changes: &mpsc::Receiver<()>,
    expected: &str,
    matches: impl Fn(&ConfigSnapshot) -> bool,
) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            panic!("timed out waiting for {expected}");
        };
        if let Err(error) = changes.recv_timeout(remaining) {
            panic!("waiting for {expected}: {error}");
        }
        if matches(&current.lock().as_ref().unwrap().config) {
            return;
        }
    }
}

#[cfg(unix)]
#[track_caller]
fn wait_for_catalog_command(
    current: &ConfigRuntime,
    changes: &mpsc::Receiver<()>,
    command: &str,
) {
    wait_for_config(
        current,
        changes,
        &format!("catalog command {command:?}"),
        |config| {
            config
                .command_editor
                .command_completions
                .iter()
                .any(|entry| entry.command == command)
        },
    );
}

#[track_caller]
fn wait_for_first_catalog_command(
    current: &ConfigRuntime,
    changes: &mpsc::Receiver<()>,
    command: &str,
) {
    wait_for_config(
        current,
        changes,
        &format!("first catalog command {command:?}"),
        |config| {
            config
                .command_editor
                .command_completions
                .first()
                .is_some_and(|entry| entry.command == command)
        },
    );
}

#[test]
fn reloading_an_invalid_replacement_does_not_enable_default_shortcuts() {
    use crate::keybindings::KeyModifiers;
    use crate::keybindings::KeySpec;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "").unwrap();
    let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
    let key = KeySpec::Char('w');
    let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    let binding = || {
        current
            .lock()
            .as_ref()
            .unwrap()
            .config
            .keybindings
            .lookup_key(&key, mods)
    };
    assert_eq!(binding(), Some(crate::keybindings::Action::CloseActiveTab));

    std::fs::write(
        &path,
        r#"keybindings = [{ keys = "Ctrl+Shift+W", action = "typo" }]"#,
    )
    .unwrap();

    assert_eq!(
        publish_config(
            &current,
            &path,
            &mut CompletionCatalogs::default(),
            load_from(&path),
            ConfigReload::Confirmed,
        ),
        Some(ConfigChange::SETTINGS)
    );
    assert_eq!(binding(), None);
}

#[test]
fn reloading_merge_keybindings_merges_and_unbinds_defaults() {
    use crate::keybindings::Action;
    use crate::keybindings::KeyModifiers;
    use crate::keybindings::KeySpec;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "").unwrap();
    let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
    let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
    let lookup = |key: char, mods: KeyModifiers| {
        current
            .lock()
            .as_ref()
            .unwrap()
            .config
            .keybindings
            .lookup_key(&KeySpec::Char(key), mods)
    };

    std::fs::write(
        &path,
        r#"
merge_keybindings = true
keybindings = [
    { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
    { keys = "Ctrl+Shift+W", action = "None" },
]
"#,
    )
    .unwrap();
    assert_eq!(
        publish_config(
            &current,
            &path,
            &mut CompletionCatalogs::default(),
            load_from(&path),
            ConfigReload::Confirmed,
        ),
        Some(ConfigChange::SETTINGS)
    );
    assert_eq!(lookup('f', ctrl_alt), Some(Action::JumpToPreviousFailed));
    assert_eq!(lookup('w', ctrl_shift), None);
    assert_eq!(lookup('c', ctrl_shift), Some(Action::Copy));

    std::fs::write(
        &path,
        r#"
merge_keybindings = false
keybindings = [{ keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" }]
"#,
    )
    .unwrap();
    assert_eq!(
        publish_config(
            &current,
            &path,
            &mut CompletionCatalogs::default(),
            load_from(&path),
            ConfigReload::Confirmed,
        ),
        Some(ConfigChange::SETTINGS)
    );
    assert_eq!(lookup('f', ctrl_alt), Some(Action::JumpToPreviousFailed));
    assert_eq!(lookup('c', ctrl_shift), None);
}

#[cfg(unix)]
#[test]
fn reloads_config_after_an_intermediate_symlink_is_replaced() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("config");
    let external = root.path().join("external");
    let routing = root.path().join("routing");
    let path = base.join("config.toml");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir(&routing).unwrap();
    for (version, size) in [("old", 12), ("new", 22), ("latest", 32)] {
        let dir = external.join(version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), format!("font_size = {size}")).unwrap();
    }
    std::os::unix::fs::symlink(external.join("old"), routing.join("current")).unwrap();
    std::os::unix::fs::symlink(routing.join("current/config.toml"), &path).unwrap();
    let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
    assert_eq!(current.lock().as_ref().unwrap().config.font_size, 12.0);
    with_native_watcher(
        &path,
        &current,
        |paths, watcher| refresh_watches(paths, watcher, &path, &current),
        |changes, _| {
            let replacement = routing.join("replacement");
            std::os::unix::fs::symlink(external.join("new"), &replacement).unwrap();
            std::fs::rename(replacement, routing.join("current")).unwrap();
            receive(&changes);
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 22.0);

            std::fs::write(external.join("new/config.toml"), "opacity = 0.7").unwrap();
            wait_for_config(
                &current,
                &changes,
                "opacity 0.7 after editing the new target",
                |config| config.opacity == 0.7,
            );

            let next = root.path().join("next");
            std::fs::create_dir(&next).unwrap();
            std::os::unix::fs::symlink(external.join("latest"), next.join("current")).unwrap();
            std::fs::rename(&routing, root.path().join("retired")).unwrap();
            std::fs::rename(next, &routing).unwrap();
            wait_for_config(
                &current,
                &changes,
                "config through replaced directory",
                |config| config.font_size == 32.0,
            );
            std::fs::write(external.join("latest/config.toml"), "opacity = 0.8").unwrap();
            wait_for_config(
                &current,
                &changes,
                "save at new external config",
                |config| config.opacity == 0.8,
            );
        },
    );
}

#[cfg(unix)]
#[test]
fn reloads_when_the_external_target_of_a_dangling_config_link_is_created() {
    check_dangling_config_link(false);
}

#[cfg(unix)]
#[test]
fn reloads_when_regular_config_is_replaced_with_a_dangling_link() {
    check_dangling_config_link(true);
}

#[cfg(unix)]
#[test]
fn reloads_when_an_external_config_target_is_replaced_by_a_dangling_link() {
    with_watched_config("external-target-replaced", |path, current, changes| {
        let root = path.parent().unwrap().parent().unwrap();
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        fs::create_dir(&old_dir).unwrap();
        fs::create_dir(&new_dir).unwrap();
        let old_target = old_dir.join("config.toml");
        let new_target = new_dir.join("config.toml");
        fs::write(&old_target, "opacity = 0.7").unwrap();
        symlink(&old_target, path).unwrap();
        wait_for_config(current, changes, "the original external config", |config| {
            config.opacity == 0.7
        });

        let replacement = old_dir.join("link");
        symlink(&new_target, &replacement).unwrap();
        fs::rename(replacement, old_target).unwrap();
        assert_eq!(
            changes.recv_timeout(QUIET_PERIOD),
            Err(mpsc::RecvTimeoutError::Timeout)
        );

        fs::write(new_target, "opacity = 0.5").unwrap();
        wait_for_config(current, changes, "the new external config", |config| {
            config.opacity == 0.5
        });
    });
}

#[cfg(unix)]
fn check_dangling_config_link(replace: bool) {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("config");
    let external = root.path().join("external");
    let path = base.join("config.toml");
    let target = external.join("missing/config.toml");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir(&external).unwrap();
    if replace {
        std::fs::write(&path, "font_size = 19").unwrap();
    } else {
        std::os::unix::fs::symlink(&target, &path).unwrap();
    }
    let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
    with_native_watcher(
        &path,
        &current,
        |paths, watcher| {
            refresh_watches(paths, watcher, &path, &current);
            assert_eq!(
                replace,
                !paths
                    .external_config_dirs
                    .contains(&external.canonicalize().unwrap())
            );
        },
        |changes, _| {
            if replace {
                let replacement = base.join("replacement");
                std::os::unix::fs::symlink(&target, &replacement).unwrap();
                std::fs::rename(replacement, &path).unwrap();
                assert!(changes.recv_timeout(QUIET_PERIOD).is_err());
                assert_eq!(current.lock().as_ref().unwrap().config.font_size, 19.0);
            }
            std::fs::create_dir(target.parent().unwrap()).unwrap();
            std::fs::write(&target, "background_opacity = 0.7").unwrap();
            receive(&changes);
            assert_eq!(
                current.lock().as_ref().unwrap().config.background_opacity,
                0.7
            );

            // The initial load may only have seen the directory appear.
            // Once watched, a save can also change the live grid.
            std::fs::write(&target, "font_size = 33").unwrap();
            if current.lock().as_ref().unwrap().config.font_size != 33.0 {
                wait_for_config(
                    &current,
                    &changes,
                    "font size 33 after editing the target",
                    |config| config.font_size == 33.0,
                );
            }
        },
    );
}

#[test]
fn reloads_config_created_after_startup_without_a_config_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("term41");
    assert!(!dir.exists());
    let path = dir.join("config.toml");
    let current = ConfigRuntime::with_config(Config::default());

    with_native_watcher(
        &path,
        &current,
        |_, _| {},
        |changes, _| {
            assert!(!path.exists());
            std::fs::write(&path, "font_size = 37").unwrap();

            wait_for_config(
                &current,
                &changes,
                "font size 37 from the new config",
                |config| config.font_size == 37.0,
            );
        },
    );
}

#[test]
fn loads_completion_file_created_below_a_missing_external_directory() {
    check_completion_file_creation(false);
}

#[cfg(unix)]
#[test]
fn loads_completions_when_an_external_symlink_target_is_created() {
    check_completion_file_creation(true);
}

#[cfg(unix)]
#[test]
fn reloads_completions_when_an_external_parent_link_is_replaced() {
    with_watched_config_setup(
        "completion-link",
        |path| {
            let base = path.parent().unwrap();
            let external = base.with_file_name("external");
            std::fs::create_dir_all(base).unwrap();
            for command in ["alpha", "beta", "gamma"] {
                let dir = external.join(command);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    dir.join("commands.json"),
                    format!(r#"{{"command":"{command}"}}"#),
                )
                .unwrap();
            }
            let routing = external.join("routing");
            std::fs::create_dir(&routing).unwrap();
            let link = routing.join("current");
            std::os::unix::fs::symlink("../alpha", &link).unwrap();
            let catalog = base.join("catalog.json");
            std::os::unix::fs::symlink(link.join("commands.json"), &catalog).unwrap();
            std::fs::write(
                path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}']\n",
                    catalog.display()
                ),
            )
            .unwrap();
        },
        |path, current, changes, _| {
            let external = path.parent().unwrap().with_file_name("external");
            let routing = external.join("routing");
            wait_for_catalog_command(current, changes, "alpha");
            let replacement = routing.join("next");
            std::os::unix::fs::symlink("../beta", &replacement).unwrap();
            std::fs::rename(replacement, routing.join("current")).unwrap();
            wait_for_catalog_command(current, changes, "beta");

            let next = external.join("next");
            std::fs::create_dir(&next).unwrap();
            std::os::unix::fs::symlink("../gamma", next.join("current")).unwrap();
            std::fs::rename(&routing, external.join("retired")).unwrap();
            std::fs::rename(next, routing).unwrap();
            wait_for_catalog_command(current, changes, "gamma");
            std::fs::write(
                external.join("gamma/commands.json"),
                r#"{"command":"delta"}"#,
            )
            .unwrap();
            wait_for_catalog_command(current, changes, "delta");
        },
    );
}

fn check_completion_file_creation(dangling_symlink: bool) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("config");
    let path = dir.join("config.toml");
    let parent = root.path().join("external");
    let completion = parent.join("missing").join("commands.json");
    std::fs::create_dir_all(&parent).unwrap();
    let current = ConfigRuntime::default();
    with_native_watcher(
        &path,
        &current,
        |paths, watcher| {
            let configured_path = if dangling_symlink {
                #[cfg(unix)]
                {
                    let link = dir.join("commands.json");
                    std::os::unix::fs::symlink(&completion, &link).unwrap();
                    link
                }
                #[cfg(not(unix))]
                unreachable!("only Unix runs the dangling symlink test");
            } else {
                completion.clone()
            };
            std::fs::write(
                &path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}']\n",
                    configured_path.display()
                ),
            )
            .unwrap();
            current.publish(
                &mut current.lock(),
                LiveConfig::new(load_startup_config(&path).config),
            );
            assert!(
                current
                    .lock()
                    .as_ref()
                    .unwrap()
                    .config
                    .command_editor
                    .command_completions
                    .is_empty()
            );
            paths.completions.insert(
                configured_path.clone(),
                completion_watch_paths(&configured_path),
            );
            refresh_watches(paths, watcher, &path, &current);
            assert!(
                paths
                    .external_file_directories(&path)
                    .contains(&parent.canonicalize().unwrap())
            );
        },
        |changes, _| {
            std::fs::create_dir_all(completion.parent().unwrap()).unwrap();
            std::fs::write(
                &completion,
                r#"[{"command":"example","subcommands":{"run":["--fast"]}}]"#,
            )
            .unwrap();
            wait_for_first_catalog_command(&current, &changes, "example");
        },
    );
}

#[test]
fn failed_publications_keep_the_last_config_until_a_valid_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let catalog_path = dir.path().join("commands.json");
    std::fs::write(&catalog_path, r#"{"command":"example"}"#).unwrap();
    let entries = read_catalog(&catalog_path).unwrap().unwrap();
    let mut catalogs = CompletionCatalogs::default();
    catalogs.apply(catalog_path.clone(), Some(entries.clone()));
    let previous_editor = crate::CommandEditorConfig {
        completion_files: vec![catalog_path.clone()],
        command_completions: entries.clone().into(),
        max_persistent_history_per_dir: 50,
        ..Default::default()
    };
    let current = ConfigRuntime::with_config(Config {
        font_size: 37.0,
        gutter: false,
        command_editor: previous_editor.clone(),
        ..Config::default()
    });

    let mut publish = |replacement| {
        publish_config(
            &current,
            &path,
            &mut catalogs,
            replacement,
            ConfigReload::Confirmed,
        )
    };
    let assert_unchanged = || {
        let current = current.lock();
        let config = &current.as_ref().unwrap().config;
        assert_eq!(config.font_size, 37.0);
        assert!(!config.gutter);
        assert_eq!(config.reload, ConfigReload::Unconfirmed);
        assert_eq!(config.command_editor, previous_editor);
    };

    let replacement = load_from(&path);
    assert!(matches!(
        &replacement,
        Err(ConfigLoadError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound
    ));
    assert_eq!(publish(replacement), None);
    assert_unchanged();

    std::fs::write(&path, "font_size = [").unwrap();
    let replacement = load_from(&path);
    assert!(matches!(&replacement, Err(ConfigLoadError::Parse { .. })));
    assert_eq!(publish(replacement), None);
    assert_unchanged();

    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_CONFIG_BYTES + 1)
        .unwrap();
    let replacement = load_from(&path);
    assert!(matches!(
        &replacement,
        Err(ConfigLoadError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::InvalidData
    ));
    assert_eq!(publish(replacement), None);
    assert_unchanged();

    let catalog_path = toml::Value::try_from(&catalog_path).unwrap();
    std::fs::write(
        &path,
        format!(
            "font_size = 19\ngutter = true\n[command_editor]\nmax_persistent_history_per_dir = \
             10\ncompletion_files = [{catalog_path}]"
        ),
    )
    .unwrap();
    assert_eq!(
        publish(load_from(&path)),
        Some(ConfigChange {
            persistent_history_trim: Some(10),
            ..ConfigChange::SETTINGS
        })
    );
    let current = current.lock();
    let config = &current.as_ref().unwrap().config;
    assert_eq!(config.font_size, 19.0);
    assert!(config.gutter);
    assert_eq!(config.reload, ConfigReload::Confirmed);
    assert_eq!(config.command_editor.max_persistent_history_per_dir, 10);
    assert_eq!(config.command_editor.command_completions.as_ref(), entries);
}

#[cfg(unix)]
#[test]
fn config_fifo_is_rejected_without_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || send.send(load_from(&path)).unwrap());
    let result = receive.recv_timeout(TEST_TIMEOUT);
    assert!(matches!(
        result.unwrap(),
        Err(ConfigLoadError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::InvalidData
    ));
}
