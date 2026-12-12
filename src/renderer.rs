mod command_editor_config;
pub(crate) mod grid;
mod input_encoding;
mod pasted_background;
pub(crate) mod script_status;
pub(crate) mod sticky_prompt;
mod tab_ui;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use config41::BellMode;
use config41::Config;
use config41::config;
use config41::keybindings::Action;
use font41::FontSystem;
use parking_lot::Mutex;
pub(crate) use renderer41::GutterPopup;
pub(crate) use renderer41::PermissionChoice;
pub(crate) use renderer41::PermissionModal;
pub(crate) use renderer41::PreeditState;
pub(crate) use renderer41::TabBarHover;
pub(crate) use renderer41::TabContextMenu;
pub(crate) use renderer41::TabInfo;
pub(crate) use renderer41::compute_gutter_width;
use renderer41::frame_state::TerminalFrameMode;
#[cfg(not(any(feature = "hardware-accelerated", test)))]
use renderer41::frame_state::apply_sticky_prompt;
pub(crate) use renderer41::gutter_popup_origin;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

#[cfg(any(feature = "hardware-accelerated", test))]
use self::sticky_prompt::apply_to_snapshot as apply_sticky_prompt;
use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::app::WindowLifecycleEvent;
use crate::app::WindowProxy;
use crate::renderer::command_editor_config::CommandEditorConfigSync;
use crate::renderer::command_editor_config::synced_command_editor_config;
use crate::renderer::grid::resize_tab_to_grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
pub(crate) use crate::renderer::input_encoding::KittyInput;
pub(crate) use crate::renderer::input_encoding::KittyKeyEventType;
pub(crate) use crate::renderer::input_encoding::KittyKeyIdentity;
pub(crate) use crate::renderer::input_encoding::ctrl_byte;
pub(crate) use crate::renderer::input_encoding::function_key_tilde_code;
pub(crate) use crate::renderer::input_encoding::kitty_encode_ime_commit;
pub(crate) use crate::renderer::input_encoding::kitty_encode_input;
pub(crate) use crate::renderer::input_encoding::kitty_encode_press;
pub(crate) use crate::renderer::input_encoding::latin_shortcut_letter;
pub(crate) use crate::renderer::input_encoding::legacy_encode_keypad;
pub(crate) use crate::renderer::input_encoding::legacy_encode_named;
use crate::renderer::pasted_background::PreparedWallpaperPaste;
use crate::renderer::pasted_background::WallpaperPasteWorker;
use crate::renderer::pasted_background::begin_wallpaper_paste;
use crate::renderer::pasted_background::clear_pasted_backgrounds;
pub(crate) use crate::renderer::pasted_background::effective_bg_path;
#[cfg(feature = "hardware-accelerated")]
use crate::renderer::pasted_background::find_pasted_background;
use crate::renderer::pasted_background::read_wallpaper_paste;
use crate::renderer::script_status::SoftwareScriptOutput;
pub(crate) use crate::renderer::tab_ui::move_tab;
use crate::renderer::tab_ui::other_tab_ids;
use crate::renderer::tab_ui::window_close_needs_confirmation;
use crate::scripting::ScriptInput;
use crate::scripting::ScriptOutput;
use crate::scripting::ScriptRuntime;
use crate::scripting::StatusText;
use crate::session;
use crate::window_host::ActionOwner;
use crate::window_host::InputState;
use crate::window_host::Tab;
use crate::window_host::TabId;
use crate::window_host::TabRecordingClose;
use crate::window_host::TabTransfer;
use crate::window_host::WindowMessage;
use crate::window_host::action_owner;
use crate::window_host::report_unhandled_action;

cfg_if::cfg_if! {
    if #[cfg(feature = "hardware-accelerated")] {
        use renderer_hw41::{Renderer, WindowControls};
        use renderer41::{
            TAB_SPARK_INTERVAL, activity_animates, should_suspend_terminal_area,
        };
        use terminal41::VisibleImage;
        use crate::window_host::command_editor_view_for_input_tab;
    }
}

#[cfg(feature = "hardware-accelerated")]
const FRAME_DURATION: Duration = Duration::from_millis(1000 / 60);

/// Ordered window actions sent to the rendering thread. Terminal bells use
/// a separate coalesced notification because the PTY can generate them.
#[derive(Debug)]
pub(crate) enum RenderEvent {
    Resized {
        width: u32,
        height: u32,
    },
    Action(Action),
    SpawnNewTab(session::SessionLaunch, u64),
    SetActiveTab(TabId, u64),
    ReorderTab {
        tab_id: TabId,
        to_idx: usize,
    },
    CloseTab(TabId),
    CloseOtherTabs {
        keep: TabId,
        closing: Vec<TabId>,
    },
    #[cfg(any(target_os = "macos", test))]
    ReviewQuitWindow,
    #[cfg(any(target_os = "macos", test))]
    QuitRecordingsApproved,
    #[cfg(any(target_os = "macos", test))]
    QuitRecordingsCanceled,
    #[cfg(any(target_os = "macos", test))]
    CancelQuitWindow,
    #[cfg(any(target_os = "macos", test))]
    CommitQuitWindow,
    CloseWindowConfirmed(Vec<TabId>),
    CloseWindowConfirmationCanceled,
    CloseWindowAfterRecordings(Vec<TabId>),
    CloseTabAfterRecordings(TabId),
    CloseOtherTabsAfterRecordings {
        keep: TabId,
        closing: Vec<TabId>,
    },
    CancelWindowClose,
    RestoreConfiguredBackground,
    /// The window's DPI scale factor changed (e.g. moved to a different
    /// monitor). The render thread rescales font metrics and re-rasterizes
    /// glyphs.
    ScaleFactorChanged {
        scale_factor: f64,
    },
}

#[derive(Default)]
struct AppliedTitle {
    title: Option<String>,
    tab_position: Option<(usize, usize)>,
    exit_status: Option<String>,
}

pub struct RenderHost {
    #[cfg(feature = "hardware-accelerated")]
    renderer: Option<Renderer>,
    event_rx: mpsc::Receiver<RenderEvent>,
    transfer_rx: mpsc::Receiver<TabTransfer>,
    config_reload: Arc<AtomicBool>,
    proxy: WindowProxy,

    tabs: Vec<Tab>,
    uncommitted_attachments: HashMap<TabId, Weak<Mutex<Option<Tab>>>>,
    pending_departures: usize,
    startup_complete: bool,
    active_tab_id: TabId,
    launch_directory: Option<PathBuf>,
    font_system: FontSystem,

    config: Config,
    requested_dpi_scale: Option<f32>,

    applied_title: AppliedTitle,
    scripts: ScriptRuntime,
    last_script_status_text: Option<StatusText>,
    script_status_generation: u64,
    last_software_script: Option<SoftwareScriptOutput>,
    #[cfg(feature = "hardware-accelerated")]
    last_rendered_tab_id: Option<TabId>,
    #[cfg(feature = "hardware-accelerated")]
    terminal_area_suspended: bool,
    #[cfg(feature = "hardware-accelerated")]
    painted_captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
    #[cfg(feature = "hardware-accelerated")]
    last_visible_images: Arc<[VisibleImage]>,

    /// Last known window size in physical pixels. Updated on Resized events.
    window_size: (u32, u32),
    /// Monotonic counter for real window/grid changes. Tabs record the last
    /// epoch they were resized to so activation can reconcile stale tabs.
    window_resize_epoch: u64,
    initial_font_sync: bool,

    /// Window handle, persisted after the first frame so IME requests
    /// (`set_ime_cursor_area`) can be issued from event handlers.
    window: Option<Arc<Window>>,
    render_thread_handle: Arc<OnceLock<Thread>>,

    /// Last pixel position/size we handed to `set_ime_cursor_area`. Used to
    /// skip redundant calls - winit queues each one to the main thread, so
    /// hammering it every frame would churn without value.
    #[cfg(feature = "hardware-accelerated")]
    ime_cursor_area: Option<(f32, f32, f32, f32)>,

    wallpaper_paste: Option<WallpaperPasteWorker>,
    queued_tab_launches: VecDeque<(session::SessionLaunch, u64)>,
    tab_launch: Option<PendingTabLaunch>,
    input_state: Arc<Mutex<InputState>>,

    should_exit: bool,
    waiting_for_recordings: bool,
    #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
    waiting_for_close_confirmation: bool,
    #[cfg(any(target_os = "macos", test))]
    quit_window: Option<QuitWindow>,
    #[cfg(feature = "hardware-accelerated")]
    launch_presented: bool,
}

#[cfg(feature = "hardware-accelerated")]
static GPU_PREPARATION_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuitWindow {
    Waiting,
    Sessions,
    Recordings,
    Approved,
    Canceled,
    Committed,
}

#[cfg(feature = "hardware-accelerated")]
struct GpuPreparationWorker(Thread);

#[cfg(feature = "hardware-accelerated")]
impl Drop for GpuPreparationWorker {
    fn drop(&mut self) {
        GPU_PREPARATION_WORKERS.fetch_sub(1, Ordering::AcqRel);
        self.0.unpark();
    }
}

#[cfg(feature = "hardware-accelerated")]
fn start_gpu_preparation<T: Send + 'static>(
    prepare: impl FnOnce() -> Option<T> + Send + 'static
) -> std::io::Result<mpsc::Receiver<Option<T>>> {
    const MAX_GPU_PREPARATION_WORKERS: usize = 8;
    let count = GPU_PREPARATION_WORKERS.fetch_add(1, Ordering::AcqRel);
    if count >= MAX_GPU_PREPARATION_WORKERS {
        GPU_PREPARATION_WORKERS.fetch_sub(1, Ordering::AcqRel);
        return Err(std::io::Error::other(
            "too many GPU preparations are still running",
        ));
    }
    let worker = GpuPreparationWorker(std::thread::current());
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

#[cfg(feature = "hardware-accelerated")]
fn captured_selection_changed(
    old: &Option<Arc<terminal41::selection::CapturedSelection>>,
    new: &Option<Arc<terminal41::selection::CapturedSelection>>,
) -> bool {
    match (old, new) {
        (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
        (None, None) => false,
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalFrameSource {
    Live,
    NewCapture,
    PreviousPresentation,
    ChromeOnly,
}

pub(crate) struct PreparedTerminalFrame {
    pub(crate) scene: session::PresentedTerminalScene,
    pub(crate) captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
    source: TerminalFrameSource,
}

impl PreparedTerminalFrame {
    pub(crate) fn mode(&self) -> TerminalFrameMode {
        match self.source {
            TerminalFrameSource::Live => TerminalFrameMode::Live,
            TerminalFrameSource::PreviousPresentation => TerminalFrameMode::Frozen {
                refresh_rows: false,
            },
            TerminalFrameSource::NewCapture | TerminalFrameSource::ChromeOnly => {
                TerminalFrameMode::Frozen { refresh_rows: true }
            }
        }
    }

    pub(crate) fn commit_if_presented(
        &self,
        route: &session::SessionRoute,
        presented: bool,
    ) {
        if presented
            && matches!(
                self.source,
                TerminalFrameSource::Live | TerminalFrameSource::NewCapture
            )
        {
            route.commit_presentation(self.scene.clone());
        }
    }
}

pub(crate) fn prepare_terminal_frame(
    incoming: &Arc<terminal41::TermSnapshot>,
    route: &session::SessionRoute,
    terminal: &Mutex<terminal41::Terminal>,
    row_pitch: impl FnOnce(&terminal41::TermSnapshot) -> f32,
    script_status: Option<(&StatusText, u64)>,
) -> Option<PreparedTerminalFrame> {
    let (mut scene, source) = if incoming.synchronized_update_active {
        let (scene, is_new) =
            session::scene_for_synchronized_update(incoming, route.presented.lock().clone());
        if let Some(mut scene) = scene {
            scene.snapshot = Arc::new(renderer41::frame_state::suspended_terminal_snapshot(
                &scene.snapshot,
                incoming,
            ));
            let source = if is_new {
                TerminalFrameSource::NewCapture
            } else {
                TerminalFrameSource::PreviousPresentation
            };
            (scene, source)
        } else {
            (
                session::PresentedTerminalScene {
                    snapshot: Arc::new(renderer41::frame_state::initial_synchronized_snapshot(
                        incoming,
                    )),
                    images: Arc::new([]),
                    blink_sampled_at: Instant::now(),
                },
                TerminalFrameSource::ChromeOnly,
            )
        }
    } else {
        let terminal = terminal.lock();
        if !terminal.matches_render_snapshot(incoming) {
            return None;
        }
        let sampled_at = Instant::now();
        let images = terminal41::view::visible_image_sources_at_pitch(
            terminal.active(),
            terminal.viewport(),
            terminal.cell_height(),
            terminal.cell_width(),
            row_pitch(incoming),
            terminal.kitty_images(),
            terminal.palette(),
            sampled_at,
        )
        .collect();
        let mut snapshot = incoming.clone();
        if let Some(prompt) = sticky_prompt::row_snapshot(&terminal, incoming) {
            apply_sticky_prompt(Arc::make_mut(&mut snapshot), Some(prompt));
        }
        (
            session::PresentedTerminalScene {
                snapshot,
                images,
                blink_sampled_at: sampled_at,
            },
            TerminalFrameSource::Live,
        )
    };
    if let Some((status, generation)) = script_status
        && scene.snapshot.status_line_row.is_some()
    {
        script_status::apply_script_status_line(
            Arc::make_mut(&mut scene.snapshot),
            Some(status),
            generation,
        );
    }
    let captured_selection = session::captured_selection_for_scene(route, &scene);
    Some(PreparedTerminalFrame {
        scene,
        source,
        captured_selection,
    })
}

const TAB_LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TAB_LAUNCH_WORKERS: usize = 8;
static TAB_LAUNCH_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn tab_launch_cleanup_pending() -> bool {
    TAB_LAUNCH_WORKERS.load(Ordering::Acquire) != 0
}

struct TabLaunchWorker<'a>(&'a AtomicUsize);

impl<'a> TabLaunchWorker<'a> {
    fn acquire(workers: &'a AtomicUsize) -> std::io::Result<Self> {
        workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_TAB_LAUNCH_WORKERS).then_some(count + 1)
            })
            .map_err(|_| std::io::Error::other("too many tab setups are still running"))?;
        Ok(Self(workers))
    }
}

