mod close;
mod command_editor_config;
pub(crate) mod frame_prep;
pub(crate) mod grid;
#[cfg(feature = "hardware-accelerated")]
mod hardware;
mod pasted_background;
pub(crate) mod script_status;
pub(crate) mod startup_background;
#[cfg(test)]
mod sticky_prompt;
pub(crate) mod tab_launch;
pub(crate) mod tab_presentation;
mod tab_ui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
#[cfg(all(test, feature = "hardware-accelerated"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use config41::BellMode;
use config41::Config;
use config41::ConfigChange;
use config41::PowerPreference;
use config41::VSync;
use config41::config;
use config41::config_snapshot;
#[cfg(test)]
use config41::keybindings::Action;
use font41::FontSystem;
use parking_lot::Mutex;
use renderer41::compute_gutter_width;
use term41::split::LayoutConstraints;
use term41::split::SplitLayout;
#[cfg(all(test, unix))]
use terminal41::TerminalProcessor;
use view41::ViewRect;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

#[cfg(all(test, unix))]
use self::test_support::connect_renderer;
#[cfg(all(test, unix))]
use self::test_support::test_tab_pty;
#[cfg(all(test, any(unix, feature = "hardware-accelerated")))]
use crate::app_events::AppEvent;
use crate::app_events::WindowLifecycleEvent;
use crate::app_events::WindowProxy;
use crate::renderer::command_editor_config::CommandEditorConfigSync;
use crate::renderer::command_editor_config::synced_command_editor_config;
use crate::renderer::grid::resize_tab_to_grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
use crate::renderer::pasted_background::PreparedWallpaperPaste;
use crate::renderer::pasted_background::WallpaperPasteWorker;
use crate::renderer::pasted_background::clear_pasted_backgrounds;
use crate::renderer::pasted_background::effective_background;
use crate::renderer::script_status::ScriptPresentation;
pub(crate) use crate::renderer::tab_launch::NewTabPlacement;
pub(crate) use crate::renderer::tab_launch::TabLaunchTarget;
pub(crate) use crate::renderer::tab_ui::move_tab;
#[cfg(all(test, unix))]
use crate::scripting::ScriptOutput;
#[cfg(all(test, unix))]
use crate::scripting::StatusText;
use crate::session;
use crate::split_state::PaneRemoval;
use crate::split_state::TabSplits;
use crate::split_state::layout_constraints;
use crate::tab_transfer::Tab;
use crate::tab_transfer::TabAttachment;
use crate::tab_transfer::TabTransfer;
#[cfg(test)]
use crate::window_host::CloseMessage;
use crate::window_host::CommandMessage;
use crate::window_host::InputState;
use crate::window_host::RenderAction;
use crate::window_host::SoftwareRendererUpdate;
#[cfg(feature = "hardware-accelerated")]
#[cfg(test)]
use crate::window_host::SurfaceMessage;
use crate::window_host::TabId;
use crate::window_host::TabLifecycleMessage;
use crate::window_host::ViewId;
use crate::window_host::WindowMessage;
#[cfg(all(test, any(unix, feature = "hardware-accelerated")))]
use crate::window_host::headless_host;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabReorderDestination {
    Before(TabId),
    After(TabId),
    End,
}

pub(crate) fn reorder_tab<T>(
    tabs: &mut Vec<T>,
    id: impl Fn(&T) -> TabId,
    source: TabId,
    destination: TabReorderDestination,
) -> bool {
    let Some(from_idx) = tabs.iter().position(|tab| id(tab) == source) else {
        return false;
    };
    let insertion = match destination {
        TabReorderDestination::Before(anchor) | TabReorderDestination::After(anchor) => {
            let Some(anchor_idx) = tabs.iter().position(|tab| id(tab) == anchor) else {
                return false;
            };
            anchor_idx + usize::from(matches!(destination, TabReorderDestination::After(_)))
        }
        TabReorderDestination::End => tabs.len(),
    };
    // Removing the source shifts any later insertion point one slot left.
    move_tab(
        tabs,
        from_idx,
        insertion - usize::from(insertion > from_idx),
    )
}

/// Tab close target paired with the views the window thread marked closing,
/// so the renderer can cancel those view marks even if the tab already left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabCloseRequest {
    pub(crate) tab_id: TabId,
    pub(crate) views: Vec<ViewId>,
}

/// Ordered window actions sent to the rendering thread. Terminal bells use
/// a separate coalesced notification because the PTY can generate them.
#[derive(Debug)]
pub(crate) enum RenderEvent {
    Resized {
        width: u32,
        height: u32,
    },
    ReconcileActiveGrid,
    InitialFontResizeDeclined,
    Action(RenderAction),
    SpawnNewTab {
        launch: session::SessionLaunch,
        focus_request: u64,
        placement: NewTabPlacement,
    },
    SplitPane {
        target: ViewId,
        axis: term41::split::SplitAxis,
        launch: session::SessionLaunch,
        focus_request: u64,
    },
    SetActiveTab(TabId, u64),
    FocusPane(ViewId, u64),
    ResizePane(term41::split::ResizeDirection),
    SetDividerRatio {
        tab_id: TabId,
        node_id: term41::split::SplitNodeId,
        ratio: f32,
    },
    TogglePaneZoom,
    EqualizePanes,
    BreakPaneToTab {
        pane_id: ViewId,
        new_tab_id: TabId,
    },
    ReorderTab {
        tab_id: TabId,
        destination: TabReorderDestination,
    },
    CloseTab(TabCloseRequest),
    ClosePane(ViewId),
    DiscardFailedTab(ViewId),
    TabLaunchFailureHandled(u64),
    CloseOtherTabs {
        keep: TabId,
        closing: Vec<TabCloseRequest>,
    },
    ReviewQuitWindow,
    ReturnUnpresentedTab(TabId),
    QuitRecordingsApproved,
    QuitRecordingsCanceled,
    CancelQuitWindow,
    CommitQuitWindow,
    CloseWindowConfirmed(Vec<ViewId>),
    CloseWindowConfirmationCanceled,
    CloseWindowAfterRecordings(Vec<ViewId>),
    CloseTabAfterRecordings(TabId),
    ClosePaneAfterRecordings(ViewId),
    CloseOtherTabsAfterRecordings {
        keep: TabId,
        closing: Vec<TabId>,
    },
    CancelWindowClose,
    RestoreConfiguredBackground(u64),
    /// The window's DPI scale factor changed (e.g. moved to a different
    /// monitor). The render thread rescales font metrics and re-rasterizes
    /// glyphs.
    ScaleFactorChanged {
        scale_factor: f64,
    },
    #[cfg(feature = "hardware-accelerated")]
    InvalidateImeCursorArea,
}

pub(crate) struct RenderRestartSettings {
    pub(crate) opacity: f32,
    power_preference: PowerPreference,
    vsync: VSync,
}

impl RenderRestartSettings {
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            opacity: config.opacity,
            power_preference: config.power_preference,
            vsync: config.vsync,
        }
    }

    pub(crate) fn apply_to(
        &self,
        config: &mut Config,
    ) {
        config.opacity = self.opacity;
        config.power_preference = self.power_preference;
        config.vsync = self.vsync;
    }
}

/// Coalesce watcher notifications until the render thread reads the live
/// config.
#[derive(Default)]
pub(crate) struct PendingConfigReload(AtomicU8);

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ConfigReloads: u8 {
        const SETTINGS = 1 << 0;
        const SCRIPTS = 1 << 1;
        const CATALOGS = 1 << 2;
    }
}

impl PendingConfigReload {
    /// Return whether the render thread needs a wake.
    pub(crate) fn queue(
        &self,
        change: ConfigChange,
    ) -> bool {
        let mut updates = ConfigReloads::empty();
        updates.set(ConfigReloads::SETTINGS, change.settings_changed);
        updates.set(ConfigReloads::SCRIPTS, change.scripts_changed);
        updates.set(ConfigReloads::CATALOGS, change.catalogs_changed);
        !updates.is_empty() && self.0.fetch_or(updates.bits(), Ordering::Release) == 0
    }

    #[cfg(any(feature = "hardware-accelerated", test))]
    fn is_pending(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    fn take(&self) -> ConfigReloads {
        ConfigReloads::from_bits_retain(self.0.swap(0, Ordering::Acquire))
    }
}

#[cfg(test)]
#[test]
fn config_reload_coalesces_categories_until_consumed() {
    let pending = PendingConfigReload::default();
    let catalog = ConfigChange {
        catalogs_changed: true,
        ..ConfigChange::default()
    };
    let script = ConfigChange {
        scripts_changed: true,
        ..ConfigChange::default()
    };
    assert!(!pending.queue(ConfigChange::default()));
    assert!(pending.queue(catalog));
    assert!(!pending.queue(ConfigChange::SETTINGS));
    assert!(!pending.queue(script));
    assert!(!pending.queue(catalog));
    assert_eq!(pending.take(), ConfigReloads::all());
    assert!(!pending.is_pending());
    assert!(pending.queue(catalog));
    assert_eq!(pending.take(), ConfigReloads::CATALOGS);
}

pub struct RenderHost {
    session: SessionState,
    software: SoftwareDriver,
    #[cfg(feature = "hardware-accelerated")]
    hardware: hardware::HardwareDriver,
    window: Option<Arc<Window>>,
}

const INITIAL_FONT_RESIZE_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialFontFit {
    /// No startup font fit is pending.
    Inactive,
    /// Waiting for initial font discovery to finish so `WindowHost` can resize
    /// the opening window to the configured grid.
    PendingDiscovery,
    /// Sent `WindowMessage::InitialFontMetrics` and deferred the PTY grid sync
    /// until `WindowHost` confirms the resized window, declines the resize, or
    /// this fallback deadline expires.
    WaitingForWindowResize(Instant),
}

struct SessionState {
    render_updates: Vec<SessionRenderUpdate>,
    event_rx: mpsc::Receiver<RenderEvent>,
    transfer_rx: mpsc::Receiver<TabTransfer>,
    config_reload: Arc<PendingConfigReload>,
    proxy: WindowProxy,

    tabs: Vec<Tab>,
    splits: TabSplits,
    uncommitted_attachments: HashMap<TabId, (Vec<ViewId>, Weak<TabAttachment>)>,
    pending_departures: usize,
    startup_complete: bool,
    initial_tab_id: Option<(TabId, ViewId)>,
    active_tab_id: ViewId,
    launch_directory: Option<PathBuf>,
    font_system: FontSystem,

    config: Config,
    requested_dpi_scale: Option<f32>,
    requested_render_settings: RenderRestartSettings,

    script_presentation: ScriptPresentation,

    /// Last known window size in physical pixels. Updated on Resized events.
    window_size: (u32, u32),
    /// Monotonic counter for real window/grid changes. Tabs record the last
    /// epoch they were resized to so activation can reconcile stale tabs.
    window_resize_epoch: u64,
    initial_font_fit: InitialFontFit,

    render_thread_handle: Arc<term41::RenderWake>,

    wallpaper_paste: Option<WallpaperPasteWorker>,
    pasted_background_generation: Option<u64>,
    tab_launches: tab_launch::TabLaunches,
    input_state: Arc<Mutex<InputState>>,

    should_exit: bool,
    close: close::WindowClose,
}

enum SessionRenderUpdate {
    #[cfg(feature = "hardware-accelerated")]
    Resize(u32, u32),
    Layout,
    ResetGlyphAtlas,
    #[cfg(feature = "hardware-accelerated")]
    InvalidateFrame,
    #[cfg(feature = "hardware-accelerated")]
    InvalidateImeCursorArea,
    Background {
        path: Option<PathBuf>,
        opacity: f32,
        replace: bool,
    },
    #[cfg(feature = "hardware-accelerated")]
    Shaders(Vec<config41::ShaderSource>),
    PastedBackgroundCleared(u64),
    Bell,
}

#[derive(Default)]
struct SoftwareDriver {
    background_load: Option<image41::background::BackgroundLoad>,
}

enum FrameTarget<'a> {
    Software(&'a mut SoftwareDriver),
    #[cfg(feature = "hardware-accelerated")]
    Hardware(&'a mut hardware::HardwareDriver),
}

impl RenderHost {
    pub(crate) fn new(
        event_rx: mpsc::Receiver<RenderEvent>,
        transfer_rx: mpsc::Receiver<TabTransfer>,
        config_reload: Arc<PendingConfigReload>,
        proxy: WindowProxy,
        font_system: FontSystem,
        config: Config,
        input_state: Arc<Mutex<InputState>>,
        render_thread_handle: Arc<term41::RenderWake>,
        initial_tab_id: ViewId,
        launch_directory: Option<PathBuf>,
    ) -> Self {
        let script_presentation = ScriptPresentation::new(&config, render_thread_handle.clone());
        Self {
            #[cfg(feature = "hardware-accelerated")]
            hardware: hardware::HardwareDriver::default(),
            software: SoftwareDriver::default(),
            window: None,
            session: SessionState {
                render_updates: Vec::new(),
                event_rx,
                transfer_rx,
                config_reload,
                proxy,
                tabs: Vec::new(),
                splits: TabSplits::default(),
                uncommitted_attachments: HashMap::new(),
                pending_departures: 0,
                startup_complete: false,
                initial_tab_id: None,
                active_tab_id: initial_tab_id,
                launch_directory,
                font_system,
                requested_dpi_scale: config.dpi_scale,
                requested_render_settings: RenderRestartSettings::from_config(&config),
                config,
                script_presentation,
                window_size: (0, 0),
                window_resize_epoch: 0,
                initial_font_fit: InitialFontFit::Inactive,
                render_thread_handle,
                wallpaper_paste: None,
                pasted_background_generation: None,
                tab_launches: Default::default(),
                input_state,
                should_exit: false,
                close: close::WindowClose::default(),
            },
        }
    }

    pub(crate) fn set_initial_tab_id(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
    ) {
        self.session.initial_tab_id = Some((tab_id, view_id));
    }

    // -- Main loop ----------------------------------------------------------

    pub fn run(
        &mut self,
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        startup_release_rx: mpsc::Receiver<Vec<Tab>>,
        start_time: Instant,
        app_started: Instant,
        background: Option<startup_background::StartupBackground>,
        fit_initial_fonts: bool,
    ) -> Result<(), &'static str> {
        self.window = Some(window.clone());
        // Apply DPI scale factor: honour the config override if set,
        // otherwise use the monitor's native scale.
        let scale = self
            .session
            .config
            .dpi_scale
            .unwrap_or_else(|| window.scale_factor() as f32);
        self.session.font_system.set_scale_factor(scale);
        self.session.initial_font_fit = if fit_initial_fonts {
            InitialFontFit::PendingDiscovery
        } else {
            InitialFontFit::Inactive
        };
        self.session.sync_input_state();

        let initial_size = window.inner_size();
        self.session.window_size = (initial_size.width, initial_size.height);
        self.session
            .font_system
            .wake_when_fonts_ready(std::thread::current());
        self.session.notify_window_grid_changed();

        cfg_if::cfg_if! {
            if #[cfg(feature = "hardware-accelerated")] {
                self.run_hardware_loop(window, display, startup_release_rx, start_time, app_started, background)
            } else {
                let _ = (display, start_time, app_started, background);
                info!("hardware acceleration disabled; using software rendering");
                if !self.session.config.shaders.is_empty() {
                    warn!(
                        "shaders require hardware acceleration; ignoring configured shaders in \
                         software rendering"
                    );
                }
                self.run_software_loop(&startup_release_rx);
                Ok(())
            }
        }
    }

    /// Manage sessions and scripts while the window thread presents frames.
    #[cfg(not(feature = "hardware-accelerated"))]
    fn run_software_loop(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
    ) {
        self.session
            .proxy
            .send_event(WindowMessage::Software(SoftwareRendererUpdate::Use));
        let Ok(tabs) = startup_release_rx.recv() else {
            return;
        };
        self.session.accept_startup_tabs(tabs);
        self.run_software_frames();
    }

    fn run_software_frames(&mut self) {
        let session = &mut self.session;
        session.render_thread_handle.notify();
        session.send_software_layout();
        let (path, generation) = effective_background(&session.config).into_path_and_generation();
        session.update_background(path, false);
        session.pasted_background_generation = generation;

        while self.software_tick() {
            wait_for_work(&self.session, self.software.background_wait());
        }
    }

    fn software_tick(&mut self) -> bool {
        let session = &mut self.session;
        // A notification posted after the event drain belongs to the next tick.
        let redraw_requested = session.render_thread_handle.take_redraw();
        let font_generation = session.font_system.font_generation();
        let mut target = FrameTarget::Software(&mut self.software);
        if !run_session_tick(session, &mut target) {
            return false;
        }

        let fonts_changed = session.sync_loaded_font_metrics()
            || session.font_system.font_generation() != font_generation;
        apply_render_updates(session, &mut target);
        self.software.finish_background_load(&session.proxy);
        let redraw = redraw_requested || fonts_changed;
        if redraw
            && let Some(active_idx) = session
                .tabs
                .iter()
                .position(|tab| tab.id == session.active_tab_id)
        {
            let snapshot = frame_prep::read_snapshot(&session.tabs[active_idx].snapshot_output);
            let tab_position = session.active_tab_position(active_idx);
            session.script_presentation.sync_software_script(
                &session.tabs,
                active_idx,
                tab_position,
                &snapshot,
                &session.proxy,
            );
        }
        if redraw && let Some(window) = &self.window {
            window.request_redraw();
        }
        true
    }
}

fn wait_for_work(
    session: &SessionState,
    frame_wait: Option<Duration>,
) {
    match frame_wait
        .into_iter()
        .chain(session.tab_launch_wait())
        .chain(session.initial_font_fit_wait())
        .min()
    {
        Some(duration) => std::thread::park_timeout(duration),
        None => std::thread::park(),
    }
}

fn run_session_tick(
    session: &mut SessionState,
    target: &mut FrameTarget<'_>,
) -> bool {
    finish_wallpaper_paste(session, target);
    let running = session.session_tick();
    apply_render_updates(session, target);
    running
}

fn apply_render_updates(
    session: &mut SessionState,
    target: &mut FrameTarget<'_>,
) {
    for update in session.render_updates.drain(..) {
        match &mut *target {
            FrameTarget::Software(driver) => match update {
                SessionRenderUpdate::Layout => {
                    send_software_layout(&session.proxy, &session.font_system, &session.config)
                }
                SessionRenderUpdate::Background {
                    path,
                    opacity,
                    replace,
                } => {
                    driver.update_background(&session.proxy, path, opacity, replace);
                }
                SessionRenderUpdate::PastedBackgroundCleared(generation) => {
                    session.proxy.pasted_background_cleared(generation);
                }
                SessionRenderUpdate::Bell => {
                    session
                        .proxy
                        .send_event(WindowMessage::Software(SoftwareRendererUpdate::Bell));
                }
                SessionRenderUpdate::ResetGlyphAtlas => {}
                #[cfg(feature = "hardware-accelerated")]
                SessionRenderUpdate::Shaders(shaders) => {
                    if !shaders.is_empty() {
                        warn!(
                            "shaders require hardware acceleration; ignoring configured shaders \
                             in software rendering"
                        );
                    }
                }
                #[cfg(feature = "hardware-accelerated")]
                SessionRenderUpdate::Resize(..)
                | SessionRenderUpdate::InvalidateFrame
                | SessionRenderUpdate::InvalidateImeCursorArea => {}
            },
            #[cfg(feature = "hardware-accelerated")]
            FrameTarget::Hardware(driver) => match (driver.renderer.as_mut(), update) {
                (_, SessionRenderUpdate::PastedBackgroundCleared(generation)) => {
                    session.proxy.pasted_background_cleared(generation);
                }
                (Some(renderer), SessionRenderUpdate::Resize(width, height)) => {
                    renderer.resize(winit::dpi::PhysicalSize::new(width, height));
                }
                (Some(renderer), SessionRenderUpdate::Layout) => {
                    renderer.set_gutter_enabled(session.config.gutter);
                }
                (Some(renderer), SessionRenderUpdate::ResetGlyphAtlas) => {
                    renderer.reset_glyph_atlas()
                }
                (Some(_), SessionRenderUpdate::InvalidateFrame) => {
                    driver.last_rendered_tab_id = None
                }
                (_, SessionRenderUpdate::InvalidateImeCursorArea) => {
                    driver.invalidate_ime_cursor_area();
                }
                (
                    Some(renderer),
                    SessionRenderUpdate::Background {
                        path,
                        opacity,
                        replace,
                    },
                ) => {
                    if replace {
                        renderer.replace_background(path.as_deref(), opacity);
                    } else {
                        renderer.set_background(path.as_deref(), opacity);
                    }
                }
                (Some(renderer), SessionRenderUpdate::Shaders(shaders)) => {
                    let warnings = renderer.set_shaders(&shaders);
                    driver.last_rendered_tab_id = None;
                    if let Some(first) = warnings.first() {
                        session
                            .proxy
                            .send_event(WindowMessage::ShowToast(format!("Shader error: {first}")));
                    }
                }
                (Some(renderer), SessionRenderUpdate::Bell) => renderer.notify_bell(),
                (None, _) => {}
            },
        }
    }
}

