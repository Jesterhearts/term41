use std::sync::Arc;

use font41::FontSystem;
use renderer41::ResolvedOverlays;
use renderer41::TabId;
use renderer41::card::CardStyle;
use renderer41::overlay::ImeAnchor;
use renderer41::paint::ImageCoverage;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;

use super::ClipRect;
use super::FgVertex;
use super::FrameLayout;
use super::GeometryUpload;
use super::ImageGeometry;
use super::ImageQuad;
use super::ImageVertex;
use super::PageGeometryUpload;
use super::RenderGeometry;
use super::Renderer;
use super::RendererUploads;
use super::TabBarEntry;
use super::TerminalLayer;
use super::WindowControls;
use super::chrome::render_command_editor;
use super::chrome::render_gutter_popup;
use super::chrome::render_overlay;
use super::chrome::render_status_line_chrome;
use super::chrome::render_tab_bar;
use super::chrome::render_tab_tooltip;
use super::clip_image_quad;
use super::dirty_rect_clear_geometry;
use super::geometry::push_page_quad;
use super::pipelines::BgPipeline;
use super::push_rect;
use super::row_cache::render_terminal_rows;
use super::upload_fg_geometry;
use super::upload_image_geometry;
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
        renderer.surface_config.height,
        snap,
    )
}

pub(super) fn build_image_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image_atlas: &mut ImageAtlas,
    tab_id: TabId,
    ordered_images: &[&VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
    mut coverage: Option<&mut Vec<ClipRect>>,
) -> ImageGeometry {
    let mut geometry = ImageGeometry::default();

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
                image_atlas.ensure_tile(device, queue, (tab_id, vis.into()), &pixels, &region);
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
            push_page_quad(&mut geometry, tile.page_index, &vertices);
            drew_image = true;
        }
        if drew_image && let Some(coverage) = coverage.as_deref_mut() {
            coverage.push(clip);
        }
    }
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
    pub geometry: RenderGeometry,
    pub ime_anchor: Option<ImeAnchor>,
    pub dialog_text_complete: bool,
    pub tab_spark_animates: bool,
}

