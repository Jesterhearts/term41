mod close;
mod command_editor_config;
pub(crate) mod grid;
mod pasted_background;
pub(crate) mod script_status;
pub(crate) mod startup_background;
pub(crate) mod sticky_prompt;
pub(crate) mod tab_launch;
pub(crate) mod tab_presentation;
mod tab_ui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
#[cfg(any(feature = "hardware-accelerated", all(test, unix)))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
#[cfg(feature = "hardware-accelerated")]
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use config41::BellMode;
use config41::Config;
use config41::ConfigChange;
use config41::PowerPreference;
use config41::VSync;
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
pub(crate) use renderer41::compute_gutter_width;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
#[cfg(not(any(feature = "hardware-accelerated", test)))]
use renderer41::frame_state::apply_sticky_prompt;
#[cfg(feature = "hardware-accelerated")]
use renderer41::frame_state::terminal_cursor_blinks;
#[cfg(all(test, unix))]
use terminal41::TerminalProcessor;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

#[cfg(any(feature = "hardware-accelerated", test))]
use self::sticky_prompt::apply_to_snapshot as apply_sticky_prompt;
use self::tab_presentation::InteractionPresentation;
#[cfg(all(test, unix))]
use self::test_support::connect_renderer;
#[cfg(all(test, unix))]
use self::test_support::test_tab_pty;
#[cfg(all(test, any(unix, feature = "hardware-accelerated")))]
use crate::app::AppEvent;
use crate::app::WindowLifecycleEvent;
use crate::app::WindowProxy;
use crate::renderer::command_editor_config::CommandEditorConfigSync;
use crate::renderer::command_editor_config::synced_command_editor_config;
use crate::renderer::grid::resize_tab_to_grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
use crate::renderer::pasted_background::PreparedWallpaperPaste;
#[cfg(feature = "hardware-accelerated")]
use crate::renderer::pasted_background::ResolvedBackground;
use crate::renderer::pasted_background::WallpaperPasteWorker;
use crate::renderer::pasted_background::begin_wallpaper_paste;
use crate::renderer::pasted_background::clear_pasted_backgrounds;
use crate::renderer::pasted_background::effective_background;
use crate::renderer::pasted_background::read_wallpaper_paste;
use crate::renderer::script_status::SoftwareScriptOutput;
pub(crate) use crate::renderer::tab_ui::move_tab;
use crate::scripting::ScriptInput;
use crate::scripting::ScriptOutput;
use crate::scripting::ScriptRuntime;
use crate::scripting::StatusText;
use crate::session;
use crate::window_host::ActionOwner;
use crate::window_host::InputState;
use crate::window_host::Tab;
use crate::window_host::TabAttachment;
use crate::window_host::TabId;
use crate::window_host::TabTransfer;
use crate::window_host::WindowMessage;
use crate::window_host::action_owner;
#[cfg(all(test, any(unix, feature = "hardware-accelerated")))]
use crate::window_host::headless_host;
use crate::window_host::report_unhandled_action;

cfg_if::cfg_if! {
    if #[cfg(feature = "hardware-accelerated")] {
        use renderer_hw41::{AcquiredFrame, PresentedScene, Renderer};
        use renderer41::TAB_SPARK_INTERVAL;
        use terminal41::VisibleImage;
        use self::tab_presentation::{PresentedTabBar, TabBarPresentation};
    }
}

#[cfg(feature = "hardware-accelerated")]
const FRAME_DURATION: Duration = Duration::from_millis(1000 / 60);

#[cfg(feature = "hardware-accelerated")]
fn acquire_with_background(renderer: &mut Renderer) -> Option<(AcquiredFrame, Duration)> {
    // Overlap swapchain acquisition with wallpaper upload and composition.
    let acquired = renderer.acquire_frame()?;
    let start =
        tracing::enabled!(target: "term41_pacing", tracing::Level::TRACE).then(Instant::now);
    tracing::trace_span!(target: "term41_render", "advance_background")
        .in_scope(|| renderer.advance_background_frame());
    Some((acquired, start.map_or(Duration::ZERO, |at| at.elapsed())))
}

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
        destination: TabReorderDestination,
    },
    CloseTab(TabId),
    DiscardFailedTab(TabId),
    TabLaunchFailureHandled(u64),
    CloseOtherTabs {
        keep: TabId,
        closing: Vec<TabId>,
    },
    ReviewQuitWindow,
    ReturnUnpresentedTab(TabId),
    QuitRecordingsApproved,
    QuitRecordingsCanceled,
    CancelQuitWindow,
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
    RestoreConfiguredBackground(u64),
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

#[cfg(feature = "hardware-accelerated")]
struct TabPresentation {
    id: TabId,
    route: Arc<session::SessionRoute>,
    frame: PreparedTerminalFrame,
    tab_bar: PresentedTabBar,
    image_tooltips_possible: bool,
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
    #[cfg(feature = "hardware-accelerated")]
    renderer: Option<Renderer>,
    #[cfg(feature = "hardware-accelerated")]
    pending_tab: Option<TabPresentation>,
    event_rx: mpsc::Receiver<RenderEvent>,
    transfer_rx: mpsc::Receiver<TabTransfer>,
    config_reload: Arc<PendingConfigReload>,
    proxy: WindowProxy,

    tabs: Vec<Tab>,
    uncommitted_attachments: HashMap<TabId, Weak<TabAttachment>>,
    pending_departures: usize,
    startup_complete: bool,
    active_tab_id: TabId,
    launch_directory: Option<PathBuf>,
    font_system: FontSystem,

    config: Config,
    requested_dpi_scale: Option<f32>,
    requested_render_settings: RenderRestartSettings,

    applied_title: AppliedTitle,
    scripts: ScriptRuntime,
    last_script_status_text: Option<StatusText>,
    script_status_generation: u64,
    last_software_script: Option<SoftwareScriptOutput>,
    #[cfg(feature = "hardware-accelerated")]
    last_rendered_tab_id: Option<TabId>,
    #[cfg(feature = "hardware-accelerated")]
    // Whether the last presented scene freezes terminal contents.
    terminal_area_suspended: bool,
    #[cfg(feature = "hardware-accelerated")]
    tab_spark_visible: bool,
    #[cfg(feature = "hardware-accelerated")]
    last_visible_images: Arc<[VisibleImage]>,

    /// Last known window size in physical pixels. Updated on Resized events.
    window_size: (u32, u32),
    /// Monotonic counter for real window/grid changes. Tabs record the last
    /// epoch they were resized to so activation can reconcile stale tabs.
    window_resize_epoch: u64,
    initial_font_pitch: Option<(u32, u32)>,

    /// Window handle, persisted after the first frame so IME requests
    /// (`set_ime_cursor_area`) can be issued from event handlers.
    window: Option<Arc<Window>>,
    render_thread_handle: Arc<term41::RenderWake>,

    /// Last pixel position/size we handed to `set_ime_cursor_area`. Used to
    /// skip redundant calls - winit queues each one to the main thread, so
    /// hammering it every frame would churn without value.
    #[cfg(feature = "hardware-accelerated")]
    ime_cursor_area: Option<(f32, f32, f32, f32)>,

    wallpaper_paste: Option<WallpaperPasteWorker>,
    pasted_background_generation: Option<u64>,
    tab_launches: tab_launch::TabLaunches,
    input_state: Arc<Mutex<InputState>>,

    should_exit: bool,
    close: close::WindowClose,
    #[cfg(feature = "hardware-accelerated")]
    launch_presented: bool,
}

#[cfg(feature = "hardware-accelerated")]
static GPU_PREPARATION_WORKERS: runtime41::BoundedSlots = runtime41::BoundedSlots::new(8);

#[cfg(feature = "hardware-accelerated")]
struct GpuPreparationWorker {
    slot: Option<runtime41::SlotPermit<'static>>,
    waiter: Thread,
}

#[cfg(feature = "hardware-accelerated")]
impl Drop for GpuPreparationWorker {
    fn drop(&mut self) {
        drop(self.slot.take());
        self.waiter.unpark();
    }
}

#[cfg(feature = "hardware-accelerated")]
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalFrameSource {
    Live,
    NewCapture,
    PreviousPresentation,
    ChromeOnly,
    PendingSnapshot { reuse_rows: bool },
    RetainedAfterWorkerFailure,
}

pub(crate) struct PreparedTerminalFrame {
    pub(crate) scene: session::PresentedTerminalScene,
    pub(crate) captured_selection: Option<Arc<terminal41::selection::CapturedSelection>>,
    source: TerminalFrameSource,
}