impl Drop for TabLaunchWorker<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PendingTabLaunch {
    focus_request: u64,
    deadline: Instant,
    canceled: Arc<AtomicBool>,
    result: mpsc::Receiver<(Instant, std::io::Result<session::Session>)>,
}

impl Drop for PendingTabLaunch {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}

fn spawn_tab_launch_worker(
    worker: TabLaunchWorker<'static>,
    focus_request: u64,
    deadline: Instant,
    wake: Arc<OnceLock<Thread>>,
    prepare: impl FnOnce(&dyn Fn() -> std::io::Result<()>) -> std::io::Result<session::Session>
    + Send
    + 'static,
) -> std::io::Result<PendingTabLaunch> {
    let (finished, result) = mpsc::sync_channel(1);
    let canceled = Arc::new(AtomicBool::new(false));
    let worker_canceled = canceled.clone();
    std::thread::Builder::new()
        .name("tab-session".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let check_running = || {
                    if worker_canceled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    } else {
                        Ok(())
                    }
                };
                check_running()?;
                prepare(&check_running)
            }))
            .unwrap_or_else(|_| Err(std::io::Error::other("tab setup panicked")));
            let finished_at = Instant::now();
            if finished_at < deadline && !worker_canceled.load(Ordering::Acquire) {
                let _ = finished.send((finished_at, result));
                drop(worker);
                crate::unpark_thread_if_started(&wake);
            }
        })?;
    Ok(PendingTabLaunch {
        focus_request,
        deadline,
        canceled,
        result,
    })
}

// ---------------------------------------------------------------------------
// PTY processing runs on a separate thread. Each byte chunk is parsed and
// applied under the terminal lock; effects are delivered after releasing it.
// ---------------------------------------------------------------------------

impl RenderHost {
    pub fn new(
        event_rx: mpsc::Receiver<RenderEvent>,
        transfer_rx: mpsc::Receiver<TabTransfer>,
        config_reload: Arc<AtomicBool>,
        proxy: WindowProxy,
        font_system: FontSystem,
        config: Config,
        input_state: Arc<Mutex<InputState>>,
        render_thread_handle: Arc<OnceLock<Thread>>,
        initial_tab_id: TabId,
        launch_directory: Option<PathBuf>,
    ) -> Self {
        let scripts = ScriptRuntime::discover(
            config41::scripts_dir_path(),
            &config.script_permissions,
            render_thread_handle.clone(),
        );
        Self {
            #[cfg(feature = "hardware-accelerated")]
            renderer: None,
            event_rx,
            transfer_rx,
            config_reload,
            proxy,
            tabs: Vec::new(),
            uncommitted_attachments: HashMap::new(),
            pending_departures: 0,
            startup_complete: false,
            active_tab_id: initial_tab_id,
            launch_directory,
            font_system,
            requested_dpi_scale: config.dpi_scale,
            config,
            applied_title: AppliedTitle::default(),
            scripts,
            last_script_status_text: None,
            script_status_generation: 1,
            last_software_script: None,
            #[cfg(feature = "hardware-accelerated")]
            last_rendered_tab_id: None,
            #[cfg(feature = "hardware-accelerated")]
            terminal_area_suspended: false,
            #[cfg(feature = "hardware-accelerated")]
            painted_captured_selection: None,
            #[cfg(feature = "hardware-accelerated")]
            last_visible_images: Arc::new([]),
            window_size: (0, 0),
            window_resize_epoch: 0,
            initial_font_sync: true,
            window: None,
            render_thread_handle,
            #[cfg(feature = "hardware-accelerated")]
            ime_cursor_area: None,
            wallpaper_paste: None,
            queued_tab_launches: VecDeque::new(),
            tab_launch: None,
            input_state,
            should_exit: false,
            waiting_for_recordings: false,
            #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
            waiting_for_close_confirmation: false,
            #[cfg(any(target_os = "macos", test))]
            quit_window: None,
            #[cfg(feature = "hardware-accelerated")]
            launch_presented: false,
        }
    }

    // -- Main loop ----------------------------------------------------------

    pub fn run(
        &mut self,
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        startup_release_rx: mpsc::Receiver<Vec<Tab>>,
        start_time: Instant,
        app_started: Instant,
    ) -> Result<(), &'static str> {
        self.window = Some(window.clone());
        self.sync_input_state();

        // Apply DPI scale factor: honour the config override if set,
        // otherwise use the monitor's native scale.
        let scale = self
            .config
            .dpi_scale
            .map(|s| s as f64)
            .unwrap_or_else(|| window.scale_factor());
        if scale != 1.0 {
            self.font_system.set_scale_factor(scale as f32);
        }

        let initial_size = window.inner_size();
        self.window_size = (initial_size.width, initial_size.height);
        self.font_system
            .wake_when_fonts_ready(std::thread::current());
        self.handle_resize();

