use std::time::Duration;

use font41::FontSystem;
use font41::GlyphRasterRequest;
use palette::Srgb;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::Label;
use renderer41::overlay::Overlay;
use renderer41::paint::CachedGlyph;
use renderer41::paint::ChromePaintSink;
use renderer41::paint::ChromeRectMode;
use renderer41::paint::GlyphLookup;
use renderer41::paint::TabBarPlan;
use renderer41::paint::TabTooltip;
use renderer41::text::GlyphPlacement;
use renderer41::text::GlyphRaster;
use terminal41::TermSnapshot;

use super::geometry::BgGeometry;
use super::geometry::FgGeometry;
use super::geometry::PaintLayer;
use super::geometry::push_fg_quad;
use super::vertices::pack_color;
use super::vertices::push_rect;
use crate::renderer::glyph_atlas::AtlasMiss;
use crate::renderer::glyph_atlas::GlyphAtlas;
use crate::renderer::glyph_atlas::GlyphSlot;

pub(super) struct GlyphUploader<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub atlas: &'a mut GlyphAtlas,
}

struct HwChromeSink<'u, 'a> {
    uploader: &'u mut GlyphUploader<'a>,
    bg: Option<&'u mut BgGeometry>,
    fg: &'u mut FgGeometry,
}

impl<'u, 'a> HwChromeSink<'u, 'a> {
    fn layer(
        uploader: &'u mut GlyphUploader<'a>,
        layer: &'u mut PaintLayer,
    ) -> Self {
        Self {
            uploader,
            bg: Some(&mut layer.bg),
            fg: &mut layer.fg,
        }
    }

    fn fg_only(
        uploader: &'u mut GlyphUploader<'a>,
        fg: &'u mut FgGeometry,
    ) -> Self {
        Self {
            uploader,
            bg: None,
            fg,
        }
    }
}

impl ChromePaintSink for HwChromeSink<'_, '_> {
    type Glyph = GlyphSlot;

    fn push_rect(
        &mut self,
        (x, y, w, h): (f32, f32, f32, f32),
        color: Srgb<u8>,
        alpha: u8,
        _mode: ChromeRectMode,
    ) {
        if let Some(bg) = self.bg.as_deref_mut() {
            push_rect(
                x,
                y,
                w,
                h,
                pack_color(&color, alpha),
                &mut bg.vertices,
                &mut bg.indices,
            );
        }
    }

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph> {
        match self.uploader.atlas.ensure_cached(
            self.uploader.device,
            self.uploader.queue,
            fonts,
            request,
        ) {
            Ok(slot) if slot.is_empty() => GlyphLookup::Empty,
            Ok(slot) => GlyphLookup::Ready(CachedGlyph {
                raster: GlyphRaster {
                    size: [slot.width(), slot.height()],
                    bearing: [slot.bearing_x, slot.bearing_y],
                    ink_rows: slot.ink_rows,
                    is_color: slot.is_color,
                },
                glyph: slot,
            }),
            Err(AtlasMiss::TooLarge) => GlyphLookup::Missing,
            Err(AtlasMiss::Pinned) => GlyphLookup::Pinned,
        }
    }

    fn push_glyph(
        &mut self,
        slot: &Self::Glyph,
        placement: GlyphPlacement,
        color: Srgb<u8>,
    ) {
        push_fg_quad(
            self.fg,
            slot.page_index,
            placement.atlas_quad([slot.x(), slot.y()]),
            pack_color(&color, 255),
            slot.is_color,
            placement.sampling,
        );
    }
}

/// Returns whether every glyph that needed a quad had an atlas slot.
pub(in crate::renderer::r#impl) fn render_overlay(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    overlay: Overlay,
    layout: &FrameLayout,
    layer: &mut PaintLayer,
) -> bool {
    renderer41::paint::paint_overlay(
        &mut HwChromeSink::layer(uploader, layer),
        font_system,
        overlay,
        layout,
    )
}

pub(in crate::renderer::r#impl) fn render_overlay_label(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    label: &Label,
    layout: &FrameLayout,
    fg: &mut FgGeometry,
) {
    renderer41::paint::paint_overlay_label_unchecked(
        &mut HwChromeSink::fg_only(uploader, fg),
        font_system,
        label,
        layout,
        None,
    );
}

pub(in crate::renderer::r#impl) fn render_command_editor(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    completion: Vec<CompletionPaint>,
    layout: &FrameLayout,
    layer: &mut PaintLayer,
) {
    renderer41::paint::paint_command_editor(
        &mut HwChromeSink::layer(uploader, layer),
        font_system,
        completion,
        layout,
    );
}