pub(crate) fn frame_chrome<'a>(
    interaction: &'a InteractionPresentation,
    tabs: &'a [renderer41::TabBarEntry<'a>],
    new_tab_text: smol_str::SmolStr,
    maximized: bool,
) -> FrameChrome<'a> {
    FrameChrome {
        tabs,
        new_tab_text,
        hovered_button: interaction.hovered_button,
        maximized,
        tab_menu: interaction
            .tab_context_menu
            .as_ref()
            .map(|menu| (menu.x, menu.hovered_item)),
        gutter_popup: interaction.gutter_popup.as_ref(),
        command_editor: interaction.command_editor.as_ref(),
    }
}

impl PreparedTerminalFrame {
    fn new(
        selection: Option<Arc<terminal41::selection::CapturedSelection>>,
        scene: session::PresentedTerminalScene,
        source: TerminalFrameSource,
    ) -> Self {
        let captured_selection =
            selection.filter(|selection| selection.matches_scene(&scene.snapshot));
        Self {
            scene,
            source,
            captured_selection,
        }
    }

    pub(crate) fn mode(&self) -> TerminalFrameMode {
        match self.source {
            TerminalFrameSource::Live => TerminalFrameMode::Live,
            TerminalFrameSource::PreviousPresentation
            | TerminalFrameSource::RetainedAfterWorkerFailure => TerminalFrameMode::Frozen {
                refresh_rows: false,
            },
            TerminalFrameSource::NewCapture | TerminalFrameSource::ChromeOnly => {
                TerminalFrameMode::Frozen { refresh_rows: true }
            }
            TerminalFrameSource::PendingSnapshot { reuse_rows } => TerminalFrameMode::Frozen {
                refresh_rows: !reuse_rows,
            },
        }
    }

    pub(crate) fn render_input(
        &self,
        tab_id: TabId,
    ) -> TerminalFrame<'_> {
        TerminalFrame {
            tab_id,
            snapshot: &self.scene.snapshot,
            images: &self.scene.images,
            mode: self.mode(),
            blink_sampled_at: self.scene.blink_sampled_at,
            selection: self.captured_selection.as_ref(),
        }
    }

    fn is_pending_snapshot(&self) -> bool {
        matches!(self.source, TerminalFrameSource::PendingSnapshot { .. })
    }

    /// After a successful paint, mark the launch complete once terminal rows
    /// have been presented.
    pub(crate) fn acknowledge_launch(
        &self,
        launch_presented: &mut bool,
    ) -> bool {
        if *launch_presented
            || self.is_pending_snapshot()
            || self.source == TerminalFrameSource::ChromeOnly
        {
            return false;
        }
        *launch_presented = true;
        true
    }

    pub(crate) fn filter_interaction(
        &self,
        interaction: &mut InteractionPresentation,
    ) {
        if self.is_pending_snapshot()
            || self.source == TerminalFrameSource::RetainedAfterWorkerFailure
        {
            // Terminal-local input belongs to the new rows and cursor. Window
            // controls and their dialogs can still update over the old scene.
            interaction.command_editor = None;
            interaction.overlays.image_hover_pointer = None;
            if interaction
                .overlays
                .preedit
                .as_ref()
                .is_some_and(|preedit| {
                    matches!(
                        preedit.field,
                        renderer41::PreeditField::Terminal | renderer41::PreeditField::Find
                    )
                })
            {
                interaction.overlays.preedit = None;
            }
        }
    }

    pub(crate) fn image_tooltips_possible(&self) -> bool {
        !self.is_pending_snapshot()
            && self.source != TerminalFrameSource::RetainedAfterWorkerFailure
            && self.scene.images.iter().any(|image| image.name.is_some())
    }

    pub(crate) fn commit_if_presented(
        &self,
        route: &session::SessionRoute,
        presented: bool,
    ) {
        if presented
            && matches!(
                self.source,
                TerminalFrameSource::Live
                    | TerminalFrameSource::NewCapture
                    | TerminalFrameSource::PreviousPresentation
            )
        {
            // A reused scene can still contain a freshly painted status row.
            if self.source == TerminalFrameSource::Live
                && let Some(published) = self.scene.snapshot.visuals.published_at
            {
                tracing::trace!(
                    target: "term41_freshness",
                    generation = self.scene.snapshot.generation,
                    age_us = published.elapsed().as_micros() as u64,
                    "snapshot presented"
                );
            }
            route.commit_presentation(self.scene.clone());
        }
    }
}

fn chrome_only_scene(incoming: &terminal41::TermSnapshot) -> session::PresentedTerminalScene {
    session::PresentedTerminalScene {
        snapshot: Arc::new(renderer41::frame_state::initial_synchronized_snapshot(
            incoming,
        )),
        images: Arc::new([]),
        blink_sampled_at: Instant::now(),
    }
}

pub(crate) fn prepare_pending_terminal_frame(
    incoming: &terminal41::TermSnapshot,
    route: &session::SessionRoute,
    worker_failed: bool,
) -> PreparedTerminalFrame {
    let (previous, selection) = route.presentation_snapshot();
    if worker_failed && let Some(scene) = previous {
        // A failed worker can never publish the resized rows. The last scene
        // is still safe to paint, including its images and frozen cursor.
        return PreparedTerminalFrame::new(
            selection,
            scene,
            TerminalFrameSource::RetainedAfterWorkerFailure,
        );
    }
    let reuse_rows = previous.is_some();
    let scene = previous.unwrap_or_else(|| {
        let mut scene = chrome_only_scene(incoming);
        let snapshot = Arc::make_mut(&mut scene.snapshot);
        snapshot.rows.clear();
        snapshot.status_line_row = None;
        snapshot.status_display = terminal41::StatusDisplayKind::None;
        snapshot.total_rows = snapshot.viewport_rows;
        snapshot.search_active = false;
        snapshot.search = None;
        scene
    });
    PreparedTerminalFrame::new(
        selection,
        scene,
        TerminalFrameSource::PendingSnapshot { reuse_rows },
    )
}

