//! Multi-pane GPU compositing using per-pane offscreen layers and
//! scissor-clipped viewports.

use std::collections::HashSet;
use std::time::Instant;

use font41::FontSystem;
use renderer41::Overlays;
use renderer41::card::CardStyle;
use renderer41::consent::ConsentGeometry;
use renderer41::frame_overlay::OverlayLayer;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::SplitFrame;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::frame_state::bell_flash_alpha;
use renderer41::frame_state::terminal_cursor_blinks;
use renderer41::layout::FrameLayout;
use renderer41::layout::apply_terminal_layout_offsets;
use renderer41::layout::command_cursor_shape;
use renderer41::layout::order_image_layers;
use renderer41::layout::tab_bar_height;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::ImeAnchor;
use renderer41::paint::ImageCoverage;
use renderer41::paint::bell_color;
use renderer41::paint::build_tab_bar_plan;
use renderer41::paint::divider_color;
use renderer41::paint::inactive_pane_dim_alpha;
use view41::ViewId;
use view41::ViewRect;

use super::AcquiredFrame;
use super::ComposedFrame;
use super::ImageGeometry;
use super::ImageLayer;
use super::ImageVertex;
use super::MAX_GLYPH_RETRIES;
use super::PageGeometryUpload;
use super::PresentedFrame;
use super::PresentedScene;
use super::RenderGeometry;
use super::Renderer;
use super::SnapshotRows;
use super::TerminalCache;
use super::TerminalLayer;
use super::TerminalLayerKey;
use super::chrome::GlyphUploader;
use super::chrome::render_command_editor;
use super::chrome::render_overlay;
use super::chrome::render_overlay_label;
use super::chrome::render_status_line_chrome;
use super::chrome::render_tab_bar_layer;
use super::chrome::render_tab_tooltip;
use super::dirty_rect_clear_geometry;
use super::frame;
use super::geometry::BgGeometry;
use super::geometry::PaintLayer;
use super::pack_color;
use super::push_rect;
use super::row_cache;
use super::uploads::GeometryUpload;
use super::uploads::PaintLayerUpload;
use super::uploads::upload_image_geometry;
use crate::renderer::post_process::PostProcessFrameInput;

#[derive(Default)]
pub(super) struct PaneUploads {
    pub(super) terminal_clear: GeometryUpload,
    pub(super) surface_clear: GeometryUpload,
    pub(super) terminal_decorations: GeometryUpload,
    pub(super) terminal_cursor: GeometryUpload,
    pub(super) terminal: PaintLayerUpload,
    pub(super) images: [PageGeometryUpload<ImageVertex>; ImageLayer::COUNT],
    pub(super) pane_bg_clear: GeometryUpload,
    pub(super) status_line: PaintLayerUpload,
    pub(super) bell: GeometryUpload,
    pub(super) local_overlays: PaintLayerUpload,
    pub(super) pane_dim: GeometryUpload,
}

pub(super) struct PaneGpuState {
    pub(super) cache: TerminalCache,
    pub(super) screen_size_buffer: wgpu::Buffer,
    pub(super) screen_size_bind_group: wgpu::BindGroup,
    pub(super) geometry: RenderGeometry,
    pub(super) image_geometry: [ImageGeometry; ImageLayer::COUNT],
    pub(super) pane_bg_clear_geometry: BgGeometry,
    pub(super) status_line_geometry: PaintLayer,
    pub(super) bell_geometry: BgGeometry,
    pub(super) local_overlay_geometry: PaintLayer,
    pub(super) pane_dim_geometry: BgGeometry,
    pub(super) uploads: PaneUploads,
    pub(super) rect: ViewRect,
    pub(super) focused: bool,
    pub(super) has_dim: bool,
}

impl PaneGpuState {
    pub(super) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen_size_layout: &wgpu::BindGroupLayout,
        image_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        format: wgpu::TextureFormat,
        rect: ViewRect,
    ) -> Self {
        let width = rect.width.max(1);
        let height = rect.height.max(1);
        let screen_size_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pane_screen_size"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let screen_size_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pane_screen_size_bg"),
            layout: screen_size_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: screen_size_buffer.as_entire_binding(),
            }],
        });
        queue.write_buffer(
            &screen_size_buffer,
            0,
            bytemuck::cast_slice(&[width as f32, height as f32, 0.0, 0.0]),
        );
        let terminal_layer =
            TerminalLayer::new(device, image_layout, sampler, format, width, height);
        Self {
            cache: TerminalCache {
                terminal_rows: SnapshotRows::default(),
                terminal_block_y_offset_rows: 0,
                terminal_layer_frame: None,
                row_geometry_cache: Vec::new(),
                row_colors: None,
                terminal_layer,
            },
            screen_size_buffer,
            screen_size_bind_group,
            geometry: RenderGeometry::default(),
            image_geometry: Default::default(),
            pane_bg_clear_geometry: BgGeometry::default(),
            status_line_geometry: PaintLayer::default(),
            bell_geometry: BgGeometry::default(),
            local_overlay_geometry: PaintLayer::default(),
            pane_dim_geometry: BgGeometry::default(),
            uploads: PaneUploads::default(),
            rect,
            focused: false,
            has_dim: false,
        }
    }

    pub(super) fn ensure_size(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image_layout: &wgpu::BindGroupLayout,
        rect: ViewRect,
    ) {
        self.rect = rect;
        let width = rect.width.max(1);
        let height = rect.height.max(1);
        if self
            .cache
            .terminal_layer
            .resize(device, image_layout, width, height)
        {
            self.cache.row_geometry_cache.clear();
            self.cache.terminal_layer_frame = None;
            queue.write_buffer(
                &self.screen_size_buffer,
                0,
                bytemuck::cast_slice(&[width as f32, height as f32, 0.0, 0.0]),
            );
        }
    }

    pub(super) fn invalidate_rows(&mut self) {
        self.cache.terminal_layer_frame = None;
        self.cache.terminal_rows.invalidate();
    }

    pub(super) fn invalidate_layer(&mut self) {
        row_cache::invalidate_terminal_layer(&mut self.cache);
    }
}

