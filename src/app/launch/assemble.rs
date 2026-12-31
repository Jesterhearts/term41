use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use renderer41::compute_gutter_width;
use winit::event_loop::ActiveEventLoop;

use super::pending::PendingSurface;
#[cfg(target_os = "linux")]
use super::pending::StartupX11Watch;
use super::startup_input::StartupInput;
use crate::app_events::SpawnedSession;
use crate::app_events::WindowProxy;
use crate::app_events::WindowSetup;
use crate::history_runtime::SharedHistoryWriter;
use crate::session::LaunchFailure;
use crate::session::SessionView;
use crate::window_host::InputState;
use crate::window_host::RenderRuntime;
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
    if let Some(session) = &spawned.session {
        crate::renderer::grid::apply_tab_settings(
            &session.tab,
            &prepared.config,
            snapshot.allows_scrollback_trim(),
        );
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
    let SpawnedSession { prepared, session } = spawned;
    let child_started = session.is_some();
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
    let (cell_width, cell_height) = (font_system.cell_width(), font_system.cell_height());

    let wake_proxy = proxy.clone();
    let host_wake = Arc::new(term41::RenderWake::with_notifier(Arc::new(move || {
        wake_proxy.send_event(WindowMessage::HostWake);
    })));
    let active_tab = session.as_ref().map(|session| session.tab.id);
    let mut splits = crate::split_state::TabSplits::default();
    let (tabs, endpoints, start_terminal) = match session {
        Some(session) => {
            // Re-route the session's wake handle to this window's coalesced UI
            // wake before starting the terminal worker, carrying forward any
            // child exit that fired during window setup.
            let had_wake = {
                let mut view = session.tab.route.view.lock();
                let had = view.host_wake.take_redraw()
                    || session.tab.route.exited.load(Ordering::Acquire);
                *view = SessionView {
                    host_wake: host_wake.clone(),
                    gpu_wake: None,
                };
                had
            };
            if had_wake {
                host_wake.notify();
            }
            splits.add_single_tab(tab_id, view_id, None);
            (
                vec![session.tab],
                HashMap::from([(view_id, session.endpoint)]),
                Some(session.start_terminal),
            )
        }
        None => (Vec::new(), HashMap::new(), None),
    };

    let tab_order = splits.tab_ids();
    let input_state = Arc::new(Mutex::new(InputState {
        first_paint_started_at: Some(start_time),
        keybindings: config.keybindings.clone(),
        command_editor_config: config.command_editor.clone().into(),
        detect_urls_disabled: !config.detect_urls,
        tab_count: tab_order.len(),
        tab_order,
        splits: splits.clone(),
        active_tab_bar_id: active_tab.map(|_| tab_id),
        visible_panes: active_tab.into_iter().collect(),
        pane_divider_width: config.panes.divider_width,
        inactive_pane_dim: config.panes.inactive_dim,
        cell_width,
        cell_height,
        gutter_width: if config.gutter {
            compute_gutter_width(cell_width)
        } else {
            0
        },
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
            tabs,
            splits,
            active_tab_id: view_id,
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
        transferring_tab: active_tab.is_none().then_some(tab_id),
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
        },
    });
    host.update_monitor_size(true);
    host.reconcile_active_tab_grid();
    if let Some(start_terminal) = start_terminal {
        start_terminal
            .start()
            .map_err(|error| LaunchFailure::PossiblyStarted(error.to_string()))?;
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
