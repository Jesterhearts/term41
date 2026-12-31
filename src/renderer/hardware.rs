use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
#[cfg(all(test, unix))]
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use config41::ColorPalette;
use config41::Config;
use config41::CursorStyle;
use config41::PowerPreference;
use config41::VSync;
use parking_lot::Mutex;
use renderer_hw41::AcquiredFrame;
use renderer_hw41::PreparedRenderer;
use renderer_hw41::PresentedScene;
use renderer_hw41::Renderer;
use renderer41::TAB_SPARK_INTERVAL;
use renderer41::compute_gutter_width;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::terminal_cursor_blinks;
use smol_str::SmolStr;
use terminal41::TermSnapshotOutput;
use terminal41::Terminal;
use terminal41::TerminalThread;
use terminal41::VisibleImage;
use view41::ViewMetrics;
use view41::ViewRect;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

#[cfg(all(test, unix))]
use super::frame_prep::FrameRowPitch;
use super::frame_prep::PaneFrameSource;
#[cfg(all(test, unix))]
use super::frame_prep::PendingPaneFrame;
use super::frame_prep::PendingWindowFrame;
use super::frame_prep::WindowFrameSource;
use super::frame_prep::WindowSnapshots;
use super::frame_prep::collect_window_snapshots;
use super::frame_prep::commit_window_frame;
use super::frame_prep::empty_window_snapshot;
#[cfg(all(test, unix))]
use super::frame_prep::prepare_terminal_frame;
use super::frame_prep::prepare_window_frame;
use super::pasted_background::PreparedWallpaperPaste;
use super::script_status::ScriptDisplay;
use super::startup_background;
#[cfg(all(test, unix))]
use super::tab_presentation::PresentedTabBar;
#[cfg(all(test, unix))]
use super::test_support;
use crate::app_events::WindowProxy;
use crate::session::SessionRoute;
use crate::split_state::TabSplits;
use crate::split_state::layout_constraints;
use crate::window_host::PaneSession;
use crate::window_host::SharedPresentation;
use crate::window_host::ViewId;
use crate::window_host::WindowMessage;
#[cfg(all(test, unix))]
use crate::window_host::headless_host;

/// Render-only handle for a single terminal pane. The GPU presenter reads
/// snapshots and route presentation state through this handle without touching
/// PTY ownership, recording, or command-editor state. Holds a weak reference
/// to `TerminalThread` so closing a tab stops the parser before dropping its
/// PTY even if a scene sync has not been drained yet.
#[derive(Clone)]
pub(crate) struct PaneRenderHandle {
    pub(crate) id: ViewId,
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    pub(crate) terminal_thread: Weak<TerminalThread>,
    pub(crate) route: Arc<SessionRoute>,
    pub(crate) presentation_owner: crate::session::PresenterId,
}

impl PaneRenderHandle {
    pub(crate) fn from_pane(pane: &PaneSession) -> Self {
        Self {
            id: pane.id,
            terminal: pane.terminal.clone(),
            snapshot_output: pane.snapshot_output.clone(),
            terminal_thread: Arc::downgrade(&pane.terminal_worker),
            route: pane.route.clone(),
            presentation_owner: pane.presentation_owner,
        }
    }
}

/// Authoritative scene snapshot pushed from `WindowHost` to `GpuPresenter`
/// whenever tabs, splits, focus, script display, or render config change.
#[derive(Clone)]
pub(crate) struct GpuSceneState {
    pub(crate) panes: Vec<PaneRenderHandle>,
    pub(crate) splits: TabSplits,
    pub(crate) active_pane_id: ViewId,
    pub(crate) script: ScriptDisplay,
    pub(crate) gutter: bool,
    pub(crate) divider_width: u32,
    pub(crate) inactive_dim: f32,
    pub(crate) new_tab_text: SmolStr,
    pub(crate) palette: ColorPalette,
    pub(crate) cursor_style: CursorStyle,
}

impl GpuSceneState {
    pub(crate) fn from_parts<'a>(
        panes: impl IntoIterator<Item = &'a PaneSession>,
        splits: &TabSplits,
        active_pane_id: ViewId,
        config: &Config,
        script: ScriptDisplay,
    ) -> Self {
        Self {
            panes: panes.into_iter().map(PaneRenderHandle::from_pane).collect(),
            splits: splits.clone(),
            active_pane_id,
            script,
            gutter: config.gutter,
            divider_width: config.panes.divider_width,
            inactive_dim: config.panes.inactive_dim,
            new_tab_text: config.new_tab_text.clone(),
            palette: config.palette.clone(),
            cursor_style: config.cursor_style,
        }
    }

    #[cfg(test)]
    fn from_config(
        config: &Config,
        active_pane_id: ViewId,
    ) -> Self {
        Self::from_parts(
            std::iter::empty(),
            &TabSplits::default(),
            active_pane_id,
            config,
            ScriptDisplay::default(),
        )
    }

    fn active_pane(&self) -> Option<&PaneRenderHandle> {
        self.panes
            .iter()
            .find(|pane| pane.id == self.active_pane_id)
    }

    fn visible_pane_ids(&self) -> Vec<ViewId> {
        let visible = self.splits.visible_panes_for_pane(self.active_pane_id);
        if visible.is_empty() && self.active_pane().is_some() {
            vec![self.active_pane_id]
        } else {
            visible
        }
    }

    fn view_metrics(
        &self,
        fonts: &font41::FontSystem,
    ) -> ViewMetrics {
        let cell_width = fonts.cell_width();
        let cell_height = fonts.cell_height();
        let gutter_width = if self.gutter {
            compute_gutter_width(cell_width)
        } else {
            0
        };
        ViewMetrics {
            cell_width,
            cell_height,
            gutter_width,
        }
    }

    fn layout_constraints(
        &self,
        fonts: &font41::FontSystem,
    ) -> term41::split::LayoutConstraints {
        let metrics = self.view_metrics(fonts);
        layout_constraints(
            metrics.cell_width,
            metrics.cell_height,
            metrics.gutter_width,
            self.divider_width,
        )
    }
}

