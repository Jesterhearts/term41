use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use renderer_hw41::AcquiredFrame;
use renderer_hw41::PresentedScene;
use renderer_hw41::Renderer;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::terminal_cursor_blinks;
use terminal41::VisibleImage;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

use super::RenderHost;
use super::frame_prep::PreparedTerminalFrame;
use super::frame_prep::empty_window_snapshot;
use super::frame_prep::frame_chrome;
use super::frame_prep::prepare_terminal_frame;
use super::pasted_background::ResolvedBackground;
use super::pasted_background::effective_background;
use super::startup_background;
use super::tab_presentation::FramePresentationState;
use super::tab_presentation::PresentedTabBar;
#[cfg(all(test, unix))]
use super::test_support;
use crate::app_events::WindowLifecycleEvent;
use crate::session;
use crate::tab_transfer::Tab;
use crate::window_host::SoftwareMessage;
#[cfg(feature = "hardware-accelerated")]
use crate::window_host::SurfaceMessage;
use crate::window_host::TabId;
use crate::window_host::WindowMessage;
#[cfg(all(test, unix))]
use crate::window_host::headless_host;

#[derive(Default)]
pub(super) struct HardwareState {
    pub(super) renderer: Option<Renderer>,
    pending_tab: Option<TabPresentation>,
    pub(super) last_rendered_tab_id: Option<TabId>,
    // Whether the last presented scene freezes terminal contents.
    pub(super) terminal_area_suspended: bool,
    tab_spark_visible: bool,
    last_visible_images: Arc<[VisibleImage]>,
    // Skip repeated IME updates, each of which queues work on the window
    // thread.
    ime_cursor_area: Option<(f32, f32, f32, f32)>,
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

struct TabPresentation {
    id: TabId,
    route: Arc<session::SessionRoute>,
    frame: PreparedTerminalFrame,
    tab_bar: PresentedTabBar,
    image_tooltips_possible: bool,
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
        let power_preference = self.config.power_preference;
        let prepared = self.prepare_gpu(&startup_release_rx, move || {
            tracing::debug_span!("prepare_renderer")
                .in_scope(|| Renderer::prepare(display, power_preference, None, 1.0))
        });
        if self.should_exit {
            return Ok(());
        }
        let Some(prepared) = prepared else {
            drop(background);
            error!("gpu: initialization failed; continuing with software rendering");
            self.proxy
                .send_event(WindowMessage::Software(SoftwareMessage::Use));
            self.run_software_frames();
            return Ok(());
        };

        prepared.subscribe_device_loss(self.render_thread_handle.thread_handle());
        #[cfg(target_os = "macos")]
        let surface = {
            let (reply, result) = mpsc::sync_channel(1);
            self.proxy
                .send_event(WindowMessage::Surface(SurfaceMessage::PrepareStartup {
                    factory: prepared.surface_factory(),
                    reply,
                }));
            match result.recv() {
                Ok(Some(surface)) => surface,
                Ok(None) => {
                    drop(background);
                    self.proxy
                        .send_event(WindowMessage::Software(SoftwareMessage::Use));
                    self.run_software_frames();
                    return Ok(());
                }
                Err(_) => return Ok(()),
            }
        };
        let wallpaper = effective_background(&self.config);
        if let ResolvedBackground::Pasted { path, .. } = &wallpaper
            && self.config.background_image.is_some()
        {
            info!(
                "background: pasted image at {} overrides config background_image; clear it via \
                 Ctrl+Shift+Backspace to revert",
                path.display()
            );
        }
        let (reply, released) = mpsc::sync_channel(1);
        self.proxy
            .send_event(WindowMessage::Surface(SurfaceMessage::ReleaseStartup {
                reply,
            }));
        if released.recv().is_err() {
            return Ok(());
        }
        let renderer = tracing::debug_span!("create_renderer").in_scope(|| {
            #[cfg(not(target_os = "macos"))]
            let surface = prepared.surface_factory().create(window.clone())?;
            Renderer::from_prepared(
                prepared,
                surface,
                window.inner_size(),
                self.config.opacity,
                self.config.gutter,
                self.config.vsync,
                app_started,
            )
        });
        let Some(mut renderer) = renderer else {
            drop(background);
            self.restore_software_renderer();
            return Ok(());
        };
        let (path, generation) = wallpaper.into_path_and_generation();
        if let Some(background) =
            background.filter(|bg| bg.matches(path.as_deref()) && bg.playback.is_usable())
        {
            renderer.set_startup_background(
                background.path,
                self.config.background_opacity,
                background.playback,
                background.preview,
            );
        } else {
            renderer.set_background(path.as_deref(), self.config.background_opacity);
        }
        let frame_ready = Arc::new(AtomicBool::new(false));
        self.hardware.renderer = Some(renderer);
        self.pasted_background_generation = generation;