pub(super) fn build_render_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    terminal: &super::TerminalFrame<'_>,
    rows: &[Arc<RowSnapshot>],
    chrome: super::FrameChrome<'_>,
    overlays: &ResolvedOverlays<'_>,
    layout: &FrameLayout,
    deep_image_coverage: &ImageCoverage,
    reuse_terminal_layer: bool,
) -> FrameGeometry {
    let snap = terminal.snapshot;
    let super::FrameChrome {
        tabs,
        new_tab_text,
        hovered_button,
        maximized,
        tab_menu,
        gutter_popup,
        command_editor,
    } = chrome;
    let chrome = overlays.resolve_chrome(
        snap,
        terminal.mode.is_frozen(),
        tab_menu,
        gutter_popup,
        command_editor,
    );
    if !reuse_terminal_layer {
        renderer.terminal_layer.surface_clear_color = surface_clear_color(snap, renderer.bg_alpha);
    }
    let mut geometry = RenderGeometry::default();
    let chrome_layout = FrameLayout {
        // Dialog fit checks and open menus use the window's input geometry.
        gutter_px: renderer.gutter_width_px(font_system.cell_width()) as f32,
        cell_w: font_system.cell_width() as f32,
        cell_h: font_system.cell_height() as f32,
        ..*layout
    };
    let surface_size = (
        renderer.surface_config.width as f32,
        renderer.surface_config.height as f32,
    );
    let card_style = CardStyle::new(&snap.palette, chrome_layout.cell_h);
    // Pin dialog glyphs before terminal and chrome glyphs compete for space.
    // This only changes allocation order; the dialog still draws on top.
    let (dialog_anchor, dialog_text_complete) = overlays
        .dialog_overlay(&chrome_layout, &card_style, surface_size, font_system)
        .map_or((None, true), |dialog| {
            let anchor = dialog.ime_anchor;
            let text_complete = render_overlay(
                renderer,
                font_system,
                dialog,
                &chrome_layout,
                &mut geometry.dialog_bg_vertices,
                &mut geometry.dialog_bg_indices,
                &mut geometry.dialog_fg,
            );
            (anchor, text_complete)
        });
    render_terminal_rows(
        renderer,
        font_system,
        snap,
        rows,
        layout,
        deep_image_coverage,
        chrome.command_editor,
        reuse_terminal_layer,
        terminal.blink_sampled_at,
        &mut geometry,
    );

    append_visual_bell_overlay(renderer, snap, &mut geometry);

    render_status_line_chrome(
        renderer,
        font_system,
        snap,
        layout,
        &mut geometry.terminal_overlay_bg_vertices,
        &mut geometry.terminal_overlay_bg_indices,
        &mut geometry.terminal_overlay_fg,
    );

    let controls = WindowControls {
        tab_menu: chrome.tab_menu,
        hovered: hovered_button,
        maximized,
    };
    let tab_bar = render_tab_bar(
        renderer,
        font_system,
        tabs,
        &snap.palette,
        new_tab_text,
        &controls,
        layout.tab_bar_h,
        &mut geometry.bg_vertices,
        &mut geometry.bg_indices,
        &mut geometry.fg,
        &mut geometry.overlay_bg_vertices,
        &mut geometry.overlay_bg_indices,
        &mut geometry.overlay_fg,
    );
    let terminal_overlay = renderer41::overlay::terminal_overlay(
        snap,
        layout,
        renderer.surface_config.width as f32,
        overlays.terminal_preedit(),
        font_system,
    );
    let terminal_anchor = terminal_overlay.ime_anchor;
    render_overlay(
        renderer,
        font_system,
        terminal_overlay,
        layout,
        &mut geometry.terminal_overlay_bg_vertices,
        &mut geometry.terminal_overlay_bg_indices,
        &mut geometry.terminal_overlay_fg,
    );

    if chrome.show_tab_tooltip
        && let Some(tooltip) = &tab_bar.tooltip
    {
        render_tab_tooltip(
            renderer,
            font_system,
            tooltip,
            layout.tab_bar_h,
            &card_style,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    if let Some(pointer) = chrome.image_tooltip_pointer
        && let Some(tooltip) = renderer41::overlay::image_tooltip(
            terminal.images,
            pointer,
            layout,
            &snap.palette,
            surface_size,
            layout.terminal_image_clip(snap, surface_size.0, surface_size.1),
            font_system,
        )
    {
        render_overlay(
            renderer,
            font_system,
            tooltip,
            layout,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    if let Some(toast) = overlays.toast {
        let overlay = renderer41::overlay::toast(
            toast,
            &chrome_layout,
            &card_style,
            surface_size,
            font_system,
        );
        render_overlay(
            renderer,
            font_system,
            overlay,
            &chrome_layout,
            &mut geometry.toast_bg_vertices,
            &mut geometry.toast_bg_indices,
            &mut geometry.toast_fg,
        );
    }

    let ime_anchor = overlays.ime_anchor(dialog_anchor, terminal_anchor);

    if let Some(command_editor) = chrome.completion_editor {
        render_command_editor(
            renderer,
            font_system,
            snap,
            rows,
            command_editor,
            layout,
            &mut geometry.overlay_bg_vertices,
            &mut geometry.overlay_bg_indices,
            &mut geometry.overlay_fg,
            &mut geometry.terminal_overlay_fg,
        );
    }

    if chrome_layout.gutter_px > 0.0
        && let Some(popup) = chrome.gutter_popup
    {
        render_gutter_popup(
            renderer,
            font_system,
            popup,
            chrome_layout.gutter_px,
            chrome_layout.cell_w,
            chrome_layout.cell_h,
            layout.tab_bar_h,
            &card_style,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    FrameGeometry {
        geometry,
        ime_anchor,
        dialog_text_complete,
        tab_spark_animates: tab_bar.spark_animates,
    }
}

pub(super) fn append_visual_bell_overlay(
    renderer: &mut Renderer,
    snap: &TermSnapshot,
    geometry: &mut RenderGeometry,
) {
    if let Some(start) = renderer.bell_started {
        let elapsed = start.elapsed();
        if let Some(alpha) = renderer41::frame_state::bell_flash_alpha(elapsed) {
            let surface_w = renderer.surface_config.width as f32;
            let surface_h = renderer.surface_config.height as f32;
            let bell = renderer41::paint::bell_color(snap, alpha);
            let color = super::pack_color(&bell.color, bell.alpha);
            push_rect(
                0.0,
                0.0,
                surface_w,
                surface_h,
                color,
                &mut geometry.terminal_overlay_bg_vertices,
                &mut geometry.terminal_overlay_bg_indices,
            );
        } else {
            renderer.bell_started = None;
        }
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

pub(super) fn upload_render_geometry(
    renderer: &mut Renderer,
    geometry: &RenderGeometry,
    under_text_image_geometry: &ImageGeometry,
    middle_image_geometry: &ImageGeometry,
    over_text_image_geometry: &ImageGeometry,
) {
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
        &mut renderer.terminal_layer,
        renderer.bg_alpha,
        !under_text_image_geometry.batches.is_empty(),
    );
    renderer.uploads.terminal_bg.upload(
        device,
        queue,
        "terminal_bg_verts",
        "terminal_bg_idx",
        &geometry.terminal_bg.vertices,
        &geometry.terminal_bg.indices,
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
    renderer.uploads.bg.upload(
        device,
        queue,
        "bg_verts",
        "bg_idx",
        &geometry.bg_vertices,
        &geometry.bg_indices,
    );
    renderer.uploads.terminal_overlay_bg.upload(
        device,
        queue,
        "terminal_overlay_bg_verts",
        "terminal_overlay_bg_idx",
        &geometry.terminal_overlay_bg_vertices,
        &geometry.terminal_overlay_bg_indices,
    );
    renderer.uploads.overlay_bg.upload(
        device,
        queue,
        "overlay_bg_verts",
        "overlay_bg_idx",
        &geometry.overlay_bg_vertices,
        &geometry.overlay_bg_indices,
    );
    renderer.uploads.top_overlay_bg.upload(
        device,
        queue,
        "top_overlay_bg_verts",
        "top_overlay_bg_idx",
        &geometry.top_overlay_bg_vertices,
        &geometry.top_overlay_bg_indices,
    );
    renderer.uploads.dialog_bg.upload(
        device,
        queue,
        "dialog_bg_verts",
        "dialog_bg_idx",
        &geometry.dialog_bg_vertices,
        &geometry.dialog_bg_indices,
    );
    renderer.uploads.toast_bg.upload(
        device,
        queue,
        "toast_bg_verts",
        "toast_bg_idx",
        &geometry.toast_bg_vertices,
        &geometry.toast_bg_indices,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.terminal_fg,
        &geometry.terminal_fg,
    );
    upload_fg_geometry(device, queue, &mut renderer.uploads.fg, &geometry.fg);
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.terminal_overlay_fg,
        &geometry.terminal_overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.overlay_fg,
        &geometry.overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.top_overlay_fg,
        &geometry.top_overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.toast_fg,
        &geometry.toast_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.dialog_fg,
        &geometry.dialog_fg,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.under_image,
        under_text_image_geometry,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.middle_image,
        middle_image_geometry,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.over_image,
        over_text_image_geometry,
    );
}

pub(super) fn submit_render_passes(
    renderer: &mut Renderer,
    view: &wgpu::TextureView,
    geometry: RenderGeometry,
    under_text_image_geometry: ImageGeometry,
    middle_image_geometry: ImageGeometry,
    over_text_image_geometry: ImageGeometry,
) -> bool {
    let upload = tracing::trace_span!(target: "term41_render", "upload_geometry").entered();
    upload_render_geometry(
        renderer,
        &geometry,
        &under_text_image_geometry,
        &middle_image_geometry,
        &over_text_image_geometry,
    );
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

    if !encode_terminal_scene(&mut encoder, view, &TerminalScene::from_renderer(renderer)) {
        return false;
    }

    // Finish drawing each layer's text before the next layer's backgrounds
    // so an opaque popup can cover a terminal overlay completely.
    let overlay_layers = [
        (
            &renderer.uploads.terminal_overlay_bg,
            &renderer.uploads.terminal_overlay_fg,
        ),
        (&renderer.uploads.overlay_bg, &renderer.uploads.overlay_fg),
        (
            &renderer.uploads.top_overlay_bg,
            &renderer.uploads.top_overlay_fg,
        ),
        (&renderer.uploads.toast_bg, &renderer.uploads.toast_fg),
        (&renderer.uploads.dialog_bg, &renderer.uploads.dialog_fg),
    ];
    if overlay_layers
        .iter()
        .any(|(bg, fg)| bg.has_indices || fg.is_drawable())
    {
        let mut pass = color_pass(&mut encoder, view, "overlay_pass", wgpu::LoadOp::Load);
        for (bg, fg) in overlay_layers {
            draw_bg_upload(
                &mut pass,
                &renderer.bg_pipeline.overlay,
                &renderer.screen_size_bind_group,
                bg,
            );
            draw_fg_upload(
                &mut pass,
                &renderer.fg_pipeline,
                &renderer.screen_size_bind_group,
                &renderer.glyph_atlas,
                fg,
            );
        }
    }

    drop(encode);
    let commands = tracing::trace_span!(target: "term41_render", "finish_encoder")
        .in_scope(|| encoder.finish());
    tracing::trace_span!(target: "term41_render", "queue_submit")
        .in_scope(|| renderer.queue.submit(Some(commands)).is_some())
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
            background_pipeline: &renderer.bg_pipeline,
            layer_pipeline: &renderer.layer_pipeline,
            glyph_pipeline: &renderer.fg_pipeline,
            image_pipeline: &renderer.image_pipeline,
            glyph_atlas: &renderer.glyph_atlas,
            image_atlas: &renderer.image_atlas,
            layer: &renderer.terminal_layer,
            uploads: &renderer.uploads,
            wallpaper: renderer
                .background
                .as_ref()
                .map(|background| (&renderer.bg_image_pipeline, background, renderer.bg_alpha)),
        }
    }
}

pub(super) fn encode_terminal_scene(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    scene: &TerminalScene<'_>,
) -> bool {
    let draw_middle_image = scene.layer.ink.is_some() && scene.uploads.middle_image.is_drawable();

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

    if !submit_image_pass(scene, encoder, view, &scene.uploads.under_image) {
        return false;
    }

    if draw_middle_image {
        let mut pass = surface_content_pass(encoder, view);
        draw_cell_backgrounds(&mut pass, scene);
        drop(pass);
        if !submit_image_pass(scene, encoder, view, &scene.uploads.middle_image) {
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
        draw_bg_upload(
            &mut pass,
            &scene.background_pipeline.replace,
            scene.screen,
            &scene.uploads.bg,
        );
        draw_fg_upload(
            &mut pass,
            scene.glyph_pipeline,
            scene.screen,
            scene.glyph_atlas,
            &scene.uploads.fg,
        );
    }

    submit_image_pass(scene, encoder, view, &scene.uploads.over_image)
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
    if !renderer.terminal_layer.needs_full_repaint
        && !renderer.uploads.terminal_clear.has_indices
        && !renderer.uploads.terminal_bg.has_indices
        && !renderer.uploads.terminal_decorations.has_indices
        && !renderer.uploads.terminal_cursor.has_indices
        && !renderer.uploads.terminal_fg.is_drawable()
    {
        return;
    }

    let mut pass = terminal_texture_pass(
        encoder,
        &renderer.terminal_layer.background.view,
        renderer.terminal_layer.needs_full_repaint,
    );
    draw_bg_upload(
        &mut pass,
        &renderer.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal_clear,
    );
    draw_bg_upload(
        &mut pass,
        &renderer.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal_bg,
    );
    if let Some(ink) = &renderer.terminal_layer.ink {
        drop(pass);
        pass = terminal_texture_pass(
            encoder,
            &ink.view,
            renderer.terminal_layer.needs_full_repaint,
        );
        draw_bg_upload(
            &mut pass,
            &renderer.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.terminal_clear,
        );
    }
    draw_terminal_ink(
        &mut pass,
        &renderer.bg_pipeline,
        &renderer.fg_pipeline,
        &renderer.screen_size_bind_group,
        &renderer.glyph_atlas,
        &renderer.uploads,
    );
    drop(pass);

    renderer.terminal_layer.needs_full_repaint = false;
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
        &uploads.terminal_fg,
    );
    draw_bg_upload(
        pass,
        &background_pipeline.overlay,
        screen,
        &uploads.terminal_cursor,
    );
}

fn terminal_texture_pass<'a>(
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

fn surface_content_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    color_pass(encoder, view, "main_content_pass", wgpu::LoadOp::Load)
}

fn color_pass<'a>(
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
            if let Err(error) = scene.image_atlas.wait_for_overflow_capacity(scene.device) {
                warn!("could not reclaim inline image upload capacity: {error}");
                return false;
            }
            let Some(bind_group) =
                scene
                    .image_atlas
                    .encode_overflow_upload(scene.device, encoder, page_index)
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
        pass.set_pipeline(scene.image_pipeline);
        pass.set_bind_group(0, scene.screen, &[]);
        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
        pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        for range in &ranges[start..end] {
            let Some(bind_group) =
                overflow.or_else(|| scene.image_atlas.bind_group(range.page_index))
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
            let next_encoder = scene
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let commands = std::mem::replace(encoder, next_encoder).finish();
            let Some(submission) = scene.queue.submit([commands]) else {
                return false;
            };
            scene.image_atlas.record_overflow_submission(submission);
        }
        start = end;
    }
    true
}

fn draw_terminal_layer_quad<'pass>(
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

fn draw_fg_upload<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    fg_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    glyph_atlas: &'pass GlyphAtlas,
    fg_upload: &'pass PageGeometryUpload<FgVertex>,
) {
    if !fg_upload.is_drawable() {
        return;
    }
    let Some(vertex_buffer) = fg_upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = fg_upload.index_buffer.buffer() else {
        return;
    };

    pass.set_pipeline(fg_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_vertex_buffer(0, vertex_buffer.slice(..));
    pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    for range in &fg_upload.ranges {
        let Some(bind_group) = glyph_atlas.bind_group(range.page_index) else {
            continue;
        };
        pass.set_bind_group(1, bind_group, &[]);
        pass.draw_indexed(
            range.index_start..range.index_start + range.index_count,
            0,
            0..1,
        );
    }
}