pub(in crate::renderer::r#impl) fn render_status_line_chrome(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    surface_w: f32,
    layout: &FrameLayout,
    layer: &mut PaintLayer,
) {
    renderer41::paint::paint_status_line_chrome(
        &mut HwChromeSink::layer(uploader, layer),
        font_system,
        snap,
        surface_w,
        layout,
    );
}

#[allow(clippy::too_many_arguments)]
pub(in crate::renderer::r#impl) fn render_tab_bar_layer(
    uploader: &mut GlyphUploader<'_>,
    fonts: &mut FontSystem,
    plan: &TabBarPlan,
    surface_w: f32,
    bar_h: f32,
    elapsed: Duration,
    dragged: bool,
    layer: &mut PaintLayer,
) {
    renderer41::paint::paint_tab_bar_layer(
        &mut HwChromeSink::layer(uploader, layer),
        fonts,
        plan,
        surface_w,
        bar_h,
        elapsed,
        dragged,
    );
}

pub(in crate::renderer::r#impl) fn render_tab_tooltip(
    uploader: &mut GlyphUploader<'_>,
    fonts: &mut FontSystem,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    surface_h: f32,
    style: &CardStyle,
    layer: &mut PaintLayer,
) {
    renderer41::paint::paint_tab_tooltip(
        &mut HwChromeSink::layer(uploader, layer),
        fonts,
        tooltip,
        tab_bar_h,
        surface_h,
        style,
    );
}

#[cfg(test)]
mod tests {
    use config41::ColorPalette;
    use renderer41::TabBarEntry;
    use renderer41::layout::tab_bar_height;
    use renderer41::paint::build_tab_bar_plan;
    use smol_str::SmolStr;
    use terminal41::ActivityState;
    use terminal41::TabActivity;

    use super::*;

