//! Wallpaper-style background image painted behind terminal cells.
//!
//! Owns the GPU resources for one optional image: a single 2D texture, a
//! linear-clamped sampler, a 4-vertex full-window quad, and the bookkeeping
//! to swap the texture's pixels when an animated image advances frames.
//!
//! Backgrounds for the same source share a decoder and playback clock.
//! Each renderer uploads the current frame to its own texture when the
//! shared frame changes.
//!
//! The `Renderer` draws the background quad at the start of the bg pass,
//! before any cell quads. The cell loop then skips bg quads for cells
//! whose bg is the default colour, leaving the image visible through
//! those "holes" while explicitly-coloured SGR cells overpaint it.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;

use bytemuck::Pod;
use bytemuck::Zeroable;
use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use image41::background::BackgroundUpload;
use wgpu::util::DeviceExt;

/// One vertex of the background quad: position in pixels, UV into the
/// background texture (computed CPU-side for the chosen fit mode), and a
/// per-vertex copy of the RGB dim multiplier. The same `dim` value lands
/// on all four vertices so the shader can read it as a `flat` attribute
/// without needing a separate uniform buffer for a single float.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct BgImageVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub dim: f32,
}

pub(crate) struct Background {
    /// Path the image was loaded from. Compared against the new config on
    /// reload so we only re-decode when the path actually changes.
    path: PathBuf,
    width: u32,
    height: u32,
    playback: BackgroundPlayback,
    upload: BackgroundUpload,
    initial_frame: Option<Arc<BackgroundFrame>>,
    /// `background_opacity` config - RGB multiplier in `[0.0, 1.0]`.
    dim: f32,

    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,

    vbuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,

    /// Last window size used to compute the fill UVs. UVs are recomputed
    /// when the window resizes (and on opacity / image swap).
    window_size: (u32, u32),
}

pub(crate) struct BackgroundLoad {
    pub(crate) path: PathBuf,
    pub(crate) dim: f32,
    pub(crate) result: mpsc::Receiver<Option<(BackgroundPlayback, Arc<BackgroundFrame>)>>,
    canceled: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for BackgroundLoad {
    fn drop(&mut self) {
        self.canceled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) fn start_load(
    path: PathBuf,
    dim: f32,
    reload: bool,
) -> Option<BackgroundLoad> {
    let (sender, result) = mpsc::sync_channel(1);
    let source = path.clone();
    let render_thread = std::thread::current();
    let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_load = canceled.clone();
    std::thread::Builder::new()
        .name("background-loader".into())
        .spawn(move || {
            if cancel_load.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let playback = BackgroundPlayback::open_with_activity(&source, reload, false);
            let loaded = playback
                .inspect_err(|error| warn!("Cannot open background {}: {error}", source.display()))
                .ok()
                .and_then(|mut playback| {
                    let frame = playback.first_frame_until_canceled(&cancel_load)?;
                    Some((playback, frame))
                });
            let _ = sender.send(loaded);
            render_thread.unpark();
        })
        .ok()?;
    Some(BackgroundLoad {
        path,
        dim,
        result,
        canceled,
    })
}

impl Background {
    pub(crate) fn from_loaded(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        path: PathBuf,
        dim: f32,
        window_size: (u32, u32),
        mut playback: BackgroundPlayback,
        first: Arc<BackgroundFrame>,
    ) -> Option<Self> {
        let mut upload = BackgroundUpload::new(
            (first.width, first.height),
            device.limits().max_texture_dimension_2d,
        )?;
        let (width, height) = upload.size();
        if !upload.accepts_frame(&first) {
            warn!("Cannot prepare background {} for upload", path.display());
            return None;
        }
        let texture = create_texture(device, width, height);
        if dim != 0.0 {
            let Some(pixels) = upload.premultiplied_pixels(&first) else {
                warn!("Cannot prepare background {} for upload", path.display());
                return None;
            };
            upload_frame(queue, &texture, pixels);
            if first.delay.is_none() {
                upload.release_scratch();
            }
        }

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bg_image_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_image_bind_group"),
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

        let vertices = fill_vertices(window_size, first.width, first.height, dim);
        let vbuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("bg_image_verts"),
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        });
        let indices: [u32; 6] = [0, 1, 2, 2, 1, 3];
        let ibuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("bg_image_idx"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });

