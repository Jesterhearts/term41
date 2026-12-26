use std::num::NonZeroU32;
use std::sync::Arc;

use font41::FontSystem;
use palette::Srgb;
use renderer41::DialogPresentation;
use renderer41::Overlays;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TerminalFrame;
use renderer41::layout::window_grid_dimensions;
use renderer41::overlay::ImeAnchor;
use utils41::Instant;
use winit::window::Window;

use super::alpha::SurfaceAlpha;
use super::painter::Painter;
use super::painter::StartupChrome;
use super::surface::PresentError;
use super::surface::PresentSurface;

#[derive(Default)]
pub struct ImeCursorTracker {
    area: Option<ImeCursorArea>,
}

#[derive(PartialEq)]
struct ImeCursorArea {
    anchor: ImeAnchor,
    scale_bits: u64,
}

impl ImeCursorTracker {
    pub fn update(
        &mut self,
        window: &Window,
        anchor: Option<ImeAnchor>,
    ) {
        let Some((x, y, width, height)) = self.take_update(anchor, window.scale_factor()) else {
            return;
        };
        window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(x as f64, y as f64),
            winit::dpi::PhysicalSize::new(width as f64, height as f64),
        );
    }

    fn take_update(
        &mut self,
        anchor: Option<ImeAnchor>,
        scale_factor: f64,
    ) -> Option<ImeAnchor> {
        // The platform can map the same physical area to different logical
        // pixels.
        let next = anchor.map(|anchor| ImeCursorArea {
            anchor,
            scale_bits: scale_factor.to_bits(),
        });
        if self.area == next {
            return None;
        }
        self.area = next;
        anchor
    }

    pub fn clear(&mut self) {
        self.area = None;
    }
}

pub struct StartupPresenter {
    surface: PresentSurface,
    painter: Painter,
    initial_background: Srgb<u8>,
    ime_cursor: ImeCursorTracker,
}

impl StartupPresenter {
    /// Use the application's start time to keep blink and animation phases
    /// consistent if the host later hands the window to the GPU renderer.
    pub fn new(
        window: Arc<Window>,
        font_system: FontSystem,
        scale_factor: f64,
        gutter_enabled: bool,
        app_started: Instant,
    ) -> Option<Self> {
        Self::with_opacity(
            window,
            font_system,
            scale_factor,
            gutter_enabled,
            1.0,
            Srgb::new(0, 0, 0),
            app_started,
        )
    }

    /// Create a software presenter configured for `opacity` and initial base
    /// color `initial_background`.
    ///
    /// If `opacity < 1.0` and the platform surface cannot preserve alpha, the
    /// presenter falls back to opaque presentation so colors are never
    /// darkened by uncomposited premultiplication.
    pub fn with_opacity(
        window: Arc<Window>,
        mut font_system: FontSystem,
        scale_factor: f64,
        gutter_enabled: bool,
        opacity: f32,
        initial_background: Srgb<u8>,
        app_started: Instant,
    ) -> Option<Self> {
        let requested_translucent = SurfaceAlpha::from_opacity(opacity).is_translucent();
        let (surface, supports_alpha) = PresentSurface::new(window, requested_translucent)?;

        if scale_factor != 1.0 {
            font_system.set_scale_factor(scale_factor as f32);
        }

        let mut painter = Painter::new(font_system, app_started, gutter_enabled);
        if supports_alpha {
            painter.set_opacity(opacity);
        }

        Some(Self {
            surface,
            painter,
            initial_background,
            ime_cursor: ImeCursorTracker::default(),
        })
    }

    pub fn painter(&self) -> &Painter {
        &self.painter
    }

    pub fn painter_mut(&mut self) -> &mut Painter {
        &mut self.painter
    }

    pub fn invalidate_ime_cursor_area(&mut self) {
        self.ime_cursor.clear();
    }

    pub fn recreate_surface(
        &mut self,
        window: Arc<Window>,
    ) -> Result<(), PresentError> {
        self.surface.recreate(window)
    }

