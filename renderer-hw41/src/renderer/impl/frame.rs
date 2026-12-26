use std::time::Instant;

use font41::FontSystem;
use renderer41::ResolvedOverlays;
use renderer41::consent::ConsentGeometry;
use renderer41::frame_overlay::OverlayLayer;
use renderer41::frame_overlay::OverlayPass;
use renderer41::overlay::ImeAnchor;
use renderer41::paint::ImageCoverage;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use view41::ViewId;

use super::ClipRect;
use super::FgQuad;
use super::FrameLayout;
use super::GeometryUpload;
use super::ImageGeometry;
use super::ImageLayer;
use super::ImageQuad;
use super::ImageVertex;
use super::PageGeometryUpload;
use super::Renderer;
use super::RendererUploads;
use super::TabBarEntry;
use super::TerminalLayer;
use super::chrome::GlyphUploader;
use super::chrome::render_command_editor;
use super::chrome::render_overlay;
use super::chrome::render_overlay_label;
use super::chrome::render_status_line_chrome;
use super::chrome::render_tab_bar_layer;
use super::chrome::render_tab_tooltip;
use super::clip_image_quad;
use super::dirty_rect_clear_geometry;
use super::geometry::push_page_quad;
use super::pipelines::BgPipeline;
use super::push_rect;
use super::row_cache::RowPaintContext;
use super::row_cache::RowRenderInput;
use super::row_cache::render_terminal_rows;
use super::upload_image_geometry;
use super::uploads::FgGeometryUpload;
use crate::renderer::background::Background;
use crate::renderer::glyph_atlas::GlyphAtlas;
use crate::renderer::image_atlas::IMAGE_ATLAS_SIZE;
use crate::renderer::image_atlas::ImageAtlas;
use crate::renderer::image_atlas::ImagePixels;

pub(super) fn frame_layout(
    renderer: &Renderer,
    font_system: &FontSystem,
    tabs: &[TabBarEntry],
    snap: &TermSnapshot,
) -> FrameLayout {
    FrameLayout::for_snapshot(
        font_system,
        renderer.gutter_width_px(font_system.cell_width()),
        !tabs.is_empty(),
        renderer.presentation.surface_config.height,
        snap,
    )
}

pub(super) fn fill_image_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image_atlas: &mut ImageAtlas,
    view_id: ViewId,
    ordered_images: &[&VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
    mut coverage: Option<&mut Vec<ClipRect>>,
    geometry: &mut ImageGeometry,
) {
    geometry.clear();

    for &vis in ordered_images {
        let clip = content_clip.for_image(vis, layout);
        let (base_x, base_y, display_width, display_height) = layout.image_rect(vis);
        let clip = ClipRect {
            left: clip.left.max(base_x),
            top: clip.top.max(base_y),
            right: clip.right.min(base_x + display_width),
            bottom: clip.bottom.min(base_y + display_height),
        };
        if !covers_pixel_centers(clip) {
            continue;
        }
        let Some(pixels) = ImagePixels::new(
            &vis.image,
            vis.frame_index,
            vis.source_bounds(),
            [display_width, display_height],
        ) else {
            continue;
        };
        let [sampled_width, sampled_height] = pixels.sampled_size;
        let scale_x = display_width / sampled_width as f32;
        let scale_y = display_height / sampled_height as f32;
        let target_x = |x| base_x + x as f32 * scale_x;
        let target_y = |y| base_y + y as f32 * scale_y;

        let mut drew_image = false;
        for region in pixels.regions() {
            let tile_clip = ClipRect {
                left: clip.left.max(target_x(region.src_x)),
                top: clip.top.max(target_y(region.src_y)),
                right: clip.right.min(target_x(region.src_x + region.width)),
                bottom: clip.bottom.min(target_y(region.src_y + region.height)),
            };
            if !covers_pixel_centers(tile_clip) {
                continue;
            }
            let tile =
                image_atlas.ensure_tile(device, queue, (view_id, vis.into()), &pixels, &region);
            let a = tile.alloc;
            let [left, top, right, bottom] = region.padding;
            let u0 = a.x as f32 / IMAGE_ATLAS_SIZE as f32;
            let v0 = a.y as f32 / IMAGE_ATLAS_SIZE as f32;
            let u1 = (a.x + a.width) as f32 / IMAGE_ATLAS_SIZE as f32;
            let v1 = (a.y + a.height) as f32 / IMAGE_ATLAS_SIZE as f32;
            let Some(vertices) = clip_image_quad(
                ImageQuad {
                    left: target_x(region.src_x - left),
                    top: target_y(region.src_y - top),
                    right: target_x(region.src_x + region.width + right),
                    bottom: target_y(region.src_y + region.height + bottom),
                    u0,
                    v0,
                    u1,
                    v1,
                },
                tile_clip,
            ) else {
                continue;
            };
            push_page_quad(geometry, tile.page_index, &vertices);
            drew_image = true;
        }
        if drew_image && let Some(coverage) = coverage.as_deref_mut() {
            coverage.push(clip);
        }
    }
}

