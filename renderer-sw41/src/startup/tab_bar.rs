use std::time::Duration;

#[cfg(test)]
use font41::FontSystem;
#[cfg(test)]
use font41::attrs::CellAttrs;
use palette::Srgb;
use renderer41::card::CardStyle;
use renderer41::card::card_paint;
use renderer41::paint::ChromeGlyphInk;
use renderer41::paint::ChromeLabelSpec;
use renderer41::paint::TabBarPlan;
use renderer41::paint::TabTooltip;
use renderer41::paint::chrome_label_raster_request;
use renderer41::paint::dragged_tab_rects;
use renderer41::paint::layout_chrome_label;
use renderer41::paint::shape_chrome_label;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_tooltip_layout;

use super::overlays::OverlayPainter;
use super::raster::GlyphBlit;
use super::raster::blit_glyph_region_with_alpha;

pub(super) fn paint_tab_bar_layer(
    painter: &mut OverlayPainter<'_>,
    plan: &TabBarPlan,
    bar_h: f32,
    elapsed: Duration,
    dragged: bool,
) {
    let width = painter.surface.width;
    let cell_w = painter.font_system.cell_width() as f32;
    let (rects, tabs) = if dragged {
        (
            dragged_tab_rects(plan, cell_w, bar_h, elapsed),
            plan.dragged_tab.as_slice(),
        )
    } else {
        (
            tab_bar_rects(plan, width as f32, cell_w, bar_h, elapsed),
            plan.tabs.as_slice(),
        )
    };
    for rect in rects {
        super::raster::fill_rect(
            painter.surface.pixels,
            width,
            painter.surface.height,
            rect.x as i32,
            rect.y as i32,
            rect.width as i32,
            rect.height as i32,
            painter.surface.surface_alpha.pack_opaque(rect.color),
        );
    }
    for tab in tabs {
        if let Some(indicator) = &tab.indicator {
            paint_chrome_label(
                painter,
                indicator.label,
                indicator.label_spec,
                indicator.color,
            );
        }
        paint_chrome_label(painter, &tab.label, tab.label_spec, plan.label_fg);
    }
    if !dragged {
        let button = &plan.new_tab_button;
        paint_chrome_label(painter, &button.label, button.label_spec, plan.label_fg);
        for button in &plan.buttons {
            paint_chrome_label(painter, button.label, button.label_spec, plan.label_fg);
        }
    }
}

pub(super) fn paint_chrome_label(
    painter: &mut OverlayPainter<'_>,
    text: &str,
    spec: ChromeLabelSpec,
    color: Srgb<u8>,
) {
    let fonts = &mut *painter.font_system;
    let shaped = shape_chrome_label(fonts, text, spec.attrs);
    let cell = (fonts.cell_width() as f32, fonts.baseline_offset());
    let mut glyphs = Vec::with_capacity(shaped.len());
    for glyph in shaped {
        let request = chrome_label_raster_request(
            fonts,
            &glyph,
            spec.attrs,
            [color.red, color.green, color.blue],
        );
        let raster = painter.glyph_cache.get_or_rasterize(fonts, request);
        if raster.width != 0 && raster.height != 0 {
            let ink = ChromeGlyphInk::new(
                &glyph,
                (raster.bearing_x as i32, raster.bearing_y as i32),
                (raster.width, raster.height),
                cell,
            );
            glyphs.push((ink, raster));
        }
    }
    let Some(layout) = layout_chrome_label(spec, glyphs.iter().map(|(ink, _)| ink)) else {
        return;
    };
    for (ink, raster) in glyphs {
        let Some(placed) = layout.place(&ink) else {
            continue;
        };
        blit_glyph_region_with_alpha(
            painter.surface.pixels,
            painter.surface.width,
            painter.surface.height,
            GlyphBlit {
                x: (placed.x, placed.sample_x),
                y: (placed.y, placed.sample_y),
                sample_bounds: placed.sample_bounds,
                sampling: placed.sampling,
                shear: (0.0, 0.0),
            },
            &raster,
            color,
            painter.surface.surface_alpha,
        );
    }
}

pub(super) fn paint_planned_tab_tooltip(
    painter: &mut OverlayPainter<'_>,
    tooltip: &TabTooltip,
    tab_bar_h: f32,
    style: &CardStyle,
) {
    let cell_h = painter.font_system.cell_height() as f32;
    let panel = tab_tooltip_layout(tooltip, tab_bar_h, painter.surface.height as f32, cell_h);
    painter.surface.paint_spans(card_paint(panel, style));
    for (line, spec) in tooltip.labels(panel.1) {
        paint_chrome_label(painter, line, spec, style.text);
    }
}

