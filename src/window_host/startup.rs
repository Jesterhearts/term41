use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use winit::window::Window;

use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::WindowHost;
use crate::app::WindowLifecycleEvent;
use crate::renderer;
use crate::renderer::grid::fit_startup_tab;
use crate::renderer::tab_presentation::InteractionPresentation;
use crate::renderer::tab_presentation::PresentedTabBar;
use crate::renderer::tab_presentation::TabBarPresentation;

pub(crate) const MAX_PRESENT_FAILURES: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
enum SoftwareScene {
    Terminal(TabId),
    Background,
}

fn software_scene(host: &WindowHost) -> Option<SoftwareScene> {
    startup_displayed_tab(&host.input, &host.render)
        .map(SoftwareScene::Terminal)
        .or_else(|| {
            host.startup
                .launch_presented
                .then_some(SoftwareScene::Background)
        })
}

fn startup_displayed_tab(
    input: &InputRuntime,
    render: &RenderRuntime,
) -> Option<TabId> {
    if let Some(id) = input
        .active_tab
        .filter(|id| input.endpoints.contains_key(id))
    {
        return Some(id);
    }
    let state = render.input_state.lock();
    let retained = || {
        state
            .tab_order
            .iter()
            .copied()
            .filter(|id| input.endpoints.contains_key(id))
    };
    state
        .last_presented_tab
        .filter(|id| state.tab_order.contains(id) && input.endpoints.contains_key(id))
        .or_else(|| retained().find(|id| input.closing_tabs.contains(id)))
        .or_else(|| retained().next())
}

fn prepare_software_terminal_frame(
    snapshot: &Arc<terminal41::TermSnapshot>,
    startup_grid: Option<(u32, u32)>,
    tab: &super::InputEndpoint,
    row_pitch: impl FnOnce(&terminal41::TermSnapshot) -> f32,
    script_status: Option<(&crate::scripting::StatusText, u64)>,
) -> renderer::PreparedTerminalFrame {
    let worker_failed = tab
        .terminal_worker
        .upgrade()
        .is_some_and(|worker| worker.has_failed());
    if !snapshot.synchronized_update_active
        && startup_grid.is_some_and(|grid| grid != (snapshot.viewport_cols, snapshot.total_rows))
    {
        // No resized grid has been published yet. Pending frames can paint
        // controls even if the terminal worker has stopped publishing.
        return renderer::prepare_pending_terminal_frame(snapshot, &tab.route, worker_failed);
    }
    renderer::prepare_terminal_frame(
        snapshot,
        &tab.route,
        &tab.terminal,
        worker_failed,
        row_pitch,
        script_status,
    )
}

