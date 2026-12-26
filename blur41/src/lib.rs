#![deny(unsafe_code)]

//! Cross-platform facade for OS and compositor window backdrop blur.

use std::num::NonZeroU32;

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod unsupported;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use unsupported as platform;
#[cfg(windows)]
use windows as platform;

pub const MAX_BLUR_RADIUS: u32 = 100;

/// Validated blur radius in `[1, MAX_BLUR_RADIUS]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlurRadius(NonZeroU32);

impl BlurRadius {
    pub fn new(radius: u32) -> Option<Self> {
        let clamped = radius.min(MAX_BLUR_RADIUS);
        NonZeroU32::new(clamped).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

/// Desired OS backdrop blur state for a translucent window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlurMode {
    #[default]
    Off,
    On(BlurRadius),
}

impl BlurMode {
    pub fn off() -> Self {
        Self::Off
    }

    pub fn from_radius(radius: u32) -> Self {
        match BlurRadius::new(radius) {
            Some(radius) => Self::On(radius),
            None => Self::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        matches!(self, Self::On(_))
    }

    pub fn radius(self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::On(radius) => Some(radius.get()),
        }
    }
}

/// Surface-local logical size of a window in compositor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalSize {
    pub width: u32,
    pub height: u32,
}

impl LogicalSize {
    pub fn new(
        width: u32,
        height: u32,
    ) -> Self {
        Self { width, height }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn region_dimensions(self) -> (i32, i32) {
        let clamp = |value: u32| i32::try_from(value).unwrap_or(i32::MAX).max(1);
        (clamp(self.width), clamp(self.height))
    }
}

/// Display-level backdrop blur manager shared across windows in one event loop.
pub struct BlurHost {
    inner: platform::Host,
}

impl BlurHost {
    /// Connect to the platform backdrop blur interface for `display`.
    ///
    /// Unsupported compositors or connection failures degrade to a no-op host.
    pub fn new(display: impl HasDisplayHandle + 'static) -> Self {
        Self {
            inner: platform::Host::new(Box::new(display)),
        }
    }

    /// Create a no-op host for tests or before a display handle is available.
    pub fn inactive() -> Self {
        Self {
            inner: platform::Host::inactive(),
        }
    }

    /// Drain pending compositor events without blocking.
    pub fn dispatch_pending(&self) {
        self.inner.dispatch_pending();
    }

    /// Attach backdrop blur state to `window`.
    ///
    /// The returned [`WindowBlur`] keeps `window` alive until its platform blur
    /// resources have been released on drop. The accompanying [`BlurUpdate`]
    /// reports whether the initial blur state requires a surface commit (for
    /// example on Wayland when attaching to an already-mapped window).
    pub fn attach<W>(
        &self,
        window: W,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> (WindowBlur, BlurUpdate)
    where
        W: HasWindowHandle + 'static,
    {
        let (inner, update) = self.inner.attach(&window, mode, logical_size);
        let blur = WindowBlur {
            inner,
            mode,
            logical_size,
            // Drop the platform blur object before releasing the window handle.
            window: Box::new(window),
        };
        (blur, update)
    }
}

/// Result of updating a window's backdrop blur state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlurUpdate {
    /// The requested blur state or region was already active.
    Unchanged,
    /// The platform applied the update immediately.
    Applied,
    /// The platform queued double-buffered surface state (for example on
    /// Wayland). The caller should request a redraw so the renderer commits the
    /// surface together with its next frame.
    NeedsSurfaceCommit,
}

impl BlurUpdate {
    pub fn needs_surface_commit(self) -> bool {
        matches!(self, Self::NeedsSurfaceCommit)
    }
}

/// Per-window backdrop blur handle. Releases platform blur state on drop.
///
/// On double-buffered compositors such as Wayland, `blur41` never calls
/// `wl_surface.commit()` directly because that would prematurely commit
/// unrelated pending surface state (such as buffer scale or configure acks).
/// Instead, [`WindowBlur::set_mode`] and [`WindowBlur::set_logical_size`]
/// return [`BlurUpdate::NeedsSurfaceCommit`] when the renderer should present
/// a frame to commit the queued blur state.
pub struct WindowBlur {
    inner: platform::WindowHandle,
    mode: BlurMode,
    logical_size: LogicalSize,
    window: Box<dyn HasWindowHandle>,
}

impl WindowBlur {
    pub fn mode(&self) -> BlurMode {
        self.mode
    }