#[cfg(test)]
pub(super) fn build_image_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image_atlas: &mut ImageAtlas,
    view_id: ViewId,
    ordered_images: &[&VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
    coverage: Option<&mut Vec<ClipRect>>,
) -> ImageGeometry {
    let mut geometry = ImageGeometry::default();
    fill_image_geometry(
        device,
        queue,
        image_atlas,
        view_id,
        ordered_images,
        layout,
        content_clip,
        coverage,
        &mut geometry,
    );
    geometry
}

fn covers_pixel_centers(clip: ClipRect) -> bool {
    // The rasterizer includes centers on the top and left edges and excludes
    // those on the bottom and right edges.
    let pixel_start = renderer41::paint::pixel_edge;
    pixel_start(clip.left) < pixel_start(clip.right)
        && pixel_start(clip.top) < pixel_start(clip.bottom)
}

pub(super) fn surface_clear_color(
    snap: &TermSnapshot,
    bg_alpha: u8,
) -> wgpu::Color {
    let background = renderer41::paint::background_paint(
        renderer41::paint::terminal_base_paint(snap),
        bg_alpha,
        false,
    );
    let alpha = f64::from(background.alpha) / 255.0;
    wgpu::Color {
        r: f64::from(background.red) / 255.0 * alpha,
        g: f64::from(background.green) / 255.0 * alpha,
        b: f64::from(background.blue) / 255.0 * alpha,
        a: alpha,
    }
}

pub(super) struct FrameGeometry {
    pub ime_anchor: Option<ImeAnchor>,
    pub dialog_text_complete: bool,
    pub tab_spark_animates: bool,
    pub consent_geometry: ConsentGeometry,
    pub gutter: f32,
}

pub(super) fn build_render_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    terminal: &super::TerminalFrame<'_>,
    now: Instant,
    chrome: super::FrameChrome<'_>,
    overlays: &ResolvedOverlays<'_>,
    layout: &FrameLayout,
    deep_image_coverage: &ImageCoverage,
    reuse_terminal_layer: bool,
) -> FrameGeometry {
    let snap = terminal.snapshot;
    if !reuse_terminal_layer {
        renderer.terminal.terminal_layer.surface_clear_color =
            surface_clear_color(snap, renderer.wallpaper.bg_alpha);
    }
    let row_paint = RowPaintContext {
        surface: (
            renderer.presentation.surface_config.width,
            renderer.presentation.surface_config.height,
        ),
        has_wallpaper: renderer.has_wallpaper(),
        bg_alpha: renderer.wallpaper.bg_alpha,
    };
    let surface_size = (row_paint.surface.0 as f32, row_paint.surface.1 as f32);
    let gutter = renderer.gutter_width_px(font_system.cell_width());
    let scene = renderer41::build_frame_overlay_scene(
        snap,
        terminal.images,
        terminal.mode,
        renderer.terminal.terminal_rows.rows(),
        chrome,
        overlays,
        layout,
        gutter,
        surface_size,
        font_system,
        now,
        &mut renderer.timers.bell_started,
    );
    let geometry = &mut renderer.geometry;
    geometry.clear();
    let mut uploader = GlyphUploader {
        device: &renderer.device,
        queue: &renderer.queue,
        atlas: &mut renderer.glyph_atlas,
    };
    // Pin dialog glyphs before the terminal and chrome consume atlas space.
    let dialog_text_complete = scene.dialog.is_none_or(|dialog| {
        render_overlay(
            &mut uploader,
            font_system,
            dialog,
            &scene.chrome_layout,
            &mut geometry.overlays[OverlayLayer::Dialog as usize],
        )
    });
    render_terminal_rows(
        &mut renderer.terminal,
        &mut renderer.timers,
        &mut uploader,
        font_system,
        RowRenderInput {
            paint: row_paint,
            snap,
            layout,
            deep_image_coverage,
            command_editor: scene.command_editor,
            suspend_terminal_area: reuse_terminal_layer,
            allow_cursor_blink: true,
            frame_time: terminal.blink_sampled_at,
        },
        geometry,
    );

    if let Some(bell) = scene.bell {
        let bg = &mut geometry.bell.bg;
        push_rect(
            0.0,
            0.0,
            surface_size.0,
            surface_size.1,
            super::pack_color(&bell.color, bell.alpha),
            &mut bg.vertices,
            &mut bg.indices,
        );
    }
    if snap.status_line_row.is_some() {
        render_status_line_chrome(
            &mut uploader,
            font_system,
            snap,
            surface_size.0,
            layout,
            &mut geometry.status_line,
        );
    }
    let elapsed = now.saturating_duration_since(renderer.timers.app_started);
    if let Some(plan) = scene.tab_bar.as_ref() {
        render_tab_bar_layer(
            &mut uploader,
            font_system,
            plan,
            surface_size.0,
            layout.tab_bar_h,
            elapsed,
            false,
            &mut geometry.chrome,
        );
        render_tab_bar_layer(
            &mut uploader,
            font_system,
            plan,
            surface_size.0,
            layout.tab_bar_h,
            elapsed,
            true,
            &mut geometry.dragged_tab,
        );
        if scene.top_overlay.tab_tooltip
            && let Some(tooltip) = plan.tooltip.as_ref()
        {
            render_tab_tooltip(
                &mut uploader,
                font_system,
                tooltip,
                layout.tab_bar_h,
                surface_size.1,
                &scene.card_style,
                &mut geometry.tab_tooltip,
            );
        }
    }
    let terminal_overlay = &mut geometry.overlays[OverlayLayer::Terminal as usize];
    render_overlay(
        &mut uploader,
        font_system,
        scene.terminal_overlay,
        layout,
        terminal_overlay,
    );
    for label in scene.terminal_ghost {
        render_overlay_label(
            &mut uploader,
            font_system,
            &label,
            layout,
            &mut terminal_overlay.fg,
        );
    }
    let overlay = &mut geometry.overlays[OverlayLayer::Overlay as usize];
    render_command_editor(
        &mut uploader,
        font_system,
        scene.overlay.completion,
        layout,
        overlay,
    );
    if let Some(menu) = scene.overlay.tab_menu {
        render_overlay(
            &mut uploader,
            font_system,
            menu,
            &scene.chrome_layout,
            overlay,
        );
    }
    let top = &mut geometry.overlays[OverlayLayer::Top as usize];
    if let Some(tooltip) = scene.top_overlay.image_tooltip {
        render_overlay(&mut uploader, font_system, tooltip, layout, top);
    }
    if let Some(popup) = scene.top_overlay.gutter_popup {
        render_overlay(&mut uploader, font_system, popup, &scene.chrome_layout, top);
    }
    if let Some(toast) = scene.toast {
        render_overlay(
            &mut uploader,
            font_system,
            toast,
            &scene.chrome_layout,
            &mut geometry.overlays[OverlayLayer::Toast as usize],
        );
    }
    FrameGeometry {
        ime_anchor: scene.ime_anchor,
        dialog_text_complete,
        tab_spark_animates: scene.tab_spark_animates,
        consent_geometry: scene.consent_geometry,
        gutter: scene.chrome_layout.gutter_px,
    }
}

