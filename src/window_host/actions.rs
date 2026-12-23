//! Dispatch keybinding and command palette actions from the window thread.

use std::sync::atomic::Ordering;

use clip41::ClipboardKind;
use config41::keybindings::Action;
use terminal41::selection::search_active;
use terminal41::view::ScrollTarget;
use terminal41::view::SearchAction;

use super::CommandPaletteArgument;
use super::CommandPaletteInvocation;
use super::InputEndpoint;
use super::RecordingStart;
use super::TabId;
use super::WindowHost;
use super::command_editor_is_open_for_tab;
use super::copy_active_selection_to_clipboard;
use super::open_clear_all_history_confirmation;
use super::open_clear_directory_history_confirmation;
use super::open_command_palette;
use super::open_history_deletion;
use super::paste::LocalPasteDestination;
use super::paste::discard_search_paste;
use super::paste::request_editor_paste;
use super::paste::request_local_paste;
use super::send;
use super::show_recording_start_popup;
use super::show_toast;
use super::stop_selection_drag;
use super::toggle_command_editor;
use crate::app::WindowLifecycleEvent;
use crate::output_recording::next_recording_path;
use crate::renderer::RenderEvent;

/// The thread that runs an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionOwner {
    /// The window thread, which owns terminal input, selection, modal UI, and
    /// per-tab command-editor state.
    Window,
    /// The render thread, which owns the tab list and the background image.
    Render,
}

/// The thread responsible for running `action`.
pub(crate) fn action_owner(action: Action) -> ActionOwner {
    match action {
        Action::CloseWindow | Action::PasteAsBackground | Action::ClearPastedBackground => {
            ActionOwner::Render
        }
        _ => ActionOwner::Window,
    }
}

/// Report an action that reached its owning thread with no handler.
///
/// Panics in debug builds so it surfaces during development, and warns in
/// release so a shipped build leaves a trace instead of doing nothing.
pub(crate) fn report_unhandled_action(
    action: Action,
    owner: ActionOwner,
) {
    debug_assert!(
        false,
        "{owner:?} thread owns {action:?} but has no handler for it"
    );
    warn!("action {action:?} is owned by the {owner:?} thread but has no handler");
}

pub(super) fn dispatch_action(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: TabId,
) {
    let action = invocation.action;
    if run_local_command_palette_invocation(host, invocation, tab_id) {
        host.notify_interaction_changed();
    } else {
        send(&mut host.render, RenderEvent::Action(action));
    }
}

