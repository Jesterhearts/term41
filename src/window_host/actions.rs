//! Dispatch keybinding and command palette actions from the window thread.

use clip41::ClipboardKind;
use config41::keybindings::Action;
use terminal41::view::ScrollTarget;
#[cfg(test)]
use terminal41::view::SearchAction;

use super::PaneSession;
#[cfg(test)]
use super::TabId;
use super::ViewId;
use super::WindowHost;
use super::paste::LocalPasteDestination;
use super::paste::discard_search_paste;
use super::paste::request_editor_paste;
use super::paste::request_local_paste;
use crate::app_events::WindowLifecycleEvent;
use crate::window_host::command_palette::CommandPaletteArgument;
use crate::window_host::command_palette::CommandPaletteInvocation;
use crate::window_host::command_palette::open_command_palette;
use crate::window_host::command_palette::open_command_palette_with_query;
use crate::window_host::command_runtime::command_editor_is_open_for_tab;
use crate::window_host::command_runtime::toggle_command_editor;
use crate::window_host::history_actions::open_clear_all_history_confirmation;
use crate::window_host::history_actions::open_clear_directory_history_confirmation;
use crate::window_host::history_actions::open_history_deletion;
use crate::window_host::interaction::show_toast;
use crate::window_host::recording::toggle_output_recording;
use crate::window_host::selection::copy_active_selection_to_clipboard;
use crate::window_host::selection::stop_selection_drag;
use crate::workspace::WorkspacePickerMode;
use crate::workspace::WorkspaceRestoreTarget;
use crate::workspace::WorkspaceSlot;

pub(super) fn dispatch_action(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: ViewId,
) {
    run_command_palette_invocation(host, invocation, tab_id);
    host.notify_interaction_changed();
}

#[cfg(test)]
pub(crate) fn run_local_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: ViewId,
) -> bool {
    run_action(host, action, tab_id);
    true
}