        cfg_if::cfg_if! {
            if #[cfg(feature = "hardware-accelerated")] {
                self.run_hardware_loop(window, display, startup_release_rx, start_time, app_started)
            } else {
                let _ = (display, start_time, app_started);
                info!("hardware acceleration disabled; using software rendering");
                self.run_software_loop(&startup_release_rx);
                Ok(())
            }
        }
    }

    #[cfg(feature = "hardware-accelerated")]
    fn run_hardware_loop(
        &mut self,
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        startup_release_rx: mpsc::Receiver<Vec<Tab>>,
        start_time: Instant,
        app_started: Instant,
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
            error!("gpu: initialization failed; continuing with software rendering");
            self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
            self.run_software_frames();
            return Ok(());
        };

        prepared.subscribe_device_loss(&self.render_thread_handle);
        #[cfg(target_os = "macos")]
        let surface = {
            let (reply, result) = mpsc::sync_channel(1);
            self.proxy.send_event(WindowMessage::PrepareStartupSurface {
                factory: prepared.surface_factory(),
                reply,
            });
            match result.recv() {
                Ok(Some(surface)) => surface,
                Ok(None) => {
                    self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
                    self.run_software_frames();
                    return Ok(());
                }
                Err(_) => return Ok(()),
            }
        };
        let (reply, released) = mpsc::sync_channel(1);
        self.proxy
            .send_event(WindowMessage::ReleaseStartupSurface { reply });
        if released.recv().is_err() {
            return Ok(());
        }
        if let Some(pasted) = find_pasted_background()
            && self.config.background_image.is_some()
        {
            info!(
                "background: pasted image at {} overrides config background_image; clear it via \
                 Ctrl+Shift+Backspace to revert",
                pasted.display()
            );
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
        let Some(renderer) = renderer else {
            self.restore_software_renderer();
            return Ok(());
        };
        self.renderer = Some(renderer);
        self.update_background(effective_bg_path(&self.config), false);

        let mut frames = 0u64;
        let mut first_frame = true;
        let mut last_frame_time = Instant::now();
        loop {
            if !first_frame {
                self.wait_for_work(self.next_render_wait(last_frame_time.elapsed()));
            }
            last_frame_time = Instant::now();
            first_frame = false;

            self.sync_loaded_font_metrics();

            self.drain_render_events();
            self.drain_transfers();
            self.drain_child_exit_notifications();
            self.reload_config_if_requested();
            if self.should_exit {
                break;
            }
            if self
                .renderer
                .as_ref()
                .is_some_and(Renderer::lost_device_or_surface)
            {
                self.restore_software_renderer();
                return Ok(());
            }
            self.renderer.as_mut().unwrap().advance_background_frame();
            self.render_frame();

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

    /// Manage sessions and scripts while the window thread presents frames.
    #[cfg(not(feature = "hardware-accelerated"))]
    fn run_software_loop(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
    ) {
        self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
        let Ok(tabs) = startup_release_rx.recv() else {
            return;
        };
        self.accept_startup_tabs(tabs);
        self.run_software_frames();
    }

    #[cfg(feature = "hardware-accelerated")]
    fn restore_software_renderer(&mut self) {
        warn!("GPU surface or device unavailable; continuing with software rendering");
        self.renderer = None;
        self.last_visible_images = Arc::new([]);
        self.proxy
            .send_event(WindowMessage::RestoreSoftwareRenderer(Box::new(
                self.font_system.fork(),
            )));
        self.run_software_frames();
    }

    fn run_software_frames(&mut self) {
        self.sync_software_layout();
        self.update_background(effective_bg_path(&self.config), false);

        while self.software_tick() {
            self.wait_for_work(None);
        }
    }

    #[cfg(feature = "hardware-accelerated")]
    fn prepare_gpu<T: Send + 'static>(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
        prepare: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let preparation = start_gpu_preparation(prepare);
        self.proxy.send_event(WindowMessage::TakeStartupTabs);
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
            if !self.waiting_for_recordings
                && !self.waiting_for_close_confirmation
                && !self.quit_window_pending()
            {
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

    fn wait_for_work(
        &self,
        frame_wait: Option<Duration>,
    ) {
        match frame_wait.into_iter().chain(self.tab_launch_wait()).min() {
            Some(duration) => std::thread::park_timeout(duration),
            None => std::thread::park(),
        }
    }

    fn software_tick(&mut self) -> bool {
        self.drain_render_events();
        self.drain_transfers();
        self.drain_child_exit_notifications();
        if self.should_exit {
            return false;
        }

        self.reload_config_if_requested();
        self.sync_loaded_font_metrics();
        if let Some(active_idx) = self
            .tabs
            .iter()
            .position(|tab| tab.id == self.active_tab_id)
        {
            let script = self.sync_scripts(active_idx);
            self.sync_window_title(&script);
            self.update_script_status(&script);
            let display = SoftwareScriptOutput {
                tab_id: self.active_tab_id,
                title: script.title,
                status: script.status_text,
                generation: self.script_status_generation,
            };
            if self.last_software_script.as_ref() != Some(&display) {
                self.proxy
                    .send_event(WindowMessage::SoftwareScriptOutput(display.clone()));
                self.last_software_script = Some(display);
            }
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        true
    }

    pub(crate) fn drain_render_events(&mut self) {
        self.finish_wallpaper_paste();
        let mut pending_resize = None;
        while !self.should_exit {
            match self.event_rx.try_recv() {
                Ok(event @ RenderEvent::Resized { .. }) => pending_resize = Some(event),
                Ok(event) => {
                    if let Some(resize) = pending_resize.take() {
                        self.handle_render_event(&resize);
                    }
                    self.handle_render_event(&event);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.should_exit = true;
                }
            }
        }
        if let Some(resize) = pending_resize.filter(|_| !self.should_exit) {
            self.handle_render_event(&resize);
        }
        let bell = self.input_state.lock().pending_bell.take();
        if let Some(tab_id) = bell.filter(|_| !self.should_exit) {
            self.handle_bell(tab_id);
        }
        if !self.should_exit && self.can_advance_tab_launches() {
            self.advance_tab_launches();
        }
    }

    pub(crate) fn accept_startup_tabs(
        &mut self,
        startup_tabs: Vec<Tab>,
    ) {
        self.tabs = startup_tabs;
        self.startup_complete = true;
        if self.tabs.is_empty() {
            self.sync_input_state();
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab_id) {
            self.active_tab_id = self.tabs[0].id;
        }
        self.sync_tab_font_dimensions();
        self.sync_input_state();
        self.sync_active_input_tab();
    }

    pub(crate) fn drain_child_exit_notifications(&mut self) {
        let launch_pending = self.tab_launch.is_some() || !self.queued_tab_launches.is_empty();
        while !self.should_exit
            && let Some(tab) = self.tabs.iter().find(|tab| {
                !self.has_uncommitted_attachment(tab.id)
                    && (self.tabs.len() != 1
                        || (!self.waiting_for_recordings
                            && !self.quit_window_pending()
                            && self.pending_departures == 0
                            && (tab.route.retain_on_exit || !launch_pending)))
                    && tab.route.exited.load(Ordering::Acquire)
                    && (tab.route.output_drained.load(Ordering::Acquire)
                        || tab.terminal_thread.has_failed())
                    && !tab.route.reported_exit.swap(true, Ordering::AcqRel)
            })
        {
            self.handle_child_exited(tab.id);
        }
    }

    pub(crate) fn drain_transfers(&mut self) {
        while !self.should_exit
            && let Ok(transfer) = self.transfer_rx.try_recv()
        {
            match transfer {
                TabTransfer::Detach(id) => {
                    if self.waiting_for_recordings {
                        self.proxy
                            .send_lifecycle_event(WindowLifecycleEvent::TabDetached(id, None));
                        continue;
                    }
                    let tab = self.tabs.iter().position(|tab| tab.id == id).map(|idx| {
                        self.pending_departures += 1;
                        let restore = crate::window_host::TabRestore {
                            before: self.tabs.get(idx + 1).map(|tab| tab.id),
                            was_active: self.active_tab_id == id,
                        };
                        let tab = self.take_tab(idx, false);
                        self.sync_after_tabs_removed(idx);
                        crate::window_host::DetachedTab { tab, restore }
                    });
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::TabDetached(id, tab));
                }
                TabTransfer::Attach {
                    tab,
                    before,
                    focus_generation,
                    recover_on_stop,
                } => {
                    let Some(mut attached) = tab.lock().take() else {
                        continue;
                    };
                    attached.window_sync_epoch = self.window_resize_epoch;
                    let id = attached.id;
                    if recover_on_stop {
                        self.uncommitted_attachments
                            .retain(|_, slot| slot.strong_count() != 0);
                        self.uncommitted_attachments
                            .insert(id, Arc::downgrade(&tab));
                    }
                    let idx = before
                        .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
                        .unwrap_or(self.tabs.len());
                    self.tabs.insert(idx, attached);
                    let attached = &self.tabs[idx];
                    // The source can already have adopted a higher scrollback
                    // limit before this renderer receives its reload event.
                    let latest = config();
                    grid::apply_tab_settings(attached, &latest);
                    if self.current_window_grid_size().is_none() {
                        update_terminal_cell_dimensions(attached, &self.font_system);
                    }
                    let activated_at = {
                        let state = self.input_state.lock();
                        let generation = state.tab_focus_generation;
                        if self.tabs.len() == 1 || focus_generation == Some(generation) {
                            self.active_tab_id = id;
                            Some(generation)
                        } else {
                            None
                        }
                    };
                    self.recalculate_grid_size();
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::TabAttached {
                            id,
                            activated_at,
                        });
                }
                TabTransfer::FinishDetach => {
                    self.pending_departures -= 1;
                    self.should_exit = self.tabs.is_empty() && self.pending_departures == 0;
                }
                TabTransfer::Close(id) => {
                    if let Some(idx) = self.tabs.iter().position(|tab| tab.id == id) {
                        self.close_tab(idx);
                    }
                }
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn active_tab_for_test(&self) -> Option<TabId> {
        self.active_tab().map(|tab| tab.id)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn pending_departures_for_test(&self) -> usize {
        self.pending_departures
    }

    #[cfg(all(test, unix))]
    pub(crate) fn is_stopping_for_test(&self) -> bool {
        self.should_exit
    }

    fn reload_config_if_requested(&mut self) {
        if self.config_reload.swap(false, Ordering::Acquire) {
            self.reload_config();
        }
    }

    fn sync_loaded_font_metrics(&mut self) {
        let old_pitch = (self.font_system.cell_width, self.font_system.cell_height);
        if !self.font_system.sync_loaded_fonts() {
            return;
        }
        let cell_width = self.font_system.cell_width;
        let cell_height = self.font_system.cell_height;
        if std::mem::take(&mut self.initial_font_sync) && old_pitch != (cell_width, cell_height) {
            self.proxy.send_event(WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter: self.config.gutter,
            });
        }

        self.reset_glyph_atlas();
        self.sync_tab_font_dimensions();
        self.sync_input_state();
        self.sync_software_layout();
    }

    #[cfg(feature = "hardware-accelerated")]
    fn next_render_wait(
        &self,
        last_frame_duration: Duration,
    ) -> Option<Duration> {
        let Some(renderer) = self.renderer.as_ref() else {
            return Some(Duration::ZERO);
        };
        if renderer.surface_occluded() || renderer.frame_retry_wait().is_some() {
            return renderer.frame_retry_wait();
        }
        let bell = renderer.visual_bell_needs_frame();
        let tab = self.active_tab()?;
        let output = tab.snapshot_output.lock();
        let snap = output.output_buffer();
        let cursor_blinks = snap.cursor.is_some() && snap.cursor_style.blink;
        let synchronized = self.terminal_area_suspended || snap.synchronized_update_active;
        drop(output);
        let spark = self.tabs.iter().any(|tab| {
            activity_animates(tab.snapshot_output.lock().output_buffer().activity.as_ref())
        });
        let image = self
            .last_visible_images
            .iter()
            .filter(|_| !self.terminal_area_suspended)
            .filter_map(|image| image.next_frame_in)
            .min();
        terminal_blink_wait(
            synchronized,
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

    fn sync_software_layout(&self) {
        #[cfg(feature = "hardware-accelerated")]
        if self.renderer.is_some() {
            return;
        }
        self.proxy.send_event(WindowMessage::SoftwareLayout {
            fonts: Box::new(self.font_system.fork()),
            gutter: self.config.gutter,
            new_tab_text: self.config.new_tab_text.clone(),
        });
    }

    // -- Event dispatch -----------------------------------------------------

    fn handle_render_event(
        &mut self,
        event: &RenderEvent,
    ) {
        match event {
            RenderEvent::Resized { width, height } => {
                self.window_size = (*width, *height);
                self.handle_resize();
            }
            RenderEvent::Action(action) => {
                self.run_action(*action);
            }
            RenderEvent::SpawnNewTab(launch, focus_request) => {
                if self.queued_tab_launches.len() < 128 {
                    self.queued_tab_launches
                        .push_back((launch.clone(), *focus_request));
                } else {
                    self.report_tab_launch_failure(
                        *focus_request,
                        std::io::Error::other("too many pending tabs"),
                    );
                }
            }
            RenderEvent::SetActiveTab(tab_id, focus_request) => {
                if let Some(idx) = self.tabs.iter().position(|tab| tab.id == *tab_id) {
                    self.activate_tab_idx(idx);
                }
                self.proxy.send_event(WindowMessage::SetActiveInputTab {
                    tab_id: self.active_tab().map(|tab| tab.id),
                    focus_request: Some(*focus_request),
                });
            }
            RenderEvent::ReorderTab { tab_id, to_idx } => {
                let Some(from_idx) = self.tabs.iter().position(|tab| tab.id == *tab_id) else {
                    return;
                };
                if move_tab(&mut self.tabs, from_idx, *to_idx) {
                    self.sync_input_state();
                }
            }
            RenderEvent::CloseOtherTabs { keep, closing } => {
                if self.quit_window_pending() {
                    self.cancel_tab_closures(closing.to_vec());
                    return;
                }
                let Some(other_ids) = other_tab_ids(self.tabs.iter().map(|tab| tab.id), *keep)
                else {
                    self.cancel_tab_closures(closing.to_vec());
                    return;
                };
                let (accepted, rejected): (Vec<_>, Vec<_>) = closing
                    .iter()
                    .copied()
                    .partition(|id| other_ids.contains(id));
                if !rejected.is_empty() {
                    self.cancel_tab_closures(rejected);
                }
                if !accepted.is_empty() {
                    self.request_tab_recording_close(TabRecordingClose::OtherTabs {
                        keep: *keep,
                        tabs: accepted,
                    });
                }
            }
            RenderEvent::CloseOtherTabsAfterRecordings { keep, closing } => {
                self.waiting_for_recordings = false;
                self.close_selected_tabs(*keep, closing);
                #[cfg(any(target_os = "macos", test))]
                self.continue_quit_window();
            }
            #[cfg(any(target_os = "macos", test))]
            RenderEvent::ReviewQuitWindow => {
                self.quit_window = Some(QuitWindow::Waiting);
                self.continue_quit_window();
            }
            #[cfg(any(target_os = "macos", test))]
            RenderEvent::QuitRecordingsApproved => {
                if self.quit_window == Some(QuitWindow::Recordings) {
                    self.quit_window = Some(QuitWindow::Approved);
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::QuitWindowApproved);
                }
            }
            #[cfg(any(target_os = "macos", test))]
            RenderEvent::QuitRecordingsCanceled => self.cancel_quit_window(),
            #[cfg(any(target_os = "macos", test))]
            RenderEvent::CancelQuitWindow => self.quit_window = None,
            #[cfg(any(target_os = "macos", test))]
            RenderEvent::CommitQuitWindow => {
                if self.quit_window == Some(QuitWindow::Approved) {
                    self.quit_window = Some(QuitWindow::Committed);
                    self.waiting_for_recordings = true;
                    self.proxy.send_event(WindowMessage::FinalizeQuitRecordings(
                        self.tabs.iter().map(|tab| tab.id).collect(),
                    ));
                }
            }
            RenderEvent::CloseWindowConfirmed(tabs) => {
                #[cfg(any(target_os = "macos", test))]
                match self.quit_window {
                    Some(QuitWindow::Sessions) => {
                        self.review_quit_sessions(Some(tabs));
                        return;
                    }
                    None | Some(QuitWindow::Waiting) => {}
                    Some(_) => return,
                }
                self.request_close_window(Some(tabs));
            }
            RenderEvent::CloseWindowConfirmationCanceled => {
                #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
                {
                    self.waiting_for_close_confirmation = false;
                }
                #[cfg(any(target_os = "macos", test))]
                self.cancel_quit_window();
            }
            RenderEvent::CloseWindowAfterRecordings(tabs) => {
                self.waiting_for_recordings = false;
                let has_later_tabs = self.tabs.iter().any(|tab| !tabs.contains(&tab.id));
                for idx in (0..self.tabs.len()).rev() {
                    let id = self.tabs[idx].id;
                    if tabs.contains(&id) && !self.has_uncommitted_attachment(id) {
                        self.take_tab(idx, true);
                    }
                }
                if has_later_tabs {
                    self.sync_after_tabs_removed(0);
                    #[cfg(any(target_os = "macos", test))]
                    self.continue_quit_window();
                } else {
                    self.should_exit = true;
                }
            }
            RenderEvent::CloseTabAfterRecordings(id) => {
                self.waiting_for_recordings = false;
                if let Some(idx) = self.tabs.iter().position(|tab| tab.id == *id) {
                    self.close_tab(idx);
                }
                #[cfg(any(target_os = "macos", test))]
                self.continue_quit_window();
            }
            RenderEvent::CancelWindowClose => {
                #[cfg(any(target_os = "macos", test))]
                self.cancel_quit_window();
                self.waiting_for_recordings = false;
                self.sync_active_input_tab();
            }
            RenderEvent::RestoreConfiguredBackground => self.restore_configured_background(),
            RenderEvent::CloseTab(tab_id) => {
                if self.quit_window_pending() {
                    self.cancel_tab_closures(vec![*tab_id]);
                    return;
                }
                if self.tabs.iter().any(|tab| tab.id == *tab_id) {
                    if self.tabs.len() == 1 && !self.waiting_for_recordings {
                        self.request_close_window(None);
                    } else {
                        self.request_tab_recording_close(TabRecordingClose::Tab(*tab_id));
                    }
                } else {
                    self.cancel_tab_closures(vec![*tab_id]);
                }
            }
            RenderEvent::ScaleFactorChanged { scale_factor } => {
                self.handle_scale_factor_changed(*scale_factor);
            }
        }
    }

    #[cfg(feature = "hardware-accelerated")]
    fn update_ime_cursor_area(
        &mut self,
        new_area: Option<(f32, f32, f32, f32)>,
    ) {
        let (Some(window), Some(new_area)) = (self.window.as_ref(), new_area) else {
            return;
        };
        if self.ime_cursor_area == Some(new_area) {
            return;
        }
        self.ime_cursor_area = Some(new_area);

        let (x, y, cell_w, cell_h) = new_area;
        window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(x as f64, y as f64),
            winit::dpi::PhysicalSize::new(cell_w as f64, cell_h as f64),
        );
    }

    // -- Actions ------------------------------------------------------------

    fn run_action(
        &mut self,
        action: Action,
    ) {
        // The window thread only forwards what it does not own, so anything
        // arriving here should be render-owned. Checking rather than listing
        // the window's actions in a do-nothing arm is what keeps a new action
        // from falling between the two dispatch sites unnoticed.
        if action_owner(action) != ActionOwner::Render {
            report_unhandled_action(action, ActionOwner::Window);
            return;
        }

        match action {
            Action::CloseWindow if !self.quit_window_pending() => self.request_close_window(None),
            Action::CloseWindow => {}
            Action::PasteAsBackground => {
                self.handle_paste_as_background();
            }
            Action::ClearPastedBackground => {
                self.handle_clear_pasted_background();
            }
            // Render-owned but without a handler yet.
            unhandled => report_unhandled_action(unhandled, ActionOwner::Render),
        }
    }

    // -- Background-image actions ------------------------------------------

    fn handle_paste_as_background(&mut self) {
        if self.wallpaper_paste.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let (release_staging, staging_released) = mpsc::channel();
        let render_thread = std::thread::current();
        let generation = begin_wallpaper_paste();
        let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_canceled = canceled.clone();
        let worker = std::thread::Builder::new()
            .name("wallpaper-paste".into())
            .spawn(move || {
                let result = read_wallpaper_paste(generation, &worker_canceled);
                let staging = result
                    .as_ref()
                    .ok()
                    .map(|paste| paste.file.retain_staging());
                let _ = sender.send(result);
                render_thread.unpark();
                if let Some(staging) = staging {
                    let _ = staging_released.recv();
                    drop(staging);
                }
            });
        if worker.is_ok() {
            self.wallpaper_paste = Some(WallpaperPasteWorker {
                result: Some(receiver),
                canceled,
                _release_staging: release_staging,
            });
        }
    }

    fn finish_wallpaper_paste(&mut self) {
        let Some(worker) = &mut self.wallpaper_paste else {
            return;
        };
        let result = match worker.result.as_ref().unwrap().try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(std::io::Error::other("wallpaper worker stopped"))
            }
        };
        worker.result = None;
        if let Err(error) = result.and_then(|paste| self.commit_wallpaper_paste(paste)) {
            warn!("paste-as-background: {error}");
            self.fire_ui_bell();
        }
        self.wallpaper_paste = None;
    }

    fn commit_wallpaper_paste(
        &mut self,
        paste: PreparedWallpaperPaste,
    ) -> std::io::Result<()> {
        let PreparedWallpaperPaste {
            file,
            playback,
            first,
        } = paste;
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            return renderer.commit_background(
                file.destination().to_path_buf(),
                self.config.background_opacity,
                playback.clone(),
                first,
                || file.save(&playback).map(|path| path.is_some()),
            );
        }
        if let Some(path) = file.save(&playback)? {
            self.proxy
                .send_event(WindowMessage::PreparedSoftwareBackground {
                    path,
                    opacity: self.config.background_opacity,
                    playback,
                    first,
                });
        }
        Ok(())
    }

    fn handle_clear_pasted_background(&mut self) {
        if let Err(error) = clear_pasted_backgrounds() {
            warn!("could not clear pasted wallpaper: {error}");
            self.fire_ui_bell();
            return;
        }
        self.restore_configured_background();
        self.proxy.pasted_background_cleared();
    }

    fn restore_configured_background(&mut self) {
        self.update_background(self.config.background_image.clone(), false);
    }

    fn update_background(
        &mut self,
        path: Option<PathBuf>,
        replace: bool,
    ) {
        let opacity = self.config.background_opacity;
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            if replace {
                renderer.replace_background(path.as_deref(), opacity);
            } else {
                renderer.set_background(path.as_deref(), opacity);
            }
            return;
        }
        let background = path.map(|path| {
            let playback =
                image41::background::BackgroundPlayback::open_with_activity(&path, replace, false)
                    .inspect_err(|error| {
                        warn!("background image: cannot open {}: {error}", path.display())
                    })
                    .ok();
            (path, playback)
        });
        self.proxy.send_event(WindowMessage::SoftwareBackground {
            background,
            opacity,
            replace,
        });
    }

    /// Trigger the visual bell + urgent-attention paths that the configured
    /// bell mode would normally only fire for app-emitted BELs. UI-driven
    /// failures (paste-as-background with no image, etc.) get this
    /// regardless of `bell = "off"`: the user clicked something and got no
    /// feedback otherwise. The terminal bell config governs *app* bells,
    /// not UI errors that the user themselves initiated.
    fn fire_ui_bell(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.notify_bell();
            return;
        }
        self.proxy.send_event(WindowMessage::SoftwareBell);
    }

    fn reset_glyph_atlas(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.reset_glyph_atlas();
        }
    }

    // -- DPI scaling ---------------------------------------------------------

    fn handle_scale_factor_changed(
        &mut self,
        scale_factor: f64,
    ) {
        // When the user has a fixed dpi_scale, ignore system scale changes.
        if self.config.dpi_scale.is_some() {
            return;
        }
        self.font_system.set_scale_factor(scale_factor as f32);
        self.reset_glyph_atlas();
        self.sync_tab_font_dimensions();
        self.sync_software_layout();
    }

    // -- Resize -------------------------------------------------------------

    fn handle_resize(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            let (width, height) = self.window_size;
            renderer.resize(winit::dpi::PhysicalSize::new(width, height));
        }
        self.recalculate_grid_size();
    }

    fn recalculate_grid_size(&mut self) {
        if let Some((cols, rows)) = self.current_window_grid_size() {
            self.window_resize_epoch += 1;
            let epoch = self.window_resize_epoch;
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|tab| tab.id == self.active_tab_id)
            {
                resize_tab_to_grid(tab, cols, rows, &self.font_system);
                tab.window_sync_epoch = epoch;
            }
        }
        self.sync_input_state();
    }

    fn current_window_grid_size(&self) -> Option<(u32, u32)> {
        let (width, height) = self.window_size;
        if width == 0 || height == 0 {
            return None;
        }
        let gutter_px = if self.config.gutter {
            compute_gutter_width(self.font_system.cell_width)
        } else {
            0
        };
        let usable_width = width.saturating_sub(gutter_px);
        let tab_bar_px = renderer41::layout::tab_bar_height(self.font_system.cell_height);
        let usable_height = height.saturating_sub(tab_bar_px);
        Some(
            self.font_system
                .grid_dimensions(usable_width, usable_height),
        )
    }

    // -- Tab management -----------------------------------------------------

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == self.active_tab_id)
    }

    fn can_advance_tab_launches(&self) -> bool {
        !self.waiting_for_recordings && !self.quit_window_pending()
    }

    fn tab_launch_wait(&self) -> Option<Duration> {
        let pending = self.tab_launch.as_ref()?;
        self.can_advance_tab_launches()
            .then(|| pending.deadline.saturating_duration_since(Instant::now()))
    }

    fn advance_tab_launches(&mut self) {
        if let Some(pending) = &self.tab_launch {
            let result = match pending.result.try_recv() {
                Ok((finished_at, result)) if finished_at < pending.deadline => result,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.deadline => return,
                Err(mpsc::TryRecvError::Disconnected) if Instant::now() < pending.deadline => {
                    Err(std::io::Error::other("tab setup worker stopped"))
                }
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "tab setup timed out",
                )),
            };
            let focus_request = pending.focus_request;
            self.tab_launch.take();
            match result {
                Ok(session) => self.install_new_tab(session, focus_request),
                Err(error) => self.report_tab_launch_failure(focus_request, error),
            }
        }
        while let Some((launch, focus_request)) = self.queued_tab_launches.pop_front() {
            match self.start_tab_launch(launch, focus_request) {
                Ok(pending) => {
                    self.tab_launch = Some(pending);
                    break;
                }
                Err(error) => self.report_tab_launch_failure(focus_request, error),
            }
        }
    }

    fn report_tab_launch_failure(
        &self,
        focus_request: u64,
        error: std::io::Error,
    ) {
        self.proxy.send_event(WindowMessage::NewInputTabFailed {
            focus_request,
            tab_id: self.active_tab().map(|tab| tab.id),
            error,
        });
    }

    fn start_tab_launch(
        &self,
        launch: session::SessionLaunch,
        focus_request: u64,
    ) -> std::io::Result<PendingTabLaunch> {
        let worker = TabLaunchWorker::acquire(&TAB_LAUNCH_WORKERS)?;
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        let id = session::next_tab_id();
        let (cols, rows) = self
            .current_window_grid_size()
            .unwrap_or((INITIAL_COLS, INITIAL_ROWS));
        let mut session_config = self.config.clone();
        session_config.command_editor.enabled =
            self.input_state.lock().command_editor_config.enabled;
        let launch_directory = self.launch_directory.clone();
        let resize_epoch = self.window_resize_epoch;
        let fonts = self.font_system.fork();
        let wake = self.render_thread_handle.clone();
        let events = self.proxy.event_sender();
        spawn_tab_launch_worker(
            worker,
            focus_request,
            deadline,
            wake.clone(),
            move |check_running| {
                let launch = launch.prepare()?;
                check_running()?;
                session::spawn_session(
                    session::SessionRequest {
                        id,
                        cols,
                        rows,
                        scrollback_lines: session_config.scrollback_lines,
                        cwd: launch.cwd.or(launch_directory),
                        command: None,
                        environment: launch.environment,
                        umask: launch.umask,
                        window_sync_epoch: resize_epoch,
                    },
                    &session_config,
                    &fonts,
                    wake,
                    events,
                )
            },
        )
    }

    fn install_new_tab(
        &mut self,
        session: session::Session,
        focus_request: u64,
    ) {
        let id = session.tab.id;
        let latest = config();
        grid::apply_tab_settings(&session.tab, &latest);
        update_terminal_cell_dimensions(&session.tab, &self.font_system);
        self.tabs.push(session.tab);
        let foreground = {
            let state = self.input_state.lock();
            let foreground = state.tab_focus_generation == focus_request;
            if foreground {
                self.active_tab_id = id;
            }
            foreground
        };
        if foreground {
            self.recalculate_grid_size();
        } else {
            self.sync_input_state();
        }

        // The window thread installs the input endpoint and sets visibility
        // before the child can query its new terminal.
        self.proxy.send_event(WindowMessage::OpenInputTab {
            focus_request,
            tab_id: id,
            endpoint: Box::new(session.endpoint),
            start_terminal: session.start_terminal,
        });
    }

    fn handle_child_exited(
        &mut self,
        tab_id: TabId,
    ) {
        if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
            let route = &self.tabs[idx].route;
            if route.retain_on_exit {
                let status = route
                    .exit_status
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "status unavailable".into());
                self.proxy.send_event(WindowMessage::ShowToast(format!(
                    "Command exited: {status}"
                )));
                return;
            }
            if self.tabs.len() == 1 {
                self.request_close_window(None);
                return;
            }
            self.take_tab(idx, true);
            self.sync_after_tabs_removed(idx);
        }
    }

    fn sync_after_tabs_removed(
        &mut self,
        fallback_idx: usize,
    ) {
        if self.tabs.is_empty() {
            self.sync_input_state();
            self.sync_active_input_tab();
            self.should_exit = self.pending_departures == 0;
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab_id) {
            let new_idx = fallback_idx.min(self.tabs.len() - 1);
            self.active_tab_id = self.tabs[new_idx].id;
        }
        self.recalculate_grid_size();
        self.sync_input_state();
        self.sync_active_input_tab();
    }

    // -- Config -------------------------------------------------------------

    fn reload_config(&mut self) {
        let cfg = config();

        for tab in &mut self.tabs {
            grid::apply_tab_settings(tab, &cfg);
        }
        self.config.keybindings = cfg.keybindings;
        self.sync_input_state();
        self.config.bell = cfg.bell;
        self.config.scrollback_lines = cfg.scrollback_lines;
        self.config.status_line = cfg.status_line;
        self.config.cursor_style = cfg.cursor_style;
        self.config.palette = cfg.palette.clone();
        self.config.feature_permissions = cfg.feature_permissions.clone();
        self.config.limits = cfg.limits;
        self.scripts.reload(
            config41::scripts_dir_path(),
            &cfg.script_permissions,
            self.render_thread_handle.clone(),
        );
        self.last_script_status_text = None;
        self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
        #[cfg(feature = "hardware-accelerated")]
        {
            self.last_rendered_tab_id = None;
        }
        self.applied_title = AppliedTitle::default();
        self.config.script_permissions = cfg.script_permissions.clone();
        self.config.compatibility = cfg.compatibility;
        self.config.shell_integration = cfg.shell_integration;
        let editor_sync = if self.config.command_editor.enabled != cfg.command_editor.enabled {
            CommandEditorConfigSync::ApplyConfiguredEnabled
        } else {
            CommandEditorConfigSync::PreserveRuntimeEnabled
        };
        let editor_changed = self.config.command_editor != cfg.command_editor;
        self.config.command_editor = cfg.command_editor.clone();
        self.sync_input_state_from_config(editor_sync);
        if editor_changed {
            self.proxy
                .send_event(WindowMessage::CommandEditorConfigChanged);
        }

        if cfg.gutter != self.config.gutter {
            self.config.gutter = cfg.gutter;
            if !cfg.gutter {
                let popup = self.input_state.lock().gutter_popup.take();
                if let Some(popup) = popup
                    && let Some(tab) = self.tabs.iter().find(|tab| tab.id == popup.tab_id)
                {
                    tab.terminal.lock().clear_selection();
                    crate::unpark_thread_if_started(&tab.terminal_thread.thread_handle);
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_gutter_enabled(cfg.gutter);
            }
            self.recalculate_grid_size();
            self.sync_input_state();
        }

        if cfg.dpi_scale != self.requested_dpi_scale {
            warn!(
                "config: dpi_scale changed ({:?} to {:?}); restart to apply",
                self.requested_dpi_scale, cfg.dpi_scale
            );
            self.requested_dpi_scale = cfg.dpi_scale;
        }

        let fonts_changed = cfg.fonts != self.config.fonts;
        let size_changed = (cfg.font_size - self.config.font_size).abs() > f32::EPSILON;
        let ss_changed = cfg.font_supersampling != self.config.font_supersampling;
        let new_tab_text_changed = cfg.new_tab_text != self.config.new_tab_text;
        if fonts_changed || size_changed || ss_changed {
            self.font_system
                .reload(cfg.fonts.clone(), cfg.font_size, cfg.font_supersampling);
            self.reset_glyph_atlas();
            self.sync_tab_font_dimensions();
            self.config.fonts = cfg.fonts.clone();
            self.config.font_size = cfg.font_size;
            self.config.font_supersampling = cfg.font_supersampling;
            self.sync_input_state();
        }
        if new_tab_text_changed {
            self.config.new_tab_text = cfg.new_tab_text;
        }
        self.sync_software_layout();
        if (cfg.opacity - self.config.opacity).abs() > f32::EPSILON {
            warn!(
                "config: opacity changed ({} to {}); restart to apply",
                self.config.opacity, cfg.opacity
            );
            self.config.opacity = cfg.opacity;
        }
        if self.config.power_preference != cfg.power_preference {
            warn!(
                "config: power_preference changed ({:?} to {:?}); restart to apply",
                self.config.power_preference, cfg.power_preference
            );
            self.config.power_preference = cfg.power_preference;
        }
        if self.config.vsync != cfg.vsync {
            warn!(
                "config: vsync changed ({:?} to {:?}); restart to apply",
                self.config.vsync, cfg.vsync
            );
            self.config.vsync = cfg.vsync;
        }

        // Background hot-reload. Path: pasted-on-disk always wins
        // (Ctrl+Shift+B sets it; Ctrl+Shift+Backspace clears) - config
        // edits below show through only when no pasted image exists.
        // Opacity is unconditional because it's a UI dim factor, not
        // bound to a specific image.
        let bg_path_changed = cfg.background_image != self.config.background_image;
        let bg_opacity_changed = (cfg.background_opacity - self.config.background_opacity).abs()
            > f32::EPSILON
            || (cfg.background_opacity == 0.0) != (self.config.background_opacity == 0.0);
        if bg_path_changed || bg_opacity_changed {
            self.config.background_image = cfg.background_image.clone();
            self.config.background_opacity = cfg.background_opacity;
            self.update_background(effective_bg_path(&self.config), false);
        }
    }

    // -- Per-frame rendering ------------------------------------------------

    #[cfg(feature = "hardware-accelerated")]
    fn render_frame(&mut self) {
        if self.tabs.is_empty() {
            return;
        }

        let active_idx = self
            .tabs
            .iter()
            .position(|t| t.id == self.active_tab_id)
            .expect("active tab must exist");
        let active_tab_id = self.tabs[active_idx].id;
        self.tabs[active_idx].snapshot_output.lock().update();
        let script_output = self.sync_scripts(active_idx);
        self.sync_window_title(&script_output);
        self.update_script_status(&script_output);

        let Some(ref mut renderer) = self.renderer else {
            return;
        };
        let snapshots: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| tab.snapshot_output.lock().read().clone())
            .collect();
        let tab = &self.tabs[active_idx];

        let (tab_drag, slot) = {
            let state = self.input_state.lock();
            (state.tab_drag, state.tab_drop_slot)
        };
        let tab_infos = crate::window_host::tab_bar_entries(
            self.tabs.iter().zip(&snapshots).map(|(tab, snapshot)| {
                let active = tab.id == active_tab_id;
                let title = active
                    .then_some(script_output.title.as_deref())
                    .flatten()
                    .or(snapshot.current_title.as_deref())
                    .unwrap_or("Shell");
                (
                    tab.id,
                    TabInfo {
                        label: title,
                        active,
                        activity: snapshot.activity.as_ref(),
                        drag_left: tab_drag.and_then(|drag| drag.left_for(tab.id)),
                    },
                )
            }),
            slot,
        );

        let (hovered_button, tab_context_menu, gutter_popup, overlays, command_editor) = {
            let input_state = self.input_state.lock();
            (
                input_state.tab_bar_hover(),
                input_state.tab_context_menu.clone(),
                input_state.gutter_popup.clone(),
                input_state.overlays(),
                command_editor_view_for_input_tab(&input_state, active_tab_id).cloned(),
            )
        };
        let controls = WindowControls {
            hovered: hovered_button,
            maximized: self.window.as_ref().is_some_and(|w| w.is_maximized()),
            tab_menu: tab_context_menu.as_ref().map(|m| (m.x, m.hovered_item)),
        };

        let Some(mut frame) = prepare_terminal_frame(
            &snapshots[active_idx],
            &tab.route,
            &tab.terminal,
            |snap| renderer.terminal_row_pitch(&self.font_system, !tab_infos.is_empty(), snap),
            script_output
                .status_text
                .as_ref()
                .map(|status| (status, self.script_status_generation)),
        ) else {
            return;
        };
        let frozen = frame.mode().is_frozen();
        let selection_changed =
            captured_selection_changed(&self.painted_captured_selection, &frame.captured_selection);
        let suspend_terminal_area = should_suspend_terminal_area(
            active_tab_id,
            self.last_rendered_tab_id,
            frame.source == TerminalFrameSource::PreviousPresentation && !selection_changed,
            renderer.terminal_layer_needs_repaint(),
        );

        // Reject stale snapshots before acquiring a swapchain image. Vulkan
        // can retain an acquired image if we drop it without presenting it.
        // Acquire without holding any locks because vsync can block here.
        let Some(acquired) = renderer.acquire_frame() else {
            return;
        };
        if !frozen {
            frame.scene.blink_sampled_at = Instant::now();
        }
        if selection_changed || (!suspend_terminal_area && (frozen || self.terminal_area_suspended))
        {
            renderer.invalidate_terminal_rows();
        }
        let mut snap = std::borrow::Cow::Borrowed(frame.scene.snapshot.as_ref());
        if !suspend_terminal_area && let Some(selection) = &frame.captured_selection {
            selection.apply_highlights(snap.to_mut());
        }
        let presented = renderer.render(
            acquired,
            &mut self.font_system,
            active_tab_id,
            &frame.scene.images,
            &snap,
            &tab_infos,
            self.config.new_tab_text.clone(),
            &controls,
            gutter_popup.as_ref(),
            &overlays,
            command_editor.as_ref(),
            suspend_terminal_area,
            frame.scene.blink_sampled_at,
        );
        frame.commit_if_presented(&tab.route, presented.is_some());
        if let Some(presented) = presented {
            self.terminal_area_suspended = frozen;
            self.last_rendered_tab_id = Some(active_tab_id);
            self.last_visible_images = frame.scene.images;
            self.painted_captured_selection = frame.captured_selection;
            self.input_state.lock().last_presented_tab = Some(active_tab_id);
            if !self.launch_presented {
                tracing::debug!("Presented first GPU frame");
                self.launch_presented = true;
                self.proxy
                    .send_lifecycle_event(WindowLifecycleEvent::LaunchPresented);
            }
            self.update_ime_cursor_area(presented.ime_anchor);
        }
    }

    fn update_script_status(
        &mut self,
        output: &ScriptOutput,
    ) {
        if self.last_script_status_text != output.status_text {
            self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
            self.last_script_status_text.clone_from(&output.status_text);
        }
    }

    fn sync_window_title(
        &mut self,
        script_output: &ScriptOutput,
    ) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let position = (self.tabs.len() > 1).then(|| {
            let index = self
                .tabs
                .iter()
                .position(|t| t.id == self.active_tab_id)
                .unwrap_or(0);
            (index + 1, self.tabs.len())
        });
        let terminal = script_output.title.is_none().then(|| tab.terminal.lock());
        let exit_status = (tab.route.retain_on_exit && tab.route.exited.load(Ordering::Acquire))
            .then(|| {
                tab.route
                    .exit_status
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "status unavailable".into())
            });
        let status = if tab.terminal_thread.has_failed() {
            Some("Terminal worker failed".to_owned())
        } else if tab.route.output_read_failed.load(Ordering::Acquire) {
            Some("Terminal output failed; input disabled".to_owned())
        } else if tab.route.output_drain_timed_out.load(Ordering::Acquire) {
            Some("PTY output did not close; final output may be incomplete".to_owned())
        } else {
            exit_status.map(|status| format!("Command exited: {status}"))
        };
        let base = script_output.title.as_deref().or_else(|| {
            terminal
                .as_ref()
                .and_then(|terminal| terminal.metadata.current_title.as_deref())
        });
        if self.applied_title.title.as_deref() == base
            && self.applied_title.tab_position == position
            && self.applied_title.exit_status == status
        {
            return;
        }
        let current = AppliedTitle {
            title: base.map(str::to_owned),
            tab_position: position,
            exit_status: status,
        };
        drop(terminal);
        let label = current.title.as_deref().unwrap_or("term41");
        let mut title = match position {
            Some((index, count)) => format!("[{index}/{count}] {label}"),
            None => label.to_owned(),
        };
        if let Some(status) = &current.exit_status {
            title.push_str(&format!(" - {status}"));
        }
        self.proxy.send_event(WindowMessage::SetTitle(title));
        self.applied_title = current;
    }

    fn sync_scripts(
        &mut self,
        active_idx: usize,
    ) -> ScriptOutput {
        if self.scripts.is_empty() {
            return ScriptOutput::default();
        }

        self.scripts.update(self.script_input(active_idx))
    }

    fn script_input(
        &self,
        active_idx: usize,
    ) -> ScriptInput {
        let terminal = self.tabs[active_idx].terminal.lock();
        ScriptInput {
            tab_id: self.tabs[active_idx].id.0,
            tab_title: terminal.metadata.current_title.clone(),
            cwd: terminal
                .metadata
                .current_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            tab_count: self.tabs.len(),
            active_tab_index: active_idx + 1,
            ..ScriptInput::default()
        }
    }

    fn handle_bell(
        &mut self,
        tab_id: TabId,
    ) {
        if self.active_tab_id != tab_id {
            return;
        }
        match self.config.bell {
            BellMode::Off => {}
            BellMode::Visual => self.fire_ui_bell(),
            BellMode::Urgent => {
                self.proxy.send_event(WindowMessage::RequestUserAttention);
            }
        }
    }

    fn sync_input_state(&mut self) {
        let mut input_state = self.input_state.lock();
        input_state.keybindings = self.config.keybindings.clone();
        let new_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            CommandEditorConfigSync::PreserveRuntimeEnabled,
        );
        if !new_config.enabled {
            input_state.command_editor_views.clear();
        } else if input_state.command_editor_config != new_config {
            for view in input_state.command_editor_views.values_mut() {
                view.completion = None;
                view.candidates.clear();
                view.candidate_index = 0;
            }
        }
        input_state.command_editor_config = new_config;
        if !input_state
            .tab_order
            .iter()
            .copied()
            .eq(self.tabs.iter().map(|tab| tab.id))
            || input_state.cell_width != self.font_system.cell_width
            || input_state.cell_height != self.font_system.cell_height
        {
            input_state.hovered_tab_bar_button = None;
        }
        if input_state.cell_width != self.font_system.cell_width
            || input_state.cell_height != self.font_system.cell_height
            || (self.startup_complete && (input_state.tab_count == 0) != self.tabs.is_empty())
        {
            if let Some(modal) = input_state.permission_modal.as_mut() {
                modal.invalidate_presentation();
            }
            if let Some(view) = input_state.history_deletion.as_mut() {
                view.invalidate_presentation();
            }
        }
        if self.startup_complete {
            input_state.tab_count = self.tabs.len();
            input_state.tab_order = self.tabs.iter().map(|tab| tab.id).collect();
        }
        input_state.cell_width = self.font_system.cell_width;
        input_state.cell_height = self.font_system.cell_height;
        input_state.gutter_width = if self.config.gutter {
            compute_gutter_width(self.font_system.cell_width)
        } else {
            0
        };
    }

    fn sync_input_state_from_config(
        &mut self,
        sync: CommandEditorConfigSync,
    ) {
        let mut input_state = self.input_state.lock();
        input_state.command_editor_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            sync,
        );
        if !input_state.command_editor_config.enabled {
            input_state.command_editor_views.clear();
        }
    }

    fn sync_tab_font_dimensions(&mut self) {
        let active_will_resize = self.current_window_grid_size().is_some();
        for tab in &self.tabs {
            if active_will_resize && tab.id == self.active_tab_id {
                continue;
            }
            update_terminal_cell_dimensions(tab, &self.font_system);
        }
        self.recalculate_grid_size();
    }

    fn sync_active_input_tab(&self) {
        self.proxy.send_event(WindowMessage::SetActiveInputTab {
            tab_id: self.active_tab().map(|tab| tab.id),
            focus_request: None,
        });
    }

    fn activate_tab_idx(
        &mut self,
        tab_idx: usize,
    ) {
        let Some((cols, rows)) = self.current_window_grid_size() else {
            if let Some(tab) = self.tabs.get(tab_idx) {
                self.active_tab_id = tab.id;
                self.sync_input_state();
            }
            return;
        };

        let epoch = self.window_resize_epoch;
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        if tab.window_sync_epoch != epoch {
            resize_tab_to_grid(tab, cols, rows, &self.font_system);
            tab.window_sync_epoch = epoch;
        } else {
            grid::retry_tab_pty_size(tab);
        }
        self.active_tab_id = tab.id;
        self.sync_input_state();
    }

    fn close_selected_tabs(
        &mut self,
        preferred: TabId,
        closing: &[TabId],
    ) {
        // The targets were fixed before draining. The preferred tab can exit
        // while we wait, and newly attached tabs are outside those targets.
        self.tabs.retain(|tab| {
            if closing.contains(&tab.id) {
                self.proxy
                    .send_event(WindowMessage::RemoveInputEndpoint(tab.id));
                false
            } else {
                true
            }
        });
        if self.tabs.iter().any(|tab| tab.id == preferred) {
            self.active_tab_id = preferred;
        }
        self.sync_after_tabs_removed(0);
    }

    fn cancel_tab_closures(
        &self,
        tabs: Vec<TabId>,
    ) {
        self.proxy
            .send_event(WindowMessage::CancelTabClosures(tabs));
        self.sync_active_input_tab();
    }

    fn request_tab_recording_close(
        &mut self,
        close: TabRecordingClose,
    ) {
        if self.waiting_for_recordings {
            self.cancel_tab_closures(close.tabs().to_vec());
            return;
        }
        self.waiting_for_recordings = true;
        self.proxy
            .send_event(WindowMessage::FinalizeTabRecordings(close));
    }

    fn quit_window_pending(&self) -> bool {
        cfg_if::cfg_if! {
            if #[cfg(any(target_os = "macos", test))] {
                self.quit_window.is_some()
            } else {
                false
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn continue_quit_window(&mut self) {
        if self.quit_window == Some(QuitWindow::Waiting)
            && !self.waiting_for_recordings
            && !self.should_exit
        {
            self.quit_window = Some(QuitWindow::Sessions);
            if !self.waiting_for_close_confirmation {
                self.review_quit_sessions(None);
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn review_quit_sessions(
        &mut self,
        confirmed: Option<&[TabId]>,
    ) {
        let live_tabs = self.live_tabs();
        self.waiting_for_close_confirmation =
            window_close_needs_confirmation(&live_tabs, confirmed);
        if self.waiting_for_close_confirmation {
            self.proxy
                .send_event(WindowMessage::ShowCloseWindowConfirmation(live_tabs));
        } else {
            self.quit_window = Some(QuitWindow::Recordings);
            self.proxy.send_event(WindowMessage::ReviewQuitRecordings(
                self.tabs.iter().map(|tab| tab.id).collect(),
            ));
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn cancel_quit_window(&mut self) {
        if matches!(
            self.quit_window,
            Some(QuitWindow::Waiting | QuitWindow::Sessions | QuitWindow::Recordings)
        ) {
            self.quit_window = Some(QuitWindow::Canceled);
            self.proxy
                .send_lifecycle_event(WindowLifecycleEvent::QuitWindowCanceled);
        }
    }

    fn live_tabs(&self) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|tab| !tab.route.exited.load(Ordering::Acquire))
            .map(|tab| tab.id)
            .collect()
    }

    fn request_close_window(
        &mut self,
        confirmed: Option<&[TabId]>,
    ) {
        if self.waiting_for_recordings {
            #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
            if confirmed.is_some() {
                self.waiting_for_close_confirmation = false;
            }
            return;
        }
        let live_tabs = self.live_tabs();
        let needs_confirmation = window_close_needs_confirmation(&live_tabs, confirmed);
        #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
        {
            self.waiting_for_close_confirmation = needs_confirmation;
        }
        if needs_confirmation {
            self.proxy
                .send_event(WindowMessage::ShowCloseWindowConfirmation(live_tabs));
            return;
        }
        self.waiting_for_recordings = true;
        self.proxy
            .send_event(WindowMessage::FinalizeRecordingsBeforeClose {
                tabs: self.tabs.iter().map(|tab| tab.id).collect(),
            });
    }

    fn has_uncommitted_attachment(
        &self,
        id: TabId,
    ) -> bool {
        self.uncommitted_attachments
            .get(&id)
            .is_some_and(|slot| slot.strong_count() != 0)
    }

    fn close_tab(
        &mut self,
        tab_idx: usize,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        self.take_tab(tab_idx, true);
        self.sync_after_tabs_removed(tab_idx);
    }

    fn take_tab(
        &mut self,
        idx: usize,
        close_endpoint: bool,
    ) -> Tab {
        let tab = self.tabs.remove(idx);
        if close_endpoint {
            self.proxy
                .send_event(WindowMessage::RemoveInputEndpoint(tab.id));
        }
        tab
    }
}

impl Drop for RenderHost {
    fn drop(&mut self) {
        // The app owns each slot until it commits the transfer.
        for (id, slot) in self.uncommitted_attachments.drain() {
            if let Some(slot) = slot.upgrade()
                && let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
            {
                *slot.lock() = Some(self.tabs.remove(index));
            }
        }
    }
}

#[cfg(feature = "hardware-accelerated")]
fn terminal_blink_wait(
    synchronized: bool,
    cursor: Option<Duration>,
    text: Option<Duration>,
) -> Option<Duration> {
    if synchronized {
        return None;
    }
    cursor.into_iter().chain(text).min()
}

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
#[test]
fn software_startup_closes_with_consent_and_recording_while_gpu_is_blocked() {
    use std::io::Write;

    use winit::event::WindowEvent;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::app::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecordingEnd;
    use crate::window_host::Confirmation;
    use crate::window_host::RecordingPopupState;
    use crate::window_host::headless_host;
    use crate::window_host::test_running_pty;

    struct GatedWriter(std::fs::File, mpsc::Receiver<()>);

    impl Write for GatedWriter {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> std::io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.1.recv().map_err(std::io::Error::other)?;
            self.0.flush()
        }
    }

    let timeout = Duration::from_secs(5);
    let (mut window, messages) = headless_host();
    let (events, event_rx) = mpsc::channel();
    let (transfers, transfer_rx) = mpsc::channel();
    let (release_tabs, startup_tabs) = mpsc::sync_channel(1);
    let (gpu_started, gpu_running) = mpsc::channel();
    let (release_gpu, blocked_gpu) = mpsc::channel();
    let (finish_recording, recording_gate) = mpsc::channel();
    let (recording_finished, result) = mpsc::channel();
    let (renderer_stopped, stopped) = mpsc::channel();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("startup.rec");
    let mut recording = Some((recording_gate, recording_finished));
    let [first, second] = [TabId(1), TabId(2)];
    window.render.event_tx = events;
    window.render.transfer_tx = transfers;
    window.startup.release_tx = Some(release_tabs);
    window.startup.launch_presented = true;
    window.startup.software_only = false;
    window.input.active_tab = Some(first);
    for id in [first, second] {
        let (endpoint, pty, terminal_thread) = test_running_pty(
            id,
            terminal41::test_support::TestTerm::new_80x24().inner,
            "exec cat",
        );
        if let Some((recording_gate, recording_finished)) = recording.take() {
            endpoint
                .recorder
                .start(
                    PreparedRecording::with_test_writer(
                        path.clone(),
                        GatedWriter(std::fs::File::create(&path).unwrap(), recording_gate),
                    )
                    .unwrap(),
                    move |result| recording_finished.send(result).unwrap(),
                )
                .unwrap();
            endpoint.recorder.write_chunk(b"recorded before closing");
        }
        window.startup.tabs.push(Tab {
            id,
            terminal: endpoint.terminal.clone(),
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: 0,
            terminal_thread,
        });
        window.input.endpoints.insert(id, endpoint);
    }
    window.metrics.window_size = (1200, 720);
    let thread_handle = window.render.thread_handle.clone();
    let proxy = window.render.event_proxy.clone();
    let input = window.render.input_state.clone();
    let renderer = std::thread::spawn(move || {
        thread_handle.set(std::thread::current()).unwrap();
        let mut renderer = RenderHost::new(
            event_rx,
            transfer_rx,
            Default::default(),
            proxy,
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            input,
            thread_handle,
            first,
            None,
        );
        assert_eq!(
            renderer.prepare_gpu(&startup_tabs, move || {
                gpu_started.send(()).unwrap();
                blocked_gpu.recv().ok()
            }),
            None
        );
        assert!(renderer.should_exit);
        drop(renderer);
        renderer_stopped.send(()).unwrap();
    });
    gpu_running.recv_timeout(timeout).unwrap();
    let handle_until = |window: &mut crate::window_host::WindowHost,
                        done: &dyn Fn(&WindowMessage) -> bool| {
        let deadline = Instant::now() + timeout;
        loop {
            let message = messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let AppEvent::Window(_, message) = message {
                let finished = done(&message);
                window.handle_message(message).unwrap();
                if finished {
                    break;
                }
            }
        }
    };
    window.handle_window_event(WindowEvent::CloseRequested, false);
    handle_until(
        &mut window,
        &|message| matches!(message, WindowMessage::ShowCloseWindowConfirmation(tabs) if tabs == &[first, second]),
    );
    crate::window_host::confirm_dialog(&mut window);
    assert!(matches!(
        window.modals.confirmation,
        Some(Confirmation::CloseWindow(_))
    ));
    {
        let state = window.render.input_state.lock();
        let geometry = crate::window_host::consent_geometry(&state, window.metrics.window_size);
        state
            .history_confirmation
            .as_ref()
            .unwrap()
            .acknowledge_if_readable(geometry, Instant::now());
    }
    crate::window_host::confirm_dialog(&mut window);
    handle_until(
        &mut window,
        &|message| matches!(message, WindowMessage::FinalizeRecordingsBeforeClose { tabs } if tabs == &[first, second]),
    );
    let enter = Key::Named(NamedKey::Enter);
    assert!(crate::window_host::input::handle_recording_popup_key(
        &mut window,
        &enter
    ));
    assert!(matches!(
        window.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ));
    {
        let state = window.render.input_state.lock();
        let geometry = crate::window_host::consent_geometry(&state, window.metrics.window_size);
        state
            .recording_popup
            .as_ref()
            .unwrap()
            .acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
    }
    assert!(crate::window_host::input::handle_recording_popup_key(
        &mut window,
        &enter
    ));
    assert!(matches!(
        window.modals.recording_popup,
        Some(RecordingPopupState::FinishingWindow { .. })
    ));
    assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
    finish_recording.send(()).unwrap();
    let result = result.recv_timeout(timeout).unwrap();
    assert!(matches!(result.end, RecordingEnd::Complete));
    crate::window_host::settle_close_recording(&mut window, &result);
    stopped.recv_timeout(timeout).unwrap();
    renderer.join().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"recorded before closing");
    release_gpu.send(()).unwrap();
}

#[cfg(all(test, feature = "hardware-accelerated"))]
#[test]
fn an_expired_blink_deadline_does_not_wake_a_synchronized_frame() {
    let expired = Some(Duration::ZERO);
    assert_eq!(terminal_blink_wait(true, expired, expired), None);
    assert_eq!(terminal_blink_wait(false, expired, expired), expired);
}

#[cfg(feature = "hardware-accelerated")]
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

#[cfg(all(test, feature = "hardware-accelerated"))]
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
fn background_transferred_tab_reconciles_its_grid_before_selection_ack() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;

    let (window, messages) = headless_host();
    let (transfers, transfer_rx) = mpsc::channel();
    let original = TabId(1);
    let moved = TabId(2);
    let mut renderer = RenderHost::new(
        mpsc::channel().1,
        transfer_rx,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        original,
        None,
    );
    let make_tab = |id, window_sync_epoch| {
        let (endpoint, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        let tab = Tab {
            id,
            terminal: endpoint.terminal.clone(),
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch,
            terminal_thread: Default::default(),
        };
        (tab, endpoint, reader)
    };
    let (first, _first_endpoint, _first_reader) = make_tab(original, 0);
    renderer.accept_startup_tabs(vec![first]);
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 480,
        height: 240,
    });
    let expected_grid = renderer.current_window_grid_size().unwrap();
    assert_ne!(expected_grid, (80, 24));
    let source_epoch = 100;
    let (tab, _moved_endpoint, _moved_reader) = make_tab(moved, source_epoch);
    transfers
        .send(TabTransfer::Attach {
            tab: Arc::new(Mutex::new(Some(tab))),
            before: None,
            focus_generation: None,
            recover_on_stop: false,
        })
        .unwrap();
    renderer.drain_transfers();
    assert_eq!(renderer.active_tab_id, original);
    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::WindowLifecycle(_, WindowLifecycleEvent::TabAttached { id, activated_at: None }) if id == moved
    )));
    let pty_matches_grid = |tab: &Tab, (cols, rows)| {
        let terminal = tab.terminal.lock();
        let viewport = terminal.viewport();
        let total_rows = terminal41::view::total_rows(terminal.active(), viewport);
        (viewport.cols, total_rows) == (cols, rows)
            && tab.pty.is_current_size(
                cols,
                viewport.rows,
                terminal.cell_width(),
                terminal.cell_height(),
            )
    };
    let destination_epoch = renderer.window_resize_epoch;
    assert!(source_epoch > destination_epoch);
    assert!(pty_matches_grid(&renderer.tabs[1], (80, 24)));

    renderer.handle_render_event(&RenderEvent::SetActiveTab(moved, 1));
    assert!(matches!(
        messages.try_recv(),
        Ok(AppEvent::Window(_, WindowMessage::SetActiveInputTab {
            tab_id: Some(id), focus_request: Some(1),
        })) if id == moved
    ));
    let tab = renderer.active_tab().unwrap();
    assert!(pty_matches_grid(tab, expected_grid));
    assert_eq!(tab.window_sync_epoch, destination_epoch);
}