pub(crate) fn present_startup_frame(
    host: &mut WindowHost,
    window: &Arc<Window>,
) -> bool {
    let Some(scene) = software_scene(host) else {
        return false;
    };
    if !host.startup.launch_presented && host.startup.present_failures >= MAX_PRESENT_FAILURES {
        return false;
    }
    if host.startup.present_failures != 0
        && host
            .startup
            .next_redraw
            .is_some_and(|retry| Instant::now() < retry)
    {
        return false;
    }
    let Some(presenter) = host.startup.presenter.as_mut() else {
        return false;
    };
    let size = window.inner_size();
    if size.width == 0 || size.height == 0 {
        return false;
    }
    let tab_id = match scene {
        SoftwareScene::Terminal(tab_id) => tab_id,
        SoftwareScene::Background => {
            // A background-only paint does not count as a terminal frame.
            let delay = presenter.present_background(window).inspect_err(|error| {
                tracing::warn!("Could not clear the software surface: {error}")
            });
            if delay.is_ok() {
                let mut state = host.render.input_state.lock();
                state.last_presented_tab = None;
                state.presented_tab_bar = None;
                state.image_tooltips_possible = false;
            }
            return finish_software_presentation(&mut host.startup, window, delay);
        }
    };
    if presenter.sync_loaded_fonts() && host.startup.release_tx.is_none() {
        host.render.thread_handle.notify();
    }
    let Some(tab) = host.input.endpoints.get(&tab_id) else {
        return false;
    };

    let script = host
        .startup
        .script_output
        .as_ref()
        .filter(|output| output.tab_id == tab_id);
    let (tab_order, tab_bar) = {
        let state = host.render.input_state.lock();
        (state.tab_order.clone(), TabBarPresentation::capture(&state))
    };
    let tab_labels: Vec<_> = tab_order
        .into_iter()
        .filter_map(|id| {
            let tab = host.input.endpoints.get(&id)?;
            let mut output = tab.snapshot_output.lock();
            let snapshot = output.read();
            Some((
                id,
                snapshot.current_title.clone(),
                snapshot.activity.clone(),
            ))
        })
        .collect();
    let (tab_slots, tabs) = tab_bar.entries(
        tab_labels
            .iter()
            .map(|(id, title, activity)| (*id, title.as_deref(), activity.as_ref())),
        tab_id,
        script.and_then(|output| output.title.as_deref()),
    );
    let startup_grid = host
        .startup
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .map(|tab| fit_startup_tab(tab, presenter, size));
    let snapshot = tab.snapshot_output.lock().read().clone();
    let frame = prepare_software_terminal_frame(
        &snapshot,
        startup_grid,
        tab,
        |snap| {
            renderer41::layout::FrameLayout::snapshot_row_pitch(
                presenter.font_system().cell_height,
                !tabs.is_empty(),
                size.height,
                snap,
            )
        },
        script.and_then(|script| {
            script
                .status
                .as_ref()
                .map(|status| (status, script.generation))
        }),
    );
    let editing_tab = host.input.active_tab.filter(|active| *active == tab_id);
    let mut interaction =
        InteractionPresentation::capture(&host.render.input_state.lock(), editing_tab);
    frame.filter_interaction(&mut interaction);
    let maximized = super::window_is_expanded(window);

    let delay = presenter.present_frame(
        window,
        frame.render_input(tab_id),
        renderer::frame_chrome(
            &interaction,
            &tabs,
            host.metrics.new_tab_text.clone(),
            maximized,
        ),
        &interaction.overlays,
    );
    let success = delay.is_ok();
    frame.commit_if_presented(&tab.route, success);
    if success {
        let tab_bar = PresentedTabBar::new(
            size.width,
            presenter.font_system().cell_width,
            presenter.font_system().cell_height,
            tab_slots,
            &tabs,
        );
        if let Some(elapsed) = record_first_paint(&mut host.startup, Instant::now()) {
            tracing::info!("TTFP: {} ms", elapsed.as_millis());
        }
        {
            let mut state = host.render.input_state.lock();
            state.last_presented_tab = Some(tab_id);
            state.presented_tab_bar = Some(tab_bar);
            state.image_tooltips_possible = frame.image_tooltips_possible();
        }
        if frame.acknowledge_launch(&mut host.startup.launch_presented) {
            host.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::LaunchPresented);
        }
    }
    finish_software_presentation(&mut host.startup, window, delay)
}

// A pending terminal frame can paint before the launch is acknowledged.
// Replacing the presenter after GPU fallback must not restart the timer.
fn record_first_paint(
    startup: &mut StartupState,
    now: Instant,
) -> Option<Duration> {
    std::mem::take(&mut startup.first_paint_pending).then(|| now.duration_since(startup.start_time))
}

