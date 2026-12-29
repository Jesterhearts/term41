//! Dispatch keybinding and command palette actions from the window thread.

use clip41::ClipboardKind;
use config41::keybindings::Action;
use terminal41::view::ScrollTarget;
use terminal41::view::SearchAction;

use super::InputEndpoint;
#[cfg(test)]
use super::TabId;
use super::ViewId;
use super::WindowHost;
use super::paste::LocalPasteDestination;
use super::paste::discard_search_paste;
use super::paste::request_editor_paste;
use super::paste::request_local_paste;
use crate::app_events::WindowLifecycleEvent;
use crate::renderer::RenderEvent;
use crate::window_host::command_palette::CommandPaletteArgument;
use crate::window_host::command_palette::CommandPaletteInvocation;
use crate::window_host::command_palette::open_command_palette;
use crate::window_host::command_runtime::command_editor_is_open_for_tab;
use crate::window_host::command_runtime::toggle_command_editor;
use crate::window_host::history_actions::open_clear_all_history_confirmation;
use crate::window_host::history_actions::open_clear_directory_history_confirmation;
use crate::window_host::history_actions::open_history_deletion;
use crate::window_host::interaction::send;
use crate::window_host::interaction::show_toast;
use crate::window_host::recording::toggle_output_recording;
use crate::window_host::selection::copy_active_selection_to_clipboard;
use crate::window_host::selection::stop_selection_drag;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderAction {
    CloseWindow,
    PasteAsBackground,
    ClearPastedBackground,
}

pub(super) fn dispatch_action(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: ViewId,
) {
    if let Some(action) = run_command_palette_invocation(host, invocation, tab_id) {
        send(&host.render, RenderEvent::Action(action));
    } else {
        host.notify_interaction_changed();
    }
}

#[cfg(test)]
pub(crate) fn run_local_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: ViewId,
) -> bool {
    run_action(host, action, tab_id).is_none()
}