fn send_software_layout(
    proxy: &WindowProxy,
    fonts: &FontSystem,
    config: &Config,
) {
    proxy.send_event(WindowMessage::Software(SoftwareRendererUpdate::Layout {
        fonts: Box::new(fonts.fork()),
        gutter: config.gutter,
        new_tab_text: config.new_tab_text.clone(),
    }));
}

impl SoftwareDriver {
    fn background_wait(&self) -> Option<Duration> {
        self.background_load
            .as_ref()
            .and_then(image41::background::BackgroundLoad::retry_wait)
    }

    fn update_background(
        &mut self,
        proxy: &WindowProxy,
        path: Option<PathBuf>,
        opacity: f32,
        replace: bool,
    ) {
        if !replace
            && let Some(pending) = self.background_load.as_mut()
            && path.as_ref() == Some(&pending.path)
        {
            pending.opacity = opacity;
            return;
        }
        self.background_load =
            path.map(|path| image41::background::BackgroundLoad::new(path, opacity, replace, None));
        if self.background_load.is_none() {
            proxy.send_event(WindowMessage::Software(
                SoftwareRendererUpdate::Background {
                    background: None,
                    opacity,
                    replace,
                },
            ));
        }
    }

    fn finish_background_load(
        &mut self,
        proxy: &WindowProxy,
    ) {
        let Some(result) = self
            .background_load
            .as_mut()
            .and_then(image41::background::BackgroundLoad::poll)
        else {
            return;
        };
        let load = self.background_load.take().expect("polled background load");
        let path = load.path.clone();
        let update = match result {
            Ok(loaded) => SoftwareRendererUpdate::PreparedBackground {
                path,
                opacity: load.opacity,
                playback: loaded.playback,
                first: loaded.first,
                replace: load.replace,
            },
            Err(error) => {
                warn!("Cannot load background {}: {error}", path.display());
                SoftwareRendererUpdate::Background {
                    background: Some((path, None)),
                    opacity: load.opacity,
                    replace: load.replace,
                }
            }
        };
        proxy.send_event(WindowMessage::Software(update));
    }
}

fn finish_wallpaper_paste(
    session: &mut SessionState,
    target: &mut FrameTarget<'_>,
) {
    let Some(result) = session
        .wallpaper_paste
        .as_mut()
        .and_then(WallpaperPasteWorker::try_finish)
    else {
        return;
    };
    let result = result.and_then(|paste| commit_wallpaper_paste(session, target, paste));
    if let Err(error) = result {
        warn!("paste-as-background: {error}");
        session.fire_ui_bell();
    }
    session.wallpaper_paste = None;
}