#[cfg(all(test, unix))]
#[test]
fn queued_close_ignores_a_tab_that_exits_before_the_event_is_delivered() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;
    use crate::window_host::test_pty;

    let (mut window, messages) = headless_host();
    let (send, actions) = mpsc::channel();
    window.render.event_tx = send;
    let first = TabId(1);
    let second = TabId(2);
    let mut renderer = RenderHost::new(
        actions,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        first,
        None,
    );
    let timeout = Duration::from_secs(5);
    let mut readers = Vec::new();
    for (id, script) in [
        (first, "stty raw -echo; printf ready; read line"),
        (second, "stty raw -echo; printf ready; exec cat"),
    ] {
        let (endpoint, pty, mut reader) = test_pty(id, TestTerm::new_80x24().inner, script);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        renderer.tabs.push(Tab {
            id,
            terminal: endpoint.terminal.clone(),
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: 0,
            terminal_thread: Arc::new(terminal41::TerminalThread::new()),
        });
        readers.push(reader);
        window.input.endpoints.insert(id, endpoint);
    }
    window.input.active_tab = Some(first);
    assert!(crate::window_host::input::run_local_action(
        &mut window,
        Action::CloseActiveTab,
        first
    ));
    window
        .input
        .endpoints
        .get_mut(&first)
        .unwrap()
        .writer
        .write(b"\n")
        .unwrap();
    read_pty_until(&mut readers[0], b"", timeout);
    assert!(readers[0].output_ended());
    renderer.handle_child_exited(first);
    renderer.drain_render_events();
    for message in messages.try_iter() {
        if let AppEvent::Window(_, message) = message {
            window.handle_message(message).unwrap();
        }
    }
    assert_eq!(renderer.active_tab_id, second);
    assert_eq!(renderer.tabs.len(), 1);
    assert!(!window.input.endpoints.contains_key(&first));
    window
        .input
        .endpoints
        .get_mut(&second)
        .unwrap()
        .writer
        .write(b"survived")
        .unwrap();
    assert_eq!(
        read_pty_until(&mut readers[1], b"survived", timeout),
        b"survived"
    );
}

