//! Wallpaper-style background image painted behind terminal cells.
//!
//! Windows on one device share a texture and uploader per decoder generation.
//! Each window keeps its own playback cursor, visibility and cover geometry.
//!
//! The `Renderer` draws the background quad at the start of the bg pass,
//! before any cell quads. The cell loop then skips bg quads for cells
//! whose bg is the default colour, leaving the image visible through
//! those "holes" while explicitly-coloured SGR cells overpaint it.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::mpsc;

use atomic_refcell::AtomicRefCell;
use bytemuck::Pod;
use bytemuck::Zeroable;
use image41::background::BackgroundFrame;
use image41::background::BackgroundPlayback;
use image41::background::BackgroundSource;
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
    initial_frame: Option<(u64, Arc<BackgroundFrame>)>,
    upload_busy: bool,
    /// `background_opacity` config - RGB multiplier in `[0.0, 1.0]`.
    dim: f32,

    shared: Arc<SharedTexture>,
    bind_group: wgpu::BindGroup,

    vbuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,

    /// Last window size used to compute the fill UVs. UVs are recomputed
    /// when the window resizes (and on opacity / image swap).
    window_size: (u32, u32),
}

/// Only loads touch the registry. Drawing and uploading never lock it.
#[derive(Default)]
pub(crate) struct BackgroundTextures(Mutex<Vec<Weak<SharedTexture>>>);

struct SharedTexture {
    source: BackgroundSource,
    texture: wgpu::Texture,
    uploader: AtomicRefCell<Uploader>,
}

struct Uploader {
    upload: BackgroundUpload,
    last_uploaded: Option<u64>,
    #[cfg(test)]
    writes: usize,
}

impl BackgroundTextures {
    fn get_or_create(
        &self,
        device: &wgpu::Device,
        playback: &BackgroundPlayback,
        upload: BackgroundUpload,
    ) -> Arc<SharedTexture> {
        let mut entries = self.0.lock().expect("background texture registry");
        entries.retain(|entry| entry.strong_count() != 0);
        if let Some(shared) = entries
            .iter()
            .filter_map(Weak::upgrade)
            .find(|entry| playback.shares_source(&entry.source))
        {
            return shared;
        }
        let (width, height) = upload.size();
        let shared = Arc::new(SharedTexture {
            source: playback.source(),
            texture: create_texture(device, width, height),
            uploader: AtomicRefCell::new(Uploader {
                upload,
                last_uploaded: None,
                #[cfg(test)]
                writes: 0,
            }),
        });
        entries.push(Arc::downgrade(&shared));
        shared
    }
}