/// Distinguishes ordinary background updates from clear broadcasts so the GPU
/// presenter never lets a stale cache read or stale clear overwrite a newer
/// committed wallpaper paste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackgroundUpdateKind {
    Resolved { pasted_generation: Option<u64> },
    Clear { clear_generation: u64 },
}

/// Commands accepted by the pure GPU presenter. Dropping the sender signals
/// shutdown.
pub(crate) enum RenderCommand {
    Resize {
        width: u32,
        height: u32,
    },
    SyncScene(Box<GpuSceneState>),
    SetFonts(Box<font41::FontSystem>),
    SetBackground {
        path: Option<PathBuf>,
        opacity: f32,
        replace: bool,
        kind: BackgroundUpdateKind,
    },
    CommitWallpaperPaste {
        paste: PreparedWallpaperPaste,
        opacity: f32,
    },
    SetShaders(Vec<config41::ShaderSource>),
    Bell,
    InvalidateFrame,
    InvalidateImeCursorArea,
}

#[derive(Default)]
struct CommandDrain {
    disconnected: bool,
    changed: bool,
}

/// Shared command queue between the UI thread and a `GpuPresenter` thread.
/// Closing atomically rejects future sends and returns unprocessed commands so
/// `GpuLost` fallback never drops an in-flight wallpaper paste.
pub(crate) struct GpuCommandQueue {
    commands: Mutex<Option<VecDeque<RenderCommand>>>,
}

impl GpuCommandQueue {
    pub(crate) fn new() -> Self {
        Self {
            commands: Mutex::new(Some(VecDeque::new())),
        }
    }

    pub(crate) fn send(
        &self,
        command: RenderCommand,
    ) -> Result<(), RenderCommand> {
        let mut guard = self.commands.lock();
        let Some(queue) = guard.as_mut() else {
            return Err(command);
        };
        // Replace superseded state snapshots and idempotent signals before
        // enqueueing so a busy GPU cannot accumulate an unbounded backlog or
        // retain handles to closed tabs, while preserving side-effect order
        // for background and wallpaper paste commands.
        let superseded = match &command {
            RenderCommand::Resize { .. } => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::Resize { .. })),
            RenderCommand::SyncScene(_) => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::SyncScene(_))),
            RenderCommand::SetFonts(_) => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::SetFonts(_))),
            RenderCommand::SetShaders(_) => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::SetShaders(_))),
            RenderCommand::Bell => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::Bell)),
            RenderCommand::InvalidateFrame => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::InvalidateFrame)),
            RenderCommand::InvalidateImeCursorArea => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::InvalidateImeCursorArea)),
            RenderCommand::CommitWallpaperPaste { .. } => queue
                .iter()
                .position(|queued| matches!(queued, RenderCommand::CommitWallpaperPaste { .. })),
            RenderCommand::SetBackground { .. } => None,
        }
        .and_then(|index| queue.remove(index));
        queue.push_back(command);
        drop(guard);
        if let Some(RenderCommand::CommitWallpaperPaste { paste, .. }) = superseded {
            crate::renderer::pasted_background::discard_wallpaper_paste_off_ui_thread(paste);
        }
        Ok(())
    }

    pub(crate) fn drain(&self) -> Option<VecDeque<RenderCommand>> {
        self.commands.lock().as_mut().map(std::mem::take)
    }

    pub(crate) fn close_and_drain(&self) -> VecDeque<RenderCommand> {
        self.commands.lock().take().unwrap_or_default()
    }
}

fn take_latest_wallpaper_paste(
    commands: VecDeque<RenderCommand>
) -> Option<Box<PreparedWallpaperPaste>> {
    let mut latest = None;
    for command in commands {
        if let RenderCommand::CommitWallpaperPaste { paste, .. } = command {
            latest = Some(Box::new(paste));
        }
    }
    latest
}

pub(crate) fn discard_queued_pastes_off_ui_thread(commands: VecDeque<RenderCommand>) {
    let pastes: Vec<PreparedWallpaperPaste> = commands
        .into_iter()
        .filter_map(|command| match command {
            RenderCommand::CommitWallpaperPaste { paste, .. } => Some(paste),
            _ => None,
        })
        .collect();
    if !pastes.is_empty() {
        let _ = runtime41::spawn_blocking(move || drop(pastes));
    }
}

pub(crate) struct GpuPresenterInit {
    pub(crate) prepared: PreparedRenderer,
    #[cfg(target_os = "macos")]
    pub(crate) surface: renderer_hw41::PreparedSurface,
    pub(crate) window: Arc<Window>,
    pub(crate) scene: GpuSceneState,
    pub(crate) font_system: font41::FontSystem,
    pub(crate) input_state: Arc<Mutex<SharedPresentation>>,
    pub(crate) proxy: WindowProxy,
    pub(crate) wake: Arc<term41::RenderWake>,
    pub(crate) commands: Arc<GpuCommandQueue>,
    pub(crate) start_time: Instant,
    pub(crate) app_started: Instant,
    pub(crate) opacity: f32,
    pub(crate) gutter: bool,
    pub(crate) vsync: VSync,
    pub(crate) background_path: Option<PathBuf>,
    pub(crate) background_generation: Option<u64>,
    pub(crate) background_opacity: f32,
    pub(crate) startup_background: Option<startup_background::StartupBackground>,
    pub(crate) shaders: Vec<config41::ShaderSource>,
}

