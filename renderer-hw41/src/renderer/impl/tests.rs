use font41::attrs::CellAttrs;
use renderer41::GutterPopup;
use renderer41::frame_overlay::OverlayLayer;
use terminal41::VisibleImage;
#[cfg(target_os = "linux")]
use terminal41::test_support::TestTerm;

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
fn ready_frame(renderer: &mut Renderer) -> AcquiredFrame {
    let frame = renderer.acquire_frame().expect("start Wayland frame");
    renderer.presentation.acquisition.wait_until_ready();
    frame
}

#[cfg(target_os = "linux")]
fn test_frame(
    snapshot: &TermSnapshot,
    blink_sampled_at: Instant,
) -> TerminalFrame<'_> {
    TerminalFrame {
        view_id: ViewId(1),
        snapshot,
        images: &[],
        mode: TerminalFrameMode::Live,
        blink_sampled_at,
        selection: None,
        hovered_link: None,
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a Wayland compositor and graphics adapter"]
fn wayland_frames() {
    use winit::event_loop::EventLoop;
    use winit::platform::wayland::EventLoopBuilderExtWayland;

    // Winit allows only one event loop per process.
    let event_loop = EventLoop::builder()
        .with_any_thread(true)
        .with_wayland()
        .build()
        .expect("connect to a running Wayland compositor");
    initial_screen_uniform_matches_the_configured_surface(&event_loop);
    frame_waits_are_local_to_each_window(&event_loop);
    dragged_tab_paints_over_the_visual_bell(&event_loop);
    crt_shader_warps_status_line_highlight_in_single_and_split_frames(&event_loop);
    #[cfg(feature = "oxideav")]
    wallpaper_replays_presented_chrome(&event_loop);
    resize_during_acquisition(&event_loop);
    late_acquisition_presents_only_the_latest_dialog(&event_loop);
    discarded_selection_matches_clean_pixels(&event_loop);
    terminal_layer_reuse_tracks_submitted_frame(&event_loop);
    unchanged_rows_repaint_with_a_replacement_raster_context(&event_loop);
    unchanged_rows_repaint_when_color_inputs_change(&event_loop);
    consecutive_frames_refresh_the_deep_image_mask_after_sgr_reset_and_cursor_changes(&event_loop);
    open_menus_emit_no_completion_foreground_or_background_geometry(&event_loop);
    geometry_tests::visible_blinking_text_schedules_its_next_phase(&event_loop);
    fractional_cell_graphics_fit_the_row_pixel_band(&event_loop);
    italic_and_osc66_cell_graphics_tile_at_fractional_pitch(&event_loop);
    permission_approval_waits_for_dialog_glyphs(&event_loop);
    frozen_terminal_retries_incomplete_rows(&event_loop);
    terminal_rows_reuse_pixels_after_an_oversized_glyph(&event_loop);
    changing_snapshots_and_completed_rows_keep_glyph_retries_scheduled(&event_loop);
}

#[cfg(target_os = "linux")]
fn crt_shader_warps_status_line_highlight_in_single_and_split_frames(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    use config41::BuiltinShader;
    use config41::ShaderSource;
    use renderer41::frame_state::PaneFrame;
    use renderer41::frame_state::SplitFrame;
    use view41::ViewRect;

    let started = Instant::now();
    let mut fonts = FontSystem::embedded(16.0, 1);
    fonts.set_cell_dimensions(8, 16).unwrap();
    let bar_h = renderer41::layout::tab_bar_height(fonts.cell_height());
    let size = PhysicalSize::new(320, bar_h + 6 * fonts.cell_height());
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    renderer.resize(size);

    let make_status_snap = |cols: u32, rows: u32| {
        let mut snap = snapshot(cols, rows);
        snap.total_rows = rows + 1;
        snap.status_line_row = Some(rows);
        snap.cursor = None;
        let palette = std::sync::Arc::make_mut(&mut snap.palette);
        palette.bg = palette::Srgb::new(0, 0, 0);
        palette.status_line_fg_override = Some(palette::Srgb::new(255, 0, 0));
        palette.status_line_bg_override = Some(palette::Srgb::new(0, 0, 0));
        snap.rows.push(
            renderer41::paint::local_status_line_row("status", cols, rows, 2, &snap.palette).into(),
        );
        snap
    };

    let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
        label: "Shell",
        active: true,
        activity: None,
        drag_left: None,
    })];
    let chrome = || FrameChrome {
        tabs: &tabs,
        ..FrameChrome::default()
    };
    let single_snap = make_status_snap(36, 5);
    let bottom_y = size.height as usize - 1;
    let right_x = size.width as usize - 1;

    // Single pane without shader: unwarped status border reaches both bottom
    // corners.
    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(
        renderer
            .render_frame(
                frame,
                &mut fonts,
                test_frame(&single_snap, started),
                chrome(),
                Overlays::default(),
            )
            .is_some()
    );
    let plain_single = frame_pixels(&renderer, &source);
    assert_ne!(plain_single[bottom_y][0][..3], [0, 0, 0]);
    assert_ne!(plain_single[bottom_y][right_x][..3], [0, 0, 0]);

    // Single pane with CRT shader: bezel clips bottom corners of status border
    // to black.
    assert!(
        renderer
            .set_shaders(&[ShaderSource::Builtin(BuiltinShader::Crt)])
            .is_empty()
    );
    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(
        renderer
            .render_frame(
                frame,
                &mut fonts,
                test_frame(&single_snap, started),
                chrome(),
                Overlays::default(),
            )
            .is_some()
    );
    let crt_single = frame_pixels(&renderer, &source);
    assert_eq!(crt_single[bottom_y][0][..3], [0, 0, 0]);
    assert_eq!(crt_single[bottom_y][right_x][..3], [0, 0, 0]);
    // Tab bar remains unaffected by the CRT shader.
    assert_eq!(
        crt_single[bar_h as usize / 2],
        plain_single[bar_h as usize / 2]
    );

    // Multi-pane split with CRT shader: both panes' status borders pass through
    // CRT.
    let content_h = size.height - bar_h;
    let left_w = size.width / 2 - 1;
    let right_w = size.width - left_w - 2;
    let left_snap = make_status_snap(16, 5);
    let right_snap = make_status_snap(16, 5);
    let panes = [
        PaneFrame {
            view_id: ViewId(10),
            rect: ViewRect::new(0, bar_h, left_w, content_h),
            focused: true,
            terminal: TerminalFrame {
                view_id: ViewId(10),
                ..test_frame(&left_snap, started)
            },
            command_editor: None,
        },
        PaneFrame {
            view_id: ViewId(11),
            rect: ViewRect::new(left_w + 2, bar_h, right_w, content_h),
            focused: false,
            terminal: TerminalFrame {
                view_id: ViewId(11),
                ..test_frame(&right_snap, started)
            },
            command_editor: None,
        },
    ];
    let split = || SplitFrame {
        panes: &panes,
        dividers: &[],
        inactive_dim: 0.0,
    };

    assert!(renderer.set_shaders(&[]).is_empty());
    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(
        renderer
            .render_split_frame(frame, &mut fonts, split(), chrome(), Overlays::default())
            .is_some()
    );
    let plain_split = frame_pixels(&renderer, &source);
    assert_ne!(plain_split[bottom_y][0][..3], [0, 0, 0]);
    assert_ne!(plain_split[bottom_y][right_x][..3], [0, 0, 0]);

    assert!(
        renderer
            .set_shaders(&[ShaderSource::Builtin(BuiltinShader::Crt)])
            .is_empty()
    );
    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(
        renderer
            .render_split_frame(frame, &mut fonts, split(), chrome(), Overlays::default())
            .is_some()
    );
    let crt_split = frame_pixels(&renderer, &source);
    assert_eq!(crt_split[bottom_y][0][..3], [0, 0, 0]);
    assert_eq!(crt_split[bottom_y][right_x][..3], [0, 0, 0]);
}