pub(super) fn upload_surface_cutouts(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    upload: &mut GeometryUpload,
    layer: &mut TerminalLayer,
    bg_alpha: u8,
    has_deep_images: bool,
) {
    // At partial opacity, the base and cell would otherwise both add alpha.
    let cutouts_needed = bg_alpha < 255 || has_deep_images;
    let Some(rects) = layer.cutouts.take_update(cutouts_needed) else {
        return;
    };
    let (vertices, indices) = dirty_rect_clear_geometry(rects);
    upload.upload(
        device,
        queue,
        "surface_clear_verts",
        "surface_clear_idx",
        &vertices,
        &indices,
    );
}

pub(super) fn upload_render_geometry(renderer: &mut Renderer) {
    let geometry = &renderer.geometry;
    let images = &renderer.image_geometry;
    let device = &renderer.device;
    let queue = &renderer.queue;

    let (terminal_clear_vertices, terminal_clear_indices) =
        dirty_rect_clear_geometry(geometry.terminal_dirty_rects.iter());
    renderer.uploads.terminal_clear.upload(
        device,
        queue,
        "terminal_clear_verts",
        "terminal_clear_idx",
        &terminal_clear_vertices,
        &terminal_clear_indices,
    );
    upload_surface_cutouts(
        device,
        queue,
        &mut renderer.uploads.surface_clear,
        &mut renderer.terminal.terminal_layer,
        renderer.wallpaper.bg_alpha,
        !images[ImageLayer::Under as usize].batches.is_empty(),
    );
    renderer.uploads.terminal_decorations.upload(
        device,
        queue,
        "terminal_decorations_verts",
        "terminal_decorations_idx",
        &geometry.terminal_decorations.vertices,
        &geometry.terminal_decorations.indices,
    );
    renderer.uploads.terminal_cursor.upload(
        device,
        queue,
        "terminal_cursor_verts",
        "terminal_cursor_idx",
        &geometry.terminal_cursor.vertices,
        &geometry.terminal_cursor.indices,
    );
    renderer.uploads.terminal.upload(
        device,
        queue,
        &geometry.terminal,
        ("terminal_bg_verts", "terminal_bg_idx"),
    );
    renderer.uploads.status_line.upload(
        device,
        queue,
        &geometry.status_line,
        ("status_line_bg", "status_line_indices"),
    );
    renderer
        .uploads
        .chrome
        .upload(device, queue, &geometry.chrome, ("bg_verts", "bg_idx"));
    for layer in OverlayLayer::ORDER {
        renderer.uploads.overlays[layer as usize].upload(
            device,
            queue,
            &geometry.overlays[layer as usize],
            ("overlay_bg", "overlay_indices"),
        );
    }
    for (upload, paint) in [
        (&mut renderer.uploads.bell, &geometry.bell),
        (&mut renderer.uploads.dragged_tab, &geometry.dragged_tab),
        (&mut renderer.uploads.tab_tooltip, &geometry.tab_tooltip),
    ] {
        upload.upload(device, queue, paint, ("chrome_bg", "chrome_indices"));
    }
    for layer in ImageLayer::ORDER {
        upload_image_geometry(
            device,
            queue,
            &mut renderer.uploads.images[layer as usize],
            &images[layer as usize],
        );
    }
}