fn run_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: ViewId,
) {
    match action {
        Action::CloseWindow => host.request_close_window_sync(None),
        Action::PasteAsBackground => host.handle_paste_as_background(),
        Action::ClearPastedBackground => host.clear_pasted_background(),
        Action::NewTab => super::events::open_input_tab(host),
        Action::SplitRight => {
            super::events::request_split_pane(host, tab_id, term41::split::SplitAxis::Horizontal)
        }
        Action::SplitDown => {
            super::events::request_split_pane(host, tab_id, term41::split::SplitAxis::Vertical)
        }
        Action::ClosePane => super::events::request_close_pane(host, tab_id),
        Action::FocusPaneLeft => {
            focus_pane_in_direction(host, tab_id, term41::split::FocusDirection::Left)
        }
        Action::FocusPaneRight => {
            focus_pane_in_direction(host, tab_id, term41::split::FocusDirection::Right)
        }
        Action::FocusPaneUp => {
            focus_pane_in_direction(host, tab_id, term41::split::FocusDirection::Up)
        }
        Action::FocusPaneDown => {
            focus_pane_in_direction(host, tab_id, term41::split::FocusDirection::Down)
        }
        Action::FocusNextPane => focus_adjacent_pane(host, tab_id, true),
        Action::FocusPrevPane => focus_adjacent_pane(host, tab_id, false),
        Action::ResizePaneLeft => host.resize_pane_sync(term41::split::ResizeDirection::Left),
        Action::ResizePaneRight => host.resize_pane_sync(term41::split::ResizeDirection::Right),
        Action::ResizePaneUp => host.resize_pane_sync(term41::split::ResizeDirection::Up),
        Action::ResizePaneDown => host.resize_pane_sync(term41::split::ResizeDirection::Down),
        Action::TogglePaneZoom => host.toggle_pane_zoom_sync(),
        Action::EqualizePanes => host.equalize_panes_sync(),
        Action::BreakPaneToTab => break_pane_to_tab(host, tab_id),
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
            if let Some(owner_tab) = host.session.splits.tab_id_for_pane(tab_id) {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::MoveTab(
                        owner_tab,
                        super::TabDestination::NewWindow(None),
                    ));
            }
        }
        Action::MoveTabToWindow => {
            if let Some(owner_tab) = host.session.splits.tab_id_for_pane(tab_id) {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::PickTabDestination(owner_tab));
            }
        }
        Action::ClearAllHistory => open_clear_all_history_confirmation(host),
        Action::ApplyHistoryLimits => super::modals::review_limits(host),
        Action::ClearDirectoryHistory => open_clear_directory_history_confirmation(host, tab_id),
        Action::ClearHistoryEntries => open_history_deletion(host),
        Action::SaveWorkspaceLayout => {
            host.render.event_proxy.send_lifecycle_event(
                WindowLifecycleEvent::SaveWorkspaceLayout(WorkspaceSlot::Default),
            );
        }
        Action::SaveWorkspaceLayoutAs => {
            open_command_palette_with_query(
                host,
                format!("{} ", Action::SaveWorkspaceLayoutAs.palette_label()),
            );
        }
        Action::RestoreWorkspaceLayout => {
            host.render.event_proxy.send_lifecycle_event(
                WindowLifecycleEvent::RestoreWorkspaceLayout(WorkspaceRestoreTarget::Latest),
            );
        }
        Action::RestoreWorkspaceLayoutFromSlot => {
            open_workspace_slot_picker(host, WorkspacePickerMode::Restore);
        }
        Action::DeleteWorkspaceLayout => {
            open_workspace_slot_picker(host, WorkspacePickerMode::Delete);
        }
        Action::CloseActiveTab => {
            if let Some(owner_tab) = host.session.splits.tab_id_for_pane(tab_id) {
                super::events::request_close_tab(host, owner_tab);
            }
        }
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
        Action::OpenSearch | Action::OpenRegexSearch => {
            if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) {
                host.keyboard
                    .local_keys
                    .retain(|_, owner| *owner != super::LocalKeyOwner::Find(tab_id));
                discard_search_paste(endpoint);
                let search_action = if action == Action::OpenRegexSearch {
                    terminal41::OwnedSearchAction::OpenRegex
                } else {
                    terminal41::OwnedSearchAction::Open
                };
                endpoint.update_search(search_action);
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
            let mode = host
                .input
                .endpoints
                .get(&tab_id)
                .and_then(|endpoint| {
                    endpoint.run_host_command(terminal41::HostCommand::CycleEmojiCompatibility)
                })
                .and_then(|effects| effects.emoji_compatibility_mode);
            if let Some(mode) = mode {
                info!("emoji compatibility mode: {}", mode.label());
                show_toast(host, format!("Emoji compatibility: {}", mode.label()));
            }
        }
    }
}

fn change_log_level(
    host: &mut WindowHost,
    level: Option<log::LevelFilter>,
) {
    let message = crate::logging::set_override(level).unwrap_or_else(|error| error);
    show_toast(host, message);
}

fn adjacent_item<T>(
    items: &[T],
    idx: usize,
    forward: bool,
    can_select: impl Fn(&T) -> bool,
) -> Option<&T> {
    let (before, from_current) = items.split_at(idx);
    let after = &from_current[1..];
    if forward {
        after.iter().chain(before).find(|item| can_select(item))
    } else {
        before
            .iter()
            .rev()
            .chain(after.iter().rev())
            .find(|item| can_select(item))
    }
}

fn select_adjacent_tab(
    host: &mut WindowHost,
    tab_id: ViewId,
    forward: bool,
) {
    let tabs = host.session.splits.tabs();
    let destination = host
        .session
        .splits
        .tab_id_for_pane(tab_id)
        .and_then(|current| tabs.iter().position(|tab| tab.tab_id == current))
        .and_then(|idx| {
            adjacent_item(tabs, idx, forward, |candidate| {
                host.input.can_select_tab(candidate.focused_pane())
            })
            .map(|tab| tab.tab_id)
        });
    if let Some(id) = destination {
        super::events::select_input_tab(host, id);
    }
}

