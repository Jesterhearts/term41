use std::time::Duration;

use font41::FontSystem;
use palette::Srgb;
use renderer41::TabBarHover;
use renderer41::TabInfo;
use renderer41::paint::TabTooltip;
use renderer41::paint::build_tab_bar_plan;
use renderer41::paint::centered_ink_origin_x;
use renderer41::paint::fitted_ink_origin_y;
use renderer41::paint::shape_chrome_label;
use renderer41::paint::tab_bar_rects;
use renderer41::paint::tab_title_offset;
use smol_str::SmolStr;
use terminal41::TermSnapshot;

use super::blit_glyph;
use super::fill_rect;
use super::label_row;
use super::pack_rgb;
use super::paint_shaped_label;

pub(super) fn paint_tab_bar(
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    tabs: &[TabInfo<'_>],
    new_tab_text: SmolStr,
    cell_w: i32,
    width: usize,
    height: usize,
    tab_bar_h: i32,
    hovered_button: Option<TabBarHover>,
    maximized: bool,
    elapsed: Duration,
) -> Option<TabTooltip> {
    if tab_bar_h == 0 {
        return None;
    }
    let plan = build_tab_bar_plan(
        tabs,
        &snap.palette,
        new_tab_text,
        hovered_button,
        maximized,
        width as f32,
        cell_w as f32,
    );
    let fg = snap.palette.fg;
    let cell_h = font_system.cell_height as f32;
    let label_y = ((tab_bar_h as f32 - cell_h) * 0.5).round();
    let title_y = label_y + tab_title_offset(cell_h);

    for rect in tab_bar_rects(
        &plan,
        width as f32,
        cell_w as f32,
        tab_bar_h as f32,
        elapsed,
    ) {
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

    for tab in &plan.tabs {
        paint_tab_label(
            font_system,
            buffer,
            width,
            height,
            &tab.label,
            tab.label_x,
            None,
            title_y,
            fg,
        );
    }

    paint_tab_label(
        font_system,
        buffer,
        width,
        height,
        &plan.new_tab_button.label,
        plan.new_tab_button.x,
        Some(plan.new_tab_button.width),
        label_y,
        fg,
    );

    for button in &plan.buttons {
        paint_tab_label(
            font_system,
            buffer,
            width,
            height,
            button.label,
            button.x,
            Some(button.width),
            label_y,
            fg,
        );
    }

    plan.tooltip
}

fn paint_tab_label(
    font_system: &mut FontSystem,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    text: &str,
    x: f32,
    centered_width: Option<f32>,
    y: f32,
    color: Srgb<u8>,
) {
    let shaped = shape_chrome_label(font_system, text);
    let baseline = font_system.baseline_offset();
    let cell_w = font_system.cell_width as f32;
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut glyphs = Vec::with_capacity(shaped.len());
    for glyph in shaped {
        let raster = font_system.rasterize_glyph_with_drcs(
            glyph.font_index,
            glyph.glyph_id,
            u32::from(glyph.cells_wide),
            None,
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
    let x = centered_width.map_or(x, |w| centered_ink_origin_x(x, w, left, right));
    let y = fitted_ink_origin_y(y, font_system.cell_height as f32, top, bottom);
    for (gx, gy, raster) in glyphs {
        blit_glyph(
            buffer,
            width,
            height,
            (x + gx).floor() as i32,
            (y + gy).floor() as i32,
            &raster,
            color,
        );
    }
}

pub(super) fn paint_tab_tooltip(
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    tooltip: &TabTooltip,
    panel_y: i32,
) {
    let cell_w = font_system.cell_width as f32;
    let cell_h = font_system.cell_height as f32;
    let panel_x = tooltip.x.round() as i32;
    let panel_w = tooltip.width.round() as i32;
    let panel_h = ((tooltip.lines.len() as f32 + 0.5) * cell_h).round() as i32;
    let panel_bg = Srgb::new(30, 30, 38);
    let border = Srgb::new(80, 80, 100);
    let normal_fg = Srgb::new(220, 220, 220);

    fill_rect(
        buffer,
        width,
        height,
        panel_x,
        panel_y,
        panel_w,
        panel_h,
        pack_rgb(panel_bg),
    );
    fill_rect(
        buffer,
        width,
        height,
        panel_x,
        panel_y,
        panel_w,
        1,
        pack_rgb(border),
    );
    fill_rect(
        buffer,
        width,
        height,
        panel_x,
        panel_y + panel_h - 1,
        panel_w,
        1,
        pack_rgb(border),
    );

    for (idx, line) in tooltip.lines.iter().enumerate() {
        let row = label_row(line, normal_fg, panel_bg, false);
        paint_shaped_label(
            font_system,
            snap,
            buffer,
            width,
            height,
            &row,
            tooltip.x + cell_w * 0.5,
            panel_y as f32 + cell_h * (0.25 + idx as f32),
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
    fn software_tab_bar_paints_progress_on_the_inactive_tab() {
        let mut font_system = FontSystem::new(None, 18.0, 4);
        let cell_w = font_system.cell_width as usize;
        let bar_h = tab_bar_height(font_system.cell_height) as usize;
        let width = 60 * cell_w;
        let snap = test_snapshot(60, 1, &[0]);
        let activity = terminal41::TabActivity {
            state: terminal41::ActivityState::Working,
            progress: Some(50),
            detail: None,
        };
        let tabs = [
            TabInfo {
                label: "Shell",
                active: true,
                activity: None,
            },
            TabInfo {
                label: "Build",
                active: false,
                activity: Some(&activity),
            },
        ];
        let render = |font_system: &mut FontSystem, elapsed| {
            let mut buffer = vec![0; width * bar_h];
            paint_tab_bar(
                font_system,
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
        let mut font_system = FontSystem::new(None, 18.0, 4);
        let cell_w = font_system.cell_width as usize;
        let bar_h = tab_bar_height(font_system.cell_height) as usize;
        let width = 40 * cell_w;
        let height = 5 * bar_h;
        let snap = test_snapshot(40, 4, &[0]);
        let title = "long tab title ".repeat(10);
        let tabs = [TabInfo {
            label: &title,
            active: true,
            activity: None,
        }];

        for hovered in [None, Some(TabBarHover::Tab(0))] {
            let mut buffer = vec![0x123456; width * height];
            let tooltip = paint_tab_bar(
                &mut font_system,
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
            );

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
    fn tooltip_paints_wrapped_text_panel_and_clips_to_surface() {
        let mut font_system = FontSystem::new(None, 18.0, 4);
        let cell_w = font_system.cell_width as usize;
        let cell_h = font_system.cell_height as usize;
        let bar_h = tab_bar_height(font_system.cell_height) as usize;
        let width = 10 * cell_w;
        let height = 4 * cell_h;
        let snap = test_snapshot(10, 3, &[0]);
        let tooltip = TabTooltip {
            x: (2 * cell_w) as f32,
            width: (5 * cell_w) as f32,
            lines: vec!["AAAA".into(), "BBBB".into()],
        };
        let mut buffer = vec![0x123456; width * height];
        paint_tab_tooltip(
            &mut font_system,
            &snap,
            &mut buffer,
            width,
            height,
            &tooltip,
            bar_h as i32,
        );

        let left = 2 * cell_w;
        let right = 7 * cell_w;
        let bottom = bar_h + (2.5 * cell_h as f32).round() as usize;
        for y in 0..height {
            for x in 0..width {
                let pixel = buffer[y * width + x];
                if y < bar_h || y >= bottom || x < left || x >= right {
                    assert_eq!(pixel, 0x123456, "outside panel at ({x}, {y})");
                } else if y == bar_h || y == bottom - 1 {
                    assert_eq!(pixel, 0x505064, "border at ({x}, {y})");
                } else if x == left || x == right - 1 {
                    assert_eq!(pixel, 0x1e1e26, "horizontal padding at ({x}, {y})");
                }
            }
        }
        for idx in 0..tooltip.lines.len() {
            let top = bar_h + ((0.25 + idx as f32) * cell_h as f32).round() as usize;
            assert!((top..top + cell_h).any(|y| {
                buffer[y * width + left..y * width + right]
                    .iter()
                    .any(|&pixel| (pixel >> 16) > 80 && pixel <= 0xdcdcdc)
            }));
        }

        let clipped_height = 2 * cell_h;
        let mut clipped = vec![0x123456; width * clipped_height];
        paint_tab_tooltip(
            &mut font_system,
            &snap,
            &mut clipped,
            width,
            clipped_height,
            &tooltip,
            bar_h as i32,
        );
        assert_eq!(clipped, buffer[..width * clipped_height]);
    }
}
