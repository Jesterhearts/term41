use std::sync::Arc;

#[cfg(feature = "hardware-accelerated")]
use config41::Config;
#[cfg(feature = "hardware-accelerated")]
use font41::FontSystem;
#[cfg(feature = "hardware-accelerated")]
use renderer_sw41::StartupPresenter;
use renderer41::compute_gutter_width;
use winit::dpi::PhysicalSize;
use winit::error::OsError;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::Window;

use super::tab_lifecycle::sync_window_visibility;
use crate::renderer::RenderEvent;
use crate::window_host::StartupState;
use crate::window_host::WindowHost;
use crate::window_host::interaction::grid_window_pixels;
#[cfg(feature = "hardware-accelerated")]
use crate::window_host::present_startup_frame;
use crate::window_host::refresh_command_editor_view;
use crate::window_host::send;
use crate::window_host::update_hovered_tab_bar_button;

pub(super) fn initial_window_dimensions(
    dimensions: config41::WindowDimensions,
    cell_width: u32,
    cell_height: u32,
    gutter: bool,
) -> (u32, u32) {
    let gutter_width = if gutter {
        compute_gutter_width(cell_width)
    } else {
        0
    };
    let (columns, rows) = dimensions.grid();
    grid_window_pixels((columns, rows), (cell_width, cell_height), gutter_width)
}

pub(crate) fn initial_window_size(
    dimensions: config41::WindowDimensions,
    cell_width: u32,
    cell_height: u32,
    gutter: bool,
    fixed_pixels: bool,
) -> winit::dpi::Size {
    let (width, height) = initial_window_dimensions(dimensions, cell_width, cell_height, gutter);
    if fixed_pixels {
        winit::dpi::Size::Physical(PhysicalSize::new(width, height))
    } else {
        winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(width.into(), height.into()))
    }
}

fn whole_logical_extent(
    pixels: u32,
    scale: f64,
) -> u32 {
    // Wayland uses integer logical dimensions. Round up if the nearest
    // representable extent would lose a row or column.
    let logical = (f64::from(pixels) / scale).round();
    let to_pixels = |logical: f64| (logical * scale).round() as u32;
    if to_pixels(logical) < pixels {
        to_pixels(logical + 1.0)
    } else {
        to_pixels(logical)
    }
}

fn fit_whole_logical_size(
    size: PhysicalSize<u32>,
    scale: f64,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        whole_logical_extent(size.width, scale),
        whole_logical_extent(size.height, scale),
    )
}

pub(super) fn finish_software_background_update(
    startup: &mut StartupState,
    window: Option<&winit::window::Window>,
    opacity: f32,
) {
    if opacity == 0.0 && startup.present_failures == 0 {
        startup.next_redraw = None;
    }
    if let Some(window) = window {
        window.request_redraw();
    }
}

impl WindowHost {
    pub(crate) fn uses_whole_logical_pixels(window: &Window) -> bool {
        #[cfg(target_os = "linux")]
        {
            use winit::raw_window_handle::HasWindowHandle;
            use winit::raw_window_handle::RawWindowHandle;

            window
                .window_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = window;
            false
        }
    }

    pub(crate) fn fit_window_size(
        window: &Window,
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> PhysicalSize<u32> {
        if Self::uses_whole_logical_pixels(window) {
            fit_whole_logical_size(size, scale)
        } else {
            size
        }
    }
}

fn window_attributes(
    size: winit::dpi::Size,
    maximized: bool,
    opacity: f32,
) -> winit::window::WindowAttributes {
    // Keep the windowed size so Wayland can restore it on a titlebar drag.
    Window::default_attributes()
        .with_decorations(false)
        .with_resizable(true)
        .with_title("term41")
        .with_transparent(opacity < 1.0)
        .with_inner_size(size)
        .with_maximized(maximized)
}

pub(crate) fn create_window(
    event_loop: &ActiveEventLoop,
    size: winit::dpi::Size,
    maximized: bool,
    opacity: f32,
    #[cfg(target_os = "linux")] activation: Option<winit::window::ActivationToken>,
) -> Result<Arc<Window>, OsError> {
    let attrs = window_attributes(size, maximized, opacity);
    #[cfg(target_os = "linux")]
    let attrs = attrs.with_name(
        crate::window_host::DESKTOP_APP_ID,
        crate::window_host::DESKTOP_APP_ID,
    );
    #[cfg(target_os = "linux")]
    let attrs = if let Some(token) = activation {
        use winit::platform::startup_notify::WindowAttributesExtStartupNotify;
        attrs.with_activation_token(token)
    } else {
        attrs
    };

    let window = event_loop.create_window(attrs)?;
    window.set_ime_allowed(true);
    window.set_ime_purpose(winit::window::ImePurpose::Terminal);
    Ok(Arc::new(window))
}

impl WindowHost {
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn start_presenting(
        &mut self,
        window: &Arc<Window>,
        fonts: FontSystem,
        config: &Config,
    ) {
        let scale_factor = config
            .dpi_scale
            .map(f64::from)
            .unwrap_or_else(|| window.scale_factor());
        self.startup.presenter = StartupPresenter::new(
            window.clone(),
            fonts,
            scale_factor,
            config.gutter,
            self.startup.app_started,
        );
        self.startup.present_failures = 0;
        if present_startup_frame(self, window) {
            window.request_redraw();
        }
    }