struct PreparedPaneMeta {
    view_id: ViewId,
    layer_key: TerminalLayerKey,
    mode: TerminalFrameMode,
}

impl Renderer {
    /// Submit a multi-pane split scene and present it when a surface image is
    /// ready.
    pub fn render_split_frame(
        &mut self,
        acquired: AcquiredFrame,
        font_system: &mut FontSystem,
        split: SplitFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: Overlays,
    ) -> Option<PresentedScene> {
        let surface_w = self.presentation.surface_config.width;
        let surface_h = self.presentation.surface_config.height;

        if split.panes.is_empty() {
            return self.render_empty_split(acquired, font_system, chrome, overlays);
        }

        let tab_bar_h = if chrome.tabs.is_empty() {
            0
        } else {
            tab_bar_height(font_system.cell_height())
        };
        if split.panes.len() == 1 && split.dividers.is_empty() {
            let pane = &split.panes[0];
            let full_content =
                ViewRect::new(0, tab_bar_h, surface_w, surface_h.saturating_sub(tab_bar_h));
            if pane.rect == full_content {
                self.pane_caches.clear();
                let mut frame_chrome = chrome;
                if pane.command_editor.is_some() {
                    frame_chrome.command_editor = pane.command_editor;
                }
                return self.render_frame(
                    acquired,
                    font_system,
                    TerminalFrame {
                        view_id: pane.view_id,
                        ..pane.terminal
                    },
                    frame_chrome,
                    overlays,
                );
            }
        }

        self.render_multi_pane(acquired, font_system, split, chrome, overlays)
    }

