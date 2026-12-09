use wgpu::TextureFormat;
use wgpu::util::DeviceExt;

use super::ImageVertex;
use super::geometry::LayerRect;

pub(super) const IMAGE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

pub(super) struct TerminalLayer {
    pub(super) background: TerminalTexture,
    pub(super) ink: Option<TerminalTexture>,
    pub(super) vertex_buffer: wgpu::Buffer,
    pub(super) index_buffer: wgpu::Buffer,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: TextureFormat,
    // Keep the painted bounds while synchronized updates freeze rows.
    pub(super) cell_background_rects: Vec<Vec<LayerRect>>,
    pub(super) surface_clear_color: wgpu::Color,
    pub(super) needs_full_repaint: bool,
}

pub(super) struct TerminalTexture {
    pub(super) view: wgpu::TextureView,
    pub(super) bind_group: wgpu::BindGroup,
}

fn terminal_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    format: TextureFormat,
    width: u32,
    height: u32,
) -> TerminalTexture {
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });
    let texture = create_terminal_layer_texture(device, format, width, height);
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("terminal_layer"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });
    TerminalTexture { view, bind_group }
}

impl TerminalLayer {
    pub(super) fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        format: TextureFormat,
        width: u32,
        height: u32,
    ) -> Self {
        let background = terminal_texture(device, layout, format, width, height);
        let (vertex_buffer, index_buffer) = create_terminal_layer_quad(device, width, height);

        Self {
            background,
            ink: None,
            vertex_buffer,
            index_buffer,
            width,
            height,
            format,
            cell_background_rects: Vec::new(),
            surface_clear_color: wgpu::Color::TRANSPARENT,
            needs_full_repaint: true,
        }
    }

    /// Keep text in a second texture only once a middle-layer image needs it.
    pub(super) fn separate_ink(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
    ) {
        self.ink = Some(terminal_texture(
            device,
            layout,
            self.format,
            self.width,
            self.height,
        ));
        self.needs_full_repaint = true;
    }

    pub(super) fn resize(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        width: u32,
        height: u32,
    ) {
        if self.width == width && self.height == height {
            return;
        }
        let has_separate_ink = self.ink.is_some();
        *self = Self::new(device, layout, self.format, width, height);
        if has_separate_ink {
            self.separate_ink(device, layout);
        }
    }
}

pub(super) struct ImageDepthLayer {
    pub(super) _texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl ImageDepthLayer {
    pub(super) fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("image_depth"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: IMAGE_DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            _texture: texture,
            view,
            width,
            height,
        }
    }

    pub(super) fn resize(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) {
        if self.width == width && self.height == height {
            return;
        }
        *self = Self::new(device, width, height);
    }
}

pub(super) fn create_terminal_layer_texture(
    device: &wgpu::Device,
    format: TextureFormat,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("terminal_layer"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

pub(super) fn create_terminal_layer_quad(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Buffer, wgpu::Buffer) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let vertices = [
        ImageVertex {
            pos: [0.0, 0.0],
            uv: [0.0, 0.0],
            z: 0.0,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [w, 0.0],
            uv: [1.0, 0.0],
            z: 0.0,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [0.0, h],
            uv: [0.0, 1.0],
            z: 0.0,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [w, h],
            uv: [1.0, 1.0],
            z: 0.0,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
    ];
    let indices = [0_u32, 1, 2, 2, 1, 3];
    let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("terminal_layer_quad_verts"),
        contents: bytemuck::cast_slice(&vertices),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("terminal_layer_quad_idx"),
        contents: bytemuck::cast_slice(&indices),
        usage: wgpu::BufferUsages::INDEX,
    });
    (vertex_buffer, index_buffer)
}