#[cfg(test)]
pub(super) fn paint_tab_label(
    fonts: &mut FontSystem,
    glyphs: &mut super::glyph_cache::GlyphCache,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    text: &str,
    attrs: CellAttrs,
    x: f32,
    centered_width: Option<f32>,
    y: f32,
    color: Srgb<u8>,
) {
    let fitted_height = Some(fonts.cell_height() as f32);
    paint_chrome_label(
        &mut OverlayPainter::new(fonts, glyphs, buffer, (width, height)),
        text,
        ChromeLabelSpec {
            x,
            y,
            centered_width,
            fitted_height,
            attrs,
        },
        color,
    );
}

#[cfg(test)]
mod tests {
    use renderer41::TabBarEntry;
    use renderer41::TabBarHover;
    use renderer41::build_tab_bar_layout;
    use renderer41::layout::tab_bar_height;
    use renderer41::paint::build_tab_bar_plan;
    use smol_str::SmolStr;
    use terminal41::TermSnapshot;

    use super::*;
    use crate::startup::glyph_cache::GlyphCache;
    use crate::startup::raster::pack_rgb;

    fn paint_tab_bar(
        fonts: &mut FontSystem,
        glyphs: &mut GlyphCache,
        snap: &TermSnapshot,
        buffer: &mut [u32],
        tabs: &[TabBarEntry<'_>],
        text: SmolStr,
        _cell_w: i32,
        width: usize,
        height: usize,
        bar_h: i32,
        hovered: Option<TabBarHover>,
        maximized: bool,
        elapsed: Duration,
    ) -> TabBarPlan {
        let plan = build_tab_bar_plan(
            tabs,
            &snap.palette,
            text,
            hovered,
            maximized,
            width as f32,
            fonts,
        );
        let mut painter = OverlayPainter::new(fonts, glyphs, buffer, (width, height));
        paint_tab_bar_layer(&mut painter, &plan, bar_h as f32, elapsed, false);
        paint_tab_bar_layer(&mut painter, &plan, bar_h as f32, elapsed, true);
        plan
    }

    fn paint_tab_tooltip(
        fonts: &mut FontSystem,
        glyphs: &mut GlyphCache,
        snap: &TermSnapshot,
        buffer: &mut [u32],
        width: usize,
        height: usize,
        tooltip: &TabTooltip,
        bar_h: i32,
    ) {
        let style = CardStyle::new(&snap.palette, fonts.cell_height() as f32);
        paint_planned_tab_tooltip(
            &mut OverlayPainter::new(fonts, glyphs, buffer, (width, height)),
            tooltip,
            bar_h as f32,
            &style,
        );
    }

    use crate::startup::tests::test_snapshot;

    #[test]
    fn software_tab_bar_paints_labels_and_controls_with_matching_terminal_colors() {
        let mut fonts = FontSystem::embedded(18.0, 4);
        let cell_w = fonts.cell_width() as usize;
        let bar_h = tab_bar_height(fonts.cell_height()) as usize;
        let width = 60 * cell_w;
        let mut snap = test_snapshot(60, 1, &[0]);
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
        std::sync::Arc::make_mut(&mut snap.palette).fg = snap.palette.bg;
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: "Shell",
            active: true,
            activity: None,
            drag_left: None,
        })];
        let mut buffer = vec![0; width * bar_h];
        paint_tab_bar(
            &mut fonts,
            &mut GlyphCache::new(),
            &snap,
            &mut buffer,
            &tabs,
            "+".into(),
            cell_w as i32,
            width,
            bar_h,
            bar_h as i32,
            Some(TabBarHover::Close),
            false,
            Duration::ZERO,
        );

        let layout = build_tab_bar_layout(tabs.len(), width as f32, cell_w as f32);
        for region in layout
            .tabs
            .iter()
            .chain([&layout.new_tab_button])
            .chain(&layout.buttons)
        {
            let left = region.x as usize;
            let right = (region.x + region.width) as usize;
            assert!(
                buffer.chunks_exact(width).any(|row| {
                    row[left..right]
                        .iter()
                        .any(|pixel| pixel & 0x808080 == 0x808080)
                }),
                "no light label pixels in {:?}",
                region.button
            );
        }
    }

    #[test]
    fn software_tab_bar_paints_progress_on_the_inactive_tab() {
        let mut font_system = FontSystem::embedded(18.0, 4);
        let cell_w = font_system.cell_width() as usize;
        let bar_h = tab_bar_height(font_system.cell_height()) as usize;
        let width = 60 * cell_w;
        let snap = test_snapshot(60, 1, &[0]);
        let activity = terminal41::TabActivity {
            state: terminal41::ActivityState::Working,
            progress: Some(50),
            detail: None,
        };
        let tabs = [
            TabBarEntry::Tab(renderer41::TabInfo {
                label: "Shell",
                active: true,
                activity: None,
                drag_left: None,
            }),
            TabBarEntry::Tab(renderer41::TabInfo {
                label: "Build",
                active: false,
                activity: Some(&activity),
                drag_left: None,
            }),
        ];
        let render = |font_system: &mut FontSystem, elapsed| {
            let mut buffer = vec![0; width * bar_h];
            paint_tab_bar(
                font_system,
                &mut GlyphCache::new(),
                &snap,
                &mut buffer,
                &tabs,
                SmolStr::new_inline("+"),
                cell_w as i32,
                width,
                bar_h,
                bar_h as i32,
                None,
                false,
                elapsed,
            );
            buffer
        };
        let buffer = render(&mut font_system, Duration::ZERO);
        let layout = build_tab_bar_layout(tabs.len(), width as f32, cell_w as f32);
        let busy = layout.tabs[1];
        let left = busy.x.round() as usize;
        let right = (busy.x + busy.width).round() as usize;
        let middle = (left + right) / 2;
        let top = (bar_h as f32 * 0.15).round() as usize;
        let pixel = |pixels: &[u32], x, y: usize| pixels[y * width + x];
        let bar = pixel(&buffer, left / 2, 0);
        assert_eq!(pixel(&buffer, middle, 0), bar);
        assert_eq!(pixel(&buffer, left + 2, top), bar);
        assert_ne!(pixel(&buffer, left + 2, bar_h - 2), bar);
        assert_ne!(pixel(&buffer, middle, top), bar);
        let progress_row = &buffer[(bar_h - 2) * width..];
        let fg = pack_rgb(snap.palette.fg);
        assert_eq!(
            progress_row[(busy.x + busy.width * 0.25).round() as usize],
            fg
        );
        assert_ne!(
            progress_row[(busy.x + busy.width * 0.75).round() as usize],
            fg
        );
        assert_eq!(
            pixel(&buffer, left / 2, bar_h - 1),
            pack_rgb(snap.palette.bg)
        );
        for (time, area) in [
            (180, left..left + cell_w),
            (900, middle - cell_w..middle + cell_w),
            (1620, right - cell_w..right),
        ] {
            let lit = render(&mut font_system, Duration::from_millis(time));
            let changes: Vec<_> = buffer
                .iter()
                .zip(&lit)
                .enumerate()
                .filter_map(|(i, (a, b))| (a != b).then_some((i % width, i / width)))
                .collect();
            assert!(
                changes.iter().any(|&(x, _)| area.contains(&x)),
                "time {time}"
            );
            assert!(
                changes
                    .iter()
                    .all(|&(x, y)| x >= left && x < right && y >= top)
            );
        }
    }

    #[test]
    fn tab_bar_returns_tooltip_without_painting_it() {
        let mut font_system = FontSystem::embedded(18.0, 4);
        let cell_w = font_system.cell_width() as usize;
        let bar_h = tab_bar_height(font_system.cell_height()) as usize;
        let width = 40 * cell_w;
        let height = 5 * bar_h;
        let snap = test_snapshot(40, 4, &[0]);
        let title = "long tab title ".repeat(10);
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: &title,
            active: true,
            activity: None,
            drag_left: None,
        })];

        for hovered in [None, Some(TabBarHover::Tab(0))] {
            let mut buffer = vec![0x123456; width * height];
            let tooltip = paint_tab_bar(
                &mut font_system,
                &mut GlyphCache::new(),
                &snap,
                &mut buffer,
                &tabs,
                SmolStr::new_inline("+"),
                cell_w as i32,
                width,
                height,
                bar_h as i32,
                hovered,
                false,
                Duration::ZERO,
            )
            .tooltip;

            assert_eq!(tooltip.is_some(), hovered.is_some());
            if let Some(tooltip) = tooltip {
                assert!(tooltip.lines.len() > 1);
            }
            assert!(
                buffer[bar_h * width..]
                    .iter()
                    .all(|&pixel| pixel == 0x123456)
            );
        }
    }

    #[test]
    fn wide_ellipses_paint_inside_the_tooltip_border() {
        let mut fonts = FontSystem::embedded(18.0, 4);
        fonts.set_cell_dimensions(5, fonts.cell_height()).unwrap();
        let snap = test_snapshot(60, 4, &[0]);
        let title = "\u{2026}".repeat(29);
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: &title,
            active: true,
            activity: None,
            drag_left: None,
        })];
        let width = 300;
        let bar_h = tab_bar_height(fonts.cell_height()) as i32;
        let height = 4 * bar_h as usize;
        let mut tooltip = build_tab_bar_plan(
            &tabs,
            &snap.palette,
            "+".into(),
            Some(TabBarHover::Tab(0)),
            false,
            width as f32,
            &mut fonts,
        )
        .tooltip
        .unwrap();
        let paint = |fonts: &mut FontSystem, tooltip: &TabTooltip| {
            let mut buffer = vec![0; width * height];
            paint_tab_tooltip(
                fonts,
                &mut GlyphCache::new(),
                &snap,
                &mut buffer,
                width,
                height,
                tooltip,
                bar_h,
            );
            buffer
        };
        let painted = paint(&mut fonts, &tooltip);
        tooltip.lines[0].clear();
        let background = paint(&mut fonts, &tooltip);
        let right = (tooltip.x + tooltip.width) as usize - 1;
        assert_ne!(painted, background);
        for (line, blank) in painted
            .chunks_exact(width)
            .zip(background.chunks_exact(width))
        {
            assert_eq!(&line[right..], &blank[right..]);
        }
    }

    #[test]
    fn tooltip_paints_wrapped_text_panel_and_clips_to_surface() {
        let mut font_system = FontSystem::embedded(18.0, 4);
        let cell_w = font_system.cell_width() as usize;
        let cell_h = font_system.cell_height() as usize;
        let bar_h = tab_bar_height(font_system.cell_height()) as usize;
        let width = 10 * cell_w;
        let height = bar_h + 4 * cell_h;
        let mut snap = test_snapshot(10, 3, &[0]);
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(240, 238, 232);
        std::sync::Arc::make_mut(&mut snap.palette).fg = Srgb::new(35, 40, 45);
        let style = CardStyle::new(&snap.palette, cell_h as f32);
        let tooltip = TabTooltip::new(
            (2 * cell_w) as f32,
            (5 * cell_w) as f32,
            vec!["AAAA".into(), "BBBB".into()],
            0,
            (cell_w as f32, cell_h as f32),
        );
        let mut buffer = vec![0x123456; width * height];
        paint_tab_tooltip(
            &mut font_system,
            &mut GlyphCache::new(),
            &snap,
            &mut buffer,
            width,
            height,
            &tooltip,
            bar_h as i32,
        );

        let left = 2 * cell_w;
        let right = 7 * cell_w;
        let middle = (left + right) / 2;
        let gap = renderer41::card::card_gap(cell_h as f32) as usize;
        let top = bar_h + gap;
        let bottom = top + (2.5 * cell_h as f32).round() as usize;
        let pixel = |x, y| buffer[y * width + x];
        assert_eq!(pixel(middle, bar_h), 0x123456);
        assert_eq!(pixel(middle, top), pack_rgb(style.border));
        assert_eq!(pixel(left, top + cell_h), pack_rgb(style.border));
        assert_eq!(pixel(right - 1, top + cell_h), pack_rgb(style.border));
        assert_eq!(pixel(middle, bottom - 1), pack_rgb(style.border));
        assert_eq!(pixel(left + 1, top + cell_h), pack_rgb(style.surface));
        assert!(pixel(left, top) < 0x123456, "corner only shows shadow");
        assert!(pixel(middle, bottom) < 0x123456, "shadow below card");
        assert_eq!(pixel(middle, bottom + 7), 0x123456);

        for idx in 0..tooltip.lines.len() {
            let text_top = top + ((0.25 + idx as f32) * cell_h as f32).round() as usize;
            assert!(
                (text_top..text_top + cell_h).any(|y| {
                    buffer[y * width + left + 1..y * width + right - 1]
                        .iter()
                        .any(|&pixel| pixel >> 16 < 150)
                }),
                "dark glyphs on line {idx}"
            );
        }

        let clipped_height = 2 * cell_h;
        let mut clipped = vec![0x123456; width * clipped_height];
        paint_tab_tooltip(
            &mut font_system,
            &mut GlyphCache::new(),
            &snap,
            &mut clipped,
            width,
            clipped_height,
            &tooltip,
            bar_h as i32,
        );
        assert_eq!(clipped[bar_h * width + middle], pack_rgb(style.border));
        assert_eq!(
            clipped[(clipped_height - 1) * width + left],
            pack_rgb(style.border)
        );

        let mut bold_buffer = vec![0x123456; width * height];
        let tooltip = TabTooltip::new(
            tooltip.x,
            tooltip.width,
            tooltip.lines,
            1,
            (cell_w as f32, cell_h as f32),
        );
        paint_tab_tooltip(
            &mut font_system,
            &mut GlyphCache::new(),
            &snap,
            &mut bold_buffer,
            width,
            height,
            &tooltip,
            bar_h as i32,
        );
        let second_line = (top as f32 + 1.25 * cell_h as f32).floor() as usize * width;
        assert_ne!(bold_buffer[..second_line], buffer[..second_line]);
        assert_eq!(bold_buffer[second_line..], buffer[second_line..]);
    }

    #[test]
    fn software_tab_bar_paints_full_character_status_indicators() {
        let mut fonts = FontSystem::embedded(18.0, 4);
        let cell_w = fonts.cell_width() as usize;
        let bar_h = tab_bar_height(fonts.cell_height()) as usize;
        let width = 60 * cell_w;
        let snap = test_snapshot(60, 1, &[0]);

        let paint_single =
            |fonts: &mut FontSystem, label: &str, activity: Option<&terminal41::TabActivity>| {
                let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
                    label,
                    active: false,
                    activity,
                    drag_left: None,
                })];
                let mut buffer = vec![0; width * bar_h];
                let plan = paint_tab_bar(
                    fonts,
                    &mut GlyphCache::new(),
                    &snap,
                    &mut buffer,
                    &tabs,
                    SmolStr::new_inline("+"),
                    cell_w as i32,
                    width,
                    bar_h,
                    bar_h as i32,
                    None,
                    false,
                    Duration::ZERO,
                );
                (plan, buffer)
            };
        let (_, blank) = paint_single(&mut fonts, "", None);
        let (reference_plan, reference_painted) = paint_single(&mut fonts, "A", None);
        let ref_left = reference_plan.tabs[0].label_spec.x.floor() as usize;
        let ref_right = (reference_plan.tabs[0].label_spec.x + cell_w as f32).ceil() as usize;
        let mut ref_min_y = usize::MAX;
        let mut ref_max_y = 0usize;
        for y in 0..bar_h {
            for x in ref_left..ref_right {
                if reference_painted[y * width + x] != blank[y * width + x] {
                    ref_min_y = ref_min_y.min(y);
                    ref_max_y = ref_max_y.max(y);
                }
            }
        }
        let reference_ink_height = ref_max_y + 1 - ref_min_y;

        for (state, expected_color) in [
            (terminal41::ActivityState::Paused, snap.palette.ansi[11]),
            (terminal41::ActivityState::Blocked, snap.palette.ansi[11]),
            (terminal41::ActivityState::Done, snap.palette.ansi[10]),
            (terminal41::ActivityState::Error, snap.palette.ansi[9]),
        ] {
            let activity = terminal41::TabActivity {
                state,
                progress: None,
                detail: None,
            };
            let (plan, painted) = paint_single(&mut fonts, "Build", Some(&activity));
            let indicator = plan.tabs[0].indicator.as_ref().expect("indicator");
            let slot_left = indicator.label_spec.x.floor() as usize;
            let slot_right = (indicator.label_spec.x + cell_w as f32).ceil() as usize;
            let mut min_y = usize::MAX;
            let mut max_y = 0usize;
            let mut painted_pixels = 0usize;
            let mut has_expected_tint = false;
            for y in 0..bar_h {
                for x in slot_left..slot_right {
                    let pixel = painted[y * width + x];
                    if pixel != blank[y * width + x] {
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                        painted_pixels += 1;
                        let r = ((pixel >> 16) & 0xFF) as i32;
                        let g = ((pixel >> 8) & 0xFF) as i32;
                        let b = (pixel & 0xFF) as i32;
                        let bg = blank[y * width + x];
                        let br = ((bg >> 16) & 0xFF) as i32;
                        let bg_g = ((bg >> 8) & 0xFF) as i32;
                        let bb = (bg & 0xFF) as i32;
                        if (r - br).signum() == (i32::from(expected_color.red) - br).signum()
                            && (g - bg_g).signum()
                                == (i32::from(expected_color.green) - bg_g).signum()
                            && (b - bb).signum() == (i32::from(expected_color.blue) - bb).signum()
                        {
                            has_expected_tint = true;
                        }
                    }
                }
            }
            assert!(
                painted_pixels > 0,
                "{state:?} should paint pixels in indicator slot"
            );
            assert!(
                has_expected_tint,
                "{state:?} should paint in its activity color"
            );
            let ink_height = max_y + 1 - min_y;
            assert!(
                ink_height * 3 >= reference_ink_height * 2,
                "{state:?} painted ink height {ink_height} should be full-character scale (cap \
                 height {reference_ink_height})"
            );
        }
    }
}