fn commit_wallpaper_paste(
    session: &mut SessionState,
    target: &mut FrameTarget<'_>,
    paste: PreparedWallpaperPaste,
) -> std::io::Result<()> {
    let PreparedWallpaperPaste {
        file,
        playback,
        first,
    } = paste;
    let generation = file.generation();
    let opacity = session.config.background_opacity;
    match target {
        #[cfg(feature = "hardware-accelerated")]
        FrameTarget::Hardware(driver) => {
            let renderer = driver.renderer.as_mut().expect("active GPU renderer");
            let background = renderer.prepare_background(
                file.destination().to_path_buf(),
                opacity,
                playback.clone(),
                first,
            )?;
            if file.save(&playback)?.is_some() {
                session.pasted_background_generation = Some(generation);
                background.install();
            }
        }
        FrameTarget::Software(driver) => {
            if let Some(path) = file.save(&playback)? {
                driver.background_load = None;
                session.pasted_background_generation = Some(generation);
                session.proxy.send_event(WindowMessage::Software(
                    SoftwareRendererUpdate::PreparedBackground {
                        path,
                        opacity,
                        playback,
                        first,
                        replace: true,
                    },
                ));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
impl RenderHost {
    pub(crate) fn accept_startup_tabs(
        &mut self,
        tabs: Vec<Tab>,
    ) {
        self.session.accept_startup_tabs(tabs);
    }

    pub(crate) fn drain_render_events(&mut self) {
        let mut target = FrameTarget::Software(&mut self.software);
        finish_wallpaper_paste(&mut self.session, &mut target);
        self.session.drain_render_events();
        apply_render_updates(&mut self.session, &mut target);
    }

    pub(crate) fn drain_transfers(&mut self) {
        self.session.drain_transfers();
    }

    pub(crate) fn drain_child_exit_notifications(&mut self) {
        self.session.drain_child_exit_notifications();
    }

    pub(crate) fn accept_startup_tabs_with_ids(
        &mut self,
        startup_tabs: Vec<(TabId, Tab)>,
    ) {
        self.session.accept_startup_tabs_with_ids(startup_tabs);
    }

    pub(crate) fn active_tab_for_test(&self) -> Option<ViewId> {
        self.session.active_tab_for_test()
    }

    pub(crate) fn pending_departures_for_test(&self) -> usize {
        self.session.pending_departures_for_test()
    }

    pub(crate) fn is_stopping_for_test(&self) -> bool {
        self.session.is_stopping_for_test()
    }

    pub(crate) fn install_split_pane_for_test(
        &mut self,
        target: ViewId,
        axis: term41::split::SplitAxis,
        pane: Tab,
        resize: Option<(term41::split::ResizeDirection, f32)>,
        zoom: bool,
    ) {
        let pane_id = pane.id;
        self.session.tabs.push(pane);
        assert!(self.session.splits.split_pane(target, axis, pane_id));
        if let Some((direction, delta)) = resize {
            assert!(self.session.splits.resize_pane(pane_id, direction, delta));
        }
        if zoom {
            assert_eq!(self.session.splits.toggle_zoom(pane_id), Some(true));
        }
        self.session.active_tab_id = pane_id;
        self.session.reconcile_active_tab_grid();
    }

    pub(crate) fn split_tree_for_test(
        &self,
        tab_id: TabId,
    ) -> Option<term41::split::SplitTree> {
        self.session.splits.tab(tab_id).map(|tab| tab.tree.clone())
    }

    pub(crate) fn install_new_tab_for_test(
        &mut self,
        session: session::Session,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        self.session.install_new_tab(session, focus_request, target);
    }

    fn session_tick(&mut self) -> bool {
        run_session_tick(
            &mut self.session,
            &mut FrameTarget::Software(&mut self.software),
        )
    }

    fn handle_render_event(
        &mut self,
        event: &RenderEvent,
    ) {
        self.session.handle_render_event(event);
        apply_render_updates(
            &mut self.session,
            &mut FrameTarget::Software(&mut self.software),
        );
    }

    fn apply_config(
        &mut self,
        config: Config,
        trim: bool,
    ) {
        self.session.apply_config(config, trim);
        apply_render_updates(
            &mut self.session,
            &mut FrameTarget::Software(&mut self.software),
        );
    }

    fn finish_clear_pasted_background(
        &mut self,
        result: std::io::Result<u64>,
    ) {
        self.session.finish_clear_pasted_background(result);
        apply_render_updates(
            &mut self.session,
            &mut FrameTarget::Software(&mut self.software),
        );
    }

    fn sync_loaded_font_metrics(&mut self) -> bool {
        let changed = self.session.sync_loaded_font_metrics();
        apply_render_updates(
            &mut self.session,
            &mut FrameTarget::Software(&mut self.software),
        );
        changed
    }
}

impl SessionState {
    fn session_tick(&mut self) -> bool {
        let launch_pending = self.tab_launches.has_pending();
        self.drain_render_events();
        self.drain_transfers();
        // A finished detach can leave the window empty while a launch runs.
        if self.startup_complete && launch_pending {
            self.exit_if_no_tabs_or_launches();
        }
        self.drain_child_exit_notifications();
        if self.should_exit {
            return false;
        }

        self.apply_config_change(self.config_reload.take());
        self.expire_initial_font_fit();
        true
    }

    pub(crate) fn drain_render_events(&mut self) {
        let mut pending_resize = None;
        let mut pending_divider: Option<(TabId, term41::split::SplitNodeId, f32)> = None;
        while !self.should_exit {
            match self.event_rx.try_recv() {
                Ok(event @ RenderEvent::Resized { .. }) => {
                    if let Some((tab_id, node_id, ratio)) = pending_divider.take() {
                        self.handle_render_event(&RenderEvent::SetDividerRatio {
                            tab_id,
                            node_id,
                            ratio,
                        });
                    }
                    pending_resize = Some(event);
                }
                Ok(RenderEvent::SetDividerRatio {
                    tab_id,
                    node_id,
                    ratio,
                }) => {
                    if let Some(resize) = pending_resize.take() {
                        self.handle_render_event(&resize);
                    }
                    if let Some((prev_tab, prev_id, prev_ratio)) = pending_divider
                        && (prev_tab, prev_id) != (tab_id, node_id)
                    {
                        self.handle_render_event(&RenderEvent::SetDividerRatio {
                            tab_id: prev_tab,
                            node_id: prev_id,
                            ratio: prev_ratio,
                        });
                    }
                    pending_divider = Some((tab_id, node_id, ratio));
                }
                Ok(event) => {
                    if let Some(resize) = pending_resize.take() {
                        self.handle_render_event(&resize);
                    }
                    if let Some((tab_id, node_id, ratio)) = pending_divider.take() {
                        self.handle_render_event(&RenderEvent::SetDividerRatio {
                            tab_id,
                            node_id,
                            ratio,
                        });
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
        if let Some((tab_id, node_id, ratio)) = pending_divider.filter(|_| !self.should_exit) {
            self.handle_render_event(&RenderEvent::SetDividerRatio {
                tab_id,
                node_id,
                ratio,
            });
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
        let initial_tab = self.initial_tab_id.take();
        let pairs = startup_tabs
            .into_iter()
            .map(|tab| {
                let tab_id = initial_tab
                    .filter(|(_, view_id)| *view_id == tab.id)
                    .map_or_else(session::next_tab_id, |(tab_id, _)| tab_id);
                (tab_id, tab)
            })
            .collect();
        self.accept_startup_tabs_with_ids(pairs);
    }

    pub(crate) fn accept_startup_tabs_with_ids(
        &mut self,
        startup_tabs: Vec<(TabId, Tab)>,
    ) {
        self.initial_tab_id = None;
        self.tabs.clear();
        self.splits = TabSplits::default();
        for (tab_id, tab) in startup_tabs {
            // The renderer now wakes for snapshots and requests redraws while
            // the software surface is still presenting.
            tab.route.set_startup_redraw(None);
            self.splits.add_single_tab(tab_id, tab.id, None);
            self.tabs.push(tab);
        }
        self.startup_complete = true;
        if self.tabs.is_empty() {
            self.sync_input_state();
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab_id) {
            self.active_tab_id = self.tabs[0].id;
        }
        self.splits.focus_pane(self.active_tab_id);
        self.update_unfitted_tab_cell_dimensions();
        self.reconcile_active_tab_grid();
        self.sync_active_input_tab();
    }

    pub(crate) fn drain_child_exit_notifications(&mut self) {
        let launch_pending = self.tab_launches.has_pending();
        while !self.should_exit
            && let Some(tab) = self.tabs.iter().find(|tab| {
                !self.has_uncommitted_attachment(tab.id)
                    && (self.tabs.len() != 1
                        || (!self.close.recordings_pending()
                            && !self.close.quit_pending()
                            && self.pending_departures == 0
                            && (tab.route.retain_on_exit || !launch_pending)))
                    && tab.route.exited.load(Ordering::Acquire)
                    && tab.route.output_end.get().is_some()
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
                TabTransfer::Detach(tab_id) => {
                    if self.close.recordings_pending() {
                        self.proxy
                            .send_lifecycle_event(WindowLifecycleEvent::TabDetached(tab_id, None));
                        continue;
                    }
                    let detached = self
                        .splits
                        .tabs()
                        .iter()
                        .position(|tab| tab.tab_id == tab_id)
                        .filter(|&tab_idx| {
                            self.splits.tabs()[tab_idx]
                                .panes()
                                .iter()
                                .all(|pane_id| self.tabs.iter().any(|tab| tab.id == *pane_id))
                        })
                        .map(|tab_idx| {
                            self.pending_departures += 1;
                            let next_tab_id =
                                self.splits.tabs().get(tab_idx + 1).map(|tab| tab.tab_id);
                            let was_active =
                                self.splits.tab_id_for_pane(self.active_tab_id) == Some(tab_id);
                            let restore = crate::tab_transfer::TabRestore {
                                before: next_tab_id,
                                was_active,
                            };
                            let (_, split_tab) = self.splits.remove_tab(tab_id).unwrap();
                            let pane_ids = split_tab.panes();
                            let panes = self.take_detached_panes(&pane_ids);
                            self.sync_after_tabs_removed(
                                tab_idx,
                                PaneRemoval::RemovedTab {
                                    tab_id,
                                    tab_index: tab_idx,
                                },
                            );
                            crate::tab_transfer::DetachedTab {
                                group: crate::tab_transfer::TabGroup { split_tab, panes },
                                restore,
                            }
                        });
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::TabDetached(tab_id, detached));
                }
                TabTransfer::Attach {
                    tab_id,
                    tab,
                    before,
                    focus_generation,
                    recover_on_stop,
                } => {
                    let Some(mut group) = tab.attach() else {
                        continue;
                    };
                    if group.split_tab.tab_id != tab_id || group.panes.is_empty() {
                        continue;
                    }
                    let was_empty = self.tabs.is_empty();
                    let views = group.pane_ids();
                    let focused_view = group.focused_pane();
                    let idx = before
                        .and_then(|anchor| self.splits.panes_in_tab(anchor).into_iter().next())
                        .and_then(|anchor_view| {
                            self.tabs.iter().position(|tab| tab.id == anchor_view)
                        })
                        .unwrap_or(self.tabs.len());
                    if !self.splits.insert_split_tab(group.split_tab, before) {
                        continue;
                    }
                    for attached in &mut group.panes {
                        attached.window_sync_epoch = None;
                        attached.synced_grid = None;
                    }
                    if recover_on_stop {
                        self.uncommitted_attachments
                            .retain(|_, (_, slot)| slot.strong_count() != 0);
                        self.uncommitted_attachments
                            .insert(tab_id, (views.clone(), Arc::downgrade(&tab)));
                    }
                    let pane_count = group.panes.len();
                    self.tabs.splice(idx..idx, group.panes);
                    // The source can already have adopted a higher scrollback
                    // limit before this renderer receives its reload event.
                    let latest = config_snapshot();
                    for attached in &self.tabs[idx..idx + pane_count] {
                        grid::apply_tab_settings(
                            attached,
                            &latest,
                            latest.allows_scrollback_trim(),
                        );
                    }
                    let activated_at = {
                        let state = self.input_state.lock();
                        let generation = state.tab_focus_generation;
                        if was_empty || focus_generation == Some(generation) {
                            self.active_tab_id = focused_view;
                            Some(generation)
                        } else {
                            None
                        }
                    };
                    if self.active_tab_id == focused_view {
                        self.splits.focus_pane(focused_view);
                    }
                    let grid_size = self.current_window_grid_size();
                    let visible_after_attach =
                        if self.active_tab_id == focused_view && grid_size.is_some() {
                            self.splits.visible_panes_for_pane(focused_view)
                        } else {
                            Vec::new()
                        };
                    for attached in &self.tabs[idx..idx + pane_count] {
                        if !visible_after_attach.contains(&attached.id) {
                            // Background or zoomed-out panes keep their grid
                            // until shown, but their terminals and PTYs need
                            // the destination cell size.
                            update_terminal_cell_dimensions(attached, &self.font_system);
                        }
                    }
                    if self.active_tab_id == focused_view {
                        self.reconcile_active_tab_grid();
                    } else {
                        self.sync_pane_host_resize_permissions();
                        self.sync_input_state();
                    }
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::TabAttached {
                            id: tab_id,
                            views,
                            focused_view,
                            activated_at,
                        });
                }
                TabTransfer::FinishDetach => {
                    self.pending_departures -= 1;
                    self.exit_if_no_tabs_or_launches();
                }
                TabTransfer::Close(tab_id) => {
                    self.close_tab_group(tab_id);
                }
            }
        }
    }

    fn exit_if_no_tabs_or_launches(&mut self) {
        if self.tabs.is_empty() && self.pending_departures == 0 && !self.tab_launches.has_pending()
        {
            self.should_exit = true;
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn active_tab_for_test(&self) -> Option<ViewId> {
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

    fn initial_font_fit_wait(&self) -> Option<Duration> {
        match self.initial_font_fit {
            InitialFontFit::WaitingForWindowResize(deadline) => {
                Some(deadline.saturating_duration_since(Instant::now()))
            }
            InitialFontFit::Inactive | InitialFontFit::PendingDiscovery => None,
        }
    }

    fn waiting_for_initial_font_resize(&self) -> bool {
        matches!(
            self.initial_font_fit,
            InitialFontFit::WaitingForWindowResize(_)
        )
    }

    pub(super) fn initial_font_fit_expired(&self) -> bool {
        matches!(
            self.initial_font_fit,
            InitialFontFit::WaitingForWindowResize(deadline) if Instant::now() >= deadline
        )
    }

    fn finish_initial_font_fit(&mut self) {
        self.initial_font_fit = InitialFontFit::Inactive;
        if !self.sync_loaded_font_metrics() {
            self.sync_tab_font_dimensions();
        }
    }

    fn expire_initial_font_fit(&mut self) {
        if self.initial_font_fit_expired() {
            self.finish_initial_font_fit();
        }
    }

    fn sync_loaded_font_metrics(&mut self) -> bool {
        if self.waiting_for_initial_font_resize() {
            return false;
        }
        if self.initial_font_fit == InitialFontFit::PendingDiscovery {
            let mut probe = self.font_system.fork();
            probe.sync_loaded_fonts();
            if probe.font_discovery_pending() {
                return false;
            }
            let cell_width = probe.cell_width();
            let cell_height = probe.cell_height();
            let pitch_changed = (cell_width, cell_height)
                != (
                    self.font_system.cell_width(),
                    self.font_system.cell_height(),
                );
            // Once initial discovery finishes, let WindowHost check whether the
            // opening window still needs to resize for the final font metrics.
            self.proxy.send_event(WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter: self.config.gutter,
            });
            if pitch_changed {
                // Keep self.font_system on the provisional metrics until
                // WindowHost confirms or declines the resize (or the fallback
                // deadline expires) so the window size, PTY grid, glyphs, and
                // input cell coordinates stay mutually consistent.
                self.initial_font_fit = InitialFontFit::WaitingForWindowResize(
                    Instant::now() + INITIAL_FONT_RESIZE_TIMEOUT,
                );
                return false;
            }
            self.initial_font_fit = InitialFontFit::Inactive;
        }
        if !self.font_system.sync_loaded_fonts() {
            return false;
        }
        self.render_updates
            .push(SessionRenderUpdate::ResetGlyphAtlas);
        self.sync_tab_font_dimensions();
        self.render_updates.push(SessionRenderUpdate::Layout);
        true
    }

    fn send_software_layout(&self) {
        send_software_layout(&self.proxy, &self.font_system, &self.config);
    }

    // -- Event dispatch -----------------------------------------------------

    fn handle_render_event(
        &mut self,
        event: &RenderEvent,
    ) {
        match event {
            RenderEvent::Resized { width, height } => {
                let size = (*width, *height);
                if self.window_size != size {
                    self.window_size = size;
                    #[cfg(feature = "hardware-accelerated")]
                    self.render_updates
                        .push(SessionRenderUpdate::Resize(size.0, size.1));
                    if self.waiting_for_initial_font_resize() {
                        self.finish_initial_font_fit();
                    } else {
                        self.notify_window_grid_changed();
                    }
                }
            }
            RenderEvent::ReconcileActiveGrid => {
                self.reconcile_active_tab_grid();
            }
            RenderEvent::InitialFontResizeDeclined => {
                if self.waiting_for_initial_font_resize() {
                    self.finish_initial_font_fit();
                }
            }
            RenderEvent::Action(action) => {
                self.run_action(*action);
            }
            RenderEvent::SpawnNewTab {
                launch,
                focus_request,
                placement,
            } => {
                self.enqueue_tab_launch(
                    launch,
                    *focus_request,
                    TabLaunchTarget::NewTab(*placement),
                );
            }
            RenderEvent::SplitPane {
                target,
                axis,
                launch,
                focus_request,
            } => {
                self.enqueue_tab_launch(
                    launch,
                    *focus_request,
                    TabLaunchTarget::SplitPane(*target, *axis),
                );
            }
            RenderEvent::SetActiveTab(tab_id, focus_request) => {
                if let Some(pane_id) = self.splits.focused_pane_of_tab(*tab_id) {
                    self.activate_pane(pane_id);
                }
                self.proxy
                    .send_event(WindowMessage::Tab(TabLifecycleMessage::SetActive {
                        tab_id: self.active_tab().map(|tab| tab.id),
                        focus_request: Some(*focus_request),
                    }));
            }
            RenderEvent::FocusPane(pane_id, focus_request) => {
                if self.splits.contains_pane(*pane_id) {
                    self.activate_pane(*pane_id);
                }
                self.proxy
                    .send_event(WindowMessage::Tab(TabLifecycleMessage::SetActive {
                        tab_id: self.active_tab().map(|tab| tab.id),
                        focus_request: Some(*focus_request),
                    }));
            }
            RenderEvent::ResizePane(direction) => {
                const KEYBOARD_RESIZE_STEP: f32 = 0.05;
                if self
                    .splits
                    .resize_pane(self.active_tab_id, *direction, KEYBOARD_RESIZE_STEP)
                {
                    self.reconcile_active_tab_grid();
                }
            }
            RenderEvent::SetDividerRatio {
                tab_id,
                node_id,
                ratio,
            } => {
                if self.splits.tab_id_for_pane(self.active_tab_id) == Some(*tab_id)
                    && self.splits.set_divider_ratio(*tab_id, *node_id, *ratio)
                {
                    self.reconcile_active_tab_grid();
                }
            }
            RenderEvent::TogglePaneZoom => {
                if self.splits.toggle_zoom(self.active_tab_id).is_some() {
                    self.reconcile_active_tab_grid();
                    self.sync_active_input_tab();
                }
            }
            RenderEvent::EqualizePanes => {
                if self.splits.equalize(self.active_tab_id) {
                    self.reconcile_active_tab_grid();
                }
            }
            RenderEvent::BreakPaneToTab {
                pane_id,
                new_tab_id,
            } => {
                if !self.close.recordings_pending()
                    && !self.close.quit_pending()
                    && !self.has_uncommitted_attachment(*pane_id)
                    && self.splits.break_pane_to_tab(*pane_id, *new_tab_id)
                {
                    self.reconcile_active_tab_grid();
                    self.sync_active_input_tab();
                } else {
                    self.sync_input_state();
                }
            }
            RenderEvent::ReorderTab {
                tab_id,
                destination,
            } => {
                if self.splits.reorder(*tab_id, *destination) {
                    self.sync_input_state();
                }
            }
            RenderEvent::CloseOtherTabs { keep, closing } => {
                self.request_close_other_tabs(*keep, closing);
            }
            RenderEvent::CloseOtherTabsAfterRecordings { keep, closing } => {
                self.close_other_tabs_after_recordings(*keep, closing);
            }
            RenderEvent::ReviewQuitWindow => self.request_quit_review(),
            RenderEvent::ReturnUnpresentedTab(id) => self.return_unpresented_tab(*id),
            RenderEvent::QuitRecordingsApproved => self.approve_quit_recordings(),
            RenderEvent::QuitRecordingsCanceled => self.cancel_quit_window(),
            RenderEvent::CancelQuitWindow => self.reset_quit_window(),
            RenderEvent::CommitQuitWindow => self.commit_quit_window(),
            RenderEvent::CloseWindowConfirmed(tabs) => self.confirm_window_close(tabs),
            RenderEvent::CloseWindowConfirmationCanceled => {
                self.cancel_window_close_confirmation();
            }
            RenderEvent::CloseWindowAfterRecordings(tabs) => {
                self.close_window_after_recordings(tabs);
            }
            RenderEvent::CloseTabAfterRecordings(id) => self.close_tab_after_recordings(*id),
            RenderEvent::ClosePaneAfterRecordings(id) => self.close_pane_after_recordings(*id),
            RenderEvent::CancelWindowClose => self.cancel_window_close(),
            RenderEvent::RestoreConfiguredBackground(generation) => {
                self.restore_configured_background(*generation);
            }
            RenderEvent::CloseTab(request) => self.request_close_tab(request),
            RenderEvent::ClosePane(view_id) => self.request_close_pane(*view_id),
            RenderEvent::DiscardFailedTab(tab_id) => {
                if let Some(idx) = self.tabs.iter().position(|tab| tab.id == *tab_id) {
                    self.close_tab(idx);
                }
            }
            RenderEvent::TabLaunchFailureHandled(focus_request) => {
                self.finish_tab_launch_failure(*focus_request);
            }
            RenderEvent::ScaleFactorChanged { scale_factor } => {
                self.handle_scale_factor_changed(*scale_factor);
            }
            #[cfg(feature = "hardware-accelerated")]
            RenderEvent::InvalidateImeCursorArea => {
                self.render_updates
                    .push(SessionRenderUpdate::InvalidateImeCursorArea);
            }
        }
    }

    // -- Actions ------------------------------------------------------------

    fn run_action(
        &mut self,
        action: RenderAction,
    ) {
        match action {
            RenderAction::CloseWindow if !self.close.quit_pending() => {
                self.request_close_window(None)
            }
            RenderAction::CloseWindow => {}
            RenderAction::PasteAsBackground => self.handle_paste_as_background(),
            RenderAction::ClearPastedBackground => {
                self.finish_clear_pasted_background(clear_pasted_backgrounds())
            }
        }
    }

    // -- Background-image actions ------------------------------------------

    fn handle_paste_as_background(&mut self) {
        if self.wallpaper_paste.is_some() {
            return;
        }
        match WallpaperPasteWorker::start(self.render_thread_handle.clone()) {
            Ok(worker) => self.wallpaper_paste = Some(worker),
            Err(error) => {
                warn!("paste-as-background: could not start wallpaper worker: {error}");
                self.fire_ui_bell();
            }
        }
    }

    fn finish_clear_pasted_background(
        &mut self,
        result: std::io::Result<u64>,
    ) {
        let generation = match result {
            Ok(generation) => generation,
            Err(error) => {
                warn!("could not clear pasted wallpaper: {error}");
                self.fire_ui_bell();
                return;
            }
        };
        self.wallpaper_paste = None;
        self.restore_configured_background(generation);
        self.render_updates
            .push(SessionRenderUpdate::PastedBackgroundCleared(generation));
    }

    fn restore_configured_background(
        &mut self,
        generation: u64,
    ) {
        // The worker result can be processed before a clear broadcast arrives.
        if self
            .pasted_background_generation
            .is_some_and(|saved| saved > generation)
        {
            return;
        }
        self.update_background(self.config.background_image.clone(), false);
        self.pasted_background_generation = None;
    }

    fn update_background(
        &mut self,
        path: Option<PathBuf>,
        replace: bool,
    ) {
        self.render_updates.push(SessionRenderUpdate::Background {
            path,
            opacity: self.config.background_opacity,
            replace,
        });
    }

    fn fire_ui_bell(&mut self) {
        self.render_updates.push(SessionRenderUpdate::Bell);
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
        let was_waiting = self.waiting_for_initial_font_resize();
        let generation = self.font_system.font_generation();
        self.font_system.set_scale_factor(scale_factor as f32);
        if was_waiting {
            self.initial_font_fit = InitialFontFit::Inactive;
            self.font_system.sync_loaded_fonts();
        }
        if self.font_system.font_generation() == generation {
            return;
        }
        self.render_updates
            .push(SessionRenderUpdate::ResetGlyphAtlas);
        self.sync_tab_font_dimensions();
        self.render_updates.push(SessionRenderUpdate::Layout);
    }

    // -- Resize -------------------------------------------------------------

    fn active_content_rect(&self) -> Option<ViewRect> {
        let (width, height) = self.window_size;
        if width == 0 || height == 0 {
            return None;
        }
        let tab_bar_h = if self.tabs.is_empty() && self.splits.tab_count() == 0 {
            0
        } else {
            renderer41::layout::tab_bar_height(self.font_system.cell_height())
        };
        Some(ViewRect::new(
            0,
            tab_bar_h,
            width,
            height.saturating_sub(tab_bar_h),
        ))
    }

    fn layout_constraints(&self) -> LayoutConstraints {
        let cell_width = self.font_system.cell_width();
        let cell_height = self.font_system.cell_height();
        let gutter_width = if self.config.gutter {
            compute_gutter_width(cell_width)
        } else {
            0
        };
        layout_constraints(
            cell_width,
            cell_height,
            gutter_width,
            self.config.panes.divider_width,
        )
    }

    fn active_split_layout(&self) -> SplitLayout {
        if self.tabs.is_empty() {
            return SplitLayout::default();
        }
        let Some(content_rect) = self.active_content_rect() else {
            return SplitLayout::default();
        };
        self.splits
            .layout_for_pane(self.active_tab_id, content_rect, self.layout_constraints())
    }

    fn visible_pane_ids(&self) -> Vec<ViewId> {
        if self.tabs.is_empty() {
            return Vec::new();
        }
        self.splits.visible_panes_for_pane(self.active_tab_id)
    }

    fn active_tab_position(
        &self,
        active_idx: usize,
    ) -> (usize, usize) {
        if self.splits.tab_count() > 0 {
            let tab_idx = self
                .splits
                .tab_id_for_pane(self.active_tab_id)
                .and_then(|tab_id| {
                    self.splits
                        .tabs()
                        .iter()
                        .position(|tab| tab.tab_id == tab_id)
                })
                .unwrap_or(0);
            (tab_idx, self.splits.tab_count())
        } else {
            (active_idx, self.tabs.len())
        }
    }

    fn notify_window_grid_changed(&mut self) {
        self.window_resize_epoch += 1;
        self.reconcile_active_tab_grid();
    }

    fn reconcile_active_tab_grid(&mut self) {
        self.sync_pane_host_resize_permissions();
        if !self.tabs.is_empty()
            && let Some(content_rect) = self.active_content_rect()
        {
            let layout = self.splits.layout_for_pane(
                self.active_tab_id,
                content_rect,
                self.layout_constraints(),
            );
            let epoch = Some(self.window_resize_epoch);
            for slot in &layout.panes {
                let pane_id = slot.view_id;
                let grid = view41::view_grid_dimensions(
                    &self.font_system,
                    self.config.gutter,
                    (slot.rect.width, slot.rect.height),
                );
                let is_split = self.splits.is_pane_split(pane_id);
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == pane_id) {
                    if is_split || tab.window_sync_epoch != epoch || tab.synced_grid != Some(grid) {
                        resize_tab_to_grid(tab, grid.0, grid.1, &self.font_system);
                        tab.window_sync_epoch = epoch;
                        tab.synced_grid = Some(grid);
                    } else {
                        grid::retry_tab_pty_size(tab, &self.font_system);
                    }
                }
            }
        }
        self.sync_input_state();
    }

    fn sync_pane_host_resize_permissions(&self) {
        let configured = self.config.feature_permissions.host_resize;
        for tab in &self.tabs {
            let allow = configured && !self.splits.is_pane_split(tab.id);
            let mut terminal = tab.terminal.lock();
            if terminal.pane().protocol.feature_permissions.host_resize != allow {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow;
                });
            }
        }
    }

    fn current_window_grid_size(&self) -> Option<(u32, u32)> {
        let (width, height) = self.window_size;
        if width == 0 || height == 0 {
            return None;
        }
        Some(renderer41::layout::window_grid_dimensions(
            &self.font_system,
            self.config.gutter,
            self.window_size,
        ))
    }

    // -- Tab management -----------------------------------------------------

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == self.active_tab_id)
    }

    fn handle_child_exited(
        &mut self,
        tab_id: ViewId,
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
            let (_, removal) = self.take_tab(idx, true);
            self.sync_after_tabs_removed(idx, removal);
        }
    }

    fn sync_after_tabs_removed(
        &mut self,
        fallback_idx: usize,
        removal: PaneRemoval,
    ) {
        if self.tabs.is_empty() {
            self.sync_input_state();
            self.sync_active_input_tab();
            self.exit_if_no_tabs_or_launches();
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab_id) {
            let split_focus = match removal {
                PaneRemoval::RemovedFromSplit { new_focus, .. }
                    if self.tabs.iter().any(|tab| tab.id == new_focus) =>
                {
                    Some(new_focus)
                }
                PaneRemoval::RemovedTab { tab_index, .. } if self.splits.tab_count() > 0 => {
                    let next_idx = tab_index.min(self.splits.tab_count() - 1);
                    Some(self.splits.tabs()[next_idx].focused_pane())
                }
                _ if self.splits.tab_count() > 0 => {
                    let next_idx = fallback_idx.min(self.splits.tab_count() - 1);
                    Some(self.splits.tabs()[next_idx].focused_pane())
                }
                _ => None,
            };
            self.active_tab_id = split_focus
                .filter(|id| self.tabs.iter().any(|tab| tab.id == *id))
                .unwrap_or_else(|| {
                    let new_idx = fallback_idx.min(self.tabs.len() - 1);
                    self.tabs[new_idx].id
                });
        }
        self.splits.focus_pane(self.active_tab_id);
        self.reconcile_active_tab_grid();
        self.sync_active_input_tab();
    }

    // -- Config -------------------------------------------------------------

    fn apply_config_change(
        &mut self,
        reloads: ConfigReloads,
    ) {
        if reloads.contains(ConfigReloads::SETTINGS) {
            // The full snapshot includes the latest catalog and reloads scripts
            // once.
            let snapshot = config_snapshot();
            self.apply_config(
                (*snapshot.settings).clone(),
                snapshot.allows_scrollback_trim(),
            );
        } else {
            if reloads.contains(ConfigReloads::SCRIPTS) {
                self.reload_scripts();
            }
            if reloads.contains(ConfigReloads::CATALOGS) {
                self.apply_completion_catalog(config().command_editor.command_completions.clone());
            }
        }
    }

    fn reload_scripts(&mut self) {
        self.script_presentation
            .reload(&self.config, self.render_thread_handle.clone());
        #[cfg(feature = "hardware-accelerated")]
        self.render_updates
            .push(SessionRenderUpdate::InvalidateFrame);
    }

    fn apply_completion_catalog(
        &mut self,
        completions: Arc<[config41::CommandCompletionConfig]>,
    ) {
        if self.config.command_editor.command_completions == completions {
            return;
        }
        self.config.command_editor.command_completions = completions.clone();
        {
            let mut input = self.input_state.lock();
            std::sync::Arc::make_mut(&mut input.command_editor_config).command_completions =
                completions;
            input.invalidate_command_editor_completion_views();
        }
        self.proxy
            .send_event(WindowMessage::Command(CommandMessage::EditorConfigChanged));
    }

    fn apply_config(
        &mut self,
        mut next: Config,
        allow_scrollback_trim: bool,
    ) {
        let editor_sync = if self.config.command_editor.enabled != next.command_editor.enabled {
            CommandEditorConfigSync::ApplyConfiguredEnabled
        } else {
            CommandEditorConfigSync::PreserveRuntimeEnabled
        };
        let editor_changed = self.config.command_editor != next.command_editor;
        let gutter_changed = self.config.gutter != next.gutter;
        let panes_layout_changed = self.config.panes.divider_width != next.panes.divider_width;
        let panes_visual_changed =
            (self.config.panes.inactive_dim - next.panes.inactive_dim).abs() > f32::EPSILON;
        let font_layout_changed = next.fonts != self.config.fonts
            || (next.font_size - self.config.font_size).abs() > f32::EPSILON
            || next.font_supersampling != self.config.font_supersampling;
        let background_changed = next.background_image != self.config.background_image
            || (next.background_opacity - self.config.background_opacity).abs() > f32::EPSILON
            || (next.background_opacity == 0.0) != (self.config.background_opacity == 0.0);
        let shaders_changed = next.shaders != self.config.shaders
            || next
                .shaders
                .iter()
                .any(|shader| matches!(shader, config41::ShaderSource::Path(_)));

        self.warn_about_restart_settings(&next);
        // The native window and GPU can still be starting while we reload.
        let startup_render_settings = RenderRestartSettings::from_config(&self.config);
        startup_render_settings.apply_to(&mut next);
        next.dpi_scale = self.config.dpi_scale;
        self.config = next;

        for tab in &self.tabs {
            grid::apply_tab_settings(tab, &self.config, allow_scrollback_trim);
        }
        self.sync_pane_host_resize_permissions();
        self.reload_scripts();
        self.sync_input_state_with_editor_config(editor_sync);
        if editor_changed {
            self.proxy
                .send_event(WindowMessage::Command(CommandMessage::EditorConfigChanged));
        }
        if gutter_changed && !self.config.gutter {
            let popup = self.input_state.lock().gutter_popup.take();
            if let Some(popup) = popup
                && let Some(tab) = self.tabs.iter().find(|tab| tab.id == popup.view_id)
            {
                tab.terminal.lock().clear_selection();
                tab.terminal_thread.wake.notify_one();
            }
        }

        // Resize once with both changes to avoid reflowing through a narrower
        // grid.
        if font_layout_changed {
            self.initial_font_fit = InitialFontFit::Inactive;
            self.font_system.reload(
                self.config.fonts.clone(),
                self.config.font_size,
                self.config.font_supersampling,
            );
            self.render_updates
                .push(SessionRenderUpdate::ResetGlyphAtlas);
            self.sync_tab_font_dimensions();
        } else if gutter_changed || panes_layout_changed {
            self.notify_window_grid_changed();
        }
        if panes_visual_changed {
            #[cfg(feature = "hardware-accelerated")]
            self.render_updates
                .push(SessionRenderUpdate::InvalidateFrame);
            self.render_thread_handle.notify();
        }
        self.render_updates.push(SessionRenderUpdate::Layout);
        if background_changed {
            let (path, generation) = effective_background(&self.config).into_path_and_generation();
            let replace = generation.is_some() && generation != self.pasted_background_generation;
            self.update_background(path, replace);
            self.pasted_background_generation = generation;
        }
        if shaders_changed {
            #[cfg(feature = "hardware-accelerated")]
            self.render_updates
                .push(SessionRenderUpdate::Shaders(self.config.shaders.clone()));
            #[cfg(not(feature = "hardware-accelerated"))]
            if !self.config.shaders.is_empty() {
                warn!(
                    "shaders require hardware acceleration; ignoring configured shaders in \
                     software rendering"
                );
            }
        }
    }

    fn warn_about_restart_settings(
        &mut self,
        next: &Config,
    ) {
        if next.dpi_scale != self.requested_dpi_scale {
            warn!(
                "config: dpi_scale changed ({:?} to {:?}); restart to apply",
                self.requested_dpi_scale, next.dpi_scale
            );
            self.requested_dpi_scale = next.dpi_scale;
        }
        let requested = &mut self.requested_render_settings;
        if (next.opacity - requested.opacity).abs() > f32::EPSILON {
            warn!(
                "config: opacity changed ({} to {}); restart to apply",
                requested.opacity, next.opacity
            );
            requested.opacity = next.opacity;
        }
        if next.background_blur.is_enabled()
            && next.background_blur != self.config.background_blur
            && next.opacity >= 1.0
        {
            warn!("config: background_blur has no effect while opacity is 1.0");
        }
        if requested.power_preference != next.power_preference {
            warn!(
                "config: power_preference changed ({:?} to {:?}); restart to apply",
                requested.power_preference, next.power_preference
            );
            requested.power_preference = next.power_preference;
        }
        if requested.vsync != next.vsync {
            warn!(
                "config: vsync changed ({:?} to {:?}); restart to apply",
                requested.vsync, next.vsync
            );
            requested.vsync = next.vsync;
        }
    }

    fn handle_bell(
        &mut self,
        tab_id: ViewId,
    ) {
        if !self.visible_pane_ids().contains(&tab_id) {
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
        self.sync_snapshot_visibility();
        self.sync_input_state_with_editor_config(CommandEditorConfigSync::PreserveRuntimeEnabled);
    }

    fn sync_snapshot_visibility(&self) {
        let visible = self.visible_pane_ids();
        for tab in &self.tabs {
            tab.route
                .set_snapshot_foreground(visible.contains(&tab.id), &tab.snapshot_output);
        }
    }

    fn sync_input_state_with_editor_config(
        &mut self,
        editor_sync: CommandEditorConfigSync,
    ) {
        let tab_order = self.splits.tab_ids();
        let active_tab_bar_id = self.splits.tab_id_for_pane(self.active_tab_id);
        let visible_panes = self.visible_pane_ids();
        let active_split_layout = self.active_split_layout();
        let mut input_state = self.input_state.lock();
        input_state.keybindings = self.config.keybindings.clone();
        input_state.set_detect_urls(self.config.detect_urls);
        let new_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            editor_sync,
        );
        let editor_changed = *input_state.command_editor_config != new_config;
        if editor_changed {
            input_state.command_editor_config = new_config.into();
        }
        if editor_changed || !input_state.command_editor_config.enabled {
            input_state.invalidate_command_editor_completion_views();
        }
        let cell_width = self.font_system.cell_width();
        let cell_height = self.font_system.cell_height();
        let gutter_width = if self.config.gutter {
            compute_gutter_width(cell_width)
        } else {
            0
        };
        let cell_changed =
            (input_state.cell_width, input_state.cell_height) != (cell_width, cell_height);
        if input_state.tab_order != tab_order || cell_changed {
            input_state.hovered_tab_bar_button = None;
        }
        if cell_changed
            || input_state.gutter_width != gutter_width
            || (self.startup_complete && (input_state.tab_count == 0) != tab_order.is_empty())
        {
            input_state.invalidate_consent_presentations();
        }
        if self.startup_complete {
            input_state.tab_count = tab_order.len();
            input_state.tab_order = tab_order;
            input_state.splits = self.splits.clone();
            input_state.active_tab_bar_id = active_tab_bar_id;
            input_state.active_split_layout = active_split_layout;
            input_state.visible_panes = visible_panes;
        }
        input_state.pane_divider_width = self.config.panes.divider_width;
        input_state.inactive_pane_dim = self.config.panes.inactive_dim;
        input_state.cell_width = cell_width;
        input_state.cell_height = cell_height;
        input_state.gutter_width = gutter_width;
    }

    fn sync_tab_font_dimensions(&mut self) {
        self.update_unfitted_tab_cell_dimensions();
        self.notify_window_grid_changed();
    }

    fn update_unfitted_tab_cell_dimensions(&self) {
        let visible = if self.active_content_rect().is_some() {
            self.visible_pane_ids()
        } else {
            Vec::new()
        };
        for tab in &self.tabs {
            if visible.contains(&tab.id) {
                continue;
            }
            update_terminal_cell_dimensions(tab, &self.font_system);
        }
    }

    fn sync_active_input_tab(&self) {
        self.proxy
            .send_event(WindowMessage::Tab(TabLifecycleMessage::SetActive {
                tab_id: self.active_tab().map(|tab| tab.id),
                focus_request: None,
            }));
    }

    fn activate_pane(
        &mut self,
        pane_id: ViewId,
    ) {
        if !self.tabs.iter().any(|tab| tab.id == pane_id) {
            return;
        }
        self.active_tab_id = pane_id;
        self.splits.focus_pane(pane_id);
        self.reconcile_active_tab_grid();
    }

    #[cfg(all(test, unix))]
    fn activate_tab_idx(
        &mut self,
        tab_idx: usize,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        self.activate_pane(tab.id);
    }

    fn has_uncommitted_attachment(
        &self,
        id: ViewId,
    ) -> bool {
        self.uncommitted_attachments
            .values()
            .any(|(views, slot)| views.contains(&id) && slot.strong_count() != 0)
    }

    fn take_detached_panes(
        &mut self,
        pane_ids: &[ViewId],
    ) -> Vec<Tab> {
        let mut panes = Vec::with_capacity(pane_ids.len());
        for &pane_id in pane_ids {
            if let Some(index) = self.tabs.iter().position(|tab| tab.id == pane_id) {
                let tab = self.tabs.remove(index);
                tab.route
                    .set_snapshot_foreground(true, &tab.snapshot_output);
                self.script_presentation.forget_tab(tab.id);
                panes.push(tab);
            }
        }
        panes
    }

    fn return_unpresented_tab(
        &mut self,
        id: TabId,
    ) {
        if let Some((_, slot)) = self.uncommitted_attachments.remove(&id)
            && let Some(slot) = slot.upgrade()
            && let Some((tab_idx, split_tab)) = self.splits.remove_tab(id)
        {
            let pane_ids = split_tab.panes();
            let panes = self.take_detached_panes(&pane_ids);
            if panes.len() == pane_ids.len() {
                slot.return_from_renderer(crate::tab_transfer::TabGroup { split_tab, panes });
            }
            self.sync_after_tabs_removed(
                tab_idx,
                PaneRemoval::RemovedTab {
                    tab_id: id,
                    tab_index: tab_idx,
                },
            );
        }
        self.proxy
            .send_lifecycle_event(WindowLifecycleEvent::TabReturned(id));
    }

    fn close_tab_group(
        &mut self,
        tab_id: TabId,
    ) {
        let views = self.splits.panes_in_tab(tab_id);
        if views.is_empty() {
            return;
        }
        let fallback_idx = self
            .splits
            .tabs()
            .iter()
            .position(|tab| tab.tab_id == tab_id)
            .unwrap_or(0);
        let mut last_removal = PaneRemoval::NotFound;
        for idx in (0..self.tabs.len()).rev() {
            if views.contains(&self.tabs[idx].id) {
                let (_, removal) = self.take_tab(idx, true);
                last_removal = removal;
            }
        }
        self.sync_after_tabs_removed(fallback_idx, last_removal);
    }

    fn close_tab(
        &mut self,
        tab_idx: usize,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let (_, removal) = self.take_tab(tab_idx, true);
        self.sync_after_tabs_removed(tab_idx, removal);
    }

    fn take_tab(
        &mut self,
        idx: usize,
        close_endpoint: bool,
    ) -> (Tab, PaneRemoval) {
        let tab = self.tabs.remove(idx);
        let removal = self.splits.remove_pane(tab.id);
        let closed_tab = match removal {
            PaneRemoval::RemovedTab { tab_id, .. } => Some(tab_id),
            PaneRemoval::RemovedFromSplit { .. } | PaneRemoval::NotFound => None,
        };
        tab.route
            .set_snapshot_foreground(true, &tab.snapshot_output);
        self.script_presentation.forget_tab(tab.id);
        if close_endpoint {
            self.proxy
                .send_event(WindowMessage::Tab(TabLifecycleMessage::Remove {
                    view_id: tab.id,
                    closed_tab,
                }));
        }
        (tab, removal)
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        // The attachment decides whether the app still needs the tab back.
        for (tab_id, (_, slot)) in self.uncommitted_attachments.drain() {
            if let Some(slot) = slot.upgrade()
                && let Some((_, split_tab)) = self.splits.remove_tab(tab_id)
            {
                let pane_ids = split_tab.panes();
                let mut panes = Vec::with_capacity(pane_ids.len());
                for &pane_id in &pane_ids {
                    if let Some(index) = self.tabs.iter().position(|tab| tab.id == pane_id) {
                        let tab = self.tabs.remove(index);
                        tab.route
                            .set_snapshot_foreground(true, &tab.snapshot_output);
                        panes.push(tab);
                    }
                }
                if panes.len() == pane_ids.len() {
                    slot.return_from_renderer(crate::tab_transfer::TabGroup { split_tab, panes });
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn startup_snapshot_redraws_switch_to_the_renderer_at_tab_handoff() {
    let (mut host, messages) = headless_host();
    let id = ViewId(1);
    let mut renderer = test_support::connect_renderer(&mut host, id);
    let (tab, endpoint, _reader) = test_support::test_tab_pty(id, "exec cat");
    let route = tab.route.clone();
    let snapshots = tab.snapshot_output.clone();
    {
        let mut view = route.view.lock();
        view.renderer = host.render.thread_handle.clone();
        view.startup_redraw = Some(host.render.event_proxy.clone());
    }
    route.notify_published_snapshot(&snapshots);
    assert!(matches!(
        messages.try_recv(),
        Ok(AppEvent::Window(
            _,
            WindowMessage::Software(SoftwareRendererUpdate::RequestRedraw)
        ))
    ));
    host.input.endpoints.insert(id, endpoint);

    #[cfg(feature = "hardware-accelerated")]
    {
        let (release, tabs) = mpsc::sync_channel(1);
        assert!(release.send(vec![tab]).is_ok());
        assert_eq!(renderer.prepare_gpu::<()>(&tabs, || None), None);
        assert!(!renderer.session.should_exit);
    }
    #[cfg(not(feature = "hardware-accelerated"))]
    renderer.accept_startup_tabs(vec![tab]);

    host.render.thread_handle.take_request();
    for _ in 0..3 {
        route.notify_published_snapshot(&snapshots);
    }
    assert_eq!(
        host.render.thread_handle.take_request(),
        term41::Redraw::Snapshot
    );
    assert!(!messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(
            _,
            WindowMessage::Software(SoftwareRendererUpdate::RequestRedraw)
        )
    )));
}

#[cfg(all(test, unix))]
#[test]
fn background_snapshots_wake_for_tab_header_changes_and_resume_on_activation() {
    use term41::Redraw;
    use terminal41::publish_terminal_snapshot;
    use terminal41::terminal_snapshot_buffer;

    let (mut host, _) = crate::window_host::headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let mut renderer = test_support::connect_renderer(&mut host, first);
    let (mut tab, _endpoint, _reader) = test_support::test_tab_pty(second, "exec cat");
    let (other_tab, _other_endpoint, _other_reader) = test_support::test_tab_pty(first, "exec cat");
    let (mut publisher, snapshots) = terminal_snapshot_buffer(&mut tab.terminal.lock());
    tab.snapshot_output = Arc::new(Mutex::new(snapshots));
    let (terminal, route, output) = (
        tab.terminal.clone(),
        tab.route.clone(),
        tab.snapshot_output.clone(),
    );
    route.view.lock().renderer = host.render.thread_handle.clone();
    renderer.accept_startup_tabs(vec![other_tab, tab]);
    host.render.thread_handle.take_request();

    let mut processor = TerminalProcessor::new();
    let mut publish = |bytes: &[u8]| {
        {
            let mut terminal = terminal.lock();
            processor.process_bytes(&mut terminal, bytes);
            publish_terminal_snapshot(&mut terminal, &mut publisher);
        }
        route.notify_published_snapshot(&output);
        host.render.thread_handle.take_request()
    };
    assert_eq!(publish(b"background"), Redraw::None);
    assert_eq!(publish(b"\x1b]2;Build\x07"), Redraw::Snapshot);
    assert_eq!(publish(b"\x1b]2;Build\x07"), Redraw::None);
    assert_eq!(publish(b"\x1b]9;4;1;42\x07"), Redraw::Snapshot);
    assert_eq!(publish(b" output"), Redraw::None);
    assert_eq!(publish(b"\x1b]9;4;0\x07"), Redraw::Snapshot);

    renderer.session.activate_tab_idx(1);
    {
        let mut snapshot = output.lock();
        let snapshot = snapshot.read();
        assert_eq!(snapshot.current_title.as_deref(), Some("Build"));
        assert_eq!(snapshot.rows[0].cells[0], "b");
        assert_eq!(snapshot.rows[0].cells[11], "o");
    }
    assert_eq!(publish(b" now active"), Redraw::Snapshot);

    renderer.session.activate_tab_idx(0);
    assert_eq!(publish(b" after switching away"), Redraw::None);

    let (detached, _) = renderer.session.take_tab(1, false);
    let target_wake = Arc::new(term41::RenderWake::default());
    route.view.lock().renderer = target_wake.clone();
    assert_eq!(publish(b" during transfer"), Redraw::None);
    assert_eq!(target_wake.take_request(), Redraw::Snapshot);
    assert_eq!(detached.id, second);
}

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
#[test]
fn software_startup_closes_with_consent_and_recording_while_gpu_is_blocked() {
    use std::io::Write;

    use winit::event::WindowEvent;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::output_recording::PreparedRecording;
    use crate::window_host::Confirmation;
    use crate::window_host::RecordingModalState;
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
    let [first, second] = [ViewId(1), ViewId(2)];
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
            window_sync_epoch: None,
            synced_grid: None,
            startup_grid: None,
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
        assert!(renderer.session.should_exit);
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
        &|message| matches!(message, WindowMessage::Close(CloseMessage::ShowWindowConfirmation(tabs)) if tabs == &[first, second]),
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
            .modals
            .confirmation
            .as_ref()
            .unwrap()
            .acknowledge_if_readable(geometry, Instant::now());
    }
    crate::window_host::confirm_dialog(&mut window);
    handle_until(
        &mut window,
        &|message| matches!(message, WindowMessage::Close(CloseMessage::FinalizeWindowRecordings { tabs }) if tabs == &[first, second]),
    );
    let enter = Key::Named(NamedKey::Enter);
    assert!(crate::window_host::handle_recording_popup_key(
        &mut window,
        &enter
    ));
    assert!(matches!(
        window.modals.recording,
        RecordingModalState::PendingClose(_)
    ));
    {
        let state = window.render.input_state.lock();
        let geometry = crate::window_host::consent_geometry(&state, window.metrics.window_size);
        state
            .modals
            .recording
            .as_ref()
            .unwrap()
            .view()
            .acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
    }
    assert!(crate::window_host::handle_recording_popup_key(
        &mut window,
        &enter
    ));
    assert!(matches!(
        window.modals.recording,
        RecordingModalState::Finishing(_)
    ));
    assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
    finish_recording.send(()).unwrap();
    let result = result.recv_timeout(timeout).unwrap();
    assert!(result.end.is_complete());
    crate::window_host::settle_close_recording(&mut window, &result, &result.summary_message());
    stopped.recv_timeout(timeout).unwrap();
    renderer.join().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"recorded before closing");
    release_gpu.send(()).unwrap();
}

#[cfg(all(test, feature = "hardware-accelerated"))]
#[test]
fn reload_preserves_startup_settings_while_gpu_preparation_is_blocked() {
    let timeout = Duration::from_secs(5);
    let reloaded = config();
    let initial = Config {
        opacity: if reloaded.opacity == 1.0 { 0.5 } else { 1.0 },
        power_preference: if reloaded.power_preference == PowerPreference::LowPower {
            PowerPreference::HighPerformance
        } else {
            PowerPreference::LowPower
        },
        vsync: if reloaded.vsync == VSync::Off {
            VSync::On
        } else {
            VSync::Off
        },
        gutter: !reloaded.gutter,
        ..(*reloaded).clone()
    };
    let (window, messages) = headless_host();
    let (start_tabs, startup_tabs) = mpsc::sync_channel(1);
    let (gpu_started, gpu_running) = mpsc::channel();
    let (release_gpu, blocked_gpu) = mpsc::channel();
    let (_events, event_rx) = mpsc::channel();
    let (_transfers, transfer_rx) = mpsc::channel();
    let reload = window.render.config_reload.clone();
    let proxy = window.render.event_proxy.clone();
    let mut renderer = RenderHost::new(
        event_rx,
        transfer_rx,
        reload.clone(),
        proxy,
        FontSystem::new(None, 16.0, 1),
        initial.clone(),
        window.render.input_state.clone(),
        window.render.thread_handle.clone(),
        ViewId(1),
        None,
    );
    let reload_gutter = reloaded.gutter;
    let controller = std::thread::spawn(move || {
        gpu_running.recv_timeout(timeout).unwrap();
        reload.queue(ConfigChange::SETTINGS);
        start_tabs.send(Vec::new()).unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if matches!(
                messages.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap(),
                AppEvent::Window(_, WindowMessage::Software(SoftwareRendererUpdate::Layout { gutter, .. }))
                    if gutter == reload_gutter
            ) {
                break;
            }
        }
        release_gpu.send(()).unwrap();
    });
    let prepared = renderer.prepare_gpu(&startup_tabs, move || {
        gpu_started.send(()).unwrap();
        blocked_gpu.recv_timeout(timeout).ok()
    });
    controller.join().unwrap();

    assert_eq!(prepared, Some(()));
    assert_eq!(renderer.session.config.gutter, reloaded.gutter);
    assert_eq!(
        (
            renderer.session.config.opacity,
            renderer.session.config.power_preference,
            renderer.session.config.vsync
        ),
        (initial.opacity, initial.power_preference, initial.vsync),
    );
}

#[cfg(all(test, feature = "hardware-accelerated"))]
#[test]
fn gpu_startup_shutdown_leaves_a_pending_config_reload_unprocessed() {
    let (window, _messages) = crate::window_host::headless_host();
    let (release_tabs, startup_tabs) = mpsc::sync_channel(1);
    let (events, event_rx) = mpsc::channel();
    let (_transfers, transfer_rx) = mpsc::channel();
    let (release_gpu, blocked_gpu) = mpsc::channel();
    let reload = Arc::new(PendingConfigReload::default());
    reload.queue(ConfigChange::SETTINGS);
    let mut renderer = RenderHost::new(
        event_rx,
        transfer_rx,
        reload.clone(),
        window.render.event_proxy.clone(),
        FontSystem::new(None, 16.0, 1),
        Config::default(),
        window.render.input_state.clone(),
        window.render.thread_handle.clone(),
        ViewId(1),
        None,
    );

    drop(events);
    release_tabs.send(Vec::new()).unwrap();
    let prepared = renderer.prepare_gpu(&startup_tabs, move || {
        blocked_gpu.recv_timeout(Duration::from_secs(5)).ok()
    });

    assert_eq!(prepared, None);
    assert!(renderer.session.should_exit);
    assert!(reload.is_pending());
    release_gpu.send(()).unwrap();
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::window_host::InputEndpoint;
    use crate::window_host::WindowHost;

    pub(crate) fn connect_renderer(
        window: &mut WindowHost,
        first_tab: ViewId,
    ) -> RenderHost {
        let (event_tx, event_rx) = mpsc::channel();
        let (transfer_tx, transfer_rx) = mpsc::channel();
        window.render.event_tx = event_tx;
        window.render.transfer_tx = transfer_tx;
        RenderHost::new(
            event_rx,
            transfer_rx,
            window.render.config_reload.clone(),
            window.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            window.render.input_state.clone(),
            window.render.thread_handle.clone(),
            first_tab,
            None,
        )
    }

    pub(crate) fn apply_config(
        renderer: &mut RenderHost,
        config: Config,
    ) {
        renderer.apply_config(config, false);
    }

    /// Deliver queued window messages and consume other app events.
    pub(crate) fn deliver_window_messages(
        window: &mut WindowHost,
        events: &mpsc::Receiver<AppEvent>,
    ) {
        for event in events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                window.handle_message(message).unwrap();
            }
        }
    }

    pub(crate) fn tab_from_pty(
        id: ViewId,
        endpoint: &InputEndpoint,
        pty: pty_pipe41::Pty,
        terminal_thread: Arc<terminal41::TerminalThread>,
    ) -> Tab {
        Tab {
            id,
            terminal: endpoint.terminal.clone(),
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: None,
            synced_grid: None,
            startup_grid: None,
            terminal_thread,
        }
    }

    /// Spawn the child without a terminal worker so the test can read PTY
    /// output.
    pub(crate) fn test_tab_pty(
        id: ViewId,
        script: &str,
    ) -> (Tab, InputEndpoint, pty_pipe41::PtyReader) {
        let terminal = terminal41::test_support::TestTerm::new_80x24().inner;
        let (endpoint, pty, reader) = crate::window_host::test_pty(id, terminal, script);
        let tab = tab_from_pty(id, &endpoint, pty, Default::default());
        (tab, endpoint, reader)
    }

    pub(crate) fn fail_terminal_worker(
        worker: &Arc<terminal41::TerminalThread>,
        endpoint: &mut InputEndpoint,
        reader: pty_pipe41::PtyReader,
    ) {
        endpoint.terminal_worker = Arc::downgrade(worker);
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
        let (finished, failure) = mpsc::channel();
        let publication_attempted = AtomicBool::new(false);
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "failed-render-test-worker".into(),
                terminal: endpoint.terminal.clone(),
                pty_reader: reader,
                snapshot_publisher: publisher,
                snapshot_ready: Box::new(move || {
                    // The worker calls this again to report its failure.
                    assert!(
                        publication_attempted.swap(true, Ordering::Relaxed),
                        "first snapshot callback failed"
                    );
                }),
                tee_read: Box::new(|_| {}),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| finished.send(end).unwrap()),
            })
            .unwrap();
        assert_eq!(
            failure
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            terminal41::TerminalOutputEnd::WorkerFailed
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn software_tick_leaves_a_redraw_signaled_during_the_tick_pending() {
    let (mut window, messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, ViewId(1));
    let wake = renderer.session.render_thread_handle.clone();
    let input_state = renderer.session.input_state.clone();
    window
        .render
        .event_tx
        .send(RenderEvent::SetActiveTab(TabId(1), 42))
        .unwrap();

    std::thread::scope(|scope| {
        // The reply shows the tick started. The input lock keeps the tick
        // from finishing its event drain until the snapshot wake is posted.
        let input = input_state.lock();
        let tick = scope.spawn(|| renderer.software_tick());
        assert!(matches!(
            messages.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Window(
                _,
                WindowMessage::Tab(TabLifecycleMessage::SetActive {
                    focus_request: Some(42),
                    ..
                })
            )
        ));
        wake.notify_snapshot();
        drop(input);
        assert!(tick.join().unwrap());
    });

    assert!(wake.redraw_requested());
    assert!(renderer.software_tick());
    assert!(!wake.redraw_requested());
}

#[cfg(all(test, unix))]
#[test]
fn software_wallpaper_opacity_update_preserves_pending_replacement() {
    let (messages, updates) = mpsc::channel();
    let proxy = WindowProxy::headless(messages);
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/icon.png");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wallpaper.png");
    std::fs::copy(fixture, &path).unwrap();
    let mut driver = SoftwareDriver::default();

    driver.update_background(&proxy, Some(path.clone()), 1.0, true);
    driver.update_background(&proxy, Some(path.clone()), 0.5, false);

    let deadline = Instant::now() + Duration::from_secs(5);
    let update = loop {
        driver.finish_background_load(&proxy);
        if let Ok(update) = updates.try_recv() {
            break update;
        }
        assert!(Instant::now() < deadline, "wallpaper load did not complete");
        std::thread::park_timeout(Duration::from_millis(25));
    };
    match update {
        AppEvent::Window(
            _,
            WindowMessage::Software(SoftwareRendererUpdate::PreparedBackground {
                path: loaded_path,
                opacity,
                replace,
                ..
            }),
        ) => {
            assert_eq!(loaded_path, path);
            assert_eq!(opacity, 0.5);
            assert!(replace);
        }
        _ => panic!("expected a prepared wallpaper"),
    }
}

