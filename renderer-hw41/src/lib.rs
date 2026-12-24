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
