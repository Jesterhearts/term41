use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use config41::PowerPreference;
use config41::VSync;
use font41::FontSystem;
use renderer41::DialogPresentation;
use renderer41::Overlays;
use renderer41::TabBarEntry;
use renderer41::compute_gutter_width;
use renderer41::frame_state::FrameChrome;
use renderer41::frame_state::TerminalFrame;
use renderer41::frame_state::TerminalFrameMode;
use renderer41::layout::ClipRect;
use renderer41::layout::FrameLayout;
use renderer41::layout::apply_terminal_layout_offsets;
use renderer41::layout::order_image_layers;
use renderer41::layout::row_hidden_by_sticky_prompt;
use renderer41::paint::gutter_fill_bg_for_col0;
use renderer41::paint::visible_row_cols;
use renderer41::row_cache::SnapshotRows;
use renderer41::text::collect_row_glyphs;
#[cfg(test)]
use terminal41::TermSnapshot;
use view41::ViewId;
#[cfg(feature = "vulkan")]
use wgpu::TextureFormat;
use winit::dpi::PhysicalSize;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

use crate::renderer::background;
use crate::renderer::background::Background;
use crate::renderer::glyph_atlas::AtlasMiss;
use crate::renderer::glyph_atlas::GlyphAtlas;
use crate::renderer::glyph_atlas::GlyphAtlasResources;
use crate::renderer::glyph_atlas::SceneGlyphs;
use crate::renderer::image_atlas::ImageAtlas;
use crate::renderer::image_atlas::ImageAtlasResources;
use crate::renderer::post_process::PostProcess;
use crate::renderer::post_process::PostProcessFrameInput;

mod acquisition;
mod chrome;
mod cursor;
mod frame;
mod geometry;
mod gutter;
mod images;
mod layers;
mod pipelines;
mod row_cache;
mod split;
mod uploads;
mod vertices;

#[cfg(test)]
mod tests;

use cursor::CursorRenderState;
#[cfg(test)]
use geometry::FgGeometry;
use geometry::RenderGeometry;
use geometry::RowGeometry;
use geometry::dirty_rect_clear_geometry;
use geometry::push_fg_quad;
use images::ImageGeometry;
use images::ImageQuad;
use images::clip_image_quad;
use layers::TerminalLayer;
use pipelines::RenderPipelines;
use pipelines::build_pipeline_for_format;
use row_cache::CachedRowKey;
use uploads::GeometryUpload;
use uploads::PageGeometryUpload;
use uploads::RendererUploads;
use uploads::upload_image_geometry;
use vertices::BgVertex;
use vertices::FgQuad;
use vertices::ImageVertex;
use vertices::pack_color;
use vertices::push_rect;

/// A submitted frame whose device and surface were healthy at presentation.
#[derive(Clone, Copy)]
pub struct PresentedFrame {
    pub ime_anchor: Option<renderer41::overlay::ImeAnchor>,
    pub surface_width: u32,
}

#[derive(Clone, Copy)]
pub struct PresentedScene {
    pub frame: PresentedFrame,
    pub tab_spark_animates: bool,
}

struct ComposedFrame {
    replay: Option<SceneGlyphs>,
    cursor_blinks: bool,
    source: wgpu::TextureView,
    overlays: Overlays,
    presentation: PresentedScene,
    dialog_text_complete: bool,
    geometry: renderer41::card::ConsentGeometry,
    gutter: f32,
}

pub struct Renderer {
    device: wgpu::Device,
    device_lost: Arc<DeviceFailure>,
    queue: wgpu::Queue,
    pipelines: Arc<RenderPipelines>,
    screen_size_buffer: wgpu::Buffer,
    screen_size_bind_group: wgpu::BindGroup,
    glyph_atlas: GlyphAtlas,
    image_atlas: ImageAtlas,
    gpu: Arc<SharedGpu>,
    gutter_enabled: bool,
    uploads: RendererUploads,
    presentation: PresentationState,
    wallpaper: WallpaperState,
    timers: FrameTimers,
    terminal: TerminalCache,
    post_process: PostProcess,
    geometry: RenderGeometry,
    image_geometry: [ImageGeometry; ImageLayer::COUNT],
    pane_caches: HashMap<view41::ViewId, split::PaneGpuState>,
    divider_geometry: geometry::BgGeometry,
    divider_upload: GeometryUpload,
}

struct PresentationState {
    surface_failed: bool,
    acquisition: acquisition::Acquisition,
    surface: Arc<wgpu::Surface<'static>>,
    window: Arc<Window>,
    awaiting_redraw: bool,
    resize_pending: bool,
    targets: Option<[wgpu::TextureView; 2]>,
    composed: Option<ComposedFrame>,
    reusable: Option<ComposedFrame>,
    surface_config: wgpu::SurfaceConfiguration,
    surface_view_format: wgpu::TextureFormat,
    surface_occluded: bool,
    #[cfg(windows)]
    clear_redirection_bitmap: bool,
}

struct WallpaperState {
    background: Option<Background>,
    background_load: Option<image41::background::BackgroundLoad>,
    bg_alpha: u8,
}

struct FrameTimers {
    app_started: Instant,
    bell_started: Option<Instant>,
    frame_retry_at: Option<Instant>,
    glyph_retries: u8,
    glyph_retry_snapshot: Option<(ViewId, u64)>,
    cursor_blink_deadline: Instant,
    text_blink_deadline: Option<Instant>,
}

struct TerminalCache {
    terminal_rows: SnapshotRows,
    terminal_block_y_offset_rows: u32,
    terminal_layer_frame: Option<(TerminalLayerKey, TerminalFrameMode)>,
    row_geometry_cache: Vec<Option<CachedRowKey>>,
    row_colors: Option<(renderer41::paint::RowColorInputs, u64)>,
    terminal_layer: TerminalLayer,
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum ImageLayer {
    Under,
    Middle,
    Over,
}

impl ImageLayer {
    const COUNT: usize = 3;
    const ORDER: [Self; Self::COUNT] = [Self::Under, Self::Middle, Self::Over];
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TerminalLayerKey {
    view_id: ViewId,
    generation: u64,
    blink_sampled_at: Instant,
    layout: row_cache::RowLayoutKey,
    raster: row_cache::RowRasterKey,
}

/// An offscreen target for the next call to [`Renderer::render_frame`].
pub struct AcquiredFrame(wgpu::TextureView);

fn surface_size_supported(
    device: &wgpu::Device,
    size: PhysicalSize<u32>,
) -> bool {
    let limit = device.limits().max_texture_dimension_2d;
    if size.width.max(size.height) > limit {
        warn!(
            "Window size {}x{} exceeds the GPU limit of {limit}",
            size.width, size.height
        );
        return false;
    }
    true
}

pub struct PreparedBackground<'a> {
    renderer: &'a mut Renderer,
    background: Background,
}

impl PreparedBackground<'_> {
    pub fn install(self) {
        self.renderer.wallpaper.background_load = None;
        self.renderer.install_background(Some(self.background));
    }
}

