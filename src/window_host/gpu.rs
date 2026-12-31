use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::thread;

use renderer_hw41::PreparedRenderer;
use winit::event_loop::OwnedDisplayHandle;

use super::MAX_PRESENT_FAILURES;
use super::WindowHost;
use crate::app_events::WindowLifecycleEvent;
use crate::renderer::hardware::GpuCommandQueue;
use crate::renderer::hardware::GpuPresenter;
use crate::renderer::hardware::GpuPresenterInit;
use crate::renderer::hardware::GpuSceneState;
use crate::renderer::hardware::RenderCommand;
use crate::renderer::hardware::discard_queued_pastes_off_ui_thread;
use crate::renderer::hardware::spawn_gpu_preparation;
use crate::renderer::pasted_background::PreparedWallpaperPaste;
use crate::renderer::pasted_background::ResolvedBackground;
use crate::renderer::pasted_background::discard_wallpaper_paste_off_ui_thread;
use crate::renderer::pasted_background::effective_background;
use crate::renderer::pasted_background::spawn_save_software_wallpaper;
use crate::renderer::startup_background::StartupBackground;

pub(crate) struct GpuPresenterHandle {
    commands: Arc<GpuCommandQueue>,
    wake: Arc<term41::RenderWake>,
}

impl Drop for GpuPresenterHandle {
    fn drop(&mut self) {
        let dropped = self.commands.close_and_drain();
        self.wake.notify();
        discard_queued_pastes_off_ui_thread(dropped);
    }
}

#[derive(Default)]
pub(crate) enum GpuState {
    #[default]
    SoftwareOnly,
    Preparing {
        startup_background: Option<StartupBackground>,
    },
    PendingHandoff {
        prepared: Box<PreparedRenderer>,
        startup_background: Option<StartupBackground>,
    },
    Active(GpuPresenterHandle),
}

impl GpuState {
    pub(crate) fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    pub(crate) fn wake(&self) -> Option<&Arc<term41::RenderWake>> {
        match self {
            Self::Active(handle) => Some(&handle.wake),
            _ => None,
        }
    }

    pub(crate) fn send(
        &self,
        command: RenderCommand,
    ) -> bool {
        self.try_send(command).is_ok()
    }

    pub(crate) fn try_send(
        &self,
        command: RenderCommand,
    ) -> Result<(), RenderCommand> {
        let Self::Active(handle) = self else {
            return Err(command);
        };
        match handle.commands.send(command) {
            Ok(()) => {
                handle.wake.notify();
                Ok(())
            }
            Err(command) => Err(command),
        }
    }

    pub(crate) fn notify(&self) -> bool {
        match self {
            Self::Active(handle) => {
                handle.wake.notify();
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_active(
        commands: Arc<GpuCommandQueue>,
        wake: Arc<term41::RenderWake>,
    ) -> Self {
        Self::Active(GpuPresenterHandle { commands, wake })
    }
}

impl WindowHost {
    pub(crate) fn start_gpu_preparation(
        &mut self,
        display: OwnedDisplayHandle,
        startup_background: Option<StartupBackground>,
    ) -> Result<(), &'static str> {
        let power_preference = self.session.config.power_preference;
        let proxy = self.render.event_proxy.clone();
        match spawn_gpu_preparation(display, power_preference, proxy) {
            Ok(()) => {
                self.gpu = GpuState::Preparing { startup_background };
                Ok(())
            }
            Err(error) => {
                warn!("gpu: cannot start initialization: {error}");
                drop(startup_background);
                self.enter_permanent_software_mode();
                self.check_software_surface_health()
            }
        }
    }

    fn can_defer_gpu_handoff(&self) -> bool {
        self.session.close.blocks_gpu_startup()
            && self.startup.presenter.is_some()
            && self.startup.present_failures < MAX_PRESENT_FAILURES
    }

    pub(super) fn handle_gpu_prepared(
        &mut self,
        prepared: Option<Box<PreparedRenderer>>,
    ) -> Result<(), &'static str> {
        let startup_background = match std::mem::replace(&mut self.gpu, GpuState::SoftwareOnly) {
            GpuState::Preparing { startup_background } => startup_background,
            other => {
                self.gpu = other;
                return Ok(());
            }
        };
        if self.session.should_exit {
            drop(prepared);
            drop(startup_background);
            return Ok(());
        }
        let Some(prepared) = prepared else {
            drop(startup_background);
            error!("gpu: initialization failed; continuing with software rendering");
            self.enter_permanent_software_mode();
            return self.check_software_surface_health();
        };
        if self.can_defer_gpu_handoff() {
            self.gpu = GpuState::PendingHandoff {
                prepared,
                startup_background,
            };
            return Ok(());
        }
        self.activate_gpu_presenter(*prepared, startup_background)
    }

    pub(super) fn maybe_finish_pending_gpu_handoff(&mut self) -> Result<(), &'static str> {
        if self.session.should_exit || self.can_defer_gpu_handoff() {
            return Ok(());
        }
        let (prepared, startup_background) =
            match std::mem::replace(&mut self.gpu, GpuState::SoftwareOnly) {
                GpuState::PendingHandoff {
                    prepared,
                    startup_background,
                } => (prepared, startup_background),
                other => {
                    self.gpu = other;
                    return Ok(());
                }
            };
        self.activate_gpu_presenter(*prepared, startup_background)
    }