/// Pure GPU presenter state. Consumes `RenderCommand`s, terminal snapshots,
/// and shared overlay presentation state without accessing session logic.
pub(crate) struct GpuPresenter {
    renderer: Option<Renderer>,
    scene: GpuSceneState,
    font_system: Option<font41::FontSystem>,
    input_state: Arc<Mutex<SharedPresentation>>,
    proxy: WindowProxy,
    wake: Arc<term41::RenderWake>,
    pending_tab: Option<PendingWindowFrame>,
    last_rendered_tab_id: Option<ViewId>,
    // Whether the last presented scene freezes focused terminal contents.
    terminal_area_suspended: bool,
    all_panes_suspended: bool,
    tab_spark_visible: bool,
    last_visible_images: Arc<[VisibleImage]>,
    ime_cursor: renderer_sw41::ImeCursorTracker,
    pasted_background: Option<(u64, PathBuf)>,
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

/// Prepare a `SharedGpu` / `PreparedRenderer` off the UI thread and report the
/// result back to `proxy` as `WindowMessage::GpuPrepared`.
pub(crate) fn spawn_gpu_preparation(
    display: OwnedDisplayHandle,
    power_preference: PowerPreference,
    proxy: WindowProxy,
) -> std::io::Result<()> {
    let slot = GPU_PREPARATION_WORKERS
        .try_acquire()
        .ok_or_else(|| std::io::Error::other("too many GPU preparations are still running"))?;
    std::thread::Builder::new()
        .name("gpu-prepare".into())
        .spawn(move || {
            let _slot = slot;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                tracing::debug_span!("prepare_renderer")
                    .in_scope(|| Renderer::prepare(display, power_preference))
            }))
            .unwrap_or(None);
            proxy.send_event(WindowMessage::GpuPrepared(result.map(Box::new)));
        })?;
    Ok(())
}

impl GpuPresenter {
    pub(crate) fn run(init: GpuPresenterInit) {
        let GpuPresenterInit {
            prepared,
            #[cfg(target_os = "macos")]
            surface,
            window,
            scene,
            font_system,
            input_state,
            proxy,
            wake,
            commands,
            start_time,
            app_started,
            opacity,
            gutter,
            vsync,
            background_path,
            background_generation,
            background_opacity,
            startup_background,
            shaders,
        } = init;
        let _ = wake.set(std::thread::current());
        prepared.subscribe_device_loss(wake.thread_handle());
        let mut renderer = match tracing::debug_span!("create_renderer").in_scope(|| {
            #[cfg(not(target_os = "macos"))]
            let surface = prepared.surface_factory().create(window.clone())?;
            Renderer::from_prepared(
                prepared,
                surface,
                window.inner_size(),
                opacity,
                gutter,
                vsync,
                app_started,
            )
        }) {
            Some(renderer) => renderer,
            None => {
                let unprocessed_paste = take_latest_wallpaper_paste(commands.close_and_drain());
                proxy.send_event(WindowMessage::GpuLost(unprocessed_paste));
                return;
            }
        };
        if let Some(background) = startup_background
            .filter(|bg| bg.matches(background_path.as_deref()) && bg.playback.is_usable())
        {
            renderer.set_startup_background(
                background.path,
                background_opacity,
                background.playback,
                background.preview,
            );
        } else {
            renderer.set_background(background_path.as_deref(), background_opacity);
        }
        let shader_warnings = renderer.set_shaders(&shaders);
        if let Some(first) = shader_warnings.first() {
            proxy.send_event(WindowMessage::ShowToast(format!("Shader error: {first}")));
        }

        let mut presenter = Self::new(scene, input_state, proxy.clone(), wake);
        presenter.font_system = Some(font_system);
        presenter.pasted_background = background_generation.zip(background_path);
        presenter.renderer = Some(renderer);
        let kept_surface = presenter.run_loop(&window, &commands, start_time);
        presenter.release_resources();
        if !kept_surface {
            let unprocessed_paste = take_latest_wallpaper_paste(commands.close_and_drain());
            proxy.send_event(WindowMessage::GpuLost(unprocessed_paste));
        }
    }

    fn new(
        scene: GpuSceneState,
        input_state: Arc<Mutex<SharedPresentation>>,
        proxy: WindowProxy,
        wake: Arc<term41::RenderWake>,
    ) -> Self {
        Self {
            renderer: None,
            scene,
            font_system: None,
            input_state,
            proxy,
            wake,
            pending_tab: None,
            last_rendered_tab_id: None,
            terminal_area_suspended: false,
            all_panes_suspended: false,
            tab_spark_visible: false,
            last_visible_images: Arc::new([]),
            ime_cursor: renderer_sw41::ImeCursorTracker::default(),
            pasted_background: None,
            launch_presented: false,
        }
    }

