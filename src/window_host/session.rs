use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use config41::BellMode;
use config41::Config;
use config41::ConfigChange;
use config41::config;
use config41::config_snapshot;
use font41::FontSystem;
use renderer41::TabId;
use renderer41::compute_gutter_width;
use term41::split::LayoutConstraints;
use term41::split::ResizeDirection;
use term41::split::SplitLayout;
use term41::split::SplitNodeId;
use view41::ViewId;
use view41::ViewRect;

use super::InputEndpoint;
use super::WindowHost;
use super::closing::WindowClose;
use super::tab_launch::TabLaunches;
use crate::app_events::WindowLifecycleEvent;
use crate::renderer::RenderRestartSettings;
use crate::renderer::TabReorderDestination;
use crate::renderer::command_editor_config::CommandEditorConfigSync;
use crate::renderer::command_editor_config::synced_command_editor_config;
use crate::renderer::frame_prep::read_snapshot;
use crate::renderer::grid;
use crate::renderer::grid::resize_tab_to_grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
#[cfg(feature = "hardware-accelerated")]
use crate::renderer::hardware::BackgroundUpdateKind;
#[cfg(feature = "hardware-accelerated")]
use crate::renderer::hardware::GpuSceneState;
#[cfg(feature = "hardware-accelerated")]
use crate::renderer::hardware::RenderCommand;
use crate::renderer::pasted_background::PreparedWallpaperPaste;
use crate::renderer::pasted_background::SavedWallpaperPaste;
use crate::renderer::pasted_background::WallpaperPasteWorker;
use crate::renderer::pasted_background::begin_wallpaper_clear;
use crate::renderer::pasted_background::effective_background;
use crate::renderer::pasted_background::spawn_clear_pasted_backgrounds;
#[cfg(test)]
use crate::renderer::pasted_background::spawn_clear_pasted_backgrounds_with;
use crate::renderer::pasted_background::spawn_save_software_wallpaper;
use crate::renderer::script_status::ScriptPresentation;
use crate::session::SessionView;
use crate::session::Tab;
use crate::session::TabGroup;
use crate::session::TabRestore;
use crate::split_state::PaneRemoval;
use crate::split_state::TabSplits;
use crate::split_state::layout_constraints;

/// Maximum time to wait for the window system to acknowledge the initial font
/// resize before installing discovered fonts at the current window size.
const INITIAL_FONT_RESIZE_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitialFontFit {
    Inactive,
    PendingDiscovery,
    WaitingForWindowResize {
        previous_size: (u32, u32),
        deadline: Instant,
    },
}

pub(crate) struct DetachedTransfer {
    pub(crate) group: TabGroup,
    pub(crate) endpoints: Vec<(ViewId, InputEndpoint)>,
    pub(crate) restore: TabRestore,
}

impl DetachedTransfer {
    pub(crate) fn launch(&self) -> super::SessionLaunchData {
        let focused = self.group.focused_pane();
        self.endpoints
            .iter()
            .find(|(id, _)| *id == focused)
            .or_else(|| self.endpoints.first())
            .map(|(_, endpoint)| endpoint.launch.clone())
            .unwrap_or_default()
    }
}

pub(crate) struct WindowSession {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) splits: TabSplits,
    pub(crate) active_tab_id: ViewId,
    pub(crate) config: Config,
    pub(crate) requested_dpi_scale: Option<f32>,
    pub(crate) requested_render_settings: RenderRestartSettings,
    pub(crate) font_system: FontSystem,
    pub(crate) initial_font_fit: InitialFontFit,
    pub(crate) window_resize_epoch: u64,
    pub(crate) pending_divider_reconcile: bool,
    pub(crate) launch_directory: Option<PathBuf>,
    pub(crate) script_presentation: ScriptPresentation,
    pub(crate) tab_launches: TabLaunches,
    pub(crate) wallpaper_paste: Option<WallpaperPasteWorker>,
    pub(crate) pasted_background_generation: Option<u64>,
    pub(crate) pasted_background_revision: Option<u64>,
    pub(crate) wallpaper_clear_generation: u64,
    pub(crate) software_background_load: Option<image41::background::BackgroundLoad>,
    pub(crate) software_background_retry_at: Option<Instant>,
    pub(crate) close: WindowClose,
    pub(crate) pending_departures: usize,
    pub(crate) pending_replay_opens: usize,
    pub(crate) replay_depth: usize,
    pub(crate) pending_config_tabs: std::collections::VecDeque<(ViewId, Option<u32>)>,
    pub(crate) awaiting_transfer_presentation: bool,
    pub(crate) should_exit: bool,
    pub(crate) reclaim_allocator: bool,
    pub(crate) host_wake: Arc<term41::RenderWake>,
}

pub(crate) struct WindowSessionInit {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) splits: TabSplits,
    pub(crate) active_tab_id: ViewId,
    pub(crate) config: Config,
    pub(crate) render_settings: RenderRestartSettings,
    pub(crate) font_system: FontSystem,
    pub(crate) fit_initial_fonts: bool,
    pub(crate) discover_scripts: bool,
    pub(crate) launch_directory: Option<PathBuf>,
    pub(crate) host_wake: Arc<term41::RenderWake>,
}

impl WindowSession {
    pub(crate) fn new(mut init: WindowSessionInit) -> Self {
        let mut config = init.config;
        init.render_settings.apply_to(&mut config);
        config.script_permissions = config41::config().script_permissions.clone();
        let requested_dpi_scale = config.dpi_scale;
        let requested_render_settings = init.render_settings;
        let script_presentation = if init.discover_scripts {
            ScriptPresentation::new(&config, init.host_wake.clone())
        } else {
            ScriptPresentation::empty()
        };
        let initial_font_fit =
            if init.fit_initial_fonts && init.font_system.font_discovery_pending() {
                InitialFontFit::PendingDiscovery
            } else {
                InitialFontFit::Inactive
            };
        if init.font_system.font_discovery_pending() {
            let wake = init.host_wake.clone();
            init.font_system
                .wake_when_fonts_ready_with(Arc::new(move || wake.notify()));
        }
        for tab in &mut init.tabs {
            tab.bind_presentation_owner();
        }
        Self {
            tabs: init.tabs,
            splits: init.splits,
            active_tab_id: init.active_tab_id,
            config,
            requested_dpi_scale,
            requested_render_settings,
            font_system: init.font_system,
            initial_font_fit,
            window_resize_epoch: 0,
            pending_divider_reconcile: false,
            launch_directory: init.launch_directory,
            script_presentation,
            tab_launches: TabLaunches::default(),
            wallpaper_paste: None,
            pasted_background_generation: None,
            pasted_background_revision: None,
            wallpaper_clear_generation: 0,
            software_background_load: None,
            software_background_retry_at: None,
            close: WindowClose::default(),
            pending_departures: 0,
            pending_replay_opens: 0,
            replay_depth: 0,
            pending_config_tabs: std::collections::VecDeque::new(),
            awaiting_transfer_presentation: false,
            should_exit: false,
            reclaim_allocator: false,
            host_wake: init.host_wake,
        }
    }
}

impl WindowHost {
    pub(crate) fn gpu_wake_clone(&self) -> Option<Arc<term41::RenderWake>> {
        #[cfg(feature = "hardware-accelerated")]
        {
            self.gpu.wake().cloned()
        }
        #[cfg(not(feature = "hardware-accelerated"))]
        {
            None
        }
    }

    pub(crate) fn handle_host_wake(&mut self) {
        let request = self.session.host_wake.take_request();
        let fonts_changed = self.tick_session_work();
        if self.startup.presenter.is_some()
            && (request != term41::Redraw::None || fonts_changed)
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
    }