pub(crate) fn run_local_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: TabId,
) -> bool {
    match action {
        Action::CloseWindow | Action::PasteAsBackground | Action::ClearPastedBackground => {
            return false;
        }
        Action::NewTab => open_tab_in_current_directory(host),
        Action::QuitApplication => host
            .render
            .event_proxy
            .send_lifecycle_event(WindowLifecycleEvent::QuitApplication),
        Action::NextTab => select_adjacent_tab(host, tab_id, true),
        Action::PrevTab => select_adjacent_tab(host, tab_id, false),
        Action::OpenCommandPalette => open_command_palette(host),
        Action::SetLogLevel(level) => change_log_level(host, Some(level)),
        Action::RestoreLogLevel => change_log_level(host, None),
        Action::ToggleCommandEditor => toggle_command_editor(host),
        Action::MoveTabToNewWindow => {
            host.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::MoveTab(
                    tab_id,
                    super::TabDestination::NewWindow(None),
                ))
        }
        Action::MoveTabToWindow => host
            .render
            .event_proxy
            .send_lifecycle_event(WindowLifecycleEvent::PickTabDestination(tab_id)),
        Action::ClearAllHistory => open_clear_all_history_confirmation(host),
        Action::ApplyHistoryLimits => super::interaction::review_limits(host),
        Action::ClearDirectoryHistory => open_clear_directory_history_confirmation(host, tab_id),
        Action::ClearHistoryEntries => open_history_deletion(host),
        Action::CloseActiveTab => super::events::request_close_tab(host, tab_id),
        Action::Copy => {
            stop_selection_drag(&mut host.mouse);
            let editor_open = command_editor_is_open_for_tab(&host.render, tab_id);
            copy_active_selection_to_clipboard(
                host,
                tab_id,
                ClipboardKind::Clipboard,
                false,
                editor_open,
            );
        }
        Action::Paste => paste_into_active_field(host, tab_id),
        Action::OpenSearch => {
            if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) {
                host.keyboard
                    .local_keys
                    .retain(|_, owner| *owner != super::LocalKeyOwner::Find(tab_id));
                discard_search_paste(endpoint);
                endpoint.terminal.lock().update_search(SearchAction::Open);
            }
        }
        Action::ScrollPageUp => scroll_page(host, tab_id, true),
        Action::ScrollPageDown => scroll_page(host, tab_id, false),
        Action::ScrollPrevPrompt => scroll_to(host, tab_id, ScrollTarget::PreviousPrompt),
        Action::ScrollNextPrompt => scroll_to(host, tab_id, ScrollTarget::NextPrompt),
        Action::ScrollPrevMark => scroll_to(host, tab_id, ScrollTarget::PreviousMark),
        Action::ScrollNextMark => scroll_to(host, tab_id, ScrollTarget::NextMark),
        Action::JumpToPreviousFailed => {
            scroll_to(host, tab_id, ScrollTarget::PreviousFailedCommand)
        }
        Action::JumpToPreviousCommand => scroll_to(host, tab_id, ScrollTarget::PreviousCommand),
        Action::JumpToPreviousSuccessful => {
            scroll_to(host, tab_id, ScrollTarget::PreviousSuccessfulCommand)
        }
        Action::OpenWindow => {
            if let Some(endpoint) = host.input.endpoints.get(&tab_id) {
                let launch = launch_from_endpoint(endpoint, None);
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::OpenWindow(launch));
            }
        }
        Action::ToggleOutputRecording => toggle_output_recording(host, tab_id),
        Action::CycleEmojiCompatibility => {
            if let Some(endpoint) = host.input.endpoints.get(&tab_id) {
                let mode = endpoint.terminal.lock().cycle_emoji_compatibility_mode();
                info!("emoji compatibility mode: {}", mode.label());
                show_toast(host, format!("Emoji compatibility: {}", mode.label()));
            }
        }
    }
    true
}

fn change_log_level(
    host: &mut WindowHost,
    level: Option<log::LevelFilter>,
) {
    let message = crate::logging::set_override(level).unwrap_or_else(|error| error);
    show_toast(host, message);
}

fn select_adjacent_tab(
    host: &mut WindowHost,
    tab_id: TabId,
    forward: bool,
) {
    let destination = {
        let state = host.render.input_state.lock();
        let tabs = &state.tab_order;
        tabs.iter().position(|id| *id == tab_id).and_then(|idx| {
            let (before, from_current) = tabs.split_at(idx);
            let after = &from_current[1..];
            let can_select = |id: &TabId| host.input.can_select_tab(*id);
            if forward {
                after.iter().chain(before).copied().find(can_select)
            } else {
                before
                    .iter()
                    .rev()
                    .chain(after.iter().rev())
                    .copied()
                    .find(can_select)
            }
        })
    };
    if let Some(id) = destination {
        super::events::select_input_tab(host, id);
    }
}

fn paste_into_active_field(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let kind = ClipboardKind::Clipboard;
    let find_open = host
        .input
        .endpoints
        .get(&tab_id)
        .is_some_and(|endpoint| search_active(&endpoint.terminal.lock().search));
    if find_open {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Search);
    } else if !request_editor_paste(host, tab_id, kind) {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Terminal);
    }
}