    fn run_loop(
        &mut self,
        window: &Window,
        commands: &GpuCommandQueue,
        start_time: Instant,
    ) -> bool {
        let frame_ready = Arc::new(AtomicBool::new(false));
        let mut frames = 0u64;
        let mut first_frame = true;
        let mut deferred_snapshot = false;
        let mut last_frame_time = Instant::now();
        loop {
            if !first_frame {
                let mut wait = self.next_render_wait(last_frame_time.elapsed());
                if self.wake.redraw_requested()
                    || (self.presentation_ready()
                        && (!self.scene.panes.is_empty() || self.can_present_empty_window()))
                {
                    wait = Some(Duration::ZERO);
                }
                park_for_wait(wait);
                if self.take_frame_wait() && !self.wait_for_redraw(commands, &frame_ready) {
                    return !self.lost_device_or_surface();
                }
            }
            let start = Instant::now();
            first_frame = false;
            if self.lost_device_or_surface() {
                return false;
            }
            let request = self.wake.take_request();
            let drain = self.drain_commands(commands);
            if drain.disconnected {
                return true;
            }
            if self.lost_device_or_surface() {
                return false;
            }
            if !drain.changed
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
                        self.finish_pending_frame(Some(window));
                        continue;
                    }
                    PendingFrameAction::Rebuild => {}
                }
            }
            let redraw = request != term41::Redraw::None || deferred_snapshot;
            deferred_snapshot = false;
            last_frame_time = start;
            let wallpaper_only = !redraw && !drain.changed && self.pending_tab.is_none();
            self.discard_pending_frame();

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
                    if let Some(elapsed) = self.render_wallpaper_if_unchanged(wallpaper_only) {
                        return Some(elapsed);
                    }
                    let Some(snapshots) = self.collect_snapshots() else {
                        return self.render_empty_window_if_presentable();
                    };
                    self.render_frame_with_snapshots(Some(window), snapshots)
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
    }

    // A covered window can wait indefinitely. Keep draining commands so resize,
    // wallpaper paste, or shutdown disconnects are never stalled, while leaving
    // redraw requests queued until winit releases the frame.
    fn wait_for_redraw(
        &mut self,
        commands: &GpuCommandQueue,
        ready: &Arc<AtomicBool>,
    ) -> bool {
        ready.store(false, Ordering::Relaxed);
        self.proxy
            .send_event(WindowMessage::GpuRequestRedraw(ready.clone()));
        loop {
            if self.lost_device_or_surface() {
                return true;
            }
            let drain = self.drain_commands(commands);
            if drain.disconnected {
                return false;
            }
            if ready.load(Ordering::Acquire) || self.lost_device_or_surface() {
                return true;
            }
            std::thread::park();
        }
    }

    fn drain_commands(
        &mut self,
        commands: &GpuCommandQueue,
    ) -> CommandDrain {
        let mut drain = CommandDrain::default();
        let mut pending_resize = None;
        let Some(queued) = commands.drain() else {
            drain.disconnected = true;
            return drain;
        };
        for command in queued {
            self.apply_command(command, &mut pending_resize, &mut drain);
        }
        if let Some((width, height)) = pending_resize {
            if let Some(renderer) = &mut self.renderer {
                renderer.resize(winit::dpi::PhysicalSize::new(width, height));
            }
            drain.changed = true;
        }
        drain
    }

    fn apply_command(
        &mut self,
        command: RenderCommand,
        pending_resize: &mut Option<(u32, u32)>,
        drain: &mut CommandDrain,
    ) {
        match command {
            RenderCommand::Resize { width, height } => {
                *pending_resize = Some((width, height));
            }
            RenderCommand::SyncScene(scene) => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.set_gutter_enabled(scene.gutter);
                }
                self.scene = *scene;
                drain.changed = true;
            }
            RenderCommand::SetFonts(fonts) => {
                self.font_system = Some(*fonts);
                if let Some(renderer) = &mut self.renderer {
                    renderer.reset_glyph_atlas();
                }
                drain.changed = true;
            }
            RenderCommand::SetBackground {
                path,
                opacity,
                replace,
                kind,
            } => {
                match kind {
                    BackgroundUpdateKind::Clear { clear_generation } => {
                        if self
                            .pasted_background
                            .as_ref()
                            .is_some_and(|(saved, _)| *saved > clear_generation)
                        {
                            return;
                        }
                        self.pasted_background = None;
                        if let Some(renderer) = &mut self.renderer {
                            if replace {
                                renderer.replace_background(path.as_deref(), opacity);
                            } else {
                                renderer.set_background(path.as_deref(), opacity);
                            }
                        }
                    }
                    BackgroundUpdateKind::Resolved { pasted_generation } => {
                        if let Some((saved_gen, saved_path)) = &self.pasted_background
                            && pasted_generation.is_none_or(|resolved| resolved < *saved_gen)
                        {
                            // A newer paste was committed on the presenter
                            // before this background update arrived; keep the
                            // pasted image and apply only the updated opacity.
                            if let Some(renderer) = &mut self.renderer {
                                renderer.set_background(Some(saved_path.as_path()), opacity);
                            }
                            drain.changed = true;
                            return;
                        }
                        if let (Some(generation), Some(path)) = (pasted_generation, &path) {
                            self.pasted_background = Some((generation, path.clone()));
                        }
                        if let Some(renderer) = &mut self.renderer {
                            if replace {
                                renderer.replace_background(path.as_deref(), opacity);
                            } else {
                                renderer.set_background(path.as_deref(), opacity);
                            }
                        }
                    }
                }
                drain.changed = true;
            }
            RenderCommand::CommitWallpaperPaste { paste, opacity } => {
                let result = match self.commit_wallpaper_paste(paste, opacity) {
                    Ok(Some((generation, revision, path))) => {
                        self.pasted_background = Some((generation, path));
                        drain.changed = true;
                        Ok(Some((generation, revision)))
                    }
                    Ok(None) => Ok(None),
                    Err(error) => {
                        warn!("paste-as-background: {error}");
                        Err(())
                    }
                };
                self.proxy
                    .send_event(WindowMessage::WallpaperPasteResult(result));
            }
            RenderCommand::SetShaders(shaders) => {
                if let Some(renderer) = &mut self.renderer {
                    let warnings = renderer.set_shaders(&shaders);
                    self.last_rendered_tab_id = None;
                    if let Some(first) = warnings.first() {
                        self.proxy
                            .send_event(WindowMessage::ShowToast(format!("Shader error: {first}")));
                    }
                }
                drain.changed = true;
            }
            RenderCommand::Bell => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.notify_bell();
                }
                drain.changed = true;
            }
            RenderCommand::InvalidateFrame => {
                self.last_rendered_tab_id = None;
                drain.changed = true;
            }
            RenderCommand::InvalidateImeCursorArea => {
                self.invalidate_ime_cursor_area();
            }
        }
    }

    fn commit_wallpaper_paste(
        &mut self,
        paste: PreparedWallpaperPaste,
        opacity: f32,
    ) -> std::io::Result<Option<(u64, u64, PathBuf)>> {
        let Some(renderer) = self.renderer.as_mut() else {
            return Err(std::io::Error::other("GPU renderer unavailable"));
        };
        let PreparedWallpaperPaste {
            file,
            playback,
            first,
        } = paste;
        let generation = file.generation();
        let background = renderer.prepare_background(
            file.destination().to_path_buf(),
            opacity,
            playback.clone(),
            first,
        )?;
        if let Some((saved_path, revision)) = file.save(&playback)? {
            background.install();
            Ok(Some((generation, revision, saved_path)))
        } else {
            Ok(None)
        }
    }

    fn presentation_ready(&self) -> bool {
        self.renderer
            .as_ref()
            .is_some_and(Renderer::presentation_ready)
    }

    fn take_frame_wait(&mut self) -> bool {
        self.renderer
            .as_mut()
            .is_some_and(Renderer::take_frame_wait)
    }

    fn lost_device_or_surface(&self) -> bool {
        self.renderer
            .as_ref()
            .is_some_and(Renderer::lost_device_or_surface)
    }

    fn discard_pending_frame(&mut self) {
        self.pending_tab = None;
        if let Some(renderer) = &mut self.renderer {
            renderer.discard_pending_frame();
        }
    }

    fn release_resources(&mut self) {
        self.renderer = None;
        self.font_system = None;
        self.pending_tab = None;
        self.scene.panes.clear();
        self.scene.splits = TabSplits::default();
        self.last_rendered_tab_id = None;
        self.terminal_area_suspended = false;
        self.all_panes_suspended = false;
        self.tab_spark_visible = false;
        self.last_visible_images = Arc::new([]);
        self.invalidate_ime_cursor_area();
    }

    fn render_wallpaper_if_unchanged(
        &mut self,
        wallpaper_only: bool,
    ) -> Option<Duration> {
        if wallpaper_only
            && self.last_rendered_tab_id == Some(self.scene.active_pane_id)
            && !self.terminal_area_suspended
            && !self.tab_spark_visible
            && !self.wake.redraw_requested()
            && let Some(renderer) = self.renderer.as_mut()
        {
            renderer.render_wallpaper()
        } else {
            None
        }
    }

    fn next_render_wait(
        &self,
        last_frame_duration: Duration,
    ) -> Option<Duration> {
        if self.scene.panes.is_empty() && !self.can_present_empty_window() {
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
        let Some(pane) = self.scene.active_pane() else {
            // The empty window can still show wallpaper, a fading bell, or an
            // animated post-process shader.
            return animation_frame_wait(last_frame_duration, bell || shader_animates, false, None)
                .into_iter()
                .chain(renderer.background_frame_wait())
                .min();
        };
        let output = pane.snapshot_output.lock();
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
        let visible_panes = self.scene.visible_pane_ids();
        let all_frozen = if visible_panes.len() <= 1 {
            focused_frozen
        } else {
            all_suspended
                || visible_panes.iter().all(|&pane_id| {
                    self.scene
                        .panes
                        .iter()
                        .find(|p| p.id == pane_id)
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
        elapsed: Duration,
    ) -> Option<bool> {
        let renderer = self.renderer.as_ref()?;
        // A single wake can cover both an acquisition and new work. Prefer a
        // fresh scene when a deadline or an independent loader also fired.
        if !renderer.has_pending_frame()
            || renderer.loading_background()
            || renderer.lost_device_or_surface()
            || self.next_render_wait(elapsed) == Some(Duration::ZERO)
        {
            return None;
        }
        Some(renderer.presentation_ready())
    }

    fn finish_pending_frame(
        &mut self,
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
                self.record_tab_presentation(window, tab, presented);
            } else if self.scene.panes.is_empty() {
                self.record_empty_presentation();
            }
        }
    }

    fn can_present_empty_window(&self) -> bool {
        // A software frame may have been shown before the GPU took over.
        self.launch_presented || self.input_state.lock().last_presented_tab.is_some()
    }

    fn render_empty_window(&mut self) -> Option<Duration> {
        let renderer = self.renderer.as_mut()?;
        let font_system = self.font_system.as_mut()?;
        let (acquired, background) = acquire_with_background(renderer)?;
        let snapshot = empty_window_snapshot(&self.scene.palette, self.scene.cursor_style);
        let presented = renderer.render_frame(
            acquired,
            font_system,
            TerminalFrame {
                view_id: self.scene.active_pane_id,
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
            self.record_empty_presentation();
        } else {
            self.last_rendered_tab_id = None;
        }
        Some(background)
    }

    fn record_empty_presentation(&mut self) {
        self.terminal_area_suspended = false;
        self.all_panes_suspended = false;
        self.last_rendered_tab_id = None;
        self.last_visible_images = Arc::new([]);
        self.tab_spark_visible = false;
        self.invalidate_ime_cursor_area();
        self.input_state.lock().clear_terminal_presentation();
    }

    fn invalidate_ime_cursor_area(&mut self) {
        self.ime_cursor.clear();
    }

    fn collect_snapshots(&self) -> Option<WindowSnapshots> {
        let active_pane = self
            .scene
            .active_pane()
            .or_else(|| self.scene.panes.first())?;
        Some(collect_window_snapshots(
            self.scene
                .panes
                .iter()
                .map(|pane| (pane.id, pane.snapshot_output.as_ref())),
            active_pane.id,
            &active_pane.snapshot_output,
        ))
    }

    fn render_empty_window_if_presentable(&mut self) -> Option<Duration> {
        if self.can_present_empty_window() {
            self.render_empty_window()
        } else {
            None
        }
    }

    fn render_frame_with_snapshots(
        &mut self,
        window: Option<&Window>,
        snapshots: WindowSnapshots,
    ) -> Option<Duration> {
        if self.scene.panes.is_empty() {
            return self.render_empty_window_if_presentable();
        }

        let prepare = tracing::trace_span!(target: "term41_render", "prepare_scene").entered();
        let active_pane_id = self
            .scene
            .active_pane()
            .or_else(|| self.scene.panes.first())?
            .id;
        let renderer = self.renderer.as_mut()?;
        let font_system = self.font_system.as_mut()?;
        let surface_width = renderer.surface_width();
        let surface_height = renderer.surface_height();
        let view_metrics = self.scene.view_metrics(font_system);
        let cell_width = view_metrics.cell_width;
        let cell_height = view_metrics.cell_height;
        let tab_bar_h = renderer41::layout::tab_bar_height(cell_height);
        let content_rect = ViewRect::new(
            0,
            tab_bar_h,
            surface_width,
            surface_height.saturating_sub(tab_bar_h),
        );
        let split_layout = self.scene.splits.layout_for_pane(
            active_pane_id,
            content_rect,
            self.scene.layout_constraints(font_system),
        );
        let script_status = self
            .scene
            .script
            .status
            .as_ref()
            .map(|status| (status, self.scene.script.generation));

        let pane_sources: Vec<_> = split_layout
            .panes
            .iter()
            .filter_map(|slot| {
                let pane_id = slot.view_id;
                let pane = self.scene.panes.iter().find(|p| p.id == pane_id)?;
                Some(PaneFrameSource {
                    source: WindowFrameSource {
                        id: pane.id,
                        route: &pane.route,
                        terminal: &pane.terminal,
                        worker_failed: pane
                            .terminal_thread
                            .upgrade()
                            .is_some_and(|worker| worker.has_failed()),
                        presentation_owner: pane.presentation_owner,
                    },
                    output: &pane.snapshot_output,
                    rect: slot.rect,
                })
            })
            .collect();
        let mut frame = prepare_window_frame(
            active_pane_id,
            &pane_sources,
            &split_layout.dividers,
            snapshots,
            view_metrics,
            Some(active_pane_id),
            script_status,
            &self.input_state,
            Some(font_system),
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
            &self.scene.splits,
            self.scene.script.title.as_deref(),
            surface_width,
            (cell_width, cell_height),
        );
        let chrome = frame.chrome(
            &tabs,
            self.scene.new_tab_text.clone(),
            window.is_some_and(crate::window_host::window_is_expanded),
            window.is_none_or(Window::has_focus),
        );
        let pane_frames = frame.pane_frames();
        let split = SplitFrame {
            panes: &pane_frames,
            dividers: &frame.dividers,
            inactive_dim: self.scene.inactive_dim,
        };
        let presented = renderer.render_split_frame(acquired, font_system, split, chrome, overlays);
        let presentation = frame.into_pending(tab_bar);
        if let Some(presented) = presented {
            self.record_tab_presentation(window, presentation, presented);
        } else {
            // The cached layer may now differ from the last presented scene.
            self.last_rendered_tab_id = None;
            if renderer.has_pending_frame() {
                self.pending_tab = Some(presentation);
            }
        }
        Some(background)
    }

    fn record_tab_presentation(
        &mut self,
        window: Option<&Window>,
        tab: PendingWindowFrame,
        presented: PresentedScene,
    ) {
        self.tab_spark_visible = presented.tab_spark_animates;
        self.terminal_area_suspended = tab.focused_is_frozen();
        self.all_panes_suspended = tab.all_panes_frozen();
        self.last_rendered_tab_id = Some(tab.id);
        self.last_visible_images = tab.live_visible_images();
        commit_window_frame(
            tab,
            true,
            &self.input_state,
            &mut self.launch_presented,
            &self.proxy,
        );
        if let Some(window) = window {
            self.ime_cursor.update(window, presented.frame.ime_anchor);
        }
    }
}

fn park_for_wait(wait: Option<Duration>) {
    match wait {
        Some(duration) => std::thread::park_timeout(duration),
        None => std::thread::park(),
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
fn gpu_presenter_drains_commands_and_coalesces_resizes() {
    let (host, _) = headless_host();
    let config = Config::default();
    let initial_fonts = font41::FontSystem::embedded(16.0, 1);
    let wake = Arc::new(term41::RenderWake::default());
    let mut presenter = GpuPresenter::new(
        GpuSceneState::from_config(&config, ViewId(1)),
        host.render.input_state.clone(),
        host.render.event_proxy.clone(),
        wake,
    );
    let commands = Arc::new(GpuCommandQueue::new());

    // Empty drain reports no changes and connected sender.
    let empty = presenter.drain_commands(&commands);
    assert!(!empty.changed);
    assert!(!empty.disconnected);

    // Consecutive resizes mark changed; identical script output does not.
    commands
        .send(RenderCommand::Resize {
            width: 800,
            height: 600,
        })
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::Resize {
            width: 1024,
            height: 768,
        })
        .ok()
        .unwrap();
    let resized = presenter.drain_commands(&commands);
    assert!(resized.changed);
    assert!(!resized.disconnected);

    // Font update replaces the forked font metrics.
    let mut larger_fonts = initial_fonts.fork();
    larger_fonts.set_scale_factor(2.0);
    let expected_cell_height = larger_fonts.cell_height();
    commands
        .send(RenderCommand::SetFonts(Box::new(larger_fonts)))
        .ok()
        .unwrap();
    let font_drain = presenter.drain_commands(&commands);
    assert!(font_drain.changed);
    assert_eq!(
        presenter.font_system.as_ref().unwrap().cell_height(),
        expected_cell_height
    );

    // SyncScene updates scene and script display together.
    let mut updated_scene = GpuSceneState::from_config(&config, ViewId(2));
    updated_scene.script = ScriptDisplay {
        title: Some("Build".to_owned()),
        status: Some(crate::scripting::StatusText::Append("ok".to_owned())),
        generation: 3,
    };
    commands
        .send(RenderCommand::SyncScene(Box::new(updated_scene)))
        .ok()
        .unwrap();
    assert!(presenter.drain_commands(&commands).changed);
    assert_eq!(presenter.scene.active_pane_id, ViewId(2));
    assert_eq!(presenter.scene.script.title.as_deref(), Some("Build"));

    // InvalidateFrame clears last_rendered_tab_id.
    presenter.last_rendered_tab_id = Some(ViewId(1));
    commands.send(RenderCommand::InvalidateFrame).ok().unwrap();
    assert!(presenter.drain_commands(&commands).changed);
    assert_eq!(presenter.last_rendered_tab_id, None);

    // Closing the queue signals disconnect cleanly and rejects late sends.
    commands.close_and_drain();
    let closed = presenter.drain_commands(&commands);
    assert!(closed.disconnected);
    assert!(!closed.changed);
    assert!(commands.send(RenderCommand::InvalidateFrame).is_err());
}

#[cfg(test)]
#[test]
fn closing_gpu_command_queue_recovers_latest_wallpaper_paste_for_software_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("pasted_background.png");
    let first = crate::renderer::pasted_background::test_prepared_wallpaper_paste(1, &destination);
    let second = crate::renderer::pasted_background::test_prepared_wallpaper_paste(2, &destination);
    let late = crate::renderer::pasted_background::test_prepared_wallpaper_paste(3, &destination);

    let commands = GpuCommandQueue::new();
    commands
        .send(RenderCommand::CommitWallpaperPaste {
            paste: first,
            opacity: 0.5,
        })
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::CommitWallpaperPaste {
            paste: second,
            opacity: 0.8,
        })
        .ok()
        .unwrap();

    // Closing atomically drains queued pastes (bounded to the latest pending
    // paste) and rejects any subsequent send so neither in-flight nor late
    // pastes can be dropped on GPU loss.
    let drained = commands.close_and_drain();
    assert_eq!(drained.len(), 1);
    let recovered = take_latest_wallpaper_paste(drained).expect("expected recovered paste");
    assert_eq!(recovered.file.generation(), 2);
    assert!(matches!(
        commands.send(RenderCommand::CommitWallpaperPaste {
            paste: late,
            opacity: 1.0,
        }),
        Err(RenderCommand::CommitWallpaperPaste { paste, .. }) if paste.file.generation() == 3
    ));
}

#[cfg(all(test, unix))]
#[test]
fn gpu_command_queue_coalesces_superseded_scenes_and_resizes_and_releases_closed_tabs() {
    let config = Config::default();
    let (tab, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let route = Arc::downgrade(&tab.route);
    let commands = GpuCommandQueue::new();

    let mut first_scene = GpuSceneState::from_config(&config, tab.id);
    first_scene.panes.push(PaneRenderHandle::from_pane(&tab));
    commands
        .send(RenderCommand::SyncScene(Box::new(first_scene)))
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::Resize {
            width: 800,
            height: 600,
        })
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::SetBackground {
            path: None,
            opacity: 0.5,
            replace: false,
            kind: BackgroundUpdateKind::Clear {
                clear_generation: 1,
            },
        })
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::Resize {
            width: 1024,
            height: 768,
        })
        .ok()
        .unwrap();

    drop(tab);
    assert!(route.upgrade().is_some());

    // Enqueueing a newer SyncScene immediately drops the superseded scene and
    // releases handles to closed tabs before the presenter drains.
    let second_scene = GpuSceneState::from_config(&config, ViewId(2));
    commands
        .send(RenderCommand::SyncScene(Box::new(second_scene)))
        .ok()
        .unwrap();
    assert!(route.upgrade().is_none());

    let drained = commands.drain().unwrap();
    assert_eq!(drained.len(), 3);
    assert!(matches!(
        drained[0],
        RenderCommand::SetBackground {
            kind: BackgroundUpdateKind::Clear {
                clear_generation: 1
            },
            ..
        }
    ));
    assert!(matches!(
        drained[1],
        RenderCommand::Resize {
            width: 1024,
            height: 768
        }
    ));
    assert!(matches!(
        &drained[2],
        RenderCommand::SyncScene(scene) if scene.active_pane_id == ViewId(2)
    ));
}

