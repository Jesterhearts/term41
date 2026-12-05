mod command_editor_config;
pub(crate) mod grid;
mod input_encoding;
mod pasted_background;
pub(crate) mod script_status;
pub(crate) mod sticky_prompt;
mod tab_ui;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Instant;

use clip41::Clipboard;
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
pub(crate) use renderer41::gutter_popup_origin;
use renderer41::ime_cursor_rect;
pub(crate) use renderer41::permission_modal_button_at;
use terminal41::settings;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::app::WindowProxy;
use crate::renderer::command_editor_config::CommandEditorConfigSync;
use crate::renderer::command_editor_config::synced_command_editor_config;
use crate::renderer::grid::resize_tab_to_grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
pub(crate) use crate::renderer::input_encoding::KittyInput;
pub(crate) use crate::renderer::input_encoding::KittyKeyEventType;
pub(crate) use crate::renderer::input_encoding::ctrl_byte;
pub(crate) use crate::renderer::input_encoding::kitty_encode_ime_commit;
pub(crate) use crate::renderer::input_encoding::kitty_encode_input;
pub(crate) use crate::renderer::input_encoding::legacy_encode_named;
pub(crate) use crate::renderer::input_encoding::legacy_encode_numpad_character;
use crate::renderer::pasted_background::clear_pasted_backgrounds;
pub(crate) use crate::renderer::pasted_background::effective_bg_path;
use crate::renderer::pasted_background::encode_png_rgba;
use crate::renderer::pasted_background::find_pasted_background;
use crate::renderer::pasted_background::pasted_background_dir;
use crate::renderer::pasted_background::pasted_background_path;
use crate::renderer::script_status::SoftwareScriptOutput;
pub(crate) use crate::renderer::tab_ui::move_tab;
use crate::renderer::tab_ui::other_tab_ids;
use crate::scripting::ScriptInput;
use crate::scripting::ScriptOutput;
use crate::scripting::ScriptRuntime;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::window_host::ActionOwner;
use crate::window_host::InputState;
use crate::window_host::Tab;
use crate::window_host::TabId;
use crate::window_host::TabTransfer;
use crate::window_host::WindowMessage;
use crate::window_host::action_owner;
use crate::window_host::report_unhandled_action;

cfg_if::cfg_if! {
    if #[cfg(feature = "hardware-accelerated")] {
        use std::time::Duration;

        use renderer_hw41::{Renderer, WindowControls};
        use renderer41::{
            CURSOR_BLINK_HALF_PERIOD, TAB_SPARK_INTERVAL, activity_animates,
            should_suspend_terminal_area,
        };
        use terminal41::VisibleImage;
        use tracing::debug_span;

        use crate::renderer::script_status::apply_script_status_line;
        use crate::window_host::command_editor_view_for_input_tab;
    }
}

#[cfg(feature = "hardware-accelerated")]
const FRAME_DURATION: Duration = Duration::from_millis(1000 / 60);

// ---------------------------------------------------------------------------
// RenderEvent — window thread → render thread (via cueue ring buffer)
// ---------------------------------------------------------------------------

/// Event sent from the window thread to the render thread through a cueue
/// SPSC ring buffer. Must be `Default` (for cueue slot initialization).
/// Only contains types that are small or cheap to clone — the heavyweight
/// `(Arc<Window>, OwnedDisplayHandle)` for renderer init is sent through a
/// separate one-shot mpsc channel.
#[derive(Clone, Debug, Default)]
pub enum RenderEvent {
    #[default]
    None,
    Bell(TabId),
    Resized {
        width: u32,
        height: u32,
    },
    Action(Action),
    SpawnNewTab {
        cwd: Option<PathBuf>,
    },
    SetActiveTab(usize),
    ReorderTab {
        tab_id: TabId,
        to_idx: usize,
    },
    CloseTab(TabId),
    CloseOtherTabs(TabId),
    /// The window's DPI scale factor changed (e.g. moved to a different
    /// monitor). The render thread rescales font metrics and re-rasterizes
    /// glyphs.
    ScaleFactorChanged {
        scale_factor: f64,
    },
}

pub struct RenderHost {
    #[cfg(feature = "hardware-accelerated")]
    renderer: Option<Renderer>,
    event_rx: cueue::Reader<RenderEvent>,
    transfer_rx: mpsc::Receiver<TabTransfer>,
    config_reload: Arc<AtomicBool>,
    proxy: WindowProxy,