#[cfg(all(test, unix))]
#[test]
fn a_slow_new_tab_does_not_override_a_newer_tab_selection() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::event::Ime;
    use winit::event::WindowEvent;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;
    use crate::window_host::test_pty;

    for selection_reaches_renderer_first in [true, false] {
        let (mut window, messages) = headless_host();
        let (send, actions) = mpsc::channel();
        window.render.event_tx = send;
        let [original, selected, opened] = [TabId(1), TabId(2), TabId(3)];
        let mut renderer = RenderHost::new(
            actions,
            mpsc::channel().1,
            Default::default(),
            window.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            window.render.input_state.clone(),
            Default::default(),
            original,
            None,
        );
        let deliver_messages = |window: &mut crate::window_host::WindowHost| {
            for message in messages.try_iter() {
                if let AppEvent::Window(_, message) = message {
                    window.handle_message(message).unwrap();
                }
            }
        };
        let timeout = Duration::from_secs(5);
        let make_session = |id| {
            let (endpoint, pty, mut reader) = test_pty(
                id,
                TestTerm::new_80x24().inner,
                "stty raw -echo; printf ready; exec cat",
            );
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            let tab = Tab {
                id,
                terminal: endpoint.terminal.clone(),
                #[cfg(feature = "hardware-accelerated")]
                snapshot_output: endpoint.snapshot_output.clone(),
                route: endpoint.route.clone(),
                pty,
                window_sync_epoch: 0,
                terminal_thread: Arc::new(terminal41::TerminalThread::new()),
            };
            (tab, endpoint, reader)
        };
        let (original_tab, original_endpoint, _original_reader) = make_session(original);
        let (selected_tab, selected_endpoint, mut selected_reader) = make_session(selected);
        window.input.endpoints.insert(original, original_endpoint);
        window.input.endpoints.insert(selected, selected_endpoint);
        renderer.accept_startup_tabs(vec![original_tab, selected_tab]);
        deliver_messages(&mut window);
        assert_eq!(window.input.active_tab, Some(original));

        assert!(crate::window_host::input::run_local_action(
            &mut window,
            Action::NewTab,
            original
        ));
        window.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        let event = renderer.event_rx.try_recv().unwrap();
        renderer.handle_render_event(&event);
        let (_, focus_request) = renderer.queued_tab_launches.pop_front().unwrap();
        let (finish, result) = mpsc::channel();
        renderer.tab_launch = Some(PendingTabLaunch {
            focus_request,
            deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
            canceled: Default::default(),
            result,
        });

        assert!(crate::window_host::input::run_local_action(
            &mut window,
            Action::NextTab,
            original
        ));
        assert_eq!(window.input.active_tab, Some(selected));
        if selection_reaches_renderer_first {
            renderer.drain_render_events();
            deliver_messages(&mut window);
        }

        let (tab, endpoint, mut opened_reader) = make_session(opened);
        let (started, start) = mpsc::channel();
        finish
            .send((
                Instant::now(),
                Ok(session::Session {
                    tab,
                    endpoint,
                    start_terminal: Box::new(move || {
                        started.send(()).unwrap();
                        Ok(())
                    }),
                }),
            ))
            .unwrap();
        renderer.advance_tab_launches();
        assert_eq!(
            renderer.active_tab_id,
            if selection_reaches_renderer_first {
                selected
            } else {
                original
            }
        );
        deliver_messages(&mut window);
        assert_eq!(window.input.active_tab, Some(selected));
        start.try_recv().unwrap();

        renderer.drain_render_events();
        deliver_messages(&mut window);
        assert_eq!(renderer.active_tab_id, selected);
        assert_eq!(window.input.active_tab, Some(selected));
        assert!(window.input.pending_tab_focus.is_none());
        assert_eq!(
            window.render.input_state.lock().tab_order,
            [original, selected, opened]
        );
        window.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
        window
            .input
            .endpoints
            .get_mut(&opened)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut opened_reader, b"|", timeout), b"|");
        assert_eq!(
            read_pty_until(&mut selected_reader, b"fresh", timeout),
            b"fresh"
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn last_shell_exit_waits_for_new_tab_launch_but_explicit_close_does_not() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;

    let make_session = |id| {
        let (endpoint, pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        session::Session {
            tab: Tab {
                id,
                terminal: endpoint.terminal.clone(),
                #[cfg(feature = "hardware-accelerated")]
                snapshot_output: endpoint.snapshot_output.clone(),
                route: endpoint.route.clone(),
                pty,
                window_sync_epoch: 0,
                terminal_thread: Arc::new(terminal41::TerminalThread::new()),
            },
            endpoint,
            start_terminal: Box::new(|| Ok(())),
        }
    };
    for (outcome, late) in [
        (Some(true), false),
        (Some(true), true),
        (Some(false), false),
        (None, false),
    ] {
        let (window, messages) = headless_host();
        let (events, rx) = mpsc::channel();
        let [original, replacement] = [TabId(1), TabId(2)];
        let mut renderer = RenderHost::new(
            rx,
            mpsc::channel().1,
            Default::default(),
            window.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            window.render.input_state.clone(),
            Default::default(),
            original,
            None,
        );
        let session = make_session(original);
        let route = session.tab.route.clone();
        route.exited.store(true, Ordering::Release);
        route.output_drained.store(true, Ordering::Release);
        renderer.tabs.push(session.tab);

        renderer.handle_render_event(&RenderEvent::SpawnNewTab(Default::default(), 0));
        renderer.drain_child_exit_notifications();
        assert!(!route.reported_exit.load(Ordering::Acquire));
        assert!(messages.try_recv().is_err());

        let (_, focus_request) = renderer.queued_tab_launches.pop_front().unwrap();
        let (finish, result) = mpsc::channel();
        let canceled = Arc::new(AtomicBool::new(false));
        renderer.tab_launch = Some(PendingTabLaunch {
            focus_request,
            deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
            canceled: canceled.clone(),
            result,
        });
        renderer.drain_child_exit_notifications();
        assert!(!route.reported_exit.load(Ordering::Acquire));
        assert!(messages.try_recv().is_err());

        if let Some(succeeded) = outcome {
            let deadline = Instant::now();
            renderer.tab_launch.as_mut().unwrap().deadline = deadline;
            let finished_at = if late {
                deadline
            } else {
                deadline - Duration::from_millis(1)
            };
            finish
                .send((
                    finished_at,
                    if succeeded {
                        Ok(make_session(replacement))
                    } else {
                        Err(std::io::Error::other("test launch failure"))
                    },
                ))
                .unwrap();
            renderer.drain_render_events();
            renderer.drain_child_exit_notifications();
            assert!(route.reported_exit.load(Ordering::Acquire));
            assert!(!renderer.should_exit);
            if succeeded && !late {
                assert_eq!(renderer.tabs.len(), 1);
                assert_eq!(renderer.active_tab_id, replacement);
                assert!(messages.try_iter().all(|message| !matches!(
                    message,
                    AppEvent::Window(_, WindowMessage::FinalizeRecordingsBeforeClose { .. })
                )));
                continue;
            }
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::Window(_, WindowMessage::NewInputTabFailed { error, .. }))
                    if (error.kind() == std::io::ErrorKind::TimedOut) == late
            ));
        } else {
            events
                .send(RenderEvent::Action(Action::CloseWindow))
                .unwrap();
            renderer.drain_render_events();
        }
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::FinalizeRecordingsBeforeClose { tabs }))
                if tabs == [original]
        ));
        events
            .send(RenderEvent::CloseWindowAfterRecordings(vec![original]))
            .unwrap();
        renderer.drain_render_events();
        assert!(renderer.should_exit);
        drop(renderer);
        assert!(canceled.load(Ordering::Acquire));
    }
}