    fn activate_gpu_presenter(
        &mut self,
        prepared: PreparedRenderer,
        startup_background: Option<StartupBackground>,
    ) -> Result<(), &'static str> {
        let Some(window) = self.window.clone() else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        let Some(surface) = prepared.surface_factory().create(window.clone()) else {
            drop(startup_background);
            self.enter_permanent_software_mode();
            return self.check_software_surface_health();
        };

        let wallpaper = effective_background(&self.session.config);
        if let ResolvedBackground::Pasted { path, .. } = &wallpaper
            && self.session.config.background_image.is_some()
        {
            info!(
                "background: pasted image at {} overrides config background_image; clear it via \
                 Ctrl+Shift+Backspace to revert",
                path.display()
            );
        }
        let (background_path, generation, revision) = wallpaper.into_parts();

        info!(
            "Releasing startup surface: {} ms",
            self.startup.start_time.elapsed().as_millis()
        );
        self.startup.presenter = None;
        self.startup.next_redraw = None;
        self.session.software_background_load = None;
        self.session.software_background_retry_at = None;

        let gpu_wake = Arc::new(term41::RenderWake::default());
        let commands = Arc::new(GpuCommandQueue::new());
        for pane in self.input.endpoints.values_mut() {
            pane.bind_presentation_owner();
            pane.route.set_view(
                crate::session::SessionView {
                    host_wake: self.session.host_wake.clone(),
                    gpu_wake: Some(gpu_wake.clone()),
                },
                &pane.snapshot_output,
            );
        }
        let script = self
            .session
            .script_presentation
            .display_for_tab(self.session.active_tab_id)
            .cloned()
            .unwrap_or_default();
        let ordered = self.ordered_pane_ids();
        let scene = GpuSceneState::from_parts(
            ordered.iter().filter_map(|id| self.input.endpoints.get(id)),
            &self.session.splits,
            self.session.active_tab_id,
            &self.session.config,
            script,
        );
        let init = GpuPresenterInit {
            prepared,
            #[cfg(target_os = "macos")]
            surface,
            window,
            scene,
            font_system: self.session.font_system.fork(),
            input_state: self.render.input_state.clone(),
            proxy: self.render.event_proxy.clone(),
            wake: gpu_wake.clone(),
            commands: commands.clone(),
            start_time: self.startup.start_time,
            app_started: self.startup.app_started,
            opacity: self.session.config.opacity,
            gutter: self.session.config.gutter,
            vsync: self.session.config.vsync,
            background_path,
            background_generation: generation,
            background_opacity: self.session.config.background_opacity,
            startup_background,
            shaders: self.session.config.shaders.clone(),
        };

