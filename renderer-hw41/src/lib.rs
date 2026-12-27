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
