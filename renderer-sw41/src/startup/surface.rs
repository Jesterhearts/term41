#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use softbuffer::Context;
use softbuffer::Surface;
use winit::window::Window;

/// Error returned while resizing, acquiring, or presenting a software surface.
#[derive(Debug)]
pub enum PresentError {
    Softbuffer(softbuffer::SoftBufferError),
    Platform(String),
}

impl fmt::Display for PresentError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Softbuffer(err) => err.fmt(f),
            Self::Platform(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PresentError {}

impl From<softbuffer::SoftBufferError> for PresentError {
    fn from(err: softbuffer::SoftBufferError) -> Self {
        Self::Softbuffer(err)
    }
}

/// Platform surface backing [`super::StartupPresenter`].
///
/// Opaque windows (and X11 transparent visuals, where `softbuffer` already
/// transmits all 32 bits unchanged) use `softbuffer`. Translucent windows on
/// Wayland, macOS, and Windows use dedicated alpha-preserving presenters so
/// premultiplied `0xAARRGGBB` buffers reach the compositor intact.
pub(super) struct PresentSurface(SurfaceKind);

enum SurfaceKind {
    Softbuffer {
        _context: Context<Arc<Window>>,
        surface: Surface<Arc<Window>, Arc<Window>>,
        supports_alpha: bool,
    },
    #[cfg(target_os = "linux")]
    WaylandAlpha(Box<wayland::WaylandAlphaSurface>),
    #[cfg(target_os = "macos")]
    MacosAlpha(macos::MacosAlphaSurface),
    #[cfg(windows)]
    WindowsAlpha(windows::WindowsAlphaSurface),
}

impl PresentSurface {
    /// Create a surface for `window`. Returns the surface and whether it
    /// preserves the premultiplied alpha channel of `0xAARRGGBB` pixels.
    pub(super) fn new(
        window: Arc<Window>,
        translucent: bool,
    ) -> Option<(Self, bool)> {
        if translucent && let Some(alpha_surface) = Self::try_new_alpha(&window) {
            return Some((Self(alpha_surface), true));
        }

        let context = match Context::new(window.clone()) {
            Ok(context) => context,
            Err(err) => {
                warn!("startup presenter: context init failed: {err}");
                return None;
            }
        };
        let surface = match Surface::new(&context, window.clone()) {
            Ok(surface) => surface,
            Err(err) => {
                warn!("startup presenter: surface init failed: {err}");
                return None;
            }
        };
        let supports_alpha = translucent && softbuffer_preserves_alpha(&window);
        if translucent && !supports_alpha {
            warn!(
                "software window transparency is unavailable on this surface; using opaque colors"
            );
        }
        Some((
            Self(SurfaceKind::Softbuffer {
                _context: context,
                surface,
                supports_alpha,
            }),
            supports_alpha,
        ))
    }

    pub(super) fn supports_alpha(&self) -> bool {
        match &self.0 {
            SurfaceKind::Softbuffer { supports_alpha, .. } => *supports_alpha,
            #[cfg(target_os = "linux")]
            SurfaceKind::WaylandAlpha(_) => true,
            #[cfg(target_os = "macos")]
            SurfaceKind::MacosAlpha(_) => true,
            #[cfg(windows)]
            SurfaceKind::WindowsAlpha(_) => true,
        }
    }

    pub(super) fn recreate(
        &mut self,
        window: Arc<Window>,
    ) -> Result<(), PresentError> {
        let translucent = self.supports_alpha();
        if let SurfaceKind::Softbuffer {
            _context,
            surface,
            supports_alpha,
        } = &mut self.0
        {
            if *supports_alpha && !softbuffer_preserves_alpha(&window) {
                return Err(PresentError::Platform(
                    "recreated software surface lost alpha support".into(),
                ));
            }
            *surface = Surface::new(_context, window)?;
            return Ok(());
        }
        let (replacement, supports_alpha) = Self::new(window, translucent)
            .ok_or_else(|| PresentError::Platform("cannot recreate software surface".into()))?;
        if translucent && !supports_alpha {
            return Err(PresentError::Platform(
                "recreated software surface lost alpha support".into(),
            ));
        }
        *self = replacement;
        Ok(())
    }

    pub(super) fn present_with<R>(
        &mut self,
        window: &Window,
        width: NonZeroU32,
        height: NonZeroU32,
        paint: impl FnOnce(&mut [u32]) -> R,
    ) -> Result<(R, Result<(), PresentError>), PresentError> {
        match &mut self.0 {
            SurfaceKind::Softbuffer { surface, .. } => {
                surface.resize(width, height)?;
                let mut buffer = surface.buffer_mut()?;
                let result = paint(buffer.as_mut());
                window.pre_present_notify();
                let presented = buffer.present().map_err(PresentError::from);
                Ok((result, presented))
            }
            #[cfg(target_os = "linux")]
            SurfaceKind::WaylandAlpha(surface) => {
                surface.present_with(window, width, height, paint)
            }
            #[cfg(target_os = "macos")]
            SurfaceKind::MacosAlpha(surface) => surface.present_with(window, width, height, paint),
            #[cfg(windows)]
            SurfaceKind::WindowsAlpha(surface) => {
                surface.present_with(window, width, height, paint)
            }
        }
    }

    fn try_new_alpha(window: &Arc<Window>) -> Option<SurfaceKind> {
        #[cfg(target_os = "linux")]
        if let Some(surface) = wayland::WaylandAlphaSurface::new(window.clone()) {
            return Some(SurfaceKind::WaylandAlpha(Box::new(surface)));
        }
        #[cfg(target_os = "macos")]
        if let Some(surface) = macos::MacosAlphaSurface::new(window.clone()) {
            return Some(SurfaceKind::MacosAlpha(surface));
        }
        #[cfg(windows)]
        if let Some(surface) = windows::WindowsAlphaSurface::new(window.clone()) {
            return Some(SurfaceKind::WindowsAlpha(surface));
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = window;
        None
    }
}

fn softbuffer_preserves_alpha(window: &Window) -> bool {
    #[cfg(target_os = "linux")]
    {
        // On X11, softbuffer forwards all 32 bits unchanged, so alpha is
        // composited only when the window has a 32-bit ARGB visual and a
        // compositing manager owns the screen's `_NET_WM_CM_S<n>` selection.
        x11::window_supports_alpha(window)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        false
    }
}