pub struct PreparedRenderer {
    gpu: Arc<SharedGpu>,
    screen_size_buffer: wgpu::Buffer,
    screen_size_bind_group: wgpu::BindGroup,
}

pub struct SurfaceFactory(wgpu::Instance);

pub struct PreparedSurface {
    surface: wgpu::Surface<'static>,
    window: Arc<Window>,
}

struct SharedGpu {
    screen_size_layout: wgpu::BindGroupLayout,
    bg_image_layout: wgpu::BindGroupLayout,
    image_atlas_layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,
    pipelines: Mutex<Vec<(wgpu::TextureFormat, Arc<RenderPipelines>)>>,
    glyph_atlas: Arc<GlyphAtlasResources>,
    background_textures: background::BackgroundTextures,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    failed: Arc<DeviceFailure>,
}

#[derive(Default)]
struct DeviceFailure {
    failed: AtomicBool,
    hosts: Mutex<Vec<Weak<OnceLock<Thread>>>>,
}

impl DeviceFailure {
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn notify(&self) -> bool {
        if self.failed.swap(true, Ordering::AcqRel) {
            return false;
        }
        for host in self.hosts.lock().expect("GPU host registry").drain(..) {
            if let Some(host) = host.upgrade()
                && let Some(thread) = host.get()
            {
                thread.unpark();
            }
        }
        true
    }

    fn subscribe(
        &self,
        host: &Arc<OnceLock<Thread>>,
    ) {
        let mut hosts = self.hosts.lock().expect("GPU host registry");
        if self.failed() {
            if let Some(thread) = host.get() {
                thread.unpark();
            }
        } else {
            hosts.retain(|host| host.strong_count() != 0);
            hosts.push(Arc::downgrade(host));
        }
    }
}

impl PreparedRenderer {
    /// Wake this render host when a callback reports an unusable device.
    pub fn subscribe_device_loss(
        &self,
        host: &Arc<OnceLock<Thread>>,
    ) {
        self.gpu.failed.subscribe(host);
    }

    pub fn surface_factory(&self) -> SurfaceFactory {
        SurfaceFactory(self.gpu.instance.clone())
    }
}

impl SurfaceFactory {
    pub fn create(
        self,
        window: Arc<Window>,
    ) -> Option<PreparedSurface> {
        tracing::debug_span!("create_surface").in_scope(|| {
            let surface = self
                .0
                .create_surface(window.clone())
                .inspect_err(|err| error!("gpu: cannot create a drawing surface: {err}"))
                .ok()?;
            Some(PreparedSurface { surface, window })
        })
    }
}

#[cfg(feature = "vulkan")]
fn pipeline_cache_path(
    adapter: &wgpu::AdapterInfo,
    format: TextureFormat,
) -> Option<PathBuf> {
    let format = match format {
        TextureFormat::Bgra8Unorm => "bgra8unorm",
        TextureFormat::Rgba8Unorm => "rgba8unorm",
        _ => return None,
    };

    let key = wgpu::util::pipeline_cache_key(adapter)?;
    dirs::cache_dir().map(|d| {
        d.join("term41")
            .join(format!("pipeline_cache_{key}_{format}.bin"))
    })
}

/// Load a pipeline cache from disk, falling back to an empty cache when the
/// file is missing or the data is rejected by the driver. The cache only has
/// an effect on backends that support it (Vulkan); on GL the driver ignores
/// the data and `get_data()` returns `None`.
#[cfg(feature = "vulkan")]
async fn load_pipeline_cache(
    device: &wgpu::Device,
    adapter: &wgpu::AdapterInfo,
    format: TextureFormat,
) -> Option<(wgpu::PipelineCache, PathBuf)> {
    if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return None;
    }
    let path = pipeline_cache_path(adapter, format)?;
    let data = std::fs::read(&path).ok();

    for data in [data.as_deref(), None] {
        let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);
        // SAFETY: Files in this adapter-specific namespace are written
        // only from PipelineCache::get_data, the source required by wgpu.
        let cache = unsafe {
            device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                label: Some("pipeline_cache"),
                data,
                fallback: true,
            })
        };
        if let Some(error) = errors.pop().await {
            warn!(
                "Ignoring rejected pipeline cache {}: {error}",
                path.display()
            );
        } else {
            return Some((cache, path));
        }
    }
    None
}

impl Renderer {
    pub fn prepare(
        display: OwnedDisplayHandle,
        power_preference: PowerPreference,
    ) -> Option<PreparedRenderer> {
        let gpu = shared_gpu(display, power_preference)?;
        let device = &gpu.device;

        let screen_size_usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        #[cfg(test)]
        let screen_size_usage = screen_size_usage | wgpu::BufferUsages::COPY_SRC;
        let screen_size_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("screen_size"),
            size: 16,
            usage: screen_size_usage,
            mapped_at_creation: false,
        });
        let screen_size_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen_size_bg"),
            layout: &gpu.screen_size_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: screen_size_buffer.as_entire_binding(),
            }],
        });

        Some(PreparedRenderer {
            gpu,
            screen_size_buffer,
            screen_size_bind_group,
        })
    }
}

fn shared_gpu(
    display: OwnedDisplayHandle,
    preference: PowerPreference,
) -> Option<Arc<SharedGpu>> {
    // The process has one window event loop and can request three adapter
    // preferences. Serialize initialization so two new windows reuse it.
    static DEVICES: std::sync::Mutex<Vec<(PowerPreference, Arc<SharedGpu>)>> =
        std::sync::Mutex::new(Vec::new());
    let mut devices = DEVICES.lock().expect("GPU initialization lock");
    devices.retain(|(_, gpu)| !gpu.failed.failed());
    if let Some((_, gpu)) = devices.iter().find(|(key, _)| *key == preference) {
        return Some(gpu.clone());
    }
    let gpu = Arc::new(pollster::block_on(open_gpu(display, preference))?);
    devices.push((preference, gpu.clone()));
    Some(gpu)
}

