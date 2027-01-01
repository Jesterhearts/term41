//! Application-level workspace save, delete, and multi-window restore
//! orchestration.
//!
//! Design notes (explicit user-approved simplifications):
//! - **Window focus ordering:** Restoring a multi-window workspace does not
//!   track a separate `focused_window` field or request cross-window OS focus
//!   transfers after opening. Instead, saving places the window that invoked
//!   Save last in the saved window list (after all other windows in generation
//!   order), and restoring opens windows in that saved order.
//! - **Additive restore:** Manual Restore always opens the saved windows
//!   alongside any existing windows rather than trying to detect and close an
//!   open empty window.
//! - **Scoped launch failures and no restore summary toast:** Restored windows
//!   only track session spawn completion to pace batches of 4 windows within
//!   the 8-slot `local_session_workers` pool. Startup restore falls back to a
//!   normal window only if no saved layout can be loaded; once restored windows
//!   begin launching, any window, tab, or pane failure stays scoped to that
//!   window, tab, or pane and is logged without a summary toast. Restore tracks
//!   launch failures only (not restore success): startup launch failures report
//!   to stderr and set `ExitCode::FAILURE` without affecting any other open
//!   windows, while manual restore launch failures show a toast on the
//!   requesting window.
//! - **Best-effort save snapshot:** Saving captures all currently open windows
//!   in `window_table` (whether or not they have painted their first frame yet)
//!   plus any detached `MovePhase::Preparing` tabs attached to their source
//!   window. Windows that have not finished spawning yet are intentionally not
//!   included, and transient UI interactions (such as drags or dialogs) do not
//!   block saving. Only an active multi-window workspace restore rejects Save
//!   with a toast so a save cannot overwrite a slot with a half-restored
//!   layout.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use tracing::warn;
use winit::event_loop::ActiveEventLoop;

use super::AppHost;
use super::InitialLaunch;
use super::launch;
use super::launch::WindowRequester;
use crate::app_events::WindowAddress;
use crate::app_events::WindowProxy;
use crate::session::LaunchEnvironment;
use crate::session::LaunchFailure;
use crate::window_host::WindowHost;
use crate::workspace::CapturedWorkspace;
use crate::workspace::WorkspaceRestoreTarget;
use crate::workspace::WorkspaceSlot;
use crate::workspace::WorkspaceSlotRevision;
use crate::workspace::WorkspaceWindowPlan;

/// Keep concurrent workspace session spawns below the 8-slot local session
/// worker pool so interactive window opens still have headroom while a large
/// workspace is restoring.
const MAX_CONCURRENT_WORKSPACE_LAUNCHES: usize = 4;

const SAVE_DURING_RESTORE_TOAST: &str =
    "Could not save workspace layout while a workspace restore is in progress";

#[derive(Default)]
pub(super) struct WorkspaceRestoreState {
    next_restore_id: u64,
    active: Option<ActiveWorkspaceRestore>,
}

struct ActiveWorkspaceRestore {
    restore_id: u64,
    is_startup: bool,
    requester: Option<WindowProxy>,
    fallback_cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    #[cfg(target_os = "linux")]
    startup_activation: Option<crate::app_events::DesktopActivation>,
    queued_windows: VecDeque<WorkspaceWindowPlan>,
    in_flight: usize,
}

impl WorkspaceRestoreState {
    fn allocate_restore_id(&mut self) -> u64 {
        self.next_restore_id = self.next_restore_id.wrapping_add(1);
        self.next_restore_id
    }

    pub(super) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn has_pending(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| !active.queued_windows.is_empty() || active.in_flight > 0)
    }

    pub(super) fn cancel_for_quit(&mut self) {
        self.active = None;
    }

    fn finish_if_done(&mut self) {
        let _ = self
            .active
            .take_if(|active| active.queued_windows.is_empty() && active.in_flight == 0);
    }
}

