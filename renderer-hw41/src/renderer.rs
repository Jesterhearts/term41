mod background;
mod glyph_atlas;
mod image_atlas;
mod r#impl;
mod post_process;
mod shelf;

fn filterable_texture_layout(
    device: &wgpu::Device,
    label: &str,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    })
}

pub use r#impl::AcquiredFrame;
pub use r#impl::PreparedBackground;
pub use r#impl::PreparedRenderer;
pub use r#impl::PreparedSurface;
pub use r#impl::PresentedFrame;
pub use r#impl::PresentedScene;
pub use r#impl::Renderer;
pub use r#impl::SurfaceFactory;
