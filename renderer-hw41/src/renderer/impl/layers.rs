use wgpu::TextureFormat;
use wgpu::util::DeviceExt;

use super::ImageVertex;
use super::geometry::LayerRect;

pub(super) struct TerminalLayer {
    sampler: wgpu::Sampler,
    pub(super) background: TerminalTexture,
    pub(super) ink: Option<TerminalTexture>,
    pub(super) vertex_buffer: wgpu::Buffer,
    pub(super) index_buffer: wgpu::Buffer,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: TextureFormat,
    // Keep the painted bounds while synchronized updates freeze rows.
    pub(super) cutouts: SurfaceCutouts,
    pub(super) surface_clear_color: wgpu::Color,
    pub(super) needs_full_repaint: bool,
}

#[derive(Default)]
pub(super) struct SurfaceCutouts {
    rows: Vec<Vec<LayerRect>>,
    // None means the GPU buffer no longer describes these rows.
    uploaded: Option<bool>,
}

impl SurfaceCutouts {
    pub(super) fn reset_rows(
        &mut self,
        count: usize,
        repaint: bool,
    ) {
        if repaint {
            self.rows.clear();
            self.uploaded = None;
        }
        if self.rows.len() != count {
            self.rows.resize_with(count, Vec::new);
            self.uploaded = None;
        }
    }

    pub(super) fn set_row(
        &mut self,
        row: usize,
        rects: Vec<LayerRect>,
    ) {
        if self.rows[row] != rects {
            self.rows[row] = rects;
            self.uploaded = None;
        }
    }

    #[cfg(test)]
    pub(super) fn row(
        &self,
        row: usize,
    ) -> &[LayerRect] {
        &self.rows[row]
    }

    /// An empty iterator clears a previous draw. None reuses it unchanged.
    pub(super) fn take_update(
        &mut self,
        enabled: bool,
    ) -> Option<impl Iterator<Item = &LayerRect>> {
        if self.uploaded.replace(enabled) == Some(enabled) {
            return None;
        }
        let rows = if enabled { self.rows.as_slice() } else { &[] };
        Some(rows.iter().flatten())
    }
}

#[test]
fn cutout_updates_follow_bounds_and_layer_visibility() {
    let mut cutouts = SurfaceCutouts::default();
    let mut rect = LayerRect {
        x: 0.0,
        y: 0.0,
        w: 3.0,
        h: 4.0,
    };
    cutouts.reset_rows(2, true);
    cutouts.set_row(1, vec![rect]);
    assert_eq!(cutouts.take_update(true).unwrap().count(), 1);
    cutouts.reset_rows(2, false);
    cutouts.set_row(1, vec![rect]);
    assert!(cutouts.take_update(true).is_none());
    rect.x = 5.0;
    cutouts.set_row(1, vec![rect]);
    assert_eq!(cutouts.take_update(true).unwrap().next().unwrap().x, 5.0);
    assert_eq!(cutouts.take_update(false).unwrap().count(), 0);
    assert!(cutouts.take_update(false).is_none());
    assert_eq!(cutouts.take_update(true).unwrap().count(), 1);
    cutouts.reset_rows(1, false);
    assert_eq!(cutouts.take_update(true).unwrap().count(), 0);
    cutouts.set_row(0, vec![rect]);
    assert_eq!(cutouts.take_update(true).unwrap().count(), 1);
    cutouts.reset_rows(1, true);
    assert_eq!(cutouts.take_update(true).unwrap().count(), 0);
}

pub(super) struct TerminalTexture {
    pub(super) view: wgpu::TextureView,
    pub(super) bind_group: wgpu::BindGroup,
}

fn terminal_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    format: TextureFormat,
    width: u32,
    height: u32,
) -> TerminalTexture {
    let texture = create_layer_texture(device, format, width, height, "terminal_layer");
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
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    TerminalTexture { view, bind_group }
}

impl TerminalLayer {
    pub(super) fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        format: TextureFormat,
        width: u32,
        height: u32,
    ) -> Self {
        let background = terminal_texture(device, layout, sampler, format, width, height);
        let (vertex_buffer, index_buffer) = create_terminal_layer_quad(device, width, height);

        Self {
            sampler: sampler.clone(),
            background,
            ink: None,
            vertex_buffer,
            index_buffer,
            width,
            height,
            format,
            cutouts: SurfaceCutouts::default(),
            surface_clear_color: wgpu::Color::TRANSPARENT,
            needs_full_repaint: true,
        }
    }

    /// A change requires repainting both backgrounds and ink from the rows.
    /// Keep their current layout while those rows are frozen.
    pub(super) fn update_ink(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        has_middle_images: bool,
        frozen: bool,
    ) -> bool {
        if frozen || self.ink.is_some() == has_middle_images {
            return false;
        }
        self.ink = has_middle_images.then(|| {
            terminal_texture(
                device,
                layout,
                &self.sampler,
                self.format,
                self.width,
                self.height,
            )
        });
        self.needs_full_repaint = true;
        true
    }

    /// Returns whether the terminal textures were replaced.
    pub(super) fn resize(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        width: u32,
        height: u32,
    ) -> bool {
        if self.width == width && self.height == height {
            return false;
        }
        // The next live frame decides whether the new surface needs ink.
        *self = Self::new(device, layout, &self.sampler, self.format, width, height);
        true
    }
}

#[test]
fn ink_texture_follows_live_middle_images_across_removal_tab_switch_and_resize() {
    use renderer41::TabId;
    use renderer41::frame_state::should_suspend_terminal_area;

    let (device, _) = crate::graphics_device();
    let atlas = crate::renderer::image_atlas::ImageAtlas::new(&device);
    let layout = atlas.bind_group_layout();
    let mut layer = TerminalLayer::new(
        &device,
        layout,
        &device.create_sampler(&Default::default()),
        TextureFormat::Rgba8Unorm,
        8,
        8,
    );
    let first = TabId(1);
    let second = TabId(2);

    assert!(layer.update_ink(&device, layout, true, false));
    assert!(layer.ink.is_some());
    layer.needs_full_repaint = false;
    assert!(!layer.update_ink(&device, layout, true, false));
    let frozen = should_suspend_terminal_area(first, Some(first), true, layer.needs_full_repaint);
    assert!(frozen);
    assert!(!layer.update_ink(&device, layout, false, frozen));
    assert!(layer.ink.is_some());
    assert!(!layer.needs_full_repaint);

    assert!(layer.update_ink(&device, layout, false, false));
    assert!(layer.ink.is_none());
    assert!(layer.needs_full_repaint);

    assert!(layer.update_ink(&device, layout, true, false));
    layer.needs_full_repaint = false;
    let frozen = should_suspend_terminal_area(second, Some(first), true, layer.needs_full_repaint);
    assert!(!frozen);
    assert!(layer.update_ink(&device, layout, false, frozen));
    assert!(layer.ink.is_none());

    assert!(layer.update_ink(&device, layout, true, false));
    layer.needs_full_repaint = false;
    assert!(layer.resize(&device, layout, 16, 12));
    assert!(layer.ink.is_none());
    assert!(layer.needs_full_repaint);
    assert!(layer.update_ink(&device, layout, true, false));
    assert!(layer.ink.is_some());
}

pub(super) fn create_layer_texture(
    device: &wgpu::Device,
    format: TextureFormat,
    width: u32,
    height: u32,
    label: &str,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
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
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [w, 0.0],
            uv: [1.0, 0.0],
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [0.0, h],
            uv: [0.0, 1.0],
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
        },
        ImageVertex {
            pos: [w, h],
            uv: [1.0, 1.0],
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
