use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "hardware-accelerated")]
use config41::Config;
#[cfg(feature = "hardware-accelerated")]
use font41::FontSystem;
#[cfg(feature = "hardware-accelerated")]
use renderer_sw41::StartupPresenter;
use renderer41::frame_state::SplitFrame;
use view41::ViewRect;
use winit::window::Window;

use super::InputRuntime;
use super::SharedPresentation;
use super::StartupState;
use super::ViewId;
use super::WindowHost;
#[cfg(all(test, unix))]
use crate::renderer::frame_prep::FrameRowPitch;
use crate::renderer::frame_prep::PaneFrameSource;
#[cfg(all(test, unix))]
use crate::renderer::frame_prep::PreparedTerminalFrame;
use crate::renderer::frame_prep::WindowFrameSource;
use crate::renderer::frame_prep::collect_window_snapshots;
use crate::renderer::frame_prep::commit_window_frame;
#[cfg(all(test, unix))]
use crate::renderer::frame_prep::prepare_terminal_frame;
use crate::renderer::frame_prep::prepare_window_frame;
use crate::split_state::layout_constraints;

pub(crate) const MAX_PRESENT_FAILURES: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
enum SoftwareScene {
    Terminal(ViewId),
    Background,
}

fn software_scene(
    input: &InputRuntime,
    splits: &crate::split_state::TabSplits,
    launch_presented: bool,
    state: &SharedPresentation,
) -> Option<SoftwareScene> {
    startup_displayed_tab(input, splits, state)
        .map(SoftwareScene::Terminal)
        .or_else(|| launch_presented.then_some(SoftwareScene::Background))
}

fn startup_displayed_tab(
    input: &InputRuntime,
    splits: &crate::split_state::TabSplits,
    state: &SharedPresentation,
) -> Option<ViewId> {
    if let Some(id) = input
        .active_tab
        .filter(|id| input.endpoints.contains_key(id))
    {
        return Some(id);
    }
    let retained_ids: Vec<ViewId> = splits
        .tabs()
        .iter()
        .map(crate::split_state::SplitTab::focused_pane)
        .filter(|id| input.endpoints.contains_key(id))
        .collect();
    state
        .last_presented_tab
        .filter(|id| splits.contains_pane(*id) && input.endpoints.contains_key(id))
        .or_else(|| {
            retained_ids
                .iter()
                .copied()
                .find(|id| input.closing_tabs.contains(id))
        })
        .or_else(|| retained_ids.first().copied())
}

fn software_frame_source(
    tab_id: ViewId,
    presentation_owner: crate::session::PresenterId,
    tab: &super::InputEndpoint,
) -> WindowFrameSource<'_> {
    WindowFrameSource {
        id: tab_id,
        presentation_owner,
        route: &tab.route,
        terminal: &tab.terminal,
        worker_failed: tab
            .terminal_worker
            .upgrade()
            .is_some_and(|worker| worker.has_failed()),
    }
}

#[cfg(all(test, unix))]
fn prepare_software_terminal_frame(
    snapshot: &Arc<terminal41::TermSnapshot>,
    tab: &super::InputEndpoint,
) -> PreparedTerminalFrame {
    let source = software_frame_source(ViewId(0), crate::session::PresenterId::next(), tab);
    prepare_terminal_frame(
        snapshot,
        source.route,
        source.terminal,
        source.worker_failed,
        FrameRowPitch::Fixed(16.0),
        None,
    )
}

