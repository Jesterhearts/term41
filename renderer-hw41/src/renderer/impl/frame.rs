use std::sync::Arc;
use std::time::Instant;

use font41::FontSystem;
use renderer41::GutterPopup;
use renderer41::ResolvedOverlays;
use renderer41::TabId;
use renderer41::card::CardStyle;
use renderer41::overlay::ImeAnchor;
use smol_str::SmolStr;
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
use super::image_vertex_z;
use super::layers::create_image_depth_view;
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
        renderer.gutter_width_px(font_system.cell_width),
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
) -> ImageGeometry {
    let mut geometry = ImageGeometry::default();
    let draw_count = ordered_images.len();

    for (draw_index, &vis) in ordered_images.iter().enumerate() {
        let z = image_vertex_z(draw_index, draw_count);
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
                    z,
                },
                tile_clip,
            ) else {
                continue;
            };
            push_page_quad(&mut geometry, tile.page_index, &vertices);
        }
    }
    geometry
}

fn covers_pixel_centers(clip: ClipRect) -> bool {
    // An image batch changes terminal compositing, so emit one only if it can
    // draw a pixel.
    // The rasterizer includes centers on the top and left edges and excludes
    // those on the bottom and right edges.
    let pixel_start = |edge: f32| (edge - 0.5).ceil();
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

pub(super) fn build_render_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    tabs: &[TabBarEntry],
    new_tab_text: SmolStr,
    controls: &WindowControls,
    visible_images: &[VisibleImage],
    gutter_popup: Option<&GutterPopup>,
    overlays: &ResolvedOverlays<'_>,
    command_editor: Option<&commands41::CommandLineView>,
    layout: &FrameLayout,
    suspend_terminal_area: bool,
    blink_sampled_at: Instant,
) -> (RenderGeometry, Option<ImeAnchor>, bool) {
    let chrome = overlays.resolve_chrome(
        snap,
        snap.synchronized_update_active,
        controls.tab_menu,
        gutter_popup,
        command_editor,
    );
    if !suspend_terminal_area {
        renderer.terminal_layer.surface_clear_color = surface_clear_color(snap, renderer.bg_alpha);
    }
    let mut geometry = RenderGeometry::default();
    let chrome_layout = FrameLayout {
        cell_w: font_system.cell_width as f32,
        cell_h: font_system.cell_height as f32,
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
        chrome.command_editor,
        suspend_terminal_area,
        blink_sampled_at,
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
        ..*controls
    };
    let tab_tooltip = render_tab_bar(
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
        && let Some(tooltip) = &tab_tooltip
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
            visible_images,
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
            command_editor,
            layout,
            &mut geometry.overlay_bg_vertices,
            &mut geometry.overlay_bg_indices,
            &mut geometry.overlay_fg,
            &mut geometry.terminal_overlay_fg,
        );
    }

    if layout.gutter_px > 0.0
        && let Some(popup) = chrome.gutter_popup
    {
        render_gutter_popup(
            renderer,
            font_system,
            popup,
            layout.gutter_px,
            chrome_layout.cell_w,
            chrome_layout.cell_h,
            layout.tab_bar_h,
            &card_style,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    (geometry, ime_anchor, dialog_text_complete)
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
    layer: &TerminalLayer,
    bg_alpha: u8,
    has_deep_images: bool,
) {
    // At partial opacity, the base and cell would otherwise both add alpha.
    let cutouts_needed = bg_alpha < 255 || has_deep_images;
    let (vertices, indices) = dirty_rect_clear_geometry(
        layer
            .cell_background_rects
            .iter()
            .flatten()
            .filter(|_| cutouts_needed),
    );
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
        &renderer.terminal_layer,
        renderer.bg_alpha,
        !under_text_image_geometry.batches.is_empty(),
    );
    renderer.uploads.terminal_bg.upload(
        device,
        queue,
        "terminal_bg_verts",
        "terminal_bg_idx",
        &geometry.terminal_bg_vertices,
        &geometry.terminal_bg_indices,
    );
    renderer.uploads.terminal_decorations.upload(
        device,
        queue,
        "terminal_decorations_verts",
        "terminal_decorations_idx",
        &geometry.terminal_decoration_vertices,
        &geometry.terminal_decoration_indices,
    );
    renderer.uploads.terminal_cursor.upload(
        device,
        queue,
        "terminal_cursor_verts",
        "terminal_cursor_idx",
        &geometry.terminal_cursor_vertices,
        &geometry.terminal_cursor_indices,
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
    acquired: (wgpu::SurfaceTexture, wgpu::TextureView),
    geometry: RenderGeometry,
    under_text_image_geometry: ImageGeometry,
    middle_image_geometry: ImageGeometry,
    over_text_image_geometry: ImageGeometry,
) {
    upload_render_geometry(
        renderer,
        &geometry,
        &under_text_image_geometry,
        &middle_image_geometry,
        &over_text_image_geometry,
    );
    let (frame, view) = acquired;
    let mut encoder = renderer
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

    update_terminal_layer(renderer, &mut encoder);

    encode_terminal_scene(
        &mut encoder,
        &view,
        &mut renderer.image_depth,
        &TerminalScene {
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
        },
    );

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
        let mut pass = color_pass(&mut encoder, &view, "overlay_pass", wgpu::LoadOp::Load);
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

    renderer.queue.submit(Some(encoder.finish()));
    renderer.queue.present(frame);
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

pub(super) fn encode_terminal_scene(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    image_depth: &mut Option<wgpu::TextureView>,
    scene: &TerminalScene<'_>,
) {
    let draw_middle_image = scene.layer.ink.is_some() && scene.uploads.middle_image.is_drawable();
    if !draw_middle_image
        && !scene.uploads.under_image.is_drawable()
        && !scene.uploads.over_image.is_drawable()
    {
        *image_depth = None;
    }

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

    submit_image_pass(
        scene,
        encoder,
        view,
        image_depth,
        &scene.uploads.under_image,
    );

    if draw_middle_image {
        let mut pass = surface_content_pass(encoder, view);
        draw_cell_backgrounds(&mut pass, scene);
        drop(pass);
        submit_image_pass(
            scene,
            encoder,
            view,
            image_depth,
            &scene.uploads.middle_image,
        );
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

    submit_image_pass(scene, encoder, view, image_depth, &scene.uploads.over_image);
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
    image_depth: &mut Option<wgpu::TextureView>,
    image_upload: &PageGeometryUpload<ImageVertex>,
) {
    if !image_upload.is_drawable() {
        return;
    }
    let Some(vertex_buffer) = image_upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = image_upload.index_buffer.buffer() else {
        return;
    };

    // Image batches share depth within this layer, including streamed atlas
    // pages. The color-only passes do not need a depth attachment.
    let size = view.texture().size();
    if image_depth
        .as_ref()
        .is_some_and(|depth| depth.texture().size() != size)
    {
        *image_depth = None;
    }
    let depth = image_depth.get_or_insert_with(|| create_image_depth_view(scene.device, size));

    let ranges = &image_upload.ranges;
    let mut start = 0;
    while start < ranges.len() {
        let page_index = ranges[start].page_index;
        let (end, overflow) = if ImageAtlas::is_overflow(page_index) {
            let next_encoder = scene
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let commands = std::mem::replace(encoder, next_encoder).finish();
            let Some(submission_index) = scene.queue.submit([commands]) else {
                return;
            };
            if let Err(error) = scene.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission_index),
                timeout: None,
            }) {
                warn!("could not submit inline image batch: {error}");
                return;
            }
            (
                start + 1,
                Some(scene.image_atlas.upload_overflow(scene.queue, page_index)),
            )
        } else {
            let cached = ranges[start..]
                .iter()
                .take_while(|range| !ImageAtlas::is_overflow(range.page_index))
                .count();
            (start + cached, None)
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("image_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations {
                    load: if start == 0 {
                        wgpu::LoadOp::Clear(0.0)
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: if end == ranges.len() {
                        wgpu::StoreOp::Discard
                    } else {
                        wgpu::StoreOp::Store
                    },
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        pass.set_pipeline(scene.image_pipeline);
        pass.set_bind_group(0, scene.screen, &[]);
        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
        pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        for range in &ranges[start..end] {
            let bind_group =
                overflow.unwrap_or_else(|| scene.image_atlas.bind_group(range.page_index).unwrap());
            pass.set_bind_group(1, bind_group, &[]);
            pass.draw_indexed(
                range.index_start..range.index_start + range.index_count,
                0,
                0..1,
            );
        }
        start = end;
    }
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
