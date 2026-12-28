mod alpha;
mod chrome;
mod drag_preview;
mod glyph_cache;
mod images;
mod overlays;
mod painter;
#[cfg(feature = "window")]
mod presenter;
mod raster;
mod rows;
mod shaped_rows;
mod split;
#[cfg(feature = "window")]
mod surface;
mod tab_bar;
mod wallpaper;

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use chrome::paint_status_line_chrome;
#[cfg(test)]
use config41::ColorPalette;
pub use drag_preview::DragPreviewImage;
pub use drag_preview::DragPreviewImages;
pub use drag_preview::drag_preview;
#[cfg(test)]
use font41::FontSystem;
#[cfg(test)]
use font41::GlyphRasterRequest;
#[cfg(test)]
use font41::attrs::CellAttrs;
#[cfg(test)]
use glyph_cache::GlyphCache;
#[cfg(test)]
use images::paint_visible_images;
#[cfg(test)]
use overlays::OverlayPainter;
pub use painter::FrameResult;
pub use painter::Painter;
#[cfg(test)]
use painter::StartupChrome;
#[cfg(test)]
use painter::TerminalFrameCache;
#[cfg(test)]
use painter::TerminalPaintCache;
#[cfg(test)]
use painter::build_startup_frame;
#[cfg(test)]
use painter::next_startup_redraw_deadline;
#[cfg(test)]
use painter::paint_frame;
#[cfg(test)]
use palette::Srgb;
#[cfg(feature = "window")]
pub use presenter::ImeCursorTracker;
#[cfg(feature = "window")]
pub use presenter::StartupPresenter;
#[cfg(feature = "window")]
pub use presenter::startup_grid_dimensions;
#[cfg(test)]
use raster::pack_rgb;
#[cfg(test)]
use renderer41::Overlays;
#[cfg(test)]
use renderer41::TabBarEntry;
#[cfg(test)]
use renderer41::TabContextMenu;
#[cfg(test)]
use renderer41::TabMenuLayout;
#[cfg(test)]
use renderer41::card::CardStyle;
#[cfg(test)]
use renderer41::compute_gutter_width;
#[cfg(test)]
use renderer41::frame_state::FrameChrome;
#[cfg(test)]
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
#[cfg(test)]
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
#[cfg(test)]
use renderer41::frame_state::TerminalFrame;
#[cfg(test)]
use renderer41::frame_state::TerminalFrameMode;
#[cfg(test)]
use renderer41::frame_state::terminal_cursor;
#[cfg(test)]
use renderer41::layout::FrameLayout;
#[cfg(test)]
use renderer41::layout::terminal_block_y_offset_rows;
#[cfg(test)]
use renderer41::paint::status_line_marker_glyph;
#[cfg(test)]
use smol_str::SmolStr;
#[cfg(feature = "window")]
pub use surface::PresentError;
#[cfg(test)]
use terminal41::TermSnapshot;
#[cfg(test)]
use terminal41::VisibleImage;
#[cfg(test)]
use utils41::Instant;
#[cfg(test)]
use view41::ViewId;

#[cfg(test)]
mod tests {
    use terminal41::RowSnapshot;

    use super::*;

    pub(super) fn paint_test_overlay_scene(
        painter: &mut OverlayPainter<'_>,
        snap: &TermSnapshot,
        layout: &FrameLayout,
        chrome: FrameChrome<'_>,
        overlays: &Overlays,
    ) -> Option<renderer41::overlay::ImeAnchor> {
        let surface = (painter.surface.width as f32, painter.surface.height as f32);
        let mut scene = renderer41::build_frame_overlay_scene(
            snap,
            &[],
            TerminalFrameMode::Live,
            &snap.rows,
            chrome,
            &overlays.resolve(),
            layout,
            layout.gutter_px as u32,
            surface,
            painter.font_system,
            Instant::now(),
            &mut None,
        );
        super::painter::paint_overlay_passes(painter, &mut scene, layout, Duration::ZERO);
        scene.ime_anchor
    }

