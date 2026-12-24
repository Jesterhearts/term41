use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use commands41::CommandLineView;
use commands41::EditorSettings;
use commands41::PathCompletionCache;
use commands41::PathCompletionRequest;
use commands41::PathCompletionResult;
use commands41::PathCompletionSource;
use commands41::ShellSyntax;
use config41::CommandEditorConfig;
use winit::window::Window;

use super::CommandPaletteAccept;
use super::CommandPaletteInvocation;
use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::command_editor_history_entries;
use super::command_editor_view;
use super::command_editor_view_context;
use super::command_editor_view_open_for_input_tab;
use super::command_palette::set_command_palette_query;
use super::command_palette_selected_invocation;
use super::command_palette_view;
use super::complete_command_palette_selection;
use super::move_command_palette_selection;
use super::notify_interaction_changed;
use super::paste::DeferredEditorAction;
use super::paste::EDITOR_PASTE_UNAVAILABLE;
use super::paste::EditorPasteOutcome;
use super::paste::MAX_EDITOR_PASTE_BYTES;
use super::paste::PasteTerminalState;
use super::paste::pending_editor_actions;
use super::shell_editing::ShellEditPolicy;
use super::shell_editing::prepare_editor_paste;
use super::show_toast;
use crate::command_catalog::CatalogKey;

pub(super) fn command_editor_config(render: &RenderRuntime) -> Arc<CommandEditorConfig> {
    Arc::clone(&render.input_state.lock().command_editor_config)
}

pub(crate) fn command_palette_is_open(render: &RenderRuntime) -> bool {
    render.input_state.lock().command_palette.is_some()
}

pub(crate) fn open_command_palette(host: &mut WindowHost) {
    host.modals.invalidate_history_lookup();
    super::stop_selection_drag(&mut host.mouse);
    host.mouse.wheel.reset();
    host.mouse.palette_pressed_row = None;
    host.render.input_state.lock().command_palette = Some(command_palette_view());
    host.notify_interaction_changed();
}

pub(crate) fn close_command_palette(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    render.input_state.lock().command_palette = None;
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn move_host_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    delta: isize,
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    move_command_palette_selection(view, delta);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn update_command_palette_query(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    update: impl FnOnce(&mut String),
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    let mut query = view.query.clone();
    update(&mut query);
    set_command_palette_query(view, query);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn complete_host_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    if complete_command_palette_selection(view) {
        drop(state);
        notify_interaction_changed(input, render, startup, window);
    }
}

pub(crate) fn accept_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) -> Option<CommandPaletteInvocation> {
    let mut state = render.input_state.lock();
    let view = state.command_palette.as_mut()?;
    match command_palette_selected_invocation(view)? {
        CommandPaletteAccept::Ready(invocation) => {
            state.command_palette = None;
            drop(state);
            notify_interaction_changed(input, render, startup, window);
            Some(invocation)
        }
        CommandPaletteAccept::NeedsArgument => {
            let completed = complete_command_palette_selection(view);
            drop(state);
            if completed {
                notify_interaction_changed(input, render, startup, window);
            }
            None
        }
    }
}

pub(crate) fn command_editor_is_open_for_tab(
    render: &RenderRuntime,
    tab_id: TabId,
) -> bool {
    let state = render.input_state.lock();
    command_editor_view_open_for_input_tab(&state, Some(tab_id))
}

pub(crate) fn set_command_editor_view(
    host: &mut WindowHost,
    tab_id: TabId,
    mut view: Option<CommandLineView>,
    settings: Option<&EditorSettings>,
    policy: super::shell_editing::ShellEditPolicy,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    let sync_result = if let Some(view) = &mut view
        && let Some(target) = host.input.endpoints.get_mut(&tab_id)
    {
        super::sync_shell_input(target, view, policy, expected)
    } else {
        Ok(false)
    };
    let restored_settings;
    let settings = match sync_result {
        Ok(true)
            if host
                .input
                .endpoints
                .get(&tab_id)
                .is_some_and(super::shell_editing_active) =>
        {
            settings
        }
        Ok(_) => {
            view = None;
            None
        }
        Err(_) => {
            (view, restored_settings) = command_editor_view_and_settings(host, tab_id);
            restored_settings.as_ref()
        }
    };
    if host.input.active_tab == Some(tab_id) {
        let request = view
            .as_ref()
            .and(settings)
            .and_then(|settings| path_completion_request(host, tab_id, settings));
        host.command.path_completions.update(tab_id, request);
        start_path_completion(host, Instant::now());
    }
    {
        let mut state = host.render.input_state.lock();
        if let Some(view) = view {
            state.command_editor_views.insert(tab_id, view);
        } else {
            state.command_editor_views.remove(&tab_id);
        }
    }
    host.notify_interaction_changed();
    sync_result
}

