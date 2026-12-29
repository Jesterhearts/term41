use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use config41::Config;
use renderer_hw41::AcquiredFrame;
use renderer_hw41::PreparedRenderer;
use renderer_hw41::PresentedScene;
use renderer_hw41::Renderer;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::terminal_cursor_blinks;
use terminal41::VisibleImage;
use view41::ViewRect;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

use super::FrameTarget;
use super::RenderHost;
use super::SessionState;
use super::apply_render_updates;
use super::frame_prep::FrameRowPitch;
#[cfg(all(test, unix))]
use super::frame_prep::PendingPaneFrame;
use super::frame_prep::PendingWindowFrame;
use super::frame_prep::SplitPaneSource;
use super::frame_prep::WindowFrameSource;
use super::frame_prep::collect_window_snapshots;
use super::frame_prep::commit_window_frame;
use super::frame_prep::empty_window_snapshot;
use super::frame_prep::prepare_split_window_frame;
#[cfg(all(test, unix))]
use super::frame_prep::prepare_terminal_frame;
use super::frame_prep::prepare_window_frame;
use super::pasted_background::ResolvedBackground;
use super::pasted_background::effective_background;
use super::run_session_tick;
use super::startup_background;
#[cfg(all(test, unix))]
use super::tab_presentation::PresentedTabBar;
#[cfg(all(test, unix))]
use super::test_support;
use super::wait_for_work;
use crate::app_events::WindowProxy;
use crate::tab_transfer::Tab;
use crate::window_host::SoftwareRendererUpdate;
#[cfg(feature = "hardware-accelerated")]
use crate::window_host::SurfaceMessage;
use crate::window_host::ViewId;
use crate::window_host::WindowMessage;
#[cfg(all(test, unix))]
use crate::window_host::headless_host;

#[derive(Default)]
pub(super) struct HardwareDriver {
    pub(super) renderer: Option<Renderer>,
    pending_tab: Option<PendingWindowFrame>,
    pub(super) last_rendered_tab_id: Option<ViewId>,
    last_rendered_is_split: bool,
    // Whether the last presented scene freezes focused terminal contents.
    pub(super) terminal_area_suspended: bool,
    all_panes_suspended: bool,
    tab_spark_visible: bool,
    last_visible_images: Arc<[VisibleImage]>,
    ime_cursor: renderer_sw41::ImeCursorTracker,
    launch_presented: bool,
}

const FRAME_DURATION: Duration = Duration::from_millis(1000 / 60);

fn acquire_with_background(renderer: &mut Renderer) -> Option<(AcquiredFrame, Duration)> {
    // Overlap swapchain acquisition with wallpaper upload and composition.
    let acquired = renderer.acquire_frame()?;
    let start =
        tracing::enabled!(target: "term41_pacing", tracing::Level::TRACE).then(Instant::now);
    tracing::trace_span!(target: "term41_render", "advance_background")
        .in_scope(|| renderer.advance_background_frame());
    Some((acquired, start.map_or(Duration::ZERO, |at| at.elapsed())))
}

static GPU_PREPARATION_WORKERS: runtime41::BoundedSlots = runtime41::BoundedSlots::new(8);

struct GpuPreparationWorker {
    slot: Option<runtime41::SlotPermit<'static>>,
    waiter: Thread,
}

impl Drop for GpuPreparationWorker {
    fn drop(&mut self) {
        drop(self.slot.take());
        self.waiter.unpark();
    }
}

fn start_gpu_preparation<T: Send + 'static>(
    prepare: impl FnOnce() -> Option<T> + Send + 'static
) -> std::io::Result<mpsc::Receiver<Option<T>>> {
    let slot = GPU_PREPARATION_WORKERS
        .try_acquire()
        .ok_or_else(|| std::io::Error::other("too many GPU preparations are still running"))?;
    let worker = GpuPreparationWorker {
        slot: Some(slot),
        waiter: std::thread::current(),
    };
    let (finished, result) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("gpu-prepare".into())
        .spawn(move || {
            let _worker = worker;
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(prepare)).unwrap_or(None);
            let _ = finished.send(result);
        })?;
    Ok(result)
}