pub(crate) fn present_startup_frame(
    host: &mut WindowHost,
    window: &Arc<Window>,
) -> bool {
    if host.session.should_exit {
        return false;
    }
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
    let scene = {
        let state = host.render.input_state.lock();
        let Some(scene) = software_scene(
            &host.input,
            &host.session.splits,
            host.startup.launch_presented,
            &state,
        ) else {
            return false;
        };
        scene
    };
    let pane_divider_width = host.session.config.panes.divider_width;
    let inactive_pane_dim = host.session.config.panes.inactive_dim;
    let tab_id = match scene {
        SoftwareScene::Terminal(tab_id) => tab_id,
        SoftwareScene::Background => {
            // A background-only paint does not count as a terminal frame.
            let delay = presenter.present_background(window).inspect_err(|error| {
                tracing::warn!("Could not clear the software surface: {error}")
            });
            if delay.is_ok() {
                host.render.input_state.lock().clear_terminal_presentation();
            }
            return finish_software_presentation(&mut host.startup, window, delay);
        }
    };
    // Keep the software presenter on its current font fork until
    // WindowSession installs loaded fonts and updates the layout, so startup
    // painting and PTY/input coordinates stay on the same font metrics.
    let Some(tab) = host.input.endpoints.get(&tab_id) else {
        return false;
    };

    let script = host
        .session
        .script_presentation
        .display_for_tab(tab_id)
        .cloned();
    let fonts = presenter.painter().fonts();
    let cell = (fonts.cell_width(), fonts.cell_height());
    let gutter_width = if presenter.painter().gutter_enabled() {
        renderer41::compute_gutter_width(cell.0)
    } else {
        0
    };
    let tab_bar_h = renderer41::layout::tab_bar_height(cell.1);
    let content_rect = ViewRect::new(
        0,
        tab_bar_h,
        size.width,
        size.height.saturating_sub(tab_bar_h),
    );
    let split_layout = host.session.splits.layout_for_pane(
        tab_id,
        content_rect,
        layout_constraints(cell.0, cell.1, gutter_width, pane_divider_width),
    );
    let snapshot_ids: Vec<ViewId> = if host.session.splits.tab_count() > 0 {
        host.session
            .splits
            .tabs()
            .iter()
            .flat_map(crate::split_state::SplitTab::panes)
            .collect()
    } else {
        vec![tab_id]
    };
    let snapshots = collect_window_snapshots(
        snapshot_ids.into_iter().filter_map(|id| {
            let endpoint = host.input.endpoints.get(&id)?;
            Some((id, endpoint.snapshot_output.as_ref()))
        }),
        tab_id,
        &tab.snapshot_output,
    );
    let editing_tab = host.input.active_tab.filter(|active| *active == tab_id);
    let script_status = script.as_ref().and_then(|output| {
        output
            .status
            .as_ref()
            .map(|status| (status, output.generation))
    });

    let pane_sources: Vec<_> = split_layout
        .panes
        .iter()
        .filter_map(|slot| {
            let pane_id = slot.view_id;
            let endpoint = host.input.endpoints.get(&pane_id)?;
            let presentation_owner = host
                .session
                .tabs
                .iter()
                .find(|tab| tab.id == pane_id)?
                .presentation_owner;
            Some(PaneFrameSource {
                source: software_frame_source(pane_id, presentation_owner, endpoint),
                output: &endpoint.snapshot_output,
                rect: slot.rect,
            })
        })
        .collect();
    let view_metrics = view41::ViewMetrics {
        cell_width: cell.0,
        cell_height: cell.1,
        gutter_width,
    };
    let frame = prepare_window_frame(
        tab_id,
        &pane_sources,
        &split_layout.dividers,
        snapshots,
        view_metrics,
        editing_tab,
        script_status,
        &host.render.input_state,
        Some(presenter.painter_mut().fonts_mut()),
    );
    let (tab_bar, tabs) = frame.tabs(
        &host.session.splits,
        script.as_ref().and_then(|output| output.title.as_deref()),
        size.width,
        cell,
    );
    let chrome = frame.chrome(
        &tabs,
        host.session.config.new_tab_text.clone(),
        super::window_is_expanded(window),
        window.has_focus(),
    );
    let pane_frames = frame.pane_frames();
    let split = SplitFrame {
        panes: &pane_frames,
        dividers: &frame.dividers,
        inactive_dim: inactive_pane_dim,
    };
    let delay = presenter.present_split_frame(window, split, chrome, &frame.interaction.overlays);
    let mut launch_presented = host.startup.launch_presented;
    commit_window_frame(
        frame.into_pending(tab_bar),
        delay.is_ok(),
        &host.render.input_state,
        &mut launch_presented,
        &host.render.event_proxy,
    );
    if !host.startup.launch_presented && launch_presented {
        host.mark_launch_presented();
    }
    finish_software_presentation(&mut host.startup, window, delay)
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

pub(crate) fn request_due_startup_redraw(
    startup: &mut StartupState,
    window: Option<&Arc<Window>>,
    now: Instant,
) {
    if startup.presenter.is_none() {
        return;
    }
    let Some(when) = startup.next_redraw else {
        return;
    };
    if now < when {
        return;
    }
    startup.next_redraw = None;
    if let Some(window) = window {
        window.request_redraw();
    }
}

#[cfg(feature = "hardware-accelerated")]
impl WindowHost {
    pub(crate) fn start_presenting(
        &mut self,
        window: &Arc<Window>,
        fonts: FontSystem,
        config: &Config,
    ) {
        let scale_factor = config
            .dpi_scale
            .map(f64::from)
            .unwrap_or_else(|| window.scale_factor());
        self.startup.presenter = StartupPresenter::with_opacity(
            window.clone(),
            fonts,
            scale_factor,
            config.gutter,
            self.backdrop.opacity(),
            config.palette.bg,
            self.startup.app_started,
        );
        self.startup.present_failures = 0;
        if present_startup_frame(self, window) {
            window.request_redraw();
        }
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

#[cfg(all(test, unix))]
#[test]
fn software_draws_background_between_tabs_only_after_launch_presentation() {
    let (mut host, _) = super::headless_host();
    host.startup.launch_presented = false;
    let tab_id = ViewId(1);
    assert_eq!(
        software_scene(
            &host.input,
            &host.session.splits,
            host.startup.launch_presented,
            &host.render.input_state.lock()
        ),
        None
    );

    let (endpoint, _pty, _reader) = super::test_pty(
        tab_id,
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    host.input.endpoints.insert(tab_id, endpoint);
    host.input.active_tab = Some(tab_id);
    assert_eq!(
        software_scene(
            &host.input,
            &host.session.splits,
            host.startup.launch_presented,
            &host.render.input_state.lock()
        ),
        Some(SoftwareScene::Terminal(tab_id))
    );

    host.render.input_state.lock().last_presented_tab = Some(tab_id);
    host.input.endpoints.remove(&tab_id);
    host.input.pending_tab_focus = Some(1);
    assert_eq!(
        software_scene(
            &host.input,
            &host.session.splits,
            host.startup.launch_presented,
            &host.render.input_state.lock()
        ),
        None
    );
    assert!(!host.startup.launch_presented);

    host.startup.launch_presented = true;
    assert_eq!(
        software_scene(
            &host.input,
            &host.session.splits,
            host.startup.launch_presented,
            &host.render.input_state.lock()
        ),
        Some(SoftwareScene::Background)
    );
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
    presenter
        .painter_mut()
        .set_startup_background(path.clone(), 1.0, playback, Some(first));
    let (mut host, _) = super::headless_host();
    host.startup.launch_presented = true;
    host.startup.presenter = Some(presenter);

    assert!(present_startup_frame(&mut host, &window));
    assert_eq!(host.startup.next_redraw, None);

    host.startup
        .presenter
        .as_mut()
        .unwrap()
        .painter_mut()
        .set_background(Some((path, None)), 1.0, false);
    assert!(present_startup_frame(&mut host, &window));
    assert!(host.startup.next_redraw.is_some());
    assert!(host.render.input_state.lock().last_presented_tab.is_none());
}

#[cfg(all(test, unix))]
#[test]
fn software_can_paint_controls_while_the_resized_grid_is_unpublished() {
    let (tab, _pty, _reader) = super::test_pty(
        ViewId(1),
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    let publish = || {
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut tab.terminal.lock());
        output.read().clone()
    };
    let prepare = |snapshot| prepare_software_terminal_frame(snapshot, &tab);
    let stale = publish();
    tab.terminal.lock().resize(40, 10);
    let mut launch_presented = false;
    let pending = prepare(&stale);
    assert!(!pending.acknowledge_launch(&mut launch_presented));
    assert!(!launch_presented);
    assert!(pending.mode().is_frozen());
    assert!(pending.scene.snapshot.rows.is_empty());
    assert!(pending.scene.snapshot.input_caret.is_none());
    pending.commit_if_presented(&tab.route, true);
    assert!(tab.route.presented_scene().is_none());

    let resized = publish();
    let first = prepare(&resized);
    assert!(first.acknowledge_launch(&mut launch_presented));
    assert!(launch_presented);
    assert!(!first.acknowledge_launch(&mut launch_presented));
    assert!(!first.mode().is_frozen());
    assert_eq!(first.scene.snapshot.viewport_cols, 40);
    first.commit_if_presented(&tab.route, true);

    // No worker is running. A later resize can keep painting controls over
    // the previous scene indefinitely without sampling the live terminal.
    tab.terminal.lock().resize(30, 8);
    let pending = prepare(&resized);
    assert!(pending.mode().is_frozen());
    assert!(Arc::ptr_eq(&pending.scene.snapshot, &first.scene.snapshot));
    assert!(Arc::ptr_eq(&pending.scene.images, &first.scene.images));
    assert_eq!(pending.scene.blink_sampled_at, first.scene.blink_sampled_at);
}

#[cfg(all(test, unix))]
#[test]
fn software_presents_retained_rows_after_a_failed_worker_cannot_publish_the_new_grid() {
    use crate::renderer::test_support::fail_terminal_worker;
    use crate::renderer::test_support::test_tab_pty;

    let (tab, mut endpoint, reader) = test_tab_pty(ViewId(1), "exec cat");
    let saved = {
        let mut terminal = tab.terminal.lock();
        terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal,
            b"saved\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\",
        );
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let first = prepare_software_terminal_frame(&saved, &endpoint);
    assert_eq!(first.scene.images.len(), 1);
    first.commit_if_presented(&tab.route, true);
    fail_terminal_worker(&tab.terminal_thread, &mut endpoint, reader);
    tab.terminal.lock().resize(40, 10);

    let frame = prepare_software_terminal_frame(&saved, &endpoint);
    let mut launch_presented = false;
    assert!(frame.mode().is_frozen());
    assert!(Arc::ptr_eq(&frame.scene.snapshot, &first.scene.snapshot));
    assert!(Arc::ptr_eq(&frame.scene.images, &first.scene.images));
    assert!(frame.acknowledge_launch(&mut launch_presented));

    let previous = tab.route.take_presented_scene();
    let frame = prepare_software_terminal_frame(&saved, &endpoint);
    assert!(frame.scene.snapshot.rows.is_empty());
    let mut launch_presented = false;
    assert!(!frame.acknowledge_launch(&mut launch_presented));
    if let Some(scene) = previous {
        tab.route.commit_presentation(scene);
    }
}

#[cfg(all(test, unix))]
#[test]
fn synchronized_scene_survives_failed_presentation_handoff_and_resume() {
    use renderer41::frame_state::TerminalFrameMode;

    let (tab, _pty, _reader) = super::test_pty(
        ViewId(1),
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
    let prepare =
        |snap: &Arc<terminal41::TermSnapshot>| prepare_software_terminal_frame(snap, &tab);
    let text = |frame: &PreparedTerminalFrame| frame.scene.snapshot.rows[0].cells.concat();
    let live = prepare(&publish(
        b"\x1b[2$~\x1b[1$}old status\x1b[0$}first\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\",
    ));
    assert_eq!(live.scene.images.len(), 1);
    live.commit_if_presented(&tab.route, true);

    let incoming = publish(b" ready\x1b[?2026h partial");
    let capture = prepare_software_terminal_frame(&incoming, &tab);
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
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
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
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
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

    use crate::window_host::RecordingStart;
    use crate::window_host::TabId;
    use crate::window_host::headless_host;
    use crate::window_host::recording::RecordingModalState;
    use crate::window_host::test_pty;

    let (mut host, _) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    let earlier_tab = TabId(10);
    let recording_tab = TabId(20);
    let earlier = ViewId(1);
    let recording = ViewId(2);
    let terminal = || terminal41::test_support::TestTerm::new_80x24().inner;
    let (earlier_endpoint, _earlier_pty, _earlier_reader) =
        test_pty(earlier, terminal(), "exec cat");
    let (mut endpoint, _pty, _reader) = test_pty(recording, terminal(), "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    host.input.endpoints.insert(earlier, earlier_endpoint);
    host.input.endpoints.insert(recording, endpoint);
    let displayed_tab = |host: &WindowHost| {
        startup_displayed_tab(
            &host.input,
            &host.session.splits,
            &host.render.input_state.lock(),
        )
    };
    host.session
        .splits
        .add_single_tab(earlier_tab, earlier, None);
    host.session
        .splits
        .add_single_tab(recording_tab, recording, None);
    host.set_test_cell_metrics(8, 16, 0);
    host.render.input_state.lock().last_presented_tab = Some(earlier);
    crate::window_host::events::activate_input_tab(&mut host, Some(recording));
    assert_eq!(displayed_tab(&host), Some(recording));
    host.render.input_state.lock().last_presented_tab = Some(recording);
    super::events::queue_input_tab(
        &mut host,
        Default::default(),
        crate::window_host::NewTabPlacement::End,
    );
    assert!(host.session.tab_launches.take_queued_launch().is_some());
    assert!(host.input.closing_tabs.is_empty());
    assert_eq!(displayed_tab(&host), Some(recording));
    assert!(host.input.active_endpoint().is_none());
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    assert!(
        host.input
            .new_tab_input
            .as_ref()
            .unwrap()
            .has_queued_events()
    );

    host.session.close.set_waiting_for_recordings_for_test(true);
    super::recording::finalize_recordings_before_close(&mut host, vec![earlier, recording]);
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
        host.modals.recording,
        RecordingModalState::PendingClose(_)
    ));
    assert!(!host.session.should_exit);
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape),
    ));
    assert!(!host.session.close.recordings_pending());
    assert!(host.input.active_endpoint().is_none());

    host.session.splits.remove_pane(recording);
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.session
        .splits
        .add_single_tab(recording_tab, recording, None);
    host.take_input_endpoint(recording, Some(recording_tab));
    assert_eq!(displayed_tab(&host), Some(earlier));
    assert!(host.input.active_endpoint().is_none());
    let focus_request = host.input.pending_tab_focus.unwrap();
    let _ = host.finish_tab_focus(focus_request, Some(earlier));
    assert_eq!(host.input.active_tab, Some(earlier));
    assert_eq!(displayed_tab(&host), Some(earlier));
    host.take_input_endpoint(earlier, None);
    assert_eq!(displayed_tab(&host), None);
}