    pub(super) fn tick_session(
        &mut self,
        now: Instant,
    ) -> Option<Instant> {
        if self.session.should_exit {
            return None;
        }
        if self.session.host_wake.redraw_requested() {
            self.handle_host_wake();
        } else {
            if self
                .tab_launch_deadline()
                .is_some_and(|deadline| now >= deadline)
            {
                self.advance_tab_launches();
            }
            if matches!(
                self.session.initial_font_fit,
                InitialFontFit::WaitingForWindowResize { deadline, .. } if now >= deadline
            ) {
                self.expire_initial_font_fit();
            }
            if self
                .session
                .software_background_retry_at
                .is_some_and(|deadline| now >= deadline)
            {
                self.finish_software_background_load();
            }
        }
        self.next_session_deadline()
    }

    fn next_session_deadline(&self) -> Option<Instant> {
        if self.session.should_exit {
            return None;
        }
        let font_fit = match self.session.initial_font_fit {
            InitialFontFit::WaitingForWindowResize { deadline, .. } => Some(deadline),
            InitialFontFit::Inactive | InitialFontFit::PendingDiscovery => None,
        };
        self.tab_launch_deadline()
            .into_iter()
            .chain(font_fit)
            .chain(self.session.software_background_retry_at)
            .min()
    }

    fn tick_session_work(&mut self) -> bool {
        if self.session.should_exit {
            return false;
        }
        self.drain_pending_config_tabs(2);
        self.finish_wallpaper_paste();
        self.finish_software_background_load();
        self.drain_child_exit_notifications();
        self.advance_tab_launches();
        self.expire_initial_font_fit();
        let fonts_changed = self.sync_loaded_font_metrics();
        self.sync_active_script_and_title();
        fonts_changed
    }

    pub(crate) fn sync_active_script_and_title(&mut self) {
        let Some(active_idx) = self
            .session
            .tabs
            .iter()
            .position(|tab| tab.id == self.session.active_tab_id)
        else {
            return;
        };
        let snapshot = read_snapshot(&self.session.tabs[active_idx].snapshot_output);
        let tab_position = self.active_tab_position(active_idx);
        let sync = self.session.script_presentation.sync_active_tab(
            active_idx,
            &self.session.tabs,
            tab_position,
            &snapshot,
        );
        if let Some(title) = sync.window_title
            && let Some(window) = &self.window
        {
            window.set_title(&title);
        }
        if sync.display_changed {
            self.sync_gpu_scene();
            if self.startup.presenter.is_some()
                && let Some(window) = &self.window
            {
                window.request_redraw();
            }
        }
    }

    pub(crate) fn request_frame_after_session_change(&self) {
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.notify() {
            return;
        }
        if self.startup.presenter.is_some()
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
    }

    pub(crate) fn sync_gpu_scene(&self) {
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.is_active() {
            let script = self
                .session
                .script_presentation
                .display_for_tab(self.session.active_tab_id)
                .cloned()
                .unwrap_or_default();
            let scene = GpuSceneState::from_parts(
                &self.session.tabs,
                &self.session.splits,
                self.session.active_tab_id,
                &self.session.config,
                script,
            );
            self.gpu.send(RenderCommand::SyncScene(Box::new(scene)));
        }
    }