impl RenderHost {
    pub(super) fn run_hardware_loop(
        &mut self,
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        startup_release_rx: mpsc::Receiver<Vec<Tab>>,
        start_time: Instant,
        app_started: Instant,
        background: Option<startup_background::StartupBackground>,
    ) -> Result<(), &'static str> {
        let power_preference = self.session.config.power_preference;
        let prepared = self.prepare_gpu(&startup_release_rx, move || {
            tracing::debug_span!("prepare_renderer")
                .in_scope(|| Renderer::prepare(display, power_preference))
        });
        if self.session.should_exit {
            return Ok(());
        }
        let Some(prepared) = prepared else {
            drop(background);
            error!("gpu: initialization failed; continuing with software rendering");
            if !self.session.config.shaders.is_empty() {
                warn!(
                    "shaders require hardware acceleration; ignoring configured shaders in \
                     software rendering"
                );
            }
            self.session
                .proxy
                .send_event(WindowMessage::Software(SoftwareRendererUpdate::Use));
            self.run_software_frames();
            return Ok(());
        };

        let (renderer, generation) = match HardwareDriver::initialize(
            prepared,
            &window,
            &self.session.config,
            &self.session.proxy,
            &self.session.render_thread_handle,
            app_started,
            background,
        ) {
            Ok(initialized) => initialized,
            Err(HardwareStartupFailure::WindowClosed) => return Ok(()),
            #[cfg(target_os = "macos")]
            Err(HardwareStartupFailure::KeepSoftware) => {
                self.session
                    .proxy
                    .send_event(WindowMessage::Software(SoftwareRendererUpdate::Use));
                self.run_software_frames();
                return Ok(());
            }
            Err(HardwareStartupFailure::RestoreSoftware) => {
                self.restore_software_renderer();
                return Ok(());
            }
        };
        self.software.background_load = None;
        self.hardware.renderer = Some(renderer);
        self.session.pasted_background_generation = generation;
        if !self
            .hardware
            .run_frames(&mut self.session, &window, start_time)
        {
            self.restore_software_renderer();
        }
        Ok(())
    }

    fn restore_software_renderer(&mut self) {
        warn!("GPU surface or device unavailable; continuing with software rendering");
        if !self.session.config.shaders.is_empty() {
            warn!(
                "shaders require hardware acceleration; ignoring configured shaders in software \
                 rendering"
            );
        }
        self.hardware.renderer = None;
        self.hardware.last_visible_images = Arc::new([]);
        self.session
            .proxy
            .send_event(WindowMessage::Software(SoftwareRendererUpdate::Restore(
                Box::new(self.session.font_system.fork()),
            )));
        self.run_software_frames();
    }

    pub(super) fn prepare_gpu<T: Send + 'static>(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
        prepare: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let preparation = start_gpu_preparation(prepare);
        self.session
            .proxy
            .send_event(WindowMessage::Surface(SurfaceMessage::TakeStartupTabs));
        let Ok(tabs) = startup_release_rx.recv() else {
            self.session.should_exit = true;
            return None;
        };
        self.session.accept_startup_tabs(tabs);
        self.session.send_software_layout();
        let preparation = preparation
            .inspect_err(|error| warn!("gpu: cannot start initialization: {error}"))
            .ok()?;
        while self.software_tick() {
            if !self.session.close.blocks_gpu_startup() {
                match preparation.try_recv() {
                    Ok(result) => return result,
                    Err(mpsc::TryRecvError::Disconnected) => return None,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            wait_for_work(&self.session, self.software.background_wait());
        }
        None
    }
}

enum HardwareStartupFailure {
    WindowClosed,
    #[cfg(target_os = "macos")]
    KeepSoftware,
    RestoreSoftware,
}