pub(crate) fn prepare_terminal_frame(
    incoming: &Arc<terminal41::TermSnapshot>,
    route: &session::SessionRoute,
    terminal: &Mutex<terminal41::Terminal>,
    worker_failed: bool,
    row_pitch: impl FnOnce(&terminal41::TermSnapshot) -> f32,
    script_status: Option<(&StatusText, u64)>,
) -> PreparedTerminalFrame {
    let (mut scene, source, selection) = if incoming.synchronized_update_active {
        let (previous, selection) = route.presentation_snapshot();
        let (scene, is_new) = session::scene_for_synchronized_update(incoming, previous);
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
            (scene, source, selection)
        } else {
            (
                chrome_only_scene(incoming),
                TerminalFrameSource::ChromeOnly,
                selection,
            )
        }
    } else {
        if incoming.visuals.resized() {
            return prepare_pending_terminal_frame(incoming, route, worker_failed);
        }
        let sampled_at = Instant::now();
        let pitch = std::cell::LazyCell::new(|| row_pitch(incoming));
        // Only resample animations or pitch-dependent clipping when the
        // producer still has this grid. Never wait for or mix in newer rows.
        let images = if incoming.visuals.needs_image_sample(|| *pitch)
            && let Some(terminal) = terminal.try_lock()
            && terminal.matches_render_snapshot(incoming)
        {
            terminal41::view::visible_image_sources_at_pitch(
                terminal.active(),
                terminal.viewport(),
                terminal.cell_height(),
                terminal.cell_width(),
                *pitch,
                terminal.kitty_images(),
                terminal.palette(),
                sampled_at,
            )
            .collect()
        } else {
            incoming.visuals.images.clone()
        };
        let mut snapshot = incoming.clone();
        if let Some(prompt) = &incoming.visuals.sticky_prompt {
            apply_sticky_prompt(Arc::make_mut(&mut snapshot), Some(prompt.as_ref().clone()));
        }
        (
            session::PresentedTerminalScene {
                snapshot,
                images,
                blink_sampled_at: sampled_at,
            },
            TerminalFrameSource::Live,
            route.captured_selection(),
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
    PreparedTerminalFrame::new(selection, scene, source)
}

#[cfg(all(test, unix))]
#[test]
fn synchronized_status_refresh_preserves_host_text_and_does_not_repeat_script_text() {
    use terminal41::StatusDisplayKind;

    let (tab, _endpoint, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let mut processor = TerminalProcessor::new();
    let mut publish = |bytes: &[u8], cols| {
        let mut terminal = tab.terminal.lock();
        terminal.resize(cols, 24);
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let script = StatusText::Append("SCRIPT".to_owned());
    let prepare = |incoming: &Arc<terminal41::TermSnapshot>| {
        prepare_terminal_frame(
            incoming,
            &tab.route,
            &tab.terminal,
            false,
            |_| 16.0,
            Some((&script, 1)),
        )
    };
    let status_text = |frame: &PreparedTerminalFrame| {
        let snapshot = &frame.scene.snapshot;
        snapshot
            .rows
            .iter()
            .find(|row| Some(row.screen_row) == snapshot.status_line_row)
            .unwrap()
            .cells
            .concat()
    };

    let frozen = prepare(&publish(b"\x1b[1$~\x1b[?2026h", 80));
    let original_status = status_text(&frozen);
    assert_eq!(original_status.matches("SCRIPT").count(), 1);
    frozen.commit_if_presented(&tab.route, true);

    let resized = prepare(&publish(b"", 100));
    assert!(resized.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(status_text(&resized), original_status);

    let host_writable = prepare(&publish(b"\x1b[2$~\x1b[1$}host status\x1b[0$}", 80));
    assert!(host_writable.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(
        host_writable.scene.snapshot.status_display,
        StatusDisplayKind::HostWritable
    );
    assert_eq!(status_text(&host_writable).trim_end(), "host status");
    host_writable.commit_if_presented(&tab.route, true);

    let failed = prepare(&publish(b"\x1b[1$}\rfailed draw\x1b[0$}", 80));
    assert_eq!(status_text(&failed).trim_end(), "failed draw");
    failed.commit_if_presented(&tab.route, false);

    let resized = prepare(&publish(b"", 100));
    assert!(resized.source == TerminalFrameSource::PreviousPresentation);
    assert_eq!(
        resized.scene.snapshot.status_display,
        StatusDisplayKind::HostWritable
    );
    assert_eq!(status_text(&resized).trim_end(), "host status");
}

#[cfg(all(test, unix))]
#[test]
fn newer_parser_output_cannot_starve_published_rows_or_mix_image_generations() {
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(TabId(1), "exec cat");
    let mut processor = terminal41::TerminalProcessor::new();
    let mut publish = |bytes: &[u8]| {
        let mut terminal = tab.terminal.lock();
        processor.process_bytes(&mut terminal, bytes);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.read().clone()
    };
    let prepare = |snapshot| {
        prepare_terminal_frame(snapshot, &tab.route, &tab.terminal, false, |_| 15.5, None)
    };
    let initial = publish(b"first\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
    let painted = prepare(&initial);
    assert_eq!(painted.scene.images.len(), 1);
    painted.commit_if_presented(&tab.route, true);

    let next = publish(b" second");
    publish(b"\x1b[2Jthird");
    let busy = tab.terminal.lock();
    let frame = prepare(&next);
    drop(busy);
    assert!(!frame.mode().is_frozen());
    assert!(Arc::ptr_eq(&frame.scene.snapshot, &next));
    assert!(
        frame.scene.snapshot.rows[0]
            .cells
            .concat()
            .contains("second")
    );
    assert_eq!(frame.scene.images.len(), 1);
    assert_eq!(frame.scene.images[0].id, painted.scene.images[0].id);
    frame.commit_if_presented(&tab.route, true);
    assert!(Arc::ptr_eq(
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
        &next
    ));

    let latest = publish(b"");
    let resumed = prepare(&latest);
    assert!(!resumed.mode().is_frozen());
    assert!(resumed.scene.images.is_empty());
    resumed.commit_if_presented(&tab.route, true);
    assert!(Arc::ptr_eq(
        &tab.route.presented_scene().as_ref().unwrap().snapshot,
        &latest,
    ));
}

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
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

// ---------------------------------------------------------------------------
// PTY processing runs on a separate thread. Each byte chunk is parsed and
// applied under the terminal lock; effects are delivered after releasing it.
// ---------------------------------------------------------------------------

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
            #[cfg(feature = "hardware-accelerated")]
            pending_tab: None,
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
            requested_render_settings: RenderRestartSettings::from_config(&config),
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
            tab_spark_visible: false,
            #[cfg(feature = "hardware-accelerated")]
            last_visible_images: Arc::new([]),
            window_size: (0, 0),
            window_resize_epoch: 0,
            initial_font_pitch: None,
            window: None,
            render_thread_handle,
            #[cfg(feature = "hardware-accelerated")]
            ime_cursor_area: None,
            wallpaper_paste: None,
            pasted_background_generation: None,
            tab_launches: Default::default(),
            input_state,
            should_exit: false,
            close: close::WindowClose::default(),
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
        background: Option<startup_background::StartupBackground>,
        fit_initial_fonts: bool,
    ) -> Result<(), &'static str> {
        self.window = Some(window.clone());
        // Apply DPI scale factor: honour the config override if set,
        // otherwise use the monitor's native scale.
        let scale = self
            .config
            .dpi_scale
            .unwrap_or_else(|| window.scale_factor() as f32);
        self.font_system.set_scale_factor(scale);
        self.initial_font_pitch = fit_initial_fonts.then_some((
            self.font_system.cell_width(),
            self.font_system.cell_height(),
        ));
        self.sync_input_state();

        let initial_size = window.inner_size();
        self.window_size = (initial_size.width, initial_size.height);
        self.font_system
            .wake_when_fonts_ready(std::thread::current());
        self.handle_resize();

        cfg_if::cfg_if! {
            if #[cfg(feature = "hardware-accelerated")] {
                self.run_hardware_loop(window, display, startup_release_rx, start_time, app_started, background)
            } else {
                let _ = (display, start_time, app_started, background);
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
            self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
            self.run_software_frames();
            return Ok(());
        };

        prepared.subscribe_device_loss(self.render_thread_handle.thread_handle());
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
                    drop(background);
                    self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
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
            .send_event(WindowMessage::ReleaseStartupSurface { reply });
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
        self.renderer = Some(renderer);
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
                        .renderer
                        .as_ref()
                        .is_some_and(Renderer::presentation_ready)
                        && (!self.tabs.is_empty() || self.can_present_empty_window()))
                {
                    wait = Some(Duration::ZERO);
                }
                self.wait_for_work(wait);
                if self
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
                && self.pending_tab.is_none()
                && !self.config_reload.is_pending()
                && !self.tab_launches.has_pending();
            self.pending_tab = None;
            if let Some(renderer) = &mut self.renderer {
                renderer.discard_pending_frame();
            }

            if !self.session_tick() {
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
                        && self.last_rendered_tab_id == Some(self.active_tab_id)
                        && !self.terminal_area_suspended
                        && !self.tab_spark_visible
                        && !self.render_thread_handle.redraw_requested()
                        && let Some(renderer) = self.renderer.as_mut()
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
    #[cfg(feature = "hardware-accelerated")]
    fn wait_for_redraw(
        &mut self,
        ready: &Arc<AtomicBool>,
    ) -> bool {
        ready.store(false, Ordering::Relaxed);
        self.proxy
            .send_event(WindowMessage::RequestHardwareRedraw(ready.clone()));
        loop {
            if !self.session_tick() {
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
            self.wait_for_work(None);
        }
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
        let (path, generation) = effective_background(&self.config).into_path_and_generation();
        self.update_background(path, false);
        self.pasted_background_generation = generation;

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
        if !self.session_tick() {
            return false;
        }

        self.sync_loaded_font_metrics();
        if let Some(active_idx) = self
            .tabs
            .iter()
            .position(|tab| tab.id == self.active_tab_id)
        {
            let snapshot = self.tabs[active_idx].snapshot_output.lock().read().clone();
            let script = self.sync_active_tab_script(active_idx, &snapshot);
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
        for tab in &startup_tabs {
            // The renderer now wakes for snapshots and requests redraws while
            // the software surface is still presenting.
            tab.route.set_startup_redraw(None);
        }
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
        self.sync_snapshot_visibility();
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
                TabTransfer::Detach(id) => {
                    if self.close.recordings_pending() {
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
                    let Some(mut attached) = tab.attach() else {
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
                    let grid_size = self.current_window_grid_size();
                    if self.active_tab_id != id || grid_size.is_none() {
                        // Background tabs keep their grid until selected, but
                        // the terminal and PTY need the destination cell size.
                        update_terminal_cell_dimensions(attached, &self.font_system);
                    }
                    self.sync_active_tab_grid(grid_size);
                    self.proxy
                        .send_lifecycle_event(WindowLifecycleEvent::TabAttached {
                            id,
                            activated_at,
                        });
                }
                TabTransfer::FinishDetach => {
                    self.pending_departures -= 1;
                    self.exit_if_no_tabs_or_launches();
                }
                TabTransfer::Close(id) => {
                    if let Some(idx) = self.tabs.iter().position(|tab| tab.id == id) {
                        self.close_tab(idx);
                    }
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

    fn sync_loaded_font_metrics(&mut self) -> bool {
        let generation = self.font_system.font_generation();
        let changed = self.font_system.sync_loaded_fonts();
        let cell_width = self.font_system.cell_width();
        let cell_height = self.font_system.cell_height();
        // A cached set can change the pitch before discovery finishes. Compare
        // the final pitch to the one used to size the window.
        if !self.font_system.font_discovery_pending()
            && let Some(initial_pitch) = self.initial_font_pitch.take()
            && initial_pitch != (cell_width, cell_height)
        {
            self.proxy.send_event(WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter: self.config.gutter,
            });
        }
        if !changed {
            return false;
        }
        if generation == self.font_system.font_generation() {
            // Fallback only changes text choices. The software presenter
            // installs the shared results on its next redraw.
            for tab in &self.tabs {
                tab.terminal.lock().set_grapheme_fonts(&self.font_system);
            }
            return true;
        }
        self.reset_glyph_atlas();
        self.sync_tab_font_dimensions();
        self.sync_software_layout();
        true
    }

    #[cfg(feature = "hardware-accelerated")]
    fn next_render_wait(
        &self,
        last_frame_duration: Duration,
    ) -> Option<Duration> {
        if self.tabs.is_empty() && !self.can_present_empty_window() {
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
        let (suspended, spark, images) = match &self.pending_tab {
            Some(tab) => (
                tab.frame.mode().is_frozen(),
                renderer.pending_tab_spark_animates(),
                &tab.frame.scene.images,
            ),
            None => (
                self.terminal_area_suspended,
                self.tab_spark_visible,
                &self.last_visible_images,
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
                self.enqueue_tab_launch(launch, *focus_request);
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
            RenderEvent::ReorderTab {
                tab_id,
                destination,
            } => {
                if reorder_tab(&mut self.tabs, |tab| tab.id, *tab_id, *destination) {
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
            RenderEvent::CancelWindowClose => self.cancel_window_close(),
            RenderEvent::RestoreConfiguredBackground(generation) => {
                self.restore_configured_background(*generation);
            }
            RenderEvent::CloseTab(tab_id) => self.request_close_tab(*tab_id),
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
            Action::CloseWindow if !self.close.quit_pending() => self.request_close_window(None),
            Action::CloseWindow => {}
            Action::PasteAsBackground => {
                self.handle_paste_as_background(std::thread::Builder::spawn);
            }
            Action::ClearPastedBackground => {
                self.finish_clear_pasted_background(clear_pasted_backgrounds());
            }
            // Render-owned but without a handler yet.
            unhandled => report_unhandled_action(unhandled, ActionOwner::Render),
        }
    }

    // -- Background-image actions ------------------------------------------

    fn handle_paste_as_background(
        &mut self,
        spawn: impl FnOnce(
            std::thread::Builder,
            Box<dyn FnOnce() + Send>,
        ) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) {
        if self.wallpaper_paste.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let (release_staging, staging_released) = mpsc::channel();
        let render_thread = self.render_thread_handle.clone();
        let generation = begin_wallpaper_paste();
        let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_canceled = canceled.clone();
        let worker = spawn(
            std::thread::Builder::new().name("wallpaper-paste".into()),
            Box::new(move || {
                let result = read_wallpaper_paste(generation, &worker_canceled);
                let staging = result
                    .as_ref()
                    .ok()
                    .map(|paste| paste.file.retain_staging());
                let _ = sender.send(result);
                render_thread.notify();
                if let Some(staging) = staging {
                    let _ = staging_released.recv();
                    drop(staging);
                }
            }),
        );
        match worker {
            Ok(_) => {
                self.wallpaper_paste = Some(WallpaperPasteWorker {
                    result: Some(receiver),
                    canceled,
                    _release_staging: release_staging,
                });
            }
            Err(error) => {
                warn!("paste-as-background: could not start wallpaper worker: {error}");
                self.fire_ui_bell();
            }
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
        let generation = file.generation();
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            return renderer.commit_background(
                file.destination().to_path_buf(),
                self.config.background_opacity,
                playback.clone(),
                first,
                || {
                    let saved = file.save(&playback)?.is_some();
                    if saved {
                        self.pasted_background_generation = Some(generation);
                    }
                    Ok(saved)
                },
            );
        }
        if let Some(path) = file.save(&playback)? {
            self.pasted_background_generation = Some(generation);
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
        self.proxy.pasted_background_cleared(generation);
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
        self.sync_active_tab_grid(self.current_window_grid_size());
    }

    fn sync_active_tab_grid(
        &mut self,
        grid_size: Option<(u32, u32)>,
    ) {
        if let Some((cols, rows)) = grid_size {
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
            self.exit_if_no_tabs_or_launches();
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab_id) {
            let new_idx = fallback_idx.min(self.tabs.len() - 1);
            self.active_tab_id = self.tabs[new_idx].id;
        }
        self.recalculate_grid_size();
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
            self.apply_config(config());
        } else {
            if reloads.contains(ConfigReloads::SCRIPTS) {
                self.reload_scripts();
            }
            if reloads.contains(ConfigReloads::CATALOGS) {
                self.apply_completion_catalog(config41::command_completions());
            }
        }
    }

    fn reload_scripts(&mut self) {
        self.scripts.reload(
            config41::scripts_dir_path(),
            &self.config.script_permissions,
            self.render_thread_handle.clone(),
        );
        self.last_script_status_text = None;
        self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
        #[cfg(feature = "hardware-accelerated")]
        {
            self.last_rendered_tab_id = None;
        }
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
            input.command_editor_config.command_completions = completions;
            input.invalidate_command_editor_completion_views();
        }
        self.proxy
            .send_event(WindowMessage::CommandEditorConfigChanged);
    }

    fn apply_config(
        &mut self,
        cfg: Config,
    ) {
        for tab in &mut self.tabs {
            grid::apply_tab_settings(tab, &cfg);
        }
        self.config.bell = cfg.bell;
        self.config.scrollback_lines = cfg.scrollback_lines;
        self.config.status_line = cfg.status_line;
        self.config.cursor_style = cfg.cursor_style;
        self.config.palette = cfg.palette.clone();
        self.config.feature_permissions = cfg.feature_permissions.clone();
        self.config.limits = cfg.limits;
        self.config.script_permissions = cfg.script_permissions;
        self.reload_scripts();
        self.config.compatibility = cfg.compatibility;
        self.config.shell_integration = cfg.shell_integration;
        self.config.keybindings = cfg.keybindings;
        let editor_sync = if self.config.command_editor.enabled != cfg.command_editor.enabled {
            CommandEditorConfigSync::ApplyConfiguredEnabled
        } else {
            CommandEditorConfigSync::PreserveRuntimeEnabled
        };
        let editor_changed = self.config.command_editor != cfg.command_editor;
        self.config.command_editor = cfg.command_editor;
        self.sync_input_state_with_editor_config(editor_sync);
        if editor_changed {
            self.proxy
                .send_event(WindowMessage::CommandEditorConfigChanged);
        }

        let gutter_changed = cfg.gutter != self.config.gutter;
        if gutter_changed {
            self.config.gutter = cfg.gutter;
            if !cfg.gutter {
                let popup = self.input_state.lock().gutter_popup.take();
                if let Some(popup) = popup
                    && let Some(tab) = self.tabs.iter().find(|tab| tab.id == popup.tab_id)
                {
                    tab.terminal.lock().clear_selection();
                    tab.terminal_thread.wake.notify_one();
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_gutter_enabled(cfg.gutter);
            }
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
        let font_layout_changed = fonts_changed || size_changed || ss_changed;
        let new_tab_text_changed = cfg.new_tab_text != self.config.new_tab_text;
        // Resize once with both changes: a narrower intermediate grid can
        // reflow and evict scrollback even if the final grid is wider.
        if font_layout_changed {
            self.initial_font_pitch = None;
            self.font_system
                .reload(cfg.fonts.clone(), cfg.font_size, cfg.font_supersampling);
            self.reset_glyph_atlas();
            self.config.fonts = cfg.fonts.clone();
            self.config.font_size = cfg.font_size;
            self.config.font_supersampling = cfg.font_supersampling;
            self.sync_tab_font_dimensions();
        } else if gutter_changed {
            self.recalculate_grid_size();
        }
        if new_tab_text_changed {
            self.config.new_tab_text = cfg.new_tab_text;
        }
        self.sync_software_layout();
        // GPU preparation pumps reloads before creating the renderer. Keep
        // using the settings captured when the native window was created.
        let requested = &mut self.requested_render_settings;
        if (cfg.opacity - requested.opacity).abs() > f32::EPSILON {
            warn!(
                "config: opacity changed ({} to {}); restart to apply",
                requested.opacity, cfg.opacity
            );
            requested.opacity = cfg.opacity;
        }
        if requested.power_preference != cfg.power_preference {
            warn!(
                "config: power_preference changed ({:?} to {:?}); restart to apply",
                requested.power_preference, cfg.power_preference
            );
            requested.power_preference = cfg.power_preference;
        }
        if requested.vsync != cfg.vsync {
            warn!(
                "config: vsync changed ({:?} to {:?}); restart to apply",
                requested.vsync, cfg.vsync
            );
            requested.vsync = cfg.vsync;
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
            let (path, generation) = effective_background(&self.config).into_path_and_generation();
            let replace = generation.is_some() && generation != self.pasted_background_generation;
            self.update_background(path, replace);
            self.pasted_background_generation = generation;
        }
    }

    // -- Per-frame rendering ------------------------------------------------

    #[cfg(feature = "hardware-accelerated")]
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
            || self.config_reload.is_pending()
            || self.tab_launch_wait() == Some(Duration::ZERO)
            || self.next_render_wait(elapsed) == Some(Duration::ZERO)
        {
            return None;
        }
        Some(renderer.presentation_ready())
    }

    #[cfg(feature = "hardware-accelerated")]
    fn finish_pending_frame(&mut self) {
        let _span = tracing::trace_span!(target: "term41_render", "present_pending").entered();
        let tab = self.pending_tab.take();
        if let Some(presented) = self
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

    #[cfg(feature = "hardware-accelerated")]
    fn can_present_empty_window(&self) -> bool {
        // A software frame may have been shown before the GPU took over.
        self.launch_presented || self.input_state.lock().last_presented_tab.is_some()
    }

    #[cfg(feature = "hardware-accelerated")]
    fn render_empty_window(&mut self) -> Option<Duration> {
        let renderer = self.renderer.as_mut()?;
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
            self.last_rendered_tab_id = None;
        }
        Some(background)
    }

    #[cfg(feature = "hardware-accelerated")]
    fn record_empty_presentation(&mut self) {
        self.terminal_area_suspended = false;
        self.last_rendered_tab_id = None;
        self.last_visible_images = Arc::new([]);
        self.tab_spark_visible = false;
        self.ime_cursor_area = None;
        let mut state = self.input_state.lock();
        state.last_presented_tab = None;
        state.presented_tab_bar = None;
        state.image_tooltips_possible = false;
    }

    #[cfg(feature = "hardware-accelerated")]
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
        let script_output = self.sync_active_tab_script(active_idx, &snapshots[active_idx]);
        let renderer = self.renderer.as_mut()?;
        let tab = &self.tabs[active_idx];

        let tab_bar = TabBarPresentation::capture(&self.input_state.lock());
        let (tab_slots, tab_infos) = tab_bar.entries(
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

        // Check for a newer publication after preparing chrome, without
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
            |snap| renderer.terminal_row_pitch(&self.font_system, !tab_infos.is_empty(), snap),
            script_output
                .status_text
                .as_ref()
                .map(|status| (status, self.script_status_generation)),
        );
        let image_tooltips_possible = frame.image_tooltips_possible();
        let mut interaction = {
            let mut state = self.input_state.lock();
            // A pointer move after this capture must wake the renderer even
            // before the first frame with a named image reaches the screen.
            state.image_tooltips_possible |= image_tooltips_possible;
            InteractionPresentation::capture(&state, Some(active_tab_id))
        };
        frame.filter_interaction(&mut interaction);
        drop(prepare);
        let (acquired, background) = acquire_with_background(renderer)?;

        if !frame.mode().is_frozen() {
            frame.scene.blink_sampled_at = Instant::now();
        }
        let overlays = std::mem::take(&mut interaction.overlays);
        let chrome = frame_chrome(
            &interaction,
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
            self.last_rendered_tab_id = None;
            if renderer.has_pending_frame() {
                self.pending_tab = Some(presentation);
            }
        }
        Some(background)
    }

    #[cfg(feature = "hardware-accelerated")]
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
        self.tab_spark_visible = presented.tab_spark_animates;
        self.terminal_area_suspended = frame.mode().is_frozen();
        self.last_rendered_tab_id = Some(active_tab_id);
        self.input_state.lock().record_terminal_presentation(
            active_tab_id,
            tab_bar,
            image_tooltips_possible,
        );
        if frame.acknowledge_launch(&mut self.launch_presented) {
            tracing::debug!("Presented first GPU frame");
            self.proxy
                .send_lifecycle_event(WindowLifecycleEvent::LaunchPresented);
        }
        self.last_visible_images = frame.scene.images;
        self.update_ime_cursor_area(presented.frame.ime_anchor);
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
        active_idx: usize,
        published_title: Option<&str>,
        script_output: &ScriptOutput,
    ) {
        use pty_pipe41::PtyOutputEnd;
        use terminal41::TerminalOutputEnd;

        let tab = &self.tabs[active_idx];
        let position = (self.tabs.len() > 1).then_some((active_idx + 1, self.tabs.len()));
        let exit_status = (tab.route.retain_on_exit && tab.route.exited.load(Ordering::Acquire))
            .then(|| {
                tab.route
                    .exit_status
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "status unavailable".into())
            });
        // The worker can also fail after output ends while handling host
        // changes.
        let output_end = if tab.terminal_thread.has_failed() {
            Some(TerminalOutputEnd::WorkerFailed)
        } else {
            tab.route.output_end.get().copied()
        };
        let status = match output_end {
            Some(TerminalOutputEnd::WorkerFailed) => Some("Terminal worker failed".to_owned()),
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed)) => {
                Some("Terminal output failed; input disabled".to_owned())
            }
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout)) => {
                Some("PTY output did not close; final output may be incomplete".to_owned())
            }
            Some(TerminalOutputEnd::Pty(PtyOutputEnd::Eof) | TerminalOutputEnd::Closed) | None => {
                exit_status.map(|status| format!("Command exited: {status}"))
            }
        };
        let base = script_output.title.as_deref().or(published_title);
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

    fn sync_active_tab_script(
        &mut self,
        active_idx: usize,
        snapshot: &terminal41::TermSnapshot,
    ) -> ScriptOutput {
        let output = if self.scripts.is_empty() {
            ScriptOutput::default()
        } else {
            self.scripts.update(self.script_input(active_idx, snapshot))
        };
        self.sync_window_title(active_idx, snapshot.current_title.as_deref(), &output);
        self.update_script_status(&output);
        output
    }

    fn script_input(
        &self,
        active_idx: usize,
        snapshot: &terminal41::TermSnapshot,
    ) -> ScriptInput {
        ScriptInput {
            tab_id: self.tabs[active_idx].id.0,
            tab_title: snapshot.current_title.clone(),
            cwd: snapshot
                .current_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            tab_count: self.tabs.len(),
            active_tab_index: active_idx + 1,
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
        self.sync_snapshot_visibility();
        self.sync_input_state_with_editor_config(CommandEditorConfigSync::PreserveRuntimeEnabled);
    }

    fn sync_snapshot_visibility(&self) {
        for tab in &self.tabs {
            tab.route
                .set_snapshot_foreground(tab.id == self.active_tab_id, &tab.snapshot_output);
        }
    }

    fn sync_input_state_with_editor_config(
        &mut self,
        editor_sync: CommandEditorConfigSync,
    ) {
        let mut input_state = self.input_state.lock();
        input_state.keybindings = self.config.keybindings.clone();
        let new_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            editor_sync,
        );
        let editor_changed = input_state.command_editor_config != new_config;
        input_state.command_editor_config = new_config;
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
        if !input_state
            .tab_order
            .iter()
            .copied()
            .eq(self.tabs.iter().map(|tab| tab.id))
            || cell_changed
        {
            input_state.hovered_tab_bar_button = None;
        }
        if cell_changed
            || input_state.gutter_width != gutter_width
            || (self.startup_complete && (input_state.tab_count == 0) != self.tabs.is_empty())
        {
            input_state.invalidate_consent_presentations();
        }
        if self.startup_complete {
            input_state.tab_count = self.tabs.len();
            input_state.tab_order = self.tabs.iter().map(|tab| tab.id).collect();
        }
        input_state.cell_width = cell_width;
        input_state.cell_height = cell_height;
        input_state.gutter_width = gutter_width;
    }

    fn sync_tab_font_dimensions(&mut self) {
        let grid_size = self.current_window_grid_size();
        for tab in &self.tabs {
            if grid_size.is_some() && tab.id == self.active_tab_id {
                continue;
            }
            update_terminal_cell_dimensions(tab, &self.font_system);
        }
        self.sync_active_tab_grid(grid_size);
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

    fn has_uncommitted_attachment(
        &self,
        id: TabId,
    ) -> bool {
        self.uncommitted_attachments
            .get(&id)
            .is_some_and(|slot| slot.strong_count() != 0)
    }

    fn return_unpresented_tab(
        &mut self,
        id: TabId,
    ) {
        if let Some(slot) = self
            .uncommitted_attachments
            .remove(&id)
            .and_then(|slot| slot.upgrade())
            && let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
        {
            let tab = self.take_tab(index, false);
            slot.return_from_renderer(tab);
            self.sync_after_tabs_removed(index);
        }
        self.proxy
            .send_lifecycle_event(WindowLifecycleEvent::TabReturned(id));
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
        tab.route
            .set_snapshot_foreground(true, &tab.snapshot_output);
        self.scripts.forget_tab(tab.id.0);
        if close_endpoint {
            self.proxy
                .send_event(WindowMessage::RemoveInputEndpoint(tab.id));
        }
        tab
    }
}

#[cfg(feature = "hardware-accelerated")]
fn empty_window_snapshot(config: &Config) -> terminal41::TermSnapshot {
    terminal41::TermSnapshot {
        visuals: Default::default(),
        generation: 0,
        rows: Vec::new(),
        total_rows: 0,
        viewport_rows: 0,
        viewport_cols: 0,
        viewport_offset: 0,
        status_line_row: None,
        status_display: terminal41::StatusDisplayKind::None,
        drcs_glyphs: Default::default(),
        drcs_generation: 0,
        dec_color: terminal41::dec_color_state_from_palette(&config.palette).into(),
        palette: config.palette.clone().into(),
        runtime_colors: Default::default(),
        search_active: false,
        search: None,
        cursor: None,
        input_caret: None,
        cursor_style: config.cursor_style,
        screen_reverse: false,
        on_alt_screen: false,
        command_editor_hidden: true,
        mouse_tracking: terminal41::MouseTracking::Off,
        synchronized_update_active: false,
        synchronized_scene: None,
        current_title: None,
        current_directory: None,
        activity: None,
        // The last terminal may still own the row cache under active_tab_id.
        reset_cached_rows: true,
    }
}

impl Drop for RenderHost {
    fn drop(&mut self) {
        // The attachment decides whether the app still needs the tab back.
        for (id, slot) in self.uncommitted_attachments.drain() {
            if let Some(slot) = slot.upgrade()
                && let Some(index) = self.tabs.iter().position(|tab| tab.id == id)
            {
                let tab = self.tabs.remove(index);
                tab.route
                    .set_snapshot_foreground(true, &tab.snapshot_output);
                slot.return_from_renderer(tab);
            }
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn startup_snapshot_redraws_switch_to_the_renderer_at_tab_handoff() {
    let (mut host, messages) = headless_host();
    let id = TabId(1);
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
        Ok(AppEvent::Window(_, WindowMessage::RequestStartupRedraw))
    ));
    host.input.endpoints.insert(id, endpoint);

    #[cfg(feature = "hardware-accelerated")]
    {
        let (release, tabs) = mpsc::sync_channel(1);
        assert!(release.send(vec![tab]).is_ok());
        assert_eq!(renderer.prepare_gpu::<()>(&tabs, || None), None);
        assert!(!renderer.should_exit);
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
        AppEvent::Window(_, WindowMessage::RequestStartupRedraw)
    )));
}

#[cfg(all(test, unix))]
#[test]
fn background_snapshots_wake_for_tab_header_changes_and_resume_on_activation() {
    use term41::Redraw;
    use terminal41::publish_terminal_snapshot;
    use terminal41::terminal_snapshot_buffer;

    let (mut host, _) = crate::window_host::headless_host();
    let [first, second] = [TabId(1), TabId(2)];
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

    renderer.activate_tab_idx(1);
    {
        let mut snapshot = output.lock();
        let snapshot = snapshot.read();
        assert_eq!(snapshot.current_title.as_deref(), Some("Build"));
        assert_eq!(snapshot.rows[0].cells[0], "b");
        assert_eq!(snapshot.rows[0].cells[11], "o");
    }
    assert_eq!(publish(b" now active"), Redraw::Snapshot);

    renderer.activate_tab_idx(0);
    assert_eq!(publish(b" after switching away"), Redraw::None);

    let detached = renderer.take_tab(1, false);
    let target_wake = Arc::new(term41::RenderWake::default());
    route.view.lock().renderer = target_wake.clone();
    assert_eq!(publish(b" during transfer"), Redraw::None);
    assert_eq!(target_wake.take_request(), Redraw::Snapshot);
    assert_eq!(detached.id, second);
}

#[cfg(feature = "hardware-accelerated")]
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

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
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
                .handle_message(WindowMessage::ReleaseStartupSurface { reply })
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

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
#[test]
fn software_startup_closes_with_consent_and_recording_while_gpu_is_blocked() {
    use std::io::Write;

    use winit::event::WindowEvent;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::output_recording::PreparedRecording;
    use crate::window_host::Confirmation;
    use crate::window_host::RecordingPopupState;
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
    assert!(result.end.is_complete());
    crate::window_host::settle_close_recording(&mut window, &result);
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
        ..reloaded.clone()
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
        TabId(1),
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
                AppEvent::Window(_, WindowMessage::SoftwareLayout { gutter, .. })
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
    assert_eq!(renderer.config.gutter, reloaded.gutter);
    assert_eq!(
        (
            renderer.config.opacity,
            renderer.config.power_preference,
            renderer.config.vsync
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
        TabId(1),
        None,
    );

    drop(events);
    release_tabs.send(Vec::new()).unwrap();
    let prepared = renderer.prepare_gpu(&startup_tabs, move || {
        blocked_gpu.recv_timeout(Duration::from_secs(5)).ok()
    });

    assert_eq!(prepared, None);
    assert!(renderer.should_exit);
    assert!(reload.is_pending());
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
#[derive(Debug, PartialEq, Eq)]
enum PendingFrameAction {
    Wait,
    Present,
    Rebuild,
}

#[cfg(feature = "hardware-accelerated")]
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

#[cfg(all(test, feature = "hardware-accelerated"))]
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
pub(crate) mod test_support {
    use super::*;
    use crate::window_host::InputEndpoint;
    use crate::window_host::WindowHost;

    pub(crate) fn connect_renderer(
        window: &mut WindowHost,
        first_tab: TabId,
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
        renderer.apply_config(config);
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
        id: TabId,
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
            window_sync_epoch: 0,
            startup_grid: None,
            terminal_thread,
        }
    }

    /// Spawn the child without a terminal worker so the test can read PTY
    /// output.
    pub(crate) fn test_tab_pty(
        id: TabId,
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
fn wallpaper_paste_reports_worker_spawn_failure() {
    let (mut window, messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, TabId(1));

    renderer.handle_paste_as_background(|_, _| Err(std::io::Error::other("spawn failed")));

    assert!(renderer.wallpaper_paste.is_none());
    assert!(
        messages
            .try_iter()
            .any(|event| matches!(event, AppEvent::Window(_, WindowMessage::SoftwareBell)))
    );
}

#[cfg(all(test, unix))]
#[test]
fn clearing_pasted_background_releases_the_pending_paste_slot() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, TabId(1));
    let (result, receiver) = mpsc::sync_channel(1);
    let (release_staging, staging_released) = mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    renderer.wallpaper_paste = Some(WallpaperPasteWorker {
        result: Some(receiver),
        canceled: canceled.clone(),
        _release_staging: release_staging,
    });

    renderer.finish_clear_pasted_background(Ok(1));

    assert!(renderer.wallpaper_paste.is_none());
    assert!(canceled.load(Ordering::Acquire));
    assert!(matches!(
        staging_released.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert!(
        result
            .send(Err(std::io::ErrorKind::Interrupted.into()))
            .is_err()
    );
}

#[cfg(all(test, unix))]
#[test]
fn delayed_clear_leaves_a_newer_committed_wallpaper_in_place() {
    let (mut window, messages) = crate::window_host::headless_host();
    let mut renderer = test_support::connect_renderer(&mut window, TabId(1));
    renderer.finish_clear_pasted_background(Ok(1));
    let clear_generation = messages
        .try_iter()
        .find_map(|event| match event {
            AppEvent::PastedBackgroundCleared(generation) => Some(generation),
            _ => None,
        })
        .expect("clear broadcast");
    renderer.pasted_background_generation = Some(2);

    renderer.handle_render_event(&RenderEvent::RestoreConfiguredBackground(clear_generation));

    assert!(!messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(_, WindowMessage::SoftwareBackground { .. })
    )));

    renderer.handle_render_event(&RenderEvent::RestoreConfiguredBackground(3));

    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(_, WindowMessage::SoftwareBackground { .. })
    )));
}

#[cfg(all(test, unix))]
#[test]
fn tab_reorder_resolves_the_drop_destination_after_an_exit() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let [exiting, dragged, middle, anchor, tail] =
        [TabId(1), TabId(2), TabId(3), TabId(4), TabId(5)];
    let mut renderer = test_support::connect_renderer(&mut window, dragged);
    let tabs = [exiting, dragged, middle, anchor, tail]
        .into_iter()
        .map(|id| test_support::test_tab_pty(id, "exec cat").0)
        .collect();
    renderer.accept_startup_tabs(tabs);

    window.reorder_dropped_tab(dragged, Some(anchor));
    renderer.close_tab(0);
    renderer.drain_render_events();
    assert_eq!(
        window.render.input_state.lock().tab_order,
        [middle, dragged, anchor, tail]
    );

    window.reorder_dropped_tab(tail, Some(anchor));
    renderer.close_tab(2);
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
    let mut renderer = test_support::connect_renderer(&mut window, TabId(1));
    renderer.config_reload.queue(ConfigChange::SETTINGS);
    drop(window);

    assert!(!renderer.session_tick());
    assert!(renderer.should_exit);
    assert!(renderer.config_reload.is_pending());
}

#[cfg(all(test, unix))]
#[test]
fn completion_catalog_update_preserves_script_status() {
    let (mut window, messages) = headless_host();
    let mut renderer = connect_renderer(&mut window, TabId(1));
    let status = StatusText::Replace("script status".into());
    renderer.last_script_status_text = Some(status.clone());
    renderer.script_status_generation = 7;
    let runtime_enabled = !renderer.config.command_editor.enabled;
    renderer.input_state.lock().command_editor_config.enabled = runtime_enabled;
    let completions = Arc::from([config41::CommandCompletionConfig {
        command: "example".into(),
        subcommands: Vec::new(),
    }]);
    renderer.apply_completion_catalog(completions);

    assert_eq!(renderer.last_script_status_text, Some(status));
    assert_eq!(renderer.script_status_generation, 7);
    assert_eq!(
        renderer.config.command_editor.command_completions[0].command,
        "example"
    );
    let input = renderer.input_state.lock();
    assert_eq!(input.command_editor_config.enabled, runtime_enabled);
    assert_eq!(
        input.command_editor_config.command_completions[0].command,
        "example"
    );
    assert!(messages.try_iter().any(|event| matches!(
        event,
        AppEvent::Window(_, WindowMessage::CommandEditorConfigChanged)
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
            TabId(1),
            None,
        );
        let ready = Arc::new(AtomicBool::new(false));
        done.send(renderer.wait_for_redraw(&ready)).unwrap();
    });
    let timeout = Duration::from_secs(5);
    let AppEvent::Window(_, request @ WindowMessage::RequestHardwareRedraw(_)) =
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
    let mut renderer = connect_renderer(&mut window, TabId(1));
    drop(window);
    let ready = Arc::new(AtomicBool::new(false));
    assert!(!renderer.wait_for_redraw(&ready));
    assert!(renderer.should_exit);
    assert!(!ready.load(Ordering::Acquire));
}

#[cfg(all(test, unix))]
#[test]
#[ignore = "measures title synchronization while the parser holds the terminal lock"]
fn bench_frame_metadata() {
    let (mut window, _messages) = crate::window_host::headless_host();
    let id = TabId(1);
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
            let snapshot = renderer.tabs[0].snapshot_output.lock().read().clone();
            std::hint::black_box(renderer.sync_active_tab_script(0, &snapshot));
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
    let (mut window, _messages) = crate::window_host::headless_host();
    let id = TabId(1);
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
    terminal.metadata.current_directory = Some("project".into());
    terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
    terminal.metadata.current_title = Some("Unpublished".into());
    drop(terminal);

    let snapshot = renderer.tabs[0].snapshot_output.lock().read().clone();
    assert!(snapshot.synchronized_update_active);
    let input = renderer.script_input(0, &snapshot);
    assert_eq!(input.tab_title.as_deref(), Some("Compiling"));
    assert_eq!(input.cwd.as_deref(), Some("project"));
    renderer.sync_active_tab_script(0, &snapshot);
    assert_eq!(renderer.applied_title.title.as_deref(), Some("Compiling"));
}

#[cfg(all(test, unix))]
#[test]
fn reloading_after_script_removal_restores_the_default_window_title() {
    let (mut window, messages) = headless_host();
    let id = TabId(1);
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
    renderer.sync_window_title(0, None, &output);
    assert_eq!(titles(), ["Script title"]);

    renderer.apply_config(Config::default());
    renderer.sync_window_title(0, None, &ScriptOutput::default());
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
        let (mut window, _) = headless_host();
        let id = TabId(1);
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
        renderer.sync_window_title(0, None, &ScriptOutput::default());
        assert_eq!(renderer.applied_title.exit_status.as_deref(), title_status);
        let result = completed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(result.end, RecordingEnd::TerminalOutput(recorded) if recorded == end));
        assert_eq!(result.end.is_complete(), complete);
        assert!(
            crate::window_host::recording_result_message(&result).starts_with(recording_message)
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn final_discovery_fits_to_the_window_startup_pitch() {
    let (mut window, messages) = headless_host();
    let mut renderer = connect_renderer(&mut window, TabId(1));
    let deadline = Instant::now() + Duration::from_secs(5);
    renderer
        .font_system
        .wake_when_fonts_ready(std::thread::current());
    loop {
        renderer.font_system.sync_loaded_fonts();
        if !renderer.font_system.font_discovery_pending() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "font discovery did not finish");
        std::thread::park_timeout(remaining);
    }
    let cell_width = renderer.font_system.cell_width();
    let cell_height = renderer.font_system.cell_height();
    // The installed pitch can match the last provisional pitch even when it
    // differs from the pitch that sized the window.
    renderer.initial_font_pitch = Some((cell_width + 1, cell_height));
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
    assert_eq!(fits, [(cell_width, cell_height, renderer.config.gutter)]);
}

#[cfg(all(test, unix))]
#[test]
fn font_reload_cancels_a_pending_initial_fit() {
    let (mut window, _) = headless_host();
    let mut renderer = connect_renderer(&mut window, TabId(1));
    renderer.initial_font_pitch = Some((
        renderer.font_system.cell_width(),
        renderer.font_system.cell_height(),
    ));
    let config = renderer.config.clone();
    let width = renderer.font_system.cell_width();
    renderer.apply_config(Config {
        font_size: 8.0,
        ..config
    });

    assert!(renderer.font_system.cell_width() < width);
    assert_eq!(renderer.initial_font_pitch, None);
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
    let mut renderer = connect_renderer(&mut window, TabId(1));
    let config = Config {
        font_size: 16.0,
        gutter: true,
        ..Config::default()
    };
    renderer.apply_config(config.clone());
    let size = window.metrics.window_size;

    for change in [
        LayoutChange::FontSize,
        LayoutChange::Gutter,
        LayoutChange::WindowSize,
    ] {
        let (geometry, gutter, confirmation, recording) = {
            let mut state = renderer.input_state.lock();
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
            state.history_confirmation = Some(confirmation.clone());
            state.recording_popup = Some(recording.clone());
            (geometry, gutter, confirmation, recording)
        };

        match change {
            LayoutChange::FontSize => {
                renderer.apply_config(Config {
                    font_size: 8.0,
                    ..config.clone()
                });
                assert!(consent_geometry(&renderer.input_state.lock(), size) != geometry);
                renderer.apply_config(config.clone());
            }
            LayoutChange::Gutter => {
                renderer.apply_config(Config {
                    gutter: false,
                    ..config.clone()
                });
                assert_eq!(renderer.input_state.lock().gutter_width, 0);
                renderer.apply_config(config.clone());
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
        let state = renderer.input_state.lock();
        assert!(consent_geometry(&state, window.metrics.window_size) == geometry);
        assert_eq!(state.gutter_width as f32, gutter);
        let confirmation = state.history_confirmation.as_ref().unwrap();
        let recording = state.recording_popup.as_ref().unwrap();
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
    let id = TabId(1);
    let mut renderer = connect_renderer(&mut window, id);
    let scrollback_lines = 40;
    let config = Config {
        font_size: 16.0,
        gutter: false,
        scrollback_lines,
        ..Config::default()
    };
    renderer.config = config.clone();
    let (tab, _endpoint, _reader) = test_tab_pty(id, "exec cat");
    grid::apply_tab_settings(&tab, &config);
    renderer.accept_startup_tabs(vec![tab]);

    let old_cell_width = renderer.font_system.cell_width();
    let old_cell_height = renderer.font_system.cell_height();
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 10 * old_cell_width,
        height: 4 * old_cell_height + renderer41::layout::tab_bar_height(old_cell_height),
    });
    let document_rows = (4 + scrollback_lines) as usize;
    let retained_rows =
        |terminal: &terminal41::Terminal| rendered_rows_len(terminal.active(), terminal.viewport());
    {
        let mut terminal = renderer.tabs[0].terminal.lock();
        let mut processor = TerminalProcessor::new();
        let output = vec!["0123456789"; document_rows].join("\r\n");
        processor.process_bytes(&mut terminal, output.as_bytes());
        assert_eq!(retained_rows(&terminal), document_rows);
    }

    renderer.apply_config(Config {
        font_size: 8.0,
        gutter: true,
        ..config
    });

    let terminal = renderer.tabs[0].terminal.lock();
    assert!(terminal.viewport().cols >= 10);
    assert_eq!(retained_rows(&terminal), document_rows);
}

#[cfg(all(test, unix))]
#[test]
fn background_transferred_tab_reconciles_its_grid_before_selection_ack() {
    let (mut window, messages) = headless_host();
    let original = TabId(1);
    let moved = TabId(2);
    let mut renderer = connect_renderer(&mut window, original);
    let (first, _first_endpoint, _first_reader) = test_tab_pty(original, "exec cat");
    renderer.accept_startup_tabs(vec![first]);
    renderer.handle_render_event(&RenderEvent::Resized {
        width: 480,
        height: 240,
    });
    let expected_grid = renderer.current_window_grid_size().unwrap();
    assert_ne!(expected_grid, (80, 24));
    let source_epoch = 100;
    let (mut tab, _moved_endpoint, _moved_reader) = test_tab_pty(moved, "exec cat");
    tab.window_sync_epoch = source_epoch;
    let source_fonts = FontSystem::new(None, 8.0, 1);
    let destination_pitch = (
        renderer.font_system.cell_width(),
        renderer.font_system.cell_height(),
    );
    assert_ne!(
        (source_fonts.cell_width(), source_fonts.cell_height()),
        destination_pitch
    );
    update_terminal_cell_dimensions(&tab, &source_fonts);
    window
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab: Arc::new(TabAttachment::new(tab)),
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
            && (terminal.cell_width(), terminal.cell_height()) == destination_pitch
            && tab.pty.is_current_geometry(pty_pipe41::PtyGeometry {
                cols,
                rows: viewport.rows,
                cell_width: destination_pitch.0,
                cell_height: destination_pitch.1,
            })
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
    use self::test_support::deliver_window_messages;
    use crate::window_host::read_pty_until;

    let (mut window, messages) = headless_host();
    let first = TabId(1);
    let second = TabId(2);
    let mut renderer = connect_renderer(&mut window, first);
    let timeout = Duration::from_secs(5);
    let mut readers = Vec::new();
    for (id, script) in [
        (first, "stty raw -echo; printf ready; read line"),
        (second, "stty raw -echo; printf ready; exec cat"),
    ] {
        let (tab, endpoint, mut reader) = test_tab_pty(id, script);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        renderer.tabs.push(tab);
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
    deliver_window_messages(&mut window, &messages);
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
fn palette_close_click_does_not_follow_the_active_tab_after_exit() {
    use winit::event::DeviceId;
    use winit::event::ElementState;
    use winit::event::MouseButton;
    use winit::event::WindowEvent;

    use self::test_support::deliver_window_messages;
    use crate::window_host::read_pty_until;
    use crate::window_host::run_local_action;
    use crate::window_host::set_command_palette_query;

    let (mut window, messages) = headless_host();
    let [first, second] = [TabId(1), TabId(2)];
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
    renderer.sync_input_state();
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(first));

    assert!(run_local_action(
        &mut window,
        Action::OpenCommandPalette,
        first
    ));
    let row_y = {
        let mut state = window.render.input_state.lock();
        let height = state.cell_height;
        let palette = state.command_palette.as_mut().unwrap();
        set_command_palette_query(palette, "Close active tab".into());
        assert_eq!(palette.items[0].action, Action::CloseActiveTab);
        renderer41::layout::tab_bar_height(height) + 5 * height + 1
    };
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
    assert!(window.mouse.palette_pressed_row.is_some());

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
    renderer.handle_child_exited(first);
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(second));

    mouse(&mut window, ElementState::Released);
    renderer.drain_render_events();
    deliver_window_messages(&mut window, &messages);
    assert_eq!(window.input.active_tab, Some(second));
    assert!(window.input.closing_tabs.is_empty());
    assert!(window.render.input_state.lock().command_palette.is_some());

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
        renderer.tabs.push(Tab {
            id,
            terminal: endpoint.terminal.clone(),
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            pty,
            window_sync_epoch: 0,
            terminal_thread: worker,
            startup_grid: None,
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
            snapshot_output: endpoint.snapshot_output,
            route: endpoint.route,
            pty,
            window_sync_epoch: 0,
            terminal_thread: Arc::new(terminal41::TerminalThread::new()),
            startup_grid: None,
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
    assert!(!renderer.close.recordings_pending());
    assert_eq!(renderer.tabs.len(), 1);
    assert_eq!(renderer.tabs[0].id, later);
    assert_eq!(renderer.active_tab_id, later);
    assert!(messages.try_iter().all(|message| !matches!(
        message,
        AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(_))
    )));
}

#[cfg(all(test, unix, feature = "hardware-accelerated"))]
#[test]
fn frame_wait_pauses_until_a_replacement_tab_arrives() {
    let (mut window, _messages) = headless_host();
    let id = TabId(1);
    let mut renderer = test_support::connect_renderer(&mut window, id);
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(id, "exec cat");
    renderer.accept_startup_tabs(vec![tab]);
    assert_eq!(
        renderer.next_render_wait(Duration::ZERO),
        Some(Duration::ZERO)
    );

    window
        .render
        .transfer_tx
        .send(TabTransfer::Detach(id))
        .unwrap();
    assert!(renderer.session_tick());
    assert_eq!(renderer.pending_departures, 1);
    assert_eq!(renderer.next_render_wait(Duration::ZERO), None);

    let replacement = TabId(2);
    let (tab, _endpoint, _reader) = test_support::test_tab_pty(replacement, "exec cat");
    window
        .render
        .transfer_tx
        .send(TabTransfer::Attach {
            tab: Arc::new(TabAttachment::new(tab)),
            before: None,
            focus_generation: None,
            recover_on_stop: false,
        })
        .unwrap();
    assert!(renderer.session_tick());
    assert_eq!(renderer.active_tab_for_test(), Some(replacement));
    assert_eq!(
        renderer.next_render_wait(Duration::ZERO),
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
            renderer.render_thread_handle.clone(),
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
            window_sync_epoch: 0,
            startup_grid: None,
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
        window.modals.reset_quit_recording_review();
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
        assert!(!renderer.close.recordings_pending());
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
    assert!(result.end.is_complete());
    crate::window_host::settle_close_recording(&mut window, &result);
    renderer.config_reload.queue(ConfigChange::SETTINGS);
    assert!(!renderer.session_tick());
    assert!(renderer.should_exit);
    assert!(renderer.config_reload.is_pending());
    assert_eq!(
        std::fs::read(path).unwrap(),
        b"accepted before close with a queued tail"
    );
}
