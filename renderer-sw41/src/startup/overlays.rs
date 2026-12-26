use font41::FontSystem;
use renderer41::layout::FrameLayout;
use renderer41::overlay;
use renderer41::overlay::Overlay;

use super::alpha::SurfaceAlpha;
use super::chrome::paint_card_spans;
use super::glyph_cache::GlyphCache;
use super::raster::GlyphBlit;
use super::raster::blit_glyph_region_with_alpha;

pub(super) struct PixelSurface<'a> {
    pub pixels: &'a mut [u32],
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) surface_alpha: SurfaceAlpha,
}

impl PixelSurface<'_> {
    pub(super) fn paint_spans(
        &mut self,
        spans: Vec<renderer41::card::CardPaint>,
    ) {
        paint_card_spans(
            self.pixels,
            self.width,
            self.height,
            spans,
            self.surface_alpha,
        );
    }
}

pub(super) struct OverlayPainter<'a> {
    pub font_system: &'a mut FontSystem,
    pub glyph_cache: &'a mut GlyphCache,
    pub surface: PixelSurface<'a>,
}

impl<'a> OverlayPainter<'a> {
    pub(super) fn new(
        font_system: &'a mut FontSystem,
        glyph_cache: &'a mut GlyphCache,
        pixels: &'a mut [u32],
        size: (usize, usize),
    ) -> Self {
        Self::with_alpha(font_system, glyph_cache, pixels, size, SurfaceAlpha::Opaque)
    }

    pub(super) fn with_alpha(
        font_system: &'a mut FontSystem,
        glyph_cache: &'a mut GlyphCache,
        pixels: &'a mut [u32],
        (width, height): (usize, usize),
        surface_alpha: SurfaceAlpha,
    ) -> Self {
        Self {
            font_system,
            glyph_cache,
            surface: PixelSurface {
                pixels,
                width,
                height,
                surface_alpha,
            },
        }
    }

    pub(super) fn paint(
        &mut self,
        overlay: Overlay,
        layout: &FrameLayout,
    ) {
        self.surface.paint_spans(overlay.rects);
        for label in overlay.labels {
            self.paint_label(label, layout, overlay.text_band);
        }
    }