fn configure_instance_descriptor(desc: &mut wgpu::InstanceDescriptor) {
    desc.backends = cfg_select! {
        target_os = "macos" => wgpu::Backends::METAL,
        windows => wgpu::Backends::DX12,
        feature = "vulkan" => wgpu::Backends::VULKAN,
        _ => wgpu::Backends::GL,
    };
    #[cfg(windows)]
    {
        // HWND swapchains on DX12 only expose opaque alpha modes. Use
        // DirectComposition so translucent windows and OS backdrop blur receive
        // premultiplied alpha, while still honoring explicit env overrides.
        desc.backend_options.dx12.presentation_system =
            wgpu::Dx12SwapchainKind::DxgiFromVisual.with_env();
    }
}

/// Clear the HWND's GDI redirection bitmap to transparent black (`0x00000000`).
///
/// DirectComposition draws above the HWND's existing redirection bitmap rather
/// than replacing it. Clearing after the first translucent GPU frame presents
/// removes pixels left behind by the software startup presenter so translucent
/// GPU frames do not composite over a frozen startup image, while keeping the
/// startup image intact if GPU initialization falls back to software.
#[cfg(windows)]
fn clear_window_redirection_bitmap(
    window: &Window,
    min_width: u32,
    min_height: u32,
) -> bool {
    use std::ptr;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::BLACKNESS;
    use windows_sys::Win32::Graphics::Gdi::BitBlt;
    use windows_sys::Win32::Graphics::Gdi::GetDC;
    use windows_sys::Win32::Graphics::Gdi::ReleaseDC;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;

    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return false;
    };
    let hwnd = win32.hwnd.get() as HWND;
    // SAFETY: `window` keeps `hwnd` alive for the duration of the call, and
    // `GetDC`/`BitBlt`/`ReleaseDC` operate only on its client redirection
    // bitmap.
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let (client_w, client_h) = if GetClientRect(hwnd, &mut rect) != 0 {
            (
                rect.right.saturating_sub(rect.left).max(0),
                rect.bottom.saturating_sub(rect.top).max(0),
            )
        } else {
            (0, 0)
        };
        let width = client_w.max(i32::try_from(min_width).unwrap_or(i32::MAX));
        let height = client_h.max(i32::try_from(min_height).unwrap_or(i32::MAX));
        if width <= 0 || height <= 0 {
            return false;
        }
        let hdc = GetDC(hwnd);
        if hdc.is_null() {
            return false;
        }
        let cleared = BitBlt(hdc, 0, 0, width, height, ptr::null_mut(), 0, 0, BLACKNESS) != 0;
        ReleaseDC(hwnd, hdc);
        cleared
    }
}

async fn open_gpu(
    display: OwnedDisplayHandle,
    power_preference: PowerPreference,
) -> Option<SharedGpu> {
    let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display));
    configure_instance_descriptor(&mut desc);
    let backend = desc.backends;
    if !wgpu::Instance::enabled_backend_features().contains(backend) {
        error!("gpu: {backend:?} backend is not compiled in");
        return None;
    }
    let instance = tracing::debug_span!("create_instance").in_scope(|| wgpu::Instance::new(desc));

    let adapter = {
        let _s = tracing::debug_span!("request_adapter").entered();
        instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: None,
                power_preference: match power_preference {
                    PowerPreference::Auto => wgpu::PowerPreference::None,
                    PowerPreference::LowPower => wgpu::PowerPreference::LowPower,
                    PowerPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
                },
                ..Default::default()
            })
            .await
            .inspect_err(|err| error!("gpu: no usable graphics adapter: {err}"))
            .ok()?
    };

    let (device, queue) = {
        let _s = tracing::debug_span!("request_device").entered();

        let descriptor = wgpu::DeviceDescriptor {
            required_features: adapter.features() & wgpu::Features::PIPELINE_CACHE,
            ..Default::default()
        };

        adapter
            .request_device(&descriptor)
            .await
            .inspect_err(|err| error!("gpu: adapter refused a device: {err}"))
            .ok()?
    };
    let device_lost = Arc::new(DeviceFailure::default());
    let failed = device_lost.clone();
    device.on_uncaptured_error(Arc::new(move |error| {
        if failed.notify() {
            error!("GPU rendering error: {error}");
        }
    }));

    let failed = device_lost.clone();
    device.set_device_lost_callback(move |reason, message| {
        if reason != wgpu::DeviceLostReason::Destroyed && failed.notify() {
            error!("GPU device lost: {message}");
        }
    });
    let sampler = |filter| {
        device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: filter,
            min_filter: filter,
            ..Default::default()
        })
    };
    let screen_size_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("screen_size_layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: NonZeroU64::new(16),
            },
            count: None,
        }],
    });
    Some(SharedGpu {
        screen_size_layout,
        bg_image_layout: background::bind_group_layout(&device),
        image_atlas_layout: super::filterable_texture_layout(&device, "image_atlas_layout"),
        nearest_sampler: sampler(wgpu::FilterMode::Nearest),
        linear_sampler: sampler(wgpu::FilterMode::Linear),
        pipelines: Mutex::default(),
        glyph_atlas: Arc::new(GlyphAtlasResources::new(&device)),
        background_textures: Default::default(),
        instance,
        adapter,
        device,
        queue,
        failed: device_lost,
    })
}

fn pipelines_for_format(
    gpu: &SharedGpu,
    format: wgpu::TextureFormat,
    glyph_atlas: &GlyphAtlas,
) -> Arc<RenderPipelines> {
    let mut pipelines = gpu.pipelines.lock().expect("GPU pipeline cache lock");
    if let Some((_, cached)) = pipelines.iter().find(|(key, _)| *key == format) {
        return cached.clone();
    }
    let pipeline_cache = cfg_select! {
        feature = "vulkan" => pollster::block_on(load_pipeline_cache(
            &gpu.device,
            &gpu.adapter.get_info(),
            format,
        )),
        _ => None,
    };
    let built = Arc::new(build_pipeline_for_format(
        format,
        &gpu.device,
        pipeline_cache,
        &gpu.screen_size_layout,
        &gpu.bg_image_layout,
        glyph_atlas.bind_group_layout(),
        &gpu.image_atlas_layout,
    ));
    pipelines.push((format, built.clone()));
    built
}

