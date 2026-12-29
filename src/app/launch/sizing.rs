use std::time::Duration;
use std::time::Instant;

use winit::dpi::PhysicalSize;
use winit::dpi::Size;
use winit::window::Window;

use super::PendingSurface;
use super::PreparedWindow;
use super::StartingShell;
use crate::window_host::WindowHost;
use crate::window_host::initial_window_size;

pub(super) const CONFIGURE_SETTLE_TIME: Duration = Duration::from_millis(50);

pub(super) struct StartupSize {
    pub(super) current: PhysicalSize<u32>,
    pub(super) can_fit_fonts: bool,
}

impl StartupSize {
    pub(super) fn new(
        current: PhysicalSize<u32>,
        requested: PhysicalSize<u32>,
    ) -> Self {
        Self {
            current,
            can_fit_fonts: current == requested,
        }
    }

    pub(super) fn resize(
        &mut self,
        size: PhysicalSize<u32>,
        font_resize_target: Option<PhysicalSize<u32>>,
    ) -> bool {
        if size == self.current {
            return false;
        }
        self.current = size;
        // Only our own font fit can change the size without disabling fitting.
        // Returning to the launch dimensions does not undo a resize.
        self.can_fit_fonts &= font_resize_target == Some(size);
        true
    }
}

pub(super) struct WindowConfiguration {
    pub(super) prepared: PreparedWindow,
    pub(super) shell: Option<StartingShell>,
    sizing: InitialSizing,
    scale_factor: f64,
    pub(super) scale_resize: Option<PhysicalSize<u32>>,
    pub(super) settle_at: Instant,
    settle_by: Instant,
}

pub(super) enum InitialSizing {
    WaitingForFonts,
    WaitingForResize(PhysicalSize<u32>),
    Complete,
}

impl WindowConfiguration {
    pub(super) fn new(
        prepared: PreparedWindow,
        sizing: InitialSizing,
        scale_factor: f64,
        now: Instant,
    ) -> Self {
        Self {
            prepared,
            shell: None,
            sizing,
            scale_factor,
            scale_resize: None,
            settle_at: now,
            settle_by: now + Duration::from_millis(250),
        }
    }

    pub(super) fn extend_settle_time(
        &mut self,
        now: Instant,
    ) {
        self.settle_at = (now + CONFIGURE_SETTLE_TIME).min(self.settle_by);
        if matches!(self.sizing, InitialSizing::WaitingForResize(_)) {
            self.sizing = InitialSizing::Complete;
        }
    }

    pub(super) fn resized(
        &mut self,
        size: PhysicalSize<u32>,
        now: Instant,
    ) {
        let confirmed_scale_resize = self.scale_resize.take() == Some(size);
        // The window already settled before we requested a font resize.
        // Its asynchronous confirmation does not need another quiet period.
        if self.font_resize_target() == Some(size) {
            self.sizing = InitialSizing::Complete;
            self.settle_at = now;
        } else if !confirmed_scale_resize {
            self.extend_settle_time(now);
        }
    }

    pub(super) fn font_resize_target(&self) -> Option<PhysicalSize<u32>> {
        match self.sizing {
            InitialSizing::WaitingForResize(target) => Some(target),
            _ => None,
        }
    }

    pub(super) fn scale_changed(
        &mut self,
        surface: &PendingSurface,
        scale_factor: f64,
        mut writer: winit::event::InnerSizeWriter,
        now: Instant,
    ) {
        let current = surface.size.current;
        let scaled = if WindowHost::uses_whole_logical_pixels(&surface.window) {
            current
                .to_logical::<u32>(self.scale_factor)
                .to_physical::<u32>(scale_factor)
        } else {
            current
                .to_logical::<f64>(self.scale_factor)
                .to_physical::<u32>(scale_factor)
        };
        self.scale_factor = scale_factor;
        self.extend_settle_time(now);
        self.scale_resize = None;
        let window = &surface.window;
        if !surface.size.can_fit_fonts || window.is_maximized() || window.fullscreen().is_some() {
            return;
        }
        // On Wayland the new scale can already be in use when we get the
        // callback. Preserve a different size chosen by the compositor.
        let size = window.inner_size();
        if size == current || size == scaled {
            let target = fitted_window_size(&self.prepared, window, scale_factor);
            if writer.request_inner_size(target).is_ok() {
                self.scale_resize = Some(target);
            }
        }
    }