    pub(crate) fn request_inner_size(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        // An explicit size request takes precedence even if the window system
        // applies it later.
        self.metrics.initial_size = None;
        let Some(window) = &self.window else { return };
        let size = Self::fit_window_size(window, size, window.scale_factor());
        // An immediate resize, such as on Wayland, may not emit Resized.
        if let Some(applied) = window.request_inner_size(size)
            && (self.metrics.window_size != applied.into() || applied != size)
        {
            self.handle_resize(applied);
        }
    }

    pub(crate) fn update_monitor_size(
        &mut self,
        new_endpoint: bool,
    ) {
        let pixels = self
            .window
            .as_ref()
            .and_then(|window| window.current_monitor())
            .map(|monitor| monitor.size().into());
        if !new_endpoint && (pixels.is_none() || self.metrics.monitor_pixels == pixels) {
            return;
        }
        self.metrics.monitor_pixels = pixels.or(self.metrics.monitor_pixels);
        for endpoint in self.input.endpoints.values() {
            endpoint.terminal.lock().protocol.monitor_pixels = self.metrics.monitor_pixels;
        }
    }

    pub(in crate::window_host) fn handle_resize(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        if self
            .metrics
            .initial_size
            .is_some_and(|initial| initial != size.into())
        {
            self.metrics.initial_size = None;
        }
        sync_window_visibility(self);
        update_hovered_tab_bar_button(&self.render, None);
        if self.metrics.window_size != size.into() {
            self.startup.present_failures = 0;
            if let Some(modal) = &mut self.modals.permission_modal {
                modal.pressed = None;
            }
            self.render
                .input_state
                .lock()
                .invalidate_consent_presentations();
        }
        self.metrics.window_size = size.into();
        refresh_command_editor_view(self);
        send(
            &self.render,
            RenderEvent::Resized {
                width: size.width,
                height: size.height,
            },
        );
    }
}

#[cfg(test)]
#[test]
fn wayland_rounding_does_not_shrink_the_requested_grid_extent() {
    assert_eq!(whole_logical_extent(1040, 1.25), 1040);
    assert_eq!(whole_logical_extent(1042, 1.25), 1043);
    assert_eq!(whole_logical_extent(1045, 2.25), 1046);

    let cell_width = 11;
    let (width, height) = initial_window_dimensions(Default::default(), cell_width, 18, true);
    let scale = 2.25;
    assert_eq!(width, 892);
    let nearest = PhysicalSize::new(width, height)
        .to_logical::<u32>(scale)
        .to_physical::<u32>(scale);
    assert_eq!(nearest.width, 891);
    let columns = |width| (width - compute_gutter_width(cell_width)) / cell_width;
    assert_eq!(columns(nearest.width), 79);
    let fitted = fit_whole_logical_size(PhysicalSize::new(width, height), scale);
    assert_eq!(columns(fitted.width), 80);
}

#[cfg(test)]
#[test]
fn wayland_grid_resize_keeps_the_requested_size_after_backend_rounding() {
    let scale = 2.25;
    let requested = PhysicalSize::new(892, 433);
    assert_eq!(
        requested.to_logical::<u32>(scale).to_physical::<u32>(scale),
        PhysicalSize::new(891, 432)
    );
    let fitted = fit_whole_logical_size(requested, scale);
    assert_eq!(fitted, PhysicalSize::new(893, 434));
    assert_eq!(
        fitted.to_logical::<u32>(scale).to_physical::<u32>(scale),
        fitted
    );
}

#[test]
fn maximized_startup_preserves_the_windowed_size_for_restore() {
    let size = winit::dpi::Size::Physical(PhysicalSize::new(800, 480));
    let windowed = window_attributes(size, false, 1.0);
    assert_eq!(windowed.inner_size, Some(size));
    assert!(!windowed.maximized);
    assert!(windowed.fullscreen.is_none());
    let maximized = window_attributes(size, true, 1.0);
    assert_eq!(maximized.inner_size, Some(size));
    assert!(maximized.maximized);
    assert!(maximized.fullscreen.is_none());
}