        let mut frames = 0u64;
        let mut first_frame = true;
        let mut deferred_snapshot = false;
        let mut last_frame_time = Instant::now();
        loop {
            if !first_frame {
                let mut wait = self.next_render_wait(last_frame_time.elapsed());
                if self.render_thread_handle.redraw_requested()
                    || (self
                        .hardware
                        .renderer
                        .as_ref()
                        .is_some_and(Renderer::presentation_ready)
                        && (!self.tabs.is_empty() || self.can_present_empty_window()))
                {
                    wait = Some(Duration::ZERO);
                }
                self.wait_for_work(wait);
                if self
                    .hardware
                    .renderer
                    .as_mut()
                    .is_some_and(Renderer::take_frame_wait)
                    && !self.wait_for_redraw(&frame_ready)
                {
                    break;
                }
            }
            let start = Instant::now();
            first_frame = false;
            let request = self.render_thread_handle.take_request();
            let fonts_changed = self.sync_loaded_font_metrics();
            if !fonts_changed
                && let Some(ready) = self.pending_surface_ready(last_frame_time.elapsed())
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
                        self.finish_pending_frame();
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
                && self.hardware.pending_tab.is_none()
                && !self.config_reload.is_pending()
                && !self.tab_launches.has_pending();
            self.hardware.pending_tab = None;
            if let Some(renderer) = &mut self.hardware.renderer {
                renderer.discard_pending_frame();
            }

            if !self.session_tick() {
                break;
            }
            if self
                .hardware
                .renderer
                .as_ref()
                .is_some_and(Renderer::lost_device_or_surface)
            {
                self.restore_software_renderer();
                return Ok(());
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
                        && self.hardware.last_rendered_tab_id == Some(self.active_tab_id)
                        && !self.hardware.terminal_area_suspended
                        && !self.hardware.tab_spark_visible
                        && !self.render_thread_handle.redraw_requested()
                        && let Some(renderer) = self.hardware.renderer.as_mut()
                        && let Some(elapsed) = renderer.render_wallpaper()
                    {
                        return Some(elapsed);
                    }
                    self.render_frame()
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

        Ok(())
    }

    // A covered window can wait indefinitely. Keep handling session events,
    // but leave redraw requests queued until winit releases the frame.
    pub(super) fn wait_for_redraw(
        &mut self,
        ready: &Arc<AtomicBool>,
    ) -> bool {
        ready.store(false, Ordering::Relaxed);
        self.proxy
            .send_event(WindowMessage::Surface(SurfaceMessage::RequestRedraw(
                ready.clone(),
            )));
        loop {
            if !self.session_tick() {
                return false;
            }
            if ready.load(Ordering::Acquire)
                || self
                    .hardware
                    .renderer
                    .as_ref()
                    .is_some_and(Renderer::lost_device_or_surface)
            {
                return true;
            }
            self.wait_for_work(None);
        }
    }

    fn restore_software_renderer(&mut self) {
        warn!("GPU surface or device unavailable; continuing with software rendering");
        self.hardware.renderer = None;
        self.hardware.last_visible_images = Arc::new([]);
        self.proxy
            .send_event(WindowMessage::Software(SoftwareMessage::Restore(Box::new(
                self.font_system.fork(),
            ))));
        self.run_software_frames();
    }

    pub(super) fn prepare_gpu<T: Send + 'static>(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
        prepare: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let preparation = start_gpu_preparation(prepare);
        self.proxy
            .send_event(WindowMessage::Surface(SurfaceMessage::TakeStartupTabs));
        let Ok(tabs) = startup_release_rx.recv() else {
            self.should_exit = true;
            return None;
        };
        self.accept_startup_tabs(tabs);
        self.sync_software_layout();
        let preparation = preparation
            .inspect_err(|error| warn!("gpu: cannot start initialization: {error}"))
            .ok()?;
        while self.software_tick() {
            if !self.close.blocks_gpu_startup() {
                match preparation.try_recv() {
                    Ok(result) => return result,
                    Err(mpsc::TryRecvError::Disconnected) => return None,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            self.wait_for_work(None);
        }
        None
    }

    pub(super) fn next_render_wait(
        &self,
        last_frame_duration: Duration,
    ) -> Option<Duration> {
        if self.tabs.is_empty() && !self.can_present_empty_window() {
            return None;
        }
        let Some(renderer) = self.hardware.renderer.as_ref() else {
            return Some(Duration::ZERO);
        };
        let retry = renderer.frame_retry_wait();
        if renderer.surface_occluded() || retry.is_some() {
            return retry;
        }
        let bell = renderer.visual_bell_needs_frame();
        let Some(tab) = self.active_tab() else {
            // The empty window can still show wallpaper or a fading bell.
            return animation_frame_wait(last_frame_duration, bell, false, None)
                .into_iter()
                .chain(renderer.background_frame_wait())
                .min();
        };
        let output = tab.snapshot_output.lock();
        let snap = output.output_buffer();
        let cursor_blinks = terminal_cursor_blinks(snap);
        let (suspended, spark, images) = match &self.hardware.pending_tab {
            Some(tab) => (
                tab.frame.mode().is_frozen(),
                renderer.pending_tab_spark_animates(),
                &tab.frame.scene.images,
            ),
            None => (
                self.hardware.terminal_area_suspended,
                self.hardware.tab_spark_visible,
                &self.hardware.last_visible_images,
            ),
        };
        let terminal_frozen = suspended || snap.synchronized_update_active;
        drop(output);
        let image = images
            .iter()
            .filter(|_| !suspended)
            .filter_map(|image| image.next_frame_in)
            .min();
        terminal_blink_wait(
            terminal_frozen,
            cursor_blinks.then(|| renderer.cursor_blink_wait()),
            renderer.text_blink_wait(),
        )
        .into_iter()
        .chain(animation_frame_wait(
            last_frame_duration,
            bell,
            spark,
            image,
        ))
        .chain(renderer.background_frame_wait())
        .min()
    }

    fn update_ime_cursor_area(
        &mut self,
        new_area: Option<(f32, f32, f32, f32)>,
    ) {
        let (Some(window), Some(new_area)) = (self.window.as_ref(), new_area) else {
            return;
        };
        if self.hardware.ime_cursor_area == Some(new_area) {
            return;
        }
        self.hardware.ime_cursor_area = Some(new_area);

        let (x, y, cell_w, cell_h) = new_area;
        window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(x as f64, y as f64),
            winit::dpi::PhysicalSize::new(cell_w as f64, cell_h as f64),
        );
    }

    // -- Per-frame rendering ------------------------------------------------

    fn pending_surface_ready(
        &self,
        elapsed: Duration,
    ) -> Option<bool> {
        let renderer = self.hardware.renderer.as_ref()?;
        // A single wake can cover both an acquisition and new work. Prefer a
        // fresh scene when a deadline or an independent loader also fired.
        if !renderer.has_pending_frame()
            || renderer.loading_background()
            || renderer.lost_device_or_surface()
            || self.config_reload.is_pending()
            || self.tab_launch_wait() == Some(Duration::ZERO)
            || self.next_render_wait(elapsed) == Some(Duration::ZERO)
        {
            return None;
        }
        Some(renderer.presentation_ready())
    }

    fn finish_pending_frame(&mut self) {
        let _span = tracing::trace_span!(target: "term41_render", "present_pending").entered();
        let tab = self.hardware.pending_tab.take();
        if let Some(presented) = self
            .hardware
            .renderer
            .as_mut()
            .and_then(Renderer::present_pending_scene)
        {
            if let Some(tab) = tab {
                self.record_tab_presentation(tab, presented);
            } else if self.tabs.is_empty() {
                self.record_empty_presentation();
            }
        }
    }

    pub(super) fn can_present_empty_window(&self) -> bool {
        // A software frame may have been shown before the GPU took over.
        self.hardware.launch_presented || self.input_state.lock().last_presented_tab.is_some()
    }

    fn render_empty_window(&mut self) -> Option<Duration> {
        let renderer = self.hardware.renderer.as_mut()?;
        let (acquired, background) = acquire_with_background(renderer)?;
        let snapshot = empty_window_snapshot(&self.config);
        let presented = renderer.render_frame(
            acquired,
            &mut self.font_system,
            TerminalFrame {
                tab_id: self.active_tab_id,
                snapshot: &snapshot,
                images: &[],
                mode: TerminalFrameMode::Live,
                blink_sampled_at: Instant::now(),
                selection: None,
            },
            Default::default(),
            Default::default(),
        );
        if presented.is_some() {
            self.record_empty_presentation();
        } else {
            self.hardware.last_rendered_tab_id = None;
        }
        Some(background)
    }

    pub(super) fn record_empty_presentation(&mut self) {
        self.hardware.terminal_area_suspended = false;
        self.hardware.last_rendered_tab_id = None;
        self.hardware.last_visible_images = Arc::new([]);
        self.hardware.tab_spark_visible = false;
        self.hardware.ime_cursor_area = None;
        self.input_state.lock().clear_terminal_presentation();
    }

    fn render_frame(&mut self) -> Option<Duration> {
        if self.tabs.is_empty() {
            if self.can_present_empty_window() {
                return self.render_empty_window();
            }
            return None;
        }

        let prepare = tracing::trace_span!(target: "term41_render", "prepare_scene").entered();
        let active_idx = self
            .tabs
            .iter()
            .position(|t| t.id == self.active_tab_id)
            .expect("active tab must exist");
        let active_tab_id = self.tabs[active_idx].id;
        let snapshots: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| tab.snapshot_output.lock().read().clone())
            .collect();
        let script_output = self.script_presentation.sync_active_tab_script(
            active_idx,
            &self.tabs,
            &snapshots[active_idx],
            &self.proxy,
        );
        let renderer = self.hardware.renderer.as_mut()?;
        let tab = &self.tabs[active_idx];

        // Check for a newer publication after updating scripts, without
        // waiting for another snapshot reader.
        let newest = tab
            .snapshot_output
            .try_lock()
            .map(|mut output| output.read().clone());
        let incoming = newest.as_ref().unwrap_or(&snapshots[active_idx]);
        let mut frame = prepare_terminal_frame(
            incoming,
            &tab.route,
            &tab.terminal,
            tab.terminal_thread.has_failed(),
            |snap| renderer.terminal_row_pitch(&self.font_system, true, snap),
            script_output
                .status_text
                .as_ref()
                .map(|status| (status, self.script_presentation.status_generation())),
        );
        let image_tooltips_possible = frame.image_tooltips_possible();
        let mut presentation = FramePresentationState::capture(
            &mut self.input_state.lock(),
            Some(active_tab_id),
            image_tooltips_possible,
        );
        frame.filter_interaction(&mut presentation);
        let (tab_slots, tab_infos) = presentation.entries(
            self.tabs.iter().zip(&snapshots).map(|(tab, snapshot)| {
                (
                    tab.id,
                    snapshot.current_title.as_deref(),
                    snapshot.activity.as_ref(),
                )
            }),
            active_tab_id,
            script_output.title.as_deref(),
        );
        drop(prepare);
        let (acquired, background) = acquire_with_background(renderer)?;

        if !frame.mode().is_frozen() {
            frame.scene.blink_sampled_at = Instant::now();
        }
        let overlays = std::mem::take(&mut presentation.overlays);
        let chrome = frame_chrome(
            &presentation,
            &tab_infos,
            self.config.new_tab_text.clone(),
            self.window
                .as_deref()
                .is_some_and(crate::window_host::window_is_expanded),
        );
        let presented = renderer.render_frame(
            acquired,
            &mut self.font_system,
            frame.render_input(active_tab_id),
            chrome,
            overlays,
        );
        let width = renderer.surface_width();
        let presentation = TabPresentation {
            id: active_tab_id,
            route: tab.route.clone(),
            frame,
            image_tooltips_possible,
            tab_bar: PresentedTabBar::new(
                width,
                self.font_system.cell_width(),
                self.font_system.cell_height(),
                tab_slots,
                &tab_infos,
            ),
        };
        if let Some(presented) = presented {
            self.record_tab_presentation(presentation, presented);
        } else {
            // The cached layer may now differ from the last presented scene.
            self.hardware.last_rendered_tab_id = None;
            if renderer.has_pending_frame() {
                self.hardware.pending_tab = Some(presentation);
            }
        }
        Some(background)
    }