pub(super) fn submit_render_passes(
    renderer: &mut Renderer,
    view: &wgpu::TextureView,
) -> bool {
    let upload = tracing::trace_span!(target: "term41_render", "upload_geometry").entered();
    upload_render_geometry(renderer);
    drop(upload);
    submit_scene(renderer, view, true)
}

pub(super) fn submit_scene(
    renderer: &mut Renderer,
    view: &wgpu::TextureView,
    update_rows: bool,
) -> bool {
    let encode = tracing::trace_span!(target: "term41_render", "encode_commands").entered();
    let mut encoder = renderer
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

    if update_rows {
        update_terminal_layer(renderer, &mut encoder);
    }

    let scene = TerminalScene::from_renderer(renderer);
    if let Some(scene_view) = renderer.post_process.scene_view() {
        if !encode_terminal_scene(&mut encoder, scene_view, &scene) {
            return false;
        }
        renderer.post_process.encode(
            &mut encoder,
            view,
            renderer.terminal.terminal_layer.surface_clear_color,
        );
    } else if !encode_terminal_scene(&mut encoder, view, &scene) {
        return false;
    }

    encode_chrome(&mut encoder, view, &scene);
    encode_overlays(renderer, &mut encoder, view);

    drop(encode);
    let commands = tracing::trace_span!(target: "term41_render", "finish_encoder")
        .in_scope(|| encoder.finish());
    tracing::trace_span!(target: "term41_render", "queue_submit")
        .in_scope(|| renderer.queue.submit(Some(commands)).is_some())
}

fn encode_overlays(
    renderer: &Renderer,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) {
    let uploads = &renderer.uploads;
    let layers = overlay_uploads(uploads);
    if layers
        .iter()
        .any(|layer| layer.bg.has_indices || layer.fg.is_drawable())
    {
        let mut pass = color_pass(encoder, view, "overlay_pass", wgpu::LoadOp::Load);
        for layer in layers {
            draw_bg_upload(
                &mut pass,
                &renderer.pipelines.bg_pipeline.overlay,
                &renderer.screen_size_bind_group,
                &layer.bg,
            );
            draw_fg_upload(
                &mut pass,
                &renderer.pipelines.fg_pipeline,
                &renderer.screen_size_bind_group,
                &renderer.glyph_atlas,
                &layer.fg,
            );
        }
    }
}

fn overlay_uploads(uploads: &RendererUploads) -> [&super::uploads::PaintLayerUpload; 8] {
    OverlayPass::ORDER.map(|pass| match pass {
        OverlayPass::Bell => &uploads.bell,
        OverlayPass::Layer(layer) => &uploads.overlays[layer as usize],
        OverlayPass::DraggedTab => &uploads.dragged_tab,
        OverlayPass::TabTooltip => &uploads.tab_tooltip,
    })
}

#[cfg(test)]
#[test]
fn hardware_orders_overlay_uploads_back_to_front() {
    let uploads = RendererUploads::default();
    let layers = overlay_uploads(&uploads);
    let expected = [
        &uploads.bell,
        &uploads.overlays[OverlayLayer::Terminal as usize],
        &uploads.dragged_tab,
        &uploads.overlays[OverlayLayer::Overlay as usize],
        &uploads.tab_tooltip,
        &uploads.overlays[OverlayLayer::Top as usize],
        &uploads.overlays[OverlayLayer::Toast as usize],
        &uploads.overlays[OverlayLayer::Dialog as usize],
    ];
    assert!(
        layers
            .into_iter()
            .zip(expected)
            .all(|(actual, expected)| std::ptr::eq(actual, expected))
    );
    assert!(
        layers
            .into_iter()
            .all(|layer| !std::ptr::eq(layer, &uploads.status_line))
    );
}