fn finish_software_presentation<E>(
    startup: &mut StartupState,
    window: &Arc<Window>,
    delay: Result<Option<Instant>, E>,
) -> bool {
    let success = delay.is_ok();
    startup.next_redraw = match delay {
        Ok(deadline) => {
            startup.present_failures = 0;
            deadline
        }
        Err(_) => {
            startup.present_failures = startup.present_failures.saturating_add(1);
            let failures = startup.present_failures;
            let retry = present_retry_delay(failures, startup.launch_presented);
            if retry.is_none() {
                tracing::warn!("Stopped retrying the software surface after repeated failures");
            } else if failures >= 2
                && let Some(presenter) = startup.presenter.as_mut()
                && let Err(error) = presenter.recreate_surface(window.clone())
                && failures <= MAX_PRESENT_FAILURES
            {
                tracing::warn!("Could not recreate the software surface: {error}");
            }
            retry.map(|delay| Instant::now() + delay)
        }
    };
    success
}

fn present_retry_delay(
    failures: u8,
    launch_presented: bool,
) -> Option<Duration> {
    match failures {
        1 => Some(Duration::from_millis(50)),
        2 => Some(Duration::from_millis(150)),
        _ if launch_presented => Some(Duration::from_secs(1)),
        _ => None,
    }
}

#[test]
fn established_surfaces_keep_retrying_after_the_startup_failure_limit() {
    assert_eq!(
        present_retry_delay(1, false),
        Some(Duration::from_millis(50))
    );
    assert_eq!(present_retry_delay(MAX_PRESENT_FAILURES, false), None);
    for failures in [MAX_PRESENT_FAILURES, u8::MAX] {
        assert_eq!(
            present_retry_delay(failures, true),
            Some(Duration::from_secs(1))
        );
    }
}

#[cfg(test)]
#[test]
fn first_paint_measures_each_window_launch_once() {
    let (mut host, _) = super::headless_host();
    let launch = Instant::now() + Duration::from_secs(60);
    host.startup.start_time = launch;
    let paint = launch + Duration::from_millis(12);
    assert_eq!(
        record_first_paint(&mut host.startup, paint),
        Some(Duration::from_millis(12))
    );
    assert_eq!(
        record_first_paint(&mut host.startup, paint + Duration::from_secs(1)),
        None
    );
}