    pub(super) fn paint_label(
        &mut self,
        label: overlay::Label,
        layout: &FrameLayout,
        text_band: Option<(f32, f32)>,
    ) {
        let glyphs = self.font_system.shape_plain_row(&label.cells);
        for glyph in glyphs {
            let raster = self.glyph_cache.get_or_rasterize(
                self.font_system,
                font41::GlyphRasterRequest::unscaled(
                    &glyph,
                    [label.color.red, label.color.green, label.color.blue],
                ),
            );
            let Some(placed) = renderer41::text::place_overlay_glyph(
                &label,
                &glyph,
                renderer41::text::GlyphRaster {
                    size: [raster.width, raster.height],
                    bearing: [raster.bearing_x, raster.bearing_y],
                    ink_rows: raster.ink_rows,
                    is_color: raster.is_color,
                },
                layout,
                text_band,
                self.font_system.cell_height() as f32,
            ) else {
                continue;
            };
            blit_glyph_region_with_alpha(
                self.surface.pixels,
                self.surface.width,
                self.surface.height,
                GlyphBlit {
                    x: (placed.x, placed.sample_x),
                    y: (placed.y, placed.sample_y),
                    sample_bounds: placed.sample_bounds,
                    sampling: placed.sampling,
                    shear: (0.0, 0.0),
                },
                &raster,
                label.color,
                self.surface.surface_alpha,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use renderer41::Dialog;
    use renderer41::Overlays;
    use renderer41::PermissionChoice;
    use renderer41::PermissionModal;
    use renderer41::PreeditState;
    use renderer41::card::CardStyle;
    use renderer41::card::ConsentGeometry;
    use renderer41::frame_state::FrameChrome;
    use terminal41::test_support::empty_snapshot;

    use super::super::tests::paint_test_overlay_scene;
    use super::*;

    #[test]
    fn software_toast_paints_the_truncated_wide_path() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut glyph_cache = GlyphCache::new();
        let (width, height) = (56, 120);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let snap = empty_snapshot(1, 1);
        let mut paint = |text| {
            let mut buffer = vec![0; width * height];
            let mut painter =
                OverlayPainter::new(&mut fonts, &mut glyph_cache, &mut buffer, (width, height));
            paint_test_overlay_scene(
                &mut painter,
                &snap,
                &layout,
                FrameChrome::default(),
                &Overlays {
                    toast: Some(renderer41::Toast { text }),
                    ..Default::default()
                },
            );
            buffer
        };
        let pixels = paint(format!("/{}.rec", "\u{754c}".repeat(24)));
        assert!(pixels.iter().any(|&pixel| pixel != 0));
        assert_eq!(pixels, paint("/\u{754c}\u{2026}".to_owned()));
    }

    #[test]
    fn modal_ime_underline_is_painted_beside_the_candidate_anchor() {
        use renderer41::PreeditField;

        let mut fonts = FontSystem::embedded(16.0, 1);
        let (width, height) = (320, 240);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let snap = empty_snapshot(1, 1);
        let mut glyph_cache = GlyphCache::new();
        for field in [PreeditField::CommandPalette, PreeditField::HistoryFilter] {
            let mut buffer = vec![0; width * height];
            let dialog = if field == PreeditField::CommandPalette {
                Dialog::Palette(std::sync::Arc::new(renderer41::CommandPaletteView {
                    query: "query".into(),
                    labels: vec!["Action".into()],
                    selected: 0,
                    show_cursor: true,
                }))
            } else {
                Dialog::HistoryDeletion(renderer41::HistoryDeletionView::new(
                    "query".into(),
                    Default::default(),
                ))
            };
            let overlays = Overlays {
                dialog: Some(dialog),
                preedit: Some(PreeditState {
                    text: "界".into(),
                    cursor: Some((3, 3)),
                    field,
                }),
                ..Overlays::default()
            };
            let mut painter =
                OverlayPainter::new(&mut fonts, &mut glyph_cache, &mut buffer, (width, height));
            let (x, y, _, h) = paint_test_overlay_scene(
                &mut painter,
                &snap,
                &layout,
                FrameChrome::default(),
                &overlays,
            )
            .unwrap();
            let pixel = buffer[((y + h) as usize - 1) * width + x as usize - 1];
            assert_eq!(
                pixel,
                super::super::pack_rgb(palette::Srgb::new(180, 180, 220))
            );
        }
    }

    #[test]
    fn close_confirmation_hides_the_toast() {
        let mut fonts = FontSystem::embedded(18.0, 4);
        let (width, height) = (800, 600);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let snap = empty_snapshot(1, 1);
        let mut overlays = Overlays {
            dialog: Some(Dialog::Confirmation(
                renderer41::HistoryConfirmationModal::new(
                    "Close 2 terminal sessions?".into(),
                    "Enter closes this window and its sessions. Escape cancels.".into(),
                ),
            )),
            ..Overlays::default()
        };
        let mut paint = |overlays: &Overlays| {
            let mut buffer = vec![0; width * height];
            let mut cache = GlyphCache::new();
            let mut painter =
                OverlayPainter::new(&mut fonts, &mut cache, &mut buffer, (width, height));
            paint_test_overlay_scene(
                &mut painter,
                &snap,
                &layout,
                FrameChrome::default(),
                overlays,
            );
            buffer
        };
        let confirmation = paint(&overlays);
        assert!(confirmation.iter().any(|&pixel| pixel != 0));
        overlays.toast = Some(renderer41::Toast {
            text: "Hidden toast".into(),
        });
        assert_eq!(paint(&overlays), confirmation);
    }

    #[test]
    fn long_permission_prompt_paints_the_final_detail_and_allow_control() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let (width, height) = (640, 320);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32).chrome_layout(&fonts, 0);
        let geometry = ConsentGeometry::from_layout(&layout, (width as f32, height as f32));
        let snap = empty_snapshot(1, 1);
        let feature = format!(
            "Open link in browser\nhttps://example.test/{}REVIEW",
            "x".repeat(4000)
        );
        let mut modal = PermissionModal::new(feature);
        let now = utils41::Instant::now();
        let mut cache = GlyphCache::new();
        let mut paint = |modal: &PermissionModal| {
            let mut buffer = vec![0; width * height];
            let overlays = Overlays {
                dialog: Some(Dialog::Permission(modal.clone())),
                ..Overlays::default()
            };
            let mut painter =
                OverlayPainter::new(&mut fonts, &mut cache, &mut buffer, (width, height));
            paint_test_overlay_scene(
                &mut painter,
                &snap,
                &layout,
                FrameChrome::default(),
                &overlays,
            );
            buffer
        };
        let first = paint(&modal);
        let (_, total) = modal.layout(geometry).page.unwrap();
        assert!(total > 1);
        for _ in 1..total {
            modal.acknowledge_if_readable(geometry, now);
            assert!(modal.navigate(geometry, true, now));
        }
        let view = modal.layout(geometry);
        let last = paint(&modal);
        let style = CardStyle::consent(layout.cell_h);
        let button = view
            .buttons
            .iter()
            .find(|b| b.choice == PermissionChoice::Allow)
            .unwrap();
        let (x, y, w, h) = button.rect;
        let pixel =
            (y + h * 0.5).round() as usize * width + (x + w - layout.cell_w * 0.5).round() as usize;
        assert_eq!(first[pixel], super::super::pack_rgb(style.surface));
        assert_eq!(last[pixel], super::super::pack_rgb(style.control));
        let overlay = overlay::permission_modal(&modal, &layout, geometry.surface, &mut fonts);
        let tail = overlay
            .labels
            .iter()
            .find(|label| label.cells.concat().ends_with("REVIEW"))
            .unwrap();
        let row = tail.y as usize;
        let col = tail.x as usize + (tail.cells.len() - "REVIEW".len()) * layout.cell_w as usize;
        assert!((row..row + layout.cell_h as usize).any(|y| {
            last[y * width + col..y * width + col + "REVIEW".len() * layout.cell_w as usize]
                .iter()
                .any(|&px| px != super::super::pack_rgb(style.surface))
        }));
    }