#[cfg(test)]
#[test]
fn stalled_tab_launch_releases_the_slot_without_releasing_the_worker() {
    use crate::app::AppEvent;
    use crate::window_host::headless_host;

    static WORKERS: AtomicUsize = AtomicUsize::new(0);
    let (window, messages) = headless_host();
    let mut renderer = RenderHost::new(
        mpsc::channel().1,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        TabId(1),
        None,
    );
    let (started, running) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (checked, cancellation) = mpsc::channel();
    let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
    renderer.tab_launch = Some(
        spawn_tab_launch_worker(
            TabLaunchWorker::acquire(&WORKERS).unwrap(),
            7,
            deadline,
            Default::default(),
            move |check_running| {
                started.send(()).unwrap();
                blocked.recv().unwrap();
                checked.send(check_running()).unwrap();
                Err(std::io::Error::other("late result"))
            },
        )
        .unwrap(),
    );
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        renderer
            .tab_launch_wait()
            .is_some_and(|wait| !wait.is_zero())
    );
    renderer.advance_tab_launches();
    assert!(messages.try_recv().is_err());

    let pending = renderer.tab_launch.as_mut().unwrap();
    let canceled = pending.canceled.clone();
    pending.deadline = Instant::now();
    assert_eq!(renderer.tab_launch_wait(), Some(Duration::ZERO));
    renderer.advance_tab_launches();
    assert!(renderer.tab_launch.is_none());
    assert!(canceled.load(Ordering::Acquire));
    assert!(matches!(
        messages.try_recv().unwrap(),
        AppEvent::Window(_, WindowMessage::NewInputTabFailed { focus_request: 7, error, .. })
            if error.kind() == std::io::ErrorKind::TimedOut
    ));
    let permits: Vec<_> = (1..MAX_TAB_LAUNCH_WORKERS)
        .map(|_| TabLaunchWorker::acquire(&WORKERS).unwrap())
        .collect();
    assert!(TabLaunchWorker::acquire(&WORKERS).is_err());
    drop(permits);
    assert_eq!(WORKERS.load(Ordering::Acquire), 1);
    release.send(()).unwrap();
    assert_eq!(
        cancellation
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Interrupted
    );
    assert!(messages.try_recv().is_err());
}