#[cfg(target_os = "linux")]
fn dragged_tab_paints_over_the_visual_bell(event_loop: &winit::event_loop::EventLoop<()>) {
    let started = Instant::now();
    let size = PhysicalSize::new(480, 160);
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    renderer.resize(size);
    let mut fonts = FontSystem::embedded(16.0, 1);
    let bar_h = renderer41::layout::tab_bar_height(fonts.cell_height());
    let snap = snapshot(40, 4);
    let target = renderer.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: renderer.presentation.surface_config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = target.create_view(&Default::default());
    let mut draw = |drag_left, flash: bool| {
        renderer.timers.bell_started = flash.then_some(started);
        let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
            label: "",
            active: true,
            activity: None,
            drag_left,
        })];
        let layout = frame::frame_layout(&renderer, &fonts, &tabs, &snap);
        row_cache::apply_terminal_snapshot_rows(
            &mut renderer.terminal,
            ViewId(1),
            &snap,
            0,
            None,
            None,
        );
        renderer.glyph_atlas.begin_frame(snap.drcs_generation);
        frame::build_render_geometry(
            &mut renderer,
            &mut fonts,
            &test_frame(&snap, started),
            started,
            FrameChrome {
                tabs: &tabs,
                ..FrameChrome::default()
            },
            &Overlays::default().resolve(),
            &layout,
            &Default::default(),
            false,
        );
        assert!(frame::submit_render_passes(&mut renderer, &view));
        renderer.glyph_atlas.end_frame();
        let encoder = renderer.device.create_command_encoder(&Default::default());
        read_terminal_pixels(&renderer, encoder, &target)
    };
    let dragged = draw(Some(24.0), false);
    let flashed_drag = draw(Some(24.0), true);
    let normal = draw(None, false);
    let flashed_normal = draw(None, true);
    let y = (bar_h / 2) as usize;
    assert_eq!(dragged[y][100], flashed_drag[y][100]);
    assert_ne!(normal[y][100], flashed_normal[y][100]);
    assert_ne!(dragged[0][0], flashed_drag[0][0]);
}