fn open_workspace_slot_picker(
    host: &mut WindowHost,
    mode: WorkspacePickerMode,
) {
    match crate::workspace::load_slot_summaries() {
        Ok(slots) if slots.is_empty() => {
            show_toast(host, "No saved workspace layouts");
        }
        Ok(slots) => {
            super::open_workspace_picker(host, mode, slots);
        }
        Err(error) => {
            show_toast(host, error);
        }
    }
}

fn break_pane_to_tab(
    host: &mut WindowHost,
    pane_id: ViewId,
) {
    if !host.is_launch_presented() || host.input.closing_tabs.contains(&pane_id) {
        return;
    }
    if !host.session.splits.is_pane_split(pane_id) {
        return;
    }
    let new_tab_id = crate::session::next_tab_id();
    host.break_pane_to_tab_sync(pane_id, new_tab_id);
}

fn focus_pane_in_direction(
    host: &mut WindowHost,
    pane_id: ViewId,
    direction: term41::split::FocusDirection,
) {
    let tab = host.session.splits.tab_for_pane(pane_id);
    let layout = host.layout_metrics();
    let content_rect = layout.content_rect(host.metrics.window_size);
    let constraints = host.session_layout_constraints();
    let destination = host
        .session
        .splits
        .neighbor_pane(pane_id, direction, content_rect, constraints)
        .filter(|&candidate| {
            tab.is_some_and(|tab| tab.panes().contains(&candidate))
                && host.input.can_select_tab(candidate)
        });
    if let Some(target) = destination {
        super::events::select_input_pane(host, target);
    }
}

fn focus_adjacent_pane(
    host: &mut WindowHost,
    pane_id: ViewId,
    forward: bool,
) {
    let panes = host
        .session
        .splits
        .tab_for_pane(pane_id)
        .map(crate::split_state::SplitTab::panes)
        .unwrap_or_default();
    let destination = panes
        .iter()
        .position(|&id| id == pane_id)
        .and_then(|idx| {
            adjacent_item(&panes, idx, forward, |&candidate| {
                host.input.can_select_tab(candidate)
            })
        })
        .copied();
    if let Some(target) = destination {
        super::events::select_input_pane(host, target);
    }
}

fn paste_into_active_field(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    let kind = ClipboardKind::Clipboard;
    let find_open = host
        .input
        .endpoints
        .get(&tab_id)
        .is_some_and(|endpoint| endpoint.input_mirror().search_active);
    if find_open {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Search);
    } else if !request_editor_paste(host, tab_id, kind) {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Terminal);
    }
}

fn scroll_page(
    host: &mut WindowHost,
    tab_id: ViewId,
    up: bool,
) {
    if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) {
        endpoint.scroll_page(up);
    }
}

fn scroll_to(
    host: &mut WindowHost,
    tab_id: ViewId,
    target: ScrollTarget,
) {
    if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) {
        endpoint.scroll_to(target);
    }
}

fn run_command_palette_invocation(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: ViewId,
) {
    match invocation.argument {
        Some(CommandPaletteArgument::WorkingDirectory(argument))
            if matches!(invocation.action, Action::NewTab | Action::OpenWindow) =>
        {
            let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
                show_toast(host, "The tab for this command is no longer available");
                return;
            };
            let launch = launch_from_endpoint(endpoint, Some(argument));
            if invocation.action == Action::OpenWindow {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::OpenWindow(launch));
            } else {
                super::events::queue_input_tab(host, launch, super::NewTabPlacement::End);
            }
        }
        Some(CommandPaletteArgument::WorkspaceSlot(slot_name))
            if matches!(
                invocation.action,
                Action::SaveWorkspaceLayoutAs | Action::RestoreWorkspaceLayout
            ) =>
        {
            match WorkspaceSlot::parse_name(&slot_name) {
                Ok(slot) => {
                    let event = if invocation.action == Action::SaveWorkspaceLayoutAs {
                        WindowLifecycleEvent::SaveWorkspaceLayout(slot)
                    } else {
                        WindowLifecycleEvent::RestoreWorkspaceLayout(WorkspaceRestoreTarget::Slot(
                            slot,
                        ))
                    };
                    host.render.event_proxy.send_lifecycle_event(event);
                }
                Err(error) => show_toast(host, error),
            }
        }
        None => run_action(host, invocation.action, tab_id),
        Some(_) => {
            warn!(
                "command-palette: unsupported argument for {:?}",
                invocation.action
            );
        }
    }
}