        playback.set_active(dim != 0.0);
        Some(Self {
            path,
            width: first.width,
            height: first.height,
            playback,
            upload,
            initial_frame: (dim == 0.0).then_some(first),
            dim,
            texture,
            bind_group,
            vbuf,
            ibuf,
            window_size,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.dim != 0.0
    }

    /// Update the dim multiplier. Cheap - just rewrites the vertex buffer
    /// (4 vertices x one float each); no GPU resource needs reallocating.
    pub(crate) fn set_dim(
        &mut self,
        queue: &wgpu::Queue,
        dim: f32,
    ) {
        let was_visible = self.is_visible();
        if (self.dim - dim).abs() < f32::EPSILON && was_visible == (dim != 0.0) {
            return;
        }
        self.dim = dim;
        self.playback.set_active(self.is_visible());
        if !self.is_visible() {
            return;
        }
        if !was_visible {
            self.frame_advance(queue);
        }
        let verts = fill_vertices(self.window_size, self.width, self.height, dim);
        queue.write_buffer(&self.vbuf, 0, bytemuck::cast_slice(&verts));
    }

    /// Recompute fill UVs for a new window size. No-op if the size is
    /// unchanged.
    pub(crate) fn resize(
        &mut self,
        queue: &wgpu::Queue,
        window_size: (u32, u32),
    ) {
        if window_size == self.window_size {
            return;
        }
        self.window_size = window_size;
        if !self.is_visible() {
            return;
        }
        let verts = fill_vertices(window_size, self.width, self.height, self.dim);
        queue.write_buffer(&self.vbuf, 0, bytemuck::cast_slice(&verts));
    }

    pub(crate) fn frame_advance(
        &mut self,
        queue: &wgpu::Queue,
    ) {
        if !self.is_visible() {
            return;
        }
        let current = self.playback.advance();
        for frame in current.iter().chain(self.initial_frame.iter()) {
            if let Some(pixels) = self.upload.premultiplied_pixels(frame) {
                upload_frame(queue, &self.texture, pixels);
                if frame.delay.is_none() {
                    self.upload.release_scratch();
                }
                self.initial_frame = None;
                break;
            }
        }
    }

    pub(crate) fn is_animated(&self) -> bool {
        self.next_frame_in().is_some()
    }

    pub(crate) fn next_frame_in(&self) -> Option<std::time::Duration> {
        self.playback.next_frame_in()
    }

    pub(crate) fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    pub(crate) fn vbuf(&self) -> &wgpu::Buffer {
        &self.vbuf
    }

    pub(crate) fn ibuf(&self) -> &wgpu::Buffer {
        &self.ibuf
    }
}

/// Bind group layout for the background pipeline: one texture + one
/// sampler. Carved out so `Renderer` can build the layout once and pass it
/// to `Background::load` whenever the image changes.
pub(crate) fn bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("bg_image_bind_group_layout"),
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

fn create_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bg_image_texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

fn upload_frame(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    pixels: &[u8],
) {
    let size = texture.size();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size.width * 4),
            rows_per_image: None,
        },
        size,
    );
}