    /// Update the window's backdrop blur state.
    pub fn set_mode(
        &mut self,
        mode: BlurMode,
    ) -> BlurUpdate {
        if self.mode == mode && !self.inner.needs_retry(mode) {
            return BlurUpdate::Unchanged;
        }
        self.mode = mode;
        self.inner.set_mode(&*self.window, mode, self.logical_size)
    }

    /// Update the window's logical size for compositors that require an
    /// explicit surface-local blur region.
    pub fn set_logical_size(
        &mut self,
        logical_size: LogicalSize,
    ) -> BlurUpdate {
        if self.logical_size == logical_size && !self.inner.needs_retry(self.mode) {
            return BlurUpdate::Unchanged;
        }
        self.logical_size = logical_size;
        self.inner
            .set_logical_size(&*self.window, self.mode, logical_size)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use raw_window_handle::HandleError;
    use raw_window_handle::WindowHandle;

    use super::*;

    struct TestWindow {
        dropped: Rc<Cell<bool>>,
    }

    impl HasWindowHandle for TestWindow {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            Err(HandleError::Unavailable)
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    #[test]
    fn blur_mode_clamps_and_rejects_zero_radius() {
        assert_eq!(BlurMode::from_radius(0), BlurMode::Off);
        assert!(!BlurMode::Off.is_enabled());
        assert_eq!(BlurMode::Off.radius(), None);

        let normal = BlurMode::from_radius(20);
        assert!(normal.is_enabled());
        assert_eq!(normal.radius(), Some(20));

        let capped = BlurMode::from_radius(500);
        assert_eq!(capped.radius(), Some(MAX_BLUR_RADIUS));
    }

    #[test]
    fn logical_size_region_clamps_to_positive_i32_bounds() {
        assert_eq!(LogicalSize::new(0, 0).region_dimensions(), (1, 1));
        assert_eq!(LogicalSize::new(800, 600).region_dimensions(), (800, 600));
        assert_eq!(
            LogicalSize::new(u32::MAX, 10).region_dimensions(),
            (i32::MAX, 10)
        );
    }

    #[test]
    fn window_blur_tracks_mode_transitions_and_releases_window_on_drop() {
        let host = BlurHost::inactive();
        let dropped = Rc::new(Cell::new(false));
        let (mut blur, initial_update) = host.attach(
            TestWindow {
                dropped: Rc::clone(&dropped),
            },
            BlurMode::Off,
            LogicalSize::new(800, 600),
        );
        assert_eq!(initial_update, BlurUpdate::Unchanged);
        assert!(!dropped.get());
        assert_eq!(blur.mode(), BlurMode::Off);
        assert_eq!(blur.set_mode(BlurMode::Off), BlurUpdate::Unchanged);
        assert_eq!(
            blur.set_mode(BlurMode::from_radius(20)),
            BlurUpdate::Unchanged
        );
        assert_eq!(blur.mode().radius(), Some(20));
        assert_eq!(
            blur.set_mode(BlurMode::from_radius(20)),
            BlurUpdate::Unchanged
        );
        assert_eq!(
            blur.set_logical_size(LogicalSize::new(1024, 768)),
            BlurUpdate::Unchanged
        );
        assert_eq!(blur.set_mode(BlurMode::Off), BlurUpdate::Unchanged);
        drop(blur);
        assert!(dropped.get());
    }
}