fn scroll_page(
    host: &WindowHost,
    tab_id: TabId,
    up: bool,
) {
    if let Some(endpoint) = host.input.endpoints.get(&tab_id) {
        let mut terminal = endpoint.terminal.lock();
        let rows = terminal.viewport().rows;
        if up {
            terminal.scroll_viewport_up(rows);
        } else {
            terminal.scroll_viewport_down(rows);
        }
    }
}

fn scroll_to(
    host: &WindowHost,
    tab_id: TabId,
    target: ScrollTarget,
) {
    if let Some(endpoint) = host.input.endpoints.get(&tab_id) {
        endpoint.terminal.lock().scroll_to(target);
    }
}

fn toggle_output_recording(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.recording_start == RecordingStart::Canceled {
        show_toast(host, "Waiting for canceled recording setup to finish");
    } else if endpoint.recording_start == RecordingStart::Preparing {
        show_toast(host, "Preparing output recording");
    } else if let Some(recording) = endpoint.recorder.begin_finish() {
        recording.drain(endpoint.terminal_worker.upgrade().as_deref());
        show_toast(host, "Finishing output recording");
    } else if endpoint.route.exited.load(Ordering::Acquire)
        || endpoint.route.output_drained.load(Ordering::Acquire)
    {
        show_toast(host, "Terminal output has closed");
    } else if let Some(path) = next_recording_path() {
        show_recording_start_popup(host, tab_id, path);
    } else {
        show_toast(host, "No cache directory is available for the recording");
    }
}

fn run_local_command_palette_invocation(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: TabId,
) -> bool {
    match invocation.argument {
        Some(CommandPaletteArgument::WorkingDirectory(argument))
            if matches!(invocation.action, Action::NewTab | Action::OpenWindow) =>
        {
            let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
                show_toast(host, "The tab for this command is no longer available");
                return true;
            };
            let launch = launch_from_endpoint(endpoint, Some(argument));
            if invocation.action == Action::OpenWindow {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::OpenWindow(launch));
            } else {
                super::events::queue_input_tab(host, launch);
            }
            true
        }
        None => run_local_action(host, invocation.action, tab_id),
        Some(_) => {
            warn!(
                "command-palette: unsupported argument for {:?}",
                invocation.action
            );
            true
        }
    }
}

pub(crate) fn open_tab_in_current_directory(host: &mut WindowHost) {
    super::events::open_input_tab(host);
}