#[cfg(all(test, unix))]
#[test]
fn delayed_clear_leaves_a_newer_committed_wallpaper_in_place() {
    let (mut window, messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, ViewId(1));
    renderer.finish_clear_pasted_background(Ok(1));
    let clear_generation = messages
        .try_iter()
        .find_map(|event| match event {
            AppEvent::PastedBackgroundCleared(generation) => Some(generation),
            _ => None,
        })
        .expect("clear broadcast");
    renderer.session.pasted_background_generation = Some(2);

    renderer.handle_render_event(&RenderEvent::RestoreConfiguredBackground(clear_generation));

    assert!(!messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(
            _,
            WindowMessage::Software(SoftwareRendererUpdate::Background { .. })
        )
    )));

    renderer.handle_render_event(&RenderEvent::RestoreConfiguredBackground(3));

    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(
            _,
            WindowMessage::Software(SoftwareRendererUpdate::Background { .. })
        )
    )));
}

#[cfg(all(test, unix))]
#[test]
fn tab_reorder_resolves_the_drop_destination_after_an_exit() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let [exiting, dragged, middle, anchor, tail] =
        [TabId(1), TabId(2), TabId(3), TabId(4), TabId(5)];
    let views = [
        (exiting, ViewId(11)),
        (dragged, ViewId(12)),
        (middle, ViewId(13)),
        (anchor, ViewId(14)),
        (tail, ViewId(15)),
    ];
    let mut renderer = test_support::connect_renderer(&mut window, ViewId(12));
    let tabs = views
        .into_iter()
        .map(|(tab_id, view_id)| (tab_id, test_support::test_tab_pty(view_id, "exec cat").0))
        .collect();
    renderer.accept_startup_tabs_with_ids(tabs);

    window.reorder_dropped_tab(dragged, Some(anchor));
    renderer.session.close_tab(0);
    renderer.drain_render_events();
    assert_eq!(
        window.render.input_state.lock().tab_order,
        [middle, dragged, anchor, tail]
    );

    window.reorder_dropped_tab(tail, Some(anchor));
    renderer.session.close_tab(2);
    renderer.drain_render_events();
    assert_eq!(
        window.render.input_state.lock().tab_order,
        [middle, dragged, tail]
    );

    window.reorder_dropped_tab(dragged, None);
    renderer.drain_render_events();
    assert_eq!(
        window.render.input_state.lock().tab_order,
        [middle, tail, dragged]
    );
}