    pub(crate) fn sync_software_layout(&mut self) {
        if let Some(presenter) = &mut self.startup.presenter {
            presenter
                .painter_mut()
                .set_layout(self.session.font_system.fork(), self.session.config.gutter);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    pub(crate) fn push_fonts_to_presenters(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.is_active() {
            self.gpu.send(RenderCommand::SetFonts(Box::new(
                self.session.font_system.fork(),
            )));
        }
        self.sync_software_layout();
    }

    // -- Initial font fit & font discovery ----------------------------------

    fn waiting_for_initial_font_resize(&self) -> bool {
        matches!(
            self.session.initial_font_fit,
            InitialFontFit::WaitingForWindowResize { .. }
        )
    }

    fn finish_initial_font_fit(&mut self) {
        self.session.initial_font_fit = InitialFontFit::Inactive;
        if !self.sync_loaded_font_metrics() {
            self.sync_tab_font_dimensions();
            self.sync_software_layout();
            self.sync_gpu_scene();
        }
    }

    fn expire_initial_font_fit(&mut self) {
        if matches!(
            self.session.initial_font_fit,
            InitialFontFit::WaitingForWindowResize { deadline, .. } if Instant::now() >= deadline
        ) {
            self.finish_initial_font_fit();
        }
    }

    pub(crate) fn sync_loaded_font_metrics(&mut self) -> bool {
        if self.waiting_for_initial_font_resize() {
            return false;
        }
        if self.session.initial_font_fit == InitialFontFit::PendingDiscovery {
            let mut probe = self.session.font_system.fork();
            probe.sync_loaded_fonts();
            if probe.font_discovery_pending() {
                return false;
            }
            let cell_width = probe.cell_width();
            let cell_height = probe.cell_height();
            let pitch_changed = (cell_width, cell_height)
                != (
                    self.session.font_system.cell_width(),
                    self.session.font_system.cell_height(),
                );
            if pitch_changed {
                let target = self.metrics.initial_size.take().and_then(|initial| {
                    let window = self.window.as_ref()?;
                    (<(u32, u32)>::from(window.inner_size()) == initial
                        && !window.is_maximized()
                        && window.fullscreen().is_none())
                    .then(|| {
                        let (width, height) = super::events::sizing::initial_window_dimensions(
                            self.metrics.initial_grid,
                            cell_width,
                            cell_height,
                            self.session.config.gutter,
                        );
                        Self::fit_window_size(window, (width, height).into(), window.scale_factor())
                    })
                    .filter(|&target| target != window.inner_size())
                });
                if let Some(target) = target {
                    let previous_size = self
                        .window
                        .as_ref()
                        .map(|window| window.inner_size().into())
                        .unwrap_or(self.metrics.window_size);
                    // Enter WaitingForWindowResize before request_inner_size so
                    // an immediate synchronous resize invokes handle_resize ->
                    // finish_initial_font_fit right away, whereas an async
                    // resize keeps provisional metrics until Resized or
                    // timeout.
                    self.session.initial_font_fit = InitialFontFit::WaitingForWindowResize {
                        previous_size,
                        deadline: Instant::now() + INITIAL_FONT_RESIZE_TIMEOUT,
                    };
                    if self.request_inner_size(target) {
                        return !self.waiting_for_initial_font_resize();
                    }
                }
            }
            self.session.initial_font_fit = InitialFontFit::Inactive;
        }
        if !self.session.font_system.sync_loaded_fonts() {
            return false;
        }
        self.sync_tab_font_dimensions();
        self.push_fonts_to_presenters();
        self.sync_gpu_scene();
        true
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
        for tab in &self.session.tabs {
            if visible.contains(&tab.id) {
                continue;
            }
            update_terminal_cell_dimensions(tab, &self.session.font_system);
        }
    }

    // -- Resize & DPI scaling -----------------------------------------------

    pub(crate) fn handle_session_resize(
        &mut self,
        width: u32,
        height: u32,
        size_changed: bool,
    ) {
        #[cfg(feature = "hardware-accelerated")]
        self.gpu.send(RenderCommand::Resize { width, height });
        match self.session.initial_font_fit {
            InitialFontFit::WaitingForWindowResize { previous_size, .. } => {
                if (width, height) != previous_size {
                    self.finish_initial_font_fit();
                }
            }
            InitialFontFit::Inactive | InitialFontFit::PendingDiscovery => {
                if size_changed {
                    self.notify_window_grid_changed();
                }
            }
        }
    }

    pub(crate) fn handle_scale_factor_changed(
        &mut self,
        scale_factor: f64,
    ) {
        // When the user has a fixed dpi_scale, ignore system scale changes.
        if self.session.config.dpi_scale.is_some() {
            return;
        }
        let was_waiting = self.waiting_for_initial_font_resize();
        let generation = self.session.font_system.font_generation();
        self.session
            .font_system
            .set_scale_factor(scale_factor as f32);
        if was_waiting {
            self.session.initial_font_fit = InitialFontFit::Inactive;
            self.session.font_system.sync_loaded_fonts();
        }
        if self.session.font_system.font_generation() == generation {
            return;
        }
        self.sync_tab_font_dimensions();
        self.push_fonts_to_presenters();
        self.sync_gpu_scene();
    }

    pub(crate) fn active_content_rect(&self) -> Option<ViewRect> {
        let (width, height) = self.metrics.window_size;
        if width == 0 || height == 0 {
            return None;
        }
        let tab_bar_h = if self.session.tabs.is_empty() && self.session.splits.tab_count() == 0 {
            0
        } else {
            renderer41::layout::tab_bar_height(self.session.font_system.cell_height())
        };
        Some(ViewRect::new(
            0,
            tab_bar_h,
            width,
            height.saturating_sub(tab_bar_h),
        ))
    }

    pub(crate) fn session_layout_constraints(&self) -> LayoutConstraints {
        let cell_width = self.session.font_system.cell_width();
        let cell_height = self.session.font_system.cell_height();
        let gutter_width = if self.session.config.gutter {
            compute_gutter_width(cell_width)
        } else {
            0
        };
        layout_constraints(
            cell_width,
            cell_height,
            gutter_width,
            self.session.config.panes.divider_width,
        )
    }

    fn active_split_layout(&self) -> SplitLayout {
        if self.session.tabs.is_empty() {
            return SplitLayout::default();
        }
        let Some(content_rect) = self.active_content_rect() else {
            return SplitLayout::default();
        };
        self.session.splits.layout_for_pane(
            self.session.active_tab_id,
            content_rect,
            self.session_layout_constraints(),
        )
    }

    pub(crate) fn visible_pane_ids(&self) -> Vec<ViewId> {
        if self.session.tabs.is_empty() {
            return Vec::new();
        }
        self.session
            .splits
            .visible_panes_for_pane(self.session.active_tab_id)
    }

    fn active_tab_position(
        &self,
        active_idx: usize,
    ) -> (usize, usize) {
        if self.session.splits.tab_count() > 0 {
            let tab_idx = self
                .session
                .splits
                .tab_id_for_pane(self.session.active_tab_id)
                .and_then(|tab_id| {
                    self.session
                        .splits
                        .tabs()
                        .iter()
                        .position(|tab| tab.tab_id == tab_id)
                })
                .unwrap_or(0);
            (tab_idx, self.session.splits.tab_count())
        } else {
            (active_idx, self.session.tabs.len())
        }
    }

    pub(crate) fn current_window_grid_size(&self) -> Option<(u32, u32)> {
        let (width, height) = self.metrics.window_size;
        if width == 0 || height == 0 {
            return None;
        }
        Some(renderer41::layout::window_grid_dimensions(
            &self.session.font_system,
            self.session.config.gutter,
            self.metrics.window_size,
        ))
    }

    pub(crate) fn notify_window_grid_changed(&mut self) {
        self.session.window_resize_epoch += 1;
        self.reconcile_active_tab_grid();
    }

    pub(crate) fn reconcile_active_tab_grid(&mut self) {
        self.session.pending_divider_reconcile = false;
        if !self.session.pending_config_tabs.is_empty() {
            let visible = self.visible_pane_ids();
            self.flush_pending_config_for_panes(&visible);
        }
        if !self.session.tabs.is_empty()
            && let Some(content_rect) = self.active_content_rect()
        {
            let layout = self.session.splits.layout_for_pane(
                self.session.active_tab_id,
                content_rect,
                self.session_layout_constraints(),
            );
            let epoch = Some(self.session.window_resize_epoch);
            for slot in &layout.panes {
                let pane_id = slot.view_id;
                let grid = view41::view_grid_dimensions(
                    &self.session.font_system,
                    self.session.config.gutter,
                    (slot.rect.width, slot.rect.height),
                );
                let is_split = self.session.splits.is_pane_split(pane_id);
                if let Some(tab) = self.session.tabs.iter_mut().find(|tab| tab.id == pane_id) {
                    if is_split || tab.window_sync_epoch != epoch || tab.synced_grid != Some(grid) {
                        resize_tab_to_grid(tab, grid.0, grid.1, &self.session.font_system);
                        tab.window_sync_epoch = epoch;
                        tab.synced_grid = Some(grid);
                    } else {
                        grid::retry_tab_pty_size(tab, &self.session.font_system);
                    }
                }
            }
        }
        self.sync_input_state();
        self.sync_gpu_scene();
    }

    #[cfg(test)]
    pub(crate) fn sync_pane_host_resize_permissions(&self) {
        let configured = self.session.config.feature_permissions.host_resize;
        for tab in &self.session.tabs {
            let allow = configured && !self.session.splits.is_pane_split(tab.id);
            let mut terminal = tab.terminal.lock();
            if terminal.pane().protocol.feature_permissions.host_resize != allow {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow;
                });
            }
        }
    }

    pub(crate) fn sync_tab_host_resize_permissions(
        &self,
        tab_id: TabId,
    ) {
        let panes = self.session.splits.panes_in_tab(tab_id);
        let configured = self.session.config.feature_permissions.host_resize;
        let allow = configured && panes.len() <= 1;
        for pane_id in panes {
            if let Some(tab) = self.session.tabs.iter().find(|tab| tab.id == pane_id) {
                let mut terminal = tab.terminal.lock();
                if terminal.pane().protocol.feature_permissions.host_resize != allow {
                    terminal.with_pane_mut(|pane| {
                        pane.protocol.feature_permissions.host_resize = allow;
                    });
                }
            }
        }
    }

    // -- Synchronous tab & split mutations ----------------------------------

    pub(crate) fn active_session_tab(&self) -> Option<&Tab> {
        self.session
            .tabs
            .iter()
            .find(|tab| tab.id == self.session.active_tab_id)
    }

    pub(crate) fn activate_pane_sync(
        &mut self,
        pane_id: ViewId,
    ) {
        if !self.session.tabs.iter().any(|tab| tab.id == pane_id) {
            return;
        }
        self.session.active_tab_id = pane_id;
        self.session.splits.focus_pane(pane_id);
        self.reconcile_active_tab_grid();
        self.sync_active_script_and_title();
        self.request_frame_after_session_change();
    }

    pub(crate) fn resize_pane_sync(
        &mut self,
        direction: ResizeDirection,
    ) {
        const KEYBOARD_RESIZE_STEP: f32 = 0.05;
        if self.session.splits.resize_pane(
            self.session.active_tab_id,
            direction,
            KEYBOARD_RESIZE_STEP,
        ) {
            self.reconcile_active_tab_grid();
            self.request_frame_after_session_change();
        }
    }

    pub(crate) fn queue_divider_ratio(
        &mut self,
        tab_id: TabId,
        node_id: SplitNodeId,
        ratio: f32,
    ) {
        if self
            .session
            .splits
            .tab_id_for_pane(self.session.active_tab_id)
            == Some(tab_id)
            && self
                .session
                .splits
                .set_divider_ratio(tab_id, node_id, ratio)
        {
            self.session.pending_divider_reconcile = true;
        }
    }