    fn render_empty_split(
        &mut self,
        acquired: AcquiredFrame,
        font_system: &mut FontSystem,
        chrome: FrameChrome<'_>,
        overlays: Overlays,
    ) -> Option<PresentedScene> {
        self.presentation.reusable = None;
        self.pane_caches.clear();
        self.timers.bell_started = None;
        self.timers.text_blink_deadline = None;
        let surface_w = self.presentation.surface_config.width;
        let surface_h = self.presentation.surface_config.height;
        let gutter = self.gutter_width_px(font_system.cell_width());
        let chrome_layout =
            FrameLayout::new(font_system, gutter, !chrome.tabs.is_empty(), surface_h)
                .chrome_layout(font_system, gutter);
        let consent_geometry =
            ConsentGeometry::from_layout(&chrome_layout, (surface_w as f32, surface_h as f32));

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let clear = wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: f64::from(self.wallpaper.bg_alpha) / 255.0,
            };
            let mut pass = frame::color_pass(
                &mut encoder,
                &acquired.0,
                "empty_split_bg_pass",
                wgpu::LoadOp::Clear(clear),
            );
            if let Some(background) = self.wallpaper.background.as_ref() {
                frame::draw_wallpaper(
                    &mut pass,
                    &self.pipelines.bg_image_pipeline,
                    &self.screen_size_bind_group,
                    background,
                    self.wallpaper.bg_alpha,
                );
            }
        }
        let submitted = self.queue.submit(Some(encoder.finish())).is_some();
        self.presentation.surface_failed |= !submitted;
        if !submitted {
            return None;
        }
        self.presentation.composed = Some(ComposedFrame {
            replay: None,
            cursor_blinks: false,
            source: acquired.0,
            overlays,
            presentation: PresentedScene {
                frame: PresentedFrame {
                    ime_anchor: None,
                    surface_width: surface_w,
                },
                tab_spark_animates: false,
            },
            // Empty split frames omit dialogs; mark incomplete so consent
            // prompts are never acknowledged unseen.
            dialog_text_complete: false,
            geometry: consent_geometry,
            gutter: chrome_layout.gutter_px,
        });
        self.present_pending_scene()
    }

    fn render_multi_pane(
        &mut self,
        acquired: AcquiredFrame,
        font_system: &mut FontSystem,
        split: SplitFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: Overlays,
    ) -> Option<PresentedScene> {
        let now = Instant::now();
        self.presentation.reusable = None;
        let prepare = tracing::trace_span!(target: "term41_render", "prepare_geometry").entered();

        // Discard single-pane cache state so returning to single-pane later is
        // clean.
        self.terminal.terminal_layer_frame = None;
        self.terminal.terminal_rows.invalidate();

        let active_views: HashSet<ViewId> = split.panes.iter().map(|pane| pane.view_id).collect();
        self.pane_caches
            .retain(|view_id, _| active_views.contains(view_id));

        let surface_w = self.presentation.surface_config.width;
        let surface_h = self.presentation.surface_config.height;
        let surface_size = (surface_w as f32, surface_h as f32);
        let gutter = self.gutter_width_px(font_system.cell_width());
        let has_wallpaper = self.has_wallpaper();
        let bg_alpha = self.wallpaper.bg_alpha;

        let focused_pane = split
            .panes
            .iter()
            .find(|pane| pane.focused)
            .unwrap_or(&split.panes[0]);
        let focused_snap = focused_pane.terminal.snapshot;
        let focused_clear_color = frame::surface_clear_color(focused_snap, bg_alpha);

        // Combine pane generations so an update in any visible pane resets the
        // glyph atlas retry counter.
        let mut combined_generation = split.panes.len() as u64;
        for pane in split.panes {
            combined_generation = combined_generation
                .rotate_left(7)
                .wrapping_add(pane.view_id.0 ^ pane.terminal.snapshot.generation);
        }
        let retry_key = (focused_pane.view_id, combined_generation);
        if self.timers.glyph_retry_snapshot.replace(retry_key) != Some(retry_key) {
            self.timers.glyph_retries = 0;
        }
        self.glyph_atlas.begin_frame(focused_snap.drcs_generation);
        if self.timers.glyph_retries >= MAX_GLYPH_RETRIES {
            self.glyph_atlas.watch_capacity();
        }

        let resolved = overlays.resolve();
        let chrome_layout =
            FrameLayout::new(font_system, gutter, !chrome.tabs.is_empty(), surface_h)
                .chrome_layout(font_system, gutter);
        let card_style = CardStyle::new(&focused_snap.palette, chrome_layout.cell_h);
        let consent_geometry = ConsentGeometry::from_layout(&chrome_layout, surface_size);
        let resolved_window_chrome = resolved.resolve_chrome(
            focused_snap,
            focused_pane.terminal.mode.is_frozen(),
            chrome.tab_menu,
            chrome.gutter_popup,
            focused_pane.command_editor.or(chrome.command_editor),
        );
        let tab_bar = (chrome_layout.tab_bar_h > 0.0).then(|| {
            build_tab_bar_plan(
                chrome.tabs,
                &focused_snap.palette,
                chrome.new_tab_text,
                chrome.hovered_button,
                chrome.maximized,
                surface_size.0,
                font_system,
            )
        });
        let tab_spark_animates = tab_bar
            .as_ref()
            .is_some_and(|plan| plan.spark_animates(surface_size, chrome_layout.tab_bar_h));
        let bell = self.timers.bell_started.and_then(|start| {
            bell_flash_alpha(now.saturating_duration_since(start))
                .map(|alpha| bell_color(focused_snap, alpha))
        });
        if bell.is_none() {
            self.timers.bell_started = None;
        }

        let dialog =
            resolved.dialog_overlay(&chrome_layout, &card_style, surface_size, font_system);
        let dialog_ime_anchor = dialog.as_ref().and_then(|dialog| dialog.ime_anchor);
        let tab_menu = resolved_window_chrome.tab_menu.map(|(x, hovered)| {
            renderer41::TabMenuLayout::new(
                x,
                consent_geometry.cell,
                chrome_layout.tab_bar_h,
                surface_size,
            )
            .to_overlay(hovered, &card_style, font_system)
        });
        let gutter_popup = resolved_window_chrome
            .gutter_popup
            .filter(|_| chrome_layout.gutter_px > 0.0)
            .map(|popup| {
                renderer41::GutterPopupLayout::new(
                    popup,
                    consent_geometry.cell,
                    chrome_layout.tab_bar_h,
                    chrome_layout.gutter_px,
                    surface_size,
                )
                .to_overlay(&card_style, font_system)
            });
        let toast = resolved.toast.map(|toast| {
            renderer41::overlay::toast(
                toast,
                &chrome_layout,
                &card_style,
                surface_size,
                font_system,
            )
        });

        self.geometry.clear();
        // Pin dialog glyphs first so terminal and chrome glyphs cannot evict
        // them.
        let dialog_text_complete = {
            let mut uploader = GlyphUploader {
                device: &self.device,
                queue: &self.queue,
                atlas: &mut self.glyph_atlas,
            };
            dialog.is_none_or(|dialog| {
                render_overlay(
                    &mut uploader,
                    font_system,
                    dialog,
                    &chrome_layout,
                    &mut self.geometry.overlays[OverlayLayer::Dialog as usize],
                )
            })
        };

        let dim_alpha = if split.panes.len() > 1 {
            inactive_pane_dim_alpha(split.inactive_dim)
        } else {
            0
        };

        let mut prepared_panes = Vec::with_capacity(split.panes.len());
        let mut combined_text_blink: Option<Instant> = None;
        let mut focused_ime_anchor: Option<ImeAnchor> = None;
        let mut focused_shader_layout: Option<FrameLayout> = None;
        let mut focused_cursor_shape = None;
        let mut hovered_tooltip_rendered = false;

        for pane in split.panes {
            let pane_x = pane.rect.x.min(surface_w);
            let pane_y = pane.rect.y.min(surface_h);
            let pane_w = pane.rect.width.min(surface_w.saturating_sub(pane_x));
            let pane_h = pane.rect.height.min(surface_h.saturating_sub(pane_y));
            if pane_w == 0 || pane_h == 0 {
                continue;
            }
            let clamped_rect = ViewRect::new(pane_x, pane_y, pane_w, pane_h);
            let pane_view_id = pane.view_id;
            let snap = pane.terminal.snapshot;

            let pane_state = self.pane_caches.entry(pane.view_id).or_insert_with(|| {
                PaneGpuState::new(
                    &self.device,
                    &self.queue,
                    &self.gpu.screen_size_layout,
                    self.image_atlas.bind_group_layout(),
                    &self.gpu.nearest_sampler,
                    self.presentation.surface_view_format,
                    clamped_rect,
                )
            });
            pane_state.ensure_size(
                &self.device,
                &self.queue,
                self.image_atlas.bind_group_layout(),
                clamped_rect,
            );
            let focus_changed = pane_state.focused != pane.focused;
            pane_state.focused = pane.focused;
            pane_state.has_dim = !pane.focused && dim_alpha > 0;

            let mut pane_layout =
                FrameLayout::for_snapshot(font_system, gutter, false, pane_h, snap);
            let block_y_offset_rows = apply_terminal_layout_offsets(&mut pane_layout, snap);
            let layer_key = TerminalLayerKey {
                view_id: pane_view_id,
                generation: snap.generation,
                blink_sampled_at: pane.terminal.blink_sampled_at,
                layout: row_cache::RowLayoutKey::from(&pane_layout),
                raster: row_cache::RowRasterKey::from(&*font_system),
            };
            let reuse_terminal_layer = !focus_changed
                && pane.terminal.mode
                    == (TerminalFrameMode::Frozen {
                        refresh_rows: false,
                    })
                && !pane_state.cache.terminal_layer.needs_full_repaint
                && pane_state
                    .cache
                    .terminal_layer_frame
                    .is_some_and(|(previous, _)| previous == layer_key)
                && !pane_state
                    .cache
                    .terminal_rows
                    .selection_changed(pane.terminal.selection)
                && !pane_state
                    .cache
                    .terminal_rows
                    .hovered_link_changed(pane.terminal.hovered_link);

            if reuse_terminal_layer {
                row_cache::apply_terminal_snapshot_status_row(&mut pane_state.cache, snap);
            } else {
                if pane.terminal.mode.is_frozen()
                    || pane_state
                        .cache
                        .terminal_layer_frame
                        .is_some_and(|(previous, mode)| {
                            mode.is_frozen() || previous.layout != layer_key.layout
                        })
                {
                    pane_state.invalidate_rows();
                }
                row_cache::apply_terminal_snapshot_rows(
                    &mut pane_state.cache,
                    pane_view_id,
                    snap,
                    block_y_offset_rows,
                    pane.terminal.selection,
                    pane.terminal.hovered_link,
                );
            }

            self.glyph_atlas.set_drcs_generation(snap.drcs_generation);

            let image_clip = pane_layout.terminal_image_clip(snap, pane_w as f32, pane_h as f32);
            let mut ordered_images: Vec<_> = pane.terminal.images.iter().collect();
            let ordered = order_image_layers(&mut ordered_images, &pane_layout);
            let mut deep_image_rects = Vec::new();
            frame::fill_image_geometry(
                &self.device,
                &self.queue,
                &mut self.image_atlas,
                pane_view_id,
                ordered.behind_background,
                &pane_layout,
                image_clip,
                (!has_wallpaper).then_some(&mut deep_image_rects),
                &mut pane_state.image_geometry[ImageLayer::Under as usize],
            );
            let deep_image_coverage = ImageCoverage::new(deep_image_rects);
            frame::fill_image_geometry(
                &self.device,
                &self.queue,
                &mut self.image_atlas,
                pane_view_id,
                ordered.between_background_and_text,
                &pane_layout,
                image_clip,
                None,
                &mut pane_state.image_geometry[ImageLayer::Middle as usize],
            );
            if pane_state.cache.terminal_layer.update_ink(
                &self.device,
                self.image_atlas.bind_group_layout(),
                !pane_state.image_geometry[ImageLayer::Middle as usize]
                    .batches
                    .is_empty(),
                reuse_terminal_layer,
            ) {
                pane_state
                    .cache
                    .row_geometry_cache
                    .iter_mut()
                    .for_each(|row| *row = None);
            }
            frame::fill_image_geometry(
                &self.device,
                &self.queue,
                &mut self.image_atlas,
                pane_view_id,
                ordered.above_text,
                &pane_layout,
                image_clip,
                None,
                &mut pane_state.image_geometry[ImageLayer::Over as usize],
            );

            let pane_editor = if pane.focused {
                pane.command_editor.or(chrome.command_editor)
            } else {
                pane.command_editor
            };
            let pane_chrome = resolved.resolve_chrome(
                snap,
                pane.terminal.mode.is_frozen(),
                chrome.tab_menu,
                chrome.gutter_popup,
                pane_editor,
            );
            if !reuse_terminal_layer {
                pane_state.cache.terminal_layer.surface_clear_color =
                    frame::surface_clear_color(snap, bg_alpha);
            }

            pane_state.geometry.clear();
            pane_state.pane_bg_clear_geometry.clear();
            pane_state.status_line_geometry.clear();
            pane_state.bell_geometry.clear();
            pane_state.local_overlay_geometry.clear();
            pane_state.pane_dim_geometry.clear();

            let pane_base = renderer41::paint::background_paint(
                renderer41::paint::terminal_base_paint(snap),
                bg_alpha,
                false,
            );
            push_rect(
                0.0,
                0.0,
                pane_w as f32,
                pane_h as f32,
                pack_color(&pane_base.color, pane_base.alpha),
                &mut pane_state.pane_bg_clear_geometry.vertices,
                &mut pane_state.pane_bg_clear_geometry.indices,
            );

            let mut uploader = GlyphUploader {
                device: &self.device,
                queue: &self.queue,
                atlas: &mut self.glyph_atlas,
            };
            let text_deadline = row_cache::render_terminal_rows(
                &mut pane_state.cache,
                &mut self.timers,
                &mut uploader,
                font_system,
                row_cache::RowRenderInput {
                    paint: row_cache::RowPaintContext {
                        surface: (pane_w, pane_h),
                        has_wallpaper,
                        bg_alpha,
                    },
                    snap,
                    layout: &pane_layout,
                    deep_image_coverage: &deep_image_coverage,
                    command_editor: pane_chrome.command_editor,
                    suspend_terminal_area: reuse_terminal_layer,
                    allow_cursor_blink: pane.focused,
                    frame_time: pane.terminal.blink_sampled_at,
                },
                &mut pane_state.geometry,
            );
            if !pane.terminal.mode.is_frozen() {
                combined_text_blink = combined_text_blink.into_iter().chain(text_deadline).min();
            }

            // Status line border and marker live in terminal space so
            // post-processing shaders warp them with the status line row.
            if snap.status_line_row.is_some() {
                render_status_line_chrome(
                    &mut uploader,
                    font_system,
                    snap,
                    pane_w as f32,
                    &pane_layout,
                    &mut pane_state.status_line_geometry,
                );
            }
            if pane.focused
                && let Some(bell) = bell
            {
                push_rect(
                    0.0,
                    0.0,
                    pane_w as f32,
                    pane_h as f32,
                    pack_color(&bell.color, bell.alpha),
                    &mut pane_state.bell_geometry.vertices,
                    &mut pane_state.bell_geometry.indices,
                );
            }

            let preedit = if pane.focused {
                resolved.terminal_preedit()
            } else {
                None
            };
            let terminal_overlay = renderer41::overlay::terminal_overlay(
                snap,
                &pane_layout,
                pane_w as f32,
                preedit,
                font_system,
            );
            if pane.focused {
                focused_ime_anchor = terminal_overlay
                    .ime_anchor
                    .map(|(x, y, w, h)| (x + pane_x as f32, y + pane_y as f32, w, h));
                focused_shader_layout = Some(FrameLayout {
                    gutter_px: pane_layout.gutter_px + pane_x as f32,
                    tab_bar_h: pane_y as f32,
                    ..pane_layout
                });
                focused_cursor_shape = pane_chrome
                    .command_editor
                    .map(|editor| command_cursor_shape(snap.cursor_style.shape, Some(editor)));
            }
            render_overlay(
                &mut uploader,
                font_system,
                terminal_overlay,
                &pane_layout,
                &mut pane_state.local_overlay_geometry,
            );
            if pane.focused
                && let Some(editor) = pane_chrome.completion_editor
            {
                let mut paint = renderer41::overlay::command_completion(
                    snap,
                    pane_state.cache.terminal_rows.rows(),
                    editor,
                    &pane_layout,
                    &card_style,
                    font_system,
                );
                let ghosts = paint
                    .iter()
                    .take_while(|item| matches!(item, CompletionPaint::Label { ghost: true, .. }))
                    .count();
                for item in paint.drain(..ghosts) {
                    if let CompletionPaint::Label { label, .. } = item {
                        render_overlay_label(
                            &mut uploader,
                            font_system,
                            &label,
                            &pane_layout,
                            &mut pane_state.local_overlay_geometry.fg,
                        );
                    }
                }
                render_command_editor(
                    &mut uploader,
                    font_system,
                    paint,
                    &pane_layout,
                    &mut pane_state.local_overlay_geometry,
                );
            }

            if !hovered_tooltip_rendered
                && let Some((px, py)) = pane_chrome.image_tooltip_pointer
                && clamped_rect.contains_point(f64::from(px), f64::from(py))
                && let Some(mut tooltip) = renderer41::overlay::image_tooltip(
                    pane.terminal.images,
                    (px - pane_x as f32, py - pane_y as f32),
                    &pane_layout,
                    &snap.palette,
                    (pane_w as f32, pane_h as f32),
                    image_clip,
                    font_system,
                )
            {
                tooltip.translate(pane_x as f32, pane_y as f32);
                render_overlay(
                    &mut uploader,
                    font_system,
                    tooltip,
                    &pane_layout,
                    &mut self.geometry.overlays[OverlayLayer::Top as usize],
                );
                hovered_tooltip_rendered = true;
            }

            if pane_state.has_dim {
                push_rect(
                    0.0,
                    0.0,
                    pane_w as f32,
                    pane_h as f32,
                    pack_color(&palette::Srgb::new(0, 0, 0), dim_alpha),
                    &mut pane_state.pane_dim_geometry.vertices,
                    &mut pane_state.pane_dim_geometry.indices,
                );
            }

            upload_pane_geometry(&self.device, &self.queue, pane_state, bg_alpha);
            prepared_panes.push(PreparedPaneMeta {
                view_id: pane.view_id,
                layer_key,
                mode: pane.terminal.mode,
            });
        }
        self.timers.text_blink_deadline = combined_text_blink;

        // Render window-level chrome and overlays.
        self.glyph_atlas
            .set_drcs_generation(focused_snap.drcs_generation);
        let elapsed = now.saturating_duration_since(self.timers.app_started);
        {
            let mut uploader = GlyphUploader {
                device: &self.device,
                queue: &self.queue,
                atlas: &mut self.glyph_atlas,
            };
            if let Some(plan) = tab_bar.as_ref() {
                render_tab_bar_layer(
                    &mut uploader,
                    font_system,
                    plan,
                    surface_size.0,
                    chrome_layout.tab_bar_h,
                    elapsed,
                    false,
                    &mut self.geometry.chrome,
                );
                render_tab_bar_layer(
                    &mut uploader,
                    font_system,
                    plan,
                    surface_size.0,
                    chrome_layout.tab_bar_h,
                    elapsed,
                    true,
                    &mut self.geometry.dragged_tab,
                );
                if resolved_window_chrome.show_tab_tooltip
                    && let Some(tooltip) = plan.tooltip.as_ref()
                {
                    render_tab_tooltip(
                        &mut uploader,
                        font_system,
                        tooltip,
                        chrome_layout.tab_bar_h,
                        surface_size.1,
                        &card_style,
                        &mut self.geometry.tab_tooltip,
                    );
                }
            }
            if let Some(menu) = tab_menu {
                render_overlay(
                    &mut uploader,
                    font_system,
                    menu,
                    &chrome_layout,
                    &mut self.geometry.overlays[OverlayLayer::Overlay as usize],
                );
            }
            if let Some(popup) = gutter_popup {
                render_overlay(
                    &mut uploader,
                    font_system,
                    popup,
                    &chrome_layout,
                    &mut self.geometry.overlays[OverlayLayer::Top as usize],
                );
            }
            if let Some(toast) = toast {
                render_overlay(
                    &mut uploader,
                    font_system,
                    toast,
                    &chrome_layout,
                    &mut self.geometry.overlays[OverlayLayer::Toast as usize],
                );
            }
        }

        // Build and upload divider geometry.
        self.divider_geometry.clear();
        let div_rgb = divider_color(&focused_snap.palette);
        let div_color = pack_color(&div_rgb, bg_alpha);
        for divider in split.dividers {
            push_rect(
                divider.rect.x as f32,
                divider.rect.y as f32,
                divider.rect.width as f32,
                divider.rect.height as f32,
                div_color,
                &mut self.divider_geometry.vertices,
                &mut self.divider_geometry.indices,
            );
        }
        self.divider_upload.upload(
            &self.device,
            &self.queue,
            "divider_verts",
            "divider_idx",
            &self.divider_geometry.vertices,
            &self.divider_geometry.indices,
        );
        upload_window_chrome_geometry(self);

        self.post_process.prepare_frame(
            &self.device,
            &self.queue,
            PostProcessFrameInput {
                surface_width: surface_w,
                surface_height: surface_h,
                tab_bar_height: chrome_layout.tab_bar_h,
                opacity: f32::from(bg_alpha) / 255.0,
                focused: chrome.focused,
                now,
                snap: focused_snap,
                layout: focused_shader_layout.as_ref().unwrap_or(&chrome_layout),
                cursor_shape: focused_cursor_shape,
            },
        );
        drop(prepare);

        let submitted =
            submit_split_passes(self, &acquired.0, &prepared_panes, focused_clear_color);
        self.presentation.surface_failed |= !submitted;
        self.image_atlas.end_frame();
        self.glyph_atlas.end_frame();
        if !submitted {
            self.invalidate_terminal_rows();
            return None;
        }

        for meta in &prepared_panes {
            if let Some(pane_state) = self.pane_caches.get_mut(&meta.view_id) {
                pane_state.cache.terminal_layer_frame = Some((meta.layer_key, meta.mode));
            }
        }
        let ime_anchor = resolved.ime_anchor(dialog_ime_anchor, focused_ime_anchor);
        self.presentation.composed = Some(ComposedFrame {
            replay: None,
            cursor_blinks: terminal_cursor_blinks(focused_snap),
            source: acquired.0,
            overlays,
            presentation: PresentedScene {
                frame: PresentedFrame {
                    ime_anchor,
                    surface_width: surface_w,
                },
                tab_spark_animates,
            },
            geometry: consent_geometry,
            gutter: chrome_layout.gutter_px,
            dialog_text_complete,
        });
        self.present_pending_scene()
    }
}

