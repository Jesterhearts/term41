//! Theme and pixel geometry for floating UI surfaces.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use config41::ColorPalette;
use palette::Srgb;
use utils41::Instant;

use crate::text::blend;
use crate::text::has_text_contrast;

#[derive(Clone, Copy, PartialEq)]
pub struct ConsentGeometry {
    pub cell: (f32, f32),
    pub surface: (f32, f32),
    pub tab_bar_h: f32,
}

#[derive(Clone)]
pub(crate) struct ConsentPresentation<Geometry = ConsentGeometry>(
    Arc<Mutex<Option<(Geometry, Instant)>>>,
);

impl<Geometry> Default for ConsentPresentation<Geometry> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<Geometry: Copy + PartialEq> ConsentPresentation<Geometry> {
    /// Give a changed prompt a new acknowledgment so frames in flight can only
    /// acknowledge the prompt they captured.
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub(crate) fn acknowledge(
        &self,
        geometry: Geometry,
        fully_visible: bool,
        now: Instant,
    ) {
        let mut presented = self.0.lock().unwrap();
        if !fully_visible {
            *presented = None;
        } else if presented.is_none_or(|(previous, _)| previous != geometry) {
            *presented = Some((geometry, now));
        }
    }

    pub(crate) fn visible_for(
        &self,
        geometry: Geometry,
        now: Instant,
    ) -> Option<Duration> {
        self.0
            .lock()
            .unwrap()
            .filter(|(previous, _)| *previous == geometry)
            .map(|(_, first)| now.saturating_duration_since(first))
    }
}

pub struct CardStyle {
    pub surface: Srgb<u8>,
    pub border: Srgb<u8>,
    pub text: Srgb<u8>,
    pub muted: Srgb<u8>,
    pub control: Srgb<u8>,
    pub highlight: Srgb<u8>,
    radius: f32,
}

impl CardStyle {
    pub fn consent(cell_h: f32) -> Self {
        Self {
            surface: Srgb::new(24, 29, 38),
            border: Srgb::new(114, 130, 155),
            text: Srgb::new(250, 251, 255),
            muted: Srgb::new(206, 215, 229),
            control: Srgb::new(43, 55, 72),
            highlight: Srgb::new(58, 77, 106),
            radius: (cell_h * 0.28).round().clamp(3.0, 10.0),
        }
    }

    pub fn new(
        palette: &ColorPalette,
        cell_h: f32,
    ) -> Self {
        let surface = blend(palette.bg, palette.fg, 0.055);
        let style = Self {
            surface,
            border: blend(surface, palette.fg, 0.25),
            text: palette.fg,
            muted: blend(surface, palette.fg, 0.77),
            control: blend(surface, palette.fg, 0.08),
            highlight: blend(surface, palette.fg, 0.18),
            radius: (cell_h * 0.28).round().clamp(3.0, 10.0),
        };
        // OSC 10 and OSC 11 can change both colors independently of the app
        // theme.
        if [style.surface, style.control, style.highlight]
            .into_iter()
            .all(|bg| has_text_contrast(style.text, bg) && has_text_contrast(style.muted, bg))
        {
            style
        } else {
            Self::consent(cell_h)
        }
    }
}

type Rect = (f32, f32, f32, f32);

pub struct CardPaint {
    pub rect: (f32, f32, f32, f32),
    pub color: Srgb<u8>,
    pub alpha: u8,
}

pub fn card_gap(cell_h: f32) -> f32 {
    (cell_h * 0.25).round().clamp(2.0, 8.0)
}

/// Paint order is shadow, border, then opaque surface. Both backends use the
/// same pixel-aligned spans, including partial coverage at rounded corners.
pub fn card_paint(
    rect: Rect,
    style: &CardStyle,
) -> Vec<CardPaint> {
    let (x, y, w, h) = pixel_rect(rect);
    let mut paint = Vec::new();
    if w <= 0.0 || h <= 0.0 {
        return paint;
    }

    let black = Srgb::new(0, 0, 0);
    for (spread, offset, alpha) in [(4.0, 3.0, 16), (2.0, 2.0, 26), (1.0, 1.0, 32)] {
        let shadow = (
            x - spread,
            y - spread + offset,
            w + 2.0 * spread,
            h + 2.0 * spread,
        );
        rounded_spans(&mut paint, shadow, style.radius + spread, black, alpha);
    }
    rounded_spans(&mut paint, (x, y, w, h), style.radius, style.border, 255);
    let inside = (x + 1.0, y + 1.0, w - 2.0, h - 2.0);
    rounded_spans(&mut paint, inside, style.radius - 1.0, style.surface, 255);
    paint
}

/// Inset controls leave the card border and corners visible without changing
/// the bounds used for hit testing.
pub fn card_item_paint(
    rect: Rect,
    style: &CardStyle,
    color: Srgb<u8>,
) -> Vec<CardPaint> {
    let (x, y, w, h) = pixel_rect(rect);
    let inset = (style.radius * 0.5).ceil();
    let inside = (x + inset, y + 1.0, w - 2.0 * inset, h - 2.0);
    let mut paint = Vec::new();
    rounded_spans(&mut paint, inside, style.radius - inset, color, 255);
    paint
}

fn pixel_rect((x, y, w, h): Rect) -> Rect {
    (
        x.round(),
        y.round(),
        (x + w).round() - x.round(),
        (y + h).round() - y.round(),
    )
}

fn rounded_spans(
    paint: &mut Vec<CardPaint>,
    (x, y, w, h): Rect,
    radius: f32,
    color: Srgb<u8>,
    alpha: u8,
) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let radius = radius.min((w * 0.5).floor()).min((h * 0.5).floor());
    let middle = h - 2.0 * radius;
    if middle > 0.0 {
        paint.push(CardPaint {
            rect: (x, y + radius, w, middle),
            color,
            alpha,
        });
    }
    for row in 0..radius as i32 {
        let dy = radius - row as f32 - 0.5;
        let inset = radius - (radius * radius - dy * dy).sqrt();
        let solid = inset.ceil();
        let edge_alpha = ((solid - inset) * f32::from(alpha)).round() as u8;
        for sy in [y + row as f32, y + h - 1.0 - row as f32] {
            if w > 2.0 * solid {
                paint.push(CardPaint {
                    rect: (x + solid, sy, w - 2.0 * solid, 1.0),
                    color,
                    alpha,
                });
            }
            if edge_alpha > 0 {
                for sx in [x + solid - 1.0, x + w - solid] {
                    paint.push(CardPaint {
                        rect: (sx, sy, 1.0, 1.0),
                        color,
                        alpha: edge_alpha,
                    });
                }
            }
        }
    }
}