impl Renderer {
    /// Use the same application start time as the software presenter to
    /// keep blink and animation phases consistent after the handoff.
    pub fn from_prepared(
        prepared: PreparedRenderer,
        PreparedSurface { surface, window }: PreparedSurface,
        size: PhysicalSize<u32>,
        opacity: f32,
        gutter_enabled: bool,
        vsync: VSync,
        app_started: Instant,
    ) -> Option<Self> {
        let PreparedRenderer {
            gpu,
            screen_size_buffer,
            screen_size_bind_group,
        } = prepared;
        let device = gpu.device.clone();
        let device_lost = gpu.failed.clone();
        let queue = gpu.queue.clone();
        let adapter = &gpu.adapter;

        if device_lost.failed() || !surface_size_supported(&device, size) {
            return None;
        }

        let surface_caps = surface.get_capabilities(adapter);
        if surface_caps.formats.is_empty() || surface_caps.alpha_modes.is_empty() {
            error!("gpu: selected adapter cannot present to this window");
            return None;
        }
        let preferred_formats = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
        ];
        let surface_format = preferred_formats
            .iter()
            .find(|f| surface_caps.formats.contains(f))
            .copied()
            .unwrap_or(surface_caps.formats[0]);
        let surface_view_format = surface_format.remove_srgb_suffix();
        if surface_view_format != surface_format
            && !adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS)
        {
            warn!("GPU surface does not support a non-sRGB view");
            return None;
        }

        let (alpha_mode, effective_opacity) =
            surface_alpha_config(&surface_caps.alpha_modes, opacity);
        if opacity < effective_opacity {
            warn!(
                "Window transparency is unavailable on this graphics surface; using opaque colors"
            );
        }

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: match vsync {
                VSync::Auto => wgpu::PresentMode::AutoVsync,
                VSync::Fast
                    if surface_caps
                        .present_modes
                        .contains(&wgpu::PresentMode::Mailbox) =>
                {
                    wgpu::PresentMode::Mailbox
                }
                VSync::Fast => wgpu::PresentMode::AutoNoVsync,
                VSync::On => wgpu::PresentMode::AutoVsync,
                VSync::Off => wgpu::PresentMode::AutoNoVsync,
            },
            alpha_mode,
            view_formats: (surface_view_format != surface_format)
                .then_some(surface_view_format)
                .into_iter()
                .collect(),
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_config);

        let glyph_atlas = GlyphAtlas::from_resources(gpu.glyph_atlas.clone());
        let image_atlas = ImageAtlas::from_resources(ImageAtlasResources {
            bind_group_layout: gpu.image_atlas_layout.clone(),
            sampler: gpu.linear_sampler.clone(),
        });
        let pipelines = pipelines_for_format(&gpu, surface_view_format, &glyph_atlas);
        let terminal_layer = TerminalLayer::new(
            &device,
            image_atlas.bind_group_layout(),
            &gpu.nearest_sampler,
            surface_view_format,
            surface_config.width,
            surface_config.height,
        );
        let surface = Arc::new(surface);
        let acquisition = acquisition::Acquisition::new(surface.clone())
            .inspect_err(|err| error!("gpu: cannot start surface acquisition: {err}"))
            .ok()?;
        let post_process = PostProcess::new(
            &device,
            surface_view_format,
            gpu.image_atlas_layout.clone(),
            gpu.nearest_sampler.clone(),
            gpu.linear_sampler.clone(),
            app_started,
        );
        let renderer = Self {
            device_lost,
            device,
            queue,
            pipelines,
            screen_size_buffer,
            screen_size_bind_group,
            glyph_atlas,
            image_atlas,
            gpu,
            gutter_enabled,
            uploads: RendererUploads::default(),
            presentation: PresentationState {
                surface_failed: false,
                acquisition,
                surface,
                window,
                awaiting_redraw: false,
                resize_pending: false,
                targets: None,
                composed: None,
                reusable: None,
                surface_config,
                surface_view_format,
                surface_occluded: false,
                #[cfg(windows)]
                clear_redirection_bitmap: alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied,
            },
            wallpaper: WallpaperState {
                background: None,
                background_load: None,
                bg_alpha: (effective_opacity * 255.0) as u8,
            },
            timers: FrameTimers {
                app_started,
                bell_started: None,
                frame_retry_at: None,
                glyph_retries: 0,
                glyph_retry_snapshot: None,
                cursor_blink_deadline: app_started,
                text_blink_deadline: None,
            },
            terminal: TerminalCache {
                terminal_rows: SnapshotRows::default(),
                terminal_block_y_offset_rows: 0,
                terminal_layer_frame: None,
                row_geometry_cache: Vec::new(),
                row_colors: None,
                terminal_layer,
            },
            post_process,
            geometry: RenderGeometry::default(),
            image_geometry: Default::default(),
            pane_caches: HashMap::new(),
            divider_geometry: geometry::BgGeometry::default(),
            divider_upload: GeometryUpload::default(),
        };
        renderer.update_screen_size();

        Some(renderer)
    }

    pub fn resize(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        self.presentation.reusable = None;
        if size.width == 0 || size.height == 0 {
            return;
        }
        if !surface_size_supported(&self.device, size) {
            self.presentation.surface_failed = true;
            return;
        }
        if (
            self.presentation.surface_config.width,
            self.presentation.surface_config.height,
        ) != (size.width, size.height)
        {
            self.presentation.targets = None;
            self.post_process.invalidate_targets();
        }
        self.presentation.surface_config.width = size.width;
        self.presentation.surface_config.height = size.height;
        // wgpu forbids configuring while a swapchain image is alive.
        self.presentation.resize_pending = self.presentation.acquisition.pending();
        if !self.presentation.resize_pending {
            self.presentation
                .surface
                .configure(&self.device, &self.presentation.surface_config);
        }
        self.update_screen_size();
        if self.terminal.terminal_layer.resize(
            &self.device,
            self.image_atlas.bind_group_layout(),
            size.width,
            size.height,
        ) {
            // A fresh texture needs fresh row geometry. When the texture stays,
            // frozen rows still need their cached glyph retries.
            self.terminal.row_geometry_cache.clear();
        }
        if let Some(background) = self.wallpaper.background.as_mut() {
            background.resize(&self.queue, (size.width, size.height));
        }
    }

    pub fn set_shaders(
        &mut self,
        sources: &[config41::ShaderSource],
    ) -> Vec<String> {
        self.presentation.reusable = None;
        self.post_process.set_shaders(&self.device, sources)
    }

    pub fn has_animated_shaders(&self) -> bool {
        self.post_process.has_animated_shaders()
    }

    pub fn terminal_layer_needs_repaint(&self) -> bool {
        self.terminal.terminal_layer.needs_full_repaint
    }

    /// Configure whether the shell-integration gutter is drawn. Returns
    /// `true` when the setting actually changed, so the host can decide
    /// whether to push a resize through the grid/pty (changing gutter
    /// visibility shifts how many cells fit in the window).
    pub fn set_gutter_enabled(
        &mut self,
        enabled: bool,
    ) -> bool {
        if self.gutter_enabled == enabled {
            return false;
        }
        self.gutter_enabled = enabled;
        self.presentation.reusable = None;
        true
    }

    /// Set the background image and opacity. Reuse the current playback
    /// when only the opacity changes.
    /// Logs and proceeds without a background on load failure.
    pub fn set_background(
        &mut self,
        path: Option<&std::path::Path>,
        opacity: f32,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        self.set_background_dim(opacity);
        if let Some(pending) = self
            .wallpaper
            .background_load
            .as_mut()
            .filter(|pending| Some(pending.path.as_path()) == path)
        {
            pending.opacity = opacity;
            return;
        }
        if let (Some(path), Some(bg)) = (path, self.wallpaper.background.as_ref())
            && bg.path() == path
        {
            self.wallpaper.background_load = None;
            return;
        }
        self.load_background(path, opacity, false);
    }

    /// Keep the software wallpaper visible until the shared decoder is ready.
    pub fn set_startup_background(
        &mut self,
        path: std::path::PathBuf,
        opacity: f32,
        mut playback: image41::background::BackgroundPlayback,
        preview: Option<Arc<image41::background::BackgroundFrame>>,
    ) {
        let dim = opacity.clamp(0.0, 1.0);
        playback.set_active(dim != 0.0);
        let current = playback.advance();
        let pending = current.is_none();
        let background = current.or(preview).and_then(|frame| {
            // A preview can be smaller than the decoded video. Keep its
            // texture out of the registry shared by live playback.
            let preview_textures = background::BackgroundTextures::default();
            Background::from_loaded(
                &self.device,
                &self.queue,
                (&self.gpu.bg_image_layout, &self.gpu.linear_sampler),
                if pending {
                    &preview_textures
                } else {
                    &self.gpu.background_textures
                },
                path.clone(),
                dim,
                (
                    self.presentation.surface_config.width,
                    self.presentation.surface_config.height,
                ),
                playback.clone(),
                frame,
            )
        });
        self.install_background(background);
        // A cached frame is not evidence that decoding succeeded. Keep the
        // normal completion path for failures and changes in frame dimensions.
        self.wallpaper.background_load = if pending {
            Some(image41::background::BackgroundLoad::new(
                path,
                dim,
                false,
                Some(playback),
            ))
        } else {
            None
        };
    }

    /// Reload the background after replacing the file at the same path.
    pub fn replace_background(
        &mut self,
        path: Option<&std::path::Path>,
        opacity: f32,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        self.set_background_dim(opacity);
        self.load_background(path, opacity, true);
    }

    fn set_background_dim(
        &mut self,
        opacity: f32,
    ) {
        let had_wallpaper = self.has_wallpaper();
        if let Some(bg) = self.wallpaper.background.as_mut() {
            bg.set_dim(&self.queue, opacity);
        }
        self.invalidate_on_wallpaper_visibility_change(had_wallpaper);
    }

    /// Prepare GPU resources before the caller commits a pasted wallpaper.
    pub fn prepare_background(
        &mut self,
        path: PathBuf,
        opacity: f32,
        playback: image41::background::BackgroundPlayback,
        first: Arc<image41::background::BackgroundFrame>,
    ) -> std::io::Result<PreparedBackground<'_>> {
        let background = Background::from_loaded(
            &self.device,
            &self.queue,
            (&self.gpu.bg_image_layout, &self.gpu.linear_sampler),
            &self.gpu.background_textures,
            path,
            opacity.clamp(0.0, 1.0),
            (
                self.presentation.surface_config.width,
                self.presentation.surface_config.height,
            ),
            playback,
            first,
        )
        .ok_or_else(|| std::io::Error::other("could not prepare wallpaper pixels for upload"))?;
        Ok(PreparedBackground {
            renderer: self,
            background,
        })
    }

    fn load_background(
        &mut self,
        path: Option<&std::path::Path>,
        opacity: f32,
        reload: bool,
    ) {
        self.wallpaper.background_load = path.map(|path| {
            image41::background::BackgroundLoad::new(
                path.to_path_buf(),
                opacity.clamp(0.0, 1.0),
                reload,
                None,
            )
        });
        if self.wallpaper.background_load.is_none() {
            self.install_background(None);
        }
    }

    fn install_background(
        &mut self,
        background: Option<Background>,
    ) {
        let had_wallpaper = self.has_wallpaper();
        self.wallpaper.background = background;
        self.invalidate_on_wallpaper_visibility_change(had_wallpaper);
    }

    fn has_wallpaper(&self) -> bool {
        self.wallpaper
            .background
            .as_ref()
            .is_some_and(Background::is_visible)
    }

    fn invalidate_on_wallpaper_visibility_change(
        &mut self,
        had_wallpaper: bool,
    ) {
        if had_wallpaper != self.has_wallpaper() {
            row_cache::invalidate_terminal_layer(&mut self.terminal);
            for pane in self.pane_caches.values_mut() {
                pane.invalidate_layer();
            }
        }
    }

    /// Advance the background's animation clock. No-op for static images
    /// or when no background is loaded. Returns `true` when the background
    /// is animated (caller should keep the render loop ticking instead of
    /// blocking on input idleness).
    pub fn advance_background_frame(&mut self) -> bool {
        if let Some(result) = self
            .wallpaper
            .background_load
            .as_mut()
            .and_then(image41::background::BackgroundLoad::poll)
        {
            let pending = self
                .wallpaper
                .background_load
                .take()
                .expect("polled background load");
            let background = result
                .inspect_err(|error| {
                    warn!("Cannot load background {}: {error}", pending.path.display());
                })
                .ok()
                .and_then(|loaded| {
                    Background::from_loaded(
                        &self.device,
                        &self.queue,
                        (&self.gpu.bg_image_layout, &self.gpu.linear_sampler),
                        &self.gpu.background_textures,
                        pending.path.clone(),
                        pending.opacity,
                        (
                            self.presentation.surface_config.width,
                            self.presentation.surface_config.height,
                        ),
                        loaded.playback,
                        loaded.first,
                    )
                });
            self.install_background(background);
        }
        let Some(bg) = self.wallpaper.background.as_mut() else {
            return false;
        };
        let had_wallpaper = bg.is_visible();
        bg.frame_advance(&self.queue);
        let animated = bg.is_animated();
        self.invalidate_on_wallpaper_visibility_change(had_wallpaper);
        animated
    }

    pub fn has_animated_background(&self) -> bool {
        self.wallpaper
            .background
            .as_ref()
            .is_some_and(Background::is_animated)
    }

    pub fn background_frame_wait(&self) -> Option<Duration> {
        self.wallpaper
            .background
            .as_ref()
            .and_then(Background::next_frame_in)
            .into_iter()
            .chain(
                self.wallpaper
                    .background_load
                    .as_ref()
                    .and_then(image41::background::BackgroundLoad::retry_wait),
            )
            .min()
    }

    pub fn visual_bell_needs_frame(&self) -> bool {
        self.timers.bell_started.is_some()
    }

    pub fn frame_retry_wait(&self) -> Option<Duration> {
        // Notice a release even if other work consumed the thread's wake.
        if self.lost_device_or_surface() || self.glyph_atlas.capacity_ready() {
            return Some(Duration::ZERO);
        }
        self.timers
            .frame_retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    /// Returns true once per presentation. The host must then request and
    /// wait for a RedrawRequested event before drawing the next frame.
    pub fn take_frame_wait(&mut self) -> bool {
        std::mem::take(&mut self.presentation.awaiting_redraw)
    }

    pub fn surface_occluded(&self) -> bool {
        self.presentation.surface_occluded
    }

    pub fn cursor_blink_wait(&self) -> Duration {
        self.timers
            .cursor_blink_deadline
            .saturating_duration_since(Instant::now())
    }

    pub fn text_blink_wait(&self) -> Option<Duration> {
        self.timers
            .text_blink_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Width reserved for the gutter at the given cell width, in pixels.
    /// Returns `0` when disabled so callers can add it unconditionally.
    /// Scaled to `cell_width / 3` (min 4px) so the gutter stays
    /// proportional across font-size changes without ever collapsing to
    /// a hairline that wouldn't fit a visible dot.
    pub fn gutter_width_px(
        &self,
        cell_width: u32,
    ) -> u32 {
        if !self.gutter_enabled {
            return 0;
        }
        compute_gutter_width(cell_width)
    }

    fn update_screen_size(&self) {
        self.queue.write_buffer(
            &self.screen_size_buffer,
            0,
            bytemuck::cast_slice(&[
                self.presentation.surface_config.width as f32,
                self.presentation.surface_config.height as f32,
                0.0,
                0.0,
            ]),
        );
    }

    /// Start one acquisition and rotate offscreen targets without waiting for
    /// vsync. The queue orders each blit before the next reuse of its source.
    pub fn acquire_frame(&mut self) -> Option<AcquiredFrame> {
        self.presentation.reusable = None;
        self.presentation.composed = None;
        if self.lost_device_or_surface() {
            return None;
        }
        let _acquire = tracing::trace_span!(target: "term41_render", "acquire_frame").entered();
        self.glyph_atlas.cancel_capacity_wait();
        self.timers.frame_retry_at = None;
        self.presentation.acquisition.request();
        // Some backends time out instead of reporting an occluded window.
        // Probe the surface before resuming animation in either case.
        if self.presentation.surface_occluded && !self.presentation.resize_pending {
            match self.presentation.acquisition.probe()? {
                Ok(()) => {}
                Err(status) => {
                    self.handle_surface_failure(status);
                    return None;
                }
            }
        }
        self.presentation.surface_occluded = false;
        let targets = self.presentation.targets.get_or_insert_with(|| {
            std::array::from_fn(|_| {
                layers::create_layer_texture(
                    &self.device,
                    self.presentation.surface_view_format,
                    self.presentation.surface_config.width,
                    self.presentation.surface_config.height,
                    "offscreen frame",
                )
                .create_view(&Default::default())
            })
        });
        targets.swap(0, 1);
        Some(AcquiredFrame(targets[0].clone()))
    }

    fn present_if_ready(
        &mut self,
        source: &wgpu::TextureView,
    ) -> bool {
        let Some(texture) = self.presentation.acquisition.poll() else {
            return false;
        };
        if std::mem::take(&mut self.presentation.resize_pending)
            && !matches!(
                texture,
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Validation
            )
        {
            // Vulkan can retain a discarded image until its swapchain is
            // replaced. Reconfigure immediately, before another acquisition.
            drop(texture);
            self.presentation
                .surface
                .configure(&self.device, &self.presentation.surface_config);
            self.timers.frame_retry_at = Some(Instant::now());
            return false;
        }
        self.finish_acquisition(texture, source)
    }

    fn finish_acquisition(
        &mut self,
        texture: wgpu::CurrentSurfaceTexture,
        source: &wgpu::TextureView,
    ) -> bool {
        let frame = match texture {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            status => {
                self.handle_surface_failure(status);
                return false;
            }
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.presentation.surface_view_format),
            ..Default::default()
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.pipelines
            .blitter
            .copy(&self.device, &mut encoder, source, &view);
        let submitted = self.queue.submit([encoder.finish()]).is_some();
        drop(view);
        // Let winit pace the next redraw. A failed or deferred acquisition
        // has no buffer to commit, so it must not arm a frame callback.
        self.presentation.window.pre_present_notify();
        tracing::trace_span!(target: "term41_render", "present")
            .in_scope(|| self.queue.present(frame));
        self.presentation.awaiting_redraw = true;
        self.presentation.surface_failed |= !submitted;
        let ok = !self.lost_device_or_surface();
        #[cfg(windows)]
        if ok
            && self.presentation.clear_redirection_bitmap
            && clear_window_redirection_bitmap(
                &self.presentation.window,
                self.presentation.surface_config.width,
                self.presentation.surface_config.height,
            )
        {
            self.presentation.clear_redirection_bitmap = false;
        }
        ok
    }

    fn handle_surface_failure(
        &mut self,
        texture: wgpu::CurrentSurfaceTexture,
    ) {
        match texture {
            failure @ (wgpu::CurrentSurfaceTexture::Lost
            | wgpu::CurrentSurfaceTexture::Validation) => {
                error!("surface error: {failure:?}");
                self.presentation.surface_failed = true;
                std::thread::current().unpark();
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Timeout => {
                self.presentation.surface_occluded =
                    matches!(texture, wgpu::CurrentSurfaceTexture::Timeout);
                if matches!(texture, wgpu::CurrentSurfaceTexture::Outdated) {
                    self.presentation
                        .surface
                        .configure(&self.device, &self.presentation.surface_config);
                }
                self.timers.frame_retry_at = Some(Instant::now() + Duration::from_millis(16));
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                self.presentation.surface_occluded = true;
            }
            _ => unreachable!("successful acquisition passed to failure handler"),
        };
        // An expired blink deadline would otherwise retry without parking.
        let retry_at = Instant::now() + renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
        self.timers.cursor_blink_deadline = self.timers.cursor_blink_deadline.max(retry_at);
        self.timers.text_blink_deadline = self
            .timers
            .text_blink_deadline
            .map(|deadline| deadline.max(retry_at));
    }

    pub fn lost_device_or_surface(&self) -> bool {
        self.presentation.surface_failed || self.device_lost.failed()
    }

    /// Submit a scene and present it when a surface image is ready.
    /// A frozen scene can still need a fresh layer after a resize or tab
    /// switch.
    pub fn render_frame(
        &mut self,
        acquired: AcquiredFrame,
        font_system: &mut FontSystem,
        terminal: TerminalFrame<'_>,
        chrome: FrameChrome<'_>,
        overlays: Overlays,
    ) -> Option<PresentedScene> {
        let now = Instant::now();
        self.presentation.reusable = None;
        self.pane_caches.clear();
        let prepare = tracing::trace_span!(target: "term41_render", "prepare_geometry").entered();
        let resolved = overlays.resolve();
        let TerminalFrame {
            view_id,
            snapshot: snap,
            images: visible_images,
            selection,
            hovered_link,
            ..
        } = terminal;
        let mut layout = frame::frame_layout(self, font_system, chrome.tabs, snap);
        let block_y_offset_rows = apply_terminal_layout_offsets(&mut layout, snap);
        let layer_key = TerminalLayerKey {
            view_id,
            generation: snap.generation,
            blink_sampled_at: terminal.blink_sampled_at,
            layout: row_cache::RowLayoutKey::from(&layout),
            raster: row_cache::RowRasterKey::from(&*font_system),
        };
        // Submission updates the layer before presentation. Compare against
        // the rows it actually contains, even after discarding a composition.
        let reuse_terminal_layer = terminal.mode
            == (TerminalFrameMode::Frozen {
                refresh_rows: false,
            })
            && !self.terminal.terminal_layer.needs_full_repaint
            && self
                .terminal
                .terminal_layer_frame
                .is_some_and(|(previous, _)| previous == layer_key)
            && !self.terminal.terminal_rows.selection_changed(selection)
            && !self
                .terminal
                .terminal_rows
                .hovered_link_changed(hovered_link);
        if reuse_terminal_layer {
            row_cache::apply_terminal_snapshot_status_row(&mut self.terminal, snap);
        } else {
            if terminal.mode.is_frozen()
                || self
                    .terminal
                    .terminal_layer_frame
                    .is_some_and(|(previous, mode)| {
                        mode.is_frozen() || previous.layout != layer_key.layout
                    })
            {
                self.invalidate_terminal_rows();
            }
            row_cache::apply_terminal_snapshot_rows(
                &mut self.terminal,
                view_id,
                snap,
                block_y_offset_rows,
                selection,
                hovered_link,
            );
        }
        let snapshot = (view_id, snap.generation);
        if self.timers.glyph_retry_snapshot.replace(snapshot) != Some(snapshot) {
            self.timers.glyph_retries = 0;
        }
        self.glyph_atlas.begin_frame(snap.drcs_generation);
        if self.timers.glyph_retries >= MAX_GLYPH_RETRIES {
            self.glyph_atlas.watch_capacity();
        }
        let image_clip = layout.terminal_image_clip(
            snap,
            self.presentation.surface_config.width as f32,
            self.presentation.surface_config.height as f32,
        );
        let mut ordered_images: Vec<_> = visible_images.iter().collect();
        let images = order_image_layers(&mut ordered_images, &layout);
        let mut deep_image_rects = Vec::new();
        let has_wallpaper = self.has_wallpaper();
        frame::fill_image_geometry(
            &self.device,
            &self.queue,
            &mut self.image_atlas,
            view_id,
            images.behind_background,
            &layout,
            image_clip,
            (!has_wallpaper).then_some(&mut deep_image_rects),
            &mut self.image_geometry[ImageLayer::Under as usize],
        );
        let deep_image_coverage = renderer41::paint::ImageCoverage::new(deep_image_rects);
        frame::fill_image_geometry(
            &self.device,
            &self.queue,
            &mut self.image_atlas,
            view_id,
            images.between_background_and_text,
            &layout,
            image_clip,
            None,
            &mut self.image_geometry[ImageLayer::Middle as usize],
        );
        if self.terminal.terminal_layer.update_ink(
            &self.device,
            self.image_atlas.bind_group_layout(),
            !self.image_geometry[ImageLayer::Middle as usize]
                .batches
                .is_empty(),
            reuse_terminal_layer,
        ) {
            self.terminal
                .row_geometry_cache
                .iter_mut()
                .for_each(|row| *row = None);
        }
        frame::fill_image_geometry(
            &self.device,
            &self.queue,
            &mut self.image_atlas,
            view_id,
            images.above_text,
            &layout,
            image_clip,
            None,
            &mut self.image_geometry[ImageLayer::Over as usize],
        );
        let replay_chrome_free = chrome.gutter_popup.is_none()
            && chrome.tab_menu.is_none()
            && chrome.command_editor.is_none();
        let focused = chrome.focused;
        let cursor_shape = chrome.command_editor.map(|editor| {
            renderer41::layout::command_cursor_shape(snap.cursor_style.shape, Some(editor))
        });
        let frame::FrameGeometry {
            ime_anchor,
            dialog_text_complete,
            tab_spark_animates,
            consent_geometry,
            gutter,
        } = frame::build_render_geometry(
            self,
            font_system,
            &terminal,
            now,
            chrome,
            &resolved,
            &layout,
            &deep_image_coverage,
            reuse_terminal_layer,
        );
        self.post_process.prepare_frame(
            &self.device,
            &self.queue,
            PostProcessFrameInput {
                surface_width: self.presentation.surface_config.width,
                surface_height: self.presentation.surface_config.height,
                tab_bar_height: layout.tab_bar_h,
                opacity: f32::from(self.wallpaper.bg_alpha) / 255.0,
                focused,
                now,
                snap,
                layout: &layout,
                cursor_shape,
            },
        );
        drop(prepare);
        let submitted = frame::submit_render_passes(self, &acquired.0);
        self.presentation.surface_failed |= !submitted;
        // Image tiles may expire on submission. Dialogs and transient UI
        // also have independent presentation and interaction lifetimes.
        let has_live_animation =
            (self.has_wallpaper() && self.has_animated_background()) || self.has_animated_shaders();
        let replay = (has_live_animation
            && !self.uploads.terminal.fg.is_drawable()
            && visible_images.is_empty()
            && !reuse_terminal_layer
            && !terminal.mode.is_frozen()
            && overlays.dialog.is_none()
            && overlays.toast.is_none()
            && overlays.preedit.is_none()
            && replay_chrome_free
            && !tab_spark_animates
            && !self.glyph_atlas.capacity_missed()
            && !self.visual_bell_needs_frame())
        .then(|| self.glyph_atlas.scene_glyphs());
        self.image_atlas.end_frame();
        self.glyph_atlas.end_frame();
        if !submitted {
            self.invalidate_terminal_rows();
            return None;
        }
        self.terminal.terminal_layer_frame = Some((layer_key, terminal.mode));
        self.presentation.composed = Some(ComposedFrame {
            replay,
            cursor_blinks: renderer41::frame_state::terminal_cursor_blinks(snap),
            source: acquired.0,
            overlays,
            presentation: PresentedScene {
                frame: PresentedFrame {
                    ime_anchor,
                    surface_width: self.presentation.surface_config.width,
                },
                tab_spark_animates,
            },
            geometry: consent_geometry,
            gutter,
            dialog_text_complete,
        });
        self.present_pending_scene()
    }

    /// Recompose the last presented scene when the host has no new input
    /// or terminal work. Return None to request normal scene preparation.
    /// A submitted frame can still await asynchronous surface acquisition.
    pub fn render_wallpaper(&mut self) -> Option<Duration> {
        let scene = self.presentation.reusable.as_ref()?;
        let background_due = self.background_frame_wait() == Some(Duration::ZERO);
        let shader_due = self.has_animated_shaders();
        if self.loading_background()
            || self.surface_occluded()
            || self.frame_retry_wait().is_some()
            || self.terminal_layer_needs_repaint()
            || self.visual_bell_needs_frame()
            || (scene.cursor_blinks && self.cursor_blink_wait().is_zero())
            || self.text_blink_wait() == Some(Duration::ZERO)
            || (!background_due && !shader_due)
        {
            return None;
        }
        let mut scene = self.presentation.reusable.take()?;
        if !self.glyph_atlas.pin_scene(scene.replay.as_ref()?) {
            return None;
        }
        let Some(acquired) = self.acquire_frame() else {
            self.glyph_atlas.end_frame();
            return Some(Duration::ZERO);
        };
        let start =
            tracing::enabled!(target: "term41_pacing", tracing::Level::TRACE).then(Instant::now);
        if background_due {
            self.advance_background_frame();
        }
        if shader_due {
            self.post_process.advance_time(&self.queue, Instant::now());
        }
        let elapsed = start.map_or(Duration::ZERO, |at| at.elapsed());
        scene.source = acquired.0;
        let submitted = frame::submit_scene(self, &scene.source, false);
        self.glyph_atlas.end_frame();
        if submitted {
            self.presentation.composed = Some(scene);
            self.present_pending_scene();
        } else {
            self.presentation.surface_failed = true;
        }
        Some(elapsed)
    }

    /// A completed acquisition can be consumed without rebuilding the scene.
    pub fn presentation_ready(&self) -> bool {
        self.presentation.acquisition.ready()
    }

    pub fn surface_width(&self) -> u32 {
        self.presentation.surface_config.width
    }

    pub fn surface_height(&self) -> u32 {
        self.presentation.surface_config.height
    }

    pub fn has_pending_frame(&self) -> bool {
        self.presentation.composed.is_some()
    }

    pub fn pending_tab_spark_animates(&self) -> bool {
        self.presentation
            .composed
            .as_ref()
            .is_some_and(|frame| frame.presentation.tab_spark_animates)
    }

    /// Drop the pending composition without canceling the in-flight surface
    /// request. Its terminal rows have already been painted into the layer.
    pub fn discard_pending_frame(&mut self) {
        self.presentation.composed = None;
    }

    pub fn loading_background(&self) -> bool {
        self.wallpaper.background_load.is_some()
    }

    pub fn present_pending_scene(&mut self) -> Option<PresentedScene> {
        let composed = self.presentation.composed.take()?;
        if !self.present_if_ready(&composed.source) {
            if self.presentation.acquisition.pending() {
                self.presentation.composed = Some(composed);
            }
            return None;
        }
        // The consent delay starts when the composed prompt is presented.
        let now = Instant::now();
        composed.overlays.resolve().record_dialog_presentation(
            if composed.dialog_text_complete {
                DialogPresentation::Complete
            } else {
                DialogPresentation::Incomplete
            },
            composed.geometry,
            composed.gutter,
            now,
        );
        let capacity_missed = self.glyph_atlas.capacity_missed();
        self.timers.frame_retry_at =
            glyph_retry_deadline(&mut self.timers.glyph_retries, capacity_missed, now);
        if capacity_missed && self.timers.frame_retry_at.is_none() {
            self.glyph_atlas.notify_on_capacity();
        }
        let presented = composed.presentation;
        if composed.replay.is_some() {
            self.presentation.reusable = Some(composed);
        }
        Some(presented)
    }

    /// Rebuild this window's layer. Raster keys already include DPI-dependent
    /// metrics.
    pub fn reset_glyph_atlas(&mut self) {
        row_cache::invalidate_terminal_layer(&mut self.terminal);
        for pane in self.pane_caches.values_mut() {
            pane.invalidate_layer();
        }
    }

    pub fn invalidate_terminal_rows(&mut self) {
        self.presentation.reusable = None;
        self.terminal.terminal_layer_frame = None;
        self.terminal.terminal_rows.invalidate();
        for pane in self.pane_caches.values_mut() {
            pane.invalidate_rows();
        }
    }

    /// Trigger a visual bell flash. Idempotent within the flash window:
    /// re-arming mid-flash restarts the fade-out from full alpha, which
    /// is the desired behaviour for back-to-back bells (the user sees
    /// each one rather than a single blended pulse).
    pub fn notify_bell(&mut self) {
        self.timers.bell_started = Some(Instant::now());
    }
}

const MAX_GLYPH_RETRIES: u8 = 3;

fn glyph_retry_deadline(
    retries: &mut u8,
    capacity_missed: bool,
    now: Instant,
) -> Option<Instant> {
    // Releasing this frame's pins can give the next frame a better allocation
    // order. A new snapshot or a completed row restarts the budget. Without
    // progress, let other windows wake us when they release their pins.
    if !capacity_missed {
        *retries = 0;
        return None;
    }
    if *retries >= MAX_GLYPH_RETRIES {
        return None;
    }
    *retries += 1;
    Some(now + Duration::from_millis(16))
}

fn surface_alpha_config(
    modes: &[wgpu::CompositeAlphaMode],
    opacity: f32,
) -> (wgpu::CompositeAlphaMode, f32) {
    use wgpu::CompositeAlphaMode::Opaque;
    use wgpu::CompositeAlphaMode::PreMultiplied;

    if opacity < 1.0 && modes.contains(&PreMultiplied) {
        (PreMultiplied, opacity)
    } else {
        let mode = if modes.contains(&Opaque) {
            Opaque
        } else {
            modes[0]
        };
        (mode, 1.0)
    }
}