    pub(crate) fn flush_pending_divider_reconcile(&mut self) {
        if std::mem::take(&mut self.session.pending_divider_reconcile) {
            self.reconcile_active_tab_grid();
            self.request_frame_after_session_change();
        }
    }

    pub(crate) fn flush_pending_layout_updates(&mut self) {
        if self.metrics.pending_resize.is_some() {
            // Reconciling the resize also applies any queued divider ratio.
            self.flush_pending_resize();
        }
        self.flush_pending_divider_reconcile();
    }

    pub(crate) fn toggle_pane_zoom_sync(&mut self) {
        if self
            .session
            .splits
            .toggle_zoom(self.session.active_tab_id)
            .is_some()
        {
            self.reconcile_active_tab_grid();
            self.sync_active_input_tab();
            self.request_frame_after_session_change();
        }
    }

    pub(crate) fn equalize_panes_sync(&mut self) {
        if self.session.splits.equalize(self.session.active_tab_id) {
            self.reconcile_active_tab_grid();
            self.request_frame_after_session_change();
        }
    }

    pub(crate) fn break_pane_to_tab_sync(
        &mut self,
        pane_id: ViewId,
        new_tab_id: TabId,
    ) {
        // Intentional policy: unpresented windows do not allow tab/pane
        // topology mutations until their first frame presents, keeping any
        // unpresented moved tab intact for recovery.
        let old_tab_id = self.session.splits.tab_id_for_pane(pane_id);
        if self.is_launch_presented()
            && !self.session.close.recordings_pending()
            && !self.session.close.quit_pending()
            && self.session.splits.break_pane_to_tab(pane_id, new_tab_id)
        {
            if let Some(old_tab_id) = old_tab_id {
                self.sync_tab_host_resize_permissions(old_tab_id);
            }
            self.sync_tab_host_resize_permissions(new_tab_id);
            self.reconcile_active_tab_grid();
            self.sync_active_input_tab();
            self.sync_active_script_and_title();
            self.request_frame_after_session_change();
        } else {
            self.sync_input_state();
        }
    }

    pub(crate) fn reorder_tab_sync(
        &mut self,
        tab_id: TabId,
        destination: TabReorderDestination,
    ) {
        if self.session.splits.reorder(tab_id, destination) {
            self.sync_input_state();
            self.sync_gpu_scene();
            self.sync_active_script_and_title();
            self.request_frame_after_session_change();
        }
    }

    // -- Background images & bell -------------------------------------------

    #[cfg(not(feature = "hardware-accelerated"))]
    pub(crate) fn start_software_startup_background(
        &mut self,
        startup_background: Option<crate::renderer::startup_background::StartupBackground>,
    ) {
        let (path, generation, revision) = effective_background(&self.session.config).into_parts();
        self.session.pasted_background_generation = generation;
        self.session.pasted_background_revision = revision;
        if let Some(bg) =
            startup_background.filter(|bg| bg.matches(path.as_deref()) && bg.playback.is_usable())
        {
            // Software startup presenter already has the preview installed;
            // kick off full decode only if needed via background load.
            self.session.software_background_load =
                Some(image41::background::BackgroundLoad::new_with_wake(
                    bg.path,
                    self.session.config.background_opacity,
                    false,
                    Some(bg.playback),
                    self.session.host_wake.clone(),
                ));
            self.finish_software_background_load();
        } else {
            self.start_software_background_load(
                path,
                self.session.config.background_opacity,
                false,
            );
        }
    }

    pub(crate) fn start_software_background_load(
        &mut self,
        path: Option<PathBuf>,
        opacity: f32,
        replace: bool,
    ) {
        if !replace
            && let Some(pending) = self.session.software_background_load.as_mut()
            && path.as_ref() == Some(&pending.path)
        {
            pending.opacity = opacity;
            return;
        }
        self.session.software_background_load = path.map(|path| {
            image41::background::BackgroundLoad::new_with_wake(
                path,
                opacity,
                replace,
                None,
                self.session.host_wake.clone(),
            )
        });
        if self.session.software_background_load.is_none() {
            self.session.software_background_retry_at = None;
            if let Some(presenter) = &mut self.startup.presenter {
                presenter
                    .painter_mut()
                    .set_background(None, opacity, replace);
            }
            self.finish_software_background_update(opacity);
        } else {
            self.finish_software_background_load();
        }
    }