#[cfg(all(test, unix))]
#[test]
fn stale_resolved_background_preserves_newer_gpu_pasted_wallpaper() {
    let (host, _) = headless_host();
    let config = Config::default();
    let wake = Arc::new(term41::RenderWake::default());
    let mut presenter = GpuPresenter::new(
        GpuSceneState::from_config(&config, ViewId(1)),
        host.render.input_state.clone(),
        host.render.event_proxy.clone(),
        wake,
    );
    let pasted_path = PathBuf::from("/tmp/pasted_background.png");
    presenter.pasted_background = Some((5, pasted_path.clone()));

    let commands = GpuCommandQueue::new();
    // Stale config reload resolved before paste generation 5 saved must not
    // replace the committed pasted wallpaper.
    commands
        .send(RenderCommand::SetBackground {
            path: Some(PathBuf::from("/tmp/configured.png")),
            opacity: 0.4,
            replace: false,
            kind: BackgroundUpdateKind::Resolved {
                pasted_generation: None,
            },
        })
        .ok()
        .unwrap();
    // Stale clear with generation < 5 must also be ignored.
    commands
        .send(RenderCommand::SetBackground {
            path: None,
            opacity: 0.4,
            replace: false,
            kind: BackgroundUpdateKind::Clear {
                clear_generation: 4,
            },
        })
        .ok()
        .unwrap();
    assert!(presenter.drain_commands(&commands).changed);
    assert_eq!(presenter.pasted_background, Some((5, pasted_path)));

    // A clear at generation >= 5 (including external removal of generation 5)
    // clears the pasted wallpaper.
    commands
        .send(RenderCommand::SetBackground {
            path: None,
            opacity: 0.4,
            replace: false,
            kind: BackgroundUpdateKind::Clear {
                clear_generation: 5,
            },
        })
        .ok()
        .unwrap();
    assert!(presenter.drain_commands(&commands).changed);
    assert_eq!(presenter.pasted_background, None);
}