    tabs: Vec<Tab>,
    pending_departures: usize,
    startup_complete: bool,
    active_tab_id: TabId,
    launch_directory: Option<PathBuf>,
    launch_environment: Option<LaunchEnvironment>,
    font_system: FontSystem,

    config: Config,

    applied_title: Option<String>,
    scripts: ScriptRuntime,
    last_script_input: Option<ScriptInput>,
    last_script_status_text: Option<String>,
    script_status_generation: u64,
    last_script_error: Option<String>,
    last_software_script: Option<SoftwareScriptOutput>,
    #[cfg(feature = "hardware-accelerated")]
    last_rendered_tab_id: Option<TabId>,
    #[cfg(feature = "hardware-accelerated")]
    last_visible_images: Vec<VisibleImage>,

    /// Last known window size in physical pixels. Updated on Resized events.
    window_size: (u32, u32),
    /// Monotonic counter for real window/grid changes. Tabs record the last
    /// epoch they were resized to so activation can reconcile stale tabs.
    window_resize_epoch: u64,

    /// Window handle, persisted after the first frame so IME requests
    /// (`set_ime_cursor_area`) can be issued from event handlers.
    window: Option<Arc<Window>>,
    render_thread_handle: Arc<OnceLock<Thread>>,

    /// Last pixel position/size we handed to `set_ime_cursor_area`. Used to
    /// skip redundant calls — winit queues each one to the main thread, so
    /// hammering it every frame would churn without value.
    ime_cursor_area: Option<(f32, f32, f32, f32)>,

    /// Window-level clipboard, separate from the per-tab terminal
    /// clipboards (which exist so OSC 52 sets are scoped per-tab). Used
    /// by `PasteAsBackground` to read image data from the system
    /// clipboard regardless of which tab is active.
    clipboard: Clipboard,
    input_state: Arc<Mutex<InputState>>,

    should_exit: bool,
}

// ---------------------------------------------------------------------------
// PTY processing runs on a separate thread. Each byte chunk is parsed and
// applied under the terminal lock; effects are delivered after releasing it.
// ---------------------------------------------------------------------------