#[cfg(all(test, unix))]
#[test]
fn session_tick_skips_config_reload_after_event_channel_disconnects() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, ViewId(1));
    renderer.session.config_reload.queue(ConfigChange::SETTINGS);
    drop(window);

    assert!(!renderer.session_tick());
    assert!(renderer.session.should_exit);
    assert!(renderer.session.config_reload.is_pending());
}

#[cfg(all(test, unix))]
#[test]
fn completion_catalog_update_preserves_script_status() {
    let (mut window, messages) = headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    let status = StatusText::Replace("script status".into());
    renderer
        .session
        .script_presentation
        .update_script_status(&Some(status));
    let script_before = renderer.session.script_presentation.status();
    let expected = (script_before.0.cloned(), script_before.1);
    let runtime_enabled = !renderer.session.config.command_editor.enabled;
    std::sync::Arc::make_mut(&mut renderer.session.input_state.lock().command_editor_config)
        .enabled = runtime_enabled;
    let completions = Arc::from([config41::CommandCompletionConfig {
        command: "example".into(),
        subcommands: Vec::new(),
    }]);
    renderer.session.apply_completion_catalog(completions);

    assert_eq!(
        renderer.session.script_presentation.status(),
        (expected.0.as_ref(), expected.1)
    );
    assert_eq!(
        renderer.session.config.command_editor.command_completions[0].command,
        "example"
    );
    let input = renderer.session.input_state.lock();
    assert_eq!(input.command_editor_config.enabled, runtime_enabled);
    assert_eq!(
        input.command_editor_config.command_completions[0].command,
        "example"
    );
    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(
            _,
            WindowMessage::Command(CommandMessage::EditorConfigChanged)
        )
    )));
}

#[cfg(all(test, feature = "hardware-accelerated"))]
#[test]
fn a_redraw_releases_the_waiting_renderer_without_consuming_input() {
    let (mut window, messages) = crate::window_host::headless_host();
    let (events, event_rx) = mpsc::channel();
    let (transfers, transfer_rx) = mpsc::channel();
    window.render.event_tx = events;
    window.render.transfer_tx = transfers;
    let proxy = window.render.event_proxy.clone();
    let input = window.render.input_state.clone();
    let wake = window.render.thread_handle.clone();
    let (done, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        wake.set(std::thread::current()).unwrap();
        let mut renderer = RenderHost::new(
            event_rx,
            transfer_rx,
            Default::default(),
            proxy,
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            input,
            wake,
            ViewId(1),
            None,
        );
        let ready = Arc::new(AtomicBool::new(false));
        done.send(
            renderer
                .hardware
                .wait_for_redraw(&mut renderer.session, &ready),
        )
        .unwrap();
    });
    let timeout = Duration::from_secs(5);
    let AppEvent::Window(_, request @ WindowMessage::Surface(SurfaceMessage::RequestRedraw(_))) =
        messages.recv_timeout(timeout).unwrap()
    else {
        panic!("expected a hardware redraw request");
    };
    window.handle_message(request).unwrap();
    window.render.thread_handle.notify();
    window.handle_window_event(winit::event::WindowEvent::RedrawRequested, false);
    assert!(result.recv_timeout(timeout).unwrap());
    worker.join().unwrap();
    assert!(window.render.thread_handle.take_redraw());
}

#[cfg(all(test, feature = "hardware-accelerated", unix))]
#[test]
fn a_covered_window_can_exit_without_a_frame_callback() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    drop(window);
    let ready = Arc::new(AtomicBool::new(false));
    assert!(
        !renderer
            .hardware
            .wait_for_redraw(&mut renderer.session, &ready)
    );
    assert!(renderer.session.should_exit);
    assert!(!ready.load(Ordering::Acquire));
}

#[cfg(all(test, unix))]
#[test]
#[ignore = "measures title synchronization while the parser holds the terminal lock"]
fn bench_frame_metadata() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let id = ViewId(1);
    let (tab, endpoint, _reader) = test_support::test_tab_pty(id, "exec cat");
    let mut renderer = test_support::connect_renderer(&mut window, id);
    renderer.accept_startup_tabs(vec![tab]);
    let mut samples = Vec::with_capacity(1000);
    let ready = std::sync::Barrier::new(2);
    let done = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let mut parser = terminal41::TerminalProcessor::new();
            let bytes = b"log entry with some text\r\n".repeat(128);
            for _ in 0..1000 {
                let mut terminal = endpoint.terminal.lock();
                ready.wait();
                let _ = parser.process_bytes(&mut terminal, &bytes);
                drop(terminal);
                done.wait();
            }
        });
        for _ in 0..1000 {
            ready.wait();
            let start = Instant::now();
            let snapshot = renderer.session.tabs[0]
                .snapshot_output
                .lock()
                .read()
                .clone();
            std::hint::black_box(renderer.session.script_presentation.sync_active_tab_script(
                0,
                &renderer.session.tabs,
                (0, renderer.session.tabs.len()),
                &snapshot,
                &renderer.session.proxy,
            ));
            samples.push(start.elapsed());
            done.wait();
        }
    });
    samples.sort_unstable();
    eprintln!(
        "metadata p50 {:?}, p95 {:?}, p99 {:?}",
        samples[500], samples[950], samples[990]
    );
}

#[cfg(all(test, unix))]
#[test]
fn synchronized_output_publishes_script_metadata_before_the_grid_changes() {
    let (mut window, messages) = crate::window_host::headless_host();
    let id = ViewId(1);
    let (mut tab, endpoint, _reader) = test_support::test_tab_pty(id, "exec cat");
    let mut renderer = test_support::connect_renderer(&mut window, id);
    let mut terminal = endpoint.terminal.lock();
    let (mut publisher, output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    tab.snapshot_output = Arc::new(Mutex::new(output));
    drop(terminal);
    renderer.accept_startup_tabs(vec![tab]);

    let mut terminal = endpoint.terminal.lock();
    let mut parser = terminal41::TerminalProcessor::new();
    let _ = parser.process_bytes(&mut terminal, b"\x1b[?2026h\x1b]2;Compiling\x07");
    terminal.with_pane_mut(|pane| {
        pane.metadata.current_directory = Some(std::path::Path::new("project").into());
    });
    terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
    terminal.with_pane_mut(|pane| {
        pane.metadata.current_title = Some("Unpublished".into());
    });
    drop(terminal);

    let snapshot = renderer.session.tabs[0]
        .snapshot_output
        .lock()
        .read()
        .clone();
    assert!(snapshot.synchronized_update_active);
    let input = script_status::script_input(
        &renderer.session.tabs,
        0,
        (0, renderer.session.tabs.len()),
        &snapshot,
    );
    assert_eq!(input.tab_title.as_deref(), Some("Compiling"));
    assert_eq!(input.cwd.as_deref(), Some("project"));
    renderer.session.script_presentation.sync_active_tab_script(
        0,
        &renderer.session.tabs,
        (0, renderer.session.tabs.len()),
        &snapshot,
        &renderer.session.proxy,
    );
    assert!(messages.try_iter().any(|event| matches!(
        event, AppEvent::Window(_, WindowMessage::SetTitle(title)) if title == "Compiling"
    )));
}

#[cfg(all(test, unix))]
#[test]
fn reloading_after_script_removal_restores_the_default_window_title() {
    let (mut window, messages) = headless_host();
    let id = ViewId(1);
    let (tab, _endpoint, _reader) = test_tab_pty(id, "exec cat");
    let mut renderer = connect_renderer(&mut window, id);
    renderer.accept_startup_tabs(vec![tab]);
    let titles = || {
        messages
            .try_iter()
            .filter_map(|message| match message {
                AppEvent::Window(_, WindowMessage::SetTitle(title)) => Some(title),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut output = ScriptOutput::default();
    output.title = Some("Script title".into());
    renderer.session.script_presentation.sync_window_title(
        0,
        &renderer.session.tabs,
        (0, renderer.session.tabs.len()),
        None,
        &renderer.session.proxy,
        &output,
    );
    assert_eq!(titles(), ["Script title"]);

    renderer.apply_config(Config::default(), false);
    renderer.session.script_presentation.sync_window_title(
        0,
        &renderer.session.tabs,
        (0, renderer.session.tabs.len()),
        None,
        &renderer.session.proxy,
        &ScriptOutput::default(),
    );
    assert_eq!(titles(), ["term41"]);
}

#[cfg(all(test, unix))]
#[test]
fn terminal_output_outcome_reaches_the_title_and_recording() {
    use pty_pipe41::PtyOutputEnd;
    use terminal41::TerminalOutputEnd;

    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecordingEnd;

    for (end, title_status, recording_message, complete) in [
        (
            TerminalOutputEnd::Pty(PtyOutputEnd::Eof),
            None,
            "Recorded to",
            true,
        ),
        (
            TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed),
            Some("Terminal output failed; input disabled"),
            "PTY output read failed.",
            false,
        ),
        (
            TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout),
            Some("PTY output did not close; final output may be incomplete"),
            "PTY output did not close in time.",
            false,
        ),
        (
            TerminalOutputEnd::Closed,
            None,
            "Terminal was closed.",
            false,
        ),
        (
            TerminalOutputEnd::WorkerFailed,
            Some("Terminal worker failed"),
            "Terminal worker stopped unexpectedly.",
            false,
        ),
    ] {
        let (mut window, messages) = headless_host();
        let id = ViewId(1);
        let (tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
        let mut renderer = connect_renderer(&mut window, id);
        renderer.accept_startup_tabs(vec![tab]);
        let (finished, completed) = mpsc::channel();
        let prepared =
            PreparedRecording::with_test_writer("test.rec".into(), std::io::sink()).unwrap();
        endpoint
            .recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        assert_eq!(endpoint.route.output_end.get(), None);

        endpoint.route.finish_output(&endpoint.recorder, end);

        assert_eq!(endpoint.route.output_end.get(), Some(&end));
        renderer.session.script_presentation.sync_window_title(
            0,
            &renderer.session.tabs,
            (0, renderer.session.tabs.len()),
            None,
            &renderer.session.proxy,
            &ScriptOutput::default(),
        );
        if let Some(status) = title_status {
            assert!(messages.try_iter().any(|event| matches!(
                event, AppEvent::Window(_, WindowMessage::SetTitle(title)) if title == format!("term41 - {status}")
            )));
        } else {
            assert!(
                !messages
                    .try_iter()
                    .any(|event| matches!(event, AppEvent::Window(_, WindowMessage::SetTitle(_))))
            );
        }
        let result = completed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(result.end, RecordingEnd::TerminalOutput(recorded) if recorded == end));
        assert_eq!(result.end.is_complete(), complete);
        assert!(result.summary_message().starts_with(recording_message));
    }
}

#[cfg(all(test, unix))]
#[test]
fn final_discovery_fits_to_the_window_startup_pitch() {
    let (mut window, messages) = headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    let deadline = Instant::now() + Duration::from_secs(5);
    renderer
        .session
        .font_system
        .wake_when_fonts_ready(std::thread::current());
    loop {
        renderer.session.font_system.sync_loaded_fonts();
        if !renderer.session.font_system.font_discovery_pending() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "font discovery did not finish");
        std::thread::park_timeout(remaining);
    }
    let cell_width = renderer.session.font_system.cell_width();
    let cell_height = renderer.session.font_system.cell_height();
    renderer.session.initial_font_fit = InitialFontFit::PendingDiscovery;
    renderer.sync_loaded_font_metrics();
    renderer.sync_loaded_font_metrics();

    let fits: Vec<_> = messages
        .try_iter()
        .filter_map(|message| match message {
            AppEvent::Window(
                _,
                WindowMessage::InitialFontMetrics {
                    cell_width,
                    cell_height,
                    gutter,
                },
            ) => Some((cell_width, cell_height, gutter)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fits,
        [(cell_width, cell_height, renderer.session.config.gutter)]
    );
}

#[cfg(all(test, unix))]
#[test]
fn font_reload_cancels_a_pending_initial_fit() {
    let (mut window, _) = headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    renderer.session.initial_font_fit = InitialFontFit::PendingDiscovery;
    let config = renderer.session.config.clone();
    let width = renderer.session.font_system.cell_width();
    renderer.apply_config(
        Config {
            font_size: 8.0,
            ..config
        },
        false,
    );

    assert!(renderer.session.font_system.cell_width() < width);
    assert_eq!(renderer.session.initial_font_fit, InitialFontFit::Inactive);
}

#[cfg(all(test, unix))]
#[test]
fn initial_font_fit_defers_font_install_until_window_resize_or_rejection() {
    let wait_for_discovery = |font_system: &FontSystem| {
        let deadline = Instant::now() + Duration::from_secs(5);
        font_system.wake_when_fonts_ready(std::thread::current());
        loop {
            let mut probe = font_system.fork();
            probe.sync_loaded_fonts();
            if !probe.font_discovery_pending() {
                return (probe.cell_width(), probe.cell_height());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "font discovery did not finish");
            std::thread::park_timeout(remaining);
        }
    };

    let (mut window, messages) = headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    let tab_id = ViewId(1);
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(tab_id, "exec cat");
    renderer.session.accept_startup_tabs(vec![tab]);
    renderer.session.config.gutter = false;

    // Prepare a real finished discovery whose loaded cell pitch differs from
    // the provisional (8, 16) pitch currently backing the 80x24 window.
    let pending_fonts = FontSystem::new(
        Some("term41-deferred-install-resize-test-font".to_owned()),
        24.0,
        1,
    );
    let (loaded_w, loaded_h) = wait_for_discovery(&pending_fonts);
    assert_ne!((loaded_w, loaded_h), (8, 16));
    renderer.session.font_system = pending_fonts;
    renderer
        .session
        .font_system
        .set_cell_dimensions(8, 16)
        .unwrap();
    let old_tab_bar_h = renderer41::layout::tab_bar_height(16);
    renderer.session.window_size = (80 * 8, 24 * 16 + old_tab_bar_h);
    renderer.session.sync_tab_font_dimensions();
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        (80, 24)
    );

    // Probing finished discovery sends InitialFontMetrics and enters
    // WaitingForWindowResize without mutating self.font_system or resizing the
    // PTY.
    renderer.session.initial_font_fit = InitialFontFit::PendingDiscovery;
    assert!(!renderer.sync_loaded_font_metrics());
    assert!(matches!(
        renderer.session.initial_font_fit,
        InitialFontFit::WaitingForWindowResize(_)
    ));
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (8, 16)
    );
    assert!(messages.try_iter().any(|message| matches!(
        message,
        AppEvent::Window(
            _,
            WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter: false,
            }
        ) if (cell_width, cell_height) == (loaded_w, loaded_h)
    )));

    // Duplicate resizes, tab activations, and unrelated grid reconciliations
    // during the wait keep the provisional fonts and 80x24 grid intact.
    renderer.handle_render_event(&RenderEvent::Resized {
        width: renderer.session.window_size.0,
        height: renderer.session.window_size.1,
    });
    let active_tab_bar_id = renderer
        .session
        .splits
        .tab_id_for_pane(tab_id)
        .expect("startup tab should belong to a split tab");
    renderer.handle_render_event(&RenderEvent::SetActiveTab(active_tab_bar_id, 1));
    renderer.handle_render_event(&RenderEvent::FocusPane(tab_id, 2));
    renderer.handle_render_event(&RenderEvent::ReconcileActiveGrid);
    assert!(matches!(
        renderer.session.initial_font_fit,
        InitialFontFit::WaitingForWindowResize(_)
    ));
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (8, 16)
    );
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        (80, 24)
    );

    // Confirming the new window size installs the loaded fonts atomically with
    // the resize and keeps the grid at 80x24 without an intermediate shrink.
    let new_tab_bar_h = renderer41::layout::tab_bar_height(loaded_h);
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 80 * loaded_w,
        height: 24 * loaded_h + new_tab_bar_h,
    });
    assert_eq!(renderer.session.initial_font_fit, InitialFontFit::Inactive);
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (loaded_w, loaded_h)
    );
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        (80, 24)
    );

    // Declining the resize via InitialFontResizeDeclined installs the loaded
    // fonts and reconciles the PTY against the current window size.
    let decline_fonts = FontSystem::new(
        Some("term41-deferred-install-decline-test-font".to_owned()),
        32.0,
        1,
    );
    let (decline_w, decline_h) = wait_for_discovery(&decline_fonts);
    renderer.session.font_system = decline_fonts;
    renderer
        .session
        .font_system
        .set_cell_dimensions(loaded_w, loaded_h)
        .unwrap();
    renderer.session.initial_font_fit =
        InitialFontFit::WaitingForWindowResize(Instant::now() + INITIAL_FONT_RESIZE_TIMEOUT);
    renderer.handle_render_event(&RenderEvent::InitialFontResizeDeclined);
    assert_eq!(renderer.session.initial_font_fit, InitialFontFit::Inactive);
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (decline_w, decline_h)
    );
    let expected_decline_grid = renderer41::layout::window_grid_dimensions(
        &renderer.session.font_system,
        false,
        renderer.session.window_size,
    );
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        expected_decline_grid
    );

    // A queued resize confirmation wins over an already-expired deadline when
    // sync_loaded_font_metrics() runs before session_tick().
    let queued_fonts = FontSystem::new(
        Some("term41-deferred-install-queued-test-font".to_owned()),
        20.0,
        1,
    );
    let (queued_w, queued_h) = wait_for_discovery(&queued_fonts);
    let tab_bar_h_queued = renderer41::layout::tab_bar_height(queued_h);
    renderer.session.font_system = queued_fonts;
    renderer
        .session
        .font_system
        .set_cell_dimensions(decline_w, decline_h)
        .unwrap();
    renderer.session.initial_font_fit = InitialFontFit::WaitingForWindowResize(Instant::now());
    assert!(renderer.session.initial_font_fit_expired());
    assert!(!renderer.sync_loaded_font_metrics());
    window
        .render
        .event_tx
        .send(RenderEvent::Resized {
            width: 80 * queued_w,
            height: 24 * queued_h + tab_bar_h_queued,
        })
        .unwrap();
    assert!(renderer.session_tick());
    assert_eq!(renderer.session.initial_font_fit, InitialFontFit::Inactive);
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (queued_w, queued_h)
    );
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        (80, 24)
    );

    // An expired fallback deadline with no queued resize installs the loaded
    // fonts and reconciles in session_tick().
    let expire_fonts = FontSystem::new(
        Some("term41-deferred-install-expire-test-font".to_owned()),
        32.0,
        1,
    );
    let (expire_w, expire_h) = wait_for_discovery(&expire_fonts);
    renderer.session.font_system = expire_fonts;
    renderer
        .session
        .font_system
        .set_cell_dimensions(queued_w, queued_h)
        .unwrap();
    renderer.session.initial_font_fit = InitialFontFit::WaitingForWindowResize(Instant::now());
    assert!(renderer.session_tick());
    assert_eq!(renderer.session.initial_font_fit, InitialFontFit::Inactive);
    assert_eq!(renderer.session.initial_font_fit_wait(), None);
    assert_eq!(
        (
            renderer.session.font_system.cell_width(),
            renderer.session.font_system.cell_height(),
        ),
        (expire_w, expire_h)
    );
    let expected_expire_grid = renderer41::layout::window_grid_dimensions(
        &renderer.session.font_system,
        false,
        renderer.session.window_size,
    );
    assert_eq!(
        {
            let term = renderer.session.tabs[0].terminal.lock();
            (term.viewport().cols, term.viewport().rows)
        },
        expected_expire_grid
    );
}