        let proxy = self.render.event_proxy.clone();
        let spawned = thread::Builder::new()
            .name("gpu-presenter".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    GpuPresenter::run(init);
                }))
                .map_err(|_| "gpu presenter panicked");
                proxy.send_lifecycle_event(WindowLifecycleEvent::GpuPresenterStopped(result));
            });
        if let Err(error) = spawned {
            warn!("gpu: cannot spawn presenter thread: {error}");
            return self.restore_software_presenter();
        }
        self.gpu_presenter_spawned = true;

        self.session.pasted_background_generation = generation;
        self.session.pasted_background_revision = revision;
        self.gpu = GpuState::Active(GpuPresenterHandle {
            commands,
            wake: gpu_wake,
        });
        self.sync_active_script_and_title();
        Ok(())
    }

    pub(super) fn handle_gpu_lost(
        &mut self,
        unprocessed_paste: Option<Box<PreparedWallpaperPaste>>,
    ) -> Result<(), &'static str> {
        if !self.gpu.is_active() {
            if let Some(paste) = unprocessed_paste {
                discard_wallpaper_paste_off_ui_thread(*paste);
            }
            return Ok(());
        }
        warn!("GPU surface or device unavailable; continuing with software rendering");
        self.gpu = GpuState::SoftwareOnly;
        self.render.frame_ready = None;
        if let Err(error) = self.restore_software_presenter() {
            if let Some(paste) = unprocessed_paste {
                discard_wallpaper_paste_off_ui_thread(*paste);
            }
            return Err(error);
        }
        if let Some(paste) = unprocessed_paste {
            if self.session.should_exit {
                discard_wallpaper_paste_off_ui_thread(*paste);
            } else if let Err(error) =
                spawn_save_software_wallpaper(self.render.event_proxy.clone(), *paste)
            {
                warn!("paste-as-background: {error}");
                self.fire_ui_bell();
            }
        }
        Ok(())
    }

    pub(crate) fn take_gpu_presenter_spawned(&mut self) -> bool {
        std::mem::take(&mut self.gpu_presenter_spawned)
    }

    fn restore_software_presenter(&mut self) -> Result<(), &'static str> {
        for pane in self.input.endpoints.values_mut() {
            pane.bind_presentation_owner();
            pane.route.set_view(
                crate::session::SessionView {
                    host_wake: self.session.host_wake.clone(),
                    gpu_wake: None,
                },
                &pane.snapshot_output,
            );
        }
        if let Some(window) = self.window.clone() {
            let fonts = self.session.font_system.fork();
            let config = self.session.config.clone();
            self.start_presenting(&window, fonts, &config);
        }
        if self.startup.presenter.is_none() {
            return Err("software: cannot restore a drawing surface");
        }
        self.enter_permanent_software_mode();
        Ok(())
    }

    fn enter_permanent_software_mode(&mut self) {
        self.gpu = GpuState::SoftwareOnly;
        self.startup.software_only = true;
        if !self.session.config.shaders.is_empty() {
            warn!(
                "shaders require hardware acceleration; ignoring configured shaders in software \
                 rendering"
            );
        }
        let (path, generation, revision) = effective_background(&self.session.config).into_parts();
        self.session.pasted_background_generation = generation;
        self.session.pasted_background_revision = revision;
        self.start_software_background_load(path, self.session.config.background_opacity, false);
    }

    fn check_software_surface_health(&self) -> Result<(), &'static str> {
        if self.startup.presenter.is_none()
            || (!self.startup.launch_presented
                && self.startup.present_failures >= MAX_PRESENT_FAILURES)
        {
            return Err("software: cannot create a drawing surface");
        }
        Ok(())
    }

    pub(super) fn handle_wallpaper_paste_result(
        &mut self,
        result: Result<Option<(u64, u64)>, ()>,
    ) {
        match result {
            Ok(Some((generation, revision))) => {
                self.session.pasted_background_generation = Some(generation);
                self.session.pasted_background_revision = Some(revision);
            }
            Ok(None) => {}
            Err(()) => self.fire_ui_bell(),
        }
    }

    #[cfg(test)]
    pub(crate) fn can_defer_gpu_handoff_for_test(&self) -> bool {
        self.can_defer_gpu_handoff()
    }
}
