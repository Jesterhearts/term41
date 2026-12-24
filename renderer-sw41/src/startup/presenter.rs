use std::num::NonZeroU32;
use std::sync::Arc;

use font41::FontSystem;
use renderer41::DialogPresentation;
use renderer41::Overlays;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::TerminalFrame;
use renderer41::layout::window_grid_dimensions;
use softbuffer::Context;
use softbuffer::Surface;
use utils41::Instant;
use winit::window::Window;

use super::painter::Painter;
use super::painter::StartupChrome;

fn present_buffer(
    window: &Window,
    buffer: softbuffer::Buffer<'_, Arc<Window>, Arc<Window>>,
) -> Result<(), softbuffer::SoftBufferError> {
    window.pre_present_notify();
    buffer.present()
}

pub struct StartupPresenter {
    _context: Context<Arc<Window>>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    painter: Painter,
    ime_cursor_area: Option<(f32, f32, f32, f32)>,
}

impl StartupPresenter {
    /// Use the application's start time to keep blink and animation phases
    /// consistent if the host later hands the window to the GPU renderer.
    pub fn new(
        window: Arc<Window>,
        mut font_system: FontSystem,
        scale_factor: f64,
        gutter_enabled: bool,
        app_started: Instant,
    ) -> Option<Self> {
        let context = match Context::new(window.clone()) {
            Ok(context) => context,
            Err(err) => {
                warn!("startup presenter: context init failed: {err}");
                return None;
            }
        };
        let surface = match Surface::new(&context, window) {
            Ok(surface) => surface,
            Err(err) => {
                warn!("startup presenter: surface init failed: {err}");
                return None;
            }
        };

        if scale_factor != 1.0 {
            font_system.set_scale_factor(scale_factor as f32);
        }

        Some(Self {
            _context: context,
            surface,
            painter: Painter::new(font_system, app_started, gutter_enabled),
            ime_cursor_area: None,
        })
    }

    pub fn painter(&self) -> &Painter {
        &self.painter
    }

    pub fn painter_mut(&mut self) -> &mut Painter {
        &mut self.painter
    }

    pub fn recreate_surface(
        &mut self,
        window: Arc<Window>,
    ) -> Result<(), softbuffer::SoftBufferError> {
        self.surface = Surface::new(&self._context, window)?;
        Ok(())
    }

    /// Map the window so the compositor can configure it before a child starts.
    pub fn present_initial_surface(
        &mut self,
        window: &Window,
    ) -> Result<(), softbuffer::SoftBufferError> {
        self.present_background(window).map(|_| ())
    }

    pub fn present_background(
        &mut self,
        window: &Window,
    ) -> Result<Option<Instant>, softbuffer::SoftBufferError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        self.surface.resize(width, height)?;
        let mut buffer = self.surface.buffer_mut()?;
        let (_, deadline) = self.painter.paint_background(
            &mut buffer,
            width.get() as usize,
            height.get() as usize,
            0,
            Instant::now(),
        );
        present_buffer(window, buffer)?;
        Ok(deadline)
    }

    pub fn present_frame(
        &mut self,
        window: &Arc<Window>,
        terminal: TerminalFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
    ) -> Result<Option<Instant>, softbuffer::SoftBufferError> {
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);

        if let Err(err) = self.surface.resize(width, height) {
            warn!("startup presenter: resize failed: {err}");
            return Err(err);
        }
        let mut buffer = match self.surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(err) => {
                warn!("startup presenter: buffer acquisition failed: {err}");
                return Err(err);
            }
        };

        let overlays = overlays.resolve();
        let painted = self.painter.draw(
            buffer.as_mut(),
            (width.get(), height.get()),
            terminal,
            &overlays,
            StartupChrome {
                sampled_at: None,
                frame: chrome,
            },
        );
        let presented = present_buffer(window, buffer);
        overlays.record_dialog_presentation(
            if presented.is_ok() {
                DialogPresentation::Complete
            } else {
                DialogPresentation::Failed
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

        if let Some(area) = painted.ime_anchor
            && self.ime_cursor_area != Some(area)
        {
            let (x, y, cell_w, cell_h) = area;
            window.set_ime_cursor_area(
                winit::dpi::PhysicalPosition::new(x as f64, y as f64),
                winit::dpi::PhysicalSize::new(cell_w as f64, cell_h as f64),
            );
            self.ime_cursor_area = Some(area);
        }

        Ok(painted.next_redraw)
    }
}

pub fn startup_grid_dimensions(
    fonts: &FontSystem,
    gutter_enabled: bool,
    size: winit::dpi::PhysicalSize<u32>,
) -> (u32, u32) {
    window_grid_dimensions(fonts, gutter_enabled, (size.width, size.height))
}
