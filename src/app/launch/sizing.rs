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
    wait: ConfigureWait,
    scale_factor: f64,
    pub(super) settle_at: Instant,
    settle_by: Instant,
}

pub(super) enum ConfigureWait {
    /// No startup configure quiet period is active; the window settles as soon
    /// as `now >= settle_at`.
    Ready,
    /// Waiting for a compositor configure quiet period (Wayland, fullscreen,
    /// or after a resize or scale change). An optional expected resize
    /// confirmation is accepted without extending the quiet period.
    Compositor {
        expected_resize: Option<PhysicalSize<u32>>,
    },
}

impl WindowConfiguration {
    pub(super) fn new(
        prepared: PreparedWindow,
        wait: ConfigureWait,
        scale_factor: f64,
        now: Instant,
    ) -> Self {
        let settle_at = match wait {
            ConfigureWait::Ready => now,
            ConfigureWait::Compositor { .. } => now + CONFIGURE_SETTLE_TIME,
        };
        Self {
            prepared,
            shell: None,
            wait,
            scale_factor,
            settle_at,
            settle_by: now + Duration::from_millis(250),
        }
    }

    pub(super) fn extend_settle_time(
        &mut self,
        now: Instant,
    ) {
        self.settle_at = (now + CONFIGURE_SETTLE_TIME).min(self.settle_by);
        self.wait = ConfigureWait::Compositor {
            expected_resize: None,
        };
    }

    pub(super) fn expected_resize(&self) -> Option<PhysicalSize<u32>> {
        match self.wait {
            ConfigureWait::Compositor { expected_resize } => expected_resize,
            ConfigureWait::Ready => None,
        }
    }

    pub(super) fn resized(
        &mut self,
        size: PhysicalSize<u32>,
        now: Instant,
    ) {
        match self.wait {
            ConfigureWait::Compositor {
                expected_resize: Some(target),
            } if target == size => {
                self.wait = ConfigureWait::Compositor {
                    expected_resize: None,
                };
            }
            _ => self.extend_settle_time(now),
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
        let scaled = scale_physical_size(
            current,
            self.scale_factor,
            scale_factor,
            WindowHost::uses_whole_logical_pixels(&surface.window),
        );
        self.scale_factor = scale_factor;
        self.extend_settle_time(now);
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
                self.wait = ConfigureWait::Compositor {
                    expected_resize: Some(target),
                };
            }
        }
    }

    /// Startup intentionally does not wait for background font discovery
    /// (including on tiled, maximized, or fullscreen launches) so cold-start
    /// first paint stays fast. Once fonts finish loading, `RenderHost` sends
    /// `WindowMessage::InitialFontMetrics` to resize eligible windows and
    /// updates tab cell dimensions (notifying fixed-size children via resize).
    pub(super) fn ready(
        &self,
        now: Instant,
    ) -> bool {
        now >= self.settle_at
    }

    pub(super) fn settle(
        mut self,
        surface: &mut PendingSurface,
    ) -> (PreparedWindow, (u32, u32)) {
        self.reconcile_startup_fonts(&mut surface.size, config41::config());
        let grid = renderer_sw41::startup_grid_dimensions(
            &self.prepared.window.font_system,
            self.prepared.window.config.gutter,
            surface.size.current,
        );
        (self.prepared, grid)
    }

    fn reconcile_startup_fonts(
        &mut self,
        size: &mut StartupSize,
        config: std::sync::Arc<config41::Config>,
    ) {
        let prepared = &mut self.prepared;
        let fonts_changed = prepared
            .window
            .reconcile_window_config(config, self.scale_factor);
        size.can_fit_fonts &= prepared.start.needs_session()
            && prepared.window.font_system.font_discovery_pending()
            && !fonts_changed;
        if !size.can_fit_fonts {
            prepared.window.font_system.sync_loaded_fonts();
        }
    }
}

