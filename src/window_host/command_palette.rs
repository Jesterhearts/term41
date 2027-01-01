use std::sync::Arc;

use config41::keybindings::Action;

use super::WindowHost;
use super::fuzzy::FuzzyScorer;

#[derive(Clone)]
pub(crate) struct CommandPaletteItem {
    pub(crate) label: &'static str,
    pub(crate) action: Action,
    argument: Option<CommandPaletteArgumentKind>,
}

struct CommandPaletteMatch {
    item: CommandPaletteItem,
    score: u32,
}

pub(crate) struct CommandPaletteState {
    pub(crate) query: String,
    pub(crate) items: Vec<CommandPaletteItem>,
    pub(crate) selected: usize,
    rows_version: Arc<()>,
    scorer: FuzzyScorer,
}

impl CommandPaletteState {
    pub(crate) fn render_view(&self) -> renderer41::CommandPaletteView {
        renderer41::CommandPaletteView {
            query: self.query.clone(),
            labels: self
                .items
                .iter()
                .map(|item| item.label.to_owned())
                .collect(),
            selected: self.selected,
            show_cursor: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaletteOverlay {
    Command,
    WindowPicker,
    WorkspacePicker,
}

impl PaletteOverlay {
    pub(super) fn modal_input(self) -> super::ModalInput {
        match self {
            Self::Command => super::ModalInput::CommandPalette,
            Self::WindowPicker => super::ModalInput::WindowPicker,
            Self::WorkspacePicker => super::ModalInput::WorkspacePicker,
        }
    }
}

pub(super) fn wrap_index(
    current: usize,
    len: usize,
    delta: isize,
) -> usize {
    if len == 0 {
        return 0;
    }
    (current % len + delta.rem_euclid(len as isize) as usize) % len
}

pub(crate) struct PalettePress {
    overlay: PaletteOverlay,
    row: usize,
    active_tab: Option<super::ViewId>,
    geometry: renderer41::card::ConsentGeometry,
}

fn palette_view(
    host: &WindowHost,
    overlay: PaletteOverlay,
) -> Option<(
    Arc<renderer41::CommandPaletteView>,
    renderer41::card::ConsentGeometry,
)> {
    let geometry = host.consent_geometry();
    let state = host.render.input_state.lock();
    let view = state.modals.palette_view(overlay)?;
    Some((Arc::clone(view), geometry))
}

pub(super) enum PaletteClick {
    OutsidePress,
    Row(usize),
}

pub(super) fn palette_click(
    host: &mut WindowHost,
    overlay: PaletteOverlay,
    pressed: bool,
) -> Option<PaletteClick> {
    use super::state::OverlayMousePress;
    let active_tab = host.input.active_tab;
    let Some((view, geometry)) = palette_view(host, overlay) else {
        host.mouse.overlay_mouse_press = None;
        return None;
    };
    let point = (host.mouse.pos.0 as f32, host.mouse.pos.1 as f32);
    let row = renderer41::overlay::command_palette_row_at(
        &view,
        geometry.cell,
        geometry.surface,
        geometry.tab_bar_h,
        point,
    );
    if pressed {
        host.mouse.overlay_mouse_press = row.map(|row| {
            OverlayMousePress::Palette(PalettePress {
                overlay,
                row,
                active_tab,
                geometry,
            })
        });
        if matches!(
            overlay,
            PaletteOverlay::WindowPicker | PaletteOverlay::WorkspacePicker
        ) && row.is_none()
            && !renderer41::overlay::command_palette_contains(
                &view,
                geometry.cell,
                geometry.surface,
                geometry.tab_bar_h,
                point,
            )
        {
            return Some(PaletteClick::OutsidePress);
        }
        return None;
    }
    let Some(OverlayMousePress::Palette(press)) = host.mouse.overlay_mouse_press.take() else {
        return None;
    };
    (press.overlay == overlay
        && press.active_tab == active_tab
        && press.geometry == geometry
        && row == Some(press.row))
    .then_some(PaletteClick::Row(press.row))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandPaletteArgumentKind {
    WorkingDirectory,
    WorkspaceSlot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandPaletteArgument {
    WorkingDirectory(String),
    WorkspaceSlot(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandPaletteInvocation {
    pub(crate) action: Action,
    pub(crate) argument: Option<CommandPaletteArgument>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandPaletteAccept {
    Ready(CommandPaletteInvocation),
    NeedsArgument,
}

#[derive(Debug, PartialEq, Eq)]
struct CommandPaletteInput<'a> {
    command: &'a str,
    argument: Option<&'a str>,
}

pub(crate) fn command_palette_view() -> CommandPaletteState {
    let mut scorer = FuzzyScorer::new();
    CommandPaletteState {
        query: String::new(),
        items: ranked_palette_items("", &mut scorer),
        selected: 0,
        rows_version: Arc::new(()),
        scorer,
    }
}

#[cfg(test)]
fn command_palette_items(query: &str) -> Vec<CommandPaletteItem> {
    ranked_palette_items(query, &mut FuzzyScorer::new())
}

fn ranked_palette_items(
    query: &str,
    scorer: &mut FuzzyScorer,
) -> Vec<CommandPaletteItem> {
    let input = parse_command_palette_input(query);
    let items = Action::command_palette_actions()
        .into_iter()
        .flat_map(command_palette_items_for_action)
        .filter(|item| input.argument.is_none() || item.argument.is_some());
    if input.command.is_empty() {
        return sorted_command_palette_items(items);
    }

    fuzzy_command_palette_items(input.command, items, scorer)
}

fn parse_command_palette_input(query: &str) -> CommandPaletteInput<'_> {
    if let Some((command, argument)) = query.split_once(':') {
        CommandPaletteInput {
            command: command.trim_end(),
            argument: Some(argument.trim_start()),
        }
    } else {
        CommandPaletteInput {
            command: query,
            argument: None,
        }
    }
}

fn command_palette_items_for_action(action: Action) -> impl Iterator<Item = CommandPaletteItem> {
    if action == Action::SaveWorkspaceLayoutAs {
        return vec![CommandPaletteItem {
            label: action.palette_label(),
            action,
            argument: Some(CommandPaletteArgumentKind::WorkspaceSlot),
        }]
        .into_iter();
    }
    let primary = CommandPaletteItem {
        label: action.palette_label(),
        action,
        argument: None,
    };
    let extra = match action {
        Action::OpenWindow => Some(CommandPaletteItem {
            label: "Open new window in dir:",
            action,
            argument: Some(CommandPaletteArgumentKind::WorkingDirectory),
        }),
        Action::NewTab => Some(CommandPaletteItem {
            label: "Open new tab in dir:",
            action,
            argument: Some(CommandPaletteArgumentKind::WorkingDirectory),
        }),
        Action::RestoreWorkspaceLayout => Some(CommandPaletteItem {
            label: "Restore workspace layout:",
            action,
            argument: Some(CommandPaletteArgumentKind::WorkspaceSlot),
        }),
        _ => None,
    };
    let mut items = Vec::with_capacity(1 + usize::from(extra.is_some()));
    items.push(primary);
    if let Some(extra) = extra {
        items.push(extra);
    }
    items.into_iter()
}

fn compare_labels(
    left: &str,
    right: &str,
) -> std::cmp::Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn sorted_command_palette_items(
    items: impl IntoIterator<Item = CommandPaletteItem>
) -> Vec<CommandPaletteItem> {
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort_by(|left, right| compare_labels(left.label, right.label));
    items
}

fn fuzzy_command_palette_items(
    query: &str,
    items: impl IntoIterator<Item = CommandPaletteItem>,
    scorer: &mut FuzzyScorer,
) -> Vec<CommandPaletteItem> {
    let exact_query = query.trim();
    scorer.set_query(query);
    let mut matches: Vec<_> = items
        .into_iter()
        .filter_map(|item| {
            scorer
                .score(item.label)
                .map(|score| CommandPaletteMatch { item, score })
        })
        .collect();
    matches.sort_by(|left, right| {
        right
            .item
            .label
            .eq_ignore_ascii_case(exact_query)
            .cmp(&left.item.label.eq_ignore_ascii_case(exact_query))
            .then_with(|| right.score.cmp(&left.score))
            .then_with(|| compare_labels(left.item.label, right.item.label))
    });
    matches.into_iter().map(|matched| matched.item).collect()
}

pub(crate) fn move_command_palette_selection(
    view: &mut CommandPaletteState,
    delta: isize,
) {
    view.selected = wrap_index(view.selected, view.items.len(), delta);
}

pub(crate) fn set_command_palette_query(
    view: &mut CommandPaletteState,
    query: String,
) {
    if view.query != query {
        view.query = query;
        view.items = ranked_palette_items(&view.query, &mut view.scorer);
        view.rows_version = Arc::new(());
    }
    view.selected = 0;
}

fn complete_command_palette_selection(view: &mut CommandPaletteState) -> bool {
    let Some(query) = command_palette_completion_text(view) else {
        return false;
    };
    set_command_palette_query(view, query);
    true
}

fn command_palette_completion_text(view: &CommandPaletteState) -> Option<String> {
    let item = view.items.get(view.selected)?;
    let input = parse_command_palette_input(&view.query);
    if item.argument.is_none() {
        return Some(item.label.to_owned());
    }
    match input.argument {
        Some(argument) if !argument.is_empty() => Some(format!("{} {}", item.label, argument)),
        _ => Some(format!("{} ", item.label)),
    }
}

pub(crate) fn command_palette_selected_invocation(
    view: &CommandPaletteState
) -> Option<CommandPaletteAccept> {
    let item = view.items.get(view.selected)?;
    let input = parse_command_palette_input(&view.query);
    let argument = match item.argument {
        Some(CommandPaletteArgumentKind::WorkingDirectory) => {
            let Some(argument) = input.argument else {
                return Some(CommandPaletteAccept::NeedsArgument);
            };
            if argument.is_empty() {
                return Some(CommandPaletteAccept::NeedsArgument);
            }
            Some(CommandPaletteArgument::WorkingDirectory(
                argument.to_owned(),
            ))
        }
        Some(CommandPaletteArgumentKind::WorkspaceSlot) => {
            let Some(argument) = input.argument.map(str::trim) else {
                return Some(CommandPaletteAccept::NeedsArgument);
            };
            if argument.is_empty() {
                return Some(CommandPaletteAccept::NeedsArgument);
            }
            Some(CommandPaletteArgument::WorkspaceSlot(argument.to_owned()))
        }
        None => None,
    };
    Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
        action: item.action,
        argument,
    }))
}

pub(crate) fn open_command_palette(host: &mut WindowHost) {
    host.modals.palette = Some(super::state::PaletteModal::Command(command_palette_view()));
    host.sync_palette_view();
}

pub(crate) fn open_command_palette_with_query(
    host: &mut WindowHost,
    query: String,
) {
    let mut view = command_palette_view();
    set_command_palette_query(&mut view, query);
    host.modals.palette = Some(super::state::PaletteModal::Command(view));
    host.sync_palette_view();
}

pub(crate) fn close_command_palette(host: &mut WindowHost) {
    host.dismiss_palette();
}

pub(crate) fn move_host_command_palette_selection(
    host: &mut WindowHost,
    delta: isize,
) {
    let Some(palette) = host.modals.command_palette_mut() else {
        return;
    };
    let selected = palette.selected;
    move_command_palette_selection(palette, delta);
    if palette.selected != selected {
        host.sync_palette_view();
    }
}

pub(crate) fn update_command_palette_query(
    host: &mut WindowHost,
    update: impl FnOnce(&mut String),
) {
    let Some(palette) = host.modals.command_palette_mut() else {
        return;
    };
    let mut query = palette.query.clone();
    update(&mut query);
    if query != palette.query {
        set_command_palette_query(palette, query);
        host.sync_palette_view();
    }
}

pub(crate) fn complete_host_command_palette_selection(host: &mut WindowHost) {
    let Some(palette) = host.modals.command_palette_mut() else {
        return;
    };
    let rows_version = Arc::clone(&palette.rows_version);
    let selected = palette.selected;
    complete_command_palette_selection(palette);
    if !Arc::ptr_eq(&rows_version, &palette.rows_version) || selected != palette.selected {
        host.sync_palette_view();
    }
}

pub(crate) fn accept_command_palette_selection(
    host: &mut WindowHost
) -> Option<CommandPaletteInvocation> {
    match command_palette_selected_invocation(host.modals.command_palette()?)? {
        CommandPaletteAccept::Ready(invocation) => {
            host.dismiss_palette();
            Some(invocation)
        }
        CommandPaletteAccept::NeedsArgument => {
            complete_host_command_palette_selection(host);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_queries_select_the_requested_filter() {
        for level in log::LevelFilter::iter() {
            let items = command_palette_items(&format!("log level {level}").to_lowercase());
            assert_eq!(items[0].action, Action::SetLogLevel(level));
        }
    }

    #[test]
    fn quit_is_available_from_the_palette() {
        assert_eq!(
            command_palette_items("quit application")[0].action,
            Action::QuitApplication
        );
    }

    #[test]
    fn window_move_commands_match_their_exact_labels() {
        for action in [Action::MoveTabToWindow, Action::MoveTabToNewWindow] {
            let items = command_palette_items(&action.palette_label().to_ascii_lowercase());
            assert_eq!(items.first().map(|item| item.action), Some(action));
        }
    }

    #[test]
    fn command_palette_items_are_sorted_by_label() {
        let items = command_palette_items("");
        let labels: Vec<_> = items.iter().map(|item| item.label).collect();
        let mut sorted = labels.clone();
        sorted.sort_by_key(|label| label.to_ascii_lowercase());
        assert_eq!(labels, sorted);
    }

    #[test]
    fn command_palette_query_matches_labels_by_prefix() {
        let items = command_palette_items("close");
        assert_eq!(
            items
                .iter()
                .map(|item| item.action)
                .collect::<Vec<Action>>(),
            vec![
                Action::CloseActiveTab,
                Action::ClosePane,
                Action::CloseWindow,
            ]
        );
    }

    #[test]
    fn command_palette_query_fuzzy_matches_labels() {
        let items = command_palette_items("cat");
        assert_eq!(
            items.first().map(|item| item.action),
            Some(Action::CloseActiveTab)
        );
    }

    #[test]
    fn command_palette_query_normalizes_unicode() {
        let items = fuzzy_command_palette_items(
            "resume",
            [
                CommandPaletteItem {
                    label: "Copy",
                    action: Action::Copy,
                    argument: None,
                },
                CommandPaletteItem {
                    label: "Résumé session",
                    action: Action::Paste,
                    argument: None,
                },
            ],
            &mut FuzzyScorer::new(),
        );
        assert_eq!(items.first().map(|item| item.action), Some(Action::Paste));
    }

    #[test]
    fn command_palette_query_resets_selection() {
        let mut view = command_palette_view();
        move_command_palette_selection(&mut view, 1);
        set_command_palette_query(&mut view, "toggle".to_owned());
        assert_eq!(view.selected, 0);
        assert!(
            view.items
                .iter()
                .all(|item| item.label.to_ascii_lowercase().contains("toggle"))
        );
    }

    #[test]
    fn command_palette_includes_argument_command_with_colon() {
        let items = command_palette_items("open new window in dir");
        assert_eq!(
            items.first().map(|item| item.label),
            Some("Open new window in dir:")
        );
    }

    #[test]
    fn command_palette_includes_new_tab_argument_command_with_colon() {
        let items = command_palette_items("open new tab in dir");
        assert_eq!(
            items.first().map(|item| item.label),
            Some("Open new tab in dir:")
        );
    }

    #[test]
    fn command_palette_argument_text_does_not_affect_matching() {
        let items = command_palette_items("open new window in dir: Documents");
        assert_eq!(
            items.first().map(|item| item.label),
            Some("Open new window in dir:")
        );
    }

    #[test]
    fn command_palette_tab_completes_selected_label() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new window in dir".to_owned());
        assert!(complete_command_palette_selection(&mut view));
        assert_eq!(view.query, "Open new window in dir: ");
    }

    #[test]
    fn command_palette_tab_preserves_argument_text() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new window in dir: Documents".to_owned());
        assert!(complete_command_palette_selection(&mut view));
        assert_eq!(view.query, "Open new window in dir: Documents");
    }

    #[test]
    fn command_palette_enter_requires_argument_for_argument_commands() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new window in dir".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::NeedsArgument)
        );
    }

    #[test]
    fn command_palette_enter_returns_argument_invocation() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new window in dir: Documents".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::OpenWindow,
                argument: Some(CommandPaletteArgument::WorkingDirectory(
                    "Documents".to_owned()
                )),
            }))
        );
    }

    #[test]
    fn command_palette_enter_returns_new_tab_argument_invocation() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new tab in dir: Documents".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::NewTab,
                argument: Some(CommandPaletteArgument::WorkingDirectory(
                    "Documents".to_owned()
                )),
            }))
        );
    }

    #[test]
    fn command_palette_directory_argument_keeps_trailing_spaces() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "open new tab in dir: Documents  ".to_owned());
        assert!(complete_command_palette_selection(&mut view));
        assert_eq!(view.query, "Open new tab in dir: Documents  ");
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::NewTab,
                argument: Some(CommandPaletteArgument::WorkingDirectory(
                    "Documents  ".to_owned()
                )),
            }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_palette_launch_directory_keeps_trailing_spaces() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use super::super::ViewId;
        use super::super::actions::dispatch_action;
        use super::super::test_support::headless_host;
        use super::super::test_support::test_pty;
        use crate::app_events::AppEvent;
        use crate::app_events::WindowLifecycleEvent;

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("work")).unwrap();
        let work = home.path().join("work  ");
        std::fs::create_dir(&work).unwrap();
        let (mut host, events) = headless_host();
        let tab = ViewId(1);
        let (mut endpoint, _reader) = test_pty(tab, TestTerm::new_80x24().inner, "exec cat");
        endpoint.launch.environment =
            Some(vec![("HOME".into(), home.path().as_os_str().to_owned())].into());
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let mut view = command_palette_view();
        for argument in [work.to_str().unwrap(), "~/work  "] {
            set_command_palette_query(&mut view, format!("Open new window in dir: {argument}"));
            let Some(CommandPaletteAccept::Ready(invocation)) =
                command_palette_selected_invocation(&view)
            else {
                panic!("expected a directory launch for {argument:?}");
            };
            dispatch_action(&mut host, invocation, tab);
            let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(launch)) =
                events.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected a window launch");
            };
            assert_eq!(
                launch.prepare().unwrap().cwd.as_deref(),
                Some(work.as_path())
            );
        }
    }

    #[test]
    fn command_palette_supports_workspace_save_and_restore_commands() {
        let mut view = command_palette_view();
        set_command_palette_query(&mut view, "Save workspace layout as".to_owned());
        assert_eq!(
            view.items.first().map(|item| item.action),
            Some(Action::SaveWorkspaceLayoutAs)
        );
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::NeedsArgument)
        );

        set_command_palette_query(&mut view, "Save workspace layout as:  work  ".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::SaveWorkspaceLayoutAs,
                argument: Some(CommandPaletteArgument::WorkspaceSlot("work".to_owned())),
            }))
        );

        set_command_palette_query(&mut view, "Restore workspace layout: project".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::RestoreWorkspaceLayout,
                argument: Some(CommandPaletteArgument::WorkspaceSlot("project".to_owned())),
            }))
        );

        set_command_palette_query(&mut view, "Restore workspace layout".to_owned());
        assert_eq!(
            command_palette_selected_invocation(&view),
            Some(CommandPaletteAccept::Ready(CommandPaletteInvocation {
                action: Action::RestoreWorkspaceLayout,
                argument: None,
            }))
        );

        let (mut host, events) = super::super::test_support::headless_host();
        assert!(super::super::actions::run_local_action(
            &mut host,
            Action::SaveWorkspaceLayoutAs,
            super::super::ViewId(1),
        ));
        assert_eq!(
            host.modals
                .command_palette()
                .map(|palette| palette.query.as_str()),
            Some("Save workspace layout as: ")
        );
        assert!(events.try_recv().is_err());
    }
}
