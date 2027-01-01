use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use winit::event_loop::ActiveEventLoop;

use super::pending::PendingSurface;
#[cfg(target_os = "linux")]
use super::pending::StartupX11Watch;
use super::startup_input::StartupInput;
use crate::app_events::SpawnedSession;
use crate::app_events::SpawnedWindowContent;
use crate::app_events::SpawnedWorkspace;
use crate::app_events::WindowProxy;
use crate::app_events::WindowSetup;
use crate::history_runtime::SharedHistoryWriter;
use crate::session::LaunchFailure;
use crate::session::SessionView;
use crate::window_host::RenderRuntime;
use crate::window_host::SharedPresentation;
use crate::window_host::StartupState;
use crate::window_host::WindowHost;
use crate::window_host::WindowHostInit;
use crate::window_host::WindowMessage;
use crate::window_host::WindowMetrics;
use crate::window_host::WindowSessionInit;

fn reconcile_open_window_config(
    surface: &mut PendingSurface,
    spawned: &mut SpawnedSession,
) {
    // Apply configuration changes from PTY setup before interpreting child
    // output.
    let prepared = &mut spawned.prepared;
    let snapshot = config41::config_snapshot();
    let fonts_changed =
        prepared.reconcile_window_config(snapshot.settings.clone(), surface.window.scale_factor());
    surface.size.can_fit_fonts &= !fonts_changed;
    surface.reconcile_wallpaper(&prepared.config);
    match &spawned.content {
        SpawnedWindowContent::None => {}
        SpawnedWindowContent::Single(session) => {
            crate::renderer::grid::apply_tab_settings(
                &session.pane,
                &prepared.config,
                snapshot.allows_scrollback_trim(),
            );
        }
        SpawnedWindowContent::Workspace(workspace) => {
            for session in &workspace.sessions {
                crate::renderer::grid::apply_tab_settings(
                    &session.pane,
                    &prepared.config,
                    snapshot.allows_scrollback_trim(),
                );
            }
        }
    }
    if let Some(presenter) = &mut surface.presenter {
        presenter
            .painter_mut()
            .set_layout(prepared.font_system.fork(), prepared.config.gutter);
    }
    surface.backdrop.set_blur(prepared.config.background_blur);
    surface.backdrop.sync_window_size(&surface.window);
}

pub(in crate::app) struct AssembledWindow {
    pub(in crate::app) host: WindowHost,
    pub(in crate::app) focus_serial: u64,
    pub(in crate::app) focused: bool,
    pub(in crate::app) input: StartupInput,
}