fn upload_pane_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pane: &mut PaneGpuState,
    bg_alpha: u8,
) {
    let (terminal_clear_vertices, terminal_clear_indices) =
        dirty_rect_clear_geometry(pane.geometry.terminal_dirty_rects.iter());
    pane.uploads.terminal_clear.upload(
        device,
        queue,
        "pane_terminal_clear_verts",
        "pane_terminal_clear_idx",
        &terminal_clear_vertices,
        &terminal_clear_indices,
    );
    frame::upload_surface_cutouts(
        device,
        queue,
        &mut pane.uploads.surface_clear,
        &mut pane.cache.terminal_layer,
        bg_alpha,
        !pane.image_geometry[ImageLayer::Under as usize]
            .batches
            .is_empty(),
    );
    pane.uploads.terminal_decorations.upload(
        device,
        queue,
        "pane_decorations_verts",
        "pane_decorations_idx",
        &pane.geometry.terminal_decorations.vertices,
        &pane.geometry.terminal_decorations.indices,
    );
    pane.uploads.terminal_cursor.upload(
        device,
        queue,
        "pane_cursor_verts",
        "pane_cursor_idx",
        &pane.geometry.terminal_cursor.vertices,
        &pane.geometry.terminal_cursor.indices,
    );
    pane.uploads.terminal.upload(
        device,
        queue,
        &pane.geometry.terminal,
        ("pane_bg_verts", "pane_bg_idx"),
    );
    for layer in ImageLayer::ORDER {
        upload_image_geometry(
            device,
            queue,
            &mut pane.uploads.images[layer as usize],
            &pane.image_geometry[layer as usize],
        );
    }
    pane.uploads.pane_bg_clear.upload(
        device,
        queue,
        "pane_bg_clear_verts",
        "pane_bg_clear_idx",
        &pane.pane_bg_clear_geometry.vertices,
        &pane.pane_bg_clear_geometry.indices,
    );
    pane.uploads.status_line.upload(
        device,
        queue,
        &pane.status_line_geometry,
        ("pane_status_line_bg", "pane_status_line_idx"),
    );
    pane.uploads.bell.upload(
        device,
        queue,
        "pane_bell_bg",
        "pane_bell_idx",
        &pane.bell_geometry.vertices,
        &pane.bell_geometry.indices,
    );
    pane.uploads.local_overlays.upload(
        device,
        queue,
        &pane.local_overlay_geometry,
        ("pane_overlay_bg", "pane_overlay_idx"),
    );
    pane.uploads.pane_dim.upload(
        device,
        queue,
        "pane_dim_verts",
        "pane_dim_idx",
        &pane.pane_dim_geometry.vertices,
        &pane.pane_dim_geometry.indices,
    );
}