impl HardwareDriver {
    fn initialize(
        prepared: PreparedRenderer,
        window: &Arc<Window>,
        config: &Config,
        proxy: &WindowProxy,
        wake: &term41::RenderWake,
        app_started: Instant,
        background: Option<startup_background::StartupBackground>,
    ) -> Result<(Renderer, Option<u64>), HardwareStartupFailure> {
        prepared.subscribe_device_loss(wake.thread_handle());
        #[cfg(target_os = "macos")]
        let surface = {
            let (reply, result) = mpsc::sync_channel(1);
            proxy.send_event(WindowMessage::Surface(SurfaceMessage::PrepareStartup {
                factory: prepared.surface_factory(),
                reply,
            }));
            result
                .recv()
                .map_err(|_| HardwareStartupFailure::WindowClosed)?
                .ok_or(HardwareStartupFailure::KeepSoftware)?
        };
        let wallpaper = effective_background(config);
        if let ResolvedBackground::Pasted { path, .. } = &wallpaper
            && config.background_image.is_some()
        {
            info!(
                "background: pasted image at {} overrides config background_image; clear it via \
                 Ctrl+Shift+Backspace to revert",
                path.display()
            );
        }
        let (reply, released) = mpsc::sync_channel(1);
        proxy.send_event(WindowMessage::Surface(SurfaceMessage::ReleaseStartup {
            reply,
        }));
        released
            .recv()
            .map_err(|_| HardwareStartupFailure::WindowClosed)?;
        let mut renderer = tracing::debug_span!("create_renderer")
            .in_scope(|| {
                #[cfg(not(target_os = "macos"))]
                let surface = prepared.surface_factory().create(window.clone())?;
                Renderer::from_prepared(
                    prepared,
                    surface,
                    window.inner_size(),
                    config.opacity,
                    config.gutter,
                    config.vsync,
                    app_started,
                )
            })
            .ok_or(HardwareStartupFailure::RestoreSoftware)?;
        let (path, generation) = wallpaper.into_path_and_generation();
        if let Some(background) =
            background.filter(|bg| bg.matches(path.as_deref()) && bg.playback.is_usable())
        {
            renderer.set_startup_background(
                background.path,
                config.background_opacity,
                background.playback,
                background.preview,
            );
        } else {
            renderer.set_background(path.as_deref(), config.background_opacity);
        }
        let shader_warnings = renderer.set_shaders(&config.shaders);
        if let Some(first) = shader_warnings.first() {
            proxy.send_event(WindowMessage::ShowToast(format!("Shader error: {first}")));
        }
        Ok((renderer, generation))
    }

    fn run_frames(
        &mut self,
        session: &mut SessionState,
        window: &Window,
        start_time: Instant,
    ) -> bool {
        let frame_ready = Arc::new(AtomicBool::new(false));
        let mut frames = 0u64;
        let mut first_frame = true;
        let mut deferred_snapshot = false;
        let mut last_frame_time = Instant::now();
        loop {
            if !first_frame {
                let mut wait = self.next_render_wait(session, last_frame_time.elapsed());
                if session.render_thread_handle.redraw_requested()
                    || (self
                        .renderer
                        .as_ref()
                        .is_some_and(Renderer::presentation_ready)
                        && (!session.tabs.is_empty() || self.can_present_empty_window(session)))
                {
                    wait = Some(Duration::ZERO);
                }
                wait_for_work(session, wait);
                if self
                    .renderer
                    .as_mut()
                    .is_some_and(Renderer::take_frame_wait)
                    && !self.wait_for_redraw(session, &frame_ready)
                {
                    break;
                }
            }
            let start = Instant::now();
            first_frame = false;
            let request = session.render_thread_handle.take_request();
            let fonts_changed = session.sync_loaded_font_metrics();
            apply_render_updates(session, &mut FrameTarget::Hardware(self));
            let font_fit_expired = session.initial_font_fit_expired();
            if !fonts_changed
                && !font_fit_expired
                && let Some(ready) = self.pending_surface_ready(session, last_frame_time.elapsed())
            {
                match pending_frame_action(request, deferred_snapshot, ready) {
                    PendingFrameAction::Wait => {
                        // present_pending polls acquisition and registers this
                        // thread before leaving a frame pending. That wake must
                        // read the latest snapshot even if output has stopped.
                        deferred_snapshot = true;
                        continue;
                    }
                    PendingFrameAction::Present => {
                        self.finish_pending_frame(session, Some(window));
                        continue;
                    }
                    PendingFrameAction::Rebuild => {}
                }
            }
            let redraw = request != term41::Redraw::None || deferred_snapshot;
            deferred_snapshot = false;
            last_frame_time = start;
            let wallpaper_only = !redraw
                && !fonts_changed
                && !font_fit_expired
                && self.pending_tab.is_none()
                && !session.config_reload.is_pending()
                && !session.tab_launches.has_pending();
            self.pending_tab = None;
            if let Some(renderer) = &mut self.renderer {
                renderer.discard_pending_frame();
            }

            if !run_session_tick(session, &mut FrameTarget::Hardware(self)) {
                break;
            }
            if self
                .renderer
                .as_ref()
                .is_some_and(Renderer::lost_device_or_surface)
            {
                return false;
            }
            let _frame = tracing::trace_span!(
                target: "term41_render",
                "hardware_frame",
                thread = ?std::thread::current().id(),
                frame = frames + 1,
            )
            .entered();
            let timing = tracing::enabled!(target: "term41_pacing", tracing::Level::TRACE);
            let render_start = timing.then(Instant::now);
            let background = tracing::trace_span!(target: "term41_render", "render_frame")
                .in_scope(|| {
                    if wallpaper_only
                        && self.last_rendered_tab_id == Some(session.active_tab_id)
                        && !self.last_rendered_is_split
                        && !self.terminal_area_suspended
                        && !self.tab_spark_visible
                        && !session.render_thread_handle.redraw_requested()
                        && let Some(renderer) = self.renderer.as_mut()
                        && let Some(elapsed) = renderer.render_wallpaper()
                    {
                        return Some(elapsed);
                    }
                    self.render_frame(session, Some(window))
                })
                .unwrap_or_default();
            if let Some(render) = render_start {
                let render_time = render.elapsed().saturating_sub(background);
                tracing::trace!(
                    target: "term41_pacing",
                    session_us = (render - last_frame_time).as_micros() as u64,
                    background_us = background.as_micros() as u64,
                    render_us = render_time.as_micros() as u64,
                    "hardware iteration"
                );
            }

            frames += 1;
            if frames.is_multiple_of(100) {
                debug!(
                    "rendering at {:0.0} fps",
                    frames as f64 / start_time.elapsed().as_secs_f64()
                );
            }
        }

        true
    }

