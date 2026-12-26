use std::sync::Arc;

use blur41::BlurHost;
use blur41::BlurMode;
use blur41::BlurUpdate;
use blur41::LogicalSize;
use blur41::WindowBlur;
use config41::BackgroundBlur;
use winit::dpi::PhysicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

/// Display-level backdrop blur manager owned by the application event loop.
#[derive(Default)]
pub(crate) struct BackdropHost {
    host: Option<BlurHost>,
}

impl BackdropHost {
    /// Connect to the platform backdrop blur interface once an event loop is
    /// active.
    pub(crate) fn connect(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if self.host.is_none() {
            self.host = Some(BlurHost::new(event_loop.owned_display_handle()));
        }
    }

    /// Drain pending platform compositor events without blocking.
    pub(crate) fn dispatch_pending(&self) {
        if let Some(host) = &self.host {
            host.dispatch_pending();
        }
    }

    /// Attach backdrop blur tracking to a newly created window.
    ///
    /// Opaque windows stay detached so the platform does not perform blur work
    /// (such as extending the DWM frame into the client area on Windows) when
    /// nothing behind the window can show through.
    pub(crate) fn attach(
        &self,
        window: Arc<Window>,
        opacity: f32,
        blur: BackgroundBlur,
        size: PhysicalSize<u32>,
        scale_factor: f64,
    ) -> (WindowBackdrop, BlurUpdate) {
        let mode = effective_blur_mode(opacity, blur);
        if is_translucent_opacity(opacity)
            && let Some(host) = &self.host
        {
            let logical = physical_to_logical_size(size, scale_factor);
            let (handle, update) = host.attach(window, mode, logical);
            return (
                WindowBackdrop {
                    opacity,
                    handle: Some(handle),
                },
                update,
            );
        }
        (WindowBackdrop::inactive(opacity), BlurUpdate::Unchanged)
    }
}

/// Per-window backdrop blur state and creation-time opacity.
pub(crate) struct WindowBackdrop {
    opacity: f32,
    handle: Option<WindowBlur>,
}

impl WindowBackdrop {
    pub(crate) fn inactive(opacity: f32) -> Self {
        Self {
            opacity,
            handle: None,
        }
    }

    /// Creation-time window opacity locked to the native window's transparency.
    #[cfg(any(feature = "hardware-accelerated", test))]
    pub(crate) fn opacity(&self) -> f32 {
        self.opacity
    }

    /// Apply a live configuration update to this window's backdrop blur.
    pub(crate) fn set_blur(
        &mut self,
        blur: BackgroundBlur,
    ) -> BlurUpdate {
        let mode = effective_blur_mode(self.opacity, blur);
        match &mut self.handle {
            Some(handle) => handle.set_mode(mode),
            None => BlurUpdate::Unchanged,
        }
    }

    /// Update the surface-local logical blur region from physical window
    /// dimensions.
    pub(crate) fn set_physical_size(
        &mut self,
        size: PhysicalSize<u32>,
        scale_factor: f64,
    ) -> BlurUpdate {
        if size.width == 0 || size.height == 0 {
            return BlurUpdate::Unchanged;
        }
        let logical = physical_to_logical_size(size, scale_factor);
        match &mut self.handle {
            Some(handle) => handle.set_logical_size(logical),
            None => BlurUpdate::Unchanged,
        }
    }

    /// Re-synchronize the logical blur region from `window`'s current size and
    /// scale.
    pub(crate) fn sync_window_size(
        &mut self,
        window: &Window,
    ) -> BlurUpdate {
        self.set_physical_size(window.inner_size(), window.scale_factor())
    }
}

fn is_translucent_opacity(opacity: f32) -> bool {
    opacity.is_finite() && opacity < 1.0
}

pub(crate) fn effective_blur_mode(
    opacity: f32,
    blur: BackgroundBlur,
) -> BlurMode {
    if !is_translucent_opacity(opacity) {
        return BlurMode::Off;
    }
    match blur {
        BackgroundBlur::Disabled => BlurMode::Off,
        BackgroundBlur::Enabled(radius) => BlurMode::from_radius(radius.get()),
    }
}

pub(crate) fn physical_to_logical_size(
    size: PhysicalSize<u32>,
    scale_factor: f64,
) -> LogicalSize {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let convert = |pixels: u32| -> u32 {
        // Round up so fractional Wayland scales never leave an unblurred
        // 1-pixel strip along the right or bottom edge of the surface.
        let logical = (f64::from(pixels) / scale).ceil();
        if !logical.is_finite() || logical <= 0.0 {
            0
        } else if logical >= f64::from(u32::MAX) {
            u32::MAX
        } else {
            logical as u32
        }
    };
    LogicalSize::new(convert(size.width), convert(size.height))
}

#[cfg(test)]
mod tests {
    use config41::BackgroundBlur;
    use config41::BackgroundBlurRadius;

    use super::*;

    #[test]
    fn effective_blur_mode_requires_translucent_opacity() {
        let enabled = BackgroundBlur::Enabled(BackgroundBlurRadius::new(24).unwrap());
        assert_eq!(effective_blur_mode(1.0, enabled), BlurMode::Off);
        assert_eq!(effective_blur_mode(1.5, enabled), BlurMode::Off);
        assert_eq!(effective_blur_mode(f32::NAN, enabled), BlurMode::Off);
        assert_eq!(
            effective_blur_mode(0.85, BackgroundBlur::Disabled),
            BlurMode::Off
        );
        assert_eq!(
            effective_blur_mode(0.85, enabled),
            BlurMode::from_radius(24)
        );
        assert_eq!(effective_blur_mode(0.0, enabled), BlurMode::from_radius(24));
    }

    #[test]
    fn physical_to_logical_size_rounds_up_fractional_scales_and_handles_invalid_scales() {
        assert_eq!(
            physical_to_logical_size(PhysicalSize::new(1600, 900), 2.0),
            LogicalSize::new(800, 450)
        );
        assert_eq!(
            physical_to_logical_size(PhysicalSize::new(1001, 601), 1.5),
            LogicalSize::new(668, 401)
        );
        assert_eq!(
            physical_to_logical_size(PhysicalSize::new(0, 0), 1.5),
            LogicalSize::new(0, 0)
        );
        assert_eq!(
            physical_to_logical_size(PhysicalSize::new(800, 600), 0.0),
            LogicalSize::new(800, 600)
        );
        assert_eq!(
            physical_to_logical_size(PhysicalSize::new(800, 600), f64::NAN),
            LogicalSize::new(800, 600)
        );
    }

    #[test]
    fn inactive_window_backdrop_preserves_opacity_and_is_a_noop() {
        let mut backdrop = WindowBackdrop::inactive(0.75);
        assert_eq!(backdrop.opacity(), 0.75);
        assert_eq!(
            backdrop.set_blur(BackgroundBlur::Enabled(BackgroundBlurRadius::DEFAULT)),
            BlurUpdate::Unchanged
        );
        assert_eq!(
            backdrop.set_physical_size(PhysicalSize::new(800, 600), 1.0),
            BlurUpdate::Unchanged
        );
    }
}