    fn record_tab_presentation(
        &mut self,
        tab: TabPresentation,
        presented: PresentedScene,
    ) {
        let TabPresentation {
            id: active_tab_id,
            route,
            frame,
            tab_bar,
            image_tooltips_possible,
        } = tab;
        frame.commit_if_presented(&route, true);
        self.hardware.tab_spark_visible = presented.tab_spark_animates;
        self.hardware.terminal_area_suspended = frame.mode().is_frozen();
        self.hardware.last_rendered_tab_id = Some(active_tab_id);
        self.input_state.lock().record_terminal_presentation(
            active_tab_id,
            tab_bar,
            image_tooltips_possible,
        );
        if frame.acknowledge_launch(&mut self.hardware.launch_presented) {
            tracing::debug!("Presented first GPU frame");
            self.proxy
                .send_lifecycle_event(WindowLifecycleEvent::LaunchPresented);
        }
        self.hardware.last_visible_images = frame.scene.images;
        self.update_ime_cursor_area(presented.frame.ime_anchor);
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
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let incoming = {
        let mut terminal = tab.terminal.lock();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare =
        || prepare_terminal_frame(&incoming, &tab.route, &tab.terminal, false, |_| 16.0, None);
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
        let tab_id = TabId(1);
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
            shared
                .lock()
                .record_terminal_presentation(tab_id, tab_bar(), false);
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
            renderer.record_tab_presentation(
                TabPresentation {
                    id: tab_id,
                    route: tab.route.clone(),
                    frame: prepare_terminal_frame(
                        &snapshot,
                        &tab.route,
                        &tab.terminal,
                        false,
                        |_| 16.0,
                        None,
                    ),
                    tab_bar: tab_bar(),
                    image_tooltips_possible: false,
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