    // A covered window can wait indefinitely. Keep handling session events,
    // but leave redraw requests queued until winit releases the frame.
    pub(super) fn wait_for_redraw(
        &mut self,
        session: &mut SessionState,
        ready: &Arc<AtomicBool>,
    ) -> bool {
        ready.store(false, Ordering::Relaxed);
        session
            .proxy
            .send_event(WindowMessage::Surface(SurfaceMessage::RequestRedraw(
                ready.clone(),
            )));
        loop {
            if !run_session_tick(session, &mut FrameTarget::Hardware(self)) {
                return false;
            }
            if ready.load(Ordering::Acquire)
                || self
                    .renderer
                    .as_ref()
                    .is_some_and(Renderer::lost_device_or_surface)
            {
                return true;
            }
            wait_for_work(session, None);
        }
    }

    pub(super) fn next_render_wait(
        &self,
        session: &SessionState,
        last_frame_duration: Duration,
    ) -> Option<Duration> {
        if session.tabs.is_empty() && !self.can_present_empty_window(session) {
            return None;
        }
        let Some(renderer) = self.renderer.as_ref() else {
            return Some(Duration::ZERO);
        };
        let retry = renderer.frame_retry_wait();
        if renderer.surface_occluded() || retry.is_some() {
            return retry;
        }
        let bell = renderer.visual_bell_needs_frame();
        let shader_animates = renderer.has_animated_shaders();
        let Some(tab) = session.active_tab() else {
            // The empty window can still show wallpaper, a fading bell, or an
            // animated post-process shader.
            return animation_frame_wait(last_frame_duration, bell || shader_animates, false, None)
                .into_iter()
                .chain(renderer.background_frame_wait())
                .min();
        };
        let output = tab.snapshot_output.lock();
        let snap = output.output_buffer();
        let cursor_blinks = terminal_cursor_blinks(snap);
        let active_synchronized = snap.synchronized_update_active;
        drop(output);
        let (focused_suspended, all_suspended, spark, images) = match &self.pending_tab {
            Some(pending) => (
                pending.focused_is_frozen(),
                pending.all_panes_frozen(),
                renderer.pending_tab_spark_animates(),
                pending.live_visible_images(),
            ),
            None => (
                self.terminal_area_suspended,
                self.all_panes_suspended,
                self.tab_spark_visible,
                self.last_visible_images.clone(),
            ),
        };
        let focused_frozen = focused_suspended || active_synchronized;
        let visible_panes = session.visible_pane_ids();
        let all_frozen = if visible_panes.len() <= 1 {
            focused_frozen
        } else {
            all_suspended
                || visible_panes.iter().all(|&pane_id| {
                    session
                        .tabs
                        .iter()
                        .find(|t| t.id == pane_id)
                        .is_none_or(|pane| {
                            pane.snapshot_output
                                .lock()
                                .output_buffer()
                                .synchronized_update_active
                        })
                })
        };
        let image = images.iter().filter_map(|image| image.next_frame_in).min();
        terminal_blink_wait(
            focused_frozen,
            cursor_blinks.then(|| renderer.cursor_blink_wait()),
            None,
        )
        .into_iter()
        .chain(terminal_blink_wait(
            all_frozen,
            None,
            renderer.text_blink_wait(),
        ))
        .chain(animation_frame_wait(
            last_frame_duration,
            bell || shader_animates,
            spark,
            image,
        ))
        .chain(renderer.background_frame_wait())
        .min()
    }