#[cfg(all(test, unix))]
#[test]
fn release_resources_drops_retained_pane_handles_and_fonts() {
    let (host, _) = headless_host();
    let config = Config::default();
    let (tab, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
    let worker = Arc::downgrade(&tab.terminal_worker);
    let route = Arc::downgrade(&tab.route);
    let wake = Arc::new(term41::RenderWake::default());
    let mut presenter = GpuPresenter::new(
        GpuSceneState::from_config(&config, ViewId(1)),
        host.render.input_state.clone(),
        host.render.event_proxy.clone(),
        wake,
    );
    let commands = Arc::new(GpuCommandQueue::new());
    let mut scene = GpuSceneState::from_config(&config, tab.id);
    scene.panes.push(PaneRenderHandle::from_pane(&tab));
    commands
        .send(RenderCommand::SyncScene(Box::new(scene)))
        .ok()
        .unwrap();
    commands
        .send(RenderCommand::SetFonts(Box::new(
            font41::FontSystem::embedded(16.0, 1),
        )))
        .ok()
        .unwrap();
    assert!(presenter.drain_commands(&commands).changed);
    assert!(presenter.font_system.is_some());

    // Dropping the tab stops the terminal worker immediately even before the
    // presenter drains a scene update or releases GPU resources.
    drop(tab);
    assert!(worker.upgrade().is_none());
    assert!(route.upgrade().is_some());

    presenter.release_resources();
    assert!(presenter.scene.panes.is_empty());
    assert!(presenter.font_system.is_none());
    assert!(route.upgrade().is_none());
}

#[cfg(all(test, unix))]
#[test]
fn a_redraw_releases_the_waiting_presenter_without_consuming_input() {
    let (mut host, messages) = headless_host();
    let config = Config::default();
    let wake = Arc::new(term41::RenderWake::default());
    let commands = Arc::new(GpuCommandQueue::new());
    let input = host.render.input_state.clone();
    let proxy = host.render.event_proxy.clone();
    let worker_wake = wake.clone();
    let worker_commands = commands.clone();
    let (done, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        worker_wake.set(std::thread::current()).unwrap();
        let mut presenter = GpuPresenter::new(
            GpuSceneState::from_config(&config, ViewId(1)),
            input,
            proxy,
            worker_wake,
        );
        let ready = Arc::new(AtomicBool::new(false));
        done.send(presenter.wait_for_redraw(&worker_commands, &ready))
            .unwrap();
    });
    let timeout = Duration::from_secs(5);
    let crate::app_events::AppEvent::Window(_, request @ WindowMessage::GpuRequestRedraw(_)) =
        messages.recv_timeout(timeout).unwrap()
    else {
        panic!("expected a GPU redraw request");
    };
    host.gpu = crate::window_host::gpu::GpuState::test_active(commands, wake.clone());
    host.handle_message(request).unwrap();
    wake.notify();
    host.handle_window_event(winit::event::WindowEvent::RedrawRequested, false);
    assert!(result.recv_timeout(timeout).unwrap());
    worker.join().unwrap();
    assert!(wake.take_redraw());
}