#[cfg(test)]
#[test]
#[ignore = "requires a graphics adapter"]
fn status_line_highlight_and_marker_run_through_post_process_shaders() {
    use config41::BuiltinShader;
    use config41::ShaderSource;
    use palette::Srgb;
    use wgpu::TextureFormat;
    use wgpu::util::DeviceExt;

    use super::geometry::PaintLayer;
    use super::pipelines::build_pipeline_for_format;
    use super::vertices::pack_color;
    use crate::renderer::background;
    use crate::renderer::post_process::PostProcess;
    use crate::renderer::post_process::PostProcessFrameInput;

    let (device, queue) = crate::graphics_device();
    let format = TextureFormat::Rgba8Unorm;
    let mut fonts = FontSystem::embedded(16.0, 1);
    fonts.set_cell_dimensions(8, 16).unwrap();

    let tab_bar_h = renderer41::layout::tab_bar_height(fonts.cell_height());
    let gutter = renderer41::compute_gutter_width(fonts.cell_width());
    let width = gutter + 16 * fonts.cell_width();
    let height = tab_bar_h + 4 * fonts.cell_height();

    let mut snap = super::tests::snapshot(16, 3);
    snap.total_rows = 4;
    snap.status_line_row = Some(3);
    snap.cursor = None;
    let border_rgb = Srgb::new(255, 0, 0);
    let status_bg = Srgb::new(0, 0, 0);
    std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(0, 0, 0);
    std::sync::Arc::make_mut(&mut snap.palette).status_line_fg_override = Some(border_rgb);
    std::sync::Arc::make_mut(&mut snap.palette).status_line_bg_override = Some(status_bg);
    snap.rows
        .push(renderer41::paint::local_status_line_row("", 16, 3, 2, &snap.palette).into());

    let layout = FrameLayout::for_snapshot(&fonts, gutter, true, height, &snap);
    let screen_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test_screen_size"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    let screen_uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("test_screen_uniform"),
        contents: bytemuck::cast_slice(&[width as f32, height as f32, 0.0, 0.0]),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let screen = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("test_screen_bg"),
        layout: &screen_layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: screen_uniform.as_entire_binding(),
        }],
    });

    let mut glyph_atlas = GlyphAtlas::new(&device);
    let image_atlas = ImageAtlas::new(&device);
    let pipelines = build_pipeline_for_format(
        format,
        &device,
        None,
        &screen_layout,
        &background::bind_group_layout(&device),
        glyph_atlas.bind_group_layout(),
        image_atlas.bind_group_layout(),
    );
    let nearest = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });
    let linear = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let layer = TerminalLayer::new(
        &device,
        image_atlas.bind_group_layout(),
        &nearest,
        format,
        width,
        height,
    );

    glyph_atlas.begin_frame(snap.drcs_generation);
    let mut status_geometry = PaintLayer::default();
    let mut uploader = GlyphUploader {
        device: &device,
        queue: &queue,
        atlas: &mut glyph_atlas,
    };
    render_status_line_chrome(
        &mut uploader,
        &mut fonts,
        &snap,
        width as f32,
        &layout,
        &mut status_geometry,
    );
    let mut chrome_geometry = PaintLayer::default();
    push_rect(
        0.0,
        0.0,
        width as f32,
        tab_bar_h as f32,
        pack_color(&Srgb::new(0, 255, 0), 255),
        &mut chrome_geometry.bg.vertices,
        &mut chrome_geometry.bg.indices,
    );

    let mut uploads = RendererUploads::default();
    uploads.status_line.upload(
        &device,
        &queue,
        &status_geometry,
        ("status_line_bg", "status_line_indices"),
    );
    uploads
        .chrome
        .upload(&device, &queue, &chrome_geometry, ("bg_verts", "bg_idx"));

    let pp_layout = crate::renderer::filterable_texture_layout(&device, "test_pp_tex");
    let mut post_process =
        PostProcess::new(&device, format, pp_layout, nearest, linear, Instant::now());
    let dst = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test_status_dst"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let dst_view = dst.create_view(&Default::default());

    let readback = |device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture| {
        let bytes_per_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test_readback"),
            size: u64::from(bytes_per_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((width * height) as usize);
        for row in 0..height as usize {
            let row_start = row * bytes_per_row as usize;
            for col in 0..width as usize {
                let offset = row_start + col * 4;
                out.push([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]);
            }
        }
        drop(data);
        buffer.unmap();
        out
    };

    let render_with_shaders = |post_process: &mut PostProcess, sources: &[ShaderSource]| {
        let warnings = post_process.set_shaders(&device, sources);
        assert!(
            warnings.is_empty(),
            "unexpected shader warnings: {warnings:?}"
        );
        post_process.prepare_frame(
            &device,
            &queue,
            PostProcessFrameInput {
                surface_width: width,
                surface_height: height,
                tab_bar_height: layout.tab_bar_h,
                opacity: 1.0,
                focused: true,
                now: Instant::now(),
                snap: &snap,
                layout: &layout,
                cursor_shape: None,
            },
        );
        let scene = TerminalScene {
            device: &device,
            queue: &queue,
            screen: &screen,
            background_pipeline: &pipelines.bg_pipeline,
            layer_pipeline: &pipelines.layer_pipeline,
            glyph_pipeline: &pipelines.fg_pipeline,
            image_pipeline: &pipelines.image_pipeline,
            glyph_atlas: &glyph_atlas,
            image_atlas: &image_atlas,
            layer: &layer,
            uploads: &uploads,
            wallpaper: None,
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        let scene_view = post_process.scene_view().expect("active shader scene view");
        assert!(encode_terminal_scene(&mut encoder, scene_view, &scene));
        post_process.encode(&mut encoder, &dst_view, wgpu::Color::BLACK);
        encode_chrome(&mut encoder, &dst_view, &scene);
        queue.submit([encoder.finish()]);
        readback(&device, &queue, &dst)
    };

    let dir = tempfile::tempdir().unwrap();
    let invert_path = dir.path().join("invert.glsl");
    std::fs::write(
        &invert_path,
        r#"
        void mainImage(out vec4 fragColor, in vec2 fragCoord) {
            vec2 uv = fragCoord / iResolution.xy;
            vec4 c = texture(iChannel0, uv);
            fragColor = vec4(1.0 - c.rgb, c.a);
        }
        "#,
    )
    .unwrap();

    let inverted = render_with_shaders(&mut post_process, &[ShaderSource::Path(invert_path)]);
    let status_top = tab_bar_h as usize + 3 * fonts.cell_height() as usize;
    let border_px = renderer41::layout::status_border_thickness(layout.cell_h) as usize;
    // Tab bar stays unshaded green.
    assert_eq!(inverted[4 * width as usize + 8], [0, 255, 0, 255]);
    // Status line border was red [255, 0, 0] and becomes cyan [0, 255, 255].
    assert_eq!(
        inverted[status_top * width as usize + (width as usize / 2)],
        [0, 255, 255, 255]
    );
    // Gutter marker glyph was tinted red over black, so after inversion it
    // shows shaded pixels distinct from the inverted black background [255; 3].
    let mut marker_shaded = false;
    for y in (status_top + border_px)..(height as usize - border_px) {
        for x in border_px..gutter as usize {
            let px = inverted[y * width as usize + x];
            if px[0] < 255 && px[1] == 255 && px[2] == 255 {
                marker_shaded = true;
            }
        }
    }
    assert!(
        marker_shaded,
        "status line gutter marker should pass through terminal shaders"
    );

    let crt = render_with_shaders(
        &mut post_process,
        &[ShaderSource::Builtin(BuiltinShader::Crt)],
    );
    // Tab bar still stays unshaded green.
    assert_eq!(crt[4 * width as usize + 8], [0, 255, 0, 255]);
    // CRT rounded bezel clips the bottom-left status border corner to black.
    assert_eq!(crt[(height as usize - 1) * width as usize], [0, 0, 0, 255]);
    glyph_atlas.end_frame();
}

pub(super) struct TerminalScene<'a> {
    pub(super) device: &'a wgpu::Device,
    pub(super) queue: &'a wgpu::Queue,
    pub(super) screen: &'a wgpu::BindGroup,
    pub(super) background_pipeline: &'a BgPipeline,
    pub(super) layer_pipeline: &'a wgpu::RenderPipeline,
    pub(super) glyph_pipeline: &'a wgpu::RenderPipeline,
    pub(super) image_pipeline: &'a wgpu::RenderPipeline,
    pub(super) glyph_atlas: &'a GlyphAtlas,
    pub(super) image_atlas: &'a ImageAtlas,
    pub(super) layer: &'a TerminalLayer,
    pub(super) uploads: &'a RendererUploads,
    pub(super) wallpaper: Option<(&'a wgpu::RenderPipeline, &'a Background, u8)>,
}