    // -- Per-frame rendering ------------------------------------------------

    fn pending_surface_ready(
        &self,
        session: &SessionState,
        elapsed: Duration,
    ) -> Option<bool> {
        let renderer = self.renderer.as_ref()?;
        // A single wake can cover both an acquisition and new work. Prefer a
        // fresh scene when a deadline or an independent loader also fired.
        if !renderer.has_pending_frame()
            || renderer.loading_background()
            || renderer.lost_device_or_surface()
            || session.config_reload.is_pending()
            || session.tab_launch_wait() == Some(Duration::ZERO)
            || self.next_render_wait(session, elapsed) == Some(Duration::ZERO)
        {
            return None;
        }
        Some(renderer.presentation_ready())
    }

    fn finish_pending_frame(
        &mut self,
        session: &mut SessionState,
        window: Option<&Window>,
    ) {
        let _span = tracing::trace_span!(target: "term41_render", "present_pending").entered();
        let tab = self.pending_tab.take();
        if let Some(presented) = self
            .renderer
            .as_mut()
            .and_then(Renderer::present_pending_scene)
        {
            if let Some(tab) = tab {
                self.record_tab_presentation(session, window, tab, presented);
            } else if session.tabs.is_empty() {
                self.record_empty_presentation(session);
            }
        }
    }

    pub(super) fn can_present_empty_window(
        &self,
        session: &SessionState,
    ) -> bool {
        // A software frame may have been shown before the GPU took over.
        self.launch_presented || session.input_state.lock().last_presented_tab.is_some()
    }

    fn render_empty_window(
        &mut self,
        session: &mut SessionState,
    ) -> Option<Duration> {
        let renderer = self.renderer.as_mut()?;
        let (acquired, background) = acquire_with_background(renderer)?;
        let snapshot = empty_window_snapshot(&session.config);
        let presented = renderer.render_frame(
            acquired,
            &mut session.font_system,
            TerminalFrame {
                view_id: session.active_tab_id,
                snapshot: &snapshot,
                images: &[],
                mode: TerminalFrameMode::Live,
                blink_sampled_at: Instant::now(),
                selection: None,
                hovered_link: None,
            },
            Default::default(),
            Default::default(),
        );
        if presented.is_some() {
            self.record_empty_presentation(session);
        } else {
            self.last_rendered_tab_id = None;
        }
        Some(background)
    }

    pub(super) fn record_empty_presentation(
        &mut self,
        session: &SessionState,
    ) {
        self.terminal_area_suspended = false;
        self.all_panes_suspended = false;
        self.last_rendered_is_split = false;
        self.last_rendered_tab_id = None;
        self.last_visible_images = Arc::new([]);
        self.tab_spark_visible = false;
        self.invalidate_ime_cursor_area();
        session.input_state.lock().clear_terminal_presentation();
    }

    pub(super) fn invalidate_ime_cursor_area(&mut self) {
        self.ime_cursor.clear();
    }