fn run_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: ViewId,
) -> Option<RenderAction> {
    match action {
        Action::CloseWindow => return Some(RenderAction::CloseWindow),
        Action::PasteAsBackground => return Some(RenderAction::PasteAsBackground),
        Action::ClearPastedBackground => return Some(RenderAction::ClearPastedBackground),
        Action::NewTab => open_tab_in_current_directory(host),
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
        Action::ResizePaneLeft => send(
            &host.render,
            RenderEvent::ResizePane(term41::split::ResizeDirection::Left),
        ),
        Action::ResizePaneRight => send(
            &host.render,
            RenderEvent::ResizePane(term41::split::ResizeDirection::Right),
        ),
        Action::ResizePaneUp => send(
            &host.render,
            RenderEvent::ResizePane(term41::split::ResizeDirection::Up),
        ),
        Action::ResizePaneDown => send(
            &host.render,
            RenderEvent::ResizePane(term41::split::ResizeDirection::Down),
        ),
        Action::TogglePaneZoom => send(&host.render, RenderEvent::TogglePaneZoom),
        Action::EqualizePanes => send(&host.render, RenderEvent::EqualizePanes),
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
            if let Some(owner_tab) = host
                .render
                .input_state
                .lock()
                .splits
                .tab_id_for_pane(tab_id)
            {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::MoveTab(
                        owner_tab,
                        super::TabDestination::NewWindow(None),
                    ));
            }
        }
        Action::MoveTabToWindow => {
            if let Some(owner_tab) = host
                .render
                .input_state
                .lock()
                .splits
                .tab_id_for_pane(tab_id)
            {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::PickTabDestination(owner_tab));
            }
        }
        Action::ClearAllHistory => open_clear_all_history_confirmation(host),
        Action::ApplyHistoryLimits => super::modals::review_limits(host),
        Action::ClearDirectoryHistory => open_clear_directory_history_confirmation(host, tab_id),
        Action::ClearHistoryEntries => open_history_deletion(host),
        Action::CloseActiveTab => {
            let owner_tab = host
                .render
                .input_state
                .lock()
                .splits
                .tab_id_for_pane(tab_id);
            if let Some(owner_tab) = owner_tab {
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
                    SearchAction::OpenRegex
                } else {
                    SearchAction::Open
                };
                endpoint.terminal.lock().update_search(search_action);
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
    None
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
    tab_id: ViewId,
    forward: bool,
) {
    let destination = {
        let state = host.render.input_state.lock();
        let current_tab = state.splits.tab_id_for_pane(tab_id);
        let tabs = &state.tab_order;
        current_tab
            .and_then(|current| tabs.iter().position(|id| *id == current))
            .and_then(|idx| {
                let (before, from_current) = tabs.split_at(idx);
                let after = &from_current[1..];
                let can_select = |candidate: &renderer41::TabId| {
                    state
                        .splits
                        .focused_pane_of_tab(*candidate)
                        .is_some_and(|pane| host.input.can_select_tab(pane))
                };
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

fn break_pane_to_tab(
    host: &mut WindowHost,
    pane_id: ViewId,
) {
    if host.input.closing_tabs.contains(&pane_id) {
        return;
    }
    let new_tab_id = {
        let mut state = host.render.input_state.lock();
        if !state.splits.is_pane_split(pane_id) {
            return;
        }
        let new_tab_id = crate::session::next_tab_id();
        if !state.splits.break_pane_to_tab(pane_id, new_tab_id) {
            return;
        }
        state.tab_order = state.splits.tab_ids();
        state.tab_count = state.tab_order.len();
        if host.input.active_tab == Some(pane_id) {
            state.active_tab_bar_id = Some(new_tab_id);
        }
        new_tab_id
    };
    send(
        &host.render,
        RenderEvent::BreakPaneToTab {
            pane_id,
            new_tab_id,
        },
    );
}

fn focus_pane_in_direction(
    host: &mut WindowHost,
    pane_id: ViewId,
    direction: term41::split::FocusDirection,
) {
    let destination = {
        let state = host.render.input_state.lock();
        let tab = state.splits.tab_for_pane(pane_id);
        let from_active_layout = tab.is_some_and(|tab| {
            let panes = tab.panes();
            tab.tree.is_split()
                && !tab.tree.is_zoomed()
                && state.active_split_layout.panes.len() == panes.len()
                && state.active_split_layout.pane_rect(pane_id).is_some()
                && state
                    .active_split_layout
                    .panes
                    .iter()
                    .all(|slot| panes.contains(&slot.view_id))
        });
        let candidate = if from_active_layout {
            term41::split::find_neighbor_pane(&state.active_split_layout, pane_id, direction)
        } else {
            let layout = super::geometry::LayoutMetrics::from(&*state);
            let content_rect = layout.content_rect(host.metrics.window_size);
            let constraints = crate::split_state::layout_constraints(
                layout.cell_width,
                layout.cell_height,
                layout.gutter_width,
                state.pane_divider_width,
            );
            state
                .splits
                .neighbor_pane(pane_id, direction, content_rect, constraints)
        };
        candidate.filter(|&candidate| {
            tab.is_some_and(|tab| tab.panes().contains(&candidate))
                && host.input.can_select_tab(candidate)
        })
    };
    if let Some(target) = destination {
        super::events::select_input_pane(host, target);
    }
}

fn focus_adjacent_pane(
    host: &mut WindowHost,
    pane_id: ViewId,
    forward: bool,
) {
    let destination = {
        let state = host.render.input_state.lock();
        let panes = state
            .splits
            .tab_for_pane(pane_id)
            .map(crate::split_state::SplitTab::panes)
            .unwrap_or_default();
        panes.iter().position(|&id| id == pane_id).and_then(|idx| {
            let (before, from_current) = panes.split_at(idx);
            let after = &from_current[1..];
            let can_select = |candidate: &ViewId| host.input.can_select_tab(*candidate);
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
        .is_some_and(|endpoint| endpoint.terminal.lock().search().is_active());
    if find_open {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Search);
    } else if !request_editor_paste(host, tab_id, kind) {
        request_local_paste(host, tab_id, kind, LocalPasteDestination::Terminal);
    }
}

fn scroll_page(
    host: &WindowHost,
    tab_id: ViewId,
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
    tab_id: ViewId,
    target: ScrollTarget,
) {
    if let Some(endpoint) = host.input.endpoints.get(&tab_id) {
        endpoint.terminal.lock().scroll_to(target);
    }
}

fn run_command_palette_invocation(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: ViewId,
) -> Option<RenderAction> {
    match invocation.argument {
        Some(CommandPaletteArgument::WorkingDirectory(argument))
            if matches!(invocation.action, Action::NewTab | Action::OpenWindow) =>
        {
            let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
                show_toast(host, "The tab for this command is no longer available");
                return None;
            };
            let launch = launch_from_endpoint(endpoint, Some(argument));
            if invocation.action == Action::OpenWindow {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::OpenWindow(launch));
            } else {
                super::events::queue_input_tab(host, launch, crate::renderer::NewTabPlacement::End);
            }
            None
        }
        None => run_action(host, invocation.action, tab_id),
        Some(_) => {
            warn!(
                "command-palette: unsupported argument for {:?}",
                invocation.action
            );
            None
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
        environment: target.launch.environment.clone(),
        umask: target.launch.umask,
        directory_source: Some(crate::session::LaunchDirectorySource {
            foreground: target.foreground.clone(),
            reported: target
                .terminal
                .lock()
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
    fn shortcut_forwards_close_window_to_the_renderer_once() {
        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, actions) = mpsc::channel();
        host.render.event_tx = sender;
        host.input.active_tab = Some(ViewId(1));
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
            Ok(RenderEvent::Action(
                crate::window_host::RenderAction::CloseWindow
            ))
        ));
        assert!(actions.try_recv().is_err());
    }
    #[cfg(unix)]
    #[test]
    fn launch_uses_the_physical_prompt_directory_despite_later_directory_reports() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]7;file://localhost/logical\x07\x1b]133;P;term41=local;file://localhost/physical\x07\x1b]133;A\x07$ \x1b]133;B;term41=local\x07\x1b]7;file://localhost/other\x07");
        let (endpoint, _pty, _reader) = test_pty(ViewId(1), term.inner, "exec cat");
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
        let tab = ViewId(1);
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let (mut endpoint, _pty, mut reader) = test_pty(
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
            assert!(
                run_command_palette_invocation(
                    &mut host,
                    CommandPaletteInvocation {
                        action,
                        argument: Some(CommandPaletteArgument::WorkingDirectory("tmp".into())),
                    },
                    tab,
                )
                .is_none()
            );
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch")
        };
        let RenderEvent::SpawnNewTab {
            launch: tab_launch, ..
        } = actions.recv_timeout(timeout).unwrap()
        else {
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
            .launch
            .environment = Some(vec![("HOME".into(), home.clone().into_os_string())].into());
        for action in [Action::OpenWindow, Action::NewTab] {
            assert!(
                run_command_palette_invocation(
                    &mut host,
                    CommandPaletteInvocation {
                        action,
                        argument: Some(CommandPaletteArgument::WorkingDirectory("~/work".into())),
                    },
                    tab,
                )
                .is_none()
            );
        }
        let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch in the session home");
        };
        let RenderEvent::SpawnNewTab {
            launch: tab_launch, ..
        } = actions.recv_timeout(timeout).unwrap()
        else {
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
        let tabs = [TabId(10), TabId(20), TabId(30)];
        let views = [ViewId(1), ViewId(2), ViewId(3)];
        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            for (tab, view) in tabs.into_iter().zip(views) {
                state.splits.add_single_tab(tab, view, None);
            }
            state.tab_order = tabs.to_vec();
        }
        let mut ptys = Vec::new();
        for id in views {
            let (input, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
            host.input.endpoints.insert(id, input);
            ptys.push((pty, reader));
        }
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
        for (repeat, expected_tab, expected_view) in [
            (false, tabs[1], views[1]),
            (true, tabs[2], views[2]),
            (true, tabs[0], views[0]),
        ] {
            press(&mut host, repeat);
            assert!(
                matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == expected_tab)
            );
            host.input.active_tab = Some(expected_view);
        }
        super::super::events::request_close_tab(&mut host, tabs[1]);
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::CloseTab(request)) if request.tab_id == tabs[1])
        );
        press(&mut host, true);
        assert_eq!(host.input.active_tab, Some(views[2]));
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == tabs[2])
        );
        select_adjacent_tab(&mut host, views[2], false);
        assert_eq!(host.input.active_tab, Some(views[0]));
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
        let tab_id = TabId(10);
        let other_tab_id = TabId(20);
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(SearchAction::Open);
        let (endpoint, _pty, _reader) =
            super::super::test_support::test_pty(tab, term.inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let other = ViewId(2);
        let (endpoint, _other_pty, _other_reader) =
            super::super::test_support::test_pty(other, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(other, endpoint);
        {
            let mut state = host.render.input_state.lock();
            state.splits.add_single_tab(tab_id, tab, None);
            state.splits.add_single_tab(other_tab_id, other, None);
            state.tab_order = vec![tab_id, other_tab_id];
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
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == other_tab_id)
        );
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
            Ok(RenderEvent::SpawnNewTab { .. })
        ));
        assert!(actions.try_recv().is_err());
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