#[cfg(all(target_os = "linux", feature = "oxideav"))]
fn wallpaper_replays_presented_chrome(event_loop: &winit::event_loop::EventLoop<()>) {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let start = Instant::now();
    let mut renderer = wayland_renderer(
        event_loop,
        PhysicalSize::new(480, 320),
        start,
        PowerPreference::default(),
    );
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../image41/tests/fixtures/vp8-25fps.webm");
    let mut playback = image41::background::BackgroundPlayback::open(&path).unwrap();
    let first = playback.first_frame().unwrap();
    let wallpaper = renderer
        .prepare_background(path, 1.0, playback, first)
        .unwrap();
    wallpaper.install();
    let mut term =
        terminal41::test_support::TestTerm::new(30, 8, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[?25lStatic text");
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let tabs = [TabBarEntry::Tab(renderer41::TabInfo {
        label: "Shell",
        active: true,
        activity: None,
        drag_left: None,
    })];
    for _ in 0..2 {
        let frame = ready_frame(&mut renderer);
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    test_frame(output.read(), start),
                    FrameChrome {
                        tabs: &tabs,
                        ..FrameChrome::default()
                    },
                    Overlays::default(),
                )
                .is_some()
        );
    }
    assert!(renderer.uploads.chrome.fg.is_drawable());
    let chrome_height = renderer41::layout::tab_bar_height(fonts.cell_height()) as usize;
    let before = frame_pixels(
        &renderer,
        &renderer.presentation.reusable.as_ref().unwrap().source,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(wait) = renderer
        .background_frame_wait()
        .filter(|wait| !wait.is_zero())
    {
        assert!(Instant::now() < deadline);
        std::thread::park_timeout(wait);
    }
    assert!(renderer.render_wallpaper().is_some());
    if renderer.has_pending_frame() {
        renderer.presentation.acquisition.wait_until_ready();
        assert!(renderer.present_pending_scene().is_some());
    }
    let replay = frame_pixels(
        &renderer,
        &renderer.presentation.reusable.as_ref().unwrap().source,
    );
    for row in 0..chrome_height {
        assert_eq!(replay[row], before[row], "replayed tab bar row {row}");
    }
    renderer.invalidate_terminal_rows();
    assert!(renderer.presentation.reusable.is_none());
}

#[cfg(target_os = "linux")]
fn late_acquisition_presents_only_the_latest_dialog(event_loop: &winit::event_loop::EventLoop<()>) {
    use renderer41::Dialog;
    use renderer41::PermissionModal;
    use renderer41::card::ConsentGeometry;

    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(48 * fonts.cell_width(), 14 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let surface = renderer.presentation.surface.clone();
    let (release, gate) = std::sync::mpsc::channel();
    renderer.presentation.acquisition = acquisition::Acquisition::spawn(move || {
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        surface.get_current_texture()
    })
    .unwrap();
    let consent = ConsentGeometry {
        cell: (fonts.cell_width() as f32, fonts.cell_height() as f32),
        surface: (
            renderer.presentation.surface_config.width as f32,
            renderer.presentation.surface_config.height as f32,
        ),
        tab_bar_h: 0.0,
    };
    let old = PermissionModal::new("old request".into());
    let latest = PermissionModal::new("new request".into());
    let approved = |modal: &PermissionModal| {
        modal.approval_ready(consent, Instant::now() + Duration::from_secs(1))
    };
    let snap = snapshot(48, 14);
    for modal in [&old, &latest] {
        let target = renderer.acquire_frame().unwrap();
        let overlays = Overlays {
            dialog: Some(Dialog::Permission(modal.clone())),
            ..Default::default()
        };
        assert!(
            renderer
                .render_frame(
                    target,
                    &mut fonts,
                    test_frame(&snap, started),
                    FrameChrome::default(),
                    overlays,
                )
                .is_none()
        );
        assert!(renderer.has_pending_frame());
        assert!(!approved(modal));
    }
    release.send(()).unwrap();
    renderer.presentation.acquisition.wait_until_ready();
    assert!(renderer.present_pending_scene().is_some());
    assert!(!approved(&old));
    assert!(approved(&latest));
    assert!(renderer.present_pending_scene().is_none());
}

#[cfg(target_os = "linux")]
fn discarded_selection_matches_clean_pixels(event_loop: &winit::event_loop::EventLoop<()>) {
    use terminal41::selection::CapturedSelection;
    use terminal41::selection::SelectionExtend;
    use terminal41::selection::SelectionMode;

    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(16 * fonts.cell_width(), 4 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let mut term = TestTerm::new(16, 4, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[?25lselect me");
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = output.read().clone();
    let selection = CapturedSelection::start(snap.clone(), 0, 0, SelectionMode::Char).unwrap();
    let selection = Arc::new(
        selection
            .extend(snap.clone(), 0, 5, SelectionExtend::Drag)
            .unwrap(),
    );
    let mut render = |renderer: &mut Renderer, frame: AcquiredFrame, mode, selection| {
        renderer.render_frame(
            frame,
            &mut fonts,
            TerminalFrame {
                mode,
                selection,
                ..test_frame(&snap, started)
            },
            FrameChrome::default(),
            Overlays::default(),
        )
    };
    let clean_frame = ready_frame(&mut renderer);
    let clean_source = clean_frame.0.clone();
    assert!(render(&mut renderer, clean_frame, TerminalFrameMode::Live, None).is_some());
    let clean = frame_pixels(&renderer, &clean_source);

    for mode in [
        TerminalFrameMode::Live,
        TerminalFrameMode::Frozen {
            refresh_rows: false,
        },
    ] {
        let surface = renderer.presentation.surface.clone();
        let (release, gate) = std::sync::mpsc::channel();
        renderer.presentation.acquisition = acquisition::Acquisition::spawn(move || {
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            surface.get_current_texture()
        })
        .unwrap();
        let frame = renderer.acquire_frame().unwrap();
        let source = frame.0.clone();
        assert!(render(&mut renderer, frame, mode, Some(&selection)).is_none());
        assert!(renderer.has_pending_frame());
        assert_ne!(frame_pixels(&renderer, &source), clean);

        renderer.discard_pending_frame();
        assert!(!renderer.has_pending_frame());
        release.send(()).unwrap();
        let frame = ready_frame(&mut renderer);
        let source = frame.0.clone();
        assert!(render(&mut renderer, frame, mode, None).is_some());
        assert_eq!(frame_pixels(&renderer, &source), clean);
    }
}

#[cfg(target_os = "linux")]
fn terminal_layer_reuse_tracks_submitted_frame(event_loop: &winit::event_loop::EventLoop<()>) {
    let mut fonts = FontSystem::embedded(16.0, 1);
    let size = PhysicalSize::new(8 * fonts.cell_width(), 2 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let mut term = TestTerm::new(8, 2, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[?25lold");
    let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let previous = output.read().clone();
    term.process(b"\rnew");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let newest = output.read();
    assert_ne!(previous.generation, newest.generation);

    let first = ViewId(1);
    let second = ViewId(2);
    let live = TerminalFrameMode::Live;
    let frozen = TerminalFrameMode::Frozen {
        refresh_rows: false,
    };
    let refresh = TerminalFrameMode::Frozen { refresh_rows: true };
    let mut render = |renderer: &mut Renderer, target, snapshot: &TermSnapshot, view_id, mode| {
        renderer.render_frame(
            target,
            &mut fonts,
            TerminalFrame {
                view_id,
                mode,
                ..test_frame(snapshot, started)
            },
            FrameChrome::default(),
            Overlays::default(),
        )
    };
    for (tab, mode, repaints) in [
        (first, live, true),
        (first, live, false),
        (first, frozen, false),
        (first, refresh, true),
        (second, frozen, true),
        (second, frozen, false),
        (second, live, true),
    ] {
        let frame = ready_frame(&mut renderer);
        assert!(render(&mut renderer, frame, &previous, tab, mode).is_some());
        assert_eq!(renderer.uploads.terminal.fg.is_drawable(), repaints);
    }

    let old_frame = ready_frame(&mut renderer);
    let source = old_frame.0.clone();
    assert!(render(&mut renderer, old_frame, &previous, second, live).is_some());
    let expected = frame_pixels(&renderer, &source);

    let surface = renderer.presentation.surface.clone();
    let (release, gate) = std::sync::mpsc::channel();
    renderer.presentation.acquisition = acquisition::Acquisition::spawn(move || {
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        surface.get_current_texture()
    })
    .unwrap();
    let pending = renderer.acquire_frame().unwrap();
    let source = pending.0.clone();
    assert!(render(&mut renderer, pending, newest, second, live).is_none());
    assert!(renderer.has_pending_frame());
    assert_ne!(frame_pixels(&renderer, &source), expected);

    renderer.discard_pending_frame();
    release.send(()).unwrap();
    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(render(&mut renderer, frame, &previous, second, frozen).is_some());
    assert!(renderer.uploads.terminal.fg.is_drawable());
    assert_eq!(frame_pixels(&renderer, &source), expected);
}

#[cfg(target_os = "linux")]
fn unchanged_rows_repaint_with_a_replacement_raster_context(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    let mut first = FontSystem::embedded(15.0, 1);
    let mut replacement = FontSystem::embedded(15.0, 3);
    assert_eq!(first.font_generation(), replacement.font_generation());
    assert_eq!(first.cell_width(), replacement.cell_width());
    assert_eq!(first.cell_height(), replacement.cell_height());
    assert_eq!(first.baseline_offset(), replacement.baseline_offset());
    assert!(first.raster_context() != replacement.raster_context());
    let cols = 16;
    let rows = 2;
    let size = PhysicalSize::new(cols * first.cell_width(), rows * first.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let mut term = TestTerm::new(cols, rows, 0, first.cell_height(), first.cell_width());
    term.process(b"\x1b[?25lSample glyphs");
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = output.read();
    let render = |renderer: &mut Renderer, fonts: &mut FontSystem| {
        let frame = ready_frame(renderer);
        let source = frame.0.clone();
        assert!(
            renderer
                .render_frame(
                    frame,
                    fonts,
                    test_frame(snap, started),
                    FrameChrome::default(),
                    Overlays::default(),
                )
                .is_some()
        );
        frame_pixels(renderer, &source)
    };
    let old = render(&mut renderer, &mut first);
    assert_eq!(render(&mut renderer, &mut first), old);
    assert!(!renderer.uploads.terminal.fg.is_drawable());

    let replaced = render(&mut renderer, &mut replacement);
    assert_ne!(replaced, old);
    renderer.invalidate_terminal_rows();
    assert_eq!(render(&mut renderer, &mut replacement), replaced);
}

#[cfg(target_os = "linux")]
fn unchanged_rows_repaint_when_color_inputs_change(event_loop: &winit::event_loop::EventLoop<()>) {
    let mut fonts = FontSystem::embedded(16.0, 1);
    let size = PhysicalSize::new(16 * fonts.cell_width(), 2 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let mut term = TestTerm::new(16, 2, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[2 qSample \x1b[31mglyphs\x1b[H");
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let initial = output.read().as_ref().clone();
    let mut palette = initial.clone();
    std::sync::Arc::make_mut(&mut palette.palette).cursor = Some(palette::Srgb::new(7, 43, 83));

    term.process(b"\x1b]21;1=red@0.5\x07");
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let mut runtime = palette.clone();
    runtime.runtime_colors = output.read().runtime_colors.clone();

    let mut dec = runtime.clone();
    let dec_color = std::sync::Arc::make_mut(&mut dec.dec_color);
    dec_color.lookup_table = terminal41::DecColorLookupTable::Alternate;
    dec_color.alternate_text[0].fg = 42;
    dec_color.table[42] = palette::Srgb::new(64, 128, 192);

    let mut render = |snap| {
        let frame = ready_frame(&mut renderer);
        let source = frame.0.clone();
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    test_frame(snap, started),
                    FrameChrome::default(),
                    Overlays::default(),
                )
                .is_some()
        );
        let repainted = renderer.uploads.terminal.fg.is_drawable();
        (frame_pixels(&renderer, &source), repainted)
    };
    let (mut previous, _) = render(&initial);
    for (kind, snapshot) in [("palette", &palette), ("runtime", &runtime), ("DEC", &dec)] {
        let (pixels, repainted) = render(snapshot);
        assert!(repainted, "{kind} change did not repaint terminal glyphs");
        assert!(pixels != previous, "{kind} change did not change pixels");
        let (reused, repainted) = render(snapshot);
        assert!(!repainted, "{kind} row was not cached");
        assert!(reused == pixels, "cached {kind} pixels differ");
        previous = pixels;
    }
}

#[cfg(target_os = "linux")]
fn frame_waits_are_local_to_each_window(event_loop: &winit::event_loop::EventLoop<()>) {
    let size = PhysicalSize::new(80, 64);
    let start = Instant::now();
    let mut first = wayland_renderer(event_loop, size, start, PowerPreference::default());
    let mut second = wayland_renderer(event_loop, size, start, PowerPreference::default());
    assert_eq!(first.device, second.device);
    assert_eq!(first.queue, second.queue);
    assert!(Arc::ptr_eq(&first.pipelines, &second.pipelines));

    let alternate_format = match first.presentation.surface_view_format {
        wgpu::TextureFormat::Rgba8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        _ => wgpu::TextureFormat::Rgba8Unorm,
    };
    let alternate = pipelines_for_format(&first.gpu, alternate_format, &first.glyph_atlas);
    assert!(!Arc::ptr_eq(&alternate, &first.pipelines));
    assert!(Arc::ptr_eq(
        &alternate,
        &pipelines_for_format(&second.gpu, alternate_format, &second.glyph_atlas),
    ));

    let other = wayland_renderer(event_loop, size, start, PowerPreference::LowPower);
    assert_ne!(first.device, other.device);
    assert!(!Arc::ptr_eq(
        &alternate,
        &pipelines_for_format(&other.gpu, alternate_format, &other.glyph_atlas),
    ));

    let frame = ready_frame(&mut first);
    assert!(first.present_if_ready(&frame.0));
    assert!(!second.take_frame_wait());
    let frame = ready_frame(&mut second);
    assert!(second.present_if_ready(&frame.0));
    assert!(second.take_frame_wait());
    assert!(first.take_frame_wait());
    assert!(!first.take_frame_wait());
}

#[cfg(target_os = "linux")]
fn resize_during_acquisition(event_loop: &winit::event_loop::EventLoop<()>) {
    let mut renderer = wayland_renderer(
        event_loop,
        PhysicalSize::new(80, 64),
        Instant::now(),
        PowerPreference::default(),
    );
    let first = renderer.acquire_frame().unwrap();
    let second = renderer.acquire_frame().unwrap();
    assert_ne!(first.0, second.0);
    let third = ready_frame(&mut renderer);
    assert_eq!(first.0, third.0);
    renderer.resize(PhysicalSize::new(96, 72));
    let resized = ready_frame(&mut renderer);
    assert_eq!(resized.0.texture().width(), 96);
    assert!(!renderer.present_if_ready(&resized.0));
    assert!(!renderer.take_frame_wait());
    assert_eq!(renderer.frame_retry_wait(), Some(Duration::ZERO));
    let next = ready_frame(&mut renderer);
    assert!(renderer.present_if_ready(&next.0));
    assert!(renderer.take_frame_wait());
    assert!(!renderer.finish_acquisition(wgpu::CurrentSurfaceTexture::Timeout, &next.0));
    assert!(!renderer.take_frame_wait());
    assert!(renderer.surface_occluded());
    assert!(renderer.frame_retry_wait().is_some());
    let resumed = renderer.acquire_frame().unwrap_or_else(|| {
        renderer.presentation.acquisition.wait_until_ready();
        renderer.acquire_frame().unwrap()
    });
    assert!(renderer.present_if_ready(&resumed.0));
    assert!(!renderer.surface_occluded());
}

#[cfg(target_os = "linux")]
fn fractional_cell_graphics_fit_the_row_pixel_band(event_loop: &winit::event_loop::EventLoop<()>) {
    let started = Instant::now();
    let size = PhysicalSize::new(28, 396);
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    // The kiosk shell can make the window fill its output. This case only
    // renders offscreen and needs 396 pixels to fit 24 rows at 16.5 pixels.
    renderer.resize(size);
    let mut fonts = FontSystem::new(None, 16.0, 1);
    fonts.set_cell_dimensions(8, 16).unwrap();
    let mut snap = snapshot(2, 24);
    snap.cursor = None;
    std::sync::Arc::make_mut(&mut snap.palette).bg = palette::Srgb::new(0, 0, 0);
    let row = Arc::make_mut(&mut snap.rows[1]);
    row.prompt_start = true;
    row.exit_status = Some(0);
    // Eighth blocks keep the sample centers off the glyph edges when a
    // 16-pixel glyph is stretched to this 17-pixel row.
    row.cells[0] = "\u{2594}".into(); // Upper 1/8.
    row.cells[1] = "\u{2585}".into(); // Lower 5/8.
    row.fg.fill(palette::Srgb::new(255, 255, 255));
    row.fg_source.fill(terminal41::ColorSource::Direct);
    let layout = frame::frame_layout(&renderer, &fonts, &[], &snap);
    assert_eq!(layout.cell_h, 16.5);
    assert_eq!(layout.gutter_px, 12.0);

    let target = renderer.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: renderer.terminal.terminal_layer.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    // Only the test texture needs COPY_SRC for readback.
    renderer.terminal.terminal_layer.background.view = target.create_view(&Default::default());

    let mut paint = |snap: &TermSnapshot| {
        row_cache::apply_terminal_snapshot_rows(
            &mut renderer.terminal,
            ViewId(1),
            snap,
            0,
            None,
            None,
        );
        renderer.glyph_atlas.begin_frame(snap.drcs_generation);
        frame::build_render_geometry(
            &mut renderer,
            &mut fonts,
            &TerminalFrame {
                view_id: ViewId(1),
                snapshot: snap,
                images: &[],
                mode: TerminalFrameMode::Live,
                blink_sampled_at: started,
                selection: None,
                hovered_link: None,
            },
            started,
            FrameChrome::default(),
            &Overlays::default().resolve(),
            &layout,
            &Default::default(),
            false,
        );
        frame::upload_render_geometry(&mut renderer);
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        frame::update_terminal_layer(&mut renderer, &mut encoder);
        let pixels = read_terminal_coverage(&renderer, encoder, &target);
        renderer.glyph_atlas.end_frame();
        pixels
    };

    let scanlines = paint(&snap);
    for (y, scanline) in scanlines.iter().enumerate() {
        assert_eq!(
            scanline[12..20],
            [(16..18).contains(&y); 8],
            "upper block at {y}"
        );
        assert_eq!(
            scanline[20..28],
            [(22..33).contains(&y); 8],
            "lower block at {y}"
        );
    }
    assert_eq!(
        scanlines[20][..12],
        [
            false, false, true, true, true, true, true, true, true, true, false, false
        ],
    );

    let row = Arc::make_mut(&mut snap.rows[1]);
    row.prompt_start = false;
    row.cells.fill(" ".into());
    row.generation += 1;
    assert!(paint(&snap).iter().flatten().all(|&painted| !painted));
}

#[cfg(target_os = "linux")]
fn italic_and_osc66_cell_graphics_tile_at_fractional_pitch(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    let size = PhysicalSize::new(140, 134);
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    renderer.resize(size);
    let mut fonts = FontSystem::embedded(16.0, 1);
    fonts.set_cell_dimensions(8, 16).unwrap();
    let mut term = TestTerm::new(16, 8, 0, 16, 8);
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
    std::sync::Arc::make_mut(&mut snap.palette).bg = palette::Srgb::new(0, 0, 0);
    let layout = frame::frame_layout(&renderer, &fonts, &[], &snap);
    assert_eq!(layout.cell_h, 16.75);
    assert_eq!(layout.gutter_px, 12.0);

    let frame = ready_frame(&mut renderer);
    let source = frame.0.clone();
    assert!(
        renderer
            .render_frame(
                frame,
                &mut fonts,
                test_frame(&snap, started),
                FrameChrome::default(),
                Overlays::default(),
            )
            .is_some()
    );
    let pixels = frame_pixels(&renderer, &source);
    let scanlines: Vec<Vec<_>> = pixels
        .iter()
        .map(|line| line.iter().map(|pixel| pixel[..3] != [0; 3]).collect())
        .collect();
    assert!(
        scanlines[..17]
            .iter()
            .any(|line| line[36..52] == [true; 16])
    );
    for (y, line) in scanlines.iter().enumerate() {
        if y < 17 {
            assert_eq!(line[20..28], [true; 8], "full block at {y}");
            assert_eq!(line[12..76], line[76..140], "italic graphics at {y}");
        } else {
            assert_eq!(line[12..108], [y < 84; 96], "adjoining blocks at {y}");
            assert_eq!(line[108..124], [false; 16], "alignment padding at {y}");
            assert_eq!(
                line[124..140],
                [(50..84).contains(&y); 16],
                "aligned block at {y}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn frame_pixels(
    renderer: &Renderer,
    source: &wgpu::TextureView,
) -> Vec<Vec<[u8; 4]>> {
    let target = renderer.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: renderer.presentation.surface_config.width,
            height: renderer.presentation.surface_config.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: renderer.presentation.surface_view_format,
        texture_binding_view_dimension: None,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let mut encoder = renderer.device.create_command_encoder(&Default::default());
    renderer
        .pipelines
        .blitter
        .copy(&renderer.device, &mut encoder, source, &view);
    read_terminal_pixels(renderer, encoder, &target)
}

#[cfg(target_os = "linux")]
fn read_terminal_coverage(
    renderer: &Renderer,
    encoder: wgpu::CommandEncoder,
    target: &wgpu::Texture,
) -> Vec<Vec<bool>> {
    read_terminal_pixels(renderer, encoder, target)
        .into_iter()
        .map(|row| row.into_iter().map(|pixel| pixel[..3] != [0; 3]).collect())
        .collect()
}

#[cfg(target_os = "linux")]
fn read_terminal_pixels(
    renderer: &Renderer,
    mut encoder: wgpu::CommandEncoder,
    target: &wgpu::Texture,
) -> Vec<Vec<[u8; 4]>> {
    let stride = (4 * target.width()).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let output = renderer.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(stride) * u64::from(target.height()),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &output,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(stride),
                ..Default::default()
            },
        },
        target.size(),
    );
    renderer.queue.submit([encoder.finish()]);
    output.slice(..).map_async(wgpu::MapMode::Read, |result| {
        result.expect("map terminal pixels")
    });
    renderer
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    let pixels = output.slice(..).get_mapped_range().unwrap();
    pixels
        .chunks_exact(stride as usize)
        .map(|row| {
            row[..4 * target.width() as usize]
                .as_chunks::<4>()
                .0
                .to_vec()
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn initial_screen_uniform_matches_the_configured_surface(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    #[allow(deprecated)]
    let window = Arc::new(
        event_loop
            .create_window(Window::default_attributes())
            .unwrap(),
    );
    let prepared = Renderer::prepare(
        event_loop.owned_display_handle(),
        PowerPreference::default(),
    )
    .unwrap();
    let surface = prepared.surface_factory().create(window).unwrap();
    let renderer = Renderer::from_prepared(
        prepared,
        surface,
        PhysicalSize::new(0, 2),
        1.0,
        false,
        VSync::Off,
        Instant::now(),
    )
    .unwrap();
    assert_eq!(renderer.presentation.surface_config.width, 1);
    assert_eq!(renderer.presentation.surface_config.height, 2);

    let output = renderer.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: renderer.screen_size_buffer.size(),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = renderer.device.create_command_encoder(&Default::default());
    encoder.copy_buffer_to_buffer(&renderer.screen_size_buffer, 0, &output, 0, output.size());
    renderer.queue.submit([encoder.finish()]);
    output.slice(..).map_async(wgpu::MapMode::Read, |result| {
        result.expect("map screen size")
    });
    renderer
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("read screen size uniform");
    let bytes = output.slice(..).get_mapped_range().unwrap();
    assert_eq!(bytemuck::cast_slice::<_, f32>(&bytes), [1.0, 2.0, 0.0, 0.0]);
}

#[cfg(target_os = "linux")]
fn consecutive_frames_refresh_the_deep_image_mask_after_sgr_reset_and_cursor_changes(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    use renderer41::layout::IMAGE_CELL_BACKGROUND_Z;
    use terminal41::ColorSource;

    let mut fonts = FontSystem::new(None, 16.0, 1);
    let window_attributes = Window::default_attributes()
        .with_title("term41 row mask regression")
        .with_transparent(true)
        .with_inner_size(PhysicalSize::new(
            4 * fonts.cell_width(),
            fonts.cell_height(),
        ));
    // Wayland obtains the first configure when creating the window.
    #[allow(deprecated)]
    let window = Arc::new(event_loop.create_window(window_attributes).unwrap());
    let prepared = Renderer::prepare(
        event_loop.owned_display_handle(),
        PowerPreference::default(),
    )
    .expect("prepare Wayland renderer");
    eprintln!(
        "Graphics test adapter backend: {:?}",
        prepared.gpu.adapter.get_info().backend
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
    let cell_w = fonts.cell_width() as f32;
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
        display_width: renderer.presentation.surface_config.width,
        display_height: fonts.cell_height(),
        frame_index: 0,
        next_frame_in: None,
        z_index: IMAGE_CELL_BACKGROUND_Z - 1,
    };
    let mut term = TestTerm::new(4, 1, 0, fonts.cell_height(), fonts.cell_width());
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
    let mut render_frame = |r: &mut Renderer, snap: &TermSnapshot, ms, images: &[VisibleImage]| {
        let frame = ready_frame(r);
        let presented = r.render_frame(
            frame,
            &mut fonts,
            TerminalFrame {
                images,
                ..test_frame(snap, start + Duration::from_millis(ms))
            },
            FrameChrome::default(),
            Overlays::default(),
        );
        assert!(presented.is_some());
    };
    render_frame(&mut renderer, output.read(), 0, &[]);
    assert!(!renderer.uploads.images[ImageLayer::Under as usize].is_drawable());

    let mut check_frame = |r: &mut Renderer, snap: &TermSnapshot, ms, col: Option<u32>, repaint| {
        render_frame(r, snap, ms, std::slice::from_ref(&deep_image));
        let expected = col.map(|col| (col as f32 * cell_w, cell_w));
        let masks = r.terminal.terminal_layer.cutouts.row(0);
        assert_eq!(masks.len(), usize::from(expected.is_some()), "at {ms} ms");
        if let Some((left, width)) = expected {
            assert!((masks[0].x - left).abs() < 1e-5);
            assert!((masks[0].w - width).abs() < 1e-5);
        }
        assert!(r.uploads.images[ImageLayer::Under as usize].is_drawable());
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
        known_opaque: false,
        width: 1,
        height: 1,
        pixels: vec![0, 0, 255, 255],
        delay: None,
    };
    let wallpaper = renderer
        .prepare_background(wallpaper_path.clone(), 0.0, playback, Arc::new(first))
        .unwrap();
    wallpaper.install();
    check_frame(&mut renderer, snap, 1001, Some(2), false);
    for (elapsed_ms, dim, repaint) in [(1002, 0.5, true), (1003, 1.0, false), (1004, 0.0, true)] {
        renderer.set_background(Some(&wallpaper_path), dim);
        assert!(renderer.wallpaper.background_load.is_none());
        check_frame(&mut renderer, snap, elapsed_ms, Some(2), repaint);
    }
    renderer.resize(PhysicalSize::new(size.width + 1, size.height));
    render_frame(&mut renderer, snap, 1005, std::slice::from_ref(&deep_image));
    assert!(renderer.uploads.images[ImageLayer::Under as usize].is_drawable());

    render_frame(&mut renderer, snap, 1006, &[]);
    assert!(!renderer.uploads.images[ImageLayer::Under as usize].is_drawable());

    term.process(
        b"\x1b[?25l\x1b]11;#ff0000\x07\
          \x1b]21;transparent_background_color1=blue@0.5\x07\
          \x1b[H\x1b[48;2;0;0;255m \x1b[49m",
    );
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let snap = output.read();
    renderer.wallpaper.bg_alpha = 255;
    let format = renderer.presentation.surface_view_format;
    let target = renderer.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: renderer.presentation.surface_config.width,
            height: renderer.presentation.surface_config.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        texture_binding_view_dimension: None,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let cell_w = cell_w as u32;
    let mut green = VisibleImage {
        image: image41::DecodedImage::single_frame(1, 1, vec![0, 255, 0, 255]),
        kitty_pixel_revision: Some(2),
        display_width: cell_w,
        ..deep_image
    };
    for (ms, offset) in [(1007, cell_w), (1008, cell_w / 2), (1009, cell_w)] {
        green.cell_x_offset = offset;
        render_frame(&mut renderer, snap, ms, std::slice::from_ref(&green));
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        assert!(frame::encode_terminal_scene(
            &mut encoder,
            &view,
            &frame::TerminalScene::from_renderer(&renderer),
        ));
        let pixels = read_terminal_pixels(&renderer, encoder, &target);
        for (x, &pixel) in pixels[0].iter().enumerate().take((2 * cell_w) as usize) {
            let mut rgba = match (
                x < cell_w as usize,
                (offset..offset + cell_w).contains(&(x as u32)),
            ) {
                (true, true) => [0, 127, 128, 255],
                (true, false) => [0, 0, 128, 255],
                (false, true) => [0, 255, 0, 255],
                (false, false) => [255, 0, 0, 255],
            };
            if format == wgpu::TextureFormat::Bgra8Unorm {
                rgba.swap(0, 2);
            }
            assert_eq!(pixel, rgba, "image offset {offset}, pixel {x}");
        }
    }
}

#[cfg(target_os = "linux")]
fn wayland_renderer(
    event_loop: &winit::event_loop::EventLoop<()>,
    size: PhysicalSize<u32>,
    started: Instant,
    preference: PowerPreference,
) -> Renderer {
    #[allow(deprecated)]
    let window = event_loop
        .create_window(Window::default_attributes().with_inner_size(size))
        .unwrap();
    let prepared = Renderer::prepare(event_loop.owned_display_handle(), preference).unwrap();
    let size = window.inner_size();
    let surface = prepared.surface_factory().create(Arc::new(window)).unwrap();
    Renderer::from_prepared(prepared, surface, size, 1.0, true, VSync::Off, started).unwrap()
}

#[cfg(target_os = "linux")]
fn open_menus_emit_no_completion_foreground_or_background_geometry(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    use command_data41::CommandEditorCursorStyle;
    use command_data41::CommandLineView;
    use renderer41::GUTTER_MENU_ITEMS;
    use renderer41::POPUP_WIDTH_CELLS;
    use renderer41::TabInfo;

    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(48 * fonts.cell_width(), 14 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    let mut term = TestTerm::new(40, 12, 0, fonts.cell_height(), fonts.cell_width());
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
        view_id: ViewId(1),
        text: Default::default(),
        anchor_x: 0.0,
        anchor_y: layout.tab_bar_h,
        duration_text: None,
        hovered_item: Some(1),
    };
    let mut build =
        |tab_menu, gutter_popup: Option<&GutterPopup>, editor: Option<&CommandLineView>| {
            renderer.glyph_atlas.begin_frame(snap.drcs_generation);
            frame::build_render_geometry(
                &mut renderer,
                &mut fonts,
                &TerminalFrame {
                    view_id: ViewId(1),
                    snapshot: snap,
                    images: &[],
                    mode: TerminalFrameMode::Live,
                    blink_sampled_at: started,
                    selection: None,
                    hovered_link: None,
                },
                started,
                FrameChrome {
                    tabs: &tabs,
                    new_tab_text: "+".into(),
                    tab_menu,
                    gutter_popup,
                    command_editor: editor,
                    ..FrameChrome::default()
                },
                &Overlays::default().resolve(),
                &layout,
                &Default::default(),
                false,
            );
            renderer.glyph_atlas.end_frame();
            std::mem::take(&mut renderer.geometry)
        };
    let foreground = |geometry: &FgGeometry| -> Vec<_> {
        geometry
            .batches
            .iter()
            .flat_map(|batch| {
                batch
                    .quads
                    .iter()
                    .map(|quad| ([quad.top_x[0], quad.y[0]], quad.color))
            })
            .collect()
    };
    let open = build(None, None, Some(&editor));
    assert!(
        !open.overlays[OverlayLayer::Overlay as usize]
            .bg
            .vertices
            .is_empty()
    );
    for fg in [
        &open.overlays[OverlayLayer::Overlay as usize].fg,
        &open.overlays[OverlayLayer::Terminal as usize].fg,
    ] {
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
            &actual.overlays[OverlayLayer::Overlay as usize].fg
        } else {
            &actual.overlays[OverlayLayer::Top as usize].fg
        };
        assert!(!foreground(menu_fg).is_empty());
        for (actual, expected) in [
            (
                &actual.overlays[OverlayLayer::Overlay as usize].fg,
                &menu.overlays[OverlayLayer::Overlay as usize].fg,
            ),
            (
                &actual.overlays[OverlayLayer::Terminal as usize].fg,
                &menu.overlays[OverlayLayer::Terminal as usize].fg,
            ),
            (
                &actual.overlays[OverlayLayer::Top as usize].fg,
                &menu.overlays[OverlayLayer::Top as usize].fg,
            ),
        ] {
            assert_eq!(foreground(actual), foreground(expected));
        }
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(
                &actual.overlays[OverlayLayer::Overlay as usize].bg.vertices
            ),
            bytemuck::cast_slice::<_, u8>(
                &menu.overlays[OverlayLayer::Overlay as usize].bg.vertices
            )
        );
    }
    let closed = build(None, None, Some(&editor));
    assert_eq!(
        foreground(&closed.overlays[OverlayLayer::Overlay as usize].fg),
        foreground(&open.overlays[OverlayLayer::Overlay as usize].fg)
    );
    assert_eq!(
        foreground(&closed.overlays[OverlayLayer::Terminal as usize].fg),
        foreground(&open.overlays[OverlayLayer::Terminal as usize].fg)
    );
    assert_eq!(
        closed.overlays[OverlayLayer::Overlay as usize].bg.indices,
        open.overlays[OverlayLayer::Overlay as usize].bg.indices
    );
}

#[cfg(target_os = "linux")]
fn permission_approval_waits_for_dialog_glyphs(event_loop: &winit::event_loop::EventLoop<()>) {
    use renderer41::Dialog;
    use renderer41::PermissionModal;
    use renderer41::card::ConsentGeometry;

    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(48 * fonts.cell_width(), 14 * fonts.cell_height());
    let started = Instant::now();
    // The preference selects a separate shared device and atlas for this
    // scenario.
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::LowPower);
    let pin_text = "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345678o";
    let mut competing_atlas = renderer
        .glyph_atlas
        .share_empty_with_capacity(pin_text.len());
    competing_atlas.begin_frame(0);
    for ch in pin_text.chars() {
        let glyph = fonts
            .shape_row(&[ch.to_string().into()], &[CellAttrs::default()])
            .remove(0);
        assert!(
            competing_atlas
                .ensure_cached(
                    &renderer.device,
                    &renderer.queue,
                    &fonts,
                    font41::GlyphRasterRequest::unscaled(&glyph, [0; 3]),
                )
                .is_ok()
        );
    }
    let mut term = TestTerm::new(48, 14, 0, fonts.cell_height(), fonts.cell_width());
    term.process(pin_text.as_bytes());
    let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = snapshots.read();
    let overlays = Overlays {
        dialog: Some(Dialog::Permission(PermissionModal::new(
            "open this link".into(),
        ))),
        ..Default::default()
    };
    let Some(Dialog::Permission(modal)) = &overlays.dialog else {
        unreachable!();
    };
    let consent = ConsentGeometry {
        cell: (fonts.cell_width() as f32, fonts.cell_height() as f32),
        surface: (
            renderer.presentation.surface_config.width as f32,
            renderer.presentation.surface_config.height as f32,
        ),
        tab_bar_h: 0.0,
    };
    modal.acknowledge_if_readable(consent, started);
    assert!(modal.approval_ready(consent, started + Duration::from_secs(1)));
    let mut render = |renderer: &mut Renderer| {
        let frame = ready_frame(renderer);
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    test_frame(snap, started),
                    FrameChrome::default(),
                    Overlays {
                        dialog: Some(Dialog::Permission(modal.clone())),
                        ..Default::default()
                    },
                )
                .is_some()
        );
        modal.approval_ready(consent, Instant::now() + Duration::from_secs(1))
    };
    for retry_expected in [true, true, true, false, false] {
        assert!(!render(&mut renderer));
        assert!(
            renderer.uploads.overlays[OverlayLayer::Dialog as usize]
                .fg
                .is_drawable()
        );
        assert_eq!(renderer.frame_retry_wait().is_some(), retry_expected);
    }
    competing_atlas.end_frame();
    assert_eq!(renderer.frame_retry_wait(), Some(Duration::ZERO));
    assert!(render(&mut renderer));
    assert_eq!(renderer.frame_retry_wait(), None);

    // Terminal misses should not disqualify a frame whose dialog was complete.
    renderer.reset_glyph_atlas();
    assert!(render(&mut renderer));
    assert!(renderer.glyph_atlas.capacity_missed());
}

#[cfg(target_os = "linux")]
fn frozen_terminal_retries_incomplete_rows(event_loop: &winit::event_loop::EventLoop<()>) {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(4 * fonts.cell_width(), 2 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer =
        wayland_renderer(event_loop, size, started, PowerPreference::HighPerformance);
    // Keep the status line's gutter marker out of the constrained atlas.
    renderer.set_gutter_enabled(false);
    let mut competing_atlas = renderer.glyph_atlas.share_empty_with_capacity(2);
    competing_atlas.begin_frame(0);
    for glyph in fonts.shape_row(&["A".into(), "B".into()], &[CellAttrs::default(); 2]) {
        assert!(
            competing_atlas
                .ensure_cached(
                    &renderer.device,
                    &renderer.queue,
                    &fonts,
                    font41::GlyphRasterRequest::unscaled(&glyph, [0; 3]),
                )
                .is_ok()
        );
    }

    let mut term = TestTerm::new(4, 2, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[2$~\x1b[?25lX");
    let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let mut render = |renderer: &mut Renderer, snap: &TermSnapshot, frozen| {
        let frame = ready_frame(renderer);
        let source = frame.0.clone();
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    TerminalFrame {
                        mode: if frozen {
                            TerminalFrameMode::Frozen {
                                refresh_rows: false,
                            }
                        } else {
                            TerminalFrameMode::Live
                        },
                        ..test_frame(snap, started)
                    },
                    FrameChrome::default(),
                    Overlays::default(),
                )
                .is_some()
        );
        source
    };

    let original = output.read().clone();
    render(&mut renderer, &original, false);
    assert!(renderer.timers.frame_retry_at.is_some());
    assert!(!renderer.uploads.terminal.fg.is_drawable());

    term.process(b"\rY\x1b[6 q\x1b[?25h\x1b[1$}\x1b[44m \x1b[0$}");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    let incoming = output.read();
    assert_eq!(incoming.rows[0].cells[0], "Y");
    let snap = renderer41::frame_state::suspended_terminal_snapshot(&original, incoming);
    assert_eq!(snap.status_line_row, Some(1));
    render(&mut renderer, &snap, true);
    assert!(renderer.timers.frame_retry_at.is_some());
    assert!(!renderer.uploads.terminal.fg.is_drawable());
    assert!(renderer.uploads.terminal_clear.has_indices);

    renderer.resize(PhysicalSize::new(
        renderer.presentation.surface_config.width,
        renderer.presentation.surface_config.height,
    ));
    competing_atlas.end_frame();
    let recovered = render(&mut renderer, &snap, true);
    assert!(renderer.uploads.terminal.fg.is_drawable());
    assert_eq!(renderer.terminal.terminal_rows.rows()[0].cells[0], "X");
    let recovered = frame_pixels(&renderer, &recovered);
    assert!(!renderer.uploads.terminal_cursor.has_indices);
    assert!(renderer.timers.frame_retry_at.is_none());

    render(&mut renderer, &snap, true);
    assert!(!renderer.uploads.terminal_clear.has_indices);
    assert!(!renderer.uploads.terminal.fg.is_drawable());

    // Only the terminal body freezes. The status line continues to update.
    let mut reference = original;
    Arc::make_mut(&mut reference).rows[1] = snap.rows[1].clone();
    renderer.invalidate_terminal_rows();
    let clean = render(&mut renderer, &reference, false);
    let expected = frame_pixels(&renderer, &clean);
    for (row, pixels) in expected.iter().enumerate() {
        assert_eq!(&recovered[row], pixels, "recovered scanline {row}");
    }
}

#[cfg(target_os = "linux")]
fn terminal_rows_reuse_pixels_after_an_oversized_glyph(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    fonts.set_cell_dimensions(64, fonts.cell_height()).unwrap();
    let size = PhysicalSize::new(4 * fonts.cell_width(), 2 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    renderer.glyph_atlas = GlyphAtlas::with_texture_limit(&renderer.device, 32);
    renderer.set_gutter_enabled(false);

    let mut term = TestTerm::new(4, 2, 0, fonts.cell_height(), fonts.cell_width());
    // The regular H fits. The full-cell downloaded glyph exceeds the limit.
    term.process(b"\x1b[?25lH\x1bP1;0;1;6;0;2;16;0{ @~~~~~~\x1b\\\x1b( @!");
    let (_, mut snapshots) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let snap = snapshots.read();
    assert_eq!(snap.rows[0].cells[1], font41::encode_drcs_cell(0).unwrap());
    for repaints_rows in [true, false] {
        let frame = ready_frame(&mut renderer);
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    test_frame(snap, started),
                    FrameChrome::default(),
                    Overlays::default(),
                )
                .is_some()
        );
        assert_eq!(renderer.uploads.terminal_clear.has_indices, repaints_rows);
        assert_eq!(renderer.uploads.terminal.fg.is_drawable(), repaints_rows);
        assert!(renderer.timers.frame_retry_at.is_none());
    }
}

pub(super) fn snapshot(
    cols: u32,
    rows: u32,
) -> TermSnapshot {
    use renderer41::row_cache::blank_row;
    use terminal41::test_support::empty_snapshot;

    let mut snap = empty_snapshot(cols, rows);
    snap.rows = (0..rows)
        .map(|row| blank_row(row, cols, &snap.palette).into())
        .collect();
    snap
}

mod geometry_tests {
    use std::sync::Arc;

    use font41::attrs::CellAttrs;
    use palette::Srgb;
    use terminal41::LineAttr;

    use super::dirty_rect_clear_geometry;
    use super::frame::surface_clear_color;
    use super::row_cache::cell_background_cutout;
    use super::snapshot;

    #[test]
    fn surface_base_uses_the_palette_and_window_opacity() {
        let mut snap = snapshot(4, 1);
        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(30, 60, 90);
        std::sync::Arc::make_mut(&mut snap.palette).fg = Srgb::new(90, 60, 30);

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

    #[cfg(target_os = "linux")]
    pub(super) fn visible_blinking_text_schedules_its_next_phase(
        event_loop: &winit::event_loop::EventLoop<()>
    ) {
        use std::time::Duration;
        use std::time::Instant;

        use super::FontSystem;
        use super::Overlays;
        use super::PhysicalSize;
        use super::frame;
        use super::wayland_renderer;

        let mut fonts = FontSystem::new(None, 16.0, 1);
        let size = PhysicalSize::new(4 * fonts.cell_width(), fonts.cell_height());
        let started = Instant::now();
        let mut renderer =
            wayland_renderer(event_loop, size, started, super::PowerPreference::default());
        let mut snap = snapshot(4, 1);
        Arc::make_mut(&mut snap.rows[0]).line_attr = LineAttr::DoubleWidth;
        let layout = frame::frame_layout(&renderer, &fonts, &[], &snap);
        let sampled_at = started + Duration::from_millis(240);

        // Only the first two cells fit on a double-width row.
        let slow = CellAttrs::BLINK;
        let rapid = CellAttrs::RAPID_BLINK;
        let empty = CellAttrs::empty();
        for (visible_attrs, next_phase_ms) in [
            ([slow, empty], Some(500)),
            ([slow, rapid], Some(250)),
            ([empty, empty], None),
        ] {
            let row = Arc::make_mut(&mut snap.rows[0]);
            row.attrs[..2].copy_from_slice(&visible_attrs);
            row.attrs[2] = rapid;
            row.generation += 1;

            super::super::row_cache::apply_terminal_snapshot_rows(
                &mut renderer.terminal,
                view41::ViewId(1),
                &snap,
                0,
                None,
                None,
            );
            renderer.glyph_atlas.begin_frame(snap.drcs_generation);
            frame::build_render_geometry(
                &mut renderer,
                &mut fonts,
                &super::TerminalFrame {
                    view_id: view41::ViewId(1),
                    snapshot: &snap,
                    images: &[],
                    mode: super::TerminalFrameMode::Live,
                    blink_sampled_at: sampled_at,
                    selection: None,
                    hovered_link: None,
                },
                sampled_at,
                super::FrameChrome::default(),
                &Overlays::default().resolve(),
                &layout,
                &Default::default(),
                false,
            );
            renderer.glyph_atlas.end_frame();

            assert_eq!(
                renderer.timers.text_blink_deadline,
                next_phase_ms.map(|ms| started + Duration::from_millis(ms))
            );
        }
    }
}

#[test]
fn glyph_atlas_retries_are_delayed_and_bounded() {
    let now = Instant::now();
    let mut retries = 0;
    let deadline = Some(now + Duration::from_millis(16));
    assert_eq!(glyph_retry_deadline(&mut retries, false, now), None);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), None);

    assert_eq!(glyph_retry_deadline(&mut retries, true, now), None);
    assert_eq!(glyph_retry_deadline(&mut retries, false, now), None);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), deadline);
    assert_eq!(glyph_retry_deadline(&mut retries, true, now), None);
}

#[cfg(target_os = "linux")]
fn changing_snapshots_and_completed_rows_keep_glyph_retries_scheduled(
    event_loop: &winit::event_loop::EventLoop<()>
) {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let size = PhysicalSize::new(2 * fonts.cell_width(), 5 * fonts.cell_height());
    let started = Instant::now();
    let mut renderer = wayland_renderer(event_loop, size, started, PowerPreference::default());
    renderer.glyph_atlas = GlyphAtlas::new(&renderer.device).share_empty_with_capacity(1);
    renderer.set_gutter_enabled(false);

    let mut term = TestTerm::new(2, 5, 0, fonts.cell_height(), fonts.cell_width());
    term.process(b"\x1b[?25lAA\r\nBB\r\nCC\r\nDD\r\nEE");
    let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let mut render = |renderer: &mut Renderer, snap: &TermSnapshot| {
        let frame = ready_frame(renderer);
        assert!(
            renderer
                .render_frame(
                    frame,
                    &mut fonts,
                    test_frame(snap, started),
                    FrameChrome::default(),
                    Overlays::default(),
                )
                .is_some()
        );
    };
    for &glyph in b"FGHI" {
        term.process(b"\x1b[H");
        term.process(&[glyph; 2]);
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        render(&mut renderer, output.read());
        assert!(renderer.frame_retry_wait().is_some());
    }

    // After output stops, each retry bakes one more row and releases its slot.
    for complete in 2..=5 {
        render(&mut renderer, output.read());
        assert!(renderer.uploads.terminal.fg.is_drawable());
        assert_eq!(renderer.frame_retry_wait().is_some(), complete < 5);
    }

    // Two distinct glyphs in one row cannot fit, so this scene stops retrying.
    term.process(b"\x1b[HXY");
    terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
    render(&mut renderer, output.read());
    for _ in 0..MAX_GLYPH_RETRIES {
        render(&mut renderer, output.read());
    }
    assert!(renderer.glyph_atlas.capacity_missed());
    assert_eq!(renderer.frame_retry_wait(), None);
}