#[cfg(test)]
#[test]
fn software_renderer_wakes_for_a_tab_launch_timeout_without_a_worker_reply() {
    use crate::app::AppEvent;
    use crate::window_host::headless_host;

    let (window, messages) = headless_host();
    let (events, incoming) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let proxy = window.render.event_proxy.clone();
    let input_state = window.render.input_state.clone();
    let thread_handle = window.render.thread_handle.clone();
    let render_thread = std::thread::spawn(move || {
        let mut renderer = RenderHost::new(
            incoming,
            mpsc::channel().1,
            Default::default(),
            proxy,
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            input_state,
            thread_handle,
            TabId(1),
            None,
        );
        renderer.tab_launch = Some(PendingTabLaunch {
            focus_request: 7,
            deadline: Instant::now() + Duration::from_millis(20),
            canceled: Default::default(),
            result,
        });
        renderer.run_software_frames();
    });
    let until = Instant::now() + Duration::from_secs(5);
    let received = loop {
        match messages.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(AppEvent::Window(
                _,
                WindowMessage::NewInputTabFailed {
                    focus_request: 7,
                    error,
                    ..
                },
            )) => {
                break error.kind() == std::io::ErrorKind::TimedOut;
            }
            Ok(_) => continue,
            Err(_) => break false,
        }
    };
    drop(events);
    render_thread.thread().unpark();
    render_thread.join().unwrap();
    drop(finished);
    assert!(received);
}