    pub(super) fn ready(
        &mut self,
        surface: &mut PendingSurface,
        now: Instant,
    ) -> bool {
        if now < self.settle_at {
            return false;
        }
        let InitialSizing::WaitingForFonts = self.sizing else {
            return true;
        };
        // Only slow scans need another wakeup. Keep processing window events
        // and share the configuration deadline rather than starting a new wait.
        let fonts = &mut self.prepared.window.font_system;
        fonts.sync_loaded_fonts();
        if !fonts.has_loaded_fonts() {
            self.settle_at = (now + Duration::from_millis(5)).min(self.settle_by);
            return now >= self.settle_by;
        }
        self.sizing = InitialSizing::Complete;
        let window = &surface.window;
        let target = fitted_window_size(&self.prepared, window, self.scale_factor);
        if target != surface.size.current
            && surface.size.can_fit_fonts
            && window.inner_size() == surface.size.current
            && !window.is_maximized()
            && window.fullscreen().is_none()
        {
            // Preserve the requested grid only if the compositor or user has
            // not already chosen a different window size.
            if let Some(size) = window.request_inner_size(target) {
                surface.size.resize(size, Some(target));
                surface
                    .backdrop
                    .set_physical_size(size, window.scale_factor());
            } else {
                self.extend_settle_time(now);
                self.sizing = InitialSizing::WaitingForResize(target);
                return now >= self.settle_at;
            }
        }
        true
    }

    pub(super) fn settle(
        mut self,
        surface: &mut PendingSurface,
    ) -> (PreparedWindow, (u32, u32)) {
        self.settle_fonts(&mut surface.size, config41::config());
        let grid = renderer_sw41::startup_grid_dimensions(
            &self.prepared.window.font_system,
            self.prepared.window.config.gutter,
            surface.size.current,
        );
        (self.prepared, grid)
    }

    fn settle_fonts(
        &mut self,
        size: &mut StartupSize,
        config: std::sync::Arc<config41::Config>,
    ) {
        let prepared = &mut self.prepared;
        let fonts_changed = prepared
            .window
            .reconcile_window_config(config, self.scale_factor);
        // A cached set can settle the initial window while discovery continues.
        size.can_fit_fonts &= prepared.start.needs_session()
            && prepared.window.font_system.font_discovery_pending()
            && !fonts_changed;
        // If discovery can still fit the window, leave the result for the
        // renderer to install so it can observe the pitch change.
        if !size.can_fit_fonts {
            prepared.window.font_system.sync_loaded_fonts();
        }
    }
}

pub(super) fn requested_window_size(
    prepared: &PreparedWindow,
    native_scale: Option<f64>,
) -> Size {
    let config = &prepared.window.config;
    let fonts = &prepared.window.font_system;
    let pixel_scale = config.dpi_scale.or(native_scale.map(|scale| scale as f32));
    let fixed_metrics = pixel_scale.map(|scale| {
        let mut fonts = fonts.fork();
        fonts.set_scale_factor(scale);
        (fonts.cell_width(), fonts.cell_height())
    });
    let (cell_width, cell_height) =
        fixed_metrics.unwrap_or((fonts.cell_width(), fonts.cell_height()));
    initial_window_size(
        config.dimensions,
        cell_width,
        cell_height,
        config.gutter,
        fixed_metrics.is_some(),
    )
}

pub(super) fn fitted_window_size(
    prepared: &PreparedWindow,
    window: &Window,
    scale: f64,
) -> PhysicalSize<u32> {
    let target = requested_window_size(prepared, Some(scale)).to_physical(scale);
    WindowHost::fit_window_size(window, target, scale)
}

#[cfg(test)]
mod tests {
    use font41::FontSystem;

    use super::super::WindowStart;
    use super::super::tests::test_configuration;
    use super::*;

    #[test]
    fn stable_startup_is_ready_without_a_configure_delay() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        assert_eq!(config.settle_at, now);