fn upload_window_chrome_geometry(renderer: &mut Renderer) {
    let device = &renderer.device;
    let queue = &renderer.queue;
    let geometry = &renderer.geometry;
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
        (&mut renderer.uploads.dragged_tab, &geometry.dragged_tab),
        (&mut renderer.uploads.tab_tooltip, &geometry.tab_tooltip),
    ] {
        upload.upload(device, queue, paint, ("chrome_bg", "chrome_indices"));
    }
}

fn submit_split_passes(
    renderer: &mut Renderer,
    view: &wgpu::TextureView,
    panes: &[PreparedPaneMeta],
    focused_clear_color: wgpu::Color,
) -> bool {
    let mut encoder = renderer
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

    for meta in panes {
        if let Some(pane) = renderer.pane_caches.get_mut(&meta.view_id) {
            update_pane_terminal_layer(
                &renderer.pipelines,
                &renderer.glyph_atlas,
                pane,
                &mut encoder,
            );
        }
    }

    let scene_target = renderer.post_process.scene_view().unwrap_or(view);
    if !encode_split_terminal_scene(
        renderer,
        &mut encoder,
        scene_target,
        panes,
        focused_clear_color,
    ) {
        return false;
    }

    if renderer.post_process.scene_view().is_some() {
        renderer
            .post_process
            .encode(&mut encoder, view, focused_clear_color);
    }

    // Encode base tab bar on `view`.
    if renderer.uploads.chrome.bg.has_indices || renderer.uploads.chrome.fg.is_drawable() {
        let mut pass = frame::surface_content_pass(&mut encoder, view);
        frame::draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.chrome.bg,
        );
        frame::draw_fg_upload(
            &mut pass,
            &renderer.pipelines.fg_pipeline,
            &renderer.screen_size_bind_group,
            &renderer.glyph_atlas,
            &renderer.uploads.chrome.fg,
        );
    }

    // Encode pane-local bell, find/preedit/completion overlays, and inactive
    // pane dimming on `view` clipped to each pane rectangle.
    encode_pane_local_overlays(renderer, &mut encoder, view, panes);

    // Encode window-level overlays above all panes.
    encode_window_overlays(renderer, &mut encoder, view);

    let commands = encoder.finish();
    renderer.queue.submit(Some(commands)).is_some()
}