#[cfg(all(test, unix))]
#[test]
fn software_draws_background_between_tabs_only_after_launch_presentation() {
    let (mut host, _) = super::headless_host();
    let tab_id = TabId(1);
    assert_eq!(software_scene(&host), None);

    let (endpoint, _pty, _reader) = super::test_pty(
        tab_id,
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    host.input.endpoints.insert(tab_id, endpoint);
    host.input.active_tab = Some(tab_id);
    assert_eq!(software_scene(&host), Some(SoftwareScene::Terminal(tab_id)));

    host.render.input_state.lock().last_presented_tab = Some(tab_id);
    host.input.endpoints.remove(&tab_id);
    host.input.pending_tab_focus = Some(1);
    assert_eq!(software_scene(&host), None);
    assert!(!host.startup.launch_presented);

    host.startup.launch_presented = true;
    assert_eq!(software_scene(&host), Some(SoftwareScene::Background));
    assert_eq!(host.input.pending_tab_focus, Some(1));
}

#[cfg(all(test, target_os = "linux", feature = "oxideav"))]
#[test]
#[ignore = "requires a Wayland compositor"]
fn software_background_only_frame_schedules_live_wallpaper_redraw() {
    use image41::background::BackgroundPlayback;
    use winit::event_loop::EventLoop;
    use winit::platform::wayland::EventLoopBuilderExtWayland;

    let event_loop = EventLoop::builder()
        .with_any_thread(true)
        .with_wayland()
        .build()
        .unwrap();
    #[allow(deprecated)]
    let window = Arc::new(
        event_loop
            .create_window(
                Window::default_attributes()
                    .with_inner_size(winit::dpi::PhysicalSize::new(128, 96)),
            )
            .unwrap(),
    );
    let mut presenter = renderer_sw41::StartupPresenter::new(
        window.clone(),
        font41::FontSystem::embedded(16.0, 1),
        window.scale_factor(),
        false,
        Instant::now(),
    )
    .unwrap();
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("image41/tests/fixtures/vp8-25fps.webm");
    let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
    let first = playback.first_frame().unwrap();
    presenter.set_startup_background(path.clone(), 1.0, playback, Some(first));
    let (mut host, _) = super::headless_host();
    host.startup.launch_presented = true;
    host.startup.presenter = Some(presenter);

    assert!(present_startup_frame(&mut host, &window));
    assert_eq!(host.startup.next_redraw, None);

    host.startup
        .presenter
        .as_mut()
        .unwrap()
        .set_background(Some((path, None)), 1.0, false);
    assert!(present_startup_frame(&mut host, &window));
    assert!(host.startup.next_redraw.is_some());
    assert!(host.render.input_state.lock().last_presented_tab.is_none());
}

#[cfg(all(test, unix))]
#[test]
fn software_can_paint_controls_while_the_resized_grid_is_unpublished() {
    let (tab, _pty, _reader) = super::test_pty(
        TabId(1),
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    let publish = || {
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut tab.terminal.lock());
        output.read().clone()
    };
    let prepare =
        |snapshot, grid| prepare_software_terminal_frame(snapshot, grid, &tab, |_| 16.0, None);
    let stale = publish();
    tab.terminal.lock().resize(40, 10);
    let mut launch_presented = false;
    for grid in [Some((40, 10)), None] {
        let pending = prepare(&stale, grid);
        assert!(!pending.acknowledge_launch(&mut launch_presented));
        assert!(!launch_presented);
        assert!(pending.mode().is_frozen());
        assert!(pending.scene.snapshot.rows.is_empty());
        assert!(pending.scene.snapshot.input_caret.is_none());
        pending.commit_if_presented(&tab.route, true);
        assert!(tab.route.presented.lock().is_none());
    }

    let resized = publish();
    let first = prepare(&resized, Some((40, 10)));
    assert!(first.acknowledge_launch(&mut launch_presented));
    assert!(launch_presented);
    assert!(!first.acknowledge_launch(&mut launch_presented));
    assert!(!first.mode().is_frozen());
    assert_eq!(first.scene.snapshot.viewport_cols, 40);
    first.commit_if_presented(&tab.route, true);

    // No worker is running. A later resize can keep painting controls over
    // the previous scene indefinitely without sampling the live terminal.
    tab.terminal.lock().resize(30, 8);
    for grid in [Some((30, 8)), None] {
        let pending = prepare(&resized, grid);
        assert!(pending.mode().is_frozen());
        assert!(Arc::ptr_eq(&pending.scene.snapshot, &first.scene.snapshot));
        assert!(Arc::ptr_eq(&pending.scene.images, &first.scene.images));
        assert_eq!(pending.scene.blink_sampled_at, first.scene.blink_sampled_at);
    }
}

#[cfg(all(test, unix))]
#[test]
fn software_presents_retained_rows_after_a_failed_worker_cannot_publish_the_new_grid() {
    use crate::renderer::test_support::fail_terminal_worker;
    use crate::renderer::test_support::test_tab_pty;

    let (tab, mut endpoint, reader) = test_tab_pty(TabId(1), "exec cat");
    let saved = {
        let mut terminal = tab.terminal.lock();
        terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal,
            b"saved\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\",
        );
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let first = prepare_software_terminal_frame(&saved, None, &endpoint, |_| 16.0, None);
    assert_eq!(first.scene.images.len(), 1);
    first.commit_if_presented(&tab.route, true);
    fail_terminal_worker(&tab.terminal_thread, &mut endpoint, reader);
    tab.terminal.lock().resize(40, 10);

    for grid in [Some((40, 10)), None] {
        let frame = prepare_software_terminal_frame(&saved, grid, &endpoint, |_| 16.0, None);
        let mut launch_presented = false;
        assert!(frame.mode().is_frozen());
        assert!(Arc::ptr_eq(&frame.scene.snapshot, &first.scene.snapshot));
        assert!(Arc::ptr_eq(&frame.scene.images, &first.scene.images));
        assert!(frame.acknowledge_launch(&mut launch_presented));

        let previous = tab.route.presented.lock().take();
        let frame = prepare_software_terminal_frame(&saved, grid, &endpoint, |_| 16.0, None);
        assert!(frame.scene.snapshot.rows.is_empty());
        let mut launch_presented = false;
        assert!(!frame.acknowledge_launch(&mut launch_presented));
        *tab.route.presented.lock() = previous;
    }
}

#[cfg(all(test, unix))]
#[test]
fn synchronized_scene_survives_failed_presentation_handoff_and_resume() {
    use renderer41::frame_state::TerminalFrameMode;

    let (tab, _pty, _reader) = super::test_pty(
        TabId(1),
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    let mut processor = terminal41::TerminalProcessor::new();
    let mut publish = |bytes: &[u8]| {
        let mut terminal = tab.terminal.lock();
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare = |snap: &Arc<terminal41::TermSnapshot>| {
        prepare_software_terminal_frame(snap, None, &tab, |_| 16.0, None)
    };
    let text =
        |frame: &renderer::PreparedTerminalFrame| frame.scene.snapshot.rows[0].cells.concat();
    let live = prepare(&publish(
        b"\x1b[2$~\x1b[1$}old status\x1b[0$}first\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\",
    ));
    assert_eq!(live.scene.images.len(), 1);
    live.commit_if_presented(&tab.route, true);

    let incoming = publish(b" ready\x1b[?2026h partial");
    let capture = prepare_software_terminal_frame(&incoming, Some((40, 10)), &tab, |_| 16.0, None);
    let mut launch_presented = false;
    assert!(capture.acknowledge_launch(&mut launch_presented));
    assert!(matches!(
        capture.mode(),
        TerminalFrameMode::Frozen { refresh_rows: true }
    ));
    assert_eq!(text(&capture).trim_end(), "first ready");
    assert_eq!(capture.scene.images.len(), 1);
    capture.commit_if_presented(&tab.route, false);
    assert!(Arc::ptr_eq(
        &tab.route.presented.lock().as_ref().unwrap().snapshot,
        &live.scene.snapshot,
    ));

    let retry = prepare(&incoming);
    assert!(matches!(
        retry.mode(),
        TerminalFrameMode::Frozen { refresh_rows: true }
    ));
    retry.commit_if_presented(&tab.route, true);

    // The next presenter reads the same route after the surface handoff.
    let handoff = prepare(&publish(b" output\x1b[1$}\rnew status\x1b[0$}"));
    assert!(matches!(
        handoff.mode(),
        TerminalFrameMode::Frozen {
            refresh_rows: false
        }
    ));
    assert_eq!(text(&handoff).trim_end(), "first ready");
    assert_eq!(
        handoff
            .scene
            .snapshot
            .rows
            .last()
            .unwrap()
            .cells
            .concat()
            .trim_end(),
        "new status",
    );
    assert!(Arc::ptr_eq(&retry.scene.images, &handoff.scene.images));
    assert_eq!(handoff.scene.blink_sampled_at, retry.scene.blink_sampled_at);
    assert_eq!(
        handoff.scene.snapshot.input_caret,
        retry.scene.snapshot.input_caret
    );

    let resumed = prepare(&publish(b"\x1b[?2026l"));
    assert!(matches!(resumed.mode(), TerminalFrameMode::Live));
    assert_eq!(text(&resumed).trim_end(), "first ready partial output");
    assert_ne!(
        resumed.scene.snapshot.input_caret,
        handoff.scene.snapshot.input_caret
    );
    resumed.commit_if_presented(&tab.route, true);
    assert!(Arc::ptr_eq(
        &tab.route.presented.lock().as_ref().unwrap().snapshot,
        &resumed.scene.snapshot,
    ));
}

#[cfg(all(test, unix))]
#[test]
fn recording_close_can_draw_while_new_tab_input_is_pending() {
    use winit::event::Ime;
    use winit::event::WindowEvent;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::renderer::RenderEvent;
    use crate::window_host::RecordingPopupState;
    use crate::window_host::RecordingStart;
    use crate::window_host::WindowMessage;
    use crate::window_host::active_input_target;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;

    let (mut host, _) = headless_host();
    let (render_tx, render_rx) = std::sync::mpsc::channel();
    host.render.event_tx = render_tx;
    let earlier = TabId(1);
    let recording = TabId(2);
    let terminal = || terminal41::test_support::TestTerm::new_80x24().inner;
    let (earlier_endpoint, _earlier_pty, _earlier_reader) =
        test_pty(earlier, terminal(), "exec cat");
    let (mut endpoint, _pty, _reader) = test_pty(recording, terminal(), "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    host.input.endpoints.insert(earlier, earlier_endpoint);
    host.input.endpoints.insert(recording, endpoint);
    let displayed_tab = |host: &WindowHost| startup_displayed_tab(&host.input, &host.render);
    {
        let mut state = host.render.input_state.lock();
        state.tab_count = 2;
        state.tab_order = vec![earlier, recording];
        state.last_presented_tab = Some(earlier);
        state.cell_width = 8;
        state.cell_height = 16;
    }
    super::activate_input_tab(&mut host, Some(recording));
    assert_eq!(displayed_tab(&host), Some(recording));
    host.render.input_state.lock().last_presented_tab = Some(recording);
    super::events::queue_input_tab(&mut host, Default::default());
    assert!(matches!(
        render_rx.try_recv(),
        Ok(RenderEvent::SpawnNewTab(..))
    ));
    assert!(host.input.closing_tabs.is_empty());
    assert_eq!(displayed_tab(&host), Some(recording));
    assert!(active_input_target(&mut host.input).is_none());
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    assert!(
        host.input
            .new_tab_input
            .as_ref()
            .unwrap()
            .has_queued_events()
    );

    host.handle_message(WindowMessage::FinalizeRecordingsBeforeClose {
        tabs: vec![earlier, recording],
    })
    .unwrap();
    assert_eq!(displayed_tab(&host), Some(recording));
    assert!(matches!(
        host.render.input_state.lock().overlays().dialog,
        Some(renderer41::Dialog::Recording(_))
    ));
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Enter),
    ));
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ));
    assert!(render_rx.try_recv().is_err());
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape),
    ));
    assert!(matches!(
        render_rx.try_recv(),
        Ok(RenderEvent::CancelWindowClose)
    ));
    assert!(active_input_target(&mut host.input).is_none());

    host.render.input_state.lock().tab_order = vec![earlier];
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.render.input_state.lock().tab_order = vec![earlier, recording];
    host.handle_message(WindowMessage::RemoveInputEndpoint(recording))
        .unwrap();
    assert_eq!(displayed_tab(&host), Some(earlier));
    assert!(active_input_target(&mut host.input).is_none());
    let focus_request = host.input.pending_tab_focus.unwrap();
    host.handle_message(WindowMessage::SetActiveInputTab {
        tab_id: Some(earlier),
        focus_request: Some(focus_request),
    })
    .unwrap();
    assert_eq!(host.input.active_tab, Some(earlier));
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.handle_message(WindowMessage::RemoveInputEndpoint(earlier))
        .unwrap();
    assert_eq!(displayed_tab(&host), None);
}

pub(crate) fn request_due_startup_redraw(
    startup: &mut StartupState,
    window: Option<&Arc<Window>>,
) {
    if startup.presenter.is_none() {
        return;
    }
    let Some(when) = startup.next_redraw else {
        return;
    };
    if Instant::now() < when {
        return;
    }
    startup.next_redraw = None;
    if let Some(window) = window {
        window.request_redraw();
    }
}