    fn finish_software_background_load(&mut self) {
        if self.startup.presenter.is_none() {
            self.session.software_background_retry_at = None;
            return;
        }
        let Some(result) = self
            .session
            .software_background_load
            .as_mut()
            .and_then(image41::background::BackgroundLoad::poll)
        else {
            self.session.software_background_retry_at = self
                .session
                .software_background_load
                .as_ref()
                .and_then(image41::background::BackgroundLoad::retry_wait)
                .map(|wait| Instant::now() + wait);
            return;
        };
        self.session.software_background_retry_at = None;
        let load = self
            .session
            .software_background_load
            .take()
            .expect("polled background load");
        let path = load.path.clone();
        match result {
            Ok(loaded) => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.painter_mut().set_prepared_background(
                        path,
                        load.opacity,
                        loaded.playback,
                        loaded.first,
                        load.replace,
                    );
                }
            }
            Err(error) => {
                warn!("Cannot load background {}: {error}", path.display());
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.painter_mut().set_background(
                        Some((path, None)),
                        load.opacity,
                        load.replace,
                    );
                }
            }
        }
        self.finish_software_background_update(load.opacity);
    }

    fn finish_software_background_update(
        &mut self,
        opacity: f32,
    ) {
        if opacity == 0.0 && self.startup.present_failures == 0 {
            self.startup.next_redraw = None;
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    pub(crate) fn handle_paste_as_background(&mut self) {
        if self.session.wallpaper_paste.is_some() {
            return;
        }
        match WallpaperPasteWorker::start(self.session.host_wake.clone()) {
            Ok(worker) => self.session.wallpaper_paste = Some(worker),
            Err(error) => {
                warn!("paste-as-background: could not start wallpaper worker: {error}");
                self.fire_ui_bell();
            }
        }
    }

    fn finish_wallpaper_paste(&mut self) {
        let Some(result) = self
            .session
            .wallpaper_paste
            .as_mut()
            .and_then(WallpaperPasteWorker::try_finish)
        else {
            return;
        };
        self.session.wallpaper_paste = None;
        let result = result.and_then(|paste| self.commit_wallpaper_paste(paste));
        if let Err(error) = result {
            warn!("paste-as-background: {error}");
            self.fire_ui_bell();
        }
    }

    fn commit_wallpaper_paste(
        &mut self,
        paste: PreparedWallpaperPaste,
    ) -> std::io::Result<()> {
        #[cfg(feature = "hardware-accelerated")]
        let paste = if self.gpu.is_active() {
            let opacity = self.session.config.background_opacity;
            match self
                .gpu
                .try_send(RenderCommand::CommitWallpaperPaste { paste, opacity })
            {
                Ok(()) => return Ok(()),
                Err(RenderCommand::CommitWallpaperPaste { paste, .. }) => paste,
                Err(_) => unreachable!(),
            }
        } else {
            paste
        };
        spawn_save_software_wallpaper(self.render.event_proxy.clone(), paste)
    }

    pub(crate) fn handle_software_wallpaper_saved(
        &mut self,
        result: Result<Option<Box<SavedWallpaperPaste>>, String>,
    ) {
        let saved = match result {
            Ok(Some(saved)) => *saved,
            Ok(None) => return,
            Err(error) => {
                warn!("paste-as-background: {error}");
                self.fire_ui_bell();
                return;
            }
        };
        if saved.generation <= self.session.wallpaper_clear_generation
            || self
                .session
                .pasted_background_generation
                .is_some_and(|current| current > saved.generation)
            || self
                .session
                .pasted_background_revision
                .is_some_and(|current| current > saved.revision)
        {
            return;
        }
        let opacity = self.session.config.background_opacity;
        self.session.software_background_load = None;
        self.session.software_background_retry_at = None;
        self.session.pasted_background_generation = Some(saved.generation);
        self.session.pasted_background_revision = Some(saved.revision);
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.is_active() {
            self.gpu.send(RenderCommand::SetBackground {
                path: Some(saved.path),
                opacity,
                replace: true,
                kind: BackgroundUpdateKind::Resolved {
                    pasted_generation: Some(saved.generation),
                },
            });
            return;
        }
        if let Some(presenter) = &mut self.startup.presenter {
            presenter.painter_mut().set_prepared_background(
                saved.path,
                opacity,
                saved.playback,
                saved.first,
                true,
            );
        }
        self.finish_software_background_update(opacity);
    }

    pub(crate) fn clear_pasted_background(&mut self) {
        self.session.wallpaper_paste = None;
        let generation = begin_wallpaper_clear();
        if let Err(error) =
            spawn_clear_pasted_backgrounds(self.render.event_proxy.clone(), generation)
        {
            warn!("could not start wallpaper clear worker: {error}");
            self.fire_ui_bell();
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_pasted_background_with(
        &mut self,
        clear_files: impl FnOnce(u64) -> std::io::Result<Option<u64>> + Send + 'static,
    ) {
        self.session.wallpaper_paste = None;
        let generation = begin_wallpaper_clear();
        if let Err(error) = spawn_clear_pasted_backgrounds_with(
            self.render.event_proxy.clone(),
            generation,
            clear_files,
        ) {
            warn!("could not start wallpaper clear worker: {error}");
            self.fire_ui_bell();
        }
    }

    pub(crate) fn restore_configured_background(
        &mut self,
        generation: u64,
    ) {
        self.session.wallpaper_clear_generation =
            self.session.wallpaper_clear_generation.max(generation);
        // A paste worker result can be processed before a clear broadcast
        // arrives.
        if self
            .session
            .pasted_background_generation
            .is_some_and(|saved| saved > generation)
        {
            return;
        }
        self.update_background(
            self.session.config.background_image.clone(),
            false,
            #[cfg(feature = "hardware-accelerated")]
            BackgroundUpdateKind::Clear {
                clear_generation: generation,
            },
        );
        self.session.pasted_background_generation = None;
        self.session.pasted_background_revision = None;
    }

    fn update_background(
        &mut self,
        path: Option<PathBuf>,
        replace: bool,
        #[cfg(feature = "hardware-accelerated")] kind: BackgroundUpdateKind,
    ) {
        let opacity = self.session.config.background_opacity;
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.is_active() {
            self.gpu.send(RenderCommand::SetBackground {
                path,
                opacity,
                replace,
                kind,
            });
            return;
        }
        self.start_software_background_load(path, opacity, replace);
    }

    pub(crate) fn handle_terminal_bell(
        &mut self,
        tab_id: ViewId,
    ) {
        if !self.visible_pane_ids().contains(&tab_id) {
            return;
        }
        match self.session.config.bell {
            BellMode::Off => {}
            BellMode::Visual => self.fire_ui_bell(),
            BellMode::Urgent => {
                if let Some(window) = &self.window {
                    window.request_user_attention(Some(
                        winit::window::UserAttentionType::Informational,
                    ));
                }
            }
        }
    }

    pub(crate) fn fire_ui_bell(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if self.gpu.send(RenderCommand::Bell) {
            return;
        }
        if let Some(presenter) = &mut self.startup.presenter {
            presenter.painter_mut().bell(Instant::now());
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    // -- Child exit & tab removal -------------------------------------------

    pub(crate) fn drain_child_exit_notifications(&mut self) {
        // Defer child exits while an uncommitted tab transfer is still awaiting
        // this window's first frame, so recovery back to the source window
        // cannot lose the tab. Ordinary startup windows still exit normally.
        if self.session.awaiting_transfer_presentation {
            return;
        }
        loop {
            let next = self.session.tabs.iter().position(|tab| {
                if !tab.route.exited.load(Ordering::Acquire)
                    || tab.route.output_end.get().is_none()
                    || tab.route.reported_exit.load(Ordering::Acquire)
                    || self.input.closing_tabs.contains(&tab.id)
                {
                    return false;
                }
                if tab.route.retain_on_exit {
                    return true;
                }
                if self.session.tabs.len() == 1
                    && (self.session.close.blocks_child_exit()
                        || self.session.tab_launches.has_pending()
                        || self.session.pending_departures > 0)
                {
                    return false;
                }
                true
            });
            let Some(idx) = next else {
                break;
            };
            let tab_id = self.session.tabs[idx].id;
            if self.session.tabs[idx]
                .route
                .reported_exit
                .swap(true, Ordering::AcqRel)
            {
                continue;
            }
            self.handle_child_exited(tab_id);
        }
    }

    fn handle_child_exited(
        &mut self,
        tab_id: ViewId,
    ) {
        let Some(idx) = self.session.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let route = &self.session.tabs[idx].route;
        if route.retain_on_exit {
            let status = route
                .exit_status
                .lock()
                .clone()
                .unwrap_or_else(|| "status unavailable".into());
            super::interaction::show_toast(self, format!("Command exited: {status}"));
            return;
        }
        if self.session.tabs.len() == 1 {
            self.request_close_window_sync(None);
            return;
        }
        let (_, removal) = self.take_tab(idx, true);
        self.sync_after_tabs_removed(idx, removal);
    }

    pub(crate) fn close_tab_group(
        &mut self,
        tab_id: TabId,
    ) {
        let views = self.session.splits.panes_in_tab(tab_id);
        if views.is_empty() {
            return;
        }
        let fallback_idx = self
            .session
            .splits
            .tabs()
            .iter()
            .position(|tab| tab.tab_id == tab_id)
            .unwrap_or(0);
        let mut last_removal = PaneRemoval::NotFound;
        for idx in (0..self.session.tabs.len()).rev() {
            if views.contains(&self.session.tabs[idx].id) {
                let (_, removal) = self.take_tab(idx, true);
                last_removal = removal;
            }
        }
        self.sync_after_tabs_removed(fallback_idx, last_removal);
    }

    pub(crate) fn close_tab_at(
        &mut self,
        tab_idx: usize,
    ) {
        if tab_idx >= self.session.tabs.len() {
            return;
        }
        let (_, removal) = self.take_tab(tab_idx, true);
        self.sync_after_tabs_removed(tab_idx, removal);
    }

    pub(crate) fn take_tab(
        &mut self,
        idx: usize,
        close_endpoint: bool,
    ) -> (Tab, PaneRemoval) {
        let tab = self.session.tabs.remove(idx);
        let removal = self.session.splits.remove_pane(tab.id);
        let closed_tab = match removal {
            PaneRemoval::RemovedTab { tab_id, .. } => Some(tab_id),
            PaneRemoval::RemovedFromSplit { .. } | PaneRemoval::NotFound => None,
        };
        tab.clear_presentation_owner();
        tab.route.view.lock().gpu_wake = None;
        tab.route
            .set_snapshot_foreground(true, &tab.snapshot_output);
        self.session.script_presentation.forget_tab(tab.id);
        if close_endpoint {
            self.take_input_endpoint(tab.id, closed_tab);
            self.session.reclaim_allocator = true;
        }
        (tab, removal)
    }

    pub(crate) fn sync_after_tabs_removed(
        &mut self,
        fallback_idx: usize,
        removal: PaneRemoval,
    ) {
        if self.session.tabs.is_empty() {
            self.sync_input_state();
            self.sync_gpu_scene();
            self.sync_active_input_tab();
            self.exit_if_no_tabs_or_launches();
            self.request_frame_after_session_change();
            return;
        }
        if !self
            .session
            .tabs
            .iter()
            .any(|tab| tab.id == self.session.active_tab_id)
        {
            let split_focus = match removal {
                PaneRemoval::RemovedFromSplit { new_focus, .. }
                    if self.session.tabs.iter().any(|tab| tab.id == new_focus) =>
                {
                    Some(new_focus)
                }
                PaneRemoval::RemovedTab { tab_index, .. }
                    if self.session.splits.tab_count() > 0 =>
                {
                    let next_idx = tab_index.min(self.session.splits.tab_count() - 1);
                    Some(self.session.splits.tabs()[next_idx].focused_pane())
                }
                _ if self.session.splits.tab_count() > 0 => {
                    let next_idx = fallback_idx.min(self.session.splits.tab_count() - 1);
                    Some(self.session.splits.tabs()[next_idx].focused_pane())
                }
                _ => None,
            };
            self.session.active_tab_id = split_focus
                .filter(|id| self.session.tabs.iter().any(|tab| tab.id == *id))
                .unwrap_or_else(|| {
                    let new_idx = fallback_idx.min(self.session.tabs.len() - 1);
                    self.session.tabs[new_idx].id
                });
        }
        if let PaneRemoval::RemovedFromSplit { tab_id, .. } = removal {
            self.sync_tab_host_resize_permissions(tab_id);
        }
        self.session.splits.focus_pane(self.session.active_tab_id);
        self.reconcile_active_tab_grid();
        self.sync_active_input_tab();
        self.sync_active_script_and_title();
        self.request_frame_after_session_change();
    }

    pub(crate) fn sync_active_input_tab(&mut self) {
        if self.input.pending_tab_focus.is_none() {
            let active = self.active_session_tab().map(|tab| tab.id);
            super::events::activate_input_tab(self, active);
        }
    }

    pub(crate) fn exit_if_no_tabs_or_launches(&mut self) {
        if self.session.tabs.is_empty()
            && self.session.pending_departures == 0
            && self.session.pending_replay_opens == 0
            && !self.session.tab_launches.has_pending()
        {
            self.mark_should_exit();
        }
    }

    pub(crate) fn mark_should_exit(&mut self) {
        if !self.session.should_exit {
            self.session.should_exit = true;
            self.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::CloseWindow(Ok(())));
        }
    }

    // -- Synchronous cross-window tab transfers -----------------------------

    pub(crate) fn detach_tab_for_move(
        &mut self,
        tab_id: TabId,
    ) -> Option<DetachedTransfer> {
        if self.session.close.recordings_pending() || self.session.close.quit_pending() {
            return None;
        }
        let tab_idx = self
            .session
            .splits
            .tabs()
            .iter()
            .position(|tab| tab.tab_id == tab_id)?;
        let pane_ids = self.session.splits.tabs()[tab_idx].panes();
        if !pane_ids
            .iter()
            .all(|pane_id| self.session.tabs.iter().any(|tab| tab.id == *pane_id))
        {
            return None;
        }
        if !self.session.pending_config_tabs.is_empty() {
            self.flush_pending_config_for_panes(&pane_ids);
        }
        self.session.pending_departures += 1;
        let next_tab_id = self
            .session
            .splits
            .tabs()
            .get(tab_idx + 1)
            .map(|tab| tab.tab_id);
        let was_active = self
            .session
            .splits
            .tab_id_for_pane(self.session.active_tab_id)
            == Some(tab_id);
        let restore = TabRestore {
            before: next_tab_id,
            was_active,
        };
        let (_, split_tab) = self.session.splits.remove_tab(tab_id).unwrap();
        let mut panes = Vec::with_capacity(pane_ids.len());
        let mut endpoints = Vec::with_capacity(pane_ids.len());
        for &pane_id in &pane_ids {
            if let Some(index) = self.session.tabs.iter().position(|tab| tab.id == pane_id) {
                let tab = self.session.tabs.remove(index);
                tab.clear_presentation_owner();
                *tab.route.view.lock() = SessionView {
                    host_wake: Arc::default(),
                    gpu_wake: None,
                };
                tab.route
                    .set_snapshot_foreground(true, &tab.snapshot_output);
                self.session.script_presentation.forget_tab(tab.id);
                panes.push(tab);
            }
            if let Some(endpoint) = self.take_input_endpoint(pane_id, Some(tab_id)) {
                endpoints.push((pane_id, endpoint));
            }
        }
        self.sync_after_tabs_removed(
            tab_idx,
            PaneRemoval::RemovedTab {
                tab_id,
                tab_index: tab_idx,
            },
        );
        Some(DetachedTransfer {
            group: TabGroup { split_tab, panes },
            endpoints,
            restore,
        })
    }

    pub(crate) fn detach_unpresented_tab(
        &mut self,
        tab_id: TabId,
    ) -> Option<(TabGroup, Vec<(ViewId, InputEndpoint)>)> {
        if self.is_launch_presented() {
            return None;
        }
        let pane_ids = self.session.splits.panes_in_tab(tab_id);
        if pane_ids.is_empty() {
            return None;
        }
        if !self.session.pending_config_tabs.is_empty() {
            self.flush_pending_config_for_panes(&pane_ids);
        }
        let (tab_idx, split_tab) = self.session.splits.remove_tab(tab_id)?;
        let pane_ids = split_tab.panes();
        let mut panes = Vec::with_capacity(pane_ids.len());
        let mut endpoints = Vec::with_capacity(pane_ids.len());
        for &pane_id in &pane_ids {
            if let Some(index) = self.session.tabs.iter().position(|tab| tab.id == pane_id) {
                let tab = self.session.tabs.remove(index);
                tab.clear_presentation_owner();
                *tab.route.view.lock() = SessionView {
                    host_wake: Arc::default(),
                    gpu_wake: None,
                };
                tab.route
                    .set_snapshot_foreground(true, &tab.snapshot_output);
                self.session.script_presentation.forget_tab(tab.id);
                panes.push(tab);
            }
            if let Some(endpoint) = self.take_input_endpoint(pane_id, Some(tab_id)) {
                endpoints.push((pane_id, endpoint));
            }
        }
        self.session.awaiting_transfer_presentation = false;
        self.sync_after_tabs_removed(
            tab_idx,
            PaneRemoval::RemovedTab {
                tab_id,
                tab_index: tab_idx,
            },
        );
        self.drain_child_exit_notifications();
        if panes.len() == pane_ids.len() && endpoints.len() == pane_ids.len() {
            Some((TabGroup { split_tab, panes }, endpoints))
        } else {
            None
        }
    }

    pub(crate) fn attach_moved_tab_sync(
        &mut self,
        mut group: TabGroup,
        endpoints: Vec<(ViewId, InputEndpoint)>,
        before: Option<TabId>,
        focus_generation: Option<u64>,
    ) -> bool {
        let tab_id = group.split_tab.tab_id;
        if group.panes.is_empty() {
            return false;
        }
        let was_empty = self.session.tabs.is_empty();
        let focused_view = group.focused_pane();
        let idx = before
            .and_then(|anchor| self.session.splits.panes_in_tab(anchor).into_iter().next())
            .and_then(|anchor_view| {
                self.session
                    .tabs
                    .iter()
                    .position(|tab| tab.id == anchor_view)
            })
            .unwrap_or(self.session.tabs.len());
        if !self
            .session
            .splits
            .insert_split_tab(group.split_tab, before)
        {
            return false;
        }
        let host_wake = self.session.host_wake.clone();
        let gpu_wake = self.gpu_wake_clone();
        for attached in &mut group.panes {
            attached.window_sync_epoch = None;
            attached.synced_grid = None;
            attached.bind_presentation_owner();
            attached.route.set_view(
                SessionView {
                    host_wake: host_wake.clone(),
                    gpu_wake: gpu_wake.clone(),
                },
                &attached.snapshot_output,
            );
        }
        let pane_count = group.panes.len();
        if !self.is_launch_presented() {
            self.session.awaiting_transfer_presentation = true;
        }
        self.session.tabs.splice(idx..idx, group.panes);
        for (view_id, endpoint) in endpoints {
            self.input.endpoints.insert(view_id, endpoint);
        }
        let latest = config_snapshot();
        for attached in &self.session.tabs[idx..idx + pane_count] {
            grid::apply_tab_settings(attached, &latest, latest.allows_scrollback_trim());
        }
        let generation = self.render.input_state.lock().tab_focus_generation;
        let activate = was_empty || focus_generation == Some(generation);
        if activate {
            self.session.active_tab_id = focused_view;
            self.session.splits.focus_pane(focused_view);
        }
        let grid_size = self.current_window_grid_size();
        let visible_after_attach =
            if self.session.active_tab_id == focused_view && grid_size.is_some() {
                self.session.splits.visible_panes_for_pane(focused_view)
            } else {
                Vec::new()
            };
        for attached in &self.session.tabs[idx..idx + pane_count] {
            if !visible_after_attach.contains(&attached.id) {
                update_terminal_cell_dimensions(attached, &self.session.font_system);
            }
        }
        self.sync_tab_host_resize_permissions(tab_id);
        if self.session.active_tab_id == focused_view {
            self.reconcile_active_tab_grid();
        } else {
            self.sync_input_state();
            self.sync_gpu_scene();
        }
        self.finish_attached_tab(tab_id, focused_view, activate.then_some(generation));
        self.sync_active_script_and_title();
        self.request_frame_after_session_change();
        true
    }

    pub(crate) fn finish_tab_departure(&mut self) {
        self.session.pending_departures = self.session.pending_departures.saturating_sub(1);
        self.exit_if_no_tabs_or_launches();
        self.drain_child_exit_notifications();
    }

    // -- Config reload ------------------------------------------------------

    pub(crate) fn apply_config_change(
        &mut self,
        change: ConfigChange,
    ) {
        if change.settings_changed {
            let snapshot = config_snapshot();
            self.apply_config(
                (*snapshot.settings).clone(),
                snapshot.allows_scrollback_trim(),
            );
        } else {
            if change.scripts_changed {
                self.reload_scripts();
            }
            if change.catalogs_changed {
                self.apply_completion_catalog(config().command_editor.command_completions.clone());
            }
        }
    }

    fn reload_scripts(&mut self) {
        self.session
            .script_presentation
            .reload(&self.session.config, self.session.host_wake.clone());
        #[cfg(feature = "hardware-accelerated")]
        self.gpu.send(RenderCommand::InvalidateFrame);
        self.sync_active_script_and_title();
    }

    fn apply_completion_catalog(
        &mut self,
        completions: Arc<[config41::CommandCompletionConfig]>,
    ) {
        if self.session.config.command_editor.command_completions == completions {
            return;
        }
        self.session.config.command_editor.command_completions = completions.clone();
        {
            let mut input = self.render.input_state.lock();
            Arc::make_mut(&mut input.command_editor_config).command_completions = completions;
            input.invalidate_command_editor_completion_views();
        }
        self.on_editor_config_changed();
    }

    pub(crate) fn apply_config(
        &mut self,
        mut next: Config,
        allow_scrollback_trim: bool,
    ) {
        let editor_sync =
            if self.session.config.command_editor.enabled != next.command_editor.enabled {
                CommandEditorConfigSync::ApplyConfiguredEnabled
            } else {
                CommandEditorConfigSync::PreserveRuntimeEnabled
            };
        let editor_changed = self.session.config.command_editor != next.command_editor;
        let gutter_changed = self.session.config.gutter != next.gutter;
        let panes_layout_changed =
            self.session.config.panes.divider_width != next.panes.divider_width;
        let permissions_changed =
            self.session.config.feature_permissions != next.feature_permissions;
        let panes_visual_changed =
            (self.session.config.panes.inactive_dim - next.panes.inactive_dim).abs() > f32::EPSILON;
        let font_layout_changed = next.fonts != self.session.config.fonts
            || (next.font_size - self.session.config.font_size).abs() > f32::EPSILON
            || next.font_supersampling != self.session.config.font_supersampling;
        let background_changed = next.background_image != self.session.config.background_image
            || (next.background_opacity - self.session.config.background_opacity).abs()
                > f32::EPSILON
            || (next.background_opacity == 0.0) != (self.session.config.background_opacity == 0.0);
        let shaders_changed = next.shaders != self.session.config.shaders
            || next
                .shaders
                .iter()
                .any(|shader| matches!(shader, config41::ShaderSource::Path(_)));

        self.warn_about_restart_settings(&next);
        let startup_render_settings = RenderRestartSettings::from_config(&self.session.config);
        startup_render_settings.apply_to(&mut next);
        next.dpi_scale = self.session.config.dpi_scale;
        self.session.config = next;

        let visible = self.visible_pane_ids();
        let previous_pending: std::collections::HashMap<ViewId, Option<u32>> =
            self.session.pending_config_tabs.drain(..).collect();
        for tab in &self.session.tabs {
            let approved_trim_limit = if allow_scrollback_trim {
                Some(self.session.config.scrollback_lines)
            } else {
                previous_pending
                    .get(&tab.id)
                    .copied()
                    .flatten()
                    .map(|approved| approved.max(self.session.config.scrollback_lines))
            };
            if visible.contains(&tab.id) {
                let is_split = self.session.splits.is_pane_split(tab.id);
                grid::apply_tab_settings_for_pane(
                    tab,
                    &self.session.config,
                    approved_trim_limit,
                    is_split,
                );
            } else {
                if permissions_changed {
                    let is_split = self.session.splits.is_pane_split(tab.id);
                    grid::apply_tab_permissions(tab, &self.session.config, is_split);
                }
                self.session
                    .pending_config_tabs
                    .push_back((tab.id, approved_trim_limit));
            }
        }
        if !self.session.pending_config_tabs.is_empty() {
            self.session.host_wake.notify();
        }
        self.reload_scripts();
        self.sync_input_state_with_editor_config(editor_sync);
        if editor_changed {
            self.on_editor_config_changed();
        }
        if gutter_changed && !self.session.config.gutter {
            let popup = self.render.input_state.lock().gutter_popup.take();
            if let Some(popup) = popup
                && let Some(tab) = self.session.tabs.iter().find(|tab| tab.id == popup.view_id)
            {
                tab.terminal.lock().clear_selection();
                tab.terminal_thread.wake.notify_one();
            }
        }

        // Resize once with both changes to avoid reflowing through a narrower
        // grid.
        if font_layout_changed {
            self.session.initial_font_fit = InitialFontFit::Inactive;
            self.session.font_system.reload(
                self.session.config.fonts.clone(),
                self.session.config.font_size,
                self.session.config.font_supersampling,
            );
            let wake = self.session.host_wake.clone();
            self.session
                .font_system
                .wake_when_fonts_ready_with(Arc::new(move || wake.notify()));
            self.sync_tab_font_dimensions();
            self.push_fonts_to_presenters();
        } else if gutter_changed || panes_layout_changed {
            self.notify_window_grid_changed();
        }
        if panes_visual_changed {
            #[cfg(feature = "hardware-accelerated")]
            self.gpu.send(RenderCommand::InvalidateFrame);
            self.request_frame_after_session_change();
        }
        self.sync_software_layout();
        self.sync_gpu_scene();
        if background_changed {
            // Intentional policy: config reloads resolve against this process's
            // non-blocking in-memory wallpaper cache rather than scanning the
            // data directory on every config edit. External wallpaper changes
            // from another term41 process are picked up on the next window
            // preparation.
            self.apply_resolved_background();
        }
        if shaders_changed {
            #[cfg(feature = "hardware-accelerated")]
            if self.gpu.is_active() {
                self.gpu.send(RenderCommand::SetShaders(
                    self.session.config.shaders.clone(),
                ));
            } else if !self.session.config.shaders.is_empty() && self.startup.software_only {
                warn!(
                    "shaders require hardware acceleration; ignoring configured shaders in \
                     software rendering"
                );
            }
            #[cfg(not(feature = "hardware-accelerated"))]
            if !self.session.config.shaders.is_empty() {
                warn!(
                    "shaders require hardware acceleration; ignoring configured shaders in \
                     software rendering"
                );
            }
        }
    }

    fn drain_pending_config_tabs(
        &mut self,
        max_tabs: usize,
    ) {
        let mut applied = 0;
        while applied < max_tabs
            && let Some((pane_id, approved_trim_limit)) =
                self.session.pending_config_tabs.pop_front()
        {
            let Some(tab) = self.session.tabs.iter().find(|tab| tab.id == pane_id) else {
                continue;
            };
            let is_split = self.session.splits.is_pane_split(pane_id);
            grid::apply_tab_settings_for_pane(
                tab,
                &self.session.config,
                approved_trim_limit,
                is_split,
            );
            applied += 1;
        }
        if !self.session.pending_config_tabs.is_empty() {
            self.session.host_wake.notify();
        }
    }

    fn flush_pending_config_for_panes(
        &mut self,
        panes: &[ViewId],
    ) {
        let mut remaining =
            std::collections::VecDeque::with_capacity(self.session.pending_config_tabs.len());
        while let Some((pane_id, approved_trim_limit)) =
            self.session.pending_config_tabs.pop_front()
        {
            if panes.contains(&pane_id) {
                if let Some(tab) = self.session.tabs.iter().find(|tab| tab.id == pane_id) {
                    let is_split = self.session.splits.is_pane_split(pane_id);
                    grid::apply_tab_settings_for_pane(
                        tab,
                        &self.session.config,
                        approved_trim_limit,
                        is_split,
                    );
                }
            } else {
                remaining.push_back((pane_id, approved_trim_limit));
            }
        }
        self.session.pending_config_tabs = remaining;
    }

    pub(crate) fn apply_resolved_background(&mut self) {
        let (path, generation, revision) = effective_background(&self.session.config).into_parts();
        let replace = revision.is_some() && revision != self.session.pasted_background_revision;
        self.update_background(
            path,
            replace,
            #[cfg(feature = "hardware-accelerated")]
            BackgroundUpdateKind::Resolved {
                pasted_generation: generation,
            },
        );
        self.session.pasted_background_generation = generation;
        self.session.pasted_background_revision = revision;
    }

    fn on_editor_config_changed(&mut self) {
        for endpoint in self.input.endpoints.values_mut() {
            endpoint.shell_editor.editor.invalidate_completions();
        }
        self.render
            .input_state
            .lock()
            .invalidate_command_editor_completion_views();
        super::command_runtime::refresh_command_editor_view(self);
    }

    fn warn_about_restart_settings(
        &mut self,
        next: &Config,
    ) {
        if next.dpi_scale != self.session.requested_dpi_scale {
            warn!(
                "config: dpi_scale changed ({:?} to {:?}); restart to apply",
                self.session.requested_dpi_scale, next.dpi_scale
            );
            self.session.requested_dpi_scale = next.dpi_scale;
        }
        let requested = &mut self.session.requested_render_settings;
        if (next.opacity - requested.opacity).abs() > f32::EPSILON {
            warn!(
                "config: opacity changed ({} to {}); restart to apply",
                requested.opacity, next.opacity
            );
            requested.opacity = next.opacity;
        }
        if next.background_blur.is_enabled()
            && next.background_blur != self.session.config.background_blur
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

    // -- InputState mirroring (kept until Commit 4 shrinks InputState) ------

    pub(crate) fn sync_input_state(&mut self) {
        self.sync_snapshot_visibility();
        self.sync_input_state_with_editor_config(CommandEditorConfigSync::PreserveRuntimeEnabled);
    }

    fn sync_snapshot_visibility(&self) {
        let visible = self.visible_pane_ids();
        for tab in &self.session.tabs {
            tab.route
                .set_snapshot_foreground(visible.contains(&tab.id), &tab.snapshot_output);
        }
    }

    fn sync_input_state_with_editor_config(
        &mut self,
        editor_sync: CommandEditorConfigSync,
    ) {
        let tab_order = self.session.splits.tab_ids();
        let active_tab_bar_id = self
            .session
            .splits
            .tab_id_for_pane(self.session.active_tab_id);
        let visible_panes = self.visible_pane_ids();
        let active_split_layout = self.active_split_layout();
        let mut input_state = self.render.input_state.lock();
        input_state.keybindings = self.session.config.keybindings.clone();
        input_state.set_detect_urls(self.session.config.detect_urls);
        let new_config = synced_command_editor_config(
            &self.session.config.command_editor,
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
        let cell_width = self.session.font_system.cell_width();
        let cell_height = self.session.font_system.cell_height();
        let gutter_width = if self.session.config.gutter {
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
            || (input_state.tab_count == 0) != tab_order.is_empty()
        {
            input_state.invalidate_consent_presentations();
        }
        input_state.tab_count = tab_order.len();
        input_state.tab_order = tab_order;
        input_state.splits = self.session.splits.clone();
        input_state.active_tab_bar_id = active_tab_bar_id;
        input_state.active_split_layout = active_split_layout;
        input_state.visible_panes = visible_panes;
        input_state.pane_divider_width = self.session.config.panes.divider_width;
        input_state.inactive_pane_dim = self.session.config.panes.inactive_dim;
        input_state.cell_width = cell_width;
        input_state.cell_height = cell_height;
        input_state.gutter_width = gutter_width;
    }

    pub(crate) fn take_reclaim_allocator(&mut self) -> bool {
        std::mem::take(&mut self.session.reclaim_allocator)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn install_test_tabs(
        &mut self,
        tabs: Vec<Tab>,
    ) {
        let with_ids = tabs
            .into_iter()
            .map(|tab| (crate::session::next_tab_id(), tab))
            .collect();
        self.install_test_tabs_with_ids(with_ids);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn install_test_tabs_with_ids(
        &mut self,
        tabs: Vec<(TabId, Tab)>,
    ) {
        let host_wake = self.session.host_wake.clone();
        let gpu_wake = self.gpu_wake_clone();
        for (tab_id, mut tab) in tabs {
            tab.bind_presentation_owner();
            tab.route.set_view(
                SessionView {
                    host_wake: host_wake.clone(),
                    gpu_wake: gpu_wake.clone(),
                },
                &tab.snapshot_output,
            );
            self.session.splits.add_single_tab(tab_id, tab.id, None);
            self.session.tabs.push(tab);
        }
        if let Some(first) = self.session.tabs.first() {
            self.session.active_tab_id = first.id;
            self.session.splits.focus_pane(first.id);
        }
        self.reconcile_active_tab_grid();
        self.sync_active_input_tab();
    }
}