    fn paint_tab_context_menu(
        fonts: &mut FontSystem,
        glyphs: &mut GlyphCache,
        snap: &TermSnapshot,
        buffer: &mut [u32],
        width: usize,
        height: usize,
        (x, hovered): (f32, Option<usize>),
        cell_w: i32,
        cell_h: i32,
        tab_bar_h: i32,
    ) {
        let layout = FrameLayout {
            cell_w: cell_w as f32,
            cell_h: cell_h as f32,
            baseline: fonts.baseline_offset(),
            gutter_px: 0.0,
            tab_bar_h: tab_bar_h as f32,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut painter = OverlayPainter::new(fonts, glyphs, buffer, (width, height));
        paint_test_overlay_scene(
            &mut painter,
            snap,
            &layout,
            FrameChrome {
                tab_menu: Some((x, hovered)),
                ..Default::default()
            },
            &Overlays::default(),
        );
    }

    pub(super) fn test_frame<'a>(
        snapshot: &'a TermSnapshot,
        images: &'a [VisibleImage],
        blink_sampled_at: Instant,
    ) -> TerminalFrame<'a> {
        TerminalFrame {
            view_id: ViewId(1),
            snapshot,
            images,
            mode: TerminalFrameMode::Live,
            blink_sampled_at,
            selection: None,
            hovered_link: None,
        }
    }

    #[test]
    fn bell_expires_while_the_scene_time_is_unchanged() {
        let scene_time = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(18.0, 1), scene_time);
        let bell = scene_time + Duration::from_millis(50);
        painter.bell(bell);
        let mut draw = |now| {
            let mut pixels = vec![0; 9 * 18];
            let frame = painter.draw(
                &mut pixels,
                (9, 18),
                test_frame(&test_snapshot(1, 1, &[0]), &[], scene_time),
                &Overlays::default().resolve(),
                StartupChrome {
                    sampled_at: Some(now),
                    ..StartupChrome::default()
                },
            );
            frame.next_redraw
        };
        assert!(draw(bell).is_some_and(|wake| wake > bell));
        assert_eq!(draw(bell + Duration::from_secs(1)), None);
    }

    #[test]
    fn dragged_tab_paints_over_the_visual_bell() {
        let now = Instant::now();
        let fonts = FontSystem::embedded(16.0, 1);
        let bar_h = renderer41::layout::tab_bar_height(fonts.cell_height());
        let size = (480, 160);
        let snapshot = test_snapshot(40, 4, &[0]);
        let mut painter = Painter::terminal(fonts, now);
        let mut draw = |drag_left, flash| {
            if flash {
                painter.bell(now);
            }
            let tabs = [renderer41::TabBarEntry::Tab(renderer41::TabInfo {
                label: "",
                active: true,
                activity: None,
                drag_left,
            })];
            let mut pixels = vec![0; (size.0 * size.1) as usize];
            painter.draw(
                &mut pixels,
                size,
                test_frame(&snapshot, &[], now),
                &Overlays::default().resolve(),
                StartupChrome {
                    sampled_at: Some(if flash {
                        now
                    } else {
                        now + Duration::from_secs(1)
                    }),
                    frame: FrameChrome {
                        tabs: &tabs,
                        ..FrameChrome::default()
                    },
                },
            );
            pixels
        };
        let pixel = (bar_h / 2 * size.0 + 100) as usize;
        let dragged = draw(Some(24.0), false);
        let flashed_drag = draw(Some(24.0), true);
        let normal = draw(None, false);
        let flashed_normal = draw(None, true);
        assert_eq!(dragged[pixel], flashed_drag[pixel]);
        assert_ne!(normal[pixel], flashed_normal[pixel]);
        assert_ne!(dragged[0], flashed_drag[0]);
    }

    #[test]
    fn visual_bell_tints_status_line_border_in_single_and_split_frames() {
        use renderer41::frame_state::PaneFrame;
        use renderer41::frame_state::SplitFrame;
        use view41::ViewId;
        use view41::ViewRect;

        let now = Instant::now();
        let fonts = FontSystem::embedded(16.0, 1);
        let width = fonts.cell_width() * 12;
        let cell_h = fonts.cell_height();
        let height = cell_h * 2;
        let mut snap = test_snapshot(12, 1, &[0]);
        snap.total_rows = 2;
        snap.status_line_row = Some(1);
        snap.cursor = None;
        let border = Srgb::new(200, 40, 40);
        let palette = std::sync::Arc::make_mut(&mut snap.palette);
        palette.bg = Srgb::new(0, 0, 0);
        palette.status_line_fg_override = Some(border);
        palette.status_line_bg_override = Some(Srgb::new(0, 0, 0));
        snap.rows
            .push(renderer41::paint::local_status_line_row("", 12, 1, 2, &snap.palette).into());

        let mut painter = Painter::terminal(fonts, now);
        let border_pixel = (cell_h * width + width / 2) as usize;

        let mut single_plain = vec![0; (width * height) as usize];
        painter.draw(
            &mut single_plain,
            (width, height),
            test_frame(&snap, &[], now),
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                ..StartupChrome::default()
            },
        );
        assert_eq!(single_plain[border_pixel], pack_rgb(border));

        painter.bell(now);
        let mut single_bell = vec![0; (width * height) as usize];
        painter.draw(
            &mut single_bell,
            (width, height),
            test_frame(&snap, &[], now),
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                ..StartupChrome::default()
            },
        );
        assert_ne!(single_bell[border_pixel], pack_rgb(border));

        let split_w = width * 2;
        let panes = [
            PaneFrame {
                view_id: ViewId(1),
                rect: ViewRect::new(0, 0, width, height),
                focused: true,
                terminal: TerminalFrame {
                    view_id: ViewId(1),
                    ..test_frame(&snap, &[], now)
                },
                command_editor: None,
            },
            PaneFrame {
                view_id: ViewId(2),
                rect: ViewRect::new(width, 0, width, height),
                focused: false,
                terminal: TerminalFrame {
                    view_id: ViewId(2),
                    ..test_frame(&snap, &[], now)
                },
                command_editor: None,
            },
        ];
        let split = SplitFrame {
            panes: &panes,
            dividers: &[],
            inactive_dim: 0.0,
        };
        painter.bell(now);
        let mut split_bell = vec![0; (split_w * height) as usize];
        painter.draw_split(
            &mut split_bell,
            (split_w, height),
            split,
            &Overlays::default().resolve(),
            StartupChrome {
                sampled_at: Some(now),
                ..StartupChrome::default()
            },
        );
        let focused_border = (cell_h * split_w + width / 2) as usize;
        let unfocused_border = (cell_h * split_w + width + width / 2) as usize;
        assert_ne!(split_bell[focused_border], pack_rgb(border));
        assert_eq!(split_bell[unfocused_border], pack_rgb(border));
    }

    #[test]
    fn owned_pixels_match_the_window_paint_pass_after_invalidation() {
        let now = Instant::now();
        let fonts = FontSystem::embedded(18.0, 1);
        let width = fonts.cell_width() * 80;
        let height = fonts.cell_height() * 24;
        let mut term = terminal41::test_support::TestTerm::new(
            80,
            24,
            0,
            fonts.cell_height(),
            fonts.cell_width(),
        );
        term.process(b"\x1b[1;38;2;255;92;47mterm41\x1b[0m\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;7R");
        let snap = terminal41::snapshot_at(&mut term.inner, now);
        let mut window = Painter::new(fonts.fork(), now, false);
        let mut expected = vec![0; (width * height) as usize];
        let frame = window.draw(
            &mut expected,
            (width, height),
            test_frame(&snap, &[], now),
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        let mut painter = Painter::terminal(fonts, now);
        for failed in [false, false, true] {
            if failed {
                painter.invalidate();
            }
            let mut pixels = vec![u32::MAX; expected.len()];
            let result = painter
                .paint(&mut pixels, width, height, snap.clone(), vec![], now)
                .unwrap();
            assert_eq!(result.ime_anchor, frame.ime_anchor);
            assert_eq!(result.next_redraw, frame.next_redraw);
            assert_eq!(pixels, expected);
        }
    }

    // cargo test --release -p renderer-sw41 software_redraw -- --ignored
    // --nocapture
    #[test]
    #[ignore = "release benchmark"]
    fn software_redraw() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let size = (200 * fonts.cell_width(), 60 * fonts.cell_height());
        let mut pixels = vec![0; (size.0 * size.1) as usize];
        let mut first = test_snapshot(200, 60, &(0..60).collect::<Vec<_>>());
        first.cursor = Some((0, 0));
        first.cursor_style.shape = config41::CursorShape::Block;
        for row in &mut first.rows {
            for (cell, ch) in Arc::make_mut(row)
                .cells
                .iter_mut()
                .zip("let value = 123; ".chars().cycle())
            {
                *cell = SmolStr::from(ch.to_string());
            }
        }
        for changed in [0, 1, 60] {
            let mut second = first.clone();
            second.cursor = Some((0, 1));
            for row in second.rows.iter_mut().take(changed) {
                let row = Arc::make_mut(row);
                row.generation += 1;
                row.cells[0] = "X".into();
            }
            let mut terminal = TerminalFrameCache::default();
            let mut rasters = GlyphCache::new();
            let now = Instant::now();
            let mut samples = Vec::new();
            let mut warmup_misses = 0;
            for i in 0..110 {
                let snap = if i % 2 == 0 { &first } else { &second };
                let start = Instant::now();
                let frame = terminal.prepare_frame(&test_frame(snap, &[], now), now);
                paint_frame(
                    &mut pixels,
                    size,
                    &mut fonts,
                    &mut rasters,
                    &mut terminal.paint,
                    terminal.rows.rows(),
                    frame,
                    TerminalFrameMode::Live,
                    now,
                    false,
                    None,
                    &mut None,
                    &Overlays::default().resolve(),
                    StartupChrome::default(),
                );
                std::hint::black_box(&pixels);
                if i == 9 {
                    warmup_misses = terminal.paint.shaped.benchmark_stats().0;
                }
                if i >= 10 {
                    samples.push(start.elapsed());
                }
            }
            samples.sort_unstable();
            let (misses, bytes) = terminal.paint.shaped.benchmark_stats();
            eprintln!(
                "200x60 moving cursor, {changed} changed rows: median {:?}, p95 {:?}, {} rows \
                 shaped/frame, {bytes} glyph bytes retained",
                samples[50],
                samples[94],
                (misses - warmup_misses) / samples.len()
            );
        }
    }

    #[test]
    fn command_completion_floors_fractional_glyph_positions() {
        let mut snap = test_snapshot(4, 2, &[0]);
        snap.input_caret = Some((0, 0));
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut cache = GlyphCache::new();
        let editor = command_data41::CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: command_data41::CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: Some("H".into()),
            candidates: Vec::new(),
            candidate_index: 0,
        };
        let mut layout = FrameLayout::new(&fonts, 0, false, 64);
        let tab_bar_h = 8.0 + layout.baseline.ceil() - layout.baseline;
        let mut paint = |offset_x: f32, offset_y: f32| {
            let mut buffer = [0; 64 * 64];
            layout.gutter_px = 4.0 + offset_x;
            layout.tab_bar_h = tab_bar_h + offset_y;
            let mut painter = OverlayPainter::new(&mut fonts, &mut cache, &mut buffer, (64, 64));
            paint_test_overlay_scene(
                &mut painter,
                &snap,
                &layout,
                FrameChrome {
                    command_editor: Some(&editor),
                    ..Default::default()
                },
                &Overlays::default(),
            );
            buffer
        };
        let whole = paint(0.0, 0.0);
        assert!(whole.iter().any(|&pixel| pixel != 0));
        assert_eq!(paint(0.75, 0.0), whole);
        assert_eq!(paint(0.0, 0.75), whole);
        assert_ne!(paint(1.0, 0.0), whole);
        assert_ne!(paint(0.0, 1.0), whole);
    }

    #[test]
    fn tab_menu_uses_the_same_label_colors_in_reverse_video() {
        let mut snap = test_snapshot(40, 12, &[0]);
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyphs = GlyphCache::new();
        let menu = TabContextMenu {
            tab_id: renderer41::TabId(1),
            x: 24.0,
            hovered_item: None,
        };
        let mut paint = |snap: &TermSnapshot| {
            let mut buffer = vec![0; 440 * 200];
            let cell_w = fonts.cell_width() as i32;
            let cell_h = fonts.cell_height() as i32;
            paint_tab_context_menu(
                &mut fonts,
                &mut glyphs,
                snap,
                &mut buffer,
                440,
                200,
                (menu.x, menu.hovered_item),
                cell_w,
                cell_h,
                20,
            );
            buffer
        };
        let normal = paint(&snap);
        snap.screen_reverse = true;
        assert_eq!(paint(&snap), normal);
    }

    #[test]
    fn short_tab_menu_paints_each_label_within_its_action_row() {
        let snap = test_snapshot(40, 12, &[0]);
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut glyphs = GlyphCache::new();
        let menu = TabContextMenu {
            tab_id: renderer41::TabId(1),
            x: 24.0,
            hovered_item: None,
        };
        let cell_w = fonts.cell_width() as i32;
        let cell_h = fonts.cell_height() as i32;
        let (width, height) = (440, 36);
        let mut buffer = vec![0; width * height];
        paint_tab_context_menu(
            &mut fonts,
            &mut glyphs,
            &snap,
            &mut buffer,
            width,
            height,
            (menu.x, menu.hovered_item),
            cell_w,
            cell_h,
            20,
        );

        let layout = TabMenuLayout::new(
            menu.x,
            (cell_w as f32, cell_h as f32),
            20.0,
            (width as f32, height as f32),
        );
        let style = CardStyle::new(&snap.palette, cell_h as f32);
        let surface = raster::pack_rgb(style.surface);
        for (_, (x, y, _, row_h)) in layout.item_rows() {
            // Sample inside the card and across the first word of the label.
            let left = x as usize + cell_w as usize;
            let right = left + 5 * cell_w as usize;
            let painted = (y as usize + 1..(y + row_h) as usize - 1).any(|py| {
                buffer[py * width + left..py * width + right]
                    .iter()
                    .any(|&pixel| pixel != surface)
            });
            assert!(painted, "missing menu label at y={y}");
        }
    }

    #[test]
    fn preedit_and_candidate_anchor_use_the_wide_cursor_column() {
        let mut snap = test_snapshot(8, 1, &[0]);
        snap.input_caret = Some((0, 2));
        Arc::make_mut(&mut snap.rows[0]).line_attr = terminal41::LineAttr::DoubleWidth;
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let layout = FrameLayout::new(&fonts, 0, false, 16);
        let anchor = renderer41::ime_cursor_rect(&fonts, 0, false, 16, (0, 2), &snap);
        let preedit = renderer41::overlay::preedit(
            &snap,
            &renderer41::PreeditState {
                text: "abc".into(),
                cursor: None,
                field: renderer41::PreeditField::Terminal,
            },
            &layout,
            &mut fonts,
        );
        assert_eq!(anchor, (32.0, 0.0, 16.0, 16.0));
        assert_eq!(
            renderer41::overlay::ime_anchor(&snap, &layout, None, &mut fonts),
            Some(anchor)
        );
        assert_eq!(
            (preedit.labels[0].x, preedit.labels[0].y),
            (anchor.0, anchor.1)
        );
    }

    #[test]
    fn last_column_wide_preedit_is_painted_beside_the_candidate_anchor() {
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.input_caret = Some((0, 3));
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let layout = FrameLayout::new(&fonts, 0, false, 16);
        let state = renderer41::PreeditState {
            text: "界".into(),
            cursor: Some((3, 3)),
            field: renderer41::PreeditField::Terminal,
        };
        let mut cache = GlyphCache::new();
        let mut pixels = [0; 32 * 16];
        let mut painter = OverlayPainter::new(&mut fonts, &mut cache, &mut pixels, (32, 16));
        let anchor = paint_test_overlay_scene(
            &mut painter,
            &snap,
            &layout,
            FrameChrome::default(),
            &Overlays {
                preedit: Some(state),
                ..Default::default()
            },
        );
        assert_eq!(anchor, Some((31.0, 0.0, 1.0, 16.0)));
        assert_eq!(pixels[15 * 32 + 15], 0);
        assert_eq!(pixels[15 * 32 + 16], pack_rgb(Srgb::new(180, 180, 220)));
        assert_eq!(pixels[2 * 32 + 31], pack_rgb(Srgb::new(180, 180, 220)));
    }

    #[test]
    fn pinned_prompt_clips_image_paint_and_hit_testing_to_the_rows_below() {
        let mut term = terminal41::test_support::TestTerm::new(2, 2, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,c=2,r=2,C=1;/wAA/w==\x1b\\");
        let mut images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        images[0].name = Some("test image".into());
        let mut snap = test_snapshot(2, 2, &[0, 1]);
        let mut fonts = FontSystem::embedded(8.0, 1);
        fonts.set_cell_dimensions(8, 8).unwrap();
        for pinned in [true, false] {
            Arc::make_mut(&mut snap.rows[0]).sticky_prompt = pinned;
            let layout = FrameLayout::for_snapshot(&fonts, 0, false, 16, &snap);
            let clip = layout.terminal_image_clip(&snap, 16.0, 16.0);
            let mut pixels = [0u32; 16 * 16];
            paint_visible_images(&mut pixels, 16, 16, &images, &layout, clip);
            assert_eq!(pixels[0], if pinned { 0 } else { 0xff0000 });
            assert_eq!(pixels[8 * 16], 0xff0000);
            let mut hit = |y| {
                renderer41::overlay::image_tooltip(
                    &images,
                    (4.0, y),
                    &layout,
                    term.palette(),
                    (16.0, 16.0),
                    clip,
                    &mut fonts,
                )
                .is_some()
            };
            assert_eq!(hit(4.0), !pinned);
            assert!(hit(12.0));
        }
    }

    #[test]
    fn stationary_image_paints_its_full_compact_extent_but_not_into_the_next_block() {
        let mut term = terminal41::test_support::TestTerm::new(10, 6, 100, 16, 8);
        let paint = |term: &mut terminal41::test_support::TestTerm| {
            let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
            let snap = output.read();
            let images: Vec<_> = terminal41::view::visible_images(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect();
            let layout = FrameLayout {
                cell_w: 8.0,
                cell_h: 16.0,
                baseline: 0.0,
                gutter_px: 0.0,
                tab_bar_h: 0.0,
                block_y_offset: 16.0 * terminal_block_y_offset_rows(&snap.rows, snap) as f32,
                sticky_prompt_at_top: false,
            };
            let mut pixels = vec![0; 80 * 96];
            let clip = layout.terminal_image_clip(snap, 80.0, 96.0);
            paint_visible_images(&mut pixels, 80, 96, &images, &layout, clip);
            pixels
        };

        term.process(b"old\x1b]133;A\x07>\x1b_Ga=T,f=32,s=1,v=1,r=3,C=1,q=2;/wAA/w==\x1b\\");
        let pixels = paint(&mut term);
        assert_eq!(pixels[47 * 80 + 8], 0);
        assert_eq!(pixels[48 * 80 + 8], 0xff0000);
        assert_eq!(pixels[95 * 80 + 8], 0xff0000);

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=20,C=1,q=2;/wAA/w==\x1b\\\r\x1b]133;A\x07next");
        let pixels = paint(&mut term);
        assert_eq!(pixels[63 * 80 + 8], 0xff0000);
        assert_eq!(pixels[64 * 80 + 8], 0);
        assert_eq!(pixels[95 * 80 + 8], 0);
    }

    #[test]
    fn physical_kitty_rows_use_the_same_fitted_pitch_as_placeholders() {
        let mut term = terminal41::test_support::TestTerm::new(5, 3, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,r=2,C=1;/wAA/w==\x1b\\\x1b[1;2H\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 50.0 / 3.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let physical = &images[0];
        let mut placeholder = physical.clone();
        placeholder.clip_cell = Some((0, 0));
        assert_eq!(layout.image_rect(physical), layout.image_rect(&placeholder));
        assert!((layout.image_rect(physical).3 - 2.0 * layout.cell_h).abs() < 0.001);
        assert_eq!(layout.image_rect(&images[1]).3, 1.0);
    }

    #[test]
    fn software_redraw_deadlines_are_calculated_from_when_the_frame_was_sampled() {
        let started = Instant::now();
        let sampled = started + Duration::from_millis(499);
        let presented = started + Duration::from_millis(501);
        let mut snap = test_snapshot(4, 3, &[0]);
        snap.cursor = Some((0, 0));
        snap.cursor_style.blink = true;
        let frame = build_startup_frame(&snap, &[], 0, sampled.duration_since(started));
        assert!(terminal_cursor(frame.snap, None, frame.cursor_blink_off).is_some());
        let deadline =
            next_startup_redraw_deadline(&frame, &snap.rows, &mut [None], started, sampled)
                .unwrap();
        assert_eq!(deadline, started + Duration::from_millis(500));
        assert!(deadline < presented);
    }

    #[test]
    fn software_redraw_deadlines_follow_cached_rows_and_dec_policy() {
        let started = Instant::now();
        let mut cache = TerminalFrameCache::default();
        let mut deadline = |snap: &TermSnapshot| {
            let frame = cache.prepare_frame(&test_frame(snap, &[], started), started);
            next_startup_redraw_deadline(
                &frame,
                cache.rows.rows(),
                &mut cache.row_blinks,
                started,
                started,
            )
        };
        let mut snap = test_snapshot(4, 3, &[0, 2]);
        snap.cursor = None;
        let policy = snap.dec_color.lookup_table;
        let top = Arc::make_mut(&mut snap.rows[0]);
        top.sticky_prompt = true;
        top.attrs[3] = CellAttrs::BLINK;
        let slow = Some(started + TEXT_BLINK_HALF_PERIOD);
        let rapid = Some(started + RAPID_TEXT_BLINK_HALF_PERIOD);
        assert_eq!(deadline(&snap), slow);
        assert_eq!(deadline(&snap), slow);
        std::sync::Arc::make_mut(&mut snap.dec_color).lookup_table =
            terminal41::DecColorLookupTable::Alternate;
        assert_eq!(deadline(&snap), None);
        let bottom = Arc::make_mut(&mut snap.rows[1]);
        bottom.generation += 1;
        bottom.attrs[0] = CellAttrs::RAPID_BLINK;
        assert_eq!(deadline(&snap), None);
        std::sync::Arc::make_mut(&mut snap.dec_color).lookup_table = policy;
        assert_eq!(deadline(&snap), rapid);
        snap.rows.pop();
        assert_eq!(deadline(&snap), slow);
        Arc::make_mut(&mut snap.rows[0]).attrs[3] = CellAttrs::RAPID_BLINK;
        assert_eq!(deadline(&snap), rapid);
        snap.viewport_cols = 3;
        assert_eq!(deadline(&snap), None);
    }

    #[test]
    fn software_redraw_deadline_ignores_blinking_cells_hidden_by_double_width() {
        let mut term = terminal41::test_support::TestTerm::new(4, 2, 10, 16, 8);
        // A rectangle fill can write past the two visible columns of a
        // double-width row.
        term.process(b"\x1b[?25l\x1b#6\x1b[6m\x1b[88;1;3;1;3$x");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let started = Instant::now();
        let elapsed = Duration::from_millis(240);
        let sampled = started + elapsed;
        let mut cache = TerminalFrameCache::default();
        let mut deadline = |snap: &TermSnapshot| {
            let frame = cache.prepare_frame(&test_frame(snap, &[], sampled), started);
            next_startup_redraw_deadline(
                &frame,
                cache.rows.rows(),
                &mut cache.row_blinks,
                started,
                sampled,
            )
        };

        let snap = output.read();
        assert_eq!(snap.rows[0].line_attr, terminal41::LineAttr::DoubleWidth);
        assert_eq!(snap.rows[0].cells[2], "X");
        assert!(snap.rows[0].attrs[2].contains(CellAttrs::RAPID_BLINK));
        assert_eq!(deadline(snap), None);

        term.process(b"\x1b[25;5m\x1b[88;1;1;1;1$x");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            deadline(output.read()),
            Some(started + TEXT_BLINK_HALF_PERIOD)
        );

        term.process(b"\x1b[25;6m\x1b[88;1;2;1;2$x");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        assert_eq!(
            deadline(output.read()),
            Some(started + RAPID_TEXT_BLINK_HALF_PERIOD)
        );
    }

    #[test]
    fn find_keeps_the_query_suffix_and_caret_visible_when_text_is_wide() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for (cols, query, expected, caret) in [
            (12, "abcdefg", "Find: cdefg", 11),
            (12, "abcdef\u{754c}", "Find: def\u{754c}", 11),
            (12, "abcdef", "Find: bcdef", 11),
            (5, "abcdef\u{754c}", "ef\u{754c}", 4),
        ] {
            let mut snap = test_snapshot(cols, 2, &[0, 1]);
            snap.search = Some(terminal41::SearchSnapshot {
                query: query.to_owned(),
                mode: terminal41::SearchMode::Literal,
                results: terminal41::SearchResults::Matches {
                    active_idx: 0,
                    count: 1,
                    truncated: false,
                },
            });
            let overlay = renderer41::overlay::search_bar(
                &snap,
                &layout,
                cols as f32 * layout.cell_w,
                None,
                &mut fonts,
            );
            assert_eq!(overlay.labels[0].cells.concat(), expected);
            assert_eq!(overlay.rects[1].rect.0, caret as f32 * layout.cell_w);
        }
    }

    #[test]
    fn kitty_animation_paints_selected_pixels_and_stops_redraws_after_playback() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b_Ga=T,i=7,s=1,v=1,C=1;/wAA/w==\x1b\\",
                "\x1b_Ga=f,i=7,s=1,v=1,z=1000;AAD//w==\x1b\\",
                "\x1b_Ga=a,i=7,r=1,z=1000,s=3,v=2\x1b\\",
            )
            .as_bytes(),
        );
        let now = Instant::now();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        for (time, expected, animating) in [
            (now, 0xff0000, true),
            (now + Duration::from_secs(3), 0x0000ff, false),
        ] {
            let images: Vec<_> = terminal41::view::visible_images(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                term.kitty_images(),
                term.palette(),
                time,
            )
            .collect();
            let snap = test_snapshot(80, 24, &[]);
            let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
            let mut buffer = [0u32; 1];
            let clip = layout.terminal_image_clip(frame.snap, 1.0, 1.0);
            paint_visible_images(&mut buffer, 1, 1, frame.visible_images, &layout, clip);
            assert_eq!(buffer[0], expected);
            assert_eq!(
                next_startup_redraw_deadline(&frame, &snap.rows, &mut [], now, now).is_some(),
                animating
            );
        }
    }

    #[test]
    fn kitty_placeholder_draws_only_its_piece_inside_its_cell() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b_Ga=T,i=42,f=32,s=2,v=1,U=1,c=4,r=1;/wAA/wAA//8=\x1b\\",
                "\x1b[38;5;42m\u{10EEEE}\u{0305}\u{030E}\x1b[39m",
            )
            .as_bytes(),
        );
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        let mut buffer = [0u32; 16 * 32];
        let clip = layout.terminal_image_clip(&test_snapshot(2, 2, &[]), 16.0, 32.0);
        paint_visible_images(&mut buffer, 16, 32, &images, &layout, clip);
        assert_eq!(buffer[7], 0x0800f7);
        assert_eq!(buffer[8], 0);
        assert_eq!(buffer[16 * 16], 0);
    }

    #[test]
    fn deep_kitty_images_change_blending_only_within_their_clipped_coverage() {
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 8, 8);
        term.process(
            b"\x1b]11;#ff0000\x07\
              \x1b]21;transparent_background_color1=blue@0.5\x07\
              \x1b_Ga=T,i=42,f=32,s=1,v=1,c=1,r=1,C=1,z=-1073741825;AP8A/w==\x1b\\\
              \x1b[H\x1b[48;2;0;0;255m ",
        );
        let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = snapshots.output_buffer().as_ref().clone();
        snap.cursor = None;
        let image = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .next()
        .expect("deep Kitty image");
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 8).unwrap();
        for (screen_col, x_offset, y_offset, image_height) in
            [(0, 0, 0, 8), (1, 0, 0, 8), (0, 4, 2, 4), (2, 0, 0, 8)]
        {
            let mut image = image.clone();
            image.screen_col = screen_col;
            image.cell_fit = None;
            image.cell_x_offset = x_offset;
            image.cell_y_offset = y_offset;
            image.display_width = 8;
            image.display_height = image_height;
            let images = [image.clone(), image];
            let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
            let mut pixels = [0; 16 * 8];
            paint_frame(
                &mut pixels,
                (16, 8),
                &mut fonts,
                &mut GlyphCache::new(),
                &mut TerminalPaintCache::default(),
                &snap.rows,
                frame,
                TerminalFrameMode::Live,
                Instant::now(),
                false,
                None,
                &mut None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            let left = screen_col as usize * 8 + x_offset as usize;
            let top = y_offset as usize;
            for (y, scanline) in pixels.as_chunks::<16>().0.iter().enumerate() {
                for (x, &pixel) in scanline.iter().enumerate() {
                    let covered = (left..left + 8).contains(&x)
                        && (top..top + image_height as usize).contains(&y);
                    let expected = match (x < 8, covered) {
                        (true, true) => 0x007f80,
                        (true, false) => 0x000080,
                        (false, true) => 0x00ff00,
                        (false, false) => 0xff0000,
                    };
                    assert_eq!(
                        pixel, expected,
                        "image at ({left}, {top}), pixel ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn images_layer_around_explicit_backgrounds_and_text() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(4, 1, &[0]);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.bg[1..].fill(Srgb::new(0, 0, 255));
        row.bg_source[1..].fill(terminal41::ColorSource::Direct);
        row.cells[2..].fill("H".into());
        let image = |z_index, screen_col: u32, display_width, pixel: [u8; 4]| VisibleImage {
            name: None,
            source_rect: None,
            image: image41::DecodedImage::single_frame(1, 1, pixel.to_vec()),
            id: u64::from(screen_col),
            placement_order: u64::from(screen_col),
            kitty_image_id: Some(screen_col + 1),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: screen_col as i32,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width,
            display_height: 16,
            frame_index: 0,
            next_frame_in: None,
            z_index,
        };
        let images = vec![
            image(1, 3, 8, [255, 0, 255, 128]),
            image(-1_073_741_824, 2, 16, [0, 255, 0, 255]),
            image(-1_073_741_825, 0, 32, [255, 0, 0, 255]),
            image(0, 3, 8, [0, 255, 0, 255]),
        ];
        let frame = build_startup_frame(&snap, &images, 0, Duration::ZERO);
        let mut pixels = [0; 32 * 16];
        paint_frame(
            &mut pixels,
            (32, 16),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            frame,
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );

        let mut middle_cell = Vec::new();
        for row in pixels.as_chunks::<32>().0 {
            assert_eq!(row[..8], [0xff0000; 8]);
            assert_eq!(row[8..16], [0x0000ff; 8]);
            middle_cell.extend_from_slice(&row[16..24]);
            assert_eq!(row[24..], [0x807f80; 8]);
        }
        assert!(middle_cell.contains(&0x00ff00));
        assert!(middle_cell.iter().any(|&pixel| pixel != 0x00ff00));
    }

    #[test]
    fn cursor_blink_reuses_filtered_image_pixels_and_blends_over_the_new_cursor() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(1, 1, &[0]);
        snap.cursor = Some((0, 0));
        snap.cursor_style.blink = true;
        snap.cursor_style.shape = config41::CursorShape::Block;
        let image = VisibleImage {
            name: None,
            source_rect: None,
            image: image41::DecodedImage::single_frame(
                32,
                1,
                [255, 0, 0, 255, 0, 255, 0, 0].repeat(16),
            ),
            id: 1,
            placement_order: 1,
            kitty_image_id: Some(1),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: 0,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width: 8,
            display_height: 16,
            frame_index: 0,
            next_frame_in: None,
            z_index: 1,
        };
        let started = Instant::now();
        let mut glyphs = GlyphCache::new();
        let mut render = |terminal: &mut TerminalFrameCache, elapsed| {
            let frame = terminal.prepare_frame(
                &test_frame(&snap, std::slice::from_ref(&image), started + elapsed),
                started,
            );
            let mut pixels = [0; 8 * 16];
            paint_frame(
                &mut pixels,
                (8, 16),
                &mut fonts,
                &mut glyphs,
                &mut terminal.paint,
                terminal.rows.rows(),
                frame,
                TerminalFrameMode::Live,
                started,
                false,
                None,
                &mut None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            pixels
        };
        let mut terminal = TerminalFrameCache::default();
        let cursor_on = render(&mut terminal, Duration::ZERO);
        images::MIXED_SOURCE_READS.with(|reads| reads.set(0));
        let blink = renderer41::frame_state::CURSOR_BLINK_HALF_PERIOD;
        let cached_cursor_off = render(&mut terminal, blink);
        assert_eq!(images::MIXED_SOURCE_READS.with(|reads| reads.get()), 0);
        let fresh_cursor_off = render(&mut TerminalFrameCache::default(), blink);
        assert!(images::MIXED_SOURCE_READS.with(|reads| reads.get()) > 0);
        assert_eq!(cached_cursor_off, fresh_cursor_off);
        assert_ne!(cursor_on, fresh_cursor_off);
    }

    #[test]
    fn hidden_working_tabs_do_not_schedule_spark_redraws() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(12, 2, &[0, 1]);
        snap.cursor = None;
        let activity = terminal41::TabActivity {
            state: terminal41::ActivityState::Working,
            progress: None,
            detail: None,
        };
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: "Build",
            active: true,
            activity: Some(&activity),
            drag_left: None,
        })];
        let mut glyph_cache = GlyphCache::new();
        let app_started = Instant::now();
        for (width, height, expect_redraw) in [
            (96, 56, false),
            (97, 56, true),
            (97, 4, false),
            (96, 56, false),
        ] {
            let size = (width, height);
            let mut pixels = vec![0; (size.0 * size.1) as usize];
            let frame = paint_frame(
                &mut pixels,
                size,
                &mut fonts,
                &mut glyph_cache,
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(&snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                app_started,
                false,
                None,
                &mut None,
                &Overlays::default().resolve(),
                StartupChrome {
                    frame: FrameChrome {
                        tabs: &tabs,
                        ..FrameChrome::default()
                    },
                    ..StartupChrome::default()
                },
            );
            assert_eq!(
                frame.next_redraw.is_some(),
                expect_redraw,
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn cell_graphics_keep_their_nominal_height_when_the_surface_clips_the_row() {
        const WIDTH: usize = 16;
        let mut term = terminal41::test_support::TestTerm::new(2, 1, 0, 16, 8);
        term.process("\x1b[?25l\x1b[38;2;255;0;0;48;2;0;0;255m\u{2584}\u{2580}".as_bytes());
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.output_buffer();
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut glyph_cache = GlyphCache::new();

        for height in [16, 8] {
            let mut pixels = vec![0; WIDTH * height];
            paint_frame(
                &mut pixels,
                (WIDTH as u32, height as u32),
                &mut fonts,
                &mut glyph_cache,
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                Instant::now(),
                false,
                None,
                &mut None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );

            for (y, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
                let (lower_block, upper_block) = if y < 8 {
                    (0x0000ff, 0xff0000)
                } else {
                    (0xff0000, 0x0000ff)
                };
                assert_eq!(scanline[..8], [lower_block; 8], "height {height}, y {y}");
                assert_eq!(scanline[8..], [upper_block; 8], "height {height}, y {y}");
            }
        }
    }

    #[test]
    fn fractional_row_backgrounds_cover_the_terminal_and_gutter() {
        const WIDTH: usize = 80;
        const HEIGHT: usize = 881;
        const TAB_HEIGHT: usize = 30;
        const ROWS: u32 = 42;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 20).unwrap();
        let mut snap = test_snapshot(8, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        let background = Srgb::new(255, 0, 0);
        for row in &mut snap.rows {
            let row = Arc::make_mut(row);
            row.bg.fill(background);
            row.bg_source.fill(terminal41::ColorSource::Direct);
        }

        let mut pixels = vec![0; WIDTH * HEIGHT];
        paint_frame(
            &mut pixels,
            (WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome {
                frame: FrameChrome {
                    tabs: &[TabBarEntry::DropSlot],
                    ..FrameChrome::default()
                },
                ..StartupChrome::default()
            },
        );

        let expected = pack_rgb(background);
        for (y, scanline) in pixels
            .as_chunks::<WIDTH>()
            .0
            .iter()
            .enumerate()
            .skip(TAB_HEIGHT)
        {
            assert_eq!(scanline, &[expected; WIDTH], "scanline {y}");
        }
    }

    #[test]
    fn alternate_screen_reverse_video_starts_at_the_window_edge() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(8, 2, &[0, 1]);
        snap.on_alt_screen = true;
        snap.cursor = None;
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.fg_source[0] = terminal41::ColorSource::Direct;
        let blocks = Arc::make_mut(&mut snap.rows[1]);
        blocks.cells.fill("\u{2588}".into());
        blocks.fg.fill(Srgb::new(0, 255, 0));
        blocks.fg_source.fill(terminal41::ColorSource::Direct);

        // Eight columns share the 12 gutter pixels, giving a pitch of 9.5.
        let mut pixels = vec![0; 76 * 32];
        paint_frame(
            &mut pixels,
            (76, 32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        for line in pixels[..76 * 16].as_chunks::<76>().0 {
            assert_eq!(line[..9], [0xff0000; 9]);
            assert_eq!(line[9..], [0; 67]);
        }
        assert!(pixels[76 * 16..].iter().all(|&pixel| pixel == 0x00ff00));
    }

    #[test]
    fn fractional_row_cell_graphics_and_gutter_use_pixel_center_coverage() {
        const WIDTH: usize = 28;
        const HEIGHT: usize = 396;
        const ROWS: u32 = 24;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(2, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
        let row = Arc::make_mut(&mut snap.rows[1]);
        row.prompt_start = true;
        row.exit_status = Some(0);
        row.cells[0] = "\u{2580}".into();
        row.cells[1] = "\u{2584}".into();
        row.fg.fill(Srgb::new(255, 0, 0));
        row.fg_source.fill(terminal41::ColorSource::Direct);

        let mut pixels = vec![0; WIDTH * HEIGHT];
        let painted = paint_frame(
            &mut pixels,
            (WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        assert_eq!(painted.gutter_px, 12.0);
        for (y, scanline) in pixels.as_chunks::<WIDTH>().0.iter().enumerate() {
            let upper_block = if (16..24).contains(&y) { 0xff0000 } else { 0 };
            let lower_block = if (24..33).contains(&y) { 0xff0000 } else { 0 };
            assert_eq!(scanline[12..20], [upper_block; 8], "upper block at {y}");
            assert_eq!(scanline[20..28], [lower_block; 8], "lower block at {y}");
        }
        let scanline = &pixels[20 * WIDTH..21 * WIDTH];
        assert_eq!(
            scanline[..12],
            [
                0, 0, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878, 0x50c878,
                0x50c878, 0, 0
            ],
        );
    }

    #[test]
    fn italic_and_osc66_cell_graphics_tile_at_fractional_pitch() {
        const WIDTH: usize = 140;
        const HEIGHT: usize = 134; // 8 rows at 16.75 pixels.

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut term = terminal41::test_support::TestTerm::new(16, 8, 0, 16, 8);
        term.process(
            concat!(
                "\x1b[?25l\x1b[38;2;255;255;255m \u{2588} \u{2500}\u{2500}   ",
                "\x1b[3m \u{2588} \u{2500}\u{2500}\x1b[23m",
                "\x1b[2;1H\x1b]66;w=2:s=4;\u{2588}\u{2588}\x07",
                "\x1b]66;w=1:s=4;\u{2588}\x07",
                "\x1b]66;w=1:s=4:n=1:d=2:h=1:v=1;\u{2588}\x07",
                "\x1b[8;1H ", // Keep the viewport from bottom-aligning sparse rows.
            )
            .as_bytes(),
        );
        let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = snapshots.read().as_ref().clone();
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);

        let mut pixels = vec![0; WIDTH * HEIGHT];
        let painted = paint_frame(
            &mut pixels,
            (WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            true,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome::default(),
        );
        assert_eq!(painted.gutter_px, 12.0);
        let scanlines = pixels.as_chunks::<WIDTH>().0;
        assert!(
            scanlines[..17]
                .iter()
                .any(|line| line[36..52] == [0xffffff; 16])
        );
        for (y, line) in scanlines.iter().enumerate() {
            if y < 17 {
                assert_eq!(line[20..28], [0xffffff; 8], "full block at {y}");
                assert_eq!(line[12..76], line[76..140], "italic graphics at {y}");
            } else {
                let full = if y < 84 { 0xffffff } else { 0 };
                let aligned = if (50..84).contains(&y) { 0xffffff } else { 0 };
                assert_eq!(line[12..108], [full; 96], "adjoining blocks at {y}");
                assert_eq!(line[108..124], [0; 16], "alignment padding at {y}");
                assert_eq!(line[124..140], [aligned; 16], "aligned block at {y}");
            }
        }
    }

    #[test]
    fn full_block_glyphs_cover_every_scanline_at_fractional_row_pitch() {
        const WIDTH: usize = 16;
        const HEIGHT: usize = 610;
        const TAB_HEIGHT: usize = 24;
        const ROWS: u32 = 36;

        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let mut snap = test_snapshot(2, ROWS, &(0..ROWS).collect::<Vec<_>>());
        snap.cursor = None;
        for row in &mut snap.rows {
            let row = Arc::make_mut(row);
            row.cells.fill("\u{2588}".into());
            row.fg.fill(Srgb::new(255, 0, 0));
            row.fg_source.fill(terminal41::ColorSource::Direct);
        }

        let mut pixels = vec![0; WIDTH * HEIGHT];
        paint_frame(
            &mut pixels,
            (WIDTH as u32, HEIGHT as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            build_startup_frame(&snap, &[], 0, Duration::ZERO),
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            &mut None,
            &Overlays::default().resolve(),
            StartupChrome {
                frame: FrameChrome {
                    tabs: &[TabBarEntry::DropSlot],
                    ..FrameChrome::default()
                },
                ..StartupChrome::default()
            },
        );

        for (y, scanline) in pixels
            .as_chunks::<WIDTH>()
            .0
            .iter()
            .enumerate()
            .skip(TAB_HEIGHT)
        {
            assert_eq!(scanline, &[0xff0000; WIDTH], "scanline {y}");
        }
    }

    #[test]
    fn find_paints_below_the_last_match_and_status_row() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        fonts.set_cell_dimensions(8, 16).unwrap();
        let (width, height) = (80, 50);
        let mut snap = test_snapshot(10, 2, &[0, 1, 2]);
        snap.total_rows = 3;
        snap.status_line_row = Some(2);
        snap.search_active = true;
        snap.search = Some(terminal41::SearchSnapshot {
            query: "z".into(),
            mode: terminal41::SearchMode::Literal,
            results: terminal41::SearchResults::Matches {
                active_idx: 0,
                count: 1,
                truncated: false,
            },
        });
        snap.cursor = None;
        let last_row = Arc::make_mut(&mut snap.rows[1]);
        last_row.cells[0] = "z".into();
        last_row.matched = vec![true];
        last_row.active_match = vec![true];
        last_row.fg[0] = Srgb::new(200, 200, 200);
        last_row.bg[0] = Srgb::new(0, 0, 0);
        last_row.fg_source[0] = terminal41::ColorSource::Direct;
        last_row.bg_source[0] = terminal41::ColorSource::Direct;
        let status_fg = snap.palette.status_line_fg();
        let overlays = Overlays {
            preedit: Some(renderer41::PreeditState {
                text: "あ".into(),
                cursor: Some((0, 0)),
                field: renderer41::PreeditField::Find,
            }),
            ..Default::default()
        };
        let frame = build_startup_frame(&snap, &[], 0, Duration::ZERO);
        let mut pixels = vec![0; width * height];
        paint_frame(
            &mut pixels,
            (width as u32, height as u32),
            &mut fonts,
            &mut GlyphCache::new(),
            &mut TerminalPaintCache::default(),
            &snap.rows,
            frame,
            TerminalFrameMode::Live,
            Instant::now(),
            false,
            None,
            &mut None,
            &overlays.resolve(),
            StartupChrome::default(),
        );

        assert_eq!(pixels[20 * width], 0x646464);
        assert_eq!(pixels[36 * width], pack_rgb(status_fg));
        assert_eq!(
            pixels[42 * width + width - 1],
            pack_rgb(Srgb::new(24, 24, 32))
        );
        assert!(
            pixels[49 * width + 7 * 8..49 * width + 9 * 8]
                .contains(&pack_rgb(Srgb::new(180, 180, 220)))
        );
    }

    #[test]
    fn large_status_line_marker_stays_in_its_gutter_and_reverses_with_the_border() {
        let mut fonts = FontSystem::embedded(48.0, 1);
        let gutter = compute_gutter_width(fonts.cell_width()) as usize;
        assert_eq!(gutter, 12);
        let glyph = status_line_marker_glyph(&mut fonts).unwrap();
        let raster = GlyphRasterRequest::unscaled(&glyph, [255; 3]).rasterize(&fonts);
        assert!(raster.width as usize > gutter);

        let width = gutter + 4 * fonts.cell_width() as usize;
        let cell_h = fonts.cell_height() as usize;
        let height = 2 * cell_h;
        let mut snap = test_snapshot(4, 1, &[0]);
        snap.total_rows = 2;
        snap.status_line_row = Some(1);
        snap.cursor = None;
        let fg = Srgb::new(240, 240, 240);
        let bg = Srgb::new(32, 32, 32);
        std::sync::Arc::make_mut(&mut snap.palette).status_line_fg_override = Some(fg);
        std::sync::Arc::make_mut(&mut snap.palette).status_line_bg_override = Some(bg);
        snap.rows
            .push(renderer41::paint::local_status_line_row("", 4, 1, 2, &snap.palette).into());

        for (reverse, border, backing) in [(false, fg, bg), (true, bg, fg)] {
            snap.screen_reverse = reverse;
            let mut pixels = vec![0; width * height];
            paint_frame(
                &mut pixels,
                (width as u32, height as u32),
                &mut fonts,
                &mut GlyphCache::new(),
                &mut TerminalPaintCache::default(),
                &snap.rows,
                build_startup_frame(&snap, &[], 0, Duration::ZERO),
                TerminalFrameMode::Live,
                Instant::now(),
                true,
                None,
                &mut None,
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );

            let border_px = renderer41::layout::status_border_thickness(cell_h as f32) as usize;
            assert_eq!(pixels[cell_h * width + gutter], pack_rgb(border));
            let inside = &pixels[(cell_h + border_px) * width..(height - border_px) * width];
            assert!(inside.chunks_exact(width).any(|row| {
                row[border_px..gutter]
                    .iter()
                    .any(|&pixel| pixel != pack_rgb(backing))
            }));
            assert!(inside.chunks_exact(width).all(|row| {
                row[gutter..width - border_px]
                    .iter()
                    .all(|&pixel| pixel == pack_rgb(backing))
            }));
        }
    }

    #[test]
    fn status_line_cache_padding_does_not_move_prompt_to_top() {
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 4, &[0, 4]);
        snap.total_rows = 5;
        snap.status_line_row = Some(4);
        snap.cursor = Some((0, 0));
        let now = Instant::now();
        let frame = cache.prepare_frame(&test_frame(&snap, &[], now), now);

        assert!(std::ptr::eq(frame.snap, &snap));
        assert_eq!(frame.snap.rows.len(), 2);
        assert_eq!(cache.rows.rows().len(), 5);
        assert_eq!(frame.block_y_offset_rows, 3);
    }

    #[test]
    fn repainting_the_same_resize_snapshot_keeps_cached_blank_rows() {
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 4, &[0, 4]);
        snap.total_rows = 5;
        snap.status_line_row = Some(4);
        snap.reset_generation = 1;
        let now = Instant::now();
        let frame = test_frame(&snap, &[], now);
        cache.prepare_frame(&frame, now);
        let first = cache.rows.rows()[2].clone();
        cache.prepare_frame(&frame, now);
        assert!(Arc::ptr_eq(&first, &cache.rows.rows()[2]));
    }

    #[test]
    fn software_frames_reuse_highlighted_rows_until_selection_clears() {
        use terminal41::selection::CapturedSelection;
        use terminal41::selection::SelectionExtend;
        use terminal41::selection::SelectionMode;
        use terminal41::test_support::TestTerm;

        let now = Instant::now();
        let mut term = TestTerm::new(8, 3, 0, 16, 8);
        term.process(b"selected\r\nother");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read().clone();
        let capture = CapturedSelection::start(snap.clone(), 0, 0, SelectionMode::Char).unwrap();
        let selection = Arc::new(
            capture
                .extend(snap.clone(), 0, 2, SelectionExtend::Drag)
                .unwrap(),
        );
        let mut cache = TerminalFrameCache::default();
        let mut prepare = |selection| {
            cache.prepare_frame(
                &TerminalFrame {
                    selection,
                    ..test_frame(&snap, &[], now)
                },
                now,
            );
            cache.rows.rows().to_vec()
        };
        let selected = prepare(Some(&selection));
        let unchanged = prepare(Some(&selection));
        assert_eq!(&selected[0].selected[..4], &[true, true, true, false]);
        assert!(Arc::ptr_eq(&selected[0], &unchanged[0]));
        let cleared = prepare(None);
        assert!(Arc::ptr_eq(&cleared[0], &snap.rows[0]));
        assert!(Arc::ptr_eq(&cleared[1], &selected[1]));
    }

    #[test]
    fn borrowed_frame_paints_captured_selection_without_changing_snapshot() {
        use terminal41::selection::CapturedSelection;
        use terminal41::selection::SelectionExtend;
        use terminal41::selection::SelectionMode;

        let now = Instant::now();
        let fonts = FontSystem::embedded(16.0, 1);
        let size = (8 * fonts.cell_width(), 3 * fonts.cell_height());
        let mut term = terminal41::test_support::TestTerm::new(
            8,
            3,
            0,
            fonts.cell_height(),
            fonts.cell_width(),
        );
        term.process(b"\x1b[?25lselect\r\nother");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read().clone();
        let capture = CapturedSelection::start(snap.clone(), 0, 0, SelectionMode::Char).unwrap();
        let selection = Arc::new(
            capture
                .extend(snap.clone(), 0, 2, SelectionExtend::Drag)
                .unwrap(),
        );
        let mut painter = Painter::terminal(fonts, now);
        let mut draw = |selection| {
            let mut pixels = vec![0; (size.0 * size.1) as usize];
            painter.draw(
                &mut pixels,
                size,
                TerminalFrame {
                    selection,
                    ..test_frame(&snap, &[], now)
                },
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            pixels
        };
        let before = draw(None);
        assert_ne!(draw(Some(&selection)), before);
        assert_eq!(draw(None), before);
        assert!(snap.rows[0].selected.iter().all(|selected| !selected));
    }

    #[test]
    fn painting_uses_the_host_scene_even_when_its_rows_have_the_same_generation() {
        let started = Instant::now();
        let mut cache = TerminalFrameCache::default();
        let mut snap = test_snapshot(10, 3, &[0, 1, 2]);
        snap.input_caret = Some((1, 0));
        snap.cursor = snap.input_caret;
        Arc::make_mut(&mut snap.rows[1]).cells[0] = SmolStr::new_inline("A");
        let first = cache.prepare_frame(&test_frame(&snap, &[], started), started);
        assert_eq!(cache.rows.rows()[1].cells[0], "A");

        let mut held = snap.clone();
        Arc::make_mut(&mut held.rows[1]).cells[0] = SmolStr::new_inline("B");
        let frozen = cache.prepare_frame(
            &TerminalFrame {
                mode: TerminalFrameMode::Frozen { refresh_rows: true },
                ..test_frame(&held, &[], started)
            },
            started,
        );
        assert_eq!(cache.rows.rows()[1].cells[0], "B");
        assert_eq!(frozen.snap.input_caret, Some((1, 0)));
        assert_eq!(frozen.blink_off, first.blink_off);

        let mut incoming = held.clone();
        Arc::make_mut(&mut incoming.rows[1]).cells[0] = SmolStr::new_inline("C");
        incoming.input_caret = Some((1, 1));
        let resumed = cache.prepare_frame(
            &test_frame(&incoming, &[], started + TEXT_BLINK_HALF_PERIOD),
            started,
        );
        assert_eq!(cache.rows.rows()[1].cells[0], "C");
        assert_eq!(resumed.snap.input_caret, Some((1, 1)));
        assert_ne!(resumed.blink_off, first.blink_off);

        let mut fonts = FontSystem::embedded(16.0, 1);
        let height = fonts.cell_height() * 3;
        let layout = FrameLayout::new(&fonts, 0, false, height);
        let positions = [&first, &frozen, &resumed].map(|frame| {
            let snap = frame.snap;
            let anchor = renderer41::overlay::ime_anchor(snap, &layout, None, &mut fonts).unwrap();
            let preedit = renderer41::overlay::preedit(
                snap,
                &renderer41::PreeditState {
                    text: "abc".into(),
                    cursor: None,
                    field: renderer41::PreeditField::Terminal,
                },
                &layout,
                &mut fonts,
            );
            assert_eq!(
                (preedit.labels[0].x, preedit.labels[0].y),
                (anchor.0, anchor.1)
            );
            (anchor.0, anchor.1)
        });
        assert_eq!(positions[0], positions[1]);
        assert_eq!(positions[2].0, positions[0].0 + fonts.cell_width() as f32);
    }

    pub(super) fn test_snapshot(
        cols: u32,
        rows: u32,
        row_indices: &[u32],
    ) -> TermSnapshot {
        let mut snap = terminal41::test_support::empty_snapshot(cols, rows);
        snap.rows = row_indices
            .iter()
            .copied()
            .map(|row| test_row(row, cols, &snap.palette).into())
            .collect();
        snap
    }

    fn test_row(
        screen_row: u32,
        cols: u32,
        palette: &ColorPalette,
    ) -> RowSnapshot {
        let mut row = renderer41::row_cache::blank_row(screen_row, cols, palette);
        row.generation = screen_row as u64 + 1;
        row
    }
}