pub(super) fn initial_window_request(
    prepared: &PreparedWindow,
    primary_scale: Option<f64>,
) -> Size {
    let Some(scale) = primary_scale.filter(|scale| scale.is_finite() && *scale > 0.0) else {
        return requested_window_size(prepared, None);
    };
    let physical = requested_window_size(prepared, Some(scale)).to_physical(scale);
    let fitted = WindowHost::fit_platform_window_size(physical, scale);
    if prepared.window.config.dpi_scale.is_some() {
        Size::Physical(fitted)
    } else {
        // Keep the request in logical coordinates so a window opened on a
        // different-DPI secondary monitor starts near the expected logical
        // size.
        Size::Logical(WindowHost::logical_window_size(fitted, scale))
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

pub(super) fn scale_physical_size(
    size: PhysicalSize<u32>,
    from_scale: f64,
    to_scale: f64,
    whole_logical_pixels: bool,
) -> PhysicalSize<u32> {
    if whole_logical_pixels {
        size.to_logical::<u32>(from_scale).to_physical(to_scale)
    } else {
        size.to_logical::<f64>(from_scale).to_physical(to_scale)
    }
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
        assert!(config.ready(now));

        // Pending font discovery does not delay startup readiness.
        let mut pending_prepared = test_configuration(now).prepared;
        pending_prepared.window.font_system = FontSystem::new(
            Some("term41-ready-pending-discovery-test-font".to_owned()),
            pending_prepared.window.config.font_size,
            1,
        );
        let pending = WindowConfiguration::new(pending_prepared, ConfigureWait::Ready, 1.0, now);
        assert_eq!(pending.settle_at, now);
        assert!(pending.ready(now));

        let later = now + Duration::from_millis(10);
        config.resized(PhysicalSize::new(1024, 768), later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);
        assert!(!config.ready(later));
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
    fn initial_window_request_uses_primary_scale_in_logical_coordinates() {
        let mut prepared = test_configuration(Instant::now()).prepared;
        std::sync::Arc::make_mut(&mut prepared.window.config).dimensions =
            config41::WindowDimensions::try_from("103x37".to_owned()).unwrap();
        std::sync::Arc::make_mut(&mut prepared.window.config).dpi_scale = None;
        std::sync::Arc::make_mut(&mut prepared.window.config).gutter = true;
        prepared.window.font_system = FontSystem::embedded(20.0, 1);

        assert_eq!(
            initial_window_request(&prepared, None),
            requested_window_size(&prepared, None)
        );
        for scale in [1.0, 1.25, 2.0, 2.25] {
            let request = initial_window_request(&prepared, Some(scale));
            assert!(matches!(request, Size::Logical(_)));
            let expected = WindowHost::fit_platform_window_size(
                requested_window_size(&prepared, Some(scale)).to_physical(scale),
                scale,
            );
            assert_eq!(request.to_physical::<u32>(scale), expected);
        }

        std::sync::Arc::make_mut(&mut prepared.window.config).dpi_scale = Some(1.25);
        let fixed = initial_window_request(&prepared, Some(2.0));
        assert!(matches!(fixed, Size::Physical(_)));
        let expected_fixed = WindowHost::fit_platform_window_size(
            requested_window_size(&prepared, Some(2.0)).to_physical(2.0),
            2.0,
        );
        assert_eq!(fixed.to_physical::<u32>(2.0), expected_fixed);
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
        configuration.reconcile_startup_fonts(&mut size, config.clone());
        assert!(!size.can_fit_fonts);

        // A new PTY window with fonts already loaded does not refit later.
        let mut configuration = test_configuration(Instant::now());
        configuration.prepared.start = WindowStart::Shell;
        configuration.prepared.window.font_system = FontSystem::embedded(config.font_size, 1);
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.reconcile_startup_fonts(&mut size, config.clone());
        assert!(!size.can_fit_fonts);

        // An eligible PTY window keeps font discovery pending for RenderHost
        // -> InitialFontMetrics so the window resizes atomically with the font
        // install, while a compositor-sized window installs already-finished
        // fonts immediately.
        let mut finished = test_configuration(Instant::now());
        finished.prepared.start = WindowStart::Shell;
        let finished_fonts = Some("term41-finished-during-settle-test-font".to_owned());
        std::sync::Arc::make_mut(&mut finished.prepared.window.config).fonts =
            finished_fonts.clone();
        finished.prepared.window.font_system =
            FontSystem::new(finished_fonts.clone(), config.font_size, 1);
        finished
            .prepared
            .window
            .font_system
            .wake_when_fonts_ready(std::thread::current());
        let deadline = Instant::now() + Duration::from_secs(5);
        while {
            let mut probe = finished.prepared.window.font_system.fork();
            probe.sync_loaded_fonts();
            probe.font_discovery_pending()
        } {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "font discovery did not finish");
            std::thread::park_timeout(remaining);
        }
        assert!(
            finished
                .prepared
                .window
                .font_system
                .font_discovery_pending()
        );
        let finished_config = finished.prepared.window.config.clone();
        let mut eligible_size = StartupSize::new(dimensions, dimensions);
        finished.reconcile_startup_fonts(&mut eligible_size, finished_config.clone());
        assert!(eligible_size.can_fit_fonts);
        assert!(
            finished
                .prepared
                .window
                .font_system
                .font_discovery_pending()
        );

        let mut compositor_size = StartupSize::new(PhysicalSize::new(1024, 768), dimensions);
        finished.reconcile_startup_fonts(&mut compositor_size, finished_config);
        assert!(!compositor_size.can_fit_fonts);
        assert!(
            !finished
                .prepared
                .window
                .font_system
                .font_discovery_pending()
        );

        // A config change during configure settling disables startup fitting
        // even if discovery was pending.
        let mut changed = test_configuration(Instant::now());
        changed.prepared.start = WindowStart::Shell;
        let pending_fonts = Some("term41-pending-discovery-test-font".to_owned());
        std::sync::Arc::make_mut(&mut changed.prepared.window.config).fonts = pending_fonts.clone();
        changed.prepared.window.font_system =
            FontSystem::new(pending_fonts.clone(), config.font_size, 1);
        let pending_config = changed.prepared.window.config.clone();
        let mut size = StartupSize::new(dimensions, dimensions);
        changed.reconcile_startup_fonts(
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
    fn confirming_a_dpi_fit_does_not_extend_the_configure_deadline() {
        let now = Instant::now();
        let target = PhysicalSize::new(1040, 651);
        let mut config = WindowConfiguration::new(
            test_configuration(now).prepared,
            ConfigureWait::Compositor {
                expected_resize: Some(target),
            },
            1.0,
            now,
        );
        config.resized(target, now + Duration::from_millis(25));
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);
        assert_eq!(config.expected_resize(), None);

        // Unexpected resizes after confirmation still extend the deadline.
        let later = now + Duration::from_millis(30);
        config.resized(PhysicalSize::new(1200, 800), later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);
    }
}