pub(crate) fn launch_from_endpoint(
    target: &PaneSession,
    argument: Option<String>,
) -> crate::session::SessionLaunch {
    crate::session::SessionLaunch {
        environment: target.launch.environment.clone(),
        umask: target.launch.umask,
        directory_source: Some(crate::session::LaunchDirectorySource {
            foreground: target.foreground.clone(),
            reported: target
                .input_mirror()
                .prompt
                .shell_filesystem_directory()
                .map(std::path::Path::to_owned),
            initial: target.launch.directory.clone(),
            home: crate::window_host::command_runtime::session_completion_home(target),
            argument,
        }),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::path::PathBuf;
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
        let mut choose = |action| assert!(run_local_action(&mut host, action, ViewId(1)));
        let info_enabled = || tracing::enabled!(tracing::Level::INFO);
        assert!(info_enabled());
        assert_eq!(log::log_enabled!(log::Level::Trace), from_file);
        choose(Action::SetLogLevel(LevelFilter::Off));
        assert!(!info_enabled());
        assert!(!tracing::enabled!(tracing::Level::ERROR));
        assert_eq!(log::max_level(), LevelFilter::Off);
        choose(Action::SetLogLevel(LevelFilter::Debug));
        assert!(log::log_enabled!(log::Level::Debug));
        assert!(!tracing::enabled!(tracing::Level::TRACE));
        choose(Action::RestoreLogLevel);
        assert_eq!(info_enabled(), !from_file);
        assert!(!log::log_enabled!(log::Level::Debug));
    }

    #[test]
    fn shortcut_closes_window_once() {
        let (mut host, events) = super::super::test_support::headless_host();
        host.input.active_tab = Some(ViewId(1));
        let key = Key::Character("x".into());
        let binding = config41::keybindings::Keybinding::parse("x", Action::CloseWindow).unwrap();
        host.session.config.keybindings =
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
        assert!(host.session.should_exit);
        let close_events: Vec<_> = events
            .try_iter()
            .filter(|event| {
                matches!(
                    event,
                    crate::app_events::AppEvent::WindowLifecycle(
                        _,
                        WindowLifecycleEvent::CloseWindow(Ok(()))
                    )
                )
            })
            .collect();
        assert_eq!(close_events.len(), 1);
    }
    #[cfg(unix)]
    #[test]
    fn launch_uses_the_physical_prompt_directory_despite_later_directory_reports() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]7;file://localhost/logical\x07\x1b]133;P;term41=local;file://localhost/physical\x07\x1b]133;A\x07$ \x1b]133;B;term41=local\x07\x1b]7;file://localhost/other\x07");
        let (endpoint, _reader) = test_pty(ViewId(1), term.inner, "exec cat");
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
        use crate::app_events::AppEvent;

        let (mut host, replies) = headless_host();
        host.session.tab_launches.pause_spawns = true;
        let tab = ViewId(1);
        let (mut endpoint, mut reader) = test_pty(
            tab,
            TestTerm::new_80x24().inner,
            "cd / && printf ready && exec cat",
        );
        endpoint.launch.directory = Some(PathBuf::from("/var"));
        endpoint.launch.umask = Some(0o077);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        for action in [Action::OpenWindow, Action::NewTab] {
            run_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("tmp".into())),
                },
                tab,
            );
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch")
        };
        let (tab_launch, _, _) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected a tab launch");
        let window_dir = window_dir.prepare().unwrap();
        let tab_launch = tab_launch.prepare().unwrap();
        assert_eq!(window_dir.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(window_dir.cwd, tab_launch.cwd);
        assert_eq!(window_dir.umask, Some(0o077));
        assert_eq!(tab_launch.umask, window_dir.umask);

        let home = std::env::temp_dir().join(format!("term41-palette-home-{}", std::process::id()));
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        host.input.pending_tab_focus = None;
        host.input.active_tab = Some(tab);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .launch
            .environment = Some(vec![("HOME".into(), home.clone().into_os_string())].into());
        for action in [Action::OpenWindow, Action::NewTab] {
            run_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("~/work".into())),
                },
                tab,
            );
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch in the session home");
        };
        let (tab_launch, _, _) = host
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected a tab launch in the session home");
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
        let tabs = [TabId(10), TabId(20), TabId(30)];
        let views = [ViewId(1), ViewId(2), ViewId(3)];
        let mut session_tabs = Vec::new();
        for (tab_id, view_id) in tabs.into_iter().zip(views) {
            let (tab, _reader) = crate::renderer::test_support::test_tab_pty(view_id, "exec cat");
            session_tabs.push((tab_id, tab));
        }
        host.install_test_tabs_with_ids(session_tabs);
        host.session.config.keybindings = config41::keybindings::Keybindings::defaults();
        host.input.active_tab = Some(views[0]);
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
        for (repeat, expected_view) in [(false, views[1]), (true, views[2]), (true, views[0])] {
            press(&mut host, repeat);
            assert_eq!(host.session.active_tab_id, expected_view);
            assert_eq!(host.input.active_tab, Some(expected_view));
        }
        super::super::events::request_close_tab(&mut host, tabs[1]);
        assert_eq!(host.input.endpoints.len(), 2);
        press(&mut host, true);
        assert_eq!(host.input.active_tab, Some(views[2]));
        assert_eq!(host.session.active_tab_id, views[2]);
        select_adjacent_tab(&mut host, views[2], false);
        assert_eq!(host.input.active_tab, Some(views[0]));
        assert_eq!(host.session.active_tab_id, views[0]);
    }

    #[cfg(unix)]
    #[test]
    fn find_dispatches_application_shortcuts_without_editing_the_query() {
        use config41::keybindings::Keybinding;
        use config41::keybindings::Keybindings;

        let (mut host, _) = super::super::test_support::headless_host();
        host.session.tab_launches.pause_spawns = true;
        let tab_id = TabId(10);
        let other_tab_id = TabId(20);
        let tab = ViewId(1);
        let other = ViewId(2);
        let (t1, _r1) = crate::renderer::test_support::test_tab_pty(tab, "exec cat");
        t1.terminal.lock().update_search(SearchAction::Open);
        let (t2, _r2) = crate::renderer::test_support::test_tab_pty(other, "exec cat");
        host.install_test_tabs_with_ids(vec![(tab_id, t1), (other_tab_id, t2)]);
        host.input.active_tab = Some(tab);
        host.session.config.keybindings = Keybindings::defaults();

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
        assert_eq!(host.session.active_tab_id, other);
        assert_eq!(host.input.active_tab, Some(other));
        host.input.endpoints[&other]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        host.session.config.keybindings = Keybindings::from_config(vec![
            Keybinding::parse("t", Action::CloseActiveTab).unwrap(),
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
        assert_eq!(host.input.endpoints.len(), 2);
        host.session.config.keybindings = Keybindings::defaults();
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
        assert!(host.session.tab_launches.take_queued_launch().is_some());
        assert!(host.session.tab_launches.take_queued_launch().is_none());
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );
        assert_eq!(
            host.input.endpoints[&other]
                .terminal
                .lock()
                .search()
                .query(),
            "t"
        );
    }
}