    #[test]
    fn permission_prompt_paints_buttons_in_their_hit_regions() {
        let mut font_system = FontSystem::embedded(18.0, 4);
        let (width, height) = (800, 600);
        let layout =
            FrameLayout::new(&font_system, 0, true, height as u32).chrome_layout(&font_system, 0);
        let mut buffer = vec![0; width * height];
        let mut snap = empty_snapshot(1, 1);
        let palette = std::sync::Arc::make_mut(&mut snap.palette);
        palette.fg = palette::Srgb::new(42, 42, 42);
        palette.bg = palette.fg;
        let style = CardStyle::consent(layout.cell_h);
        let mut modal = PermissionModal::new("the clipboard".to_owned());
        modal.hovered = Some(PermissionChoice::Allow);
        let view = modal.layout(ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface: (width as f32, height as f32),
            tab_bar_h: layout.tab_bar_h,
        });
        let button = |choice| {
            view.buttons
                .iter()
                .find(|button| button.choice == choice)
                .unwrap()
                .rect
        };
        let overlays = Overlays {
            dialog: Some(Dialog::Permission(modal)),
            ..Overlays::default()
        };
        let mut cache = GlyphCache::new();
        let mut painter =
            OverlayPainter::new(&mut font_system, &mut cache, &mut buffer, (width, height));
        paint_test_overlay_scene(
            &mut painter,
            &snap,
            &layout,
            FrameChrome::default(),
            &overlays,
        );

        let fill = |(x, y, w, h): (f32, f32, f32, f32)| {
            // Sample past the label, inside the control.
            let x = (x + w - layout.cell_w * 0.5).round() as usize;
            let y = (y + h * 0.5).round() as usize;
            buffer[y * width + x]
        };
        assert_eq!(
            fill(button(PermissionChoice::Allow)),
            super::super::pack_rgb(style.highlight)
        );
        assert_eq!(
            fill(button(PermissionChoice::Deny)),
            super::super::pack_rgb(style.control)
        );
    }
}
