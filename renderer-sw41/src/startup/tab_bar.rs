use std::time::Duration;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use palette::Srgb;
use renderer41::TabBarEntry;
use renderer41::TabBarHover;
use renderer41::card::CardStyle;
use renderer41::card::card_paint;
use renderer41::paint::PaintedTabBar;
use renderer41::paint::TabTooltip;
use renderer41::paint::build_tab_bar_plan;
use renderer41::paint::centered_ink_origin_x;
use renderer41::paint::dragged_tab_rects;
use renderer41::paint::fitted_ink_origin_y;
use renderer41::paint::shape_chrome_label;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_title_offset;
use renderer41::paint::tab_tooltip_y;
use smol_str::SmolStr;
use terminal41::TermSnapshot;

use super::GlyphCache;
use super::paint_card_spans;
use super::raster::blit_glyph_region;
use super::raster::fill_rect;
use super::raster::pack_rgb;

pub(super) fn paint_tab_bar(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    tabs: &[TabBarEntry<'_>],
    new_tab_text: SmolStr,
    cell_w: i32,
    width: usize,
    height: usize,
    tab_bar_h: i32,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    elapsed: Duration,
) -> PaintedTabBar {
    if tab_bar_h == 0 {
        return PaintedTabBar::default();
    }
    let plan = build_tab_bar_plan(
        tabs,
        &snap.palette,
        new_tab_text,
        hovered_button,
        maximized,
        width as f32,
        font_system,
    );
    let fg = plan.label_fg;
    let cell_h = font_system.cell_height() as f32;
    let label_y = ((tab_bar_h as f32 - cell_h) * 0.5).round();
    let title_y = label_y + tab_title_offset(cell_h);

    let bar_rects = tab_bar_rects(
        &plan,
        width as f32,
        cell_w as f32,
        tab_bar_h as f32,
        elapsed,
    );
    let drag_rects = dragged_tab_rects(&plan, cell_w as f32, tab_bar_h as f32, elapsed);
    for (rects, tabs) in [
        (bar_rects, plan.tabs.as_slice()),
        (drag_rects, plan.dragged_tab.as_slice()),
    ] {
        for rect in rects {
            fill_rect(
                buffer,
                width,
                height,
                rect.x as i32,
                rect.y as i32,
                rect.width as i32,
                rect.height as i32,
                pack_rgb(rect.color),
            );
        }
        for tab in tabs {
            paint_tab_label(
                font_system,
                glyph_cache,
                buffer,
                width,
                height,
                &tab.label,
                CellAttrs::empty(),
                tab.label_x,
                None,
                title_y,
                fg,
            );
        }
    }

    paint_tab_label(
        font_system,
        glyph_cache,
        buffer,
        width,
        height,
        &plan.new_tab_button.label,
        CellAttrs::empty(),
        plan.new_tab_button.x,
        Some(plan.new_tab_button.width),
        label_y,
        fg,
    );

    for button in &plan.buttons {
        paint_tab_label(
            font_system,
            glyph_cache,
            buffer,
            width,
            height,
            button.label,
            CellAttrs::empty(),
            button.x,
            Some(button.width),
            label_y,
            fg,
        );
    }

    PaintedTabBar {
        spark_animates: plan.spark_animates((width as f32, height as f32), tab_bar_h as f32),
        tooltip: plan.tooltip,
    }
}

pub(super) fn paint_tab_label(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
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
    let shaped = shape_chrome_label(font_system, text, attrs);
    let baseline = font_system.baseline_offset();
    let cell_w = font_system.cell_width() as f32;
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut glyphs = Vec::with_capacity(shaped.len());
    for glyph in shaped {
        let raster = glyph_cache.get_or_rasterize(
            font_system,
            font41::GlyphRasterRequest {
                synthetic_bold: attrs.contains(CellAttrs::BOLD)
                    && !font_system.font_is_bold(glyph.font_id),
                ..font41::GlyphRasterRequest::unscaled(&glyph, [color.red, color.green, color.blue])
            },
        );
        if raster.width == 0 || raster.height == 0 {
            continue;
        }
        let gx = glyph.col as f32 * cell_w + raster.bearing_x as f32 + glyph.x_offset;
        let gy = baseline - raster.bearing_y as f32 - glyph.y_offset;
        left = left.min(gx);
        top = top.min(gy);
        right = right.max(gx + raster.width as f32);
        bottom = bottom.max(gy + raster.height as f32);
        glyphs.push((gx, gy, raster));
    }
    if glyphs.is_empty() {
        return;
    }
    let control = centered_width.map(|width| (x, x + width));
    let x = centered_width.map_or(x, |w| centered_ink_origin_x(x, w, left, right));
    let y = fitted_ink_origin_y(y, font_system.cell_height() as f32, top, bottom);
    for (gx, gy, raster) in glyphs {
        let gx = (x + gx).floor();
        let gy = (y + gy).floor();
        let Some(span) = renderer41::paint::label_glyph_span(gx, raster.width as f32, control)
        else {
            continue;
        };
        let tex_x = span.start - gx..span.end - gx;
        let glyph_h = raster.height as f32;
        blit_glyph_region(
            buffer,
            width,
            height,
            (span, tex_x),
            (gy..gy + glyph_h, 0.0..glyph_h),
            &raster,
            color,
            (0.0, 0.0),
        );
    }
}

pub(super) fn paint_tab_tooltip(
    font_system: &mut FontSystem,
    glyph_cache: &mut GlyphCache,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    tooltip: &TabTooltip,
    tab_bar_h: i32,
) {
    let cell_w = font_system.cell_width() as f32;
    let cell_h = font_system.cell_height() as f32;
    let panel_h = ((tooltip.lines.len() as f32 + 0.5) * cell_h).round();
    let panel_y = tab_tooltip_y(tab_bar_h as f32, panel_h, height as f32, cell_h);
    let style = CardStyle::new(&snap.palette, cell_h);
    paint_card_spans(
        buffer,
        width,
        height,
        card_paint((tooltip.x, panel_y, tooltip.width, panel_h), &style),
    );

    for (idx, line) in tooltip.lines.iter().enumerate() {
        paint_tab_label(
            font_system,
            glyph_cache,
            buffer,
            width,
            height,
            line,
            tooltip.line_attrs(idx),
            tooltip.x + cell_w * 0.5,
            None,
            panel_y + cell_h * (0.25 + idx as f32),
            style.text,
        );
    }
}

#[cfg(test)]
mod tests {
    use renderer41::build_tab_bar_layout;
    use renderer41::layout::tab_bar_height;

    use super::*;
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
        let tooltip = TabTooltip {
            x: (2 * cell_w) as f32,
            width: (5 * cell_w) as f32,
            lines: vec!["AAAA".into(), "BBBB".into()],
            bold_title_lines: 0,
        };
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
        let tooltip = TabTooltip {
            bold_title_lines: 1,
            ..tooltip
        };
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
}