impl AppHost {
    pub(super) fn try_start_restored_workspace(
        &mut self,
        event_loop: &ActiveEventLoop,
        launch: InitialLaunch,
    ) -> Result<(), InitialLaunch> {
        if !config41::config().restore_workspace_on_startup
            || launch.command.is_some()
            || launch.explicit_directory
        {
            return Err(launch);
        }
        let (_slot, layout) = match crate::workspace::load_latest_layout() {
            Ok(Some(found)) => found,
            Ok(None) => return Err(launch),
            Err(error) => {
                warn!("Could not restore saved workspace layout on startup: {error}");
                return Err(launch);
            }
        };
        let plans: VecDeque<_> = layout
            .windows
            .iter()
            .filter_map(WorkspaceWindowPlan::from_saved)
            .collect();
        if plans.is_empty() {
            return Err(launch);
        }
        let startup_context = launch::prepare_startup_launch_context(&launch);
        let restore_id = self.workspace_restore.allocate_restore_id();
        self.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: true,
            requester: None,
            fallback_cwd: startup_context.cwd,
            environment: startup_context.environment,
            umask: startup_context.umask,
            #[cfg(target_os = "linux")]
            startup_activation: startup_context.activation,
            queued_windows: plans,
            in_flight: 0,
        });
        self.advance_workspace_restore(event_loop);
        Ok(())
    }

    fn capture_workspace_snapshot(
        &self,
        requester: WindowAddress,
    ) -> CapturedWorkspace {
        let mut preparing_by_source: HashMap<
            WindowAddress,
            Vec<(
                crate::window_host::TabId,
                crate::session::TabRestore,
                crate::workspace::CapturedTab,
            )>,
        > = HashMap::new();
        for (source, tab_id, restore, tab) in self.moves.capture_preparing_tabs() {
            preparing_by_source
                .entry(source)
                .or_default()
                .push((tab_id, restore, tab));
        }

        let mut other_windows: Vec<_> = self
            .window_table
            .windows
            .values()
            .filter_map(|host| {
                let address = host.address();
                if address == requester {
                    return None;
                }
                let extra = preparing_by_source.remove(&address).unwrap_or_default();
                host.capture_workspace_window(&extra)
                    .map(|captured| (address.generation, captured))
            })
            .collect();
        other_windows.sort_by_key(|(generation, _)| *generation);
        let mut windows: Vec<_> = other_windows
            .into_iter()
            .map(|(_, captured)| captured)
            .collect();

        // Any detached preparing tabs whose source window already closed are
        // still preserved as standalone windows rather than being dropped.
        let mut orphaned_sources: Vec<_> = preparing_by_source
            .iter()
            .filter(|(source, _)| **source != requester)
            .map(|(source, _)| *source)
            .collect();
        orphaned_sources.sort_by_key(|address| address.generation);
        for source in orphaned_sources {
            if let Some(tabs) = preparing_by_source.remove(&source)
                && let Some(window) = orphaned_preparing_window(tabs)
            {
                windows.push(window);
            }
        }

        // Place the window that invoked Save last so restoring windows in
        // saved order opens it last without relying on OS focus-stealing APIs.
        let requester_extra = preparing_by_source.remove(&requester).unwrap_or_default();
        if let Some(captured) = self
            .window_table
            .get(requester)
            .and_then(|host| host.capture_workspace_window(&requester_extra))
        {
            windows.push(captured);
        } else if let Some(window) = orphaned_preparing_window(requester_extra) {
            windows.push(window);
        }
        CapturedWorkspace { windows }
    }

    pub(super) fn request_save_workspace(
        &mut self,
        requester: WindowAddress,
        slot: WorkspaceSlot,
    ) {
        if self.workspace_restore.is_active() {
            self.show_workspace_toast(Some(requester), SAVE_DURING_RESTORE_TOAST.into());
            return;
        }
        let captured = self.capture_workspace_snapshot(requester);
        if captured.windows.is_empty() {
            self.show_workspace_toast(Some(requester), "No open windows to save".into());
            return;
        }
        if let Err(error) =
            crate::workspace::spawn_save_workspace(requester, slot, captured, self.proxy.clone())
        {
            self.show_workspace_toast(Some(requester), error);
        }
    }

    pub(super) fn request_delete_workspace(
        &mut self,
        requester: WindowAddress,
        slot: WorkspaceSlot,
        expected_revision: Option<WorkspaceSlotRevision>,
    ) {
        if let Err(error) = crate::workspace::spawn_delete_workspace_slot(
            requester,
            slot,
            expected_revision,
            self.proxy.clone(),
        ) {
            self.show_workspace_toast(Some(requester), error);
        }
    }

    pub(super) fn request_restore_workspace(
        &mut self,
        requester: WindowAddress,
        target: WorkspaceRestoreTarget,
    ) {
        if !matches!(self.quit, super::quit::Quit::Idle) {
            return;
        }
        if self.workspace_restore.is_active() {
            self.show_workspace_toast(
                Some(requester),
                "A workspace restore is already in progress".into(),
            );
            return;
        }
        let Some((requester_proxy, fallback_cwd, environment, umask)) =
            self.window_table.get(requester).map(|host| {
                (
                    host.event_proxy().clone(),
                    host.session.launch_directory.clone(),
                    host.input.launch_environment.clone(),
                    host.input.launch_umask,
                )
            })
        else {
            return;
        };
        let (_slot, layout) = match crate::workspace::load_layout_for_restore(&target) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.show_workspace_toast(Some(requester), error);
                return;
            }
        };
        let plans: VecDeque<_> = layout
            .windows
            .iter()
            .filter_map(WorkspaceWindowPlan::from_saved)
            .collect();
        if plans.is_empty() {
            self.show_workspace_toast(
                Some(requester),
                "Saved workspace layout has no restorable windows".into(),
            );
            return;
        }
        let restore_id = self.workspace_restore.allocate_restore_id();
        self.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: false,
            requester: Some(requester_proxy),
            fallback_cwd,
            environment,
            umask,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: plans,
            in_flight: 0,
        });
    }

    pub(super) fn handle_workspace_saved(
        &mut self,
        requester: WindowAddress,
        result: Result<String, String>,
    ) {
        let message = match result {
            Ok(message) => message,
            Err(error) => format!("Could not save workspace layout: {error}"),
        };
        self.show_workspace_toast(Some(requester), message);
    }

    pub(super) fn handle_workspace_deleted(
        &mut self,
        requester: WindowAddress,
        result: Result<String, String>,
    ) {
        let message = match result {
            Ok(message) => message,
            Err(error) => format!("Could not delete workspace layout: {error}"),
        };
        self.show_workspace_toast(Some(requester), message);
    }

    pub(super) fn advance_workspace_restore(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if !matches!(self.quit, super::quit::Quit::Idle) {
            return;
        }
        loop {
            let next = {
                let Some(active) = self.workspace_restore.active.as_mut() else {
                    return;
                };
                if active.in_flight >= MAX_CONCURRENT_WORKSPACE_LAUNCHES {
                    None
                } else {
                    active.queued_windows.pop_front().map(|plan| {
                        active.in_flight += 1;
                        (
                            active.restore_id,
                            active.is_startup,
                            active.requester.clone(),
                            plan,
                            active.fallback_cwd.clone(),
                            active.environment.clone(),
                            active.umask,
                            #[cfg(target_os = "linux")]
                            active.startup_activation.take(),
                        )
                    })
                }
            };
            #[cfg(target_os = "linux")]
            let Some((
                restore_id,
                is_startup,
                requester,
                plan,
                fallback_cwd,
                environment,
                umask,
                activation,
            )) = next
            else {
                break;
            };
            #[cfg(not(target_os = "linux"))]
            let Some((restore_id, is_startup, requester, plan, fallback_cwd, environment, umask)) =
                next
            else {
                break;
            };
            let prepared = launch::prepare_workspace_window(
                Box::new(plan),
                fallback_cwd,
                environment,
                umask,
                #[cfg(target_os = "linux")]
                activation,
                self.proxy.clone(),
            );
            let start_time = if is_startup {
                self.start_time
            } else {
                Instant::now()
            };
            self.begin_window_launch(
                event_loop,
                prepared,
                Some(WindowRequester::Workspace {
                    restore_id,
                    requester,
                }),
                start_time,
            );
        }
        self.workspace_restore.finish_if_done();
    }

    pub(super) fn handle_workspace_window_settled(
        &mut self,
        restore_id: u64,
    ) {
        let Some(active) = self
            .workspace_restore
            .active
            .as_mut()
            .filter(|active| active.restore_id == restore_id)
        else {
            return;
        };
        active.in_flight = active.in_flight.saturating_sub(1);
        self.workspace_restore.finish_if_done();
    }

    pub(super) fn handle_workspace_window_canceled(
        &mut self,
        restore_id: u64,
    ) {
        let Some(active) = self
            .workspace_restore
            .active
            .as_mut()
            .filter(|active| active.restore_id == restore_id)
        else {
            return;
        };
        active.in_flight = active.in_flight.saturating_sub(1);
        self.workspace_restore.finish_if_done();
    }

    pub(super) fn handle_workspace_window_failed(
        &mut self,
        restore_id: u64,
        failure: LaunchFailure,
    ) {
        let Some((is_startup, requester)) = self
            .workspace_restore
            .active
            .as_mut()
            .filter(|active| active.restore_id == restore_id)
            .map(|active| {
                active.in_flight = active.in_flight.saturating_sub(1);
                (
                    active.is_startup,
                    active.requester.as_ref().map(|proxy| proxy.address),
                )
            })
        else {
            return;
        };
        self.workspace_restore.finish_if_done();
        if is_startup {
            launch::report_initial_launch_failure(io::stderr(), failure);
            self.exit_status = ExitCode::FAILURE;
        } else {
            self.show_workspace_toast(
                requester,
                format!("Could not restore workspace window: {failure}"),
            );
        }
    }

    fn show_workspace_toast(
        &mut self,
        preferred: Option<WindowAddress>,
        message: String,
    ) {
        if let Some(address) = preferred
            && let Some(host) = self.window_table.get_mut(address)
        {
            host.show_toast(message);
            return;
        }
        let fallback = self
            .window_table
            .windows
            .values()
            .filter(|host| !host.session.should_exit)
            .map(WindowHost::address)
            .max_by_key(|&address| self.window_table.priority_key(address));
        if let Some(address) = fallback
            && let Some(host) = self.window_table.get_mut(address)
        {
            host.show_toast(message);
        } else {
            warn!("workspace notice: {message}");
        }
    }
}