    fn render_banded_overlay_label(
        uploader: &mut GlyphUploader<'_>,
        font_system: &mut FontSystem,
        label: &Label,
        layout: &FrameLayout,
        text_band: Option<(f32, f32)>,
        fg: &mut FgGeometry,
    ) -> bool {
        renderer41::paint::paint_overlay_label(
            &mut HwChromeSink::fg_only(uploader, fg),
            font_system,
            label,
            layout,
            text_band,
        )
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn atlas_pressure_preserves_label_spacing() {
        let (device, queue) = crate::graphics_device();
        let mut fonts = FontSystem::new(None, 16.0, 1);
        let atlas = GlyphAtlas::new(&device);
        let mut full = atlas.share_empty_with_capacity(1);
        let mut unrestricted = GlyphAtlas::new(&device);
        let cells = ["A", " ", "A"].map(SmolStr::new);
        let cell_w = fonts.cell_width() as f32;
        let mut render = |atlas: &mut GlyphAtlas| {
            atlas.begin_frame(0);
            let mut fg = FgGeometry::default();
            let label = Label {
                cells: cells.to_vec(),
                x: 0.0,
                y: 0.0,
                color: palette::Srgb::new(255, 255, 255),
                round_y_up: false,
                text_band: None,
            };
            let layout = FrameLayout::new(&fonts, 0, false, 32);
            assert!(render_banded_overlay_label(
                &mut GlyphUploader {
                    device: &device,
                    queue: &queue,
                    atlas,
                },
                &mut fonts,
                &label,
                &layout,
                None,
                &mut fg,
            ));
            queue.submit([]);
            atlas.end_frame();
            fg.batches
                .into_iter()
                .flat_map(|batch| batch.quads)
                .map(|quad| (quad.top_x, quad.bottom_x, quad.y))
                .collect::<Vec<_>>()
        };
        let expected = render(&mut unrestricted);
        assert_eq!(expected.len(), 2);
        assert_eq!(expected[1].0[0] - expected[0].0[0], 2.0 * cell_w);
        assert_eq!(render(&mut full), expected);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn gpu_toast_shapes_the_truncated_wide_path() {
        let (device, queue) = crate::graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::new(None, 16.0, 1);
        atlas.begin_frame(0);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let style = CardStyle::new(&ColorPalette::default(), layout.cell_h);
        let mut shape = |text| {
            let overlay = renderer41::overlay::toast(
                &renderer41::Toast { text },
                &layout,
                &style,
                (56.0, 120.0),
                &mut fonts,
            );
            let label = &overlay.labels[0];
            let mut geometry = FgGeometry::default();
            render_banded_overlay_label(
                &mut GlyphUploader {
                    device: &device,
                    queue: &queue,
                    atlas: &mut atlas,
                },
                &mut fonts,
                label,
                &layout,
                overlay.text_band,
                &mut geometry,
            );
            geometry
                .batches
                .into_iter()
                .flat_map(|batch| batch.quads)
                .map(|quad| (quad.top_x, quad.bottom_x, quad.y))
                .collect::<Vec<_>>()
        };
        let quads = shape(format!("/{}.rec", "\u{754c}".repeat(24)));
        assert!(!quads.is_empty());
        assert_eq!(quads, shape("/\u{754c}\u{2026}".to_owned()));
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn gpu_shapes_the_last_page_of_long_permission_details() {
        let (device, queue) = crate::graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::new(None, 16.0, 1);
        atlas.begin_frame(0);
        let surface = (640.0, 320.0);
        let layout = FrameLayout::new(&fonts, 0, true, surface.1 as u32);
        let geometry = renderer41::card::ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface,
            tab_bar_h: layout.tab_bar_h,
        };
        let mut modal = renderer41::PermissionModal::new(format!(
            "Open link in browser\nhttps://example.test/{}REVIEW",
            "x".repeat(4000)
        ));
        let first = renderer41::overlay::permission_modal(&modal, &layout, surface, &mut fonts);
        assert!(
            !first
                .labels
                .iter()
                .any(|label| label.cells.concat() == "[y]es")
        );
        let now = std::time::Instant::now();
        let (_, pages) = modal.layout(geometry).page.unwrap();
        assert!(pages > 1);
        for _ in 1..pages {
            modal.acknowledge_if_readable(geometry, now);
            assert!(modal.navigate(geometry, true, now));
        }
        let last = renderer41::overlay::permission_modal(&modal, &layout, surface, &mut fonts);
        for target in ["REVIEW", "[y]es"] {
            let label = last
                .labels
                .iter()
                .find(|label| label.cells.concat().ends_with(target))
                .unwrap();
            let mut fg = FgGeometry::default();
            render_banded_overlay_label(
                &mut GlyphUploader {
                    device: &device,
                    queue: &queue,
                    atlas: &mut atlas,
                },
                &mut fonts,
                label,
                &layout,
                last.text_band,
                &mut fg,
            );
            let suffix = label.x + (label.cells.len() - target.len()) as f32 * layout.cell_w;
            assert!(
                fg.batches
                    .iter()
                    .flat_map(|batch| &batch.quads)
                    .any(|quad| quad.top_x[1] > suffix || quad.bottom_x[1] > suffix)
            );
        }
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn gpu_tab_bar_renders_full_character_status_indicators() {
        let (device, queue) = crate::graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::embedded(18.0, 1);
        let palette = ColorPalette::default();
        let cell_w = fonts.cell_width() as f32;
        let bar_h = tab_bar_height(fonts.cell_height()) as f32;
        let surface_w = 60.0 * cell_w;
        atlas.begin_frame(0);

        for (state, expected_color) in [
            (ActivityState::Paused, palette.ansi[11]),
            (ActivityState::Blocked, palette.ansi[11]),
            (ActivityState::Done, palette.ansi[10]),
            (ActivityState::Error, palette.ansi[9]),
        ] {
            let activity = TabActivity {
                state,
                progress: None,
                detail: None,
            };
            let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
                label: "Build",
                active: false,
                activity: Some(&activity),
                drag_left: None,
            })];
            let plan = build_tab_bar_plan(
                &tabs,
                &palette,
                "+".into(),
                None,
                false,
                surface_w,
                &mut fonts,
            );
            let mut layer = PaintLayer::default();
            render_tab_bar_layer(
                &mut GlyphUploader {
                    device: &device,
                    queue: &queue,
                    atlas: &mut atlas,
                },
                &mut fonts,
                &plan,
                surface_w,
                bar_h,
                Duration::ZERO,
                false,
                &mut layer,
            );
            let expected = pack_color(&expected_color, 255);
            let indicator = plan.tabs[0].indicator.as_ref().expect("indicator");
            let slot_left = indicator.label_spec.x;
            let slot_right = slot_left + cell_w;
            let indicator_quads: Vec<_> = layer
                .fg
                .batches
                .iter()
                .flat_map(|batch| &batch.quads)
                .filter(|quad| {
                    quad.color == expected
                        && quad.top_x[0] >= slot_left
                        && quad.top_x[1] <= slot_right
                })
                .collect();
            assert!(
                !indicator_quads.is_empty(),
                "{state:?} should emit foreground quads in its indicator slot"
            );
        }

        queue.submit([]);
        atlas.end_frame();
    }
}
