use std::sync::Arc;

use renderer41::compute_gutter_width;
use winit::dpi::PhysicalSize;
use winit::error::OsError;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::Window;

use super::tab_lifecycle::sync_window_visibility;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::command_runtime::refresh_command_editor_view;
use crate::window_host::geometry::LayoutMetrics;
use crate::window_host::interaction::update_hovered_tab_bar_button;

pub(in crate::window_host) fn initial_window_dimensions(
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
    LayoutMetrics {
        cell_width,
        cell_height,
        gutter_width,
        tab_count: 1,
    }
    .grid_pixels((columns, rows))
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

fn whole_logical_units(
    pixels: u32,
    scale: f64,
) -> f64 {
    // Wayland, XWayland, and AppKit size windows in integer logical units.
    // Round up if the nearest representable extent would lose a row or column.
    let logical = (f64::from(pixels) / scale).round();
    if ((logical * scale).round() as u32) < pixels {
        logical + 1.0
    } else {
        logical
    }
}

fn whole_logical_extent(
    pixels: u32,
    scale: f64,
) -> u32 {
    (whole_logical_units(pixels, scale) * scale).round() as u32
}

fn fit_whole_logical_size(
    size: PhysicalSize<u32>,
    scale: f64,
) -> PhysicalSize<u32> {
    if !scale.is_finite() || scale <= 1.0 {
        return size;
    }
    PhysicalSize::new(
        whole_logical_extent(size.width, scale),
        whole_logical_extent(size.height, scale),
    )
}

impl WindowHost {
    pub(crate) fn uses_whole_logical_pixels(window: &Window) -> bool {
        #[cfg(target_os = "linux")]
        {
            super::window_display_backend(window) == super::WindowDisplayBackend::Wayland
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = window;
            false
        }
    }

    /// Round physical pixel sizes up to whole logical units on Linux and macOS
    /// whenever `scale > 1.0`.
    ///
    /// Wayland and AppKit size windows in integer logical units, and XWayland
    /// runs behind winit's X11 backend (even when `WAYLAND_DISPLAY` is unset)
    /// and quantizes X11 windows to whole logical pixels on HiDPI compositors.
    /// Rounding up uniformly on Linux/macOS is an intentional design choice:
    /// it prevents XWayland from rounding an odd physical extent down (losing a
    /// row or column) and avoids fragile XWayland probing or float-tolerance
    /// resize matching. The accepted tradeoff on native Xorg at `scale > 1.0`
    /// is up to one logical step of extra padding (which can widen extreme
    /// sub-scale fixed-`dpi_scale` cells by at most one cell).
    pub(crate) fn fit_platform_window_size(
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> PhysicalSize<u32> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            fit_whole_logical_size(size, scale)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = scale;
            size
        }
    }

    pub(crate) fn logical_window_size(
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> winit::dpi::LogicalSize<f64> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if scale.is_finite() && scale > 1.0 {
            return winit::dpi::LogicalSize::new(
                whole_logical_units(size.width, scale),
                whole_logical_units(size.height, scale),
            );
        }
        size.to_logical(scale)
    }

    pub(crate) fn fit_window_size(
        window: &Window,
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> PhysicalSize<u32> {
        let _ = window;
        Self::fit_platform_window_size(size, scale)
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
    pub(crate) fn request_inner_size(
        &mut self,
        size: PhysicalSize<u32>,
    ) -> bool {
        // An explicit size request takes precedence even if the window system
        // applies it later.
        self.metrics.initial_size = None;
        let Some(window) = &self.window else {
            return false;
        };
        let size = Self::fit_window_size(window, size, window.scale_factor());
        // An immediate resize, such as on Wayland, may not emit Resized.
        if let Some(applied) = window.request_inner_size(size) {
            let changed = self.metrics.window_size != applied.into();
            if changed || applied != size {
                self.handle_resize(applied);
            }
            return changed;
        }
        true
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
        let monitor_pixels = self.metrics.monitor_pixels;
        for endpoint in self.input.endpoints.values() {
            endpoint.run_host_command(terminal41::HostCommand::SetMonitorPixels(monitor_pixels));
        }
    }

    pub(crate) fn queue_resize(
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
        if self.metrics.window_size != size.into() {
            // Invalidate modal consent immediately so an A -> B -> A resize
            // burst before flush cannot accept a pre-resize frame.
            crate::window_host::mouse::cancel_overlay_mouse_press(&mut self.mouse);
            self.render
                .input_state
                .lock()
                .invalidate_consent_presentations();
        }
        self.metrics.pending_resize = Some(size);
    }

    pub(crate) fn flush_pending_resize(&mut self) {
        if let Some(size) = self.metrics.pending_resize.take() {
            self.update_monitor_size(false);
            self.handle_resize(size);
        }
    }

    pub(in crate::window_host) fn handle_resize(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        self.metrics.pending_resize = None;
        if self
            .metrics
            .initial_size
            .is_some_and(|initial| initial != size.into())
        {
            self.metrics.initial_size = None;
        }
        if let Some(scale_factor) = self.window.as_ref().map(|window| window.scale_factor())
            && self
                .backdrop
                .set_physical_size(size, scale_factor)
                .needs_surface_commit()
        {
            self.request_surface_commit();
        }
        sync_window_visibility(self);
        update_hovered_tab_bar_button(&self.render, None);
        let size_changed = self.metrics.window_size != size.into();
        if size_changed {
            self.startup.present_failures = 0;
            crate::window_host::mouse::cancel_overlay_mouse_press(&mut self.mouse);
            self.render
                .input_state
                .lock()
                .invalidate_consent_presentations();
        }
        self.metrics.window_size = size.into();
        let in_resize_border = crate::window_host::mouse::pointer_on_window_resize_border(self);
        self.render.input_state.lock().pointer_in_resize_border = in_resize_border;
        refresh_command_editor_view(self);
        self.handle_session_resize(size.width, size.height, size_changed);
    }
}

pub(crate) fn window_is_expanded(window: &Window) -> bool {
    window.is_maximized() || window.fullscreen().is_some()
}

pub(crate) fn request_window_grid_size(
    host: &mut WindowHost,
    cols: u32,
    rows: u32,
) {
    if host
        .input
        .active_tab
        .is_some_and(|tab_id| host.session.splits.is_pane_split(tab_id))
    {
        // Refit the active split layout in case an in-flight DECSCPP mutated
        // the pane grid before split host-resize suppression took effect.
        host.reconcile_active_tab_grid();
        return;
    }
    let layout = host.layout_metrics();
    let size = layout.grid_pixels((cols, rows));
    host.request_inner_size(size.into());
}

pub(crate) fn request_window_size_for_tab(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    if host.window.as_deref().is_some_and(window_is_expanded) {
        return;
    }
    if host.session.splits.is_pane_split(tab_id) {
        return;
    }
    let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let mirror = endpoint.input_mirror();
    let has_pending_resize = endpoint
        .pending_grid_resize_epoch
        .is_some_and(|epoch| mirror.host_resize_epoch < epoch)
        || (!endpoint.terminal_worker.is_started()
            && endpoint.terminal_worker.has_pending_host_commands());
    let (cols, rows) = if has_pending_resize && let Some(synced) = endpoint.synced_grid {
        synced
    } else {
        (mirror.viewport_cols, mirror.total_rows)
    };
    let layout = host.layout_metrics();
    if !layout.fits_grid(host.metrics.window_size, (cols, rows)) {
        host.request_inner_size(layout.grid_pixels((cols, rows)).into());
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
    assert_eq!(
        WindowHost::logical_window_size(fitted, scale).to_physical::<u32>(scale),
        fitted
    );
    assert_eq!(fit_whole_logical_size(requested, 1.0), requested);
    assert_eq!(fit_whole_logical_size(requested, f64::NAN), requested);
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

#[cfg(test)]
#[test]
fn switching_tabs_only_resizes_when_the_current_window_does_not_fit_the_grid() {
    let layout = LayoutMetrics {
        cell_width: 8,
        cell_height: 16,
        gutter_width: 12,
        tab_count: 1,
    };
    let size = (12 + 80 * 8 + 3, 24 + 24 * 16 + 5);
    assert!(layout.fits_grid(size, (80, 24)));
    assert!(!layout.fits_grid(size, (81, 24)));
    assert!(!layout.fits_grid(size, (80, 23)));
}
