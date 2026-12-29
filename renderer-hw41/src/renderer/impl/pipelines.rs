use wgpu::TextureFormat;

use super::BgVertex;
use super::FgQuad;
use super::ImageVertex;
use crate::renderer::background::BgImageVertex;

pub(super) struct BgPipeline {
    pub(super) replace: wgpu::RenderPipeline,
    pub(super) overlay: wgpu::RenderPipeline,
}
pub(super) struct RenderPipelines {
    pub(super) blitter: wgpu::util::TextureBlitter,
    pub(super) bg_pipeline: BgPipeline,
    pub(super) fg_pipeline: wgpu::RenderPipeline,
    pub(super) image_pipeline: wgpu::RenderPipeline,
    pub(super) bg_image_pipeline: wgpu::RenderPipeline,
    pub(super) layer_pipeline: wgpu::RenderPipeline,
}

pub(super) fn build_pipeline_for_format(
    format: TextureFormat,
    device: &wgpu::Device,
    pipeline_cache: Option<(wgpu::PipelineCache, std::path::PathBuf)>,
    screen_size_layout: &wgpu::BindGroupLayout,
    bg_image_layout: &wgpu::BindGroupLayout,
    glyph_layout: &wgpu::BindGroupLayout,
    image_layout: &wgpu::BindGroupLayout,
) -> RenderPipelines {
    let create_pipelines = tracing::debug_span!("create_pipelines").entered();
    let cache = pipeline_cache.as_ref().map(|(cache, _)| cache);
    let build = |spec: PipelineSpec<'_>| create_pipeline(device, format, cache, spec);
    let shader = |label, source: &'static str| {
        device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        })
    };
    let layout = |label, texture: Option<&wgpu::BindGroupLayout>| {
        let groups = [Some(screen_size_layout), texture];
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &groups[..if texture.is_some() { 2 } else { 1 }],
            immediate_size: 0,
        })
    };
    let premultiplied = Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
    let bg_shader = shader("bg_shader", include_str!("../shaders/bg.wgsl"));
    let bg_layout = layout("bg_pipeline_layout", None);
    let build_background = |label, blend| {
        build(PipelineSpec {
            label,
            layout: &bg_layout,
            shader: &bg_shader,
            vertex_buffer: vertex_layout::<BgVertex>(
                &wgpu::vertex_attr_array![0 => Float32x2, 1 => Uint32],
            ),
            blend,
        })
    };
    // Terminal cells replace the layer's pixels, including window opacity.
    // Overlays instead blend shadows and rounded edges over the composed scene.
    let bg_pipeline = BgPipeline {
        replace: build_background("bg_pipeline", None),
        overlay: build_background("overlay_bg_pipeline", premultiplied),
    };
    let fg_pipeline = build(PipelineSpec {
        label: "fg_pipeline",
        layout: &layout("fg_pipeline_layout", Some(glyph_layout)),
        shader: &shader("fg_shader", include_str!("../shaders/fg.wgsl")),
        vertex_buffer: instance_layout::<FgQuad>(&wgpu::vertex_attr_array![
            0 => Float32x2,
            1 => Float32x2,
            2 => Float32x2,
            3 => Float32x4,
            4 => Float32x4,
            5 => Uint32,
            6 => Uint32,
        ]),
        blend: premultiplied,
    });
    let image_layout = layout("image_pipeline_layout", Some(image_layout));
    let image_pipeline = build(PipelineSpec {
        label: "image_pipeline",
        layout: &image_layout,
        shader: &shader("image_shader", include_str!("../shaders/image.wgsl")),
        vertex_buffer: vertex_layout::<ImageVertex>(&wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x4
        ]),
        blend: premultiplied,
    });
    let layer_pipeline = build(PipelineSpec {
        label: "layer_pipeline",
        layout: &image_layout,
        shader: &shader("layer_shader", include_str!("../shaders/layer.wgsl")),
        vertex_buffer: vertex_layout::<ImageVertex>(&wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2
        ]),
        blend: premultiplied,
    });

    // ---- Background image pipeline ----
    // Drawn as the very first thing in the bg pass, before cell quads,
    // so that cells skipping their bg quad (default-bg cells) reveal
    // the image while explicitly-coloured SGR cells overpaint it.
    // Both the clear color and the wallpaper contribution carry window
    // opacity. Use the original texture alpha to mask the clear color so
    // opacity is applied once to their composition.
    let wallpaper_blend = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Constant,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    };
    let bg_image_pipeline = build(PipelineSpec {
        label: "bg_image_pipeline",
        layout: &layout("bg_image_pipeline_layout", Some(bg_image_layout)),
        shader: &shader("bg_image_shader", include_str!("../shaders/bg_image.wgsl")),
        vertex_buffer: vertex_layout::<BgImageVertex>(&wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32
        ]),
        blend: Some(wgpu::BlendState {
            color: wallpaper_blend,
            alpha: wallpaper_blend,
        }),
    });

    drop(create_pipelines);

    #[cfg(feature = "vulkan")]
    if let Some((cache, path)) = pipeline_cache
        && let Err(error) = std::thread::Builder::new()
            .name("pipeline-cache".into())
            .spawn(move || save_pipeline_cache(cache, path))
    {
        warn!("failed to start pipeline cache writer: {error}");
    }

    RenderPipelines {
        blitter: wgpu::util::TextureBlitter::new(device, format),
        fg_pipeline,
        bg_pipeline,
        image_pipeline,
        bg_image_pipeline,
        layer_pipeline,
    }
}