    /// Map the window so the compositor can configure it before a child starts.
    pub fn present_initial_surface(
        &mut self,
        window: &Window,
    ) -> Result<(), PresentError> {
        self.present_background(window).map(|_| ())
    }

    pub fn present_background(
        &mut self,
        window: &Window,
    ) -> Result<Option<Instant>, PresentError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        let backing = self.initial_background;
        let ((_, deadline), presented) =
            self.surface.present_with(window, width, height, |buffer| {
                self.painter.paint_background(
                    buffer,
                    width.get() as usize,
                    height.get() as usize,
                    backing,
                    Instant::now(),
                )
            })?;
        presented?;
        self.invalidate_ime_cursor_area();
        Ok(deadline)
    }

    pub fn present_frame(
        &mut self,
        window: &Arc<Window>,
        terminal: TerminalFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
    ) -> Result<Option<Instant>, PresentError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);

        let overlays = overlays.resolve();
        let (painted, presented) = self
            .surface
            .present_with(window, width, height, |buffer| {
                self.painter.draw(
                    buffer,
                    (width.get(), height.get()),
                    terminal,
                    &overlays,
                    StartupChrome {
                        sampled_at: None,
                        frame: chrome,
                    },
                )
            })
            .inspect_err(|err| warn!("startup presenter: surface draw failed: {err}"))?;
        overlays.record_dialog_presentation(
            match (presented.is_ok(), painted.dialog_painted) {
                (true, true) => DialogPresentation::Complete,
                (true, false) => DialogPresentation::Incomplete,
                (false, _) => DialogPresentation::Failed,
            },
            painted.consent_geometry,
            painted.gutter_px,
            Instant::now(),
        );
        if let Err(err) = presented {
            warn!("startup presenter: present failed: {err}");
            self.painter.invalidate();
            return Err(err);
        }

        self.ime_cursor.update(window, painted.ime_anchor);

        Ok(painted.next_redraw)
    }

    pub fn present_split_frame(
        &mut self,
        window: &Arc<Window>,
        split: SplitFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
    ) -> Result<Option<Instant>, PresentError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);

        let overlays = overlays.resolve();
        let (painted, presented) = self
            .surface
            .present_with(window, width, height, |buffer| {
                self.painter.draw_split(
                    buffer,
                    (width.get(), height.get()),
                    split,
                    &overlays,
                    StartupChrome {
                        sampled_at: None,
                        frame: chrome,
                    },
                )
            })
            .inspect_err(|err| warn!("startup presenter: surface draw failed: {err}"))?;
        overlays.record_dialog_presentation(
            match (presented.is_ok(), painted.dialog_painted) {
                (true, true) => DialogPresentation::Complete,
                (true, false) => DialogPresentation::Incomplete,
                (false, _) => DialogPresentation::Failed,
            },
            painted.consent_geometry,
            painted.gutter_px,
            Instant::now(),
        );
        if let Err(err) = presented {
            warn!("startup presenter: present failed: {err}");
            self.painter.invalidate();
            return Err(err);
        }

        self.ime_cursor.update(window, painted.ime_anchor);

        Ok(painted.next_redraw)
    }
}

#[test]
fn ime_cursor_area_is_resent_after_scale_change_or_missing_anchor() {
    let mut tracker = ImeCursorTracker::default();
    let anchor = Some((8.0, 16.0, 8.0, 16.0));

    assert_eq!(tracker.take_update(anchor, 1.0), anchor);
    assert_eq!(tracker.take_update(anchor, 1.0), None);
    assert_eq!(tracker.take_update(anchor, 1.5), anchor);
    assert_eq!(tracker.take_update(anchor, 1.5), None);

    assert_eq!(tracker.take_update(None, 1.5), None);
    assert_eq!(tracker.take_update(anchor, 1.5), anchor);

    tracker.clear();
    assert_eq!(tracker.take_update(anchor, 1.5), anchor);
}

pub fn startup_grid_dimensions(
    fonts: &FontSystem,
    gutter_enabled: bool,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    window_grid_dimensions(fonts, gutter_enabled, (size.width, size.height))
}