#[cfg(all(test, unix))]
#[test]
fn consent_requires_repaint_after_font_gutter_or_window_geometry_round_trip() {
    use renderer41::HistoryConfirmationModal;
    use renderer41::RecordingPopup;
    use winit::dpi::PhysicalSize;
    use winit::event::WindowEvent;

    use crate::window_host::consent_geometry;

    #[derive(Debug)]
    enum LayoutChange {
        FontSize,
        Gutter,
        WindowSize,
    }

    let (mut window, _) = headless_host();
    let mut renderer = connect_renderer(&mut window, ViewId(1));
    let config = Config {
        font_size: 16.0,
        gutter: true,
        ..Config::default()
    };
    renderer.apply_config(config.clone(), false);
    let size = window.metrics.window_size;

    for change in [
        LayoutChange::FontSize,
        LayoutChange::Gutter,
        LayoutChange::WindowSize,
    ] {
        let (geometry, gutter, confirmation, recording) = {
            let mut state = renderer.session.input_state.lock();
            let geometry = consent_geometry(&state, size);
            let gutter = state.gutter_width as f32;
            let confirmation = HistoryConfirmationModal::new("Close?".into(), "Enter".into());
            let recording = RecordingPopup::new(vec!["Save recording?".into()]);
            let now = Instant::now();
            confirmation.acknowledge_if_readable(geometry, now);
            recording.acknowledge_if_readable(geometry, gutter, now);
            assert!(confirmation.was_presented_at(geometry));
            assert!(recording.was_presented_at(geometry, gutter));
            assert!(!recording.was_presented_at(geometry, 0.0));
            state.modals.confirmation = Some(confirmation.clone());
            state.modals.recording = Some(crate::window_host::RecordingPopupSlot::Start(
                recording.clone(),
            ));
            (geometry, gutter, confirmation, recording)
        };

        match change {
            LayoutChange::FontSize => {
                renderer.apply_config(
                    Config {
                        font_size: 8.0,
                        ..config.clone()
                    },
                    false,
                );
                assert!(consent_geometry(&renderer.session.input_state.lock(), size) != geometry);
                renderer.apply_config(config.clone(), false);
            }
            LayoutChange::Gutter => {
                renderer.apply_config(
                    Config {
                        gutter: false,
                        ..config.clone()
                    },
                    false,
                );
                assert_eq!(renderer.session.input_state.lock().gutter_width, 0);
                renderer.apply_config(config.clone(), false);
            }
            LayoutChange::WindowSize => {
                for width in [size.0 + 1, size.0] {
                    window.handle_window_event(
                        WindowEvent::Resized(PhysicalSize::new(width, size.1)),
                        false,
                    );
                }
            }
        }

        // A frame captured before the changes cannot acknowledge the current
        // prompts.
        let now = Instant::now();
        confirmation.acknowledge_if_readable(geometry, now);
        recording.acknowledge_if_readable(geometry, gutter, now);
        let state = renderer.session.input_state.lock();
        assert!(consent_geometry(&state, window.metrics.window_size) == geometry);
        assert_eq!(state.gutter_width as f32, gutter);
        let confirmation = state.modals.confirmation.as_ref().unwrap();
        let recording = state.modals.recording.as_ref().unwrap().view();
        assert!(!confirmation.was_presented_at(geometry), "{change:?}");
        assert!(!recording.was_presented_at(geometry, gutter), "{change:?}");

        confirmation.acknowledge_if_readable(geometry, now);
        recording.acknowledge_if_readable(geometry, gutter, now);
        assert!(confirmation.was_presented_at(geometry));
        assert!(recording.was_presented_at(geometry, gutter));
    }
}

#[cfg(all(test, unix))]
#[test]
fn combined_gutter_and_font_reload_keeps_scrollback() {
    use terminal41::view::rendered_rows_len;

    let (mut window, _messages) = headless_host();
    let id = ViewId(1);
    let mut renderer = connect_renderer(&mut window, id);
    let scrollback_lines = 40;
    let config = Config {
        font_size: 16.0,
        gutter: false,
        scrollback_lines,
        ..Config::default()
    };
    renderer.session.config = config.clone();
    let (tab, _endpoint, _reader) = test_tab_pty(id, "exec cat");
    grid::apply_tab_settings(&tab, &config, false);
    renderer.accept_startup_tabs(vec![tab]);

    let old_cell_width = renderer.session.font_system.cell_width();
    let old_cell_height = renderer.session.font_system.cell_height();
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 10 * old_cell_width,
        height: 4 * old_cell_height + renderer41::layout::tab_bar_height(old_cell_height),
    });
    let document_rows = (4 + scrollback_lines) as usize;
    let retained_rows =
        |terminal: &terminal41::Terminal| rendered_rows_len(terminal.active(), terminal.viewport());
    {
        let mut terminal = renderer.session.tabs[0].terminal.lock();
        let mut processor = TerminalProcessor::new();
        let output = vec!["0123456789"; document_rows].join("\r\n");
        processor.process_bytes(&mut terminal, output.as_bytes());
        assert_eq!(retained_rows(&terminal), document_rows);
    }

    renderer.apply_config(
        Config {
            font_size: 8.0,
            gutter: true,
            ..config
        },
        false,
    );

    let terminal = renderer.session.tabs[0].terminal.lock();
    assert!(terminal.viewport().cols >= 10);
    assert_eq!(retained_rows(&terminal), document_rows);
}

#[cfg(all(test, unix))]
#[test]
fn config_reload_updates_allow_shift_escape() {
    let (mut window, _) = headless_host();
    let id = ViewId(1);
    let (tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
    let mut renderer = connect_renderer(&mut window, id);
    renderer.accept_startup_tabs(vec![tab]);
    let mut processor = TerminalProcessor::new();
    for allow_shift_escape in [false, true] {
        renderer.apply_config(
            Config {
                allow_shift_escape,
                ..renderer.session.config.clone()
            },
            false,
        );
        assert_eq!(
            renderer.session.config.allow_shift_escape,
            allow_shift_escape
        );
        let mut terminal = endpoint.terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?1000h\x1b[>1s");
        assert_eq!(
            terminal.pane().modes.reports_shift_mouse(),
            allow_shift_escape
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn config_reload_updates_detect_urls() {
    let (mut window, _) = headless_host();
    let id = ViewId(1);
    let (tab, _endpoint, _reader) = test_tab_pty(id, "exec cat");
    let mut renderer = connect_renderer(&mut window, id);
    renderer.accept_startup_tabs(vec![tab]);
    for detect_urls in [false, true] {
        renderer.apply_config(
            Config {
                detect_urls,
                ..renderer.session.config.clone()
            },
            false,
        );
        assert_eq!(renderer.session.config.detect_urls, detect_urls);
        assert_eq!(
            renderer.session.input_state.lock().detect_urls(),
            detect_urls
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn attaching_opening_and_closing_tabs_preserve_the_window_grid_epoch() {
    let (mut window, _) = headless_host();
    let [original, attached, opened] = [ViewId(1), ViewId(2), ViewId(3)];
    let mut renderer = connect_renderer(&mut window, original);
    let (tab, original_endpoint, _original_reader) = test_tab_pty(original, "exec cat");
    renderer.accept_startup_tabs(vec![tab]);
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 480,
        height: 240,
    });
    let epoch = renderer.session.window_resize_epoch;
    let mut processor = TerminalProcessor::new();
    let enable_reports = |processor: &mut TerminalProcessor,
                          terminal: &Mutex<terminal41::Terminal>| {
        let effects = processor.process_bytes(&mut terminal.lock(), b"\x1b[?2048h");
        assert!(effects.host_bytes.starts_with(b"\x1b[48;"));
    };
    let check_no_report = |processor: &mut TerminalProcessor,
                           terminal: &Mutex<terminal41::Terminal>| {
        let (effects, _) = processor.tick(&mut terminal.lock(), Instant::now());
        assert!(effects.host_bytes.is_empty());
    };
    enable_reports(&mut processor, &original_endpoint.terminal);

    let (tab, _attached_endpoint, _attached_reader) = test_tab_pty(attached, "exec cat");
    let attached_tab = session::next_tab_id();
    window
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab_id: attached_tab,
            tab: Arc::new(TabAttachment::new(crate::tab_transfer::TabGroup::single(
                attached_tab,
                tab,
            ))),
            before: None,
            focus_generation: None,
            recover_on_stop: false,
        })
        .unwrap();
    renderer.drain_transfers();
    assert_eq!(renderer.session.active_tab_id, original);
    assert_eq!(renderer.session.window_resize_epoch, epoch);
    assert_eq!(renderer.session.tabs[1].window_sync_epoch, None);
    check_no_report(&mut processor, &original_endpoint.terminal);

    let (mut tab, opened_endpoint, _opened_reader) = test_tab_pty(opened, "exec cat");
    let (cols, rows) = renderer.session.current_window_grid_size().unwrap();
    let snapshot = config_snapshot();
    grid::apply_tab_settings(&tab, &snapshot, snapshot.allows_scrollback_trim());
    resize_tab_to_grid(&tab, cols, rows, &renderer.session.font_system);
    tab.window_sync_epoch = Some(epoch);
    let opened_terminal = opened_endpoint.terminal.clone();
    // Like an in-flight launch when fallback fonts load, the tab has the
    // current grid but an older grapheme resolver.
    let launch_metrics = {
        let mut terminal = opened_terminal.lock();
        view41::sync::sync_font_coverage(&mut terminal, &FontSystem::embedded(8.0, 1));
        terminal.grid_metrics_stamp()
    };
    enable_reports(&mut processor, &opened_terminal);
    let focus_request = renderer.session.input_state.lock().tab_focus_generation;
    renderer.session.install_new_tab(
        session::Session {
            tab,
            endpoint: opened_endpoint,
            start_terminal: session::PendingTerminalWorker::for_test(
                session::TestTerminalStart::Ready,
            ),
        },
        focus_request,
        TabLaunchTarget::NewTab(NewTabPlacement::End),
    );
    assert_eq!(renderer.session.active_tab_id, opened);
    assert_eq!(renderer.session.window_resize_epoch, epoch);
    assert!(!launch_metrics.is_current());
    check_no_report(&mut processor, &original_endpoint.terminal);
    check_no_report(&mut processor, &opened_terminal);

    renderer.session.close_tab(1);
    assert_eq!(renderer.session.active_tab_id, opened);
    assert_eq!(renderer.session.window_resize_epoch, epoch);
    check_no_report(&mut processor, &opened_terminal);

    renderer.session.close_tab(1);
    assert_eq!(renderer.session.active_tab_id, original);
    assert_eq!(renderer.session.window_resize_epoch, epoch);
    check_no_report(&mut processor, &original_endpoint.terminal);
}

#[cfg(all(test, unix))]
#[test]
fn background_transferred_tab_reconciles_its_grid_before_selection_ack() {
    let (mut window, messages) = headless_host();
    let original = ViewId(1);
    let moved = ViewId(2);
    let mut renderer = connect_renderer(&mut window, original);
    let (first, _first_endpoint, _first_reader) = test_tab_pty(original, "exec cat");
    renderer.accept_startup_tabs(vec![first]);
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 480,
        height: 240,
    });
    let expected_grid = renderer.session.current_window_grid_size().unwrap();
    assert_ne!(expected_grid, (80, 24));
    let source_epoch = 100;
    let (mut tab, _moved_endpoint, _moved_reader) = test_tab_pty(moved, "exec cat");
    tab.window_sync_epoch = Some(source_epoch);
    let source_fonts = FontSystem::new(None, 8.0, 1);
    let destination_pitch = (
        renderer.session.font_system.cell_width(),
        renderer.session.font_system.cell_height(),
    );
    assert_ne!(
        (source_fonts.cell_width(), source_fonts.cell_height()),
        destination_pitch
    );
    update_terminal_cell_dimensions(&tab, &source_fonts);
    let moved_tab = session::next_tab_id();
    window
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab_id: moved_tab,
            tab: Arc::new(TabAttachment::new(crate::tab_transfer::TabGroup::single(
                moved_tab, tab,
            ))),
            before: None,
            focus_generation: None,
            recover_on_stop: false,
        })
        .unwrap();
    renderer.drain_transfers();
    assert_eq!(renderer.session.active_tab_id, original);
    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::TabAttached {
                id,
                views,
                focused_view,
                activated_at: None,
            }
        ) if id == moved_tab && views == vec![moved] && focused_view == moved
    )));
    let pty_matches_grid = |tab: &Tab, (cols, rows)| {
        let terminal = tab.terminal.lock();
        let viewport = terminal.viewport();
        let total_rows = terminal41::view::total_rows(terminal.active(), viewport);
        (viewport.cols, total_rows) == (cols, rows)
            && (terminal.cell_width(), terminal.cell_height()) == destination_pitch
            && tab.pty.is_current_geometry(pty_pipe41::PtyGeometry {
                cols,
                rows: viewport.rows,
                cell_width: destination_pitch.0,
                cell_height: destination_pitch.1,
            })
    };
    let destination_epoch = renderer.session.window_resize_epoch;
    assert!(source_epoch > destination_epoch);
    assert!(pty_matches_grid(&renderer.session.tabs[1], (80, 24)));

    renderer.handle_render_event(&RenderEvent::SetActiveTab(moved_tab, 1));
    assert!(matches!(
        messages.try_recv(),
        Ok(AppEvent::Window(_, WindowMessage::Tab(TabLifecycleMessage::SetActive {
            tab_id: Some(id), focus_request: Some(1),
        }))) if id == moved
    ));
    let tab = renderer.session.active_tab().unwrap();
    assert!(pty_matches_grid(tab, expected_grid));
    assert_eq!(tab.window_sync_epoch, Some(destination_epoch));
}

#[cfg(all(test, unix))]
#[test]
fn queued_close_ignores_a_tab_that_exits_before_the_event_is_delivered() {
    use self::test_support::deliver_window_messages;
    use crate::window_host::read_pty_until;

    let (mut window, messages) = headless_host();
    let first = ViewId(1);
    let second = ViewId(2);
    let mut renderer = connect_renderer(&mut window, first);
    let timeout = Duration::from_secs(5);
    let mut readers = Vec::new();
    for (id, script) in [
        (first, "stty raw -echo; printf ready; read line"),
        (second, "stty raw -echo; printf ready; exec cat"),
    ] {
        let (tab, endpoint, mut reader) = test_tab_pty(id, script);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        renderer.session.tabs.push(tab);
        readers.push(reader);
        window.input.endpoints.insert(id, endpoint);
    }
    window.input.active_tab = Some(first);
    assert!(crate::window_host::run_local_action(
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
    renderer.session.handle_child_exited(first);
    renderer.drain_render_events();
    deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, second);
    assert_eq!(renderer.session.tabs.len(), 1);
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
fn palette_close_click_does_not_follow_the_active_tab_after_exit() {
    use winit::event::DeviceId;
    use winit::event::ElementState;
    use winit::event::MouseButton;
    use winit::event::WindowEvent;

    use self::test_support::deliver_window_messages;
    use crate::window_host::read_pty_until;
    use crate::window_host::run_local_action;
    use crate::window_host::update_command_palette_query;

    let (mut window, messages) = headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let mut renderer = connect_renderer(&mut window, first);
    let (first_tab, first_endpoint, mut first_reader) =
        test_tab_pty(first, "stty raw -echo; printf ready; read line");
    let (second_tab, second_endpoint, _second_reader) = test_tab_pty(second, "exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(
        read_pty_until(&mut first_reader, b"ready", timeout),
        b"ready"
    );
    window.input.endpoints.insert(first, first_endpoint);
    window.input.endpoints.insert(second, second_endpoint);
    renderer.accept_startup_tabs(vec![first_tab, second_tab]);
    renderer.session.sync_input_state();
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(first));

    assert!(run_local_action(
        &mut window,
        Action::OpenCommandPalette,
        first
    ));
    update_command_palette_query(&mut window, |query| *query = "Close active tab".into());
    assert_eq!(
        window.modals.command_palette().unwrap().items[0].action,
        Action::CloseActiveTab
    );
    let height = window.render.input_state.lock().cell_height;
    let row_y = renderer41::layout::tab_bar_height(height) + 5 * height + 1;
    window.handle_window_event(
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: winit::dpi::PhysicalPosition::new(320.0, f64::from(row_y)),
        },
        false,
    );
    let mouse = |window: &mut crate::window_host::WindowHost, state| {
        window.handle_window_event(
            WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                state,
                button: MouseButton::Left,
            },
            false,
        );
    };
    mouse(&mut window, ElementState::Pressed);
    assert!(window.mouse.overlay_mouse_press.is_some());

    window
        .input
        .endpoints
        .get_mut(&first)
        .unwrap()
        .writer
        .write(b"\n")
        .unwrap();
    read_pty_until(&mut first_reader, b"", timeout);
    assert!(first_reader.output_ended());
    renderer.session.handle_child_exited(first);
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(second));

    mouse(&mut window, ElementState::Released);
    renderer.drain_render_events();
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(second));
    assert!(window.input.closing_tabs.is_empty());
    assert!(
        window
            .render
            .input_state
            .lock()
            .modals
            .command_palette()
            .is_some()
    );

    mouse(&mut window, ElementState::Pressed);
    mouse(&mut window, ElementState::Released);
    assert!(window.input.closing_tabs.contains(&second));
}

#[cfg(all(test, unix))]
#[test]
fn window_close_counts_a_live_child_even_after_its_output_worker_fails() {
    use terminal41::test_support::TestTerm;

    use crate::window_host::test_pty_with_wakeup;

    let (window, messages) = headless_host();
    let ids = [ViewId(1), ViewId(2)];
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
        let (endpoint, pty, reader) =
            test_pty_with_wakeup(id, terminal, "printf ready; exec cat", worker.wake.clone());
        if id == ids[0] {
            let (finished, timeout) = mpsc::channel();
            worker
                .spawn(terminal41::TerminalTaskSpec {
                    name: "failed-display-test".into(),
                    terminal: endpoint.terminal.clone(),
                    pty_reader: reader,
                    snapshot_publisher: publisher,
                    snapshot_ready: Box::new(|| {}),
                    tee_read: Box::new(|_| panic!("output callback failed")),
                    deliver_effects: Box::new(|_| {}),
                    output_drained: Box::new(move |end| finished.send(end).unwrap()),
                })
                .unwrap();
            assert_eq!(
                timeout.recv_timeout(Duration::from_secs(5)).unwrap(),
                terminal41::TerminalOutputEnd::WorkerFailed
            );
            assert!(worker.has_failed());
            assert!(worker.failed_after_start());
        }
        renderer.session.tabs.push(Tab {
            id,
            terminal: endpoint.terminal.clone(),
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: None,
            synced_grid: None,
            terminal_thread: worker,
            startup_grid: None,
        });
        endpoints.push(endpoint);
    }

    for requested in [
        RenderEvent::Action(crate::window_host::RenderAction::CloseWindow),
        RenderEvent::ReviewQuitWindow,
    ] {
        renderer.handle_render_event(&requested);
        let message = messages.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(message, AppEvent::Window(_, WindowMessage::Close(CloseMessage::ShowWindowConfirmation(tabs))) if tabs == ids)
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
        assert!(!renderer.session.should_exit);
    }
    drop(endpoints);
}