impl<'a> TerminalScene<'a> {
    pub(super) fn from_renderer(renderer: &'a Renderer) -> Self {
        Self {
            device: &renderer.device,
            queue: &renderer.queue,
            screen: &renderer.screen_size_bind_group,
            background_pipeline: &renderer.pipelines.bg_pipeline,
            layer_pipeline: &renderer.pipelines.layer_pipeline,
            glyph_pipeline: &renderer.pipelines.fg_pipeline,
            image_pipeline: &renderer.pipelines.image_pipeline,
            glyph_atlas: &renderer.glyph_atlas,
            image_atlas: &renderer.image_atlas,
            layer: &renderer.terminal.terminal_layer,
            uploads: &renderer.uploads,
            wallpaper: renderer.wallpaper.background.as_ref().map(|background| {
                (
                    &renderer.pipelines.bg_image_pipeline,
                    background,
                    renderer.wallpaper.bg_alpha,
                )
            }),
        }
    }
}

pub(super) fn encode_terminal_scene(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    scene: &TerminalScene<'_>,
) -> bool {
    let draw_middle_image = scene.layer.ink.is_some()
        && scene.uploads.images[ImageLayer::Middle as usize].is_drawable();

    {
        let mut pass = color_pass(
            encoder,
            view,
            "bg_pass",
            wgpu::LoadOp::Clear(scene.layer.surface_clear_color),
        );
        if let Some((pipeline, background, opacity)) = scene.wallpaper {
            draw_wallpaper(&mut pass, pipeline, scene.screen, background, opacity);
        }
    }

    if !submit_image_pass(
        scene,
        encoder,
        view,
        &scene.uploads.images[ImageLayer::Under as usize],
    ) {
        return false;
    }

    if draw_middle_image {
        let mut pass = surface_content_pass(encoder, view);
        draw_cell_backgrounds(&mut pass, scene);
        drop(pass);
        if !submit_image_pass(
            scene,
            encoder,
            view,
            &scene.uploads.images[ImageLayer::Middle as usize],
        ) {
            return false;
        }
    }

    {
        let mut pass = surface_content_pass(encoder, view);
        if !draw_middle_image {
            draw_cell_backgrounds(&mut pass, scene);
        }
        if let Some(ink) = &scene.layer.ink {
            draw_terminal_layer_quad(
                &mut pass,
                scene.layer_pipeline,
                scene.screen,
                scene.layer,
                &ink.bind_group,
            );
        }
    }

    if !submit_image_pass(
        scene,
        encoder,
        view,
        &scene.uploads.images[ImageLayer::Over as usize],
    ) {
        return false;
    }

    encode_status_line(encoder, view, scene);
    true
}