#[cfg(feature = "vulkan")]
fn save_pipeline_cache(
    cache: wgpu::PipelineCache,
    path: std::path::PathBuf,
) {
    use std::io::Write;

    let Some(data) = cache.get_data() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let Ok(mut file) = atomic_write_file::AtomicWriteFile::options().open(path) else {
        warn!("failed to open pipeline cache for writing");
        return;
    };
    if let Err(error) = file.write_all(&data) {
        warn!("failed to write pipeline cache: {error}");
        return;
    }
    if let Err(error) = file.commit() {
        warn!("failed to commit pipeline cache: {error}");
        return;
    }

    info!("pipeline cache saved ({} bytes)", data.len());
}

fn vertex_layout<V>(attributes: &[wgpu::VertexAttribute]) -> wgpu::VertexBufferLayout<'_> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<V>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes,
    }
}

fn instance_layout<V>(attributes: &[wgpu::VertexAttribute]) -> wgpu::VertexBufferLayout<'_> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<V>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes,
    }
}

struct PipelineSpec<'a> {
    label: &'a str,
    layout: &'a wgpu::PipelineLayout,
    shader: &'a wgpu::ShaderModule,
    vertex_buffer: wgpu::VertexBufferLayout<'a>,
    blend: Option<wgpu::BlendState>,
}