pub(in crate::app) fn assemble_window(
    proxy: WindowProxy,
    history_writer: SharedHistoryWriter,
    app_started: std::time::Instant,
    #[cfg(target_os = "linux")] lock_keys: &mut super::super::lock_keys::X11LockKeys,
    event_loop: &ActiveEventLoop,
    mut surface: PendingSurface,
    mut spawned: SpawnedSession,
) -> Result<AssembledWindow, LaunchFailure> {
    #[cfg(not(feature = "hardware-accelerated"))]
    let _ = (event_loop, app_started);
    reconcile_open_window_config(&mut surface, &mut spawned);
    let PendingSurface {
        backdrop,
        window,
        presenter,
        wallpaper,
        render_settings,
        size,
        focus_serial,
        input,
        start_time,
        #[cfg(target_os = "linux")]
        x11_watch,
    } = surface;
    let SpawnedSession { prepared, content } = spawned;
    let child_started = !matches!(content, SpawnedWindowContent::None);
    let background = wallpaper.into_background();
    let initial_size = (child_started && size.can_fit_fonts).then_some(size.current.into());
    let WindowSetup {
        cwd,
        config,
        font_system,
        environment,
        umask,
        tab_id,
        view_id,
        ..
    } = prepared;

    let wake_proxy = proxy.clone();
    let host_wake = Arc::new(term41::RenderWake::with_notifier(Arc::new(move || {
        wake_proxy.send_event(WindowMessage::HostWake);
    })));
    let reroute_wake = |pane: &crate::window_host::PaneSession| {
        let had_wake = {
            let mut view = pane.route.view.lock();
            let had = view.host_wake.take_redraw() || pane.route.exited.load(Ordering::Acquire);
            *view = SessionView {
                host_wake: host_wake.clone(),
                gpu_wake: None,
            };
            had
        };
        if had_wake {
            host_wake.notify();
        }
    };
    let (splits, active_tab_id, active_tab, endpoints, start_terminals) = match content {
        SpawnedWindowContent::Single(session) => {
            let session = *session;
            reroute_wake(&session.pane);
            let mut splits = crate::split_state::TabSplits::default();
            splits.add_single_tab(tab_id, view_id, None);
            let pane_id = session.pane.id;
            (
                splits,
                view_id,
                Some(pane_id),
                HashMap::from([(view_id, session.pane)]),
                vec![(pane_id, session.start_terminal)],
            )
        }
        SpawnedWindowContent::Workspace(workspace) => {
            let SpawnedWorkspace {
                splits,
                active_pane,
                sessions,
            } = *workspace;
            let mut endpoints = HashMap::with_capacity(sessions.len());
            let mut start_terminals = Vec::with_capacity(sessions.len());
            for session in sessions {
                reroute_wake(&session.pane);
                let pane_id = session.pane.id;
                endpoints.insert(pane_id, session.pane);
                start_terminals.push((pane_id, session.start_terminal));
            }
            (
                splits,
                active_pane,
                Some(active_pane),
                endpoints,
                start_terminals,
            )
        }
        SpawnedWindowContent::None => (
            crate::split_state::TabSplits::default(),
            view_id,
            None,
            HashMap::new(),
            Vec::new(),
        ),
    };

    let input_state = Arc::new(Mutex::new(SharedPresentation {
        first_paint_started_at: Some(start_time),
        command_editor_config: config.command_editor.clone().into(),
        detect_urls_disabled: !config.detect_urls,
        ..Default::default()
    }));
    let initial_grid = config.dimensions;
    let mut host = WindowHost::new(WindowHostInit {
        backdrop,
        window: Some(window.clone()),
        startup: StartupState {
            launch_presented: false,
            software_only: !cfg!(feature = "hardware-accelerated"),
            presenter,
            present_failures: 0,
            next_redraw: None,
            #[cfg(feature = "hardware-accelerated")]
            start_time,
            #[cfg(feature = "hardware-accelerated")]
            app_started,
        },
        session: WindowSessionInit {
            splits,
            active_tab_id,
            config: Arc::unwrap_or_clone(config),
            render_settings,
            font_system,
            fit_initial_fonts: initial_size.is_some(),
            discover_scripts: true,
            launch_directory: cwd,
            host_wake,
        },
        endpoints,
        active_tab,
        launch_environment: environment,
        launch_umask: umask,
        history_writer,
        render: RenderRuntime {
            #[cfg(feature = "hardware-accelerated")]
            frame_ready: None,
            input_state,
            event_proxy: proxy,
        },
        metrics: WindowMetrics {
            monitor_pixels: None,
            window_size: window.inner_size().into(),
            pending_resize: None,
            initial_size,
            initial_grid,
            #[cfg(test)]
            test_cell_metrics: None,
        },
    });
    for tab_id in host.session.splits.tab_ids() {
        host.sync_tab_host_resize_permissions(tab_id);
    }
    host.update_monitor_size(true);
    host.reconcile_active_tab_grid();
    host.update_unfitted_tab_cell_dimensions();
    crate::window_host::sync_all_tab_visibilities(&mut host);
    let expected_panes = start_terminals.len();
    let mut started_panes = 0usize;
    let mut last_start_error = None;
    for (pane_id, start_terminal) in start_terminals {
        match start_terminal.start() {
            Ok(()) => started_panes += 1,
            Err(error) => {
                if expected_panes > 1 {
                    tracing::warn!(
                        "Could not start restored terminal pane {}: {error}",
                        pane_id.0
                    );
                    host.close_pane_id(pane_id);
                }
                last_start_error = Some(error);
            }
        }
    }
    if expected_panes > 0 && started_panes == 0 {
        let error = last_start_error
            .map_or_else(|| "could not start terminal".into(), |err| err.to_string());
        return Err(LaunchFailure::PossiblyStarted(error));
    }
    host.sync_active_script_and_title();
    if crate::window_host::present_startup_frame(&mut host, &window) {
        window.request_redraw();
    }
    #[cfg(target_os = "linux")]
    if x11_watch != StartupX11Watch::Watching {
        lock_keys.watch(&window);
    }
    let focused = window.has_focus();

    #[cfg(feature = "hardware-accelerated")]
    if let Err(error) = host.start_gpu_preparation(event_loop.owned_display_handle(), background) {
        return Err(LaunchFailure::classify(error.to_owned(), child_started));
    }

    #[cfg(not(feature = "hardware-accelerated"))]
    {
        if !host.session.config.shaders.is_empty() {
            warn!(
                "shaders require hardware acceleration; ignoring configured shaders in software \
                 rendering"
            );
        }
        host.start_software_startup_background(background);
    }

    Ok(AssembledWindow {
        host,
        focus_serial,
        focused,
        input,
    })
}