fn encode_status_line(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    scene: &TerminalScene<'_>,
) {
    let status_line = &scene.uploads.status_line;
    if !status_line.bg.has_indices && !status_line.fg.is_drawable() {
        return;
    }
    let mut pass = surface_content_pass(encoder, view);
    draw_bg_upload(
        &mut pass,
        &scene.background_pipeline.overlay,
        scene.screen,
        &status_line.bg,
    );
    draw_fg_upload(
        &mut pass,
        scene.glyph_pipeline,
        scene.screen,
        scene.glyph_atlas,
        &status_line.fg,
    );
}

pub(super) fn encode_chrome(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    scene: &TerminalScene<'_>,
) {
    if !scene.uploads.chrome.bg.has_indices && !scene.uploads.chrome.fg.is_drawable() {
        return;
    }
    let mut pass = surface_content_pass(encoder, view);
    draw_bg_upload(
        &mut pass,
        &scene.background_pipeline.replace,
        scene.screen,
        &scene.uploads.chrome.bg,
    );
    draw_fg_upload(
        &mut pass,
        scene.glyph_pipeline,
        scene.screen,
        scene.glyph_atlas,
        &scene.uploads.chrome.fg,
    );
}

fn draw_cell_backgrounds<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    scene: &TerminalScene<'pass>,
) {
    // A cell background replaces everything behind it, even when its own
    // alpha is zero. Middle-layer images draw later and are not masked.
    draw_bg_upload(
        pass,
        &scene.background_pipeline.replace,
        scene.screen,
        &scene.uploads.surface_clear,
    );
    draw_terminal_layer_quad(
        pass,
        scene.layer_pipeline,
        scene.screen,
        scene.layer,
        &scene.layer.background.bind_group,
    );
}

pub(super) fn draw_wallpaper(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    screen: &wgpu::BindGroup,
    background: &Background,
    bg_alpha: u8,
) {
    if !background.is_visible() {
        return;
    }
    let opacity = f64::from(bg_alpha) / 255.0;
    pass.set_pipeline(pipeline);
    pass.set_blend_constant(wgpu::Color {
        r: opacity,
        g: opacity,
        b: opacity,
        a: opacity,
    });
    pass.set_bind_group(0, screen, &[]);
    pass.set_bind_group(1, background.bind_group(), &[]);
    pass.set_vertex_buffer(0, background.vbuf().slice(..));
    pass.set_index_buffer(background.ibuf().slice(..), wgpu::IndexFormat::Uint32);
    pass.draw_indexed(0..6, 0, 0..1);
}

pub(super) fn update_terminal_layer(
    renderer: &mut Renderer,
    encoder: &mut wgpu::CommandEncoder,
) {
    if !renderer.terminal.terminal_layer.needs_full_repaint
        && !renderer.uploads.terminal_clear.has_indices
        && !renderer.uploads.terminal.bg.has_indices
        && !renderer.uploads.terminal_decorations.has_indices
        && !renderer.uploads.terminal_cursor.has_indices
        && !renderer.uploads.terminal.fg.is_drawable()
    {
        return;
    }

    let mut pass = terminal_texture_pass(
        encoder,
        &renderer.terminal.terminal_layer.background.view,
        renderer.terminal.terminal_layer.needs_full_repaint,
    );
    draw_bg_upload(
        &mut pass,
        &renderer.pipelines.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal_clear,
    );
    draw_bg_upload(
        &mut pass,
        &renderer.pipelines.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal.bg,
    );
    if let Some(ink) = &renderer.terminal.terminal_layer.ink {
        drop(pass);
        pass = terminal_texture_pass(
            encoder,
            &ink.view,
            renderer.terminal.terminal_layer.needs_full_repaint,
        );
        draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.terminal_clear,
        );
    }
    draw_terminal_ink(
        &mut pass,
        &renderer.pipelines.bg_pipeline,
        &renderer.pipelines.fg_pipeline,
        &renderer.screen_size_bind_group,
        &renderer.glyph_atlas,
        &renderer.uploads,
    );
    drop(pass);

    renderer.terminal.terminal_layer.needs_full_repaint = false;
}

pub(super) fn draw_terminal_ink<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    background_pipeline: &'a BgPipeline,
    glyph_pipeline: &'a wgpu::RenderPipeline,
    screen: &'a wgpu::BindGroup,
    glyph_atlas: &'a GlyphAtlas,
    uploads: &'a RendererUploads,
) {
    draw_bg_upload(
        pass,
        &background_pipeline.overlay,
        screen,
        &uploads.terminal_decorations,
    );
    draw_fg_upload(
        pass,
        glyph_pipeline,
        screen,
        glyph_atlas,
        &uploads.terminal.fg,
    );
    draw_bg_upload(
        pass,
        &background_pipeline.overlay,
        screen,
        &uploads.terminal_cursor,
    );
}

pub(super) fn terminal_texture_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    repaint: bool,
) -> wgpu::RenderPass<'a> {
    let load = if repaint {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    } else {
        wgpu::LoadOp::Load
    };
    color_pass(encoder, view, "terminal_layer_update", load)
}