pub(crate) fn refresh_command_editor_view(host: &mut WindowHost) {
    let Some(tab_id) = host.input.active_tab else {
        host.command.path_completions.clear();
        host.render.input_state.lock().command_editor_views.clear();
        host.notify_interaction_changed();
        return;
    };
    refresh_command_editor_view_for_tab(host, tab_id);
}

impl WindowHost {
    pub(crate) fn invalidate_persistent_history(&mut self) {
        super::history_actions::refresh_history_deletion(self);
        self.command.recent_history.retain(|_, recent| {
            if recent.load == super::RecentHistoryLoad::Idle {
                return false;
            }
            // Let the pending reply retire the request without restoring stale
            // entries.
            recent.entries = Arc::default();
            recent.load = super::RecentHistoryLoad::Invalidated;
            true
        });
        self.command.merged_history = Default::default();
        for endpoint in self.input.endpoints.values_mut() {
            endpoint.command_editor.invalidate_history_completions();
        }
        refresh_command_editor_view(self);
    }
}

pub(crate) fn refresh_command_editor_view_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let (view, settings) = command_editor_view_and_settings(host, tab_id);
    if let Err(error) = set_command_editor_view(
        host,
        tab_id,
        view,
        settings.as_ref(),
        ShellEditPolicy::Refresh,
        None,
    ) {
        show_toast(host, error);
    }
}

fn command_editor_view_and_settings(
    host: &mut WindowHost,
    tab_id: TabId,
) -> (Option<CommandLineView>, Option<EditorSettings>) {
    let config = command_editor_config(&host.render);
    let settings = command_editor_settings_for_view(host, tab_id, &config);
    let view = settings.as_ref().and_then(|settings| {
        let target = host.input.endpoints.get_mut(&tab_id)?;
        command_editor_view(&mut target.command_editor, settings, config.vim_mode)
    });
    (view, settings)
}

pub(super) fn command_editor_settings_for_view(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
) -> Option<EditorSettings> {
    if !config.enabled {
        return None;
    }
    let target = host.input.endpoints.get_mut(&tab_id)?;
    super::adopt_shell_input(target);
    if !super::shell_editing_active(target) {
        return None;
    }
    let context = command_editor_view_context(&target.terminal.lock())?;
    prepare_command_editor_settings(host, tab_id, config, context, false)
}

#[cfg(test)]
pub(super) fn insert_command_editor_text(
    host: &mut WindowHost,
    tab_id: TabId,
    text: String,
) -> Result<EditorPasteOutcome, &'static str> {
    insert_command_editor_paste(host, tab_id, text, None)
}

pub(super) fn insert_command_editor_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    text: String,
    expected: Option<PasteTerminalState>,
) -> Result<EditorPasteOutcome, &'static str> {
    let config = command_editor_config(&host.render);
    if !config.enabled {
        return Err(EDITOR_PASTE_UNAVAILABLE);
    }
    let endpoint = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    let (target, context) =
        prepare_editor_paste(endpoint, expected)?.ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    if let Some(actions) = pending_editor_actions(endpoint) {
        actions.push(DeferredEditorAction::Paste { text, target });
        return Ok(EditorPasteOutcome::Queued);
    }

    // Count the original bytes so newline normalization also stays bounded.
    if endpoint.command_editor.len_after_insert(text.len()) > MAX_EDITOR_PASTE_BYTES {
        return Err("Paste exceeds the command editor size limit");
    }
    let settings = prepare_command_editor_settings(host, tab_id, &config, context, false)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    let endpoint = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    commands41::apply_input(
        &mut endpoint.command_editor,
        super::command_editor::editor_paste_input(text),
        &settings,
    );
    let view = command_editor_view(&mut endpoint.command_editor, &settings, config.vim_mode);
    if set_command_editor_view(
        host,
        tab_id,
        view,
        Some(&settings),
        ShellEditPolicy::Paste,
        Some(target),
    )? {
        Ok(EditorPasteOutcome::Applied)
    } else {
        Err(EDITOR_PASTE_UNAVAILABLE)
    }
}

