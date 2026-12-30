use std::collections::HashMap;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use parking_lot::Mutex;
use renderer41::compute_gutter_width;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use super::pending::PendingSurface;
#[cfg(target_os = "linux")]
use super::pending::StartupX11Watch;
use super::startup_input::StartupInput;
use crate::app_events::SpawnedSession;
use crate::app_events::WindowLifecycleEvent;
use crate::app_events::WindowProxy;
use crate::app_events::WindowSetup;
use crate::history_runtime::SharedHistoryWriter;
use crate::renderer::RenderEvent;
use crate::renderer::RenderHost;
use crate::renderer::RenderRestartSettings;
use crate::session::LaunchFailure;
use crate::window_host::InputState;
use crate::window_host::RenderRuntime;
use crate::window_host::StartupState;
use crate::window_host::WindowHost;
use crate::window_host::WindowHostInit;
use crate::window_host::WindowMetrics;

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

struct RenderThreadInit<'a> {
    prepared: WindowSetup,
    render_settings: RenderRestartSettings,
    window: Arc<Window>,
    display: winit::event_loop::OwnedDisplayHandle,
    render: &'a RenderRuntime,
    event_rx: mpsc::Receiver<RenderEvent>,
    transfer_rx: mpsc::Receiver<crate::tab_transfer::TabTransfer>,
    startup_release_rx: mpsc::Receiver<Vec<crate::tab_transfer::Tab>>,
    start_time: Instant,
    app_started: Instant,
    background: Option<crate::renderer::startup_background::StartupBackground>,
    fit_initial_fonts: bool,
}

fn spawn_render_thread(init: RenderThreadInit<'_>) -> io::Result<()> {
    let RenderThreadInit {
        prepared,
        render_settings,
        window,
        display,
        render,
        event_rx,
        transfer_rx,
        startup_release_rx,
        start_time,
        app_started,
        background,
        fit_initial_fonts,
    } = init;
    let WindowSetup {
        cwd,
        config,
        font_system,
        render_thread_handle,
        tab_id,
        view_id,
        ..
    } = prepared;
    let proxy = render.event_proxy.clone();
    let input_state = render.input_state.clone();
    let config_reload = render.config_reload.clone();
    thread::Builder::new()
        .name("renderer".into())
        .spawn(move || {
            render_thread_handle
                .set(thread::current())
                .expect("set render thread handle");
            // Teardown must complete before the event loop can exit, even
            // if this window's renderer panics or its native surface is
            // gone.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut config = Arc::unwrap_or_clone(config);
                render_settings.apply_to(&mut config);
                config.script_permissions = config41::config().script_permissions.clone();
                let mut renderer = RenderHost::new(
                    event_rx,
                    transfer_rx,
                    config_reload,
                    proxy.clone(),
                    font_system,
                    config,
                    input_state,
                    render_thread_handle,
                    view_id,
                    cwd,
                );
                renderer.set_initial_tab_id(tab_id, view_id);
                renderer.run(
                    window,
                    display,
                    startup_release_rx,
                    start_time,
                    app_started,
                    background,
                    fit_initial_fonts,
                )
            }))
            .unwrap_or(Err("render thread panicked"));
            proxy.send_lifecycle_event(WindowLifecycleEvent::RenderStopped(result));
        })
        .map(|_| ())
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
    app_started: Instant,
    #[cfg(target_os = "linux")] lock_keys: &mut super::super::lock_keys::X11LockKeys,
    event_loop: &ActiveEventLoop,
    mut surface: PendingSurface,
    mut spawned: SpawnedSession,
) -> Result<AssembledWindow, LaunchFailure> {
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
        config,
        font_system,
        render_thread_handle,
        tab_id,
        view_id,
        ..
    } = &prepared;
    let tab_id = *tab_id;
    let view_id = *view_id;
    let (cell_width, cell_height) = (font_system.cell_width(), font_system.cell_height());

    let (event_tx, event_rx) = mpsc::channel::<RenderEvent>();
    let (startup_release_tx, startup_release_rx) = mpsc::sync_channel(1);
    let (transfer_tx, transfer_rx) = mpsc::channel();
    let config_reload = Arc::new(crate::renderer::PendingConfigReload::default());
    let active_tab = session.as_ref().map(|session| session.tab.id);
    let mut splits = crate::split_state::TabSplits::default();
    let (tabs, endpoints, start_terminal) = match session {
        Some(session) => {
            if presenter.is_some() {
                session.tab.route.set_startup_redraw(Some(proxy.clone()));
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
        splits,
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
    let mut host = WindowHost::new(WindowHostInit {
        backdrop,
        window: Some(window.clone()),
        startup: StartupState {
            launch_presented: false,
            software_only: !cfg!(feature = "hardware-accelerated"),
            presenter,
            present_failures: 0,
            tabs,
            next_redraw: None,
            release_tx: Some(startup_release_tx),
            script_output: None,
            #[cfg(feature = "hardware-accelerated")]
            start_time,
            #[cfg(feature = "hardware-accelerated")]
            app_started,
        },
        endpoints,
        active_tab,
        transferring_tab: active_tab.is_none().then_some(tab_id),
        launch_environment: prepared.environment.clone(),
        launch_umask: prepared.umask,
        history_writer,
        render: RenderRuntime {
            #[cfg(feature = "hardware-accelerated")]
            frame_ready: None,
            input_state,
            event_tx,
            transfer_tx,
            thread_handle: render_thread_handle.clone(),
            event_proxy: proxy,
            config_reload,
        },
        metrics: WindowMetrics {
            monitor_pixels: None,
            window_size: window.inner_size().into(),
            initial_size,
            initial_grid: config.dimensions,
            new_tab_text: config.new_tab_text.clone(),
        },
    });
    host.update_monitor_size(true);
    if let Some(start_terminal) = start_terminal {
        start_terminal
            .start()
            .map_err(|error| LaunchFailure::PossiblyStarted(error.to_string()))?;
    }
    if crate::window_host::present_startup_frame(&mut host, &window) {
        window.request_redraw();
    }
    #[cfg(target_os = "linux")]
    if x11_watch != StartupX11Watch::Watching {
        lock_keys.watch(&window);
    }
    let focused = window.has_focus();
    spawn_render_thread(RenderThreadInit {
        prepared,
        render_settings,
        window,
        display: event_loop.owned_display_handle(),
        render: &host.render,
        event_rx,
        transfer_rx,
        startup_release_rx,
        start_time,
        app_started,
        background,
        fit_initial_fonts: initial_size.is_some(),
    })
    .map_err(|error| LaunchFailure::classify(error.to_string(), child_started))?;
    Ok(AssembledWindow {
        host,
        focus_serial,
        focused,
        input,
    })
}