fn update_pane_terminal_layer(
    pipelines: &super::pipelines::RenderPipelines,
    glyph_atlas: &super::GlyphAtlas,
    pane: &mut PaneGpuState,
    encoder: &mut wgpu::CommandEncoder,
) {
    if !pane.cache.terminal_layer.needs_full_repaint
        && !pane.uploads.terminal_clear.has_indices
        && !pane.uploads.terminal.bg.has_indices
        && !pane.uploads.terminal_decorations.has_indices
        && !pane.uploads.terminal_cursor.has_indices
        && !pane.uploads.terminal.fg.is_drawable()
    {
        return;
    }

    let mut pass = frame::terminal_texture_pass(
        encoder,
        &pane.cache.terminal_layer.background.view,
        pane.cache.terminal_layer.needs_full_repaint,
    );
    frame::draw_bg_upload(
        &mut pass,
        &pipelines.bg_pipeline.replace,
        &pane.screen_size_bind_group,
        &pane.uploads.terminal_clear,
    );
    frame::draw_bg_upload(
        &mut pass,
        &pipelines.bg_pipeline.replace,
        &pane.screen_size_bind_group,
        &pane.uploads.terminal.bg,
    );
    if let Some(ink) = &pane.cache.terminal_layer.ink {
        drop(pass);
        pass = frame::terminal_texture_pass(
            encoder,
            &ink.view,
            pane.cache.terminal_layer.needs_full_repaint,
        );
        frame::draw_bg_upload(
            &mut pass,
            &pipelines.bg_pipeline.replace,
            &pane.screen_size_bind_group,
            &pane.uploads.terminal_clear,
        );
    }
    frame::draw_bg_upload(
        &mut pass,
        &pipelines.bg_pipeline.overlay,
        &pane.screen_size_bind_group,
        &pane.uploads.terminal_decorations,
    );
    frame::draw_fg_upload(
        &mut pass,
        &pipelines.fg_pipeline,
        &pane.screen_size_bind_group,
        glyph_atlas,
        &pane.uploads.terminal.fg,
    );
    frame::draw_bg_upload(
        &mut pass,
        &pipelines.bg_pipeline.overlay,
        &pane.screen_size_bind_group,
        &pane.uploads.terminal_cursor,
    );
    drop(pass);

    pane.cache.terminal_layer.needs_full_repaint = false;
}