    fn render_frame(
        &mut self,
        session: &mut SessionState,
        window: Option<&Window>,
    ) -> Option<Duration> {
        if session.tabs.is_empty() {
            if self.can_present_empty_window(session) {
                return self.render_empty_window(session);
            }
            return None;
        }

        let prepare = tracing::trace_span!(target: "term41_render", "prepare_scene").entered();
        let active_idx = session
            .tabs
            .iter()
            .position(|t| t.id == session.active_tab_id)
            .expect("active tab must exist");
        let active_tab_id = session.tabs[active_idx].id;
        let tab = &session.tabs[active_idx];
        let snapshots = collect_window_snapshots(
            session
                .tabs
                .iter()
                .map(|tab| (tab.id, tab.snapshot_output.as_ref())),
            active_tab_id,
            &tab.snapshot_output,
        );
        let tab_position = session.active_tab_position(active_idx);
        let script_output = session.script_presentation.sync_active_tab_script(
            active_idx,
            &session.tabs,
            tab_position,
            snapshots.active(),
            &session.proxy,
        );
        let renderer = self.renderer.as_mut()?;
        let surface_width = renderer.surface_width();
        let surface_height = renderer.surface_height();
        let cell_width = session.font_system.cell_width();
        let cell_height = session.font_system.cell_height();
        let tab_bar_h = renderer41::layout::tab_bar_height(cell_height);
        let content_rect = ViewRect::new(
            0,
            tab_bar_h,
            surface_width,
            surface_height.saturating_sub(tab_bar_h),
        );
        let split_layout = session.splits.layout_for_pane(
            active_tab_id,
            content_rect,
            session.layout_constraints(),
        );
        let script_status = script_output
            .status_text
            .as_ref()
            .map(|status| (status, session.script_presentation.status_generation()));

        if split_layout.panes.len() > 1 {
            let pane_sources: Vec<_> = split_layout
                .panes
                .iter()
                .filter_map(|slot| {
                    let pane_id = slot.view_id;
                    let pane = session.tabs.iter().find(|t| t.id == pane_id)?;
                    Some(SplitPaneSource {
                        source: WindowFrameSource {
                            id: pane.id,
                            route: &pane.route,
                            terminal: &pane.terminal,
                            worker_failed: pane.terminal_thread.has_failed(),
                            startup_grid: None,
                        },
                        output: &pane.snapshot_output,
                        rect: slot.rect,
                    })
                })
                .collect();
            let mut frame = prepare_split_window_frame(
                active_tab_id,
                &pane_sources,
                &split_layout.dividers,
                snapshots,
                cell_height,
                Some(active_tab_id),
                script_status,
                &session.input_state,
                Some(&mut session.font_system),
            );
            drop(prepare);
            let (acquired, background) = acquire_with_background(renderer)?;
            let sampled_at = Instant::now();
            for pane in &mut frame.panes {
                if !pane.terminal.mode().is_frozen() {
                    pane.terminal.scene.blink_sampled_at = sampled_at;
                }
            }
            let overlays = std::mem::take(&mut frame.interaction.overlays);
            let (tab_bar, tabs) = frame.tabs(
                &session.splits,
                script_output.title.as_deref(),
                surface_width,
                (cell_width, cell_height),
            );
            let chrome = frame.chrome(
                &tabs,
                session.config.new_tab_text.clone(),
                window.is_some_and(crate::window_host::window_is_expanded),
                window.is_none_or(Window::has_focus),
            );
            let pane_frames = frame.pane_frames();
            let split = SplitFrame {
                panes: &pane_frames,
                dividers: &frame.dividers,
                inactive_dim: session.config.panes.inactive_dim,
            };
            let presented = renderer.render_split_frame(
                acquired,
                &mut session.font_system,
                split,
                chrome,
                overlays,
            );
            let presentation = frame.into_pending(tab_bar);
            if let Some(presented) = presented {
                self.record_tab_presentation(session, window, presentation, presented);
            } else {
                self.last_rendered_tab_id = None;
                self.last_rendered_is_split = false;
                if renderer.has_pending_frame() {
                    self.pending_tab = Some(presentation);
                }
            }
            return Some(background);
        }

        let mut frame = prepare_window_frame(
            WindowFrameSource {
                id: active_tab_id,
                route: &tab.route,
                terminal: &tab.terminal,
                worker_failed: tab.terminal_thread.has_failed(),
                startup_grid: None,
            },
            snapshots,
            &tab.snapshot_output,
            FrameRowPitch::Fit {
                cell_height,
                surface_height,
            },
            Some(active_tab_id),
            script_status,
            &session.input_state,
            Some(&mut session.font_system),
        );
        drop(prepare);
        let (acquired, background) = acquire_with_background(renderer)?;

        if !frame.terminal.mode().is_frozen() {
            frame.terminal.scene.blink_sampled_at = Instant::now();
        }
        let overlays = std::mem::take(&mut frame.interaction.overlays);
        let (tab_bar, tabs) = frame.tabs(
            &session.splits,
            script_output.title.as_deref(),
            surface_width,
            (cell_width, cell_height),
        );
        let chrome = frame.chrome(
            &tabs,
            session.config.new_tab_text.clone(),
            window.is_some_and(crate::window_host::window_is_expanded),
            window.is_none_or(Window::has_focus),
        );
        let presented = renderer.render_frame(
            acquired,
            &mut session.font_system,
            frame.terminal.render_input(active_tab_id),
            chrome,
            overlays,
        );
        let presentation = frame.into_pending(tab_bar);
        if let Some(presented) = presented {
            self.record_tab_presentation(session, window, presentation, presented);
        } else {
            // The cached layer may now differ from the last presented scene.
            self.last_rendered_tab_id = None;
            self.last_rendered_is_split = false;
            if renderer.has_pending_frame() {
                self.pending_tab = Some(presentation);
            }
        }
        Some(background)
    }