impl Uploader {
    fn ensure_uploaded(
        &mut self,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        sequence: u64,
        frame: &BackgroundFrame,
    ) -> Option<()> {
        // A loader or a newly visible window can still hold an older frame.
        if self.last_uploaded.is_some_and(|last| last >= sequence) {
            return Some(());
        }
        let pixels = self.upload.premultiplied_pixels(frame)?;
        upload_frame(queue, texture, pixels);
        #[cfg(test)]
        {
            self.writes += 1;
        }
        self.last_uploaded = Some(sequence);
        if frame.delay.is_none() {
            self.upload.release_scratch();
        }
        Some(())
    }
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
    playback: Option<BackgroundPlayback>,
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
            let playback = playback.map_or_else(
                || BackgroundPlayback::open_with_activity(&source, reload, false),
                Ok,
            );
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
        (layout, sampler): (&wgpu::BindGroupLayout, &wgpu::Sampler),
        textures: &BackgroundTextures,
        path: PathBuf,
        dim: f32,
        window_size: (u32, u32),
        mut playback: BackgroundPlayback,
        first: Arc<BackgroundFrame>,
    ) -> Option<Self> {
        let upload = BackgroundUpload::new(
            (first.width, first.height),
            device.limits().max_texture_dimension_2d,
        )?;
        if !upload.accepts_frame(&first) {
            warn!("Cannot prepare background {} for upload", path.display());
            return None;
        }
        let shared = textures.get_or_create(device, &playback, upload);
        let uploaded = if dim != 0.0
            && let Ok(mut uploader) = shared.uploader.try_borrow_mut()
        {
            if uploader
                .ensure_uploaded(queue, &shared.texture, playback.last_sequence(), &first)
                .is_none()
            {
                warn!("Cannot prepare background {} for upload", path.display());
                return None;
            }
            true
        } else {
            false
        };

        let view = shared
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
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
                    resource: wgpu::BindingResource::Sampler(sampler),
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
            initial_frame: (!uploaded).then_some((playback.last_sequence(), first)),
            upload_busy: !uploaded && dim != 0.0,
            playback,
            dim,
            shared,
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
        self.dim != 0.0 && self.initial_frame.is_none()
    }

    /// Update the dim multiplier. Cheap - just rewrites the vertex buffer
    /// (4 vertices x one float each); no GPU resource needs reallocating.
    pub(crate) fn set_dim(
        &mut self,
        queue: &wgpu::Queue,
        dim: f32,
    ) {
        let was_active = self.dim != 0.0;
        if (self.dim - dim).abs() < f32::EPSILON && was_active == (dim != 0.0) {
            return;
        }
        self.dim = dim;
        self.playback.set_active(dim != 0.0);
        if dim == 0.0 {
            return;
        }
        if !was_active {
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
        if self.dim == 0.0 {
            return;
        }
        let verts = fill_vertices(window_size, self.width, self.height, self.dim);
        queue.write_buffer(&self.vbuf, 0, bytemuck::cast_slice(&verts));
    }

    pub(crate) fn frame_advance(
        &mut self,
        queue: &wgpu::Queue,
    ) {
        if self.dim == 0.0 {
            return;
        }
        // Claim before advancing so contention leaves this window's deadline
        // due. Draws can sample whichever write precedes their submission on
        // the shared queue.
        let Ok(mut uploader) = self.shared.uploader.try_borrow_mut() else {
            self.upload_busy = true;
            return;
        };
        self.upload_busy = false;
        let current = self.playback.advance_numbered();
        if let Some((sequence, frame)) = current
            && uploader
                .ensure_uploaded(queue, &self.shared.texture, sequence, &frame)
                .is_some()
        {
            self.initial_frame = None;
            return;
        }
        if let Some((sequence, frame)) = &self.initial_frame {
            if uploader
                .ensure_uploaded(queue, &self.shared.texture, *sequence, frame)
                .is_some()
            {
                self.initial_frame = None;
            } else {
                warn!(
                    "Cannot prepare background {} for upload",
                    self.path.display()
                );
            }
        }
    }

    pub(crate) fn is_animated(&self) -> bool {
        self.next_frame_in().is_some()
    }

    pub(crate) fn next_frame_in(&self) -> Option<std::time::Duration> {
        // Avoid driving full redraws at maximum speed while another window
        // prepares a large frame. Unrelated redraws can still retry sooner.
        const RETRY: std::time::Duration = std::time::Duration::from_millis(8);
        if self.upload_busy && self.dim != 0.0 && self.initial_frame.is_some() {
            return Some(RETRY);
        }
        let wait = self.playback.next_frame_or_wake()?;
        if wait.is_zero() && self.upload_busy {
            return Some(RETRY);
        }
        Some(wait)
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
/// to `Background::from_loaded` whenever the image changes.
pub(crate) fn bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    super::filterable_texture_layout(device, "bg_image_bind_group_layout")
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

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn windows_share_uploads_until_reload_or_last_close() {
        let (device, queue) = crate::graphics_device();
        let textures = BackgroundTextures::default();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let load = |mut playback: BackgroundPlayback, dim| {
            let first = playback.first_frame().unwrap();
            Background::from_loaded(
                &device,
                &queue,
                (
                    &bind_group_layout(&device),
                    &device.create_sampler(&wgpu::SamplerDescriptor {
                        min_filter: wgpu::FilterMode::Linear,
                        mag_filter: wgpu::FilterMode::Linear,
                        ..Default::default()
                    }),
                ),
                &textures,
                path.clone(),
                dim,
                (4, 4),
                playback,
                first,
            )
            .unwrap()
        };
        let mut first = load(BackgroundPlayback::open(&path).unwrap(), 0.0);
        let mut second = load(BackgroundPlayback::open(&path).unwrap(), 0.0);
        assert!(Arc::ptr_eq(&first.shared, &second.shared));
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                first.set_dim(&queue, 1.0);
            });
            start.wait();
            second.set_dim(&queue, 0.5);
        });
        first.frame_advance(&queue);
        second.frame_advance(&queue);
        assert!(first.is_visible() && second.is_visible());
        assert_eq!(first.shared.uploader.borrow().writes, 1);

        let busy = first.shared.uploader.borrow_mut();
        let mut late = load(BackgroundPlayback::open(&path).unwrap(), 0.0);
        late.set_dim(&queue, 1.0);
        assert!(!late.is_visible());
        assert!(!late.next_frame_in().unwrap().is_zero());
        drop(busy);
        late.frame_advance(&queue);
        assert!(late.is_visible());
        assert_eq!(late.next_frame_in(), None);
        assert_eq!(first.shared.uploader.borrow().writes, 1);

        let replacement = load(BackgroundPlayback::reload(&path).unwrap(), 1.0);
        assert!(!Arc::ptr_eq(&first.shared, &replacement.shared));
        let old = Arc::downgrade(&first.shared);
        drop((first, late));
        second.resize(&queue, (8, 4));
        assert!(old.upgrade().is_some());
        drop(second);
        assert!(old.upgrade().is_none());
    }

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
    fn delayed_loader_cannot_overwrite_newer_animation_frame() {
        let (device, queue) = crate::graphics_device();
        let textures = BackgroundTextures::default();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, true, false).unwrap();
        let first = playback.first_frame().unwrap();
        let load = |playback| {
            Background::from_loaded(
                &device,
                &queue,
                (
                    &bind_group_layout(&device),
                    &device.create_sampler(&wgpu::SamplerDescriptor {
                        min_filter: wgpu::FilterMode::Linear,
                        mag_filter: wgpu::FilterMode::Linear,
                        ..Default::default()
                    }),
                ),
                &textures,
                path.clone(),
                1.0,
                (4, 4),
                playback,
                first.clone(),
            )
            .unwrap()
        };
        let mut window = load(playback.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while window.playback.last_sequence() == playback.last_sequence() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
            window.frame_advance(&queue);
        }
        let late = load(playback);
        let uploader = late.shared.uploader.borrow();
        assert_eq!(
            uploader.last_uploaded,
            Some(window.playback.last_sequence())
        );
        assert_eq!(uploader.writes, 2);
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
            (
                &bind_group_layout(&device),
                &device.create_sampler(&wgpu::SamplerDescriptor {
                    min_filter: wgpu::FilterMode::Linear,
                    mag_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }),
            ),
            &BackgroundTextures::default(),
            path,
            0.0,
            (4, 4),
            playback,
            first.clone(),
        )
        .unwrap();
        wallpaper.frame_advance(&queue);
        assert!(Arc::ptr_eq(
            &wallpaper.initial_frame.as_ref().unwrap().1,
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