impl RenderHost {
    pub fn new(
        event_rx: cueue::Reader<RenderEvent>,
        transfer_rx: mpsc::Receiver<TabTransfer>,
        config_reload: Arc<AtomicBool>,
        proxy: WindowProxy,
        font_system: FontSystem,
        config: Config,
        input_state: Arc<Mutex<InputState>>,
        render_thread_handle: Arc<OnceLock<Thread>>,
        initial_tab_id: TabId,
        launch_directory: Option<PathBuf>,
        launch_environment: Option<LaunchEnvironment>,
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
            pending_departures: 0,
            startup_complete: false,
            active_tab_id: initial_tab_id,
            launch_directory,
            launch_environment,
            font_system,
            config,
            applied_title: None,
            scripts,
            last_script_input: None,
            last_script_status_text: None,
            script_status_generation: 1,
            last_script_error: None,
            last_software_script: None,
            #[cfg(feature = "hardware-accelerated")]
            last_rendered_tab_id: None,
            #[cfg(feature = "hardware-accelerated")]
            last_visible_images: Vec::new(),
            window_size: (0, 0),
            window_resize_epoch: 0,
            window: None,
            render_thread_handle,
            ime_cursor_area: None,
            clipboard: Clipboard::new(),
            input_state,
            should_exit: false,
        }
    }

    // -- Main loop ----------------------------------------------------------

    pub fn run(
        &mut self,
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        startup_release_rx: mpsc::Receiver<Vec<Tab>>,
        start_time: Instant,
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
        self.handle_resize();

        cfg_if::cfg_if! {
            if #[cfg(feature = "hardware-accelerated")] {
                self.run_hardware_loop(window, display, startup_release_rx, start_time)
            } else {
                let _ = (display, start_time);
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
    ) -> Result<(), &'static str> {
        let mut frames = 0u64;
        let mut first_frame = true;
        let mut last_frame_time = Instant::now();

        // Phase 2: frame loop.
        loop {
            if !first_frame {
                match self.next_render_wait(last_frame_time.elapsed()) {
                    Some(duration) => std::thread::park_timeout(duration),
                    None => std::thread::park(),
                }
            }
            last_frame_time = Instant::now();
            first_frame = false;

            self.sync_loaded_font_metrics();

            if self.renderer.is_none() {
                let prepared = tracing::debug_span!("prepare_renderer").in_scope(|| {
                    pollster::block_on(Renderer::prepare(
                        display.clone(),
                        self.config.power_preference,
                        effective_bg_path(&self.config),
                        self.config.background_opacity,
                        self.startup_snapshot_size(),
                        window.inner_size(),
                    ))
                });
                let Some(prepared_renderer) = prepared else {
                    // Nothing has been handed over yet, so the window thread
                    // still owns a working software presenter. Leave it in
                    // place instead of taking the session down with us.
                    error!("gpu: initialization failed; continuing with software rendering");
                    self.run_software_loop(&startup_release_rx);
                    return Ok(());
                };

                self.proxy.send_event(WindowMessage::ReleaseStartupSurface);
                let Ok(startup_tabs) = startup_release_rx.recv() else {
                    return Ok(());
                };
                // Surface the precedence rule once at startup so the user
                // isn't confused why their config edit appears to do
                // nothing — the pasted bg overrides until cleared.
                if let Some(pasted) = find_pasted_background()
                    && self.config.background_image.is_some()
                {
                    info!(
                        "background: pasted image at {} overrides config background_image; clear \
                         it via Ctrl+Shift+Backspace to revert",
                        pasted.display()
                    );
                }
                let renderer = tracing::debug_span!("create_renderer").in_scope(|| {
                    Renderer::from_prepared(
                        prepared_renderer,
                        window.clone(),
                        self.config.opacity,
                        self.config.gutter,
                        self.config.vsync,
                        start_time,
                    )
                });
                let Some(renderer) = renderer else {
                    // The startup surface was released to make room for this
                    // one, so there is no longer anything to fall back to.
                    return Err("gpu: cannot create a drawing surface");
                };
                self.renderer = Some(renderer);
                self.accept_startup_tabs(startup_tabs);
            }

            // Tab actions queued during startup need the initial tab in place.
            self.drain_render_events();
            self.drain_transfers();
            self.drain_child_exit_notifications();
            self.reload_config_if_requested();
            if self.should_exit || self.event_rx.is_abandoned() {
                break;
            }
            self.update_ime_cursor_area();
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
    fn run_software_loop(
        &mut self,
        startup_release_rx: &mpsc::Receiver<Vec<Tab>>,
    ) {
        self.proxy.send_event(WindowMessage::UseSoftwareRenderer);
        let Ok(tabs) = startup_release_rx.recv() else {
            return;
        };
        self.accept_startup_tabs(tabs);
        self.sync_software_layout();
        self.update_background(effective_bg_path(&self.config), false);

        loop {
            self.drain_render_events();
            self.drain_transfers();
            self.drain_child_exit_notifications();
            self.reload_config_if_requested();
            self.sync_loaded_font_metrics();

            if self.should_exit || self.event_rx.is_abandoned() {
                break;
            }

            self.update_ime_cursor_area();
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
            std::thread::park();
        }
    }

    fn drain_render_events(&mut self) {
        let events: Vec<RenderEvent> = self.event_rx.read_chunk().to_vec();
        self.event_rx.commit();
        for event in &events {
            if self.should_exit {
                break;
            }
            self.handle_render_event(event);
        }
    }

    fn accept_startup_tabs(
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

    fn drain_child_exit_notifications(&mut self) {
        while let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.route.exited.load(Ordering::Acquire))
        {
            self.handle_child_exited(tab.id);
        }
    }

    fn drain_transfers(&mut self) {
        while !self.should_exit
            && let Ok(transfer) = self.transfer_rx.try_recv()
        {
            match transfer {
                TabTransfer::Detach(id) => {
                    let tab = self.tabs.iter().position(|tab| tab.id == id).map(|idx| {
                        self.pending_departures += 1;
                        let tab = self.tabs.remove(idx);
                        self.sync_after_tab_removed(id, idx);
                        tab
                    });
                    self.proxy.send_event(WindowMessage::TabDetached(id, tab));
                }
                TabTransfer::Attach { tab, before } => {
                    let Some(tab) = tab.lock().take() else {
                        continue;
                    };
                    let id = tab.id;
                    let idx = before
                        .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
                        .unwrap_or(self.tabs.len());
                    if self.current_window_grid_size().is_none() {
                        update_terminal_cell_dimensions(&tab, &self.font_system);
                    }
                    self.tabs.insert(idx, tab);
                    self.active_tab_id = id;
                    self.recalculate_grid_size();
                    self.proxy.send_event(WindowMessage::TabAttached(id));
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

    fn reload_config_if_requested(&mut self) {
        if self.config_reload.swap(false, Ordering::Acquire) {
            self.reload_config();
        }
    }

    fn sync_loaded_font_metrics(&mut self) {
        if !self.font_system.sync_loaded_fonts() {
            return;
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
        let text_blink_wait = renderer.text_blink_wait();
        if renderer.visual_bell_active() || renderer.has_animated_background() {
            return text_blink_wait
                .into_iter()
                .chain(Some(FRAME_DURATION.saturating_sub(last_frame_duration)))
                .min();
        }
        let tab = self.active_tab()?;
        let output = tab.snapshot_output.lock();
        let snap = output.output_buffer();
        let cursor_wait = if snap.cursor.is_some() && snap.cursor_style.blink {
            Some(CURSOR_BLINK_HALF_PERIOD.saturating_sub(last_frame_duration))
        } else {
            None
        };
        drop(output);
        let spark_wait = (self.tab_bar_visible()
            && self.tabs.iter().any(|tab| {
                activity_animates(tab.snapshot_output.lock().output_buffer().activity.as_ref())
            }))
        .then(|| TAB_SPARK_INTERVAL.saturating_sub(last_frame_duration));
        let image_wait = self
            .last_visible_images
            .iter()
            .filter_map(|image| image.next_frame_in)
            .min()
            .map(|delay| delay.saturating_sub(last_frame_duration));
        cursor_wait
            .into_iter()
            .chain(text_blink_wait)
            .chain(image_wait)
            .chain(spark_wait)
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
            RenderEvent::None => {}
            RenderEvent::Bell(tab_id) => self.handle_bell(*tab_id),
            RenderEvent::Resized { width, height } => {
                self.window_size = (*width, *height);
                self.handle_resize();
            }
            RenderEvent::Action(action) => {
                self.run_action(*action);
            }
            RenderEvent::SpawnNewTab { cwd } => self.spawn_new_tab_in_dir(cwd.clone()),
            RenderEvent::SetActiveTab(tab_idx) => self.set_active_tab(*tab_idx),
            RenderEvent::ReorderTab { tab_id, to_idx } => {
                let Some(from_idx) = self.tabs.iter().position(|tab| tab.id == *tab_id) else {
                    return;
                };
                if move_tab(&mut self.tabs, from_idx, *to_idx) {
                    self.sync_input_state();
                }
            }
            RenderEvent::CloseOtherTabs(tab_id) => self.close_other_tabs(*tab_id),
            RenderEvent::CloseTab(tab_id) => {
                if let Some(idx) = self.tabs.iter().position(|tab| tab.id == *tab_id) {
                    self.close_tab(idx);
                }
            }
            RenderEvent::ScaleFactorChanged { scale_factor } => {
                self.handle_scale_factor_changed(*scale_factor);
            }
        }
    }

    /// Tell winit where the IME should anchor its candidate popup: the
    /// pixel rect of the terminal's current cursor cell. Skipped when the
    /// cursor is scrolled off-screen or hidden, and deduplicated against
    /// the last value so we don't queue a request every frame.
    fn update_ime_cursor_area(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(tab) = self.active_tab() else {
            return;
        };
        let gutter_px = if self.config.gutter {
            compute_gutter_width(self.font_system.cell_width)
        } else {
            0
        };
        let new_area = {
            let mut output = tab.snapshot_output.lock();
            let snap = output.read();
            let Some(cursor) = snap.cursor else {
                return;
            };
            ime_cursor_rect(
                &self.font_system,
                gutter_px,
                self.tab_bar_visible(),
                self.window_size.1,
                cursor,
                snap,
            )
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
            Action::NewTab => {
                self.spawn_new_tab();
            }
            Action::CloseActiveTab => {
                self.close_active_tab();
            }
            Action::CloseWindow => {
                for _ in 0..self.tabs.len() {
                    self.close_tab(0);
                }
                self.should_exit = true;
            }
            Action::NextTab => {
                self.switch_tab(1);
            }
            Action::PrevTab => {
                self.switch_tab(-1);
            }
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
        let Some(dir) = pasted_background_dir() else {
            warn!("paste-as-background: no data directory available on this platform");
            self.fire_ui_bell();
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            warn!(
                "paste-as-background: failed to create {}: {e}",
                dir.display()
            );
            self.fire_ui_bell();
            return;
        }

        // Try raw clipboard bytes first — preserves GIF animation that
        // arboard's decoded-RGBA path would flatten to a single frame.
        if let Some(bytes) = clip41::get_raw_image_bytes()
            && let Some(kind) = infer::get(&bytes)
        {
            let ext = kind.extension();
            let path = dir.join(format!("pasted_background.{ext}"));
            clear_pasted_backgrounds();
            if let Err(e) = std::fs::write(&path, &bytes) {
                warn!(
                    "paste-as-background: failed to write {}: {e}",
                    path.display()
                );
                self.fire_ui_bell();
                return;
            }
            info!(
                "background: pasted {} saved to {} ({} bytes)",
                kind.mime_type(),
                path.display(),
                bytes.len()
            );
            self.update_background(Some(path), true);
            return;
        }

        // Fallback: arboard decoded RGBA → PNG. Handles cases where the
        // raw-bytes path isn't available (non-Linux, tools not installed,
        // or the clipboard holds a bitmap with no encoded-format version).
        let Some(img) = self.clipboard.get_image() else {
            warn!("paste-as-background: clipboard does not hold image data");
            self.fire_ui_bell();
            return;
        };
        let Some(path) = pasted_background_path("png") else {
            self.fire_ui_bell();
            return;
        };
        clear_pasted_backgrounds();
        if let Err(e) = encode_png_rgba(&path, img.width, img.height, &img.rgba) {
            warn!(
                "paste-as-background: failed to write {}: {e}",
                path.display()
            );
            self.fire_ui_bell();
            return;
        }
        info!(
            "background: pasted image saved to {} ({}x{})",
            path.display(),
            img.width,
            img.height
        );
        self.update_background(Some(path), true);
    }

    fn handle_clear_pasted_background(&mut self) {
        let Some(path) = find_pasted_background() else {
            return;
        };
        clear_pasted_backgrounds();
        info!(
            "background: pasted image at {} cleared, reverting to config",
            path.display()
        );
        self.update_background(self.config.background_image.clone(), false);
    }

    fn update_background(
        &mut self,
        path: Option<PathBuf>,
        replace: bool,
    ) {
        let opacity = self.config.background_opacity;
        #[cfg(feature = "hardware-accelerated")]
        let startup_snapshot_size = self.startup_snapshot_size();
        #[cfg(feature = "hardware-accelerated")]
        if let Some(renderer) = self.renderer.as_mut() {
            if replace {
                renderer.replace_background(path.as_deref(), opacity, startup_snapshot_size);
            } else {
                renderer.set_background(path.as_deref(), opacity, startup_snapshot_size);
            }
            return;
        }
        self.proxy.send_event(WindowMessage::SoftwareBackground {
            path,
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
        let tab_bar_px = if self.tab_bar_visible() {
            renderer41::layout::tab_bar_height(self.font_system.cell_height)
        } else {
            0
        };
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

    fn tab_bar_visible(&self) -> bool {
        true
    }

    #[cfg(feature = "hardware-accelerated")]
    fn startup_snapshot_size(&self) -> (u32, u32) {
        let gutter = if self.config.gutter {
            compute_gutter_width(self.font_system.cell_width)
        } else {
            0
        };
        (
            INITIAL_COLS * self.font_system.cell_width + gutter,
            INITIAL_ROWS * self.font_system.cell_height
                + renderer41::layout::tab_bar_height(self.font_system.cell_height),
        )
    }

    fn spawn_new_tab(&mut self) {
        let cwd = if let Some(tab) = self.active_tab() {
            tab.terminal.lock().metadata.current_directory.clone()
        } else {
            None
        };
        self.spawn_new_tab_in_dir(cwd);
    }

    fn spawn_new_tab_in_dir(
        &mut self,
        cwd: Option<PathBuf>,
    ) {
        let id = session::next_tab_id();

        let (cols, rows) = self
            .current_window_grid_size()
            .unwrap_or((INITIAL_COLS, INITIAL_ROWS));

        // The budget comes from the config, never from a neighbouring tab.
        // Reading it off the active tab's visible screen picked up the alt
        // screen's zero whenever a full-screen app was in the foreground, and
        // a tab born with no budget never gets one back -- reload_config is
        // the only thing that revisits the limit, and it only runs when the
        // config file changes.
        let session = match session::spawn_session(
            session::SessionRequest {
                id,
                cols,
                rows,
                scrollback_lines: self.config.scrollback_lines,
                cwd: cwd.or_else(|| self.launch_directory.clone()),
                command: None,
                environment: self.launch_environment.as_deref(),
                window_sync_epoch: self.window_resize_epoch,
            },
            &self.config,
            &self.font_system,
            self.render_thread_handle.clone(),
            self.proxy.clone(),
            false,
        ) {
            Ok(session) => session,
            Err(e) => {
                warn!("failed to spawn new tab: {e}");
                return;
            }
        };

        self.tabs.push(session.tab);
        self.active_tab_id = id;
        self.sync_input_state();

        // The window thread installs the input endpoint and sets visibility
        // before the child can query its new terminal.
        self.proxy.send_event(WindowMessage::OpenInputTab {
            tab_id: id,
            endpoint: Box::new(session.endpoint),
            start_terminal: session.start_terminal,
        });
    }

    fn close_active_tab(&mut self) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == self.active_tab_id) else {
            return;
        };

        self.close_tab(idx);
    }

    fn switch_tab(
        &mut self,
        delta: i32,
    ) {
        if self.tabs.len() <= 1 {
            return;
        }
        let idx = self
            .tabs
            .iter()
            .position(|t| t.id == self.active_tab_id)
            .unwrap_or(0);
        let n = self.tabs.len() as i32;
        let new_idx = ((idx as i32 + delta).rem_euclid(n)) as usize;
        self.activate_tab_idx(new_idx);
    }

    fn handle_child_exited(
        &mut self,
        tab_id: TabId,
    ) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        self.tabs.remove(idx);
        self.proxy
            .send_event(WindowMessage::RemoveInputEndpoint(tab_id));
        self.sync_after_tab_removed(tab_id, idx);
    }

    fn sync_after_tab_removed(
        &mut self,
        tab_id: TabId,
        idx: usize,
    ) {
        if self.tabs.is_empty() {
            self.sync_input_state();
            self.sync_active_input_tab();
            self.should_exit = self.pending_departures == 0;
            return;
        }
        if self.active_tab_id == tab_id {
            let new_idx = idx.min(self.tabs.len() - 1);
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
            let mut terminal = tab.terminal.lock();
            terminal.apply_settings(settings::RuntimeSettings::from(&cfg));
            crate::unpark_thread_if_started(&tab.terminal_thread.thread_handle);
        }
        self.config.keybindings = cfg.keybindings;
        self.sync_input_state();
        self.config.bell = cfg.bell;
        self.config.scrollback_lines = cfg.scrollback_lines;
        let status_line_changed = cfg.status_line != self.config.status_line;
        self.config.status_line = cfg.status_line;
        self.config.palette = cfg.palette.clone();
        self.config.feature_permissions = cfg.feature_permissions.clone();
        self.config.limits = cfg.limits;
        self.scripts = ScriptRuntime::discover(
            config41::scripts_dir_path(),
            &cfg.script_permissions,
            self.render_thread_handle.clone(),
        );
        self.last_script_input = None;
        self.last_script_status_text = None;
        self.script_status_generation = self.script_status_generation.wrapping_add(1).max(1);
        self.last_script_error = None;
        #[cfg(feature = "hardware-accelerated")]
        {
            self.last_rendered_tab_id = None;
        }
        self.applied_title = None;
        self.config.script_permissions = cfg.script_permissions.clone();
        self.config.compatibility = cfg.compatibility;
        self.config.command_editor = cfg.command_editor.clone();
        self.sync_input_state_from_config();

        if cfg.gutter != self.config.gutter {
            self.config.gutter = cfg.gutter;
            #[cfg(feature = "hardware-accelerated")]
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_gutter_enabled(cfg.gutter);
            }
            self.recalculate_grid_size();
            self.sync_input_state();
        }

        if cfg.dpi_scale != self.config.dpi_scale {
            warn!(
                "config: dpi_scale changed ({:?} → {:?}); restart to apply",
                self.config.dpi_scale, cfg.dpi_scale
            );
        }

        let fonts_changed = cfg.fonts != self.config.fonts;
        let size_changed = (cfg.font_size - self.config.font_size).abs() > f32::EPSILON;
        let ss_changed = cfg.font_supersampling != self.config.font_supersampling;
        let new_tab_text_changed = cfg.new_tab_text != self.config.new_tab_text;
        if fonts_changed || size_changed || ss_changed || new_tab_text_changed {
            self.font_system
                .reload(cfg.fonts.clone(), cfg.font_size, cfg.font_supersampling);
            self.reset_glyph_atlas();
            self.sync_tab_font_dimensions();
            self.config.fonts = cfg.fonts.clone();
            self.config.font_size = cfg.font_size;
            self.config.font_supersampling = cfg.font_supersampling;
            self.config.new_tab_text = cfg.new_tab_text;
            self.sync_input_state();
        }
        if status_line_changed {
            self.recalculate_grid_size();
        }
        self.sync_software_layout();
        if (cfg.opacity - self.config.opacity).abs() > f32::EPSILON {
            warn!(
                "config: opacity changed ({} → {}); restart to apply",
                self.config.opacity, cfg.opacity
            );
        }
        if self.config.power_preference != cfg.power_preference {
            warn!(
                "config: power_preference changed ({:?} → {:?}); restart to apply",
                self.config.power_preference, cfg.power_preference
            );
        }

        // Background hot-reload. Path: pasted-on-disk always wins
        // (Ctrl+Shift+B sets it; Ctrl+Shift+Backspace clears) — config
        // edits below show through only when no pasted image exists.
        // Opacity is unconditional because it's a UI dim factor, not
        // bound to a specific image.
        let bg_path_changed = cfg.background_image != self.config.background_image;
        let bg_opacity_changed =
            (cfg.background_opacity - self.config.background_opacity).abs() > f32::EPSILON;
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

        let mut snap = self.tabs[active_idx].snapshot_output.lock().read().clone();
        let suspend_terminal_area = should_suspend_terminal_area(
            active_tab_id,
            self.last_rendered_tab_id,
            snap.synchronized_update_active,
            snap.reset_cached_rows,
            self.renderer
                .as_ref()
                .is_some_and(Renderer::terminal_layer_needs_repaint),
        );

        let (tab_drag, slot) = {
            let state = self.input_state.lock();
            (state.tab_drag, state.tab_drop_slot)
        };
        let tab_titles: Vec<_> = if self.tab_bar_visible() {
            self.tabs
                .iter()
                .enumerate()
                .map(|(idx, t)| {
                    let mut output = t.snapshot_output.lock();
                    let snapshot = output.read();
                    let terminal_title = snapshot
                        .current_title
                        .clone()
                        .unwrap_or_else(|| "Shell".to_owned());
                    let title = if idx == active_idx {
                        script_output.title.clone().unwrap_or(terminal_title)
                    } else {
                        terminal_title
                    };
                    let drag_left = tab_drag.and_then(|drag| drag.left_for(t.id));
                    (
                        t.id,
                        title,
                        t.id == self.active_tab_id,
                        snapshot.activity.clone(),
                        drag_left,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let tab_infos = crate::window_host::tab_bar_entries(
            tab_titles
                .iter()
                .map(|(id, title, active, activity, drag_left)| {
                    (
                        *id,
                        TabInfo {
                            label: title,
                            active: *active,
                            activity: activity.as_ref(),
                            drag_left: *drag_left,
                        },
                    )
                }),
            slot,
        );

        let Some(ref mut renderer) = self.renderer else {
            return;
        };

        // Acquire the swapchain image BEFORE locking the terminal. This is
        // where vsync blocks — keeping the terminal unlocked here lets the
        // terminal thread continue processing PTY data during the wait.
        let Some(acquired) = renderer.acquire_frame() else {
            return;
        };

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

        let sticky_prompt_row = if suspend_terminal_area {
            None
        } else {
            let (images, sticky_prompt_row) =
                debug_span!("reading terminal state").in_scope(|| {
                    let terminal = self.tabs[active_idx].terminal.lock();
                    let images = debug_span!("recording visible images").in_scope(|| {
                        terminal41::view::visible_images(
                            terminal.active(),
                            terminal.viewport(),
                            terminal.cell_height(),
                            terminal.cell_width(),
                            terminal.kitty_images(),
                            terminal.palette(),
                            Instant::now(),
                        )
                        .collect::<Vec<_>>()
                    });
                    let sticky_prompt_row = sticky_prompt::row_snapshot(&terminal, &snap);
                    (images, sticky_prompt_row)
                });
            self.last_visible_images = images.clone();
            sticky_prompt_row
        };
        let visible_images = self.last_visible_images.clone();
        if self.last_rendered_tab_id != Some(active_tab_id) {
            snap.reset_cached_rows = true;
        }
        sticky_prompt::apply_to_snapshot(&mut snap, sticky_prompt_row);
        apply_script_status_line(
            &mut snap,
            script_output.status_text.as_deref(),
            self.script_status_generation,
        );
        self.last_rendered_tab_id = Some(active_tab_id);
        renderer.render(
            acquired,
            &mut self.font_system,
            active_tab_id,
            &visible_images,
            &snap,
            &tab_infos,
            self.config.new_tab_text.clone(),
            &controls,
            gutter_popup.as_ref(),
            overlays.recording_popup.as_ref(),
            overlays.permission_modal.as_ref(),
            overlays.command_palette.as_ref(),
            overlays.history_confirmation.as_ref(),
            overlays.history_deletion.as_ref(),
            overlays.toast.as_ref(),
            overlays.preedit.as_ref(),
            command_editor.as_ref(),
            suspend_terminal_area,
        );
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
        let base = script_output
            .title
            .clone()
            .or_else(|| tab.terminal.lock().metadata.current_title.clone());
        let want = if self.tabs.len() > 1 {
            let idx = self
                .tabs
                .iter()
                .position(|t| t.id == self.active_tab_id)
                .unwrap_or(0);
            Some(format!(
                "[{}/{}] {}",
                idx + 1,
                self.tabs.len(),
                base.as_deref().unwrap_or("term41")
            ))
        } else {
            base
        };
        if self.applied_title.as_deref() == want.as_deref() {
            return;
        }
        let title = want.clone().unwrap_or_else(|| "term41".to_owned());
        self.proxy.send_event(WindowMessage::SetTitle(title));
        self.applied_title = want;
    }

    fn sync_scripts(
        &mut self,
        active_idx: usize,
    ) -> ScriptOutput {
        if self.scripts.is_empty() {
            return ScriptOutput::default();
        }

        let input = self.script_input(active_idx);
        if self.last_script_input.as_ref() != Some(&input) {
            let delivered = self.scripts.send_input(input.clone());
            if delivered {
                self.last_script_input = Some(input);
            }
        }

        let output = self.scripts.output();
        self.report_script_error(&output);
        output
    }

    fn script_input(
        &self,
        active_idx: usize,
    ) -> ScriptInput {
        let terminal = self.tabs[active_idx].terminal.lock();
        ScriptInput {
            tab_title: terminal.metadata.current_title.clone(),
            cwd: terminal
                .metadata
                .current_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            tab_count: self.tabs.len(),
            active_tab_index: active_idx + 1,
        }
    }

    fn report_script_error(
        &mut self,
        output: &ScriptOutput,
    ) {
        if self.last_script_error == output.error {
            return;
        }
        if let Some(error) = output.error.as_ref() {
            warn!("lua script error: {error}");
        }
        self.last_script_error = output.error.clone();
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
        input_state.command_editor_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            CommandEditorConfigSync::PreserveRuntimeEnabled,
        );
        if !input_state.command_editor_config.enabled {
            input_state.command_editor_views.clear();
        }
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

    fn sync_input_state_from_config(&mut self) {
        let mut input_state = self.input_state.lock();
        input_state.command_editor_config = synced_command_editor_config(
            &self.config.command_editor,
            &input_state.command_editor_config,
            CommandEditorConfigSync::ApplyConfiguredEnabled,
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
        self.proxy.send_event(WindowMessage::SetActiveInputTab(
            self.active_tab().map(|tab| tab.id),
        ));
    }

    fn set_active_tab(
        &mut self,
        tab_idx: usize,
    ) {
        self.activate_tab_idx(tab_idx);
    }

    fn activate_tab_idx(
        &mut self,
        tab_idx: usize,
    ) {
        let Some((cols, rows)) = self.current_window_grid_size() else {
            if let Some(tab) = self.tabs.get(tab_idx) {
                self.active_tab_id = tab.id;
                self.sync_input_state();
                self.sync_active_input_tab();
            }
            return;
        };

        let epoch = self.window_resize_epoch;
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        if tab.window_sync_epoch < epoch {
            resize_tab_to_grid(tab, cols, rows, &self.font_system);
            tab.window_sync_epoch = epoch;
        }
        self.active_tab_id = tab.id;
        self.sync_input_state();
        self.sync_active_input_tab();
    }

    fn close_other_tabs(
        &mut self,
        keep: TabId,
    ) {
        let Some(other_ids) = other_tab_ids(self.tabs.iter().map(|tab| tab.id), keep) else {
            return;
        };
        for id in other_ids {
            self.proxy
                .send_event(WindowMessage::RemoveInputEndpoint(id));
        }

        self.tabs.retain(|t| t.id == keep);
        self.active_tab_id = keep;
        self.recalculate_grid_size();
        self.sync_input_state();
        self.sync_active_input_tab();
    }

    fn close_tab(
        &mut self,
        tab_idx: usize,
    ) {
        let Some(tab_id) = self.tabs.get(tab_idx).map(|t| t.id) else {
            return;
        };
        self.tabs.remove(tab_idx);
        self.proxy
            .send_event(WindowMessage::RemoveInputEndpoint(tab_id));
        if self.tabs.is_empty() {
            self.sync_input_state();
            self.sync_active_input_tab();
            self.should_exit = self.pending_departures == 0;
            return;
        }
        self.activate_tab_idx(tab_idx.min(self.tabs.len() - 1));
    }
}