fn encode_split_terminal_scene(
    renderer: &Renderer,
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    panes: &[PreparedPaneMeta],
    focused_clear_color: wgpu::Color,
) -> bool {
    let surface_w = renderer.presentation.surface_config.width;
    let surface_h = renderer.presentation.surface_config.height;

    // Clear the target and paint each pane's own base color plus the shared
    // wallpaper clipped to that pane's rectangle.
    {
        let mut pass = frame::color_pass(
            encoder,
            target,
            "split_bg_pass",
            wgpu::LoadOp::Clear(focused_clear_color),
        );
        for meta in panes {
            let Some(pane) = renderer.pane_caches.get(&meta.view_id) else {
                continue;
            };
            let rect = pane.rect;
            if rect.is_empty() {
                continue;
            }
            pass.set_viewport(
                rect.x as f32,
                rect.y as f32,
                rect.width as f32,
                rect.height as f32,
                0.0,
                1.0,
            );
            pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
            frame::draw_bg_upload(
                &mut pass,
                &renderer.pipelines.bg_pipeline.replace,
                &pane.screen_size_bind_group,
                &pane.uploads.pane_bg_clear,
            );
            if let Some(background) = renderer.wallpaper.background.as_ref() {
                pass.set_viewport(0.0, 0.0, surface_w as f32, surface_h as f32, 0.0, 1.0);
                pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
                frame::draw_wallpaper(
                    &mut pass,
                    &renderer.pipelines.bg_image_pipeline,
                    &renderer.screen_size_bind_group,
                    background,
                    renderer.wallpaper.bg_alpha,
                );
            }
        }
    }

    for meta in panes {
        let Some(pane) = renderer.pane_caches.get(&meta.view_id) else {
            continue;
        };
        let rect = pane.rect;
        if rect.is_empty() {
            continue;
        }
        let vp = Some((rect.x, rect.y, rect.width, rect.height));
        let draw_middle_image = pane.cache.terminal_layer.ink.is_some()
            && pane.uploads.images[ImageLayer::Middle as usize].is_drawable();

        if !frame::submit_image_pass_in_rect(
            &renderer.device,
            &renderer.queue,
            &renderer.pipelines.image_pipeline,
            &pane.screen_size_bind_group,
            &renderer.image_atlas,
            encoder,
            target,
            &pane.uploads.images[ImageLayer::Under as usize],
            vp,
        ) {
            return false;
        }

        if draw_middle_image {
            {
                let mut pass = frame::surface_content_pass(encoder, target);
                set_pane_viewport(&mut pass, rect);
                frame::draw_bg_upload(
                    &mut pass,
                    &renderer.pipelines.bg_pipeline.replace,
                    &pane.screen_size_bind_group,
                    &pane.uploads.surface_clear,
                );
                frame::draw_terminal_layer_quad(
                    &mut pass,
                    &renderer.pipelines.layer_pipeline,
                    &pane.screen_size_bind_group,
                    &pane.cache.terminal_layer,
                    &pane.cache.terminal_layer.background.bind_group,
                );
            }
            if !frame::submit_image_pass_in_rect(
                &renderer.device,
                &renderer.queue,
                &renderer.pipelines.image_pipeline,
                &pane.screen_size_bind_group,
                &renderer.image_atlas,
                encoder,
                target,
                &pane.uploads.images[ImageLayer::Middle as usize],
                vp,
            ) {
                return false;
            }
        }

        {
            let mut pass = frame::surface_content_pass(encoder, target);
            set_pane_viewport(&mut pass, rect);
            if !draw_middle_image {
                frame::draw_bg_upload(
                    &mut pass,
                    &renderer.pipelines.bg_pipeline.replace,
                    &pane.screen_size_bind_group,
                    &pane.uploads.surface_clear,
                );
                frame::draw_terminal_layer_quad(
                    &mut pass,
                    &renderer.pipelines.layer_pipeline,
                    &pane.screen_size_bind_group,
                    &pane.cache.terminal_layer,
                    &pane.cache.terminal_layer.background.bind_group,
                );
            }
            if let Some(ink) = &pane.cache.terminal_layer.ink {
                frame::draw_terminal_layer_quad(
                    &mut pass,
                    &renderer.pipelines.layer_pipeline,
                    &pane.screen_size_bind_group,
                    &pane.cache.terminal_layer,
                    &ink.bind_group,
                );
            }
        }

        if !frame::submit_image_pass_in_rect(
            &renderer.device,
            &renderer.queue,
            &renderer.pipelines.image_pipeline,
            &pane.screen_size_bind_group,
            &renderer.image_atlas,
            encoder,
            target,
            &pane.uploads.images[ImageLayer::Over as usize],
            vp,
        ) {
            return false;
        }

        if pane.uploads.status_line.bg.has_indices || pane.uploads.status_line.fg.is_drawable() {
            let mut pass = frame::surface_content_pass(encoder, target);
            set_pane_viewport(&mut pass, rect);
            frame::draw_bg_upload(
                &mut pass,
                &renderer.pipelines.bg_pipeline.overlay,
                &pane.screen_size_bind_group,
                &pane.uploads.status_line.bg,
            );
            frame::draw_fg_upload(
                &mut pass,
                &renderer.pipelines.fg_pipeline,
                &pane.screen_size_bind_group,
                &renderer.glyph_atlas,
                &pane.uploads.status_line.fg,
            );
        }
    }

    if renderer.divider_upload.has_indices {
        let mut pass = frame::surface_content_pass(encoder, target);
        frame::draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.divider_upload,
        );
    }

    true
}