/// Compute the four vertices of a full-window quad whose UVs sample the
/// image in "fill" mode: scaled so the smaller window-vs-image ratio
/// matches, with the larger axis cropped equally on both sides. This is
/// the wallpaper-style "cover" behaviour every photo viewer uses by
/// default.
fn fill_vertices(
    window: (u32, u32),
    img_w: u32,
    img_h: u32,
    dim: f32,
) -> [BgImageVertex; 4] {
    let (ww, wh) = (window.0.max(1) as f32, window.1.max(1) as f32);
    let [x, y, width, height] =
        renderer41::layout::wallpaper_cover_rect([ww, wh], [img_w as f32, img_h as f32]);
    let u_inset = -x / width;
    let v_inset = -y / height;
    let u0 = u_inset;
    let u1 = 1.0 - u_inset;
    let v0 = v_inset;
    let v1 = 1.0 - v_inset;

    [
        BgImageVertex {
            pos: [0.0, 0.0],
            uv: [u0, v0],
            dim,
        },
        BgImageVertex {
            pos: [ww, 0.0],
            uv: [u1, v0],
            dim,
        },
        BgImageVertex {
            pos: [0.0, wh],
            uv: [u0, v1],
            dim,
        },
        BgImageVertex {
            pos: [ww, wh],
            uv: [u1, v1],
            dim,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uvs(
        window: (u32, u32),
        img: (u32, u32),
    ) -> ([f32; 2], [f32; 2]) {
        let v = fill_vertices(window, img.0, img.1, 1.0);
        (v[0].uv, v[3].uv)
    }

    #[cfg(feature = "oxideav")]
    #[test]
    #[ignore = "requires a graphics adapter"]
    fn hidden_wallpaper_defers_upload_and_stops_requesting_frames() {
        let (device, queue) = crate::graphics_device();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let first = playback.first_frame().unwrap();
        let mut wallpaper = Background::from_loaded(
            &device,
            &queue,
            &bind_group_layout(&device),
            path,
            0.0,
            (4, 4),
            playback,
            first.clone(),
        )
        .unwrap();
        wallpaper.frame_advance(&queue);
        assert!(Arc::ptr_eq(
            wallpaper.initial_frame.as_ref().unwrap(),
            &first
        ));
        assert!(wallpaper.next_frame_in().is_none());
        wallpaper.set_dim(&queue, f32::EPSILON / 2.0);
        assert!(wallpaper.initial_frame.is_none());
        assert!(wallpaper.next_frame_in().is_some());
        wallpaper.set_dim(&queue, 0.0);
        assert!(wallpaper.next_frame_in().is_none());
    }

    #[test]
    fn matching_aspect_uses_full_image() {
        let (tl, br) = uvs((800, 400), (200, 100));
        assert!((tl[0] - 0.0).abs() < 1e-6);
        assert!((tl[1] - 0.0).abs() < 1e-6);
        assert!((br[0] - 1.0).abs() < 1e-6);
        assert!((br[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn wider_window_crops_image_height() {
        let (tl, br) = uvs((400, 100), (100, 100));
        assert!((tl[0] - 0.0).abs() < 1e-6);
        assert!((br[0] - 1.0).abs() < 1e-6);
        assert!((tl[1] - 0.375).abs() < 1e-6);
        assert!((br[1] - 0.625).abs() < 1e-6);
    }

    #[test]
    fn taller_window_crops_image_width() {
        let (tl, br) = uvs((100, 400), (100, 100));
        assert!((tl[1] - 0.0).abs() < 1e-6);
        assert!((br[1] - 1.0).abs() < 1e-6);
        assert!((tl[0] - 0.375).abs() < 1e-6);
        assert!((br[0] - 0.625).abs() < 1e-6);
    }

    #[test]
    fn fractional_cover_is_centered_in_both_axes() {
        for (axis, window, image) in [(0, (2, 3), (3, 2)), (1, (3, 2), (2, 3))] {
            let (tl, br) = uvs(window, image);
            assert!((tl[axis] - 5.0 / 18.0).abs() < 1e-6);
            assert!((br[axis] - 13.0 / 18.0).abs() < 1e-6);
            assert_eq!(tl[1 - axis], 0.0);
            assert_eq!(br[1 - axis], 1.0);
        }
    }
}