pub(super) fn surface_content_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    color_pass(encoder, view, "main_content_pass", wgpu::LoadOp::Load)
}

pub(super) fn color_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    label: &str,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        ..Default::default()
    })
}

fn submit_image_pass(
    scene: &TerminalScene<'_>,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    image_upload: &PageGeometryUpload<ImageVertex>,
) -> bool {
    submit_image_pass_in_rect(
        scene.device,
        scene.queue,
        scene.image_pipeline,
        scene.screen,
        scene.image_atlas,
        encoder,
        view,
        image_upload,
        None,
    )
}

pub(super) fn submit_image_pass_in_rect(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image_pipeline: &wgpu::RenderPipeline,
    screen: &wgpu::BindGroup,
    image_atlas: &ImageAtlas,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    image_upload: &PageGeometryUpload<ImageVertex>,
    viewport_scissor: Option<(u32, u32, u32, u32)>,
) -> bool {
    if !image_upload.is_drawable() {
        return true;
    }
    let Some(vertex_buffer) = image_upload.vertex_buffer.buffer() else {
        return false;
    };
    let Some(index_buffer) = image_upload.index_buffer.buffer() else {
        return false;
    };

    // Encode each overwrite between the previous and next uses of the streaming
    // page. Queue order keeps the draws in back-to-front order across
    // submissions.
    let ranges = &image_upload.ranges;
    let mut start = 0;
    while start < ranges.len() {
        let page_index = ranges[start].page_index;
        let (end, overflow) = if ImageAtlas::is_overflow(page_index) {
            if let Err(error) = image_atlas.wait_for_overflow_capacity(device) {
                warn!("could not reclaim inline image upload capacity: {error}");
                return false;
            }
            let Some(bind_group) = image_atlas.encode_overflow_upload(device, encoder, page_index)
            else {
                return false;
            };
            (start + 1, Some(bind_group))
        } else {
            let cached = ranges[start..]
                .iter()
                .take_while(|range| !ImageAtlas::is_overflow(range.page_index))
                .count();
            (start + cached, None)
        };
        let mut pass = color_pass(encoder, view, "image_pass", wgpu::LoadOp::Load);
        if let Some((x, y, w, h)) = viewport_scissor {
            pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
            pass.set_scissor_rect(x, y, w, h);
        }
        pass.set_pipeline(image_pipeline);
        pass.set_bind_group(0, screen, &[]);
        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
        pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        for range in &ranges[start..end] {
            let Some(bind_group) = overflow.or_else(|| image_atlas.bind_group(range.page_index))
            else {
                return false;
            };
            pass.set_bind_group(1, bind_group, &[]);
            pass.draw_indexed(
                range.index_start..range.index_start + range.index_count,
                0,
                0..1,
            );
        }
        drop(pass);
        if overflow.is_some() {
            let _overflow =
                tracing::trace_span!(target: "term41_render", "flush_image_batch").entered();
            let next_encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let commands = std::mem::replace(encoder, next_encoder).finish();
            let Some(submission) = queue.submit([commands]) else {
                return false;
            };
            image_atlas.record_overflow_submission(submission);
        }
        start = end;
    }
    true
}

pub(super) fn draw_terminal_layer_quad<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    layer_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    terminal_layer: &'pass TerminalLayer,
    texture: &'pass wgpu::BindGroup,
) {
    pass.set_pipeline(layer_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_bind_group(1, texture, &[]);
    pass.set_vertex_buffer(0, terminal_layer.vertex_buffer.slice(..));
    pass.set_index_buffer(
        terminal_layer.index_buffer.slice(..),
        wgpu::IndexFormat::Uint32,
    );
    pass.draw_indexed(0..6, 0, 0..1);
}

pub(super) fn draw_bg_upload<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    bg_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    upload: &'pass GeometryUpload,
) {
    if !upload.has_indices {
        return;
    }
    let Some(vertex_buffer) = upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = upload.index_buffer.buffer() else {
        return;
    };

    pass.set_pipeline(bg_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_vertex_buffer(0, vertex_buffer.slice(..));
    pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    pass.draw_indexed(0..upload.index_count, 0, 0..1);
}

pub(super) fn draw_fg_upload<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    fg_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    glyph_atlas: &'pass GlyphAtlas,
    fg_upload: &'pass FgGeometryUpload,
) {
    if !fg_upload.is_drawable() {
        return;
    }
    let Some(instance_buffer) = fg_upload.instance_buffer.buffer() else {
        return;
    };

    let stride = std::mem::size_of::<FgQuad>() as u64;
    pass.set_pipeline(fg_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    for range in &fg_upload.ranges {
        let Some(bind_group) = glyph_atlas.bind_group(range.page_index) else {
            continue;
        };
        let start = u64::from(range.instance_start) * stride;
        let end = u64::from(range.instance_start + range.instance_count) * stride;
        pass.set_bind_group(1, bind_group, &[]);
        pass.set_vertex_buffer(0, instance_buffer.slice(start..end));
        pass.draw(0..6, 0..range.instance_count);
    }
}