fn editor_command_words(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    current_dir: Option<&Path>,
) -> crate::command_catalog::CommandCatalog {
    let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
        return Default::default();
    };
    let key = CatalogKey::new(
        config,
        endpoint.launch.environment.as_deref(),
        current_dir,
        endpoint.hooked_shell,
    );
    let proxy = host.render.event_proxy.clone();
    host.command.catalogs.get_or_load(key, |key| {
        runtime41::spawn_blocking(move || {
            let catalog = crate::command_catalog::CommandCatalog::load(key);
            proxy.send_event(WindowMessage::CommandCatalogLoaded(catalog));
        })
        .is_ok()
    })
}

pub(super) fn prepare_command_editor_settings(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    context: super::CommandEditorContext,
    retry_path_completion: bool,
) -> Option<EditorSettings> {
    let catalog = editor_command_words(host, tab_id, config, context.filesystem_dir());
    let history_entries = command_editor_history_entries(host, tab_id, config, &context);
    if retry_path_completion {
        host.command
            .path_completions
            .retry_exhausted_request(tab_id);
    }
    let target = host.input.endpoints.get(&tab_id)?;
    let shell = target.hooked_shell;
    let allow_multiline_history = context.can_replay_multiline(shell);
    Some(EditorSettings {
        completion_words: config.completions.clone(),
        command_words: catalog.names(),
        command_paths: catalog.paths(),
        command_completions: config.command_completions.clone(),
        history_entries,
        vim_mode: config.vim_mode,
        current_dir: context.physical_dir.or(context.current_dir),
        home_dir: session_completion_home(target),
        max_history: config.max_history,
        allow_multiline_history,
        syntax: shell_syntax(shell),
        path_completion: host.command.path_completions.source(tab_id),
    })
}

pub(crate) fn session_completion_home(target: &super::InputEndpoint) -> Option<PathBuf> {
    shellhist41::ShellHistoryContext {
        environment: target.launch.environment.as_deref(),
        cwd: None,
    }
    .home_directory()
}

fn shell_syntax(shell: Option<hooks41::Shell>) -> ShellSyntax {
    match shell {
        Some(hooks41::Shell::Fish) => ShellSyntax::Fish,
        Some(hooks41::Shell::Nushell) => ShellSyntax::Nushell,
        Some(hooks41::Shell::PowerShell) => ShellSyntax::PowerShell,
        _ => ShellSyntax::Posix,
    }
}