fn encode_pane_local_overlays(
    renderer: &Renderer,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    panes: &[PreparedPaneMeta],
) {
    let any_pane_overlay = panes.iter().any(|meta| {
        renderer.pane_caches.get(&meta.view_id).is_some_and(|pane| {
            pane.uploads.bell.has_indices
                || pane.uploads.local_overlays.bg.has_indices
                || pane.uploads.local_overlays.fg.is_drawable()
                || (pane.has_dim && pane.uploads.pane_dim.has_indices)
        })
    });
    if !any_pane_overlay {
        return;
    }

    let mut pass = frame::color_pass(encoder, view, "pane_overlay_pass", wgpu::LoadOp::Load);
    for meta in panes {
        let Some(pane) = renderer.pane_caches.get(&meta.view_id) else {
            continue;
        };
        if pane.rect.is_empty() {
            continue;
        }
        set_pane_viewport(&mut pass, pane.rect);
        frame::draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.overlay,
            &pane.screen_size_bind_group,
            &pane.uploads.bell,
        );
        frame::draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.overlay,
            &pane.screen_size_bind_group,
            &pane.uploads.local_overlays.bg,
        );
        frame::draw_fg_upload(
            &mut pass,
            &renderer.pipelines.fg_pipeline,
            &pane.screen_size_bind_group,
            &renderer.glyph_atlas,
            &pane.uploads.local_overlays.fg,
        );
        if pane.has_dim {
            frame::draw_bg_upload(
                &mut pass,
                &renderer.pipelines.bg_pipeline.overlay,
                &pane.screen_size_bind_group,
                &pane.uploads.pane_dim,
            );
        }
    }
}

fn encode_window_overlays(
    renderer: &Renderer,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) {
    let uploads = &renderer.uploads;
    let layers = [
        &uploads.dragged_tab,
        &uploads.overlays[OverlayLayer::Overlay as usize],
        &uploads.tab_tooltip,
        &uploads.overlays[OverlayLayer::Top as usize],
        &uploads.overlays[OverlayLayer::Toast as usize],
        &uploads.overlays[OverlayLayer::Dialog as usize],
    ];
    if !layers
        .iter()
        .any(|layer| layer.bg.has_indices || layer.fg.is_drawable())
    {
        return;
    }

    let mut pass = frame::color_pass(encoder, view, "window_overlay_pass", wgpu::LoadOp::Load);
    for layer in layers {
        frame::draw_bg_upload(
            &mut pass,
            &renderer.pipelines.bg_pipeline.overlay,
            &renderer.screen_size_bind_group,
            &layer.bg,
        );
        frame::draw_fg_upload(
            &mut pass,
            &renderer.pipelines.fg_pipeline,
            &renderer.screen_size_bind_group,
            &renderer.glyph_atlas,
            &layer.fg,
        );
    }
}

fn set_pane_viewport(
    pass: &mut wgpu::RenderPass<'_>,
    rect: ViewRect,
) {
    pass.set_viewport(
        rect.x as f32,
        rect.y as f32,
        rect.width as f32,
        rect.height as f32,
        0.0,
        1.0,
    );
    pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn pane_gpu_state_resizes_and_invalidates_cleanly() {
        let (device, queue) = crate::graphics_device();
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
        let image_atlas = crate::renderer::image_atlas::ImageAtlas::new(&device);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());

        let mut pane = PaneGpuState::new(
            &device,
            &queue,
            &screen_layout,
            image_atlas.bind_group_layout(),
            &sampler,
            wgpu::TextureFormat::Rgba8Unorm,
            ViewRect::new(0, 0, 120, 80),
        );
        assert_eq!(pane.cache.terminal_layer.width, 120);
        assert_eq!(pane.cache.terminal_layer.height, 80);
        assert!(pane.cache.terminal_layer.needs_full_repaint);

        pane.cache.terminal_layer.needs_full_repaint = false;
        // Moving origin without changing dimensions reuses the offscreen
        // texture.
        pane.ensure_size(
            &device,
            &queue,
            image_atlas.bind_group_layout(),
            ViewRect::new(122, 24, 120, 80),
        );
        assert_eq!(pane.rect, ViewRect::new(122, 24, 120, 80));
        assert!(!pane.cache.terminal_layer.needs_full_repaint);

        // Changing dimensions replaces the texture and schedules a full
        // repaint.
        pane.ensure_size(
            &device,
            &queue,
            image_atlas.bind_group_layout(),
            ViewRect::new(122, 24, 160, 80),
        );
        assert_eq!(pane.cache.terminal_layer.width, 160);
        assert!(pane.cache.terminal_layer.needs_full_repaint);

        pane.cache.terminal_layer.needs_full_repaint = false;
        pane.invalidate_layer();
        assert!(pane.cache.terminal_layer.needs_full_repaint);
    }
}
