//! GPU rendering for terminal snapshots using wgpu.

#[macro_use]
extern crate log;

mod renderer;

pub use renderer::AcquiredFrame;
pub use renderer::PreparedBackground;
pub use renderer::PreparedRenderer;
pub use renderer::PreparedSurface;
pub use renderer::PresentedFrame;
pub use renderer::PresentedScene;
pub use renderer::Renderer;
pub use renderer::SurfaceFactory;

/// Graphics backend compiled into `renderer-hw41` for the current target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompiledBackend {
    Metal,
    Dx12,
    Vulkan,
    OpenGl,
}

impl CompiledBackend {
    pub const fn current() -> Self {
        cfg_select! {
            target_os = "macos" => Self::Metal,
            windows => Self::Dx12,
            feature = "vulkan" => Self::Vulkan,
            _ => Self::OpenGl,
        }
    }

    pub(crate) const fn wgpu_backends(self) -> wgpu::Backends {
        match self {
            Self::Metal => wgpu::Backends::METAL,
            Self::Dx12 => wgpu::Backends::DX12,
            Self::Vulkan => wgpu::Backends::VULKAN,
            Self::OpenGl => wgpu::Backends::GL,
        }
    }
}

#[cfg(test)]
fn graphics_device() -> (wgpu::Device, wgpu::Queue) {
    pollster::block_on(async {
        let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        let backends = descriptor.backends;
        let instance = wgpu::Instance::new(descriptor);
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .await
            .expect("graphics adapter for the requested backend");
        let backend = adapter.get_info().backend;
        eprintln!("Graphics test adapter backend: {backend:?}");
        assert!(backends.contains(wgpu::Backends::from(backend)));
        adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
            .expect("graphics device")
    })
}

#[cfg(test)]
pub(crate) fn test_render_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test_render_target"),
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
    })
}

#[cfg(test)]
pub(crate) fn read_texture_rows(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    mut encoder: wgpu::CommandEncoder,
    texture: &wgpu::Texture,
) -> Vec<Vec<[u8; 4]>> {
    let width = texture.width();
    let height = texture.height();
    let bytes_per_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let output = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test_readback"),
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
    let slice = output.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("read rendered pixels");
    rx.recv()
        .expect("readback callback")
        .expect("map rendered pixels");
    let mapped = slice.get_mapped_range().unwrap();
    let stride = bytes_per_row as usize;
    let rows = (0..height as usize)
        .map(|row| {
            mapped[row * stride..row * stride + width as usize * 4]
                .as_chunks::<4>()
                .0
                .to_vec()
        })
        .collect();
    drop(mapped);
    output.unmap();
    rows
}

#[cfg(test)]
pub(crate) fn read_texture_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
) -> Vec<[u8; 4]> {
    let encoder = device.create_command_encoder(&Default::default());
    read_texture_rows(device, queue, encoder, texture)
        .into_iter()
        .flatten()
        .collect()
}
