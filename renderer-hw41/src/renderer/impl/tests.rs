use super::*;

#[test]
fn device_loss_wakes_every_registered_render_host() {
    let failure = Arc::new(DeviceFailure::default());
    let (registered, registrations) = std::sync::mpsc::channel();
    let (woke, wakes) = std::sync::mpsc::channel();
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let failure = failure.clone();
            let registered = registered.clone();
            let woke = woke.clone();
            std::thread::spawn(move || {
                let owner = Arc::new(OnceLock::from(std::thread::current()));
                failure.subscribe(&owner);
                registered.send(()).unwrap();
                while !failure.failed() {
                    std::thread::park();
                }
                woke.send(()).unwrap();
            })
        })
        .collect();
    for _ in 0..threads.len() {
        registrations.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert!(failure.notify());
    for _ in 0..threads.len() {
        wakes.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a Wayland compositor and graphics adapter"]
fn consecutive_frames_refresh_the_deep_image_mask_after_sgr_reset_and_cursor_changes() {
    use renderer41::layout::IMAGE_CELL_BACKGROUND_Z;
    use terminal41::ColorSource;
    use terminal41::test_support::TestTerm;
    use winit::event_loop::EventLoop;
    use winit::platform::wayland::EventLoopBuilderExtWayland;

    let event_loop = EventLoop::builder()
        .with_any_thread(true)
        .with_wayland()
        .build()
        .expect("connect to a running Wayland compositor");
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let window_attributes = Window::default_attributes()
        .with_title("term41 row mask regression")
        .with_transparent(true)
        .with_inner_size(PhysicalSize::new(4 * fonts.cell_width, fonts.cell_height));
    // Wayland obtains the first configure when creating the window.
    #[allow(deprecated)]
    let window = Arc::new(event_loop.create_window(window_attributes).unwrap());
    let prepared = Renderer::prepare(
        event_loop.owned_display_handle(),
        PowerPreference::default(),
        None,
        1.0,
    )
    .expect("prepare Wayland renderer");
    eprintln!(
        "Graphics test adapter backend: {:?}",
        prepared.adapter.get_info().backend
    );
    let start = Instant::now();
    let size = window.inner_size();
    let surface = prepared
        .surface_factory()
        .create(window)
        .expect("create Wayland surface");
    let mut renderer =
        Renderer::from_prepared(prepared, surface, size, 0.5, false, VSync::Off, start)
            .expect("create Wayland renderer");
    let cell_w = fonts.cell_width as f32;
    let deep_image = VisibleImage {
        name: None,
        source_rect: None,
        image: image41::DecodedImage::single_frame(1, 1, vec![255, 0, 0, 255]),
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
        display_width: renderer.surface_config.width,
        display_height: fonts.cell_height,
        frame_index: 0,
        next_frame_in: None,
        z_index: IMAGE_CELL_BACKGROUND_Z - 1,
    };
    let controls = WindowControls {
        image_hover_pointer: None,
        hovered: None,
        maximized: false,
        tab_menu: None,
    };
    let mut term = TestTerm::new(4, 1, 0, fonts.cell_height, fonts.cell_width);
    let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let default_bg = output.read().palette.bg;
    term.process(
        format!(
            "\x1b[?25l\x1b[1 q\x1b[48;2;{};{};{}m ",
            default_bg.red, default_bg.green, default_bg.blue
        )
        .as_bytes(),
    );
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let mut check_frame = |r: &mut Renderer, snap: &TermSnapshot, ms, col: Option<u32>, repaint| {
        let frame = r.acquire_frame().expect("acquire Wayland frame");
        r.render(
            frame,
            &mut fonts,
            TabId(1),
            std::slice::from_ref(&deep_image),
            snap,
            &[],
            SmolStr::default(),
            &controls,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            start + Duration::from_millis(ms),
        );
        let expected = col.map(|col| (col as f32 * cell_w, cell_w));
        let masks = &r.terminal_layer.cell_background_rects[0];
        assert_eq!(masks.len(), usize::from(expected.is_some()), "at {ms} ms");
        if let Some((left, width)) = expected {
            assert!((masks[0].x - left).abs() < 1e-5);
            assert!((masks[0].w - width).abs() < 1e-5);
        }
        assert!(r.uploads.under_image.is_drawable());
        assert_eq!(r.uploads.surface_clear.has_indices, col.is_some());
        assert_eq!(r.uploads.terminal_clear.has_indices, repaint);
    };

    let snap = output.read();
    assert_eq!(snap.rows[0].bg[0], default_bg);
    assert_eq!(snap.rows[0].bg_source[0], ColorSource::Direct);
    check_frame(&mut renderer, snap, 0, Some(0), true);
    check_frame(&mut renderer, snap, 1, Some(0), false);

    term.process(b"\x1b[1;1H\x1b[49m ");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let snap = output.read();
    assert_eq!(snap.rows[0].bg[0], default_bg);
    assert_eq!(snap.rows[0].bg_source[0], ColorSource::Default);
    check_frame(&mut renderer, snap, 2, None, true);
    check_frame(&mut renderer, snap, 3, None, false);

    term.process(b"\x1b[?25h");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    check_frame(&mut renderer, output.read(), 4, Some(1), true);
    term.process(b"\x1b[1;3H");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let snap = output.read();
    check_frame(&mut renderer, snap, 5, Some(2), true);
    check_frame(&mut renderer, snap, 6, Some(2), false);
    check_frame(&mut renderer, snap, 500, None, true);
    check_frame(&mut renderer, snap, 501, None, false);
    check_frame(&mut renderer, snap, 1000, Some(2), true);

    let wallpaper_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
    let playback = image41::background::BackgroundPlayback::open(&wallpaper_path).unwrap();
    let first = image41::background::BackgroundFrame {
        width: 1,
        height: 1,
        pixels: vec![0, 0, 255, 255],
        delay: None,
    };
    renderer
        .commit_background(
            wallpaper_path.clone(),
            0.0,
            playback,
            Arc::new(first),
            || Ok(true),
        )
        .unwrap();
    check_frame(&mut renderer, snap, 1001, Some(2), false);
    for (elapsed_ms, dim, repaint) in [(1002, 0.5, true), (1003, 1.0, false), (1004, 0.0, true)] {
        renderer.set_background(Some(&wallpaper_path), dim);
        assert!(renderer.background_load.is_none());
        check_frame(&mut renderer, snap, elapsed_ms, Some(2), repaint);
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a Wayland compositor and graphics adapter"]
fn open_menus_emit_no_completion_foreground_or_background_geometry() {
    use commands41::CommandEditorCursorStyle;
    use commands41::CommandLineView;
    use renderer41::TabInfo;
    use terminal41::prompt::PromptRef;
    use terminal41::test_support::TestTerm;
    use winit::event_loop::EventLoop;
    use winit::platform::wayland::EventLoopBuilderExtWayland;

    let event_loop = EventLoop::builder()
        .with_any_thread(true)
        .with_wayland()
        .build()
        .unwrap();
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(48 * fonts.cell_width, 14 * fonts.cell_height);
    #[allow(deprecated)]
    let window = event_loop
        .create_window(Window::default_attributes().with_inner_size(size))
        .unwrap();
    let prepared = Renderer::prepare(
        event_loop.owned_display_handle(),
        PowerPreference::default(),
        None,
        1.0,
    )
    .unwrap();
    let size = window.inner_size();
    let surface = prepared.surface_factory().create(Arc::new(window)).unwrap();
    let started = Instant::now();
    let mut renderer =
        Renderer::from_prepared(prepared, surface, size, 1.0, true, VSync::Off, started).unwrap();
    let mut term = TestTerm::new(40, 12, 0, fonts.cell_height, fonts.cell_width);
    term.process(b"\x1b[2;3H");
    let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = snapshots.read();
    let tabs = [TabBarEntry::Tab(TabInfo {
        label: "Shell",
        active: true,
        activity: None,
        drag_left: None,
    })];
    let layout = frame::frame_layout(&renderer, &fonts, &tabs, snap);
    let editor = CommandLineView {
        text: "ec".into(),
        cursor: 2,
        cursor_style: CommandEditorCursorStyle::Beam,
        spans: Vec::new(),
        selection: None,
        completion: Some("ho".into()),
        candidates: vec!["echo".into(), "eclipse".into()],
        candidate_index: 1,
    };
    let gutter = GutterPopup {
        tab_id: TabId(1),
        prompt: PromptRef {
            rendered_row: 0,
            active_abs_row: Some(0),
        },
        anchor_x: 0.0,
        anchor_y: layout.tab_bar_h,
        duration_text: None,
        hovered_item: Some(1),
    };
    let mut build =
        |tab_menu, gutter_popup: Option<&GutterPopup>, editor: Option<&CommandLineView>| {
            let controls = WindowControls {
                image_hover_pointer: None,
                hovered: None,
                maximized: false,
                tab_menu,
            };
            renderer
                .glyph_atlas
                .begin_frame(fonts.font_generation(), &snap.drcs_glyphs);
            let (geometry, _) = frame::build_render_geometry(
                &mut renderer,
                &mut fonts,
                snap,
                &[],
                &tabs,
                "+".into(),
                &controls,
                &[],
                gutter_popup,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                editor,
                &layout,
                false,
                started,
            );
            renderer.glyph_atlas.end_frame();
            geometry
        };
    let foreground = |geometry: &FgGeometry| -> Vec<_> {
        geometry
            .batches
            .iter()
            .flat_map(|batch| batch.vertices.iter().map(|v| (v.pos, v.color)))
            .collect()
    };
    let open = build(None, None, Some(&editor));
    assert!(!open.overlay_bg_vertices.is_empty());
    for fg in [&open.overlay_fg, &open.terminal_overlay_fg] {
        assert!(foreground(fg).iter().any(|([x, y], _)| {
            *x >= layout.gutter_px
                && *x < POPUP_WIDTH_CELLS * layout.cell_w
                && *y >= layout.tab_bar_h
                && *y < layout.tab_bar_h + GUTTER_MENU_ITEMS.len() as f32 * layout.cell_h
        }));
    }
    for (tab_menu, gutter_popup) in [(Some((0.0, Some(1))), None), (None, Some(&gutter))] {
        let menu = build(tab_menu, gutter_popup, None);
        let actual = build(tab_menu, gutter_popup, Some(&editor));
        let menu_fg = if tab_menu.is_some() {
            &actual.overlay_fg
        } else {
            &actual.top_overlay_fg
        };
        assert!(!foreground(menu_fg).is_empty());
        for (actual, expected) in [
            (&actual.overlay_fg, &menu.overlay_fg),
            (&actual.terminal_overlay_fg, &menu.terminal_overlay_fg),
            (&actual.top_overlay_fg, &menu.top_overlay_fg),
        ] {
            assert_eq!(foreground(actual), foreground(expected));
        }
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&actual.overlay_bg_vertices),
            bytemuck::cast_slice::<_, u8>(&menu.overlay_bg_vertices)
        );
    }
    let closed = build(None, None, Some(&editor));
    assert_eq!(foreground(&closed.overlay_fg), foreground(&open.overlay_fg));
    assert_eq!(
        foreground(&closed.terminal_overlay_fg),
        foreground(&open.terminal_overlay_fg)
    );
    assert_eq!(closed.overlay_bg_indices, open.overlay_bg_indices);
}

mod geometry_tests {
    use std::sync::Arc;

    use config41::ColorPalette;
    use config41::CursorStyle;
    use font41::DrcsGeometryClass;
    use font41::attrs::CellAttrs;
    use palette::Srgb;
    use renderer41::layout::command_completion_layout;
    use renderer41::layout::terminal_row_y;
    use renderer41::text::GlyphLayout;
    use terminal41::LineAttr;

    use super::ClipRect;
    use super::FgGeometry;
    use super::FgVertex;
    use super::FrameLayout;
    use super::ImageGeometry;
    use super::ImageQuad;
    use super::PageDrawRange;
    use super::PageGeometryUpload;
    use super::RenderGeometry;
    use super::RowGeometry;
    use super::RowSnapshot;
    use super::TermSnapshot;
    use super::append_gutter_marker;
    use super::clip_image_quad;
    use super::collect_row_glyphs;
    use super::dirty_rect_clear_geometry;
    use super::drcs_geometry_class;
    use super::fg_batch_for_page;
    use super::fitted_ink_origin_y;
    use super::frame::append_block_separator_row;
    use super::frame::cell_background_cutout;
    use super::frame::surface_clear_color;
    use super::glyph_x;
    use super::glyph_y;
    use super::gutter_fill_bg_for_col0;
    use super::gutter_marker_color;
    use super::image_batch_for_page;
    use super::image_render_order;
    use super::image_vertex_z;
    use super::push_terminal_dirty_rect;
    use super::row_hidden_by_sticky_prompt;
    use super::row_suspended_by_terminal_area;
    use super::snapshot_row_y;
    use super::terminal_block_y_offset_rows;
    use super::visible_command_editor;

    fn blank_row(cols: usize) -> RowSnapshot {
        RowSnapshot {
            screen_row: 0,
            generation: 0,
            cells: vec![smol_str::SmolStr::new_inline(" "); cols],
            attrs: vec![CellAttrs::default(); cols],
            fg: vec![Srgb::new(255, 255, 255); cols],
            bg: vec![Srgb::new(0, 0, 0); cols],
            fg_source: vec![terminal41::ColorSource::Default; cols],
            bg_source: vec![terminal41::ColorSource::Default; cols],
            underline_color: vec![None; cols],
            has_link: vec![false; cols],
            line_attr: LineAttr::Normal,
            sized_text: Vec::new(),
            selected: vec![false; cols],
            matched: vec![false; cols],
            active_match: vec![false; cols],
            prompt_start: false,
            exit_status: None,
            block_separator: false,
            sticky_prompt: false,
            selection_row: None,
        }
    }

    fn snapshot(
        cols: u32,
        rows: u32,
    ) -> TermSnapshot {
        let palette = ColorPalette::default();
        TermSnapshot {
            generation: 0,
            rows: (0..rows)
                .map(|row| {
                    let mut snapshot = blank_row(cols as usize);
                    snapshot.screen_row = row;
                    Arc::new(snapshot)
                })
                .collect(),
            total_rows: rows,
            viewport_rows: rows,
            viewport_cols: cols,
            viewport_offset: 0,
            status_line_row: None,
            status_display: terminal41::StatusDisplayKind::None,
            drcs_glyphs: Arc::new(std::collections::HashMap::new()),
            drcs_generation: 0,
            dec_color: terminal41::dec_color_state_from_palette(&palette),
            palette,
            search_active: false,
            search: None,
            cursor: None,
            input_caret: None,
            cursor_style: CursorStyle::default(),
            screen_reverse: false,
            on_alt_screen: false,
            command_editor_hidden: false,
            mouse_tracking: terminal41::MouseTracking::Off,
            synchronized_update_active: false,
            synchronized_scene: None,
            current_title: None,
            activity: None,
            reset_cached_rows: true,
        }
    }

    #[test]
    fn surface_base_uses_the_palette_and_window_opacity() {
        let mut snap = snapshot(4, 1);
        snap.palette.bg = Srgb::new(30, 60, 90);
        snap.palette.fg = Srgb::new(90, 60, 30);

        for (reverse, expected) in [(false, [10, 20, 30, 85]), (true, [30, 20, 10, 85])] {
            snap.screen_reverse = reverse;
            let clear = surface_clear_color(&snap, 85);
            assert_eq!(
                [clear.r, clear.g, clear.b, clear.a].map(|channel| (channel * 255.0).round() as u8),
                expected
            );
            assert_eq!(surface_clear_color(&snap, 255).a, 1.0);
        }
    }

    #[test]
    fn postmultiplied_only_surface_gets_opaque_pixels() {
        use wgpu::CompositeAlphaMode::PostMultiplied;
        use wgpu::CompositeAlphaMode::PreMultiplied;

        assert_eq!(
            super::surface_alpha_config(&[PostMultiplied], 0.5),
            (PostMultiplied, 1.0)
        );
        assert_eq!(
            super::surface_alpha_config(&[PostMultiplied, PreMultiplied], 0.5),
            (PreMultiplied, 0.5)
        );
    }

    #[test]
    fn surface_cutout_clears_the_cell_background_bounds() {
        let cutout =
            cell_background_cutout(0.0, 48.0, 20.0, 16.0).expect("painted cell background");
        let (vertices, indices) = dirty_rect_clear_geometry(std::iter::once(&cutout));
        assert_eq!(vertices[0].pos, [0.0, 20.0]);
        assert_eq!(vertices[3].pos, [48.0, 36.0]);
        assert!(vertices.iter().all(|vertex| vertex.color == 0));
        assert_eq!(indices.len(), 6);

        assert!(cell_background_cutout(48.0, 48.0, 20.0, 16.0).is_none());
    }

    #[test]
    fn block_separator_leaves_the_surface_base_visible() {
        let mut snap = snapshot(4, 1);
        snap.palette.bg = Srgb::new(32, 64, 96);
        snap.palette.fg = Srgb::new(255, 255, 255);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 15.0,
            gutter_px: 10.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };

        for (reverse, has_image, expected) in [
            (false, false, [255, 255, 255, 72]),
            (true, false, [32, 64, 96, 72]),
            (true, true, [255, 255, 255, 72]),
        ] {
            snap.screen_reverse = reverse;
            let mut geometry = RowGeometry::default();
            append_block_separator_row(&snap, 0.0, &layout, has_image, &mut geometry);
            assert!(geometry.bg.vertices.is_empty());
            assert_eq!(geometry.decorations.vertices.len(), 4);
            assert!(
                geometry
                    .decorations
                    .vertices
                    .iter()
                    .all(|vertex| vertex.color.to_be_bytes() == expected)
            );
        }
    }

    #[test]
    fn visible_blinking_text_schedules_its_next_phase() {
        use std::time::Duration;
        use std::time::Instant;

        use renderer41::frame_state::next_text_blink_deadline;

        use crate::renderer::r#impl::row_cache::row_blink_attrs;

        let mut snap = snapshot(4, 1);
        Arc::make_mut(&mut snap.rows[0]).line_attr = LineAttr::DoubleWidth;
        Arc::make_mut(&mut snap.rows[0]).attrs[0] = CellAttrs::BLINK;
        Arc::make_mut(&mut snap.rows[0]).attrs[2] = CellAttrs::RAPID_BLINK;

        let frame_time = Instant::now();
        let elapsed = Duration::from_millis(240);
        let deadline = |snap: &TermSnapshot| {
            next_text_blink_deadline(frame_time, elapsed, row_blink_attrs(snap, &snap.rows[0]))
        };

        // Only the first two cells fit on a double-width row.
        assert_eq!(
            deadline(&snap),
            Some(frame_time + Duration::from_millis(260))
        );
        Arc::make_mut(&mut snap.rows[0]).attrs[1] = CellAttrs::RAPID_BLINK;
        assert_eq!(
            deadline(&snap),
            Some(frame_time + Duration::from_millis(10))
        );

        Arc::make_mut(&mut snap.rows[0]).attrs[0] = CellAttrs::empty();
        Arc::make_mut(&mut snap.rows[0]).attrs[1] = CellAttrs::empty();
        assert_eq!(deadline(&snap), None);
    }

    #[test]
    fn terminal_blocks_bottom_align_when_shorter_than_viewport() {
        let mut snap = snapshot(4, 5);
        snap.rows.truncate(2);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = smol_str::SmolStr::new_inline("$");
        Arc::make_mut(&mut snap.rows[1]).cells[0] = smol_str::SmolStr::new_inline("x");

        assert_eq!(terminal_block_y_offset_rows(&snap.rows, &snap), 3);
    }

    #[test]
    fn full_height_terminal_blocks_do_not_bottom_align_to_content() {
        let mut snap = snapshot(4, 5);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = smol_str::SmolStr::new_inline("$");
        Arc::make_mut(&mut snap.rows[1]).cells[0] = smol_str::SmolStr::new_inline("x");
        Arc::make_mut(&mut snap.rows[2]).cells[0] = smol_str::SmolStr::new_inline("y");

        assert_eq!(terminal_block_y_offset_rows(&snap.rows, &snap), 0);
    }

    #[test]
    fn block_cursor_at_col0_does_not_fill_gutter_with_cursor_color() {
        let mut snap = snapshot(4, 5);
        snap.palette.cursor = Some(Srgb::new(255, 0, 0));
        Arc::make_mut(&mut snap.rows[0]).bg[0] = Srgb::new(0, 32, 64);

        let fill = gutter_fill_bg_for_col0(&snap, &snap.rows[0], 0, Some((0, 0)), false);

        assert_eq!(fill, Some(Srgb::new(0, 32, 64)));
    }

    #[test]
    fn block_cursor_at_col0_leaves_default_background_image_gutter_unfilled() {
        let snap = snapshot(4, 5);

        let fill = gutter_fill_bg_for_col0(&snap, &snap.rows[0], 0, Some((0, 0)), true);

        assert_eq!(fill, None);
    }

    #[test]
    fn reverse_video_cursor_bars_emit_contrasting_geometry_only_when_visible() {
        use config41::CursorShape;

        use super::CursorRenderState;
        use super::frame::append_bar_cursor;
        use super::pack_color;

        let mut snap = snapshot(1, 1);
        snap.palette.cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.bg[0] = Srgb::new(0, 0, 255);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        let mut geometry = RowGeometry::default().cursor;
        let row = &snap.rows[0];
        append_bar_cursor(
            &snap,
            row,
            CursorRenderState::Hidden,
            &layout,
            &mut geometry,
        );
        assert!(geometry.vertices.is_empty());
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            append_bar_cursor(
                &snap,
                row,
                CursorRenderState::Visible {
                    row: 0,
                    col: 0,
                    shape,
                },
                &layout,
                &mut geometry,
            );
        }
        assert_eq!(geometry.vertices.len(), 8);
        assert!(
            geometry
                .vertices
                .iter()
                .all(|vertex| vertex.color == pack_color(&row.bg[0], 255))
        );
    }

    #[test]
    fn image_batches_coalesce_adjacent_page_runs_only() {
        let mut geometry = ImageGeometry::default();
        image_batch_for_page(&mut geometry, 0);
        image_batch_for_page(&mut geometry, 0);
        image_batch_for_page(&mut geometry, 1);
        image_batch_for_page(&mut geometry, 0);

        let pages: Vec<usize> = geometry
            .batches
            .iter()
            .map(|batch| batch.page_index)
            .collect();
        assert_eq!(pages, vec![0, 1, 0]);
    }

    #[test]
    fn gutter_marker_geometry_is_row_local() {
        let mut row = blank_row(4);
        let mut geometry = RowGeometry::default();
        append_gutter_marker(&row, 12.0, 20.0, 5.0, &mut geometry);
        assert!(geometry.bg.indices.is_empty());

        row.screen_row = 2;
        row.prompt_start = true;
        row.exit_status = Some(0);
        append_gutter_marker(&row, 12.0, 20.0, 5.0, &mut geometry);

        assert_eq!(geometry.bg.vertices.len(), 4);
        assert_eq!(geometry.bg.indices.len(), 6);
        assert!((geometry.bg.vertices[0].pos[0] - 2.4).abs() < 0.0001);
        assert!((geometry.bg.vertices[0].pos[1] - 6.0).abs() < 0.0001);
        assert!((geometry.bg.vertices[3].pos[0] - 9.6).abs() < 0.0001);
        assert!((geometry.bg.vertices[3].pos[1] - 24.0).abs() < 0.0001);
        assert_eq!(geometry.bg.vertices[0].color, gutter_marker_color(Some(0)));
    }

    #[test]
    fn image_quad_clip_trims_position_and_uvs_to_terminal_content() {
        let vertices = clip_image_quad(
            ImageQuad {
                left: 10.0,
                top: -20.0,
                right: 110.0,
                bottom: 80.0,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
                z: 0.25,
            },
            ClipRect {
                left: 20.0,
                top: 10.0,
                right: 90.0,
                bottom: 70.0,
            },
        )
        .expect("quad overlaps clip rect");

        assert_eq!(vertices[0].pos, [20.0, 10.0]);
        assert_eq!(vertices[1].pos, [90.0, 10.0]);
        assert_eq!(vertices[2].pos, [20.0, 70.0]);
        assert_eq!(vertices[3].pos, [90.0, 70.0]);
        assert_close(vertices[0].uv, [0.1, 0.3]);
        assert_close(vertices[3].uv, [0.8, 0.9]);
        assert_eq!(vertices[0].z, 0.25);
        assert_eq!(vertices[3].z, 0.25);
    }

    #[test]
    fn image_quad_clip_drops_chrome_only_quad() {
        let vertices = clip_image_quad(
            ImageQuad {
                left: 10.0,
                top: 0.0,
                right: 110.0,
                bottom: 9.0,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
                z: 0.0,
            },
            ClipRect {
                left: 0.0,
                top: 10.0,
                right: 120.0,
                bottom: 100.0,
            },
        );

        assert!(vertices.is_none());
    }

    #[test]
    fn image_vertex_z_is_ordered_and_inside_depth_range() {
        let first = image_vertex_z(0, 3);
        let second = image_vertex_z(1, 3);
        let third = image_vertex_z(2, 3);

        assert!(first > 0.0);
        assert!(first < second);
        assert!(second < third);
        assert!(third < 1.0);
    }

    #[test]
    fn image_render_order_uses_page_position_within_z_index() {
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        let mut images = [
            visible_image(1, 0, 8, 0, 0, 0),
            visible_image(2, 1, 0, 0, 0, 0),
            visible_image(3, 0, 9, 0, 0, 0),
            visible_image(4, 0, 0, 0, 5, 0),
        ];

        for image in &mut images {
            image.kitty_image_id = Some(42);
        }
        images.sort_by(|left, right| image_render_order(left, right, &layout));

        let ids: Vec<u64> = images.iter().map(|image| image.id).collect();
        assert_eq!(ids, vec![1, 3, 4, 2]);
    }

    #[test]
    fn terminal_row_y_includes_block_offset_for_chrome_alignment() {
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
        };

        assert_eq!(terminal_row_y(5, &layout), 180.0);
    }

    #[test]
    fn command_completion_starts_at_shell_cursor_without_reserved_rows() {
        let mut snap = snapshot(80, 24);
        snap.cursor = Some((23, 7));
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 8.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };

        let completion = command_completion_layout(&snap, &layout).expect("layout");
        assert_eq!(completion.x, 78.0);
        assert_eq!(completion.y, 460.0);
        assert_eq!(completion.cols, 73);
    }

    #[test]
    fn status_row_y_ignores_block_offset() {
        let mut snap = snapshot(80, 24);
        snap.status_line_row = Some(24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
        };

        assert_eq!(snapshot_row_y(23, &snap, &layout), 540.0);
        assert_eq!(snapshot_row_y(24, &snap, &layout), 500.0);
    }

    #[test]
    fn status_dirty_rect_uses_status_row_position() {
        let mut snap = snapshot(80, 24);
        snap.status_line_row = Some(24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 80.0,
        };
        let mut geometry = RenderGeometry::default();

        push_terminal_dirty_rect(&mut geometry, &snap, 24, &layout, 800, 1000);

        assert_eq!(geometry.terminal_dirty_rects.len(), 1);
        assert_eq!(geometry.terminal_dirty_rects[0].y, 500.0);
        assert_eq!(geometry.terminal_dirty_rects[0].h, 20.0);
    }

    #[test]
    fn overhanging_glyph_stays_inside_the_row_clear_rect() {
        let snap = snapshot(80, 24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.25,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
        };
        let mut geometry = RenderGeometry::default();
        let row_top = snapshot_row_y(1, &snap, &layout);
        push_terminal_dirty_rect(&mut geometry, &snap, 1, &layout, 800, 1000);
        let clear = &geometry.terminal_dirty_rects[0];

        let (draw_y, atlas_y) = glyph_y(
            row_top,
            layout.cell_h,
            GlyphLayout::line(LineAttr::Normal),
            -3.0,
            64.0..90.0,
        )
        .expect("visible glyph");

        assert_eq!(draw_y, clear.y..clear.y + clear.h);
        assert_eq!(atlas_y, 67.25..87.5);
    }

    #[test]
    fn double_height_glyph_halves_meet_at_the_same_target_resolution_atlas_coordinate() {
        use renderer41::text::raster_terminal_glyph_y;

        let top = raster_terminal_glyph_y(
            false,
            0.0,
            20.25,
            GlyphLayout::line(LineAttr::DoubleHeightTop),
            1.125,
            64.0..104.0,
            None,
            2.0,
        )
        .expect("top half");
        let bottom = raster_terminal_glyph_y(
            false,
            20.25,
            20.25,
            GlyphLayout::line(LineAttr::DoubleHeightBottom),
            1.125,
            64.0..104.0,
            None,
            2.0,
        )
        .expect("bottom half");

        assert_eq!(top, (2.25..20.25, 64.0..82.0));
        assert_eq!(bottom, (20.25..40.5, 82.0..102.25));
    }

    #[test]
    fn kitty_text_shares_row_clipping_and_has_a_horizontal_boundary() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b]66;s=2:n=1:d=2:v=2:h=1;A\x07");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let cursor = renderer41::paint::text_cursor(snap, 1, 1);
        assert_eq!(cursor.rows, 0..2);
        assert_eq!((cursor.col, cursor.width), (0, 2));
        let layouts = [&snap.rows[0].sized_text[0], &snap.rows[1].sized_text[0]]
            .map(|slice| GlyphLayout::new(slice.size, slice.row_offset, Some(slice.width)));

        assert_eq!(
            glyph_x(0.0, 8.0, layouts[0], 0.0, 32.0..44.0),
            Some((8.0..16.0, 32.0..40.0))
        );
        assert_eq!(
            glyph_y(0.0, 16.0, layouts[0], 3.0, 0.0..12.0),
            Some((11.0..16.0, 0.0..5.0))
        );
        assert_eq!(
            glyph_y(16.0, 16.0, layouts[1], 3.0, 0.0..12.0),
            Some((16.0..23.0, 5.0..12.0))
        );
    }

    #[test]
    fn kitty_text_fits_a_wide_symbol_in_one_column_without_cropping_ink() {
        let mut fonts = font41::FontSystem::new(None, 20.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process("\x1b]66;w=1;Ｍ\x07X".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let row = &snap.rows[0];
        assert_eq!(row.cells[1], "X");

        let glyphs = collect_row_glyphs(&mut fonts, snap, row, 0, 2, None, false, false);
        let glyph = glyphs
            .iter()
            .find(|glyph| glyph.col == 0 && glyph.layout.columns.is_some())
            .unwrap();
        let raster =
            fonts.rasterize_glyph(glyph.font_index, glyph.glyph_id, glyph.cells_wide.into());
        let ink: Vec<_> = raster
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[3] != 0)
            .map(|(index, _)| (index as u32 % raster.width) as f32)
            .collect();
        let ink_left = ink.iter().copied().reduce(f32::min).unwrap();
        let ink_right = ink.iter().copied().reduce(f32::max).unwrap() + 1.0;
        let width = fonts.cell_width as f32;
        assert!(ink_right - ink_left > width);

        let (draw, samples) = glyph_x(
            0.0,
            width,
            glyph.layout,
            raster.bearing_x as f32 + glyph.x_offset,
            0.0..raster.width as f32,
        )
        .unwrap();
        assert!(draw.start >= 0.0 && draw.end <= width);
        assert!(samples.start <= ink_left + 0.001 && samples.end >= ink_right - 0.001);
    }

    #[test]
    fn suspended_terminal_area_keeps_status_row_paintable() {
        let mut snap = snapshot(80, 24);
        snap.status_line_row = Some(24);
        let mut status_row = blank_row(80);
        status_row.screen_row = 24;

        assert!(row_suspended_by_terminal_area(&snap.rows[0], &snap, true));
        assert!(!row_suspended_by_terminal_area(&status_row, &snap, true));
        assert!(!row_suspended_by_terminal_area(&snap.rows[0], &snap, false));
    }

    #[test]
    fn sticky_prompt_row_ignores_block_offset() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        Arc::make_mut(&mut snap.rows[0]).sticky_prompt = true;
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
        };

        assert_eq!(snapshot_row_y(0, &snap, &layout), 20.0);
        assert_eq!(snapshot_row_y(1, &snap, &layout), 100.0);
    }

    #[test]
    fn natural_prompt_row_uses_block_offset() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 60.0,
        };

        assert_eq!(snapshot_row_y(0, &snap, &layout), 80.0);
    }

    #[test]
    fn sticky_prompt_only_hides_a_row_that_overlaps_it() {
        let mut snap = snapshot(80, 24);
        Arc::make_mut(&mut snap.rows[0]).prompt_start = true;
        Arc::make_mut(&mut snap.rows[0]).sticky_prompt = true;
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 0.0,
        };

        let mut covered_row = snap.rows[0].as_ref().clone();
        covered_row.sticky_prompt = false;
        assert!(row_hidden_by_sticky_prompt(&covered_row, &snap, &layout));
        assert!(!row_hidden_by_sticky_prompt(&snap.rows[0], &snap, &layout));
        assert!(!row_hidden_by_sticky_prompt(&snap.rows[1], &snap, &layout));
    }

    #[test]
    fn command_editor_is_hidden_while_scrolled_back() {
        let mut snap = snapshot(80, 24);
        let view = commands41::CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: commands41::CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };

        assert!(visible_command_editor(Some(&view), &snap).is_some());

        snap.viewport_offset = 1;
        assert!(visible_command_editor(Some(&view), &snap).is_none());

        snap.viewport_offset = 0;
        snap.command_editor_hidden = true;
        assert!(visible_command_editor(Some(&view), &snap).is_none());
    }

    fn visible_image(
        id: u64,
        screen_row: i32,
        screen_col: u32,
        cell_x_offset: u32,
        cell_y_offset: u32,
        z_index: i32,
    ) -> terminal41::VisibleImage {
        terminal41::VisibleImage {
            name: None,
            source_rect: None,
            image: image41::DecodedImage::single_frame(1, 1, vec![0, 0, 0, 255]),
            id,
            placement_order: id,
            kitty_image_id: None,
            kitty_pixel_revision: None,
            screen_row,
            screen_col: screen_col as i32,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset,
            cell_y_offset,
            clipped_top_px: 0,
            display_width: 1,
            display_height: 1,
            frame_index: 0,
            next_frame_in: None,
            z_index,
        }
    }

    fn assert_close(
        actual: [f32; 2],
        expected: [f32; 2],
    ) {
        assert!((actual[0] - expected[0]).abs() < f32::EPSILON * 8.0);
        assert!((actual[1] - expected[1]).abs() < f32::EPSILON * 8.0);
    }

    #[test]
    fn fg_batches_coalesce_adjacent_page_runs_only() {
        let mut geometry = FgGeometry::default();
        fg_batch_for_page(&mut geometry, 0);
        fg_batch_for_page(&mut geometry, 0);
        fg_batch_for_page(&mut geometry, 1);
        fg_batch_for_page(&mut geometry, 0);

        let pages: Vec<usize> = geometry
            .batches
            .iter()
            .map(|batch| batch.page_index)
            .collect();
        assert_eq!(pages, vec![0, 1, 0]);
    }

    #[test]
    fn label_fit_moves_top_edge_inside_row() {
        assert_eq!(fitted_ink_origin_y(0.0, 28.0, -0.5, 18.0), 1.5);
    }

    #[test]
    fn label_fit_prefers_top_inset_when_ink_is_taller_than_row() {
        assert_eq!(fitted_ink_origin_y(0.0, 10.0, -3.0, 12.0), 4.0);
    }

    #[test]
    fn page_geometry_upload_records_draw_ranges_without_rewriting_indices() {
        let vertex = FgVertex {
            pos: [0.0, 0.0],
            uv: [0.0, 0.0],
            color: 0,
            flags: 0,
        };
        let mut upload = PageGeometryUpload::default();

        upload.push_batch(2, &[vertex; 4], &[0, 1, 2, 2, 1, 3]);
        upload.push_batch(3, &[vertex; 4], &[0, 1, 2, 2, 1, 3]);

        assert_eq!(
            upload.ranges,
            vec![
                PageDrawRange {
                    page_index: 2,
                    index_start: 0,
                    index_count: 6,
                },
                PageDrawRange {
                    page_index: 3,
                    index_start: 6,
                    index_count: 6,
                },
            ]
        );
        assert_eq!(upload.indices, vec![0, 1, 2, 2, 1, 3, 4, 5, 6, 6, 5, 7]);
    }

    #[test]
    fn drcs_geometry_class_buckets_to_nearest_compatible_size() {
        assert_eq!(
            drcs_geometry_class(&snapshot(80, 24)),
            Some(DrcsGeometryClass::Col80Line24)
        );
        assert_eq!(
            drcs_geometry_class(&snapshot(80, 30)),
            Some(DrcsGeometryClass::Col80Line36)
        );
        assert_eq!(
            drcs_geometry_class(&snapshot(80, 60)),
            Some(DrcsGeometryClass::Col80Line48)
        );
        assert_eq!(
            drcs_geometry_class(&snapshot(100, 30)),
            Some(DrcsGeometryClass::Col132Line36)
        );
    }
}