#[cfg(all(test, unix))]
#[test]
fn confirmed_window_recording_close_does_not_reopen_confirmation_for_a_later_tab() {
    use terminal41::test_support::TestTerm;

    use crate::window_host::test_pty;

    let (window, messages) = headless_host();
    let [closing, later] = [ViewId(1), ViewId(2)];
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
        renderer.session.tabs.push(Tab {
            id,
            terminal: endpoint.terminal,
            snapshot_output: endpoint.snapshot_output,
            route: endpoint.route,
            pty,
            window_sync_epoch: None,
            synced_grid: None,
            terminal_thread: Arc::new(terminal41::TerminalThread::new()),
            startup_grid: None,
        });
        if id == closing {
            renderer.session.request_close_window(None);
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::Window(_, WindowMessage::Close(CloseMessage::FinalizeWindowRecordings { tabs })))
                    if tabs == [closing]
            ));
        }
    }
    renderer.handle_render_event(&RenderEvent::CloseWindowAfterRecordings(vec![closing]));
    assert!(!renderer.session.should_exit);
    assert!(!renderer.session.close.recordings_pending());
    assert_eq!(renderer.session.tabs.len(), 1);
    assert_eq!(renderer.session.tabs[0].id, later);
    assert_eq!(renderer.session.active_tab_id, later);
    assert!(messages.try_iter().all(|message| !matches!(
        message,
        AppEvent::Window(
            _,
            WindowMessage::Close(CloseMessage::ShowWindowConfirmation(_))
        )
    )));
}

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
#[test]
fn frame_wait_pauses_until_a_replacement_tab_arrives() {
    let (mut window, _messages) = headless_host();
    let id = ViewId(1);
    let mut renderer = test_support::connect_renderer(&mut window, id);
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(id, "exec cat");
    renderer.accept_startup_tabs(vec![tab]);
    assert_eq!(
        renderer
            .hardware
            .next_render_wait(&renderer.session, Duration::ZERO),
        Some(Duration::ZERO)
    );

    let tab_id = renderer.session.splits.tab_id_for_pane(id).unwrap();
    window
        .render
        .transfer_tx
        .send(TabTransfer::Detach(tab_id))
        .unwrap();
    assert!(renderer.session_tick());
    assert_eq!(renderer.session.pending_departures, 1);
    assert_eq!(
        renderer
            .hardware
            .next_render_wait(&renderer.session, Duration::ZERO),
        None
    );

    let replacement = ViewId(2);
    let replacement_tab = session::next_tab_id();
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(replacement, "exec cat");
    window
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab_id: replacement_tab,
            tab: Arc::new(TabAttachment::new(crate::tab_transfer::TabGroup::single(
                replacement_tab,
                tab,
            ))),
            before: None,
            focus_generation: None,
            recover_on_stop: false,
        })
        .unwrap();
    assert!(renderer.session_tick());
    assert_eq!(renderer.active_tab_for_test(), Some(replacement));
    assert_eq!(
        renderer
            .hardware
            .next_render_wait(&renderer.session, Duration::ZERO),
        Some(Duration::ZERO)
    );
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

    use crate::output_recording::PreparedRecording;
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
    let id = ViewId(1);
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
                cwd: Some(dir.path().into()),
                command: None,
                environment: Some(Arc::from([
                    ("SHELL".into(), shell.into_os_string()),
                    ("HOME".into(), dir.path().as_os_str().to_owned()),
                ])),
                umask: None,
                window_sync_epoch: None,
            },
            &config,
            &renderer.session.font_system,
            renderer.session.render_thread_handle.clone(),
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
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: None,
            synced_grid: None,
            startup_grid: None,
            terminal_thread,
        };
        (tab, endpoint, None)
    };
    let route = tab.route.clone();
    renderer.session.tabs.push(tab);
    renderer.session.splits.add_single_tab(TabId(1), id, None);
    renderer.session.startup_complete = true;
    renderer.session.sync_input_state();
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
        start_terminal.start().unwrap();
    } else {
        endpoint.recorder.write_chunk(b"accepted before close");
    }
    let timeout = Duration::from_secs(5);
    write_started.recv_timeout(timeout).unwrap();
    if child_exited {
        endpoint.writer.write(b" with a queued tail\n").unwrap();
        let deadline = Instant::now() + timeout;
        while !route.exited.load(Ordering::Acquire) || route.output_end.get().is_none() {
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
            crate::window_host::run_local_action(&mut window, Action::CloseActiveTab, id);
            renderer.drain_render_events();
        }
        RecordingCloseTrigger::Quit => renderer.handle_render_event(&RenderEvent::ReviewQuitWindow),
    }
    for message in messages.try_iter() {
        if let AppEvent::Window(_, message) = message {
            window.handle_message(message).unwrap();
        }
    }
    assert!(window.render.input_state.lock().modals.recording.is_some());
    if matches!(trigger, RecordingCloseTrigger::Quit) {
        assert!(crate::window_host::handle_recording_popup_key(
            &mut window,
            &winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
        ));
        renderer.drain_render_events();
        assert!(messages.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::QuitWindowCanceled)
        )));
        assert!(!renderer.session.should_exit);
        assert!(window.input.endpoints[&id].recorder.is_capturing());
        crate::window_host::reset_quit_recording_review(&mut window);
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
        assert!(!renderer.session.close.recordings_pending());
        assert!(!renderer.session.should_exit);
        renderer.handle_render_event(&RenderEvent::CommitQuitWindow);
        for event in messages.try_iter() {
            if let AppEvent::Window(_, message) = event {
                window.handle_message(message).unwrap();
            }
        }
        assert!(matches!(
            window.modals.recording,
            crate::window_host::RecordingModalState::Finishing(_)
        ));
    }
    assert!(matches!(
        completed.recv_timeout(Duration::from_millis(2100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    renderer.drain_render_events();
    assert!(!renderer.session.should_exit);
    resume.send(()).unwrap();
    let result = completed.recv_timeout(timeout).unwrap();
    assert!(result.end.is_complete());
    crate::window_host::settle_close_recording(&mut window, &result, &result.summary_message());
    renderer.session.config_reload.queue(ConfigChange::SETTINGS);
    assert!(!renderer.session_tick());
    assert!(renderer.session.should_exit);
    assert!(renderer.session.config_reload.is_pending());
    assert_eq!(
        std::fs::read(path).unwrap(),
        b"accepted before close with a queued tail"
    );
}

#[cfg(all(test, unix))]
#[test]
fn split_tab_reconciles_each_pane_grid_and_publishes_split_visibility_and_tab_bar() {
    use term41::Redraw;
    use term41::split::SplitAxis;
    use terminal41::ActivityState;
    use terminal41::TabActivity;
    use terminal41::publish_terminal_snapshot;
    use terminal41::terminal_snapshot_buffer;

    let (mut window, messages) = headless_host();
    let [left, right, other] = [ViewId(1), ViewId(2), ViewId(3)];
    let mut renderer = connect_renderer(&mut window, left);
    renderer.session.window_size = (1000, 600);

    let make_pane = |id| {
        let (mut tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
        let (publisher, snapshots) = terminal_snapshot_buffer(&mut tab.terminal.lock());
        tab.snapshot_output = Arc::new(Mutex::new(snapshots));
        tab.route.view.lock().renderer = window.render.thread_handle.clone();
        (tab, endpoint, publisher)
    };
    let (left_tab, left_ep, mut left_pub) = make_pane(left);
    let (right_tab, right_ep, mut right_pub) = make_pane(right);
    let (other_tab, other_ep, mut other_pub) = make_pane(other);

    window.input.endpoints.insert(left, left_ep);
    window.input.endpoints.insert(right, right_ep);
    window.input.endpoints.insert(other, other_ep);

    renderer.accept_startup_tabs(vec![left_tab, other_tab]);
    let full_cols = renderer.session.tabs[0].terminal.lock().viewport().cols;

    // Split the first tab horizontally with `right`.
    renderer.session.tabs.push(right_tab);
    assert!(
        renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    renderer.session.active_tab_id = right;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);

    let left_tab_id = renderer.session.splits.tab_id_for_pane(left).unwrap();
    let other_tab_id = renderer.session.splits.tab_id_for_pane(other).unwrap();

    // Tab bar lists 2 tabs, while the active tab exposes both split panes.
    {
        let state = window.render.input_state.lock();
        assert_eq!(state.tab_count, 2);
        assert_eq!(state.tab_order, vec![left_tab_id, other_tab_id]);
        assert_eq!(state.active_tab_bar_id, Some(left_tab_id));
        assert_eq!(state.visible_panes, vec![left, right]);
        assert_eq!(state.active_split_layout.panes.len(), 2);
        assert_eq!(state.active_split_layout.dividers.len(), 1);
    }

    // Both split panes received narrower column counts than a full-width tab.
    let left_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == left)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    let right_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == right)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    assert!(left_cols < full_cols);
    assert!(right_cols < full_cols);

    // DECSET 2033 view visibility marks both split panes visible and `other`
    // hidden.
    assert!(
        !window.input.endpoints[&left]
            .terminal
            .lock()
            .is_view_hidden()
    );
    assert!(
        !window.input.endpoints[&right]
            .terminal
            .lock()
            .is_view_hidden()
    );
    assert!(
        window.input.endpoints[&other]
            .terminal
            .lock()
            .is_view_hidden()
    );

    // Snapshot visibility keeps BOTH visible split panes in foreground mode,
    // while `other` stays in background mode.
    let wake = window.render.thread_handle.clone();
    wake.take_request();
    let mut processor = TerminalProcessor::new();
    let mut publish_pane = |pane_id: ViewId,
                            pub_slot: &mut terminal41::TermSnapshotPublisher,
                            bytes: &[u8],
                            renderer: &RenderHost| {
        let tab = renderer
            .session
            .tabs
            .iter()
            .find(|t| t.id == pane_id)
            .unwrap();
        {
            let mut terminal = tab.terminal.lock();
            processor.process_bytes(&mut terminal, bytes);
            publish_terminal_snapshot(&mut terminal, pub_slot);
        }
        tab.route.notify_published_snapshot(&tab.snapshot_output);
        wake.take_request()
    };
    assert_eq!(
        publish_pane(left, &mut left_pub, b"left output", &renderer),
        Redraw::Snapshot
    );
    assert_eq!(
        publish_pane(right, &mut right_pub, b"right output", &renderer),
        Redraw::Snapshot
    );
    assert_eq!(
        publish_pane(other, &mut other_pub, b"other output", &renderer),
        Redraw::None
    );

    // Tab bar aggregates title from the focused pane (`right`) and activity
    // from a sibling pane (`left`) when the focused pane has none.
    {
        let mut left_snap = (*renderer
            .session
            .tabs
            .iter()
            .find(|t| t.id == left)
            .unwrap()
            .snapshot_output
            .lock()
            .read()
            .clone())
        .clone();
        left_snap.current_title = Some("Left".into());
        left_snap.activity = Some(TabActivity {
            state: ActivityState::Working,
            progress: None,
            detail: None,
        });
        let mut right_snap = (*renderer
            .session
            .tabs
            .iter()
            .find(|t| t.id == right)
            .unwrap()
            .snapshot_output
            .lock()
            .read()
            .clone())
        .clone();
        right_snap.current_title = Some("Right".into());
        let other_snap = renderer
            .session
            .tabs
            .iter()
            .find(|t| t.id == other)
            .unwrap()
            .snapshot_output
            .lock()
            .read()
            .clone();
        let snapshots = vec![
            (left, Arc::new(left_snap)),
            (right, Arc::new(right_snap)),
            (other, other_snap),
        ];
        let interaction = tab_presentation::FramePresentationState::capture(
            &mut window.render.input_state.lock(),
            Some(right),
            false,
        );
        let (bar, entries) = frame_prep::build_tab_bar_entries(
            &interaction,
            &renderer.session.splits,
            &snapshots,
            right,
            None,
            1000,
            (8, 16),
        );
        assert_eq!(bar.slots, vec![Some(left_tab_id), Some(other_tab_id)]);
        let [
            renderer41::TabBarEntry::Tab(first_entry),
            renderer41::TabBarEntry::Tab(second_entry),
        ] = entries.as_slice()
        else {
            panic!("expected 2 tab bar entries");
        };
        assert_eq!(first_entry.label, "Right");
        assert!(first_entry.active);
        assert!(first_entry.activity.is_some());
        assert!(!second_entry.active);
    }

    // Zooming the focused pane expands it back to full width and marks `left`
    // hidden for both snapshot publishing and DECSET 2033.
    assert_eq!(renderer.session.splits.toggle_zoom(right), Some(true));
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);

    let zoomed_right_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == right)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    assert_eq!(zoomed_right_cols, full_cols);
    assert!(
        window.input.endpoints[&left]
            .terminal
            .lock()
            .is_view_hidden()
    );
    assert!(
        !window.input.endpoints[&right]
            .terminal
            .lock()
            .is_view_hidden()
    );
    window.render.thread_handle.take_request();
    assert_eq!(
        publish_pane(left, &mut left_pub, b"while zoomed", &renderer),
        Redraw::None
    );
    assert_eq!(
        publish_pane(right, &mut right_pub, b"while zoomed", &renderer),
        Redraw::Snapshot
    );
}

#[cfg(all(test, unix))]
#[test]
fn split_tab_selection_routes_to_focused_pane_and_survives_root_pane_exit() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [left, right, other] = [ViewId(1), ViewId(2), ViewId(3)];
    let mut renderer = connect_renderer(&mut window, left);
    renderer.session.window_size = (1000, 600);

    let (left_tab, left_ep, _left_reader) = test_tab_pty(left, "exec cat");
    let (right_tab, right_ep, _right_reader) = test_tab_pty(right, "exec cat");
    let (other_tab, other_ep, _other_reader) = test_tab_pty(other, "exec cat");
    window.input.endpoints.insert(left, left_ep);
    window.input.endpoints.insert(right, right_ep);
    window.input.endpoints.insert(other, other_ep);

    renderer.accept_startup_tabs(vec![left_tab, other_tab]);
    renderer.session.tabs.push(right_tab);
    assert!(
        renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    renderer.session.active_tab_id = right;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(right));

    // NextTab from non-primary focused pane `right` moves to `other`, and
    // PrevTab returns directly to `right` (not `left`).
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::NextTab,
        right,
    ));
    assert_eq!(window.input.active_tab, Some(other));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, other);

    let left_tab_id = renderer.session.splits.tab_id_for_pane(left).unwrap();
    let other_tab_id = renderer.session.splits.tab_id_for_pane(other).unwrap();

    // Selecting tab-bar entry `left_tab_id` routes window input immediately to
    // its focused pane `right` even before the renderer replies.
    crate::window_host::select_input_tab(&mut window, left_tab_id);
    assert_eq!(window.input.active_tab, Some(right));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, right);
    assert_eq!(window.input.active_tab, Some(right));

    // If the original root pane `left` exits, the surviving tab keeps its
    // stable tab-bar ID `left_tab_id` and stays selectable after switching
    // away.
    renderer.session.handle_child_exited(left);
    test_support::deliver_window_messages(&mut window, &messages);
    assert!(!window.input.endpoints.contains_key(&left));
    assert_eq!(
        window.render.input_state.lock().tab_order,
        vec![left_tab_id, other_tab_id]
    );

    crate::window_host::select_input_tab(&mut window, other_tab_id);
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(other));

    crate::window_host::select_input_tab(&mut window, left_tab_id);
    assert_eq!(window.input.active_tab, Some(right));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, right);
}

#[cfg(all(test, unix))]
#[test]
fn host_resize_is_suppressed_and_restored_for_split_panes() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let mut renderer = connect_renderer(&mut window, left);
    renderer.session.window_size = (1000, 600);

    let mut host_resize_config = Config::default();
    host_resize_config.feature_permissions.host_resize = true;
    renderer.apply_config(host_resize_config, false);

    let (left_tab, left_ep, _left_reader) = test_tab_pty(left, "exec cat");
    let (right_tab, right_ep, _right_reader) = test_tab_pty(right, "exec cat");
    window.input.endpoints.insert(left, left_ep);
    window.input.endpoints.insert(right, right_ep);

    renderer.accept_startup_tabs(vec![left_tab]);
    assert!(
        renderer.session.tabs[0]
            .terminal
            .lock()
            .pane()
            .protocol
            .feature_permissions
            .host_resize
    );

    // Split the tab: host_resize permission is suppressed on both panes.
    renderer.session.tabs.push(right_tab);
    assert!(
        renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    renderer.session.active_tab_id = right;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);

    let assigned_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == right)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    for tab in &renderer.session.tabs {
        assert!(
            !tab.terminal
                .lock()
                .pane()
                .protocol
                .feature_permissions
                .host_resize
        );
    }

    // DECSCPP (132-column mode) must not widen a split pane.
    let mut parser = TerminalProcessor::new();
    let effects = {
        let mut terminal = window.input.endpoints[&right].terminal.lock();
        parser.process_bytes(&mut terminal, b"\x1b[?3h")
    };
    assert_eq!(effects.resize_request, None);
    assert_eq!(
        window.input.endpoints[&right]
            .terminal
            .lock()
            .viewport()
            .cols,
        assigned_cols
    );

    // Even if an in-flight DECSCPP mutated the terminal before the split took
    // effect, rejecting the resize request refits the pane back to its split
    // slot.
    window.input.endpoints[&right]
        .terminal
        .lock()
        .resize(132, 24);
    crate::window_host::request_window_grid_size(&mut window, 132, 24);
    renderer.drain_render_events();
    assert_eq!(
        window.input.endpoints[&right]
            .terminal
            .lock()
            .viewport()
            .cols,
        assigned_cols
    );

    // Closing the sibling restores the configured host_resize permission.
    renderer.session.handle_child_exited(left);
    assert!(
        renderer.session.tabs[0]
            .terminal
            .lock()
            .pane()
            .protocol
            .feature_permissions
            .host_resize
    );
}

#[cfg(all(test, unix))]
#[test]
fn closed_background_tab_dismisses_owned_overlays_after_split_sync() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [active, bg_left, bg_right] = [ViewId(1), ViewId(2), ViewId(3)];
    let [active_tab, bg_tab] = [TabId(10), TabId(20)];
    let mut renderer = connect_renderer(&mut window, active);
    let (active_t, active_ep, _r1) = test_tab_pty(active, "exec cat");
    let (bg_left_t, bg_left_ep, _r2) = test_tab_pty(bg_left, "exec cat");
    let (bg_right_t, bg_right_ep, _r3) = test_tab_pty(bg_right, "exec cat");
    window.input.endpoints.insert(active, active_ep);
    window.input.endpoints.insert(bg_left, bg_left_ep);
    window.input.endpoints.insert(bg_right, bg_right_ep);
    renderer.accept_startup_tabs_with_ids(vec![(active_tab, active_t), (bg_tab, bg_left_t)]);
    renderer.session.tabs.push(bg_right_t);
    assert!(
        renderer
            .session
            .splits
            .split_pane(bg_left, SplitAxis::Horizontal, bg_right)
    );
    renderer.session.sync_input_state();
    test_support::deliver_window_messages(&mut window, &messages);

    crate::window_host::open_window_picker(&mut window, bg_tab, Vec::new());
    window.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
        tab_id: bg_tab,
        x: 0.0,
        hovered_item: None,
    });

    // Closing one pane of the background split tab leaves the tab alive, so its
    // tab context menu and window picker stay open.
    renderer.session.handle_child_exited(bg_left);
    test_support::deliver_window_messages(&mut window, &messages);
    {
        let state = window.render.input_state.lock();
        assert!(state.tab_context_menu.is_some());
        assert!(state.modals.window_picker().is_some());
    }

    // Closing the final pane of the background tab removes the tab from
    // `input_state.splits` before the window thread processes `Remove`, yet
    // both tab-owned overlays must still be dismissed.
    renderer.session.handle_child_exited(bg_right);
    assert!(
        window
            .render
            .input_state
            .lock()
            .splits
            .tab(bg_tab)
            .is_none()
    );
    test_support::deliver_window_messages(&mut window, &messages);
    let state = window.render.input_state.lock();
    assert!(state.tab_context_menu.is_none());
    assert!(state.modals.window_picker().is_none());
}