#[cfg(all(test, unix))]
#[test]
fn a_covered_window_can_exit_without_a_frame_callback() {
    let (host, _messages) = headless_host();
    let config = Config::default();
    let wake = Arc::new(term41::RenderWake::default());
    let commands = Arc::new(GpuCommandQueue::new());
    let mut presenter = GpuPresenter::new(
        GpuSceneState::from_config(&config, ViewId(1)),
        host.render.input_state.clone(),
        host.render.event_proxy.clone(),
        wake,
    );
    commands.close_and_drain();
    let ready = Arc::new(AtomicBool::new(false));
    assert!(!presenter.wait_for_redraw(&commands, &ready));
    assert!(!ready.load(Ordering::Acquire));
}

#[cfg(all(test, unix))]
#[test]
fn resizing_without_a_live_publisher_stops_terminal_frame_wakeups() {
    let (tab, _reader) = test_support::test_tab_pty(ViewId(1), "exec cat");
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
        let (tab, _reader) = test_support::test_tab_pty(tab_id, "exec cat");
        let shared = window.render.input_state.clone();
        shared.lock().first_paint_started_at = Some(Instant::now());
        let wake = Arc::new(term41::RenderWake::default());
        let mut presenter = GpuPresenter::new(
            GpuSceneState::from_config(&Config::default(), tab_id),
            shared.clone(),
            window.render.event_proxy.clone(),
            wake,
        );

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
            window.startup.presenter = None;
            window.startup.next_redraw = None;
            assert_eq!(samples(), usize::from(software_first));
            presenter.record_tab_presentation(
                None,
                PendingWindowFrame {
                    id: tab_id,
                    panes: vec![PendingPaneFrame {
                        id: tab_id,
                        route: tab.route.clone(),
                        presentation_owner: tab.presentation_owner,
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