    fn record_tab_presentation(
        &mut self,
        session: &SessionState,
        window: Option<&Window>,
        tab: PendingWindowFrame,
        presented: PresentedScene,
    ) {
        self.tab_spark_visible = presented.tab_spark_animates;
        self.last_rendered_is_split = tab.is_split();
        self.terminal_area_suspended = tab.focused_is_frozen();
        self.all_panes_suspended = tab.all_panes_frozen();
        self.last_rendered_tab_id = Some(tab.id);
        self.last_visible_images = tab.live_visible_images();
        commit_window_frame(
            tab,
            true,
            &session.input_state,
            &mut self.launch_presented,
            &session.proxy,
        );
        if let Some(window) = window {
            self.ime_cursor.update(window, presented.frame.ime_anchor);
        }
    }
}

fn terminal_blink_wait(
    terminal_frozen: bool,
    cursor: Option<Duration>,
    text: Option<Duration>,
) -> Option<Duration> {
    if terminal_frozen {
        return None;
    }
    cursor.into_iter().chain(text).min()
}

#[cfg(test)]
#[test]
fn an_expired_blink_deadline_does_not_wake_a_synchronized_frame() {
    let expired = Some(Duration::ZERO);
    assert_eq!(terminal_blink_wait(true, expired, expired), None);
    assert_eq!(terminal_blink_wait(false, expired, expired), expired);
}

#[derive(Debug, PartialEq, Eq)]
enum PendingFrameAction {
    Wait,
    Present,
    Rebuild,
}

fn pending_frame_action(
    request: term41::Redraw,
    deferred_snapshot: bool,
    surface_ready: bool,
) -> PendingFrameAction {
    match request {
        term41::Redraw::Snapshot if !surface_ready => PendingFrameAction::Wait,
        term41::Redraw::None if surface_ready && !deferred_snapshot => PendingFrameAction::Present,
        // An unrelated wake can signal new work such as a background load.
        _ => PendingFrameAction::Rebuild,
    }
}

#[cfg(test)]
#[test]
fn only_snapshot_wakes_wait_for_a_pending_surface() {
    use PendingFrameAction::*;
    use term41::Redraw;
    assert_eq!(pending_frame_action(Redraw::Snapshot, false, false), Wait);
    assert_eq!(pending_frame_action(Redraw::Snapshot, true, false), Wait);
    assert_eq!(
        pending_frame_action(Redraw::Immediate, true, false),
        Rebuild
    );
    assert_eq!(pending_frame_action(Redraw::None, true, false), Rebuild);
    assert_eq!(pending_frame_action(Redraw::None, true, true), Rebuild);
    assert_eq!(pending_frame_action(Redraw::Snapshot, false, true), Rebuild);
    assert_eq!(pending_frame_action(Redraw::None, false, true), Present);
}