fn path_completion_request(
    host: &WindowHost,
    id: TabId,
    settings: &EditorSettings,
) -> Option<PathCompletionRequest> {
    host.input
        .endpoints
        .get(&id)?
        .command_editor
        .path_completion_request(settings.into())
}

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
    let (mut host, _events) = super::test_support::headless_host();
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    endpoint.hooked_shell = Some(hooks41::Shell::Fish);
    commands41::apply_input(
        &mut endpoint.command_editor,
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
            .command_editor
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

    let (mut host, events) = super::test_support::headless_host();
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    endpoint.launch.environment = Some(vec![("PATH".into(), "bin".into())].into());
    *host.command.history_writer.borrow_mut() = crate::history_runtime::spawn_history_writer(
        root.path().join("history.sqlite3"),
        crate::app::WindowEventSender::discarded_for_test(),
    );
    commands41::apply_input(
        &mut endpoint.command_editor,
        commands41::EditorInput::Insert("cat ./file-".into()),
        &EditorSettings::default(),
    );
    host.input.endpoints.insert(id, endpoint);
    let context = command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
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
    let context = command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
    let settings = EditorSettings {
        current_dir: Some(first.clone()),
        path_completion: PathCompletionSource::Background(Some(Arc::new(completions))),
        ..EditorSettings::default()
    };
    assert_eq!(
        host.input.endpoints[&id]
            .command_editor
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
    let current = command_editor_view_context(&host.input.endpoints[&id].terminal.lock()).unwrap();
    assert_eq!(current.filesystem_dir(), Some(second.as_path()));
    let config = CommandEditorConfig {
        deep_history_integration: false,
        ..Default::default()
    };
    let settings =
        prepare_command_editor_settings(&mut host, id, &config, context.clone(), false).unwrap();
    assert_eq!(settings.current_dir.as_deref(), Some(first.as_path()));
    let mut catalog = None;
    for _ in 0..2 {
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            crate::app::AppEvent::Window(_, WindowMessage::CommandCatalogLoaded(loaded)) => {
                catalog = Some(loaded);
            }
            crate::app::AppEvent::Window(
                _,
                WindowMessage::RecentHistoryLoaded { key, entries },
            ) => {
                assert_eq!(key.cwd, first);
                assert!(key.physical);
                host.handle_message(WindowMessage::RecentHistoryLoaded { key, entries })
                    .unwrap();
            }
            _ => panic!("expected a command catalog or history result"),
        }
    }
    let catalog = catalog.unwrap();
    assert!(catalog.names().iter().any(|name| name == "tool-one"));
    assert!(!catalog.names().iter().any(|name| name == "tool-two"));
    host.handle_message(WindowMessage::CommandCatalogLoaded(catalog))
        .unwrap();
    let cached = prepare_command_editor_settings(&mut host, id, &config, context, false).unwrap();
    assert!(cached.command_words.iter().any(|name| name == "tool-one"));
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
    desired: Option<(TabId, PathCompletionRequest)>,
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
    fn update(
        &mut self,
        id: TabId,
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

    fn clear(&mut self) {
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
        id: TabId,
    ) -> PathCompletionSource {
        self.source_at(id, Instant::now())
    }

    fn source_at(
        &self,
        id: TabId,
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
        id: TabId,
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
        deliver: impl FnOnce(TabId, u64, PathCompletionResult) + Send + 'static,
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
        id: TabId,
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

#[cfg(test)]
#[track_caller]
fn start_test_scan(
    paths: &mut PathCompletions,
    now: Instant,
) -> std::sync::mpsc::Receiver<(TabId, u64, PathCompletionResult)> {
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
    let id = TabId(1);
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
    let id = TabId(1);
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
    let id = TabId(1);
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

fn start_path_completion(
    host: &mut WindowHost,
    now: Instant,
) {
    let proxy = host.render.event_proxy.clone();
    if let Err(error) = host.command.path_completions.start(
        now,
        PathCompletionRequest::scan_until_cached,
        move |tab_id, generation, result| {
            proxy.send_event(WindowMessage::PathCompletionLoaded {
                tab_id,
                generation,
                result,
            });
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
    id: TabId,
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

pub(crate) fn toggle_command_editor(host: &mut WindowHost) {
    let enabled = {
        let mut state = host.render.input_state.lock();
        std::sync::Arc::make_mut(&mut state.command_editor_config).enabled =
            !state.command_editor_config.enabled;
        if !state.command_editor_config.enabled {
            state.command_editor_views.clear();
        }
        state.command_editor_config.enabled
    };
    if !enabled {
        for target in host.input.endpoints.values_mut() {
            super::suspend_shell_editing(target);
        }
    }
    refresh_command_editor_view(host);
    let active_target = host
        .input
        .active_tab
        .and_then(|id| host.input.endpoints.get(&id));
    let message = if !enabled {
        "Command editor: off"
    } else if active_target.is_some_and(|target| {
        target
            .hooked_shell
            .is_none_or(|shell| shell == hooks41::Shell::Nushell)
            && !target.terminal.lock().has_seen_authenticated_shell_prompt()
    }) {
        "Command editor needs a new tab with shell hooks"
    } else if active_target.is_some_and(super::shell_editing_suspended_at_current_prompt) {
        "Command editor: on, resumes at the next empty shell prompt"
    } else {
        "Command editor: on"
    };
    show_toast(host, message);
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use commands41::CommandEditor;
    use commands41::apply_input;
    #[cfg(unix)]
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::NamedKey;

    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;

    #[cfg(unix)]
    #[test]
    fn configured_completions_reuse_the_snapshot_until_a_nested_argument_changes() {
        use commands41::EditorInput;

        let id = TabId(1);
        let (mut host, _events) = headless_host();
        let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        let mut config = CommandEditorConfig {
            command_completions: [config41::CommandCompletionConfig {
                command: "cargo".into(),
                subcommands: vec![config41::SubcommandCompletionConfig {
                    name: "test".into(),
                    arguments: vec!["--lib".into()],
                }],
            }]
            .into(),
            ..Default::default()
        };
        let settings =
            prepare_command_editor_settings(&mut host, id, &config, Default::default(), false)
                .unwrap();
        assert!(Arc::ptr_eq(
            &settings.command_completions,
            &config.command_completions
        ));
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo test --".into()),
            &settings,
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("lib")
        );

        Arc::make_mut(&mut config.command_completions)[0].subcommands[0].arguments[0] =
            "--doc".into();
        let updated =
            prepare_command_editor_settings(&mut host, id, &config, Default::default(), false)
                .unwrap();
        assert!(Arc::ptr_eq(
            &updated.command_completions,
            &config.command_completions
        ));
        assert_eq!(
            settings.command_completions[0].subcommands[0].arguments,
            ["--lib"]
        );
        apply_input(&mut editor, EditorInput::Complete, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test --doc");
    }

    #[cfg(unix)]
    #[test]
    fn enabling_editor_explains_when_the_active_tab_needs_hooks() {
        let id = TabId(1);
        for (hooked_shell, token, markers, expect_editor, expect_hooks_warning) in [
            (None, None, b"".as_slice(), false, true),
            (None, None, b"\x1b]133;A\x07\x1b]133;B\x07", false, true),
            (Some(hooks41::Shell::Nushell), None, b"", false, true),
            (Some(hooks41::Shell::Bash), Some("test"), b"", false, false),
            (
                None,
                Some("test"),
                b"\x1b]133;A\x07\x1b]133;B;term41=test\x07",
                true,
                false,
            ),
            (
                None,
                Some("test"),
                b"\x1b]133;A\x07\x1b]133;B;term41=test\x07\x1b]133;C\x07",
                false,
                false,
            ),
        ] {
            let (mut host, _events) = super::super::test_support::headless_host();
            let mut terminal = TestTerm::new_80x24();
            terminal.set_shell_prompt_token(token);
            terminal.process(markers);
            let (mut endpoint, _pty, _reader) =
                super::super::test_support::test_pty(id, terminal.inner, "exec cat");
            endpoint.hooked_shell = hooked_shell;
            host.input.active_tab = Some(id);
            host.input.endpoints.insert(id, endpoint);
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = false;

            toggle_command_editor(&mut host);

            assert!(command_editor_config(&host.render).enabled);
            assert_eq!(
                command_editor_is_open_for_tab(&host.render, id),
                expect_editor
            );
            let state = host.render.input_state.lock();
            assert_eq!(
                state.toast.as_ref().unwrap().text,
                if expect_hooks_warning {
                    "Command editor needs a new tab with shell hooks"
                } else {
                    "Command editor: on"
                },
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn reenabling_editor_explains_when_editing_resumes() {
        let id = TabId(1);
        let (mut host, _events) = headless_host();
        let mut terminal = TestTerm::new_80x24();
        terminal.set_shell_prompt_token(Some("test"));
        terminal.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test\x07");
        let (endpoint, _pty, _reader) = test_pty(id, terminal.inner, "exec cat");
        host.input.active_tab = Some(id);
        host.input.endpoints.insert(id, endpoint);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        refresh_command_editor_view(&mut host);
        assert!(command_editor_is_open_for_tab(&host.render, id));

        toggle_command_editor(&mut host);
        toggle_command_editor(&mut host);

        assert!(command_editor_config(&host.render).enabled);
        assert!(!command_editor_is_open_for_tab(&host.render, id));
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Command editor: on, resumes at the next empty shell prompt"
        );

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&id].terminal.lock(),
            b"\r\n\x1b]133;A\x07$ \x1b]133;B;term41=test\x07",
        );
        refresh_command_editor_view(&mut host);
        assert!(command_editor_is_open_for_tab(&host.render, id));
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
        let tab = TabId(1);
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
        let first_tab = TabId(1);
        let second_tab = TabId(2);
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
        let view = command_editor_view(&mut second, &settings_two, false).unwrap();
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