fn orphaned_preparing_window(
    extra_tabs: Vec<(
        crate::window_host::TabId,
        crate::session::TabRestore,
        crate::workspace::CapturedTab,
    )>
) -> Option<crate::workspace::CapturedWindow> {
    if extra_tabs.is_empty() {
        return None;
    }
    let mut tab_ids = Vec::with_capacity(extra_tabs.len());
    let mut tabs = Vec::with_capacity(extra_tabs.len());
    let mut active_tab = 0;
    for (tab_id, restore, tab) in extra_tabs {
        let insert_at = restore
            .before
            .and_then(|anchor| tab_ids.iter().position(|id| *id == anchor))
            .unwrap_or(tabs.len());
        if restore.was_active {
            active_tab = insert_at;
        } else if insert_at <= active_tab {
            active_tab += 1;
        }
        tab_ids.insert(insert_at, tab_id);
        tabs.insert(insert_at, tab);
    }
    let active_tab = active_tab.min(tabs.len().saturating_sub(1));
    Some(crate::workspace::CapturedWindow {
        dimensions: None,
        fullscreen: false,
        tabs,
        active_tab,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use view41::ViewId;
    use winit::dpi::PhysicalSize;

    use super::*;
    use crate::app_events::AppEvent;
    use crate::app_events::SpawnedWindowContent;
    use crate::app_events::WindowEventSender;
    use crate::window_host::TabId;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;
    use crate::workspace::SavedDirectory;
    use crate::workspace::SavedSplitAxis;
    use crate::workspace::SavedSplitNode;
    use crate::workspace::SavedTab;
    use crate::workspace::SavedWindow;

    fn test_app_with_window(
        id: u64,
        term: terminal41::Terminal,
    ) -> (AppHost, WindowAddress) {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let addr = add_window(&mut app, id, term);
        (app, addr)
    }

    fn add_window(
        app: &mut AppHost,
        id: u64,
        term: terminal41::Terminal,
    ) -> WindowAddress {
        let (mut host, _) = headless_host();
        let address = WindowAddress {
            id: id.into(),
            generation: id,
        };
        host.render.event_proxy.address = address;
        host.startup.launch_presented = true;
        let pane_id = ViewId(id);
        let tab_id = TabId(id);
        let (mut pane, _reader) = test_pty(pane_id, term, "exec cat");
        pane.launch.directory = Some(PathBuf::from("/tmp"));
        host.session.splits = crate::split_state::TabSplits::default();
        host.session.splits.add_single_tab(tab_id, pane_id, None);
        host.session.active_tab_id = pane_id;
        host.input.endpoints.clear();
        host.input.endpoints.insert(pane_id, pane);
        host.input.active_tab = Some(pane_id);
        app.window_table.windows.insert(address.id, host);
        address
    }

    fn term_with_reported_dir(dir: &std::path::Path) -> terminal41::Terminal {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("workspace-test"));
        let seq = format!(
            "\x1b]7;file://localhost{}\x07\x1b]133;A\x07\x1b]133;B;term41=workspace-test\x07",
            dir.display()
        );
        term.process(seq.as_bytes());
        term.inner
    }

    #[test]
    fn capture_workspace_window_preserves_tabs_splits_ratios_focus_zoom_and_directories() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app, addr) = test_app_with_window(1, term_with_reported_dir(dir1.path()));
        let host = app.window_table.windows.get_mut(&addr.id).unwrap();

        let pane1 = ViewId(1);
        let pane2 = ViewId(2);
        let pane3 = ViewId(3);
        let tab2 = TabId(2);
        let (p2, _r2) = test_pty(pane2, term_with_reported_dir(dir2.path()), "exec cat");
        let (p3, _r3) = test_pty(pane3, term_with_reported_dir(dir3.path()), "exec cat");
        host.input.endpoints.insert(pane2, p2);
        host.input.endpoints.insert(pane3, p3);
        host.session
            .splits
            .split_pane(pane1, term41::split::SplitAxis::Vertical, pane2);
        host.session.splits.toggle_zoom(pane2);
        host.session.splits.add_single_tab(tab2, pane3, None);
        host.session.active_tab_id = pane3;
        host.input.active_tab = Some(pane3);

        let captured = host.capture_workspace_window(&[]).unwrap();
        let resolved = CapturedWorkspace {
            windows: vec![captured],
        }
        .resolve()
        .unwrap();
        assert_eq!(resolved.windows.len(), 1);
        let saved = &resolved.windows[0];
        assert_eq!(saved.tabs.len(), 2);
        assert_eq!(saved.active_tab, 1);
        assert!(saved.tabs[0].zoomed);
        assert_eq!(saved.tabs[0].focused_pane, 1);
        assert_eq!(
            saved.tabs[0].tree,
            SavedSplitNode::Branch {
                axis: SavedSplitAxis::Vertical,
                ratio: 0.5,
                first: Box::new(SavedSplitNode::Leaf {
                    cwd: SavedDirectory::from_path(dir1.path()),
                }),
                second: Box::new(SavedSplitNode::Leaf {
                    cwd: SavedDirectory::from_path(dir2.path()),
                }),
            }
        );
        assert_eq!(
            saved.tabs[1].tree,
            SavedSplitNode::Leaf {
                cwd: SavedDirectory::from_path(dir3.path()),
            }
        );
    }

    #[test]
    fn spawn_workspace_window_restores_panes_and_falls_back_for_missing_directories() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let existing_dir = root.path().join("existing");
        let missing_dir = root.path().join("deleted-dir");
        let fallback_dir = root.path().join("fallback");
        std::fs::create_dir(&existing_dir).unwrap();
        std::fs::create_dir(&fallback_dir).unwrap();

        let shell = root.path().join("test-shell");
        std::fs::write(&shell, "#!/bin/sh\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();

        let saved = SavedWindow {
            dimensions: Some((100, 30)),
            fullscreen: false,
            tabs: vec![
                SavedTab {
                    tree: SavedSplitNode::Branch {
                        axis: SavedSplitAxis::Horizontal,
                        ratio: 0.4,
                        first: Box::new(SavedSplitNode::Leaf {
                            cwd: SavedDirectory::from_path(&existing_dir),
                        }),
                        second: Box::new(SavedSplitNode::Leaf {
                            cwd: SavedDirectory::from_path(&missing_dir),
                        }),
                    },
                    focused_pane: 1,
                    zoomed: false,
                },
                SavedTab {
                    tree: SavedSplitNode::Leaf { cwd: None },
                    focused_pane: 0,
                    zoomed: false,
                },
            ],
            active_tab: 0,
        };
        let plan = WorkspaceWindowPlan::from_saved(&saved).unwrap();
        let (send, _events) = mpsc::channel::<AppEvent>();
        let events = WindowEventSender::Headless(send);
        let prepared = launch::prepare_workspace_window(
            Box::new(plan),
            Some(fallback_dir.clone()),
            Some(Arc::from(
                [(std::ffi::OsString::from("SHELL"), shell.into_os_string())].as_slice(),
            )),
            None,
            #[cfg(target_os = "linux")]
            None,
            events.clone(),
        );
        let spawned = crate::app::launch::spawn_prepared_session(
            prepared,
            PhysicalSize::new(1000, 600),
            (100, 30),
            events,
            &crate::session::SessionSpawn::default(),
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        let SpawnedWindowContent::Workspace(ws) = spawned.content else {
            panic!("expected spawned workspace content");
        };
        assert_eq!(ws.splits.tab_count(), 2);
        assert_eq!(ws.sessions.len(), 3);
        assert_eq!(
            ws.sessions[0].pane.launch.directory.as_deref(),
            Some(existing_dir.as_path())
        );
        assert_eq!(
            ws.sessions[1].pane.launch.directory.as_deref(),
            Some(fallback_dir.as_path())
        );
        assert_eq!(
            ws.sessions[2].pane.launch.directory.as_deref(),
            Some(fallback_dir.as_path())
        );
    }

    #[test]
    fn capture_workspace_snapshot_includes_preparing_moving_tab_with_source_window() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app, source) = test_app_with_window(1, term_with_reported_dir(dir1.path()));
        let second_window = add_window(&mut app, 2, term_with_reported_dir(dir2.path()));
        let moving_tab = TabId(99);
        let moving_view = ViewId(99);
        let (pane, _reader) =
            test_pty(moving_view, term_with_reported_dir(dir3.path()), "exec cat");
        {
            let host = app.window_table.get_mut(source).unwrap();
            host.session.splits.insert_split_tab(
                crate::split_state::SplitTab::single(moving_tab, moving_view),
                None,
            );
            host.input.endpoints.insert(moving_view, pane);
        }
        let moved = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                source,
                moving_tab,
                crate::app::tab_move::MoveDestination::NewWindow(None),
            )
            .expect("tab should detach for preparing move");
        let deadline =
            crate::app::launch::PreparationDeadline::new(Instant::now() + Duration::from_secs(10));
        app.moves
            .track_new_window_move(&mut app.window_table, moved, Ok((1, deadline)));
        assert!(!app.moves.pending_moves.is_empty());

        let snapshot = app
            .capture_workspace_snapshot(second_window)
            .resolve()
            .unwrap();
        assert_eq!(snapshot.windows.len(), 2);
        // Source window retains both its remaining tab and the detached
        // preparing tab in order.
        assert_eq!(snapshot.windows[0].tabs.len(), 2);
        assert_eq!(
            snapshot.windows[0].tabs[0].tree,
            SavedSplitNode::Leaf {
                cwd: SavedDirectory::from_path(dir1.path()),
            }
        );
        assert_eq!(
            snapshot.windows[0].tabs[1].tree,
            SavedSplitNode::Leaf {
                cwd: SavedDirectory::from_path(dir3.path()),
            }
        );
        // Invoking window is placed last.
        assert_eq!(snapshot.windows[1].tabs.len(), 1);
        assert_eq!(
            snapshot.windows[1].tabs[0].tree,
            SavedSplitNode::Leaf {
                cwd: SavedDirectory::from_path(dir2.path()),
            }
        );
    }

    #[test]
    fn capture_workspace_snapshot_preserves_order_for_multiple_adjacent_preparing_tabs() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let (mut app, source) = test_app_with_window(1, term_with_reported_dir(dir_a.path()));
        let tab_a = TabId(1);
        let tab_b = TabId(20);
        let view_b = ViewId(20);
        let tab_c = TabId(30);
        let view_c = ViewId(30);
        let (pane_b, _rb) = test_pty(view_b, term_with_reported_dir(dir_b.path()), "exec cat");
        let (pane_c, _rc) = test_pty(view_c, term_with_reported_dir(dir_c.path()), "exec cat");
        {
            let host = app.window_table.get_mut(source).unwrap();
            host.session
                .splits
                .insert_split_tab(crate::split_state::SplitTab::single(tab_b, view_b), None);
            host.input.endpoints.insert(view_b, pane_b);
            host.session
                .splits
                .insert_split_tab(crate::split_state::SplitTab::single(tab_c, view_c), None);
            host.input.endpoints.insert(view_c, pane_c);
        }

        // Detach A (anchor B), then detach B (anchor C), leaving only C in
        // source.
        let deadline =
            crate::app::launch::PreparationDeadline::new(Instant::now() + Duration::from_secs(10));
        let moved_a = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                source,
                tab_a,
                crate::app::tab_move::MoveDestination::NewWindow(None),
            )
            .expect("tab A should detach");
        app.moves
            .track_new_window_move(&mut app.window_table, moved_a, Ok((1, deadline)));

        let deadline_b =
            crate::app::launch::PreparationDeadline::new(Instant::now() + Duration::from_secs(10));
        let moved_b = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                source,
                tab_b,
                crate::app::tab_move::MoveDestination::NewWindow(None),
            )
            .expect("tab B should detach");
        app.moves
            .track_new_window_move(&mut app.window_table, moved_b, Ok((2, deadline_b)));

        let snapshot = app.capture_workspace_snapshot(source).resolve().unwrap();
        assert_eq!(snapshot.windows.len(), 1);
        let dirs: Vec<_> = snapshot.windows[0]
            .tabs
            .iter()
            .map(|tab| tab.tree.clone())
            .collect();
        assert_eq!(
            dirs,
            vec![
                SavedSplitNode::Leaf {
                    cwd: SavedDirectory::from_path(dir_a.path()),
                },
                SavedSplitNode::Leaf {
                    cwd: SavedDirectory::from_path(dir_b.path()),
                },
                SavedSplitNode::Leaf {
                    cwd: SavedDirectory::from_path(dir_c.path()),
                },
            ]
        );
    }

    #[test]
    fn save_rejects_while_workspace_restore_is_active() {
        let (mut app, requester) = test_app_with_window(1, TestTerm::new_80x24().inner);
        let requester_proxy = app
            .window_table
            .get(requester)
            .unwrap()
            .event_proxy()
            .clone();
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: false,
            requester: Some(requester_proxy),
            fallback_cwd: None,
            environment: None,
            umask: None,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: VecDeque::new(),
            in_flight: 1,
        });

        app.request_save_workspace(requester, WorkspaceSlot::Default);
        let host = app.window_table.get(requester).unwrap();
        assert_eq!(
            host.render
                .input_state
                .lock()
                .toast
                .as_ref()
                .map(|toast| toast.text.as_str()),
            Some(SAVE_DURING_RESTORE_TOAST)
        );
    }

    #[test]
    fn manual_restore_failure_shows_error_toast_on_requester() {
        let (mut app, requester) = test_app_with_window(1, TestTerm::new_80x24().inner);
        let requester_proxy = app
            .window_table
            .get(requester)
            .unwrap()
            .event_proxy()
            .clone();
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: false,
            requester: Some(requester_proxy),
            fallback_cwd: None,
            environment: None,
            umask: None,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: VecDeque::new(),
            in_flight: 1,
        });

        app.handle_workspace_window_failed(
            restore_id,
            LaunchFailure::NotStarted("spawn failed".into()),
        );
        assert!(!app.workspace_restore.is_active());
        assert_eq!(app.exit_status, ExitCode::SUCCESS);
        let host = app.window_table.get(requester).unwrap();
        let toast = host
            .render
            .input_state
            .lock()
            .toast
            .as_ref()
            .map(|toast| toast.text.clone())
            .expect("manual restore failure should show a toast");
        assert!(toast.contains("spawn failed"), "unexpected toast: {toast}");
    }

    #[test]
    fn workspace_restore_clears_when_all_in_flight_windows_settle() {
        let (mut app, requester) = test_app_with_window(1, TestTerm::new_80x24().inner);
        let requester_proxy = app
            .window_table
            .get(requester)
            .unwrap()
            .event_proxy()
            .clone();
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: false,
            requester: Some(requester_proxy),
            fallback_cwd: None,
            environment: None,
            umask: None,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: VecDeque::new(),
            in_flight: 2,
        });
        assert!(app.workspace_restore.is_active());
        assert!(app.workspace_restore.has_pending());

        app.handle_workspace_window_settled(restore_id);
        assert!(app.workspace_restore.is_active());
        app.handle_workspace_window_settled(restore_id);
        assert!(!app.workspace_restore.is_active());
        assert!(!app.workspace_restore.has_pending());
    }

    #[test]
    fn startup_restore_failure_sets_failure_exit_status() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: true,
            requester: None,
            fallback_cwd: None,
            environment: None,
            umask: None,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: VecDeque::new(),
            in_flight: 1,
        });

        app.handle_workspace_window_failed(
            restore_id,
            LaunchFailure::NotStarted("spawn failed".into()),
        );
        assert!(!app.workspace_restore.is_active());
        assert!(app.windows_finished());
        assert_eq!(app.exit_status, ExitCode::FAILURE);
    }

    #[test]
    fn canceling_startup_restore_window_exits_cleanly_without_failure() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.workspace_restore.active = Some(ActiveWorkspaceRestore {
            restore_id,
            is_startup: true,
            requester: None,
            fallback_cwd: None,
            environment: None,
            umask: None,
            #[cfg(target_os = "linux")]
            startup_activation: None,
            queued_windows: VecDeque::new(),
            in_flight: 1,
        });

        app.handle_workspace_window_canceled(restore_id);
        assert!(!app.workspace_restore.is_active());
        assert!(app.windows_finished());
        assert_eq!(app.exit_status, ExitCode::SUCCESS);
    }

    #[test]
    fn manual_restored_window_presentation_failure_notifies_requester_not_initial_launch() {
        let (mut app, requester) = test_app_with_window(1, TestTerm::new_80x24().inner);
        let requester_proxy = app
            .window_table
            .get(requester)
            .unwrap()
            .event_proxy()
            .clone();
        let restored = add_window(&mut app, 2, TestTerm::new_80x24().inner);
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.launch.record_pending_presentation(
            restored,
            Some(WindowRequester::Workspace {
                restore_id,
                requester: Some(requester_proxy),
            }),
        );
        let notice = app.launch.finish_closed_presentation(
            restored,
            Err("software: could not present the first frame"),
        );
        assert!(matches!(
            notice,
            Some(launch::LaunchNotice::Local(addr, _)) if addr == requester
        ));
    }

    #[test]
    fn startup_restore_presentation_failure_reports_initial_failure() {
        let (mut app, restored) = test_app_with_window(1, TestTerm::new_80x24().inner);
        let restore_id = app.workspace_restore.allocate_restore_id();
        app.launch.record_pending_presentation(
            restored,
            Some(WindowRequester::Workspace {
                restore_id,
                requester: None,
            }),
        );
        app.close_window(
            restored.id,
            Err("software: could not present the first frame"),
        );
        assert!(app.windows_finished());
        assert_eq!(app.exit_status, ExitCode::FAILURE);
    }
}