        let later = now + Duration::from_millis(10);
        config.resized(PhysicalSize::new(1024, 768), later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);
    }

    #[test]
    fn a_delayed_configure_can_extend_the_initial_wait_but_not_past_the_limit() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        config.extend_settle_time(now);
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);

        let later = now + Duration::from_millis(40);
        config.resized(PhysicalSize::new(1024, 768), later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);

        for step in 2..=6 {
            let resized_at = now + Duration::from_millis(step * 40);
            assert!(resized_at < config.settle_at);
            config.resized(PhysicalSize::new(1024 + step as u32, 768), resized_at);
        }
        assert_eq!(config.settle_at, config.settle_by);
    }

    #[test]
    fn fractional_dpi_rounds_cells_before_sizing_the_configured_grid() {
        let mut prepared = test_configuration(Instant::now()).prepared;
        std::sync::Arc::make_mut(&mut prepared.window.config).dimensions =
            config41::WindowDimensions::try_from("103x37".to_owned()).unwrap();
        std::sync::Arc::make_mut(&mut prepared.window.config).dpi_scale = None;
        std::sync::Arc::make_mut(&mut prepared.window.config).gutter = true;
        prepared.window.font_system = FontSystem::new(None, 20.0, 1);
        let scale = 1.25;
        let mut fonts = prepared.window.font_system.fork();
        fonts.set_scale_factor(scale as f32);
        let logical = requested_window_size(&prepared, None).to_physical(scale);
        let fitted = requested_window_size(&prepared, Some(scale)).to_physical(scale);
        let grid = |size| renderer_sw41::startup_grid_dimensions(&fonts, true, size);
        let expected = (103, 37);

        assert_ne!(grid(logical), expected);
        assert_eq!(grid(fitted), expected);
        std::sync::Arc::make_mut(&mut prepared.window.config).dpi_scale = Some(1.25);
        assert_eq!(
            requested_window_size(&prepared, Some(2.0)).to_physical::<u32>(2.0),
            fitted
        );
    }

    #[test]
    fn font_fitting_preserves_size_choices_made_before_the_session_opens() {
        let requested = PhysicalSize::new(800, 600);
        let resized = PhysicalSize::new(1024, 768);
        let compositor_sized = StartupSize::new(resized, requested);
        assert!(!compositor_sized.can_fit_fonts);

        let mut startup = StartupSize::new(requested, requested);
        assert!(!startup.resize(requested, None));
        assert!(startup.can_fit_fonts);

        assert!(startup.resize(resized, None));
        assert!(startup.resize(requested, None));
        assert!(!startup.can_fit_fonts);
    }

    #[test]
    fn expected_startup_resize_preserves_font_fit_eligibility() {
        let requested = PhysicalSize::new(800, 600);
        let target = PhysicalSize::new(820, 620);
        let mut startup = StartupSize::new(requested, requested);

        assert!(startup.resize(target, Some(target)));
        assert!(startup.can_fit_fonts);

        let clamped = PhysicalSize::new(825, 625);
        assert!(startup.resize(clamped, Some(requested)));
        assert!(!startup.can_fit_fonts);
    }

    #[test]
    fn only_pending_initial_discovery_can_fit_the_open_window() {
        let mut configuration = test_configuration(Instant::now());
        let config = configuration.prepared.window.config.clone();
        let dimensions = PhysicalSize::new(800, 480);
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.settle_fonts(&mut size, config.clone());
        assert!(!size.can_fit_fonts);

        // A new PTY window with fonts already loaded does not refit later.
        let mut configuration = test_configuration(Instant::now());
        configuration.prepared.start = WindowStart::Shell;
        configuration.prepared.window.font_system = FontSystem::embedded(config.font_size, 1);
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.settle_fonts(&mut size, config.clone());
        assert!(!size.can_fit_fonts);

        // A new PTY window with pending discovery can still fit the final
        // metrics after it settles.
        let mut configuration = test_configuration(Instant::now());
        configuration.prepared.start = WindowStart::Shell;
        let pending_fonts = Some("term41-pending-discovery-test-font".to_owned());
        std::sync::Arc::make_mut(&mut configuration.prepared.window.config).fonts =
            pending_fonts.clone();
        configuration.prepared.window.font_system =
            FontSystem::new(pending_fonts.clone(), config.font_size, 1);
        assert!(
            configuration
                .prepared
                .window
                .font_system
                .font_discovery_pending()
        );
        let pending_config = configuration.prepared.window.config.clone();
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.settle_fonts(&mut size, pending_config.clone());
        assert!(size.can_fit_fonts);

        configuration.settle_fonts(
            &mut size,
            config41::Config {
                font_size: pending_config.font_size + 1.0,
                ..(*pending_config).clone()
            }
            .into(),
        );
        assert!(!size.can_fit_fonts);
    }

    #[test]
    fn only_the_expected_font_resize_can_finish_settling_early() {
        let now = Instant::now();
        let target = PhysicalSize::new(800, 600);
        let mut config = test_configuration(now);
        config.sizing = InitialSizing::WaitingForResize(target);
        config.resized(target, now);
        assert_eq!(config.settle_at, now);

        config.sizing = InitialSizing::WaitingForResize(target);
        config.resized(PhysicalSize::new(1024, 768), now);
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);
        let later = now + Duration::from_millis(10);
        config.resized(target, later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);
    }

    #[test]
    fn confirming_a_dpi_fit_does_not_extend_the_configure_deadline() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        let target = PhysicalSize::new(1040, 651);
        config.extend_settle_time(now);
        config.scale_resize = Some(target);
        config.resized(target, now + Duration::from_millis(25));
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);
        assert_eq!(config.scale_resize, None);
    }
}