fn create_pipeline(
    device: &wgpu::Device,
    format: TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
    spec: PipelineSpec<'_>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(spec.label),
        layout: Some(spec.layout),
        vertex: wgpu::VertexState {
            module: spec.shader,
            entry_point: Some("vs_main"),
            buffers: &[Some(spec.vertex_buffer)],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: spec.shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: spec.blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use wgpu::util::DeviceExt;

    use super::super::frame::draw_wallpaper;
    use super::super::push_rect;
    use super::super::row_cache::cell_background_cutout;
    use super::*;
    use crate::renderer::background;
    use crate::renderer::glyph_atlas::GlyphAtlas;
    use crate::renderer::image_atlas::ImageAtlas;

    fn test_screen(
        device: &wgpu::Device,
        width: u32,
    ) -> (wgpu::BindGroupLayout, wgpu::BindGroup) {
        let screen_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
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
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::bytes_of(&[width as f32, 1.0, 0.0, 0.0]),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let screen = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &screen_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        (screen_layout, screen)
    }

    fn test_target(
        device: &wgpu::Device,
        width: u32,
    ) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    fn read_target(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut encoder: wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> Vec<u8> {
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(texture.width()) * 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &output,
                layout: wgpu::TexelCopyBufferLayout::default(),
            },
            texture.size(),
        );
        queue.submit([encoder.finish()]);
        output
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.expect("map pixel"));
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("read rendered pixels");
        output.slice(..).get_mapped_range().unwrap().to_vec()
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn floating_card_shadow_blends_over_the_scene() {
        let (device, queue) = crate::graphics_device();
        let (screen_layout, screen) = test_screen(&device, 1);
        let RenderPipelines {
            bg_pipeline: bg, ..
        } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &background::bind_group_layout(&device),
            GlyphAtlas::new(&device).bind_group_layout(),
            ImageAtlas::new(&device).bind_group_layout(),
        );
        let texture = test_target(&device, 1);
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        push_rect(0.0, 0.0, 1.0, 1.0, 0x00000040, &mut vertices, &mut indices);
        let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let indices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&bg.overlay);
            pass.set_bind_group(0, &screen, &[]);
            pass.set_vertex_buffer(0, vertices.slice(..));
            pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..6, 0, 0..1);
        }
        assert_eq!(
            read_target(&device, &queue, encoder, &texture),
            [191, 191, 191, 255]
        );
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn translucent_terminal_decorations_and_bar_cursors_blend_over_existing_color() {
        use super::super::frame::draw_terminal_ink;
        use super::super::uploads::PaneUploads;

        let (device, queue) = crate::graphics_device();
        let (screen_layout, screen) = test_screen(&device, 3);
        let atlas = GlyphAtlas::new(&device);
        let RenderPipelines {
            fg_pipeline: glyph,
            bg_pipeline: bg,
            ..
        } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &background::bind_group_layout(&device),
            atlas.bind_group_layout(),
            ImageAtlas::new(&device).bind_group_layout(),
        );
        let mut uploads = PaneUploads::default();
        for (upload, x, color) in [
            (&mut uploads.terminal_decorations, 0.0, 0xff000080),
            (&mut uploads.terminal_cursor, 1.0, 0x00ff0080),
        ] {
            let mut vertices = Vec::new();
            let mut indices = Vec::new();
            push_rect(x, 0.0, 2.0, 1.0, color, &mut vertices, &mut indices);
            upload.upload(
                &device,
                &queue,
                "terminal ink vertices",
                "terminal ink indices",
                &vertices,
                &indices,
            );
        }
        let texture = test_target(&device, 3);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLUE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            draw_terminal_ink(&mut pass, &bg, &glyph, &screen, &atlas, &uploads);
        }
        assert_eq!(
            read_target(&device, &queue, encoder, &texture),
            [128, 0, 127, 255, 64, 128, 63, 255, 0, 128, 127, 255]
        );
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn wallpaper_composes_at_window_opacity_without_dimming_opaque_chrome() {
        use image41::background::BackgroundFrame;
        use image41::background::BackgroundPlayback;

        let (device, queue) = crate::graphics_device();
        let (screen_layout, screen) = test_screen(&device, 4);
        let wallpaper_layout = background::bind_group_layout(&device);
        let RenderPipelines {
            bg_pipeline: bg,
            bg_image_pipeline: pipeline,
            ..
        } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &wallpaper_layout,
            GlyphAtlas::new(&device).bind_group_layout(),
            ImageAtlas::new(&device).bind_group_layout(),
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let playback = BackgroundPlayback::open(&path).unwrap();
        let frame = BackgroundFrame {
            known_opaque: false,
            width: 4,
            height: 1,
            pixels: vec![255, 0, 0, 255, 255, 0, 0, 128, 255, 0, 0, 0, 255, 0, 0, 255],
            delay: None,
        };
        let mut wallpaper = background::Background::from_loaded(
            &device,
            &queue,
            (
                &wallpaper_layout,
                &device.create_sampler(&wgpu::SamplerDescriptor {
                    min_filter: wgpu::FilterMode::Linear,
                    mag_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }),
            ),
            &background::BackgroundTextures::default(),
            path,
            0.5,
            (4, 1),
            playback,
            std::sync::Arc::new(frame),
        )
        .unwrap();

        let mut chrome = Vec::new();
        let mut indices = Vec::new();
        push_rect(3.0, 0.0, 1.0, 1.0, 0x00ff00ff, &mut chrome, &mut indices);
        let chrome = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&chrome),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let indices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        let target = test_target(&device, 4);
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        for (opacity, dim, expected) in [
            (
                128,
                0.5,
                [[64, 0, 0, 128], [32, 0, 64, 128], [0, 0, 128, 128]],
            ),
            (128, 0.0, [[0, 0, 128, 128]; 3]),
            (
                255,
                f32::EPSILON / 2.0,
                [[0, 0, 0, 255], [0, 0, 127, 255], [0, 0, 255, 255]],
            ),
            (255, 0.0, [[0, 0, 255, 255]; 3]),
            (0, 1.0, [[0; 4]; 3]),
            (
                255,
                1.0,
                [[255, 0, 0, 255], [128, 0, 127, 255], [0, 0, 255, 255]],
            ),
        ] {
            wallpaper.set_dim(&queue, dim);
            let mut encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            {
                let opacity_fraction = f64::from(opacity) / 255.0;
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.0,
                                g: 0.0,
                                b: opacity_fraction,
                                a: opacity_fraction,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    ..Default::default()
                });
                draw_wallpaper(&mut pass, &pipeline, &screen, &wallpaper, opacity);
                pass.set_pipeline(&bg.replace);
                pass.set_bind_group(0, &screen, &[]);
                pass.set_vertex_buffer(0, chrome.slice(..));
                pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..6, 0, 0..1);
            }
            let pixels = read_target(&device, &queue, encoder, &target);
            assert_eq!(
                &pixels[..12],
                expected.as_flattened(),
                "opacity {opacity}, dim {dim}"
            );
            assert_eq!(&pixels[12..], &[0, 255, 0, 255]);
        }
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn oversized_wallpaper_keeps_its_original_cover_crop() {
        use image41::background::BackgroundFrame;
        use image41::background::BackgroundPlayback;

        let (device, queue) = crate::graphics_device();
        let (screen_layout, screen) = test_screen(&device, 4);
        let wallpaper_layout = background::bind_group_layout(&device);
        let RenderPipelines {
            bg_image_pipeline: pipeline,
            ..
        } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &wallpaper_layout,
            GlyphAtlas::new(&device).bind_group_layout(),
            ImageAtlas::new(&device).bind_group_layout(),
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let playback = BackgroundPlayback::open(&path).unwrap();
        let limit = device.limits().max_texture_dimension_2d as usize;
        let mut row = [0, 0, 0, 255].repeat(limit * 2);
        for pixel in row[(limit - 4) * 4..(limit + 4) * 4].as_chunks_mut::<4>().0 {
            pixel[0] = 255;
        }
        let frame = BackgroundFrame {
            known_opaque: false,
            width: (limit * 2) as u32,
            height: 3,
            pixels: row.repeat(3),
            delay: None,
        };
        let wallpaper = background::Background::from_loaded(
            &device,
            &queue,
            (
                &wallpaper_layout,
                &device.create_sampler(&wgpu::SamplerDescriptor {
                    min_filter: wgpu::FilterMode::Linear,
                    mag_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }),
            ),
            &background::BackgroundTextures::default(),
            path,
            1.0,
            (4, 1),
            playback,
            std::sync::Arc::new(frame),
        )
        .unwrap();

        let target = test_target(&device, 4);
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            draw_wallpaper(&mut pass, &pipeline, &screen, &wallpaper, 255);
        }
        let pixels = read_target(&device, &queue, encoder, &target);
        assert_eq!(pixels.len(), 16);
        for (pixel, red) in pixels.as_chunks::<4>().0.iter().zip([64, 255, 255, 64]) {
            assert!(pixel[0].abs_diff(red) <= 2, "{pixels:?}");
            assert_eq!(pixel[1..], [0, 0, 255]);
        }
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn explicit_sgr_backgrounds_mask_deep_kitty_images_at_every_opacity() {
        verify_image_layers(false, false);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn streaming_image_tiles_preserves_blending_and_terminal_layers() {
        verify_image_layers(true, false);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn kitty_alpha_replaces_wallpaper_on_transparent_surfaces() {
        verify_image_layers(false, true);
    }

    fn verify_image_layers(
        stream_images: bool,
        kitty_alpha: bool,
    ) {
        use image41::background::BackgroundFrame;
        use image41::background::BackgroundPlayback;
        use renderer41::image::ImageSourceId;
        use renderer41::layout::ClipRect;
        use renderer41::layout::FrameLayout;
        use renderer41::layout::order_image_layers;
        use renderer41::paint::cell_background_spans;
        use renderer41::paint::resolve_painted_cell;
        use terminal41::VisibleImage;
        use terminal41::test_support::TestTerm;

        use super::super::frame::*;
        use super::super::geometry::BgGeometry;
        use super::super::layers::TerminalLayer;
        use super::super::uploads::GeometryUpload;
        use super::super::uploads::PaintLayerUpload;
        use super::super::uploads::PaneUploads;
        use super::super::uploads::upload_image_geometry;
        use crate::renderer::image_atlas::IMAGE_ATLAS_SIZE;
        use crate::renderer::image_atlas::ImagePixels;

        let (device, queue) = crate::graphics_device();
        let (screen_layout, screen) = test_screen(&device, 7);
        let wallpaper_layout = background::bind_group_layout(&device);
        let glyph_atlas = GlyphAtlas::new(&device);
        let mut image_atlas = ImageAtlas::new(&device);
        if stream_images {
            image_atlas.set_page_limit(1);
            // Pin the only cache page so the visible images reuse one streaming
            // page.
            let side = IMAGE_ATLAS_SIZE;
            let filler = image41::DecodedImage::single_frame(
                side,
                side,
                vec![0; (side * side * 4) as usize],
            );
            let pixels =
                ImagePixels::new(&filler, 0, [0, 0, side, side], [side as f32; 2]).unwrap();
            let tile = image_atlas.ensure_tile(
                &device,
                &queue,
                (view41::ViewId(1), ImageSourceId::Inline(0)),
                &pixels,
                &pixels.regions().next().unwrap(),
            );
            assert_eq!(tile.page_index, 0);
        }
        let RenderPipelines {
            fg_pipeline: glyph,
            bg_pipeline: bg,
            image_pipeline: image,
            bg_image_pipeline: wall,
            layer_pipeline,
            ..
        } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &wallpaper_layout,
            glyph_atlas.bind_group_layout(),
            image_atlas.bind_group_layout(),
        );
        let mut layer = TerminalLayer::new(
            &device,
            image_atlas.bind_group_layout(),
            &device.create_sampler(&Default::default()),
            TextureFormat::Rgba8Unorm,
            7,
            1,
        );
        let target = test_target(&device, 7);
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let playback = BackgroundPlayback::open(&path).unwrap();
        let wallpaper = background::Background::from_loaded(
            &device,
            &queue,
            (
                &wallpaper_layout,
                &device.create_sampler(&wgpu::SamplerDescriptor {
                    min_filter: wgpu::FilterMode::Linear,
                    mag_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }),
            ),
            &background::BackgroundTextures::default(),
            path,
            1.0,
            (7, 1),
            playback,
            std::sync::Arc::new(BackgroundFrame {
                known_opaque: false,
                width: 1,
                height: 1,
                pixels: vec![0, 255, 0, 255],
                delay: None,
            }),
        )
        .unwrap();

        let mut term = TestTerm::new_80x24();
        term.process(b" \x1b[48;2;0;0;255m  ");
        if kitty_alpha {
            term.process(b"\x1b]21;transparent_background_color1=blue@0.25\x07");
        }
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let row = &snap.rows[0];
        let layout = FrameLayout {
            cell_w: 2.0,
            cell_h: 1.0,
            baseline: 1.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut clip = layout.terminal_image_clip(snap, 7.0, 1.0);
        clip.right = 6.0;
        let solid_image = |id, x, width, z_index, color: [u8; 4]| VisibleImage {
            name: None,
            source_rect: None,
            id: u64::from(id),
            image: image41::DecodedImage::single_frame(1, 1, color.to_vec()),
            placement_order: u64::from(id),
            kitty_image_id: Some(id),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: 0,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: x,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width: width,
            display_height: 1,
            frame_index: 0,
            next_frame_in: None,
            z_index,
        };
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let purple_half_alpha = [255, 0, 255, 128];
        let blue_half_alpha = [0, 0, 255, 128];
        // Put the tile seam between the two visible pixels of the purple image.
        let tiled_width = IMAGE_ATLAS_SIZE + 1;
        let tiled_purple = VisibleImage {
            image: image41::DecodedImage::single_frame(
                tiled_width,
                1,
                purple_half_alpha.repeat(tiled_width as usize),
            ),
            screen_col: -((IMAGE_ATLAS_SIZE as i32 - 2) / 2),
            clip_cell: Some((0, 0)),
            ..solid_image(4, 0, tiled_width, 1, purple_half_alpha)
        };
        let mut images = vec![
            solid_image(1, 1, 5, -1_073_741_825, red),
            solid_image(2, 3, 2, -1_073_741_824, green),
            solid_image(5, 0, 2, 1, blue_half_alpha),
            tiled_purple,
            solid_image(3, 0, 2, 0, green),
        ];
        if stream_images {
            // Cross the in-flight limit in one pass. These layers leave the
            // opaque green base unchanged but must precede purple and blue.
            images.extend((6..10).map(|id| solid_image(id, 0, 2, 0, [0, 255, 0, 128])));
        }
        let mut ordered_images: Vec<_> = images.iter().collect();
        let layers = order_image_layers(&mut ordered_images, &layout);
        for (subpixel_clip, visible) in [
            (ClipRect { right: 1.5, ..clip }, false),
            (
                ClipRect {
                    right: 1.75,
                    ..clip
                },
                true,
            ),
            (ClipRect { top: 0.75, ..clip }, false),
            (ClipRect { top: 0.5, ..clip }, true),
        ] {
            let geometry = build_image_geometry(
                &device,
                &queue,
                &mut image_atlas,
                view41::ViewId(1),
                layers.behind_background,
                &layout,
                subpixel_clip,
                None,
            );
            assert_eq!(!geometry.batches.is_empty(), visible);
        }
        let mut image_geometry = |images| {
            build_image_geometry(
                &device,
                &queue,
                &mut image_atlas,
                view41::ViewId(1),
                images,
                &layout,
                clip,
                None,
            )
        };
        let deep = image_geometry(layers.behind_background);
        let middle = image_geometry(layers.between_background_and_text);
        let over = image_geometry(layers.above_text);
        assert_eq!(over.batches.len(), if stream_images { 8 } else { 1 });
        let mut uploads = PaneUploads::default();
        let mut chrome_upload = PaintLayerUpload::default();
        upload_image_geometry(
            &device,
            &queue,
            &mut uploads.images[super::super::ImageLayer::Under as usize],
            &deep,
        );

        let upload_bg = |upload: &mut GeometryUpload, geometry: &BgGeometry| {
            upload.upload(
                &device,
                &queue,
                "test vertices",
                "test indices",
                &geometry.vertices,
                &geometry.indices,
            );
        };
        for (split_ink, draw_ink) in [(false, false), (true, true), (false, true)] {
            if split_ink {
                assert!(layer.update_ink(&device, image_atlas.bind_group_layout(), true, false));
                upload_image_geometry(
                    &device,
                    &queue,
                    &mut uploads.images[super::super::ImageLayer::Middle as usize],
                    &middle,
                );
                upload_image_geometry(
                    &device,
                    &queue,
                    &mut uploads.images[super::super::ImageLayer::Over as usize],
                    &over,
                );
                let mut chrome = BgGeometry::default();
                push_rect(
                    5.0,
                    0.0,
                    1.0,
                    1.0,
                    0xffff00ff,
                    &mut chrome.vertices,
                    &mut chrome.indices,
                );
                upload_bg(&mut chrome_upload.bg, &chrome);
            } else if draw_ink {
                if stream_images {
                    // The streaming rejection check below needs the old
                    // batches.
                    break;
                }
                assert!(layer.update_ink(&device, image_atlas.bind_group_layout(), false, false));
                let empty = Default::default();
                upload_image_geometry(
                    &device,
                    &queue,
                    &mut uploads.images[super::super::ImageLayer::Middle as usize],
                    &empty,
                );
                upload_image_geometry(
                    &device,
                    &queue,
                    &mut uploads.images[super::super::ImageLayer::Over as usize],
                    &empty,
                );
                upload_bg(&mut chrome_upload.bg, &BgGeometry::default());
            }
            for opacity in [0, 128, 255] {
                if kitty_alpha && opacity == 255 {
                    continue;
                }
                let mut bg_geometry = BgGeometry::default();
                let mut cutouts = Vec::new();
                for col in 0..3 {
                    let painted = resolve_painted_cell(snap, row, 0, col, None, true);
                    for span in
                        cell_background_spans(snap, row, 0, col, &painted, true, (0.0, 2.0, 7.0))
                    {
                        let color = renderer41::paint::background_paint(span.color, opacity, true);
                        push_rect(
                            span.left,
                            0.0,
                            span.right - span.left,
                            1.0,
                            u32::from_be_bytes([color.red, color.green, color.blue, color.alpha]),
                            &mut bg_geometry.vertices,
                            &mut bg_geometry.indices,
                        );
                        cutouts
                            .push(cell_background_cutout(span.left, span.right, 0.0, 1.0).unwrap());
                    }
                }
                layer.cutouts.reset_rows(1, false);
                layer.cutouts.set_row(0, cutouts);
                layer.surface_clear_color = surface_clear_color(snap, opacity);
                upload_surface_cutouts(
                    &device,
                    &queue,
                    &mut uploads.surface_clear,
                    &mut layer,
                    opacity,
                    !deep.batches.is_empty(),
                );
                upload_bg(&mut uploads.terminal.bg, &bg_geometry);

                for has_wallpaper in [false, true] {
                    let mut encoder =
                        device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                    paint_test_layer(
                        &mut encoder,
                        &layer.background.view,
                        &bg.replace,
                        &screen,
                        &uploads.terminal.bg,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    );
                    if draw_ink {
                        let mut white = BgGeometry::default();
                        push_rect(
                            4.0,
                            0.0,
                            1.0,
                            1.0,
                            0xffffffff,
                            &mut white.vertices,
                            &mut white.indices,
                        );
                        upload_bg(&mut uploads.terminal_decorations, &white);
                        let (texture, load) = layer
                            .ink
                            .as_ref()
                            .map_or((&layer.background, wgpu::LoadOp::Load), |ink| {
                                (ink, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT))
                            });
                        paint_test_layer(
                            &mut encoder,
                            &texture.view,
                            &bg.replace,
                            &screen,
                            &uploads.terminal_decorations,
                            load,
                        );
                    }
                    {
                        let mut pass = color_pass(
                            &mut encoder,
                            &view,
                            "test_bg_pass",
                            wgpu::LoadOp::Clear(layer.surface_clear_color),
                        );
                        if has_wallpaper {
                            draw_wallpaper(&mut pass, &wall, &screen, &wallpaper, opacity);
                        }
                    }
                    let scene = PaneScene {
                        device: &device,
                        queue: &queue,
                        screen: &screen,
                        background_pipeline: &bg,
                        layer_pipeline: &layer_pipeline,
                        glyph_pipeline: &glyph,
                        image_pipeline: &image,
                        glyph_atlas: &glyph_atlas,
                        image_atlas: &image_atlas,
                        layer: &layer,
                        uploads: &uploads,
                    };
                    assert!(encode_pane_layers(&mut encoder, &view, &scene, None));
                    encode_chrome(
                        &mut encoder,
                        &view,
                        &bg,
                        &glyph,
                        &screen,
                        &glyph_atlas,
                        &chrome_upload,
                    );
                    let base = layer.surface_clear_color;
                    let base_pixel = if has_wallpaper {
                        [0, opacity, 0, opacity]
                    } else {
                        [base.r, base.g, base.b, base.a]
                            .map(|channel| (channel * 255.0).round() as u8)
                    };
                    let cell_alpha = if kitty_alpha { 64 } else { opacity };
                    let blue = [0, 0, cell_alpha, cell_alpha];
                    let expected = if split_ink {
                        [
                            [64, 63, 192, 255],
                            [64, 63, 192, 255],
                            blue,
                            green,
                            [255; 4],
                            [255, 255, 0, 255],
                            blue,
                        ]
                    } else {
                        let ink = if draw_ink { [255; 4] } else { blue };
                        [base_pixel, red, blue, blue, ink, blue, blue]
                    };
                    assert_eq!(
                        read_target(&device, &queue, encoder, &target),
                        expected.as_flattened(),
                        "opacity {opacity}, wallpaper {has_wallpaper}, split ink {split_ink}",
                    );
                }
            }
        }

        if stream_images {
            assert_rejected_image_batch(
                &PaneScene {
                    device: &device,
                    queue: &queue,
                    screen: &screen,
                    background_pipeline: &bg,
                    layer_pipeline: &layer_pipeline,
                    glyph_pipeline: &glyph,
                    image_pipeline: &image,
                    glyph_atlas: &glyph_atlas,
                    image_atlas: &image_atlas,
                    layer: &layer,
                    uploads: &uploads,
                },
                &view,
            );
        }
    }

    fn assert_rejected_image_batch(
        scene: &super::super::frame::PaneScene<'_>,
        view: &wgpu::TextureView,
    ) {
        let buffer = scene.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = scene.device.create_command_encoder(&Default::default());
        encoder.clear_buffer(&buffer, 0, None);
        // The first overflow draw submits this encoder. The destroyed buffer
        // makes that submission fail while leaving the queue and target valid.
        buffer.destroy();
        let errors = scene.device.push_error_scope(wgpu::ErrorFilter::Validation);
        assert!(!super::super::frame::encode_pane_layers(
            &mut encoder,
            view,
            scene,
            None,
        ));
        assert!(pollster::block_on(errors.pop()).is_some());
    }

    fn paint_test_layer(
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        pipeline: &wgpu::RenderPipeline,
        screen: &wgpu::BindGroup,
        upload: &super::super::uploads::GeometryUpload,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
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
        });
        super::super::frame::draw_bg_upload(&mut pass, pipeline, screen, upload);
    }

    fn read_target_rows(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut encoder: wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> Vec<Vec<[u8; 4]>> {
        let width = texture.width();
        let height = texture.height();
        let bytes_per_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(bytes_per_row) * u64::from(height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &output,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        queue.submit([encoder.finish()]);
        output
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.expect("map pixels"));
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("read rendered pixels");
        let mapped = output.slice(..).get_mapped_range().unwrap();
        let stride = bytes_per_row as usize;
        (0..height as usize)
            .map(|row| {
                mapped[row * stride..row * stride + width as usize * 4]
                    .as_chunks::<4>()
                    .0
                    .to_vec()
            })
            .collect()
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn glyph_shader_filters_scaled_diagonals_without_padding_bleed_and_keeps_blocks_crisp() {
        use renderer41::text::AtlasQuad;
        use renderer41::text::GlyphSampling;

        use super::super::geometry::FgGeometry;
        use super::super::geometry::push_fg_quad;

        let (device, queue) = crate::graphics_device();
        let target_w = 20u32;
        let target_h = 22u32;
        let screen_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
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
            label: None,
            contents: bytemuck::bytes_of(&[target_w as f32, target_h as f32, 0.0, 0.0]),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let screen = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &screen_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: screen_uniform.as_entire_binding(),
            }],
        });
        let atlas = GlyphAtlas::new(&device);
        let RenderPipelines { fg_pipeline, .. } = build_pipeline_for_format(
            TextureFormat::Rgba8Unorm,
            &device,
            None,
            &screen_layout,
            &background::bind_group_layout(&device),
            atlas.bind_group_layout(),
            ImageAtlas::new(&device).bind_group_layout(),
        );

        let atlas_size = 64u32;
        let mut texels = vec![0u8; (atlas_size * atlas_size * 4) as usize];
        // Triangle glyph at atlas (4, 4), size 12x25, with 1px empty top/bottom
        // padding rows and 23 ink rows (5..28 in atlas coordinates).
        for ink_row in 0..23u32 {
            let y = 5 + ink_row;
            let reach = if ink_row <= 11 {
                ink_row + 1
            } else {
                23 - ink_row
            };
            for x in 0..reach.min(12) {
                let idx = ((y * atlas_size + (4 + x)) * 4 + 3) as usize;
                texels[idx] = 255;
            }
        }
        // Upper 1/8 block glyph at atlas (32, 4), size 4x16 (rows 0..2 filled).
        for y in 4..6u32 {
            for x in 32..36u32 {
                let idx = ((y * atlas_size + x) * 4 + 3) as usize;
                texels[idx] = 255;
            }
        }
        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: atlas_size,
                height: atlas_size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        queue.write_texture(
            atlas_tex.as_image_copy(),
            &texels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(atlas_size * 4),
                rows_per_image: Some(atlas_size),
            },
            atlas_tex.size(),
        );
        let atlas_view = atlas_tex.create_view(&Default::default());
        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let atlas_size_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&[atlas_size as f32, atlas_size as f32]),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let atlas_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: atlas.bind_group_layout(),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&atlas_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: atlas_size_buf.as_entire_binding(),
                },
            ],
        });

        let mut fg = FgGeometry::default();
        // Left side (x=0..12): 23-row triangle fitted to a fractional 22.05px
        // row starting at y=0.2, clamped to ink rows [5, 28].
        push_fg_quad(
            &mut fg,
            0,
            AtlasQuad {
                positions: [[0.0, 0.2], [12.0, 0.2], [0.0, 22.25], [12.0, 22.25]],
                samples: [4.0, 5.0, 16.0, 28.0],
                bounds: [4.0, 5.0, 16.0, 28.0],
            },
            0xFFFF_FFFF,
            false,
            GlyphSampling::Linear,
        );
        // Right side (x=14..18): 16-row upper 1/8 block stretched to 17px
        // using nearest sampling.
        push_fg_quad(
            &mut fg,
            0,
            AtlasQuad {
                positions: [[14.0, 0.0], [18.0, 0.0], [14.0, 17.0], [18.0, 17.0]],
                samples: [32.0, 4.0, 36.0, 20.0],
                bounds: [32.0, 4.0, 36.0, 20.0],
            },
            0xFFFF_FFFF,
            false,
            GlyphSampling::Nearest,
        );

        let batch = &fg.batches[0];
        let instance_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&batch.quads),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: target_w,
                height: target_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&fg_pipeline);
            pass.set_bind_group(0, &screen, &[]);
            pass.set_bind_group(1, &atlas_bg, &[]);
            pass.set_vertex_buffer(0, instance_buf.slice(..));
            pass.draw(0..6, 0..batch.quads.len() as u32);
        }

        let rows = read_target_rows(&device, &queue, encoder, &target);
        // Clamped linear filtering prevents top/bottom empty padding bleed.
        assert_eq!(rows[0][0], [255, 255, 255, 255]);
        assert_eq!(rows[21][0], [255, 255, 255, 255]);
        // Triangle diagonal advances smoothly with no dropped-scanline notch.
        let row_sums: Vec<i32> = rows
            .iter()
            .map(|row| row[0..12].iter().map(|px| i32::from(px[3])).sum())
            .collect();
        for pair in row_sums[..10].windows(2) {
            let step = pair[1] - pair[0];
            assert!(
                (200..=320).contains(&step),
                "unexpected upper diagonal step {step} in {row_sums:?}"
            );
        }
        for pair in row_sums[11..].windows(2) {
            let step = pair[0] - pair[1];
            assert!(
                (200..=320).contains(&step),
                "unexpected lower diagonal step {step} in {row_sums:?}"
            );
        }
        // Nearest-sampled rectilinear block keeps a hard edge at row 2.
        for (y, row) in rows[..17].iter().enumerate() {
            let expected = if y < 2 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            };
            assert_eq!(&row[14..18], &[expected; 4], "block row {y}");
        }
    }
}