#[cfg(all(test, unix))]
#[test]
fn new_tabs_install_hooks_after_enabling_the_command_editor_at_runtime() {
    let (mut window, events) = crate::window_host::headless_host();
    let id = TabId(1);
    let mut config = Config::default();
    config.shell_integration.hooks = false;
    config.command_editor.enabled = false;
    window
        .render
        .input_state
        .lock()
        .command_editor_config
        .enabled = false;
    let mut renderer = RenderHost::new(
        mpsc::channel().1,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        config,
        window.render.input_state.clone(),
        Default::default(),
        id,
        None,
    );
    crate::window_host::input::run_local_action(&mut window, Action::ToggleCommandEditor, id);
    let home = tempfile::tempdir().unwrap();
    let pending = renderer
        .start_tab_launch(
            session::SessionLaunch {
                environment: Some(
                    vec![
                        ("SHELL".into(), "/bin/bash".into()),
                        ("HOME".into(), home.path().as_os_str().to_owned()),
                        ("PATH".into(), "/usr/bin:/bin".into()),
                    ]
                    .into(),
                ),
                umask: Some(0o077),
                ..Default::default()
            },
            0,
        )
        .unwrap();
    let (_, session) = pending.result.recv_timeout(Duration::from_secs(5)).unwrap();
    let session = session.unwrap();
    let id = session.tab.id;
    renderer.install_new_tab(session, pending.focus_request);
    assert_eq!(renderer.active_tab_id, id);
    let endpoint = events
        .try_iter()
        .find_map(|event| match event {
            crate::app::AppEvent::Window(_, WindowMessage::OpenInputTab { endpoint, .. }) => {
                Some(endpoint)
            }
            _ => None,
        })
        .expect("new tab input endpoint");
    assert_eq!(endpoint.hooked_shell, Some(hooks41::Shell::Bash));
    assert_eq!(endpoint.launch_umask, Some(0o077));
}

#[cfg(all(test, unix))]
#[test]
fn window_close_counts_a_live_child_even_after_its_output_worker_fails() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty_with_wakeup;

    let (window, messages) = headless_host();
    let ids = [TabId(1), TabId(2)];
    let mut renderer = RenderHost::new(
        mpsc::channel().1,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        ids[0],
        None,
    );
    let mut endpoints = Vec::new();
    for id in ids {
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal);
        let worker = Arc::new(terminal41::TerminalThread::new());
        let (endpoint, pty, reader) = test_pty_with_wakeup(
            id,
            terminal,
            "printf ready; exec cat",
            worker.thread_handle.clone(),
        );
        if id == ids[0] {
            let (finished, timeout) = mpsc::channel();
            worker
                .spawn_with_shutdown(
                    "failed-display-test".into(),
                    endpoint.terminal.clone(),
                    reader,
                    publisher,
                    Box::new(|| {}),
                    Box::new(|_| panic!("output callback failed")),
                    Box::new(|_| {}),
                    Box::new(move |end| finished.send(end).unwrap()),
                )
                .unwrap();
            assert_eq!(
                timeout.recv_timeout(Duration::from_secs(5)).unwrap(),
                terminal41::TerminalOutputEnd::WorkerFailed
            );
            assert!(worker.has_failed());
        }
        renderer.tabs.push(Tab {
            id,
            terminal: endpoint.terminal.clone(),
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: 0,
            terminal_thread: worker,
        });
        endpoints.push(endpoint);
    }

    for requested in [
        RenderEvent::Action(Action::CloseWindow),
        RenderEvent::ReviewQuitWindow,
    ] {
        renderer.handle_render_event(&requested);
        let message = messages.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(message, AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(tabs)) if tabs == ids)
        );
        renderer.handle_render_event(&RenderEvent::CloseWindowConfirmationCanceled);
        if matches!(requested, RenderEvent::ReviewQuitWindow) {
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::WindowLifecycle(
                    _,
                    WindowLifecycleEvent::QuitWindowCanceled
                ))
            ));
            renderer.handle_render_event(&RenderEvent::CancelQuitWindow);
        }
        assert!(messages.try_recv().is_err());
        assert!(!renderer.should_exit);
    }
    drop(endpoints);
}

#[cfg(all(test, unix))]
#[test]
fn confirmed_window_recording_close_does_not_reopen_confirmation_for_a_later_tab() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::headless_host;
    use crate::window_host::test_pty;

    let (window, messages) = headless_host();
    let [closing, later] = [TabId(1), TabId(2)];
    let mut renderer = RenderHost::new(
        mpsc::channel().1,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        closing,
        None,
    );
    for id in [closing, later] {
        let (endpoint, pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        renderer.tabs.push(Tab {
            id,
            terminal: endpoint.terminal,
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output,
            route: endpoint.route,
            pty,
            window_sync_epoch: 0,
            terminal_thread: Arc::new(terminal41::TerminalThread::new()),
        });
        if id == closing {
            renderer.request_close_window(None);
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::Window(_, WindowMessage::FinalizeRecordingsBeforeClose { tabs }))
                    if tabs == [closing]
            ));
        }
    }
    renderer.handle_render_event(&RenderEvent::CloseWindowAfterRecordings(vec![closing]));
    assert!(!renderer.should_exit);
    assert!(!renderer.waiting_for_recordings);
    assert_eq!(renderer.tabs.len(), 1);
    assert_eq!(renderer.tabs[0].id, later);
    assert_eq!(renderer.active_tab_id, later);
    assert!(messages.try_iter().all(|message| !matches!(
        message,
        AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(_))
    )));
}

#[cfg(all(test, unix))]
#[test]
fn last_tab_close_waits_for_a_recording_past_the_app_shutdown_deadline() {
    check_last_tab_recording_close(RecordingCloseTrigger::Tab);
}

#[cfg(all(test, unix))]
#[test]
fn last_child_exit_waits_for_a_recording_past_the_app_shutdown_deadline() {
    check_last_tab_recording_close(RecordingCloseTrigger::ChildExit);
}

#[cfg(all(test, unix))]
#[test]
fn quit_can_be_canceled_and_waits_for_recording_finalization_when_confirmed() {
    check_last_tab_recording_close(RecordingCloseTrigger::Quit);
}

#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
enum RecordingCloseTrigger {
    Tab,
    ChildExit,
    Quit,
}

#[cfg(all(test, unix))]
fn check_last_tab_recording_close(trigger: RecordingCloseTrigger) {
    let child_exited = matches!(trigger, RecordingCloseTrigger::ChildExit);
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use crate::app::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecordingEnd;
    use crate::window_host::headless_host;
    use crate::window_host::test_running_pty;

    struct GatedFile {
        file: std::fs::File,
        gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl Write for GatedFile {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> std::io::Result<usize> {
            if let Some((writing, resume)) = self.gate.take() {
                writing.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.file.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    let (mut window, messages) = headless_host();
    let (send, actions) = mpsc::channel();
    window.render.event_tx = send;
    let id = TabId(1);
    let mut renderer = RenderHost::new(
        actions,
        mpsc::channel().1,
        Default::default(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        Default::default(),
        id,
        None,
    );
    let dir = tempfile::tempdir().unwrap();
    let (tab, mut endpoint, start_terminal) = if child_exited {
        let shell = dir.path().join("test-shell");
        std::fs::write(
            &shell,
            b"#!/bin/sh\nstty -echo; printf 'accepted before close'; IFS= read -r tail; printf '%s' \"$tail\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = Config::default();
        config.shell_integration.hooks = false;
        config.command_editor.enabled = false;
        let session = crate::session::spawn_session(
            crate::session::SessionRequest {
                id,
                cols: 80,
                rows: 24,
                scrollback_lines: 100,
                cwd: Some(dir.path().into()),
                command: None,
                environment: Some(Arc::from([
                    ("SHELL".into(), shell.into_os_string()),
                    ("HOME".into(), dir.path().as_os_str().to_owned()),
                ])),
                umask: None,
                window_sync_epoch: 0,
            },
            &config,
            &renderer.font_system,
            Arc::new(std::sync::OnceLock::from(std::thread::current())),
            window.render.event_proxy.event_sender(),
        )
        .unwrap();
        (session.tab, session.endpoint, Some(session.start_terminal))
    } else {
        let (endpoint, pty, terminal_thread) = test_running_pty(
            id,
            terminal41::test_support::TestTerm::new_80x24().inner,
            "exec cat",
        );
        let tab = Tab {
            id,
            terminal: endpoint.terminal.clone(),
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: 0,
            terminal_thread,
        };
        (tab, endpoint, None)
    };
    let route = tab.route.clone();
    renderer.tabs.push(tab);
    let path = dir.path().join("session.rec");
    let (writing, write_started) = mpsc::channel();
    let (resume, resume_write) = mpsc::channel();
    let (finished, completed) = mpsc::channel();
    endpoint
        .recorder
        .start(
            PreparedRecording::with_test_writer(
                path.clone(),
                GatedFile {
                    file: std::fs::File::create(&path).unwrap(),
                    gate: Some((writing, resume_write)),
                },
            )
            .unwrap(),
            move |result| finished.send(result).unwrap(),
        )
        .unwrap();
    if let Some(start_terminal) = start_terminal {
        start_terminal().unwrap();
    } else {
        endpoint.recorder.write_chunk(b"accepted before close");
    }
    let timeout = Duration::from_secs(5);
    write_started.recv_timeout(timeout).unwrap();
    if child_exited {
        endpoint.writer.write(b" with a queued tail\n").unwrap();
        let deadline = Instant::now() + timeout;
        while !route.exited.load(Ordering::Acquire) || !route.output_drained.load(Ordering::Acquire)
        {
            let wait = deadline.saturating_duration_since(Instant::now());
            assert!(!wait.is_zero(), "child EOF did not reach the renderer");
            std::thread::park_timeout(wait);
        }
    } else {
        endpoint.recorder.write_chunk(b" with a queued tail");
    }
    window.input.endpoints.insert(id, endpoint);
    window.input.active_tab = Some(id);
    match trigger {
        RecordingCloseTrigger::ChildExit => renderer.drain_child_exit_notifications(),
        RecordingCloseTrigger::Tab => {
            crate::window_host::input::run_local_action(&mut window, Action::CloseActiveTab, id);
            renderer.drain_render_events();
        }
        RecordingCloseTrigger::Quit => renderer.handle_render_event(&RenderEvent::ReviewQuitWindow),
    }
    for message in messages.try_iter() {
        if let AppEvent::Window(_, message) = message {
            window.handle_message(message).unwrap();
        }
    }
    assert!(window.modals.recording_popup.is_some());
    if matches!(trigger, RecordingCloseTrigger::Quit) {
        assert!(crate::window_host::input::handle_recording_popup_key(
            &mut window,
            &winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
        ));
        renderer.drain_render_events();
        assert!(messages.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::QuitWindowCanceled)
        )));
        assert!(!renderer.should_exit);
        assert!(window.input.endpoints[&id].recorder.is_capturing());
        window.modals.quit_recording_review = false;
        renderer.handle_render_event(&RenderEvent::CancelQuitWindow);
        renderer.handle_render_event(&RenderEvent::ReviewQuitWindow);
        for event in messages.try_iter() {
            if let AppEvent::Window(_, message) = event {
                window.handle_message(message).unwrap();
            }
        }
    }
    if !child_exited {
        crate::window_host::confirm_recording_close(&mut window);
    }
    if matches!(trigger, RecordingCloseTrigger::Quit) {
        renderer.drain_render_events();
        assert!(messages.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::QuitWindowApproved)
        )));
        assert!(window.input.endpoints[&id].recorder.is_capturing());
        assert!(!renderer.waiting_for_recordings);
        assert!(!renderer.should_exit);
        renderer.handle_render_event(&RenderEvent::CommitQuitWindow);
        for event in messages.try_iter() {
            if let AppEvent::Window(_, message) = event {
                window.handle_message(message).unwrap();
            }
        }
        assert!(matches!(
            window.modals.recording_popup,
            Some(crate::window_host::RecordingPopupState::FinishingWindow { .. })
        ));
    }
    assert!(matches!(
        completed.recv_timeout(Duration::from_millis(2100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    renderer.drain_render_events();
    assert!(!renderer.should_exit);
    resume.send(()).unwrap();
    let result = completed.recv_timeout(timeout).unwrap();
    assert!(matches!(result.end, RecordingEnd::Complete));
    crate::window_host::settle_close_recording(&mut window, &result);
    renderer.drain_render_events();
    assert!(renderer.should_exit);
    assert_eq!(
        std::fs::read(path).unwrap(),
        b"accepted before close with a queued tail"
    );
}