fn animation_frame_wait(
    elapsed: Duration,
    bell: bool,
    spark: bool,
    image: Option<Duration>,
) -> Option<Duration> {
    image
        .into_iter()
        .chain(bell.then_some(FRAME_DURATION))
        .chain(spark.then_some(TAB_SPARK_INTERVAL))
        .min()
        .map(|delay| delay.saturating_sub(elapsed))
}

#[cfg(test)]
#[test]
fn render_wait_uses_the_earliest_pending_animation_frame() {
    assert_eq!(
        animation_frame_wait(Duration::ZERO, false, false, None),
        None
    );
    let image = Duration::from_millis(8);
    assert_eq!(
        animation_frame_wait(Duration::from_millis(3), true, true, Some(image)),
        Some(Duration::from_millis(5)),
    );
    assert_eq!(
        animation_frame_wait(image, false, false, Some(image)),
        Some(Duration::ZERO)
    );
    assert_eq!(
        animation_frame_wait(Duration::ZERO, false, true, None),
        Some(TAB_SPARK_INTERVAL)
    );
}

#[cfg(all(test, unix))]
#[test]
fn resizing_without_a_live_publisher_stops_terminal_frame_wakeups() {
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let incoming = {
        let mut terminal = tab.terminal.lock();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare = || {
        prepare_terminal_frame(
            &incoming,
            &tab.route,
            &tab.terminal,
            false,
            FrameRowPitch::Fixed(16.0),
            None,
        )
    };
    let painted = prepare();
    painted.commit_if_presented(&tab.route, true);

    tab.terminal.lock().resize(40, 10);
    let resized = prepare();
    assert!(Arc::ptr_eq(
        &resized.scene.snapshot,
        &painted.scene.snapshot
    ));
    let expired_deadline = Some(Duration::ZERO);
    assert_eq!(
        terminal_blink_wait(
            resized.mode().is_frozen(),
            expired_deadline,
            expired_deadline
        ),
        None,
    );
}

#[cfg(all(test, unix))]
#[test]
fn first_paint_is_recorded_once_in_either_presenter_order() {
    for software_first in [false, true] {
        let (mut window, _) = headless_host();
        let tab_id = ViewId(1);
        let mut renderer = test_support::connect_renderer(&mut window, tab_id);
        let (tab, _, _reader) = test_support::test_tab_pty(tab_id, "exec cat");
        let shared = window.render.input_state.clone();
        shared.lock().first_paint_started_at = Some(Instant::now());

        let trace = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(trace.reopen().unwrap()))
            .finish();
        let tab_bar = || PresentedTabBar::new(640, 8, 16, Vec::new(), &[]);
        let software = || {
            shared.lock().record_terminal_presentation(
                tab_id,
                tab_bar(),
                term41::split::SplitLayout::default(),
                false,
            );
        };
        let samples = || {
            std::fs::read_to_string(trace.path())
                .unwrap()
                .matches("TTFP: ")
                .count()
        };
        let snapshot = tab.snapshot_output.lock().read().clone();
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(samples(), 0);
            if software_first {
                software();
                assert_eq!(samples(), 1);
            } else {
                window.startup.present_failures = crate::window_host::MAX_PRESENT_FAILURES;
            }
            let (reply, released) = mpsc::sync_channel(1);
            window
                .handle_message(WindowMessage::Surface(SurfaceMessage::ReleaseStartup {
                    reply,
                }))
                .unwrap();
            assert_eq!(released.try_recv(), Ok(()));
            assert_eq!(samples(), usize::from(software_first));
            renderer.hardware.record_tab_presentation(
                &renderer.session,
                None,
                PendingWindowFrame {
                    id: tab_id,
                    panes: vec![PendingPaneFrame {
                        id: tab_id,
                        route: tab.route.clone(),
                        terminal: prepare_terminal_frame(
                            &snapshot,
                            &tab.route,
                            &tab.terminal,
                            false,
                            FrameRowPitch::Fixed(16.0),
                            None,
                        ),
                    }],
                    split_layout: term41::split::SplitLayout::default(),
                    tab_bar: tab_bar(),
                    completion_popup: None,
                },
                PresentedScene {
                    frame: renderer_hw41::PresentedFrame {
                        ime_anchor: None,
                        surface_width: 640,
                    },
                    tab_spark_animates: false,
                },
            );
            assert_eq!(samples(), 1);
            software();
            assert_eq!(samples(), 1);
        });
    }
}