pub(crate) fn launch_from_endpoint(
    target: &InputEndpoint,
    argument: Option<String>,
) -> crate::session::SessionLaunch {
    crate::session::SessionLaunch {
        environment: target.shell_history.environment.clone(),
        umask: target.launch_umask,
        directory_source: Some(crate::session::LaunchDirectorySource {
            foreground: target.foreground.clone(),
            reported: target
                .terminal
                .lock()
                .shell_filesystem_directory()
                .map(std::path::Path::to_owned),
            initial: target.shell_history.directory.clone(),
            home: super::session_completion_home(target),
            argument,
        }),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::path::PathBuf;
    use std::sync::mpsc;
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    #[cfg(unix)]
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::KeyCode;
    use winit::keyboard::KeyLocation;
    #[cfg(unix)]
    use winit::keyboard::ModifiersState;
    #[cfg(unix)]
    use winit::keyboard::NamedKey;
    use winit::keyboard::PhysicalKey;

    use super::super::input::handle_key_press;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;

    #[test]
    fn palette_reloads_the_process_log_filter() {
        use log::LevelFilter;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;

        // The global subscriber and log facade must be isolated from other
        // tests.
        const CHILD: &str = "TERM41_LOG_FILTER_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            for directives in ["", "error,term41=info"] {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("palette_reloads_the_process_log_filter")
                    .env(CHILD, "1")
                    .env("RUST_LOG", directives)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            return;
        }

        tracing_subscriber::registry()
            .with(crate::logging::filter_layer())
            .init();
        let from_file = std::env::var("RUST_LOG").unwrap().is_empty();
        crate::logging::apply_config(LevelFilter::Trace);
        let (mut host, _) = super::super::test_support::headless_host();
        let mut choose = |action| assert!(run_local_action(&mut host, action, TabId(1)));
        let info_enabled = || tracing::enabled!(tracing::Level::INFO);
        assert!(info_enabled());
        assert_eq!(log::log_enabled!(log::Level::Trace), from_file);
        choose(Action::SetLogLevel(LevelFilter::Off));
        assert!(!info_enabled());
        assert!(!tracing::enabled!(tracing::Level::ERROR));
        #[cfg(target_os = "linux")]
        assert!(log::max_level() >= LevelFilter::Error);
        choose(Action::SetLogLevel(LevelFilter::Debug));
        assert!(log::log_enabled!(log::Level::Debug));
        assert!(!tracing::enabled!(tracing::Level::TRACE));
        choose(Action::RestoreLogLevel);
        assert_eq!(info_enabled(), !from_file);
        assert!(!log::log_enabled!(log::Level::Debug));
    }

    #[test]
    fn shortcut_forwards_close_window_to_the_renderer_once() {
        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, actions) = mpsc::channel();
        host.render.event_tx = sender;
        host.input.active_tab = Some(TabId(1));
        let key = Key::Character("x".into());
        let binding = config41::keybindings::Keybinding::from_config_entry(
            config41::keybindings::KeybindingConfig {
                keys: "x".into(),
                action: Action::CloseWindow,
            },
        )
        .unwrap();
        host.render.input_state.lock().keybindings =
            config41::keybindings::Keybindings::from_config(vec![binding]);

        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyX),
            false,
            key,
            None,
        );
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::Action(Action::CloseWindow))
        ));
        assert!(actions.try_recv().is_err());
    }
    #[cfg(unix)]
    #[test]
    fn launch_uses_the_physical_prompt_directory_despite_later_directory_reports() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]7;file://localhost/logical\x07\x1b]133;P;term41=local;file://localhost/physical\x07\x1b]133;A\x07$ \x1b]133;B;term41=local\x07\x1b]7;file://localhost/other\x07");
        let (endpoint, _pty, _reader) = test_pty(TabId(1), term.inner, "exec cat");
        let launch = super::launch_from_endpoint(&endpoint, None);
        assert_eq!(
            launch.directory_source.unwrap().reported.as_deref(),
            Some(std::path::Path::new("/physical"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn relative_window_and_tab_launches_use_the_same_local_base() {
        use super::super::test_support::read_pty_until;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let (mut endpoint, _pty, mut reader) = test_pty(
            tab,
            TestTerm::new_80x24().inner,
            "cd / && printf ready && exec cat",
        );
        endpoint.shell_history.directory = Some(PathBuf::from("/var"));
        endpoint.launch_umask = Some(0o077);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        for action in [Action::OpenWindow, Action::NewTab] {
            assert!(run_local_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("tmp".into())),
                },
                tab,
            ));
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch")
        };
        let RenderEvent::SpawnNewTab(tab_launch, _) = actions.recv_timeout(timeout).unwrap() else {
            panic!("expected a tab launch")
        };
        let window_dir = window_dir.prepare().unwrap();
        let tab_launch = tab_launch.prepare().unwrap();
        assert_eq!(window_dir.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(window_dir.cwd, tab_launch.cwd);
        assert_eq!(window_dir.umask, Some(0o077));
        assert_eq!(tab_launch.umask, window_dir.umask);

        let home = std::env::temp_dir().join(format!("term41-palette-home-{}", std::process::id()));
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        host.input.new_tab_input = None;
        host.input.active_tab = Some(tab);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .shell_history
            .environment = Some(vec![("HOME".into(), home.clone().into_os_string())].into());
        for action in [Action::OpenWindow, Action::NewTab] {
            assert!(run_local_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("~/work".into())),
                },
                tab,
            ));
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch in the session home");
        };
        let RenderEvent::SpawnNewTab(tab_launch, _) = actions.recv_timeout(timeout).unwrap() else {
            panic!("expected a tab launch in the session home");
        };
        let window_dir = window_dir.prepare().unwrap();
        let tab_launch = tab_launch.prepare().unwrap();
        assert_eq!(window_dir.cwd, Some(work));
        assert_eq!(tab_launch.cwd, window_dir.cwd);
        assert_eq!(tab_launch.environment, window_dir.environment);
        assert_eq!(window_dir.environment.unwrap()[0].1, home.as_os_str());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn held_tab_navigation_follows_the_window_across_tab_changes() {
        let (mut host, _) = headless_host();
        let (sender, actions) = mpsc::channel();
        host.render.event_tx = sender;
        let tabs = [TabId(1), TabId(2), TabId(3)];
        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            state.tab_order = tabs.to_vec();
        }
        let mut ptys = Vec::new();
        for id in tabs {
            let (input, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
            host.input.endpoints.insert(id, input);
            ptys.push((pty, reader));
        }
        host.input.active_tab = Some(tabs[0]);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                Key::Named(NamedKey::PageDown),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::PageDown),
                repeat,
                Key::Named(NamedKey::PageDown),
                None,
            );
        };
        for (repeat, expected) in [(false, tabs[1]), (true, tabs[2]), (true, tabs[0])] {
            press(&mut host, repeat);
            assert!(
                matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == expected)
            );
            host.input.active_tab = Some(expected);
        }
        super::super::events::request_close_tab(&mut host, tabs[1]);
        assert!(matches!(actions.try_recv(), Ok(RenderEvent::CloseTab(id)) if id == tabs[1]));
        press(&mut host, true);
        assert_eq!(host.input.active_tab, Some(tabs[2]));
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == tabs[2])
        );
        select_adjacent_tab(&mut host, tabs[2], false);
        assert_eq!(host.input.active_tab, Some(tabs[0]));
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == tabs[0])
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_dispatches_application_shortcuts_without_editing_the_query() {
        use config41::keybindings::Keybinding;
        use config41::keybindings::KeybindingConfig;
        use config41::keybindings::Keybindings;

        let (mut host, _) = super::super::test_support::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(SearchAction::Open);
        let (endpoint, _pty, _reader) =
            super::super::test_support::test_pty(tab, term.inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let other = TabId(2);
        let (endpoint, _other_pty, _other_reader) =
            super::super::test_support::test_pty(other, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(other, endpoint);
        {
            let mut state = host.render.input_state.lock();
            state.tab_order = vec![tab, other];
            state.keybindings = Keybindings::defaults();
        }

        for (key, physical, modifiers) in [
            (
                Key::Character("x".into()),
                KeyCode::KeyX,
                ModifiersState::ALT,
            ),
            (
                Key::Named(NamedKey::PageDown),
                KeyCode::PageDown,
                ModifiersState::CONTROL,
            ),
        ] {
            host.keyboard.modifiers = modifiers;
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(physical),
                false,
                key,
                None,
            );
        }
        assert!(matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == other));
        assert_eq!(host.input.active_tab, Some(other));
        host.input.endpoints[&other]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        host.render.input_state.lock().keybindings = Keybindings::from_config(vec![
            Keybinding::from_config_entry(KeybindingConfig {
                keys: "t".into(),
                action: Action::CloseActiveTab,
            })
            .unwrap(),
        ]);
        host.keyboard.modifiers = ModifiersState::empty();
        let key = Key::Character("t".into());
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyT),
            false,
            key,
            None,
        );
        assert!(actions.try_recv().is_err());
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let key = Key::Character("T".into());
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyT),
            false,
            key,
            None,
        );
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::SpawnNewTab(..))
        ));
        assert!(actions.try_recv().is_err());
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search
                .query
                .is_empty()
        );
        assert_eq!(
            host.input.endpoints[&other].terminal.lock().search.query,
            "t"
        );
    }
}