#[cfg(all(test, unix))]
#[test]
fn detaching_and_attaching_a_split_tab_preserves_tree_ratios_zoom_and_focus() {
    use term41::split::ResizeDirection;
    use term41::split::SplitAxis;

    let (mut source, source_messages) = headless_host();
    let (mut target, target_messages) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let tab_id = TabId(10);
    let mut source_renderer = connect_renderer(&mut source, left);
    let mut target_renderer = connect_renderer(&mut target, left);
    source_renderer.session.window_size = (1000, 600);
    target_renderer.session.window_size = (800, 500);

    let (left_t, left_ep, _r1) = test_tab_pty(left, "exec cat");
    let (right_t, right_ep, _r2) = test_tab_pty(right, "exec cat");
    source.input.endpoints.insert(left, left_ep);
    source.input.endpoints.insert(right, right_ep);
    source_renderer.accept_startup_tabs_with_ids(vec![(tab_id, left_t)]);
    source_renderer.session.tabs.push(right_t);
    assert!(
        source_renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    assert!(
        source_renderer
            .session
            .splits
            .resize_pane(right, ResizeDirection::Left, 0.2)
    );
    assert_eq!(
        source_renderer.session.splits.toggle_zoom(right),
        Some(true)
    );
    source_renderer.session.active_tab_id = right;
    source_renderer.session.reconcile_active_tab_grid();
    let expected_tree = source_renderer
        .session
        .splits
        .tab(tab_id)
        .unwrap()
        .tree
        .clone();
    test_support::deliver_window_messages(&mut source, &source_messages);

    source
        .render
        .transfer_tx
        .send(TabTransfer::Detach(tab_id))
        .unwrap();
    source_renderer.drain_transfers();

    let detached = source_messages
        .try_iter()
        .find_map(|event| match event {
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::TabDetached(id, Some(detached)))
                if id == tab_id =>
            {
                Some(detached)
            }
            _ => None,
        })
        .expect("detached split tab");
    assert_eq!(source_renderer.session.tabs.len(), 0);
    assert_eq!(source_renderer.session.pending_departures, 1);
    assert!(detached.restore.was_active);
    assert_eq!(detached.group.pane_ids(), vec![left, right]);
    assert_eq!(detached.group.focused_pane(), right);
    assert_eq!(detached.group.split_tab.tree, expected_tree);

    target
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab_id,
            tab: Arc::new(TabAttachment::new(detached.group)),
            before: None,
            focus_generation: None,
            recover_on_stop: true,
        })
        .unwrap();
    target_renderer.drain_transfers();

    assert!(target_messages.try_iter().any(|event| matches!(
        event,
        AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::TabAttached {
                id,
                views,
                focused_view,
                activated_at: Some(_),
            }
        ) if id == tab_id && views == vec![left, right] && focused_view == right
    )));
    assert_eq!(target_renderer.session.active_tab_id, right);
    assert_eq!(target_renderer.session.tabs.len(), 2);
    assert_eq!(
        target_renderer.session.splits.tab(tab_id).unwrap().tree,
        expected_tree
    );
}

#[cfg(all(test, unix))]
#[test]
fn split_actions_create_navigate_resize_zoom_break_and_close_panes() {
    use crate::output_recording::PreparedRecording;
    use crate::window_host::read_pty_until;
    use crate::window_host::run_local_action;

    let (mut window, messages) = headless_host();
    let dir = tempfile::tempdir().unwrap();
    let initial = ViewId(1);
    let initial_tab = TabId(10);
    let mut renderer = connect_renderer(&mut window, initial);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);
    window.set_focused_for_test(true);

    let (first_tab, mut first_ep, mut first_reader) =
        test_tab_pty(initial, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(
        read_pty_until(&mut first_reader, b"ready", timeout),
        b"ready"
    );
    first_ep.launch.directory = Some(dir.path().to_owned());
    first_ep.launch.environment = Some(
        vec![
            ("SHELL".into(), "/bin/sh".into()),
            ("HOME".into(), dir.path().as_os_str().to_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]
        .into(),
    );
    TerminalProcessor::new().process_bytes(&mut first_ep.terminal.lock(), b"\x1b[?1004h");
    window.input.endpoints.insert(initial, first_ep);
    renderer.accept_startup_tabs_with_ids(vec![(initial_tab, first_tab)]);
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(initial));
    let full_cols = renderer.session.tabs[0].terminal.lock().viewport().cols;

    // SplitRight launches a second pane asynchronously and focuses it.
    assert!(run_local_action(&mut window, Action::SplitRight, initial));
    let deadline = Instant::now() + timeout;
    let right = loop {
        renderer.drain_render_events();
        if let Some(msg) = messages.try_iter().find_map(|event| match event {
            AppEvent::Window(_, msg @ WindowMessage::Tab(TabLifecycleMessage::Open { .. })) => {
                Some(msg)
            }
            AppEvent::Window(
                _,
                WindowMessage::Tab(TabLifecycleMessage::LaunchFailed { error, .. }),
            ) => panic!("split launch failed: {error}"),
            _ => None,
        }) {
            let WindowMessage::Tab(TabLifecycleMessage::Open { tab_id, .. }) = &msg else {
                unreachable!();
            };
            let new_id = *tab_id;
            window.handle_message(msg).unwrap();
            break new_id;
        }
        assert!(Instant::now() < deadline, "split pane did not launch");
        std::thread::park_timeout(Duration::from_millis(5));
    };
    assert_ne!(right, initial);
    assert_eq!(window.input.active_tab, Some(right));
    assert_eq!(
        renderer.session.splits.panes_in_tab(initial_tab),
        vec![initial, right]
    );
    let initial_split_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == initial)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    let right_split_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == right)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    assert!(initial_split_cols < full_cols);
    assert!(right_split_cols < full_cols);

    // FocusPaneLeft moves focus back to `initial` and sends DECSET 1004
    // focus-in to `initial`.
    assert!(run_local_action(&mut window, Action::FocusPaneLeft, right));
    assert_eq!(window.input.active_tab, Some(initial));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, initial);
    assert_eq!(
        read_pty_until(&mut first_reader, b"\x1b[O\x1b[I", timeout),
        b"\x1b[I\x1b[O\x1b[I"
    );

    // ResizePaneRight widens `initial` and EqualizePanes restores balance.
    assert!(run_local_action(
        &mut window,
        Action::ResizePaneRight,
        initial
    ));
    renderer.drain_render_events();
    let widened_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == initial)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    assert!(widened_cols > initial_split_cols);

    assert!(run_local_action(
        &mut window,
        Action::EqualizePanes,
        initial
    ));
    renderer.drain_render_events();
    let equalized_cols = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == initial)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .cols;
    assert_eq!(equalized_cols, initial_split_cols);

    // TogglePaneZoom hides sibling `right` via DECSET 2033; FocusNextPane
    // unzooms and switches focus to `right`.
    assert!(run_local_action(
        &mut window,
        Action::TogglePaneZoom,
        initial
    ));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert!(
        window.input.endpoints[&right]
            .terminal
            .lock()
            .is_view_hidden()
    );

    assert!(run_local_action(
        &mut window,
        Action::FocusNextPane,
        initial
    ));
    assert_eq!(window.input.active_tab, Some(right));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, right);
    assert!(
        !window.input.endpoints[&initial]
            .terminal
            .lock()
            .is_view_hidden()
    );
    assert!(
        !window.input.endpoints[&right]
            .terminal
            .lock()
            .is_view_hidden()
    );

    // Add a third pane (`bottom`) under `right` and test ClosePane with an
    // active recording confirmation (cancel, then confirm).
    let bottom = ViewId(99);
    let (bottom_ep, bottom_pty, bottom_worker) = crate::window_host::test_running_pty(
        bottom,
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    let bottom_t = Tab {
        id: bottom,
        terminal: bottom_ep.terminal.clone(),
        snapshot_output: bottom_ep.snapshot_output.clone(),
        route: bottom_ep.route.clone(),
        pty: bottom_pty,
        window_sync_epoch: None,
        synced_grid: None,
        startup_grid: None,
        terminal_thread: bottom_worker,
    };
    let recorder = bottom_ep.recorder.clone();
    let (rec_done_tx, rec_done_rx) = mpsc::channel();
    recorder
        .start(
            PreparedRecording::with_test_writer(dir.path().join("pane.rec"), Vec::new()).unwrap(),
            move |result| {
                let _ = rec_done_tx.send(result);
            },
        )
        .unwrap();
    window.input.endpoints.insert(bottom, bottom_ep);
    renderer.session.tabs.push(bottom_t);
    assert!(
        renderer
            .session
            .splits
            .split_pane(right, term41::split::SplitAxis::Vertical, bottom)
    );
    renderer.session.active_tab_id = bottom;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(bottom));

    // ClosePane triggers the pane recording confirmation dialog.
    assert!(run_local_action(&mut window, Action::ClosePane, bottom));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert!(window.render.input_state.lock().modals.recording.is_some());

    // Canceling restores `bottom` and keeps recording active.
    assert!(crate::window_host::handle_recording_popup_key(
        &mut window,
        &winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
    ));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(bottom));
    assert!(recorder.is_capturing());

    // Confirming closes ONLY `bottom` and keeps `initial` + `right` alive.
    assert!(run_local_action(&mut window, Action::ClosePane, bottom));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    crate::window_host::confirm_recording_close(&mut window);
    let rec_result = rec_done_rx.recv_timeout(timeout).unwrap();
    crate::window_host::settle_close_recording(
        &mut window,
        &rec_result,
        &rec_result.summary_message(),
    );
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert!(!window.input.endpoints.contains_key(&bottom));
    assert_eq!(
        renderer.session.splits.panes_in_tab(initial_tab),
        vec![initial, right]
    );
    assert_eq!(window.input.active_tab, Some(right));

    // BreakPaneToTab moves `right` into its own tab right after `initial_tab`.
    assert!(run_local_action(&mut window, Action::BreakPaneToTab, right));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.splits.tab_count(), 2);
    assert_eq!(
        renderer.session.splits.panes_in_tab(initial_tab),
        vec![initial]
    );
    let new_tab = renderer.session.splits.tab_id_for_pane(right).unwrap();
    assert_ne!(new_tab, initial_tab);
    assert_eq!(
        window.render.input_state.lock().tab_order,
        vec![initial_tab, new_tab]
    );
    assert!(
        window.input.endpoints[&initial]
            .terminal
            .lock()
            .is_view_hidden()
    );
    assert!(
        !window.input.endpoints[&right]
            .terminal
            .lock()
            .is_view_hidden()
    );
}

#[cfg(all(test, unix))]
#[test]
fn stale_divider_ratio_event_cannot_resize_a_newly_selected_split_tab() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [a1, a2, b1, b2] = [ViewId(1), ViewId(2), ViewId(3), ViewId(4)];
    let [tab_a, tab_b] = [TabId(10), TabId(20)];
    let mut renderer = connect_renderer(&mut window, a1);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);

    let (t_a1, ep_a1, _r1) = test_tab_pty(a1, "exec cat");
    let (t_a2, ep_a2, _r2) = test_tab_pty(a2, "exec cat");
    let (t_b1, ep_b1, _r3) = test_tab_pty(b1, "exec cat");
    let (t_b2, ep_b2, _r4) = test_tab_pty(b2, "exec cat");
    window.input.endpoints.insert(a1, ep_a1);
    window.input.endpoints.insert(a2, ep_a2);
    window.input.endpoints.insert(b1, ep_b1);
    window.input.endpoints.insert(b2, ep_b2);

    renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_a1), (tab_b, t_b1)]);
    renderer.session.tabs.push(t_a2);
    renderer.session.tabs.push(t_b2);
    assert!(
        renderer
            .session
            .splits
            .split_pane(a1, SplitAxis::Horizontal, a2)
    );
    assert!(
        renderer
            .session
            .splits
            .split_pane(b1, SplitAxis::Vertical, b2)
    );
    renderer.session.active_tab_id = b2;
    renderer.session.reconcile_active_tab_grid();
    test_support::deliver_window_messages(&mut window, &messages);

    let b1_rows_before = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == b1)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .rows;
    let divider_id = renderer.session.active_split_layout().dividers[0].node_id;

    // A stale SetDividerRatio for `tab_a` with the same SplitNodeId must not
    // resize `tab_b`.
    renderer.handle_render_event(&RenderEvent::SetDividerRatio {
        tab_id: tab_a,
        node_id: divider_id,
        ratio: 0.8,
    });
    let b1_rows_after = renderer
        .session
        .tabs
        .iter()
        .find(|t| t.id == b1)
        .unwrap()
        .terminal
        .lock()
        .viewport()
        .rows;
    assert_eq!(b1_rows_after, b1_rows_before);
}

#[cfg(all(test, unix))]
#[test]
fn break_pane_followed_immediately_by_close_tab_closes_only_the_broken_pane() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let tab_a = TabId(10);
    let mut renderer = connect_renderer(&mut window, left);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);

    let (t_left, ep_left, _r1) = test_tab_pty(left, "exec cat");
    let (t_right, ep_right, _r2) = test_tab_pty(right, "exec cat");
    window.input.endpoints.insert(left, ep_left);
    window.input.endpoints.insert(right, ep_right);
    renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_left)]);
    renderer.session.tabs.push(t_right);
    assert!(
        renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    renderer.session.active_tab_id = right;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(right));

    // Dispatch BreakPaneToTab and CloseActiveTab back-to-back BEFORE the
    // renderer drains its event queue.
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::BreakPaneToTab,
        right,
    ));
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::CloseActiveTab,
        right,
    ));
    assert!(!window.input.closing_tabs.contains(&left));
    assert!(window.input.closing_tabs.contains(&right));

    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);

    // Only `right` closed; `left` survived in `tab_a` and is active and
    // selectable.
    assert!(window.input.endpoints.contains_key(&left));
    assert!(!window.input.endpoints.contains_key(&right));
    assert!(!window.input.closing_tabs.contains(&left));
    assert_eq!(window.input.active_tab, Some(left));
    assert_eq!(renderer.session.splits.tab_ids(), vec![tab_a]);
    assert_eq!(renderer.session.splits.panes_in_tab(tab_a), vec![left]);
}

#[cfg(all(test, unix))]
#[test]
fn directional_focus_after_tab_switch_ignores_previous_tabs_cached_layout() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [a1, a2, b1, b2] = [ViewId(1), ViewId(2), ViewId(3), ViewId(4)];
    let [tab_a, tab_b] = [TabId(10), TabId(20)];
    let mut renderer = connect_renderer(&mut window, a1);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);

    let (t_a1, ep_a1, _r1) = test_tab_pty(a1, "exec cat");
    let (t_a2, ep_a2, _r2) = test_tab_pty(a2, "exec cat");
    let (t_b1, ep_b1, _r3) = test_tab_pty(b1, "exec cat");
    let (t_b2, ep_b2, _r4) = test_tab_pty(b2, "exec cat");
    window.input.endpoints.insert(a1, ep_a1);
    window.input.endpoints.insert(a2, ep_a2);
    window.input.endpoints.insert(b1, ep_b1);
    window.input.endpoints.insert(b2, ep_b2);

    renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_a1), (tab_b, t_b1)]);
    renderer.session.tabs.push(t_a2);
    renderer.session.tabs.push(t_b2);
    assert!(
        renderer
            .session
            .splits
            .split_pane(a1, SplitAxis::Horizontal, a2)
    );
    assert!(
        renderer
            .session
            .splits
            .split_pane(b1, SplitAxis::Horizontal, b2)
    );
    renderer.session.active_tab_id = a1;
    renderer.session.splits.focus_pane(a1);
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(a1));

    // Switch to `tab_b` (whose focused pane is `b2`) and immediately navigate
    // left to `b1` BEFORE the renderer updates `active_split_layout`.
    crate::window_host::select_input_tab(&mut window, tab_b);
    assert_eq!(window.input.active_tab, Some(b2));
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::FocusPaneLeft,
        b2,
    ));
    assert_eq!(window.input.active_tab, Some(b1));

    // Switching away to `tab_a` and back to `tab_b` BEFORE the renderer drains
    // must still remember `b1` as `tab_b`'s focused pane.
    crate::window_host::select_input_tab(&mut window, tab_a);
    assert_eq!(window.input.active_tab, Some(a1));
    crate::window_host::select_input_tab(&mut window, tab_b);
    assert_eq!(window.input.active_tab, Some(b1));
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, b1);
    assert_eq!(window.input.active_tab, Some(b1));
}

#[cfg(all(test, unix))]
#[test]
fn break_pane_followed_immediately_by_focus_direction_does_not_jump_across_tabs() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let tab_a = TabId(10);
    let mut renderer = connect_renderer(&mut window, left);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);

    let (t_left, ep_left, _r1) = test_tab_pty(left, "exec cat");
    let (t_right, ep_right, _r2) = test_tab_pty(right, "exec cat");
    window.input.endpoints.insert(left, ep_left);
    window.input.endpoints.insert(right, ep_right);
    renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_left)]);
    renderer.session.tabs.push(t_right);
    assert!(
        renderer
            .session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    renderer.session.active_tab_id = right;
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(right));

    // Break `right` into its own single-pane tab, then immediately press
    // FocusPaneLeft BEFORE the renderer refreshes `active_split_layout`.
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::BreakPaneToTab,
        right,
    ));
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::FocusPaneLeft,
        right,
    ));
    assert_eq!(window.input.active_tab, Some(right));

    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, right);
    assert_eq!(window.input.active_tab, Some(right));
}

#[cfg(all(test, unix))]
#[test]
fn background_split_launch_preserves_target_tabs_focused_pane() {
    use term41::split::SplitAxis;

    let (mut window, messages) = headless_host();
    let [a1, a2, b1] = [ViewId(1), ViewId(2), ViewId(3)];
    let [tab_a, tab_b] = [TabId(10), TabId(20)];
    let mut renderer = connect_renderer(&mut window, a1);
    renderer.session.window_size = (1000, 600);
    window.metrics.window_size = (1000, 600);

    let (t_a1, ep_a1, _r1) = test_tab_pty(a1, "exec cat");
    let (t_a2, ep_a2, _r2) = test_tab_pty(a2, "exec cat");
    let (t_b1, ep_b1, _r3) = test_tab_pty(b1, "exec cat");
    window.input.endpoints.insert(a1, ep_a1);
    window.input.endpoints.insert(a2, ep_a2);
    window.input.endpoints.insert(b1, ep_b1);

    renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_a1), (tab_b, t_b1)]);
    renderer.session.tabs.push(t_a2);
    assert!(
        renderer
            .session
            .splits
            .split_pane(a1, SplitAxis::Horizontal, a2)
    );
    renderer.session.active_tab_id = a1;
    renderer.session.splits.focus_pane(a1);
    renderer.session.reconcile_active_tab_grid();
    renderer.session.sync_active_input_tab();
    test_support::deliver_window_messages(&mut window, &messages);

    // Start a split launch on `a1`, then select sibling `a2` and switch away
    // to `tab_b` before the new pane finishes spawning.
    let stale_focus_request = {
        let mut state = window.render.input_state.lock();
        state.tab_focus_generation = state.tab_focus_generation.wrapping_add(1);
        state.tab_focus_generation
    };
    assert!(crate::window_host::run_local_action(
        &mut window,
        Action::FocusPaneRight,
        a1,
    ));
    crate::window_host::select_input_tab(&mut window, tab_b);
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, b1);
    assert_eq!(renderer.session.splits.focused_pane_of_tab(tab_a), Some(a2));

    let spawned_id = ViewId(4);
    let (tab, endpoint, _r4) = test_tab_pty(spawned_id, "exec cat");
    let (started_tx, _started_rx) = mpsc::channel();
    let session = session::Session {
        tab,
        endpoint,
        start_terminal: crate::session::PendingTerminalWorker::for_test(
            crate::session::TestTerminalStart::Notify(started_tx),
        ),
    };
    renderer.session.install_new_tab(
        session,
        stale_focus_request,
        TabLaunchTarget::SplitPane(a1, SplitAxis::Horizontal),
    );
    test_support::deliver_window_messages(&mut window, &messages);

    // `tab_b` stays active, and `tab_a` still remembers `a2` as its focused
    // pane when switching back.
    assert_eq!(renderer.session.active_tab_id, b1);
    assert_eq!(renderer.session.splits.focused_pane_of_tab(tab_a), Some(a2));
    crate::window_host::select_input_tab(&mut window, tab_a);
    renderer.drain_render_events();
    test_support::deliver_window_messages(&mut window, &messages);
    assert_eq!(renderer.session.active_tab_id, a2);
    assert_eq!(window.input.active_tab, Some(a2));
}
