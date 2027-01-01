//! Image atlas: lazily-created 2048^2 texture pages.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Weak;

use atomic_refcell::AtomicRefCell;
use image41::DecodedImage;
use image41::Frame;
use image41::resample::premultiplied_rgba;
use image41::resample::resample_rows;
use lru::LruCache;
use renderer41::image::AxisPlan;
use renderer41::image::AxisSampling;
use renderer41::image::ImageSourceId;
use view41::ViewId;

use crate::renderer::shelf::Allocation;
use crate::renderer::shelf::ShelfPacker;

pub const IMAGE_ATLAS_SIZE: u32 = 2048;
const MAX_ATLAS_PAGES: usize = 12;
const CACHE_CAPACITY: usize = 256;
// Each submission can hold one page of staging data (at most 16 MiB).
const MAX_OVERFLOW_SUBMISSIONS: usize = 4;

/// Image ids are terminal-local, but the atlas is shared by all tabs.
/// Keep each component intact: kitty virtual placements use full-width ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ImageKey {
    tab_id: ViewId,
    image_id: ImageSourceId,
    frame_allocation: usize,
    frame_index: usize,
    source_width: u32,
    source: [u32; 4],
    axes: [AxisSampling; 2],
    tile_origin: [u32; 2],
}

impl ImageKey {
    fn new(
        (tab_id, image_id): (ViewId, ImageSourceId),
        pixels: &ImagePixels<'_>,
        region: &TileRegion,
    ) -> Self {
        Self {
            tab_id,
            image_id,
            frame_allocation: Arc::as_ptr(&pixels.image.frames).cast::<Frame>().addr(),
            frame_index: pixels.frame_index,
            source_width: pixels.image.width,
            source: pixels.source,
            axes: pixels.sampling(),
            tile_origin: [region.src_x, region.src_y],
        }
    }
}

#[derive(Clone, Copy)]
pub struct ImageTile {
    pub page_index: usize,
    pub alloc: Allocation,
}

struct CachedTile {
    tile: ImageTile,
    // Keep the address reserved without keeping the decoded pixel buffers
    // alive.
    _frames: Weak<[Frame]>,
}

impl CachedTile {
    fn new(
        tile: ImageTile,
        pixels: &ImagePixels<'_>,
    ) -> Self {
        Self {
            tile,
            _frames: Arc::downgrade(&pixels.image.frames),
        }
    }
}

pub(super) struct ImagePixels<'a> {
    image: &'a DecodedImage,
    frame_index: usize,
    source: [u32; 4],
    pub axes: [AxisPlan; 2],
}

impl<'a> ImagePixels<'a> {
    pub fn new(
        image: &'a DecodedImage,
        frame_index: usize,
        [src_x, src_y, width, height]: [u32; 4],
        [origin_x, origin_y, display_width, display_height]: [f32; 4],
    ) -> Option<Self> {
        let frame = image.frames.get(frame_index)?;
        let row_bytes = image.width.checked_mul(4)? as usize;
        let frame_bytes = row_bytes.checked_mul(image.height as usize)?;
        if frame.pixels.len() != frame_bytes
            || width == 0
            || height == 0
            || src_x.checked_add(width)? > image.width
            || src_y.checked_add(height)? > image.height
        {
            return None;
        }
        let x = AxisPlan::new(width, origin_x, display_width)?;
        let y = AxisPlan::new(height, origin_y, display_height)?;
        Some(Self {
            image,
            frame_index,
            source: [src_x, src_y, width, height],
            axes: [x, y],
        })
    }

    pub fn sampling(&self) -> [AxisSampling; 2] {
        [self.axes[0].sampling, self.axes[1].sampling]
    }

    pub fn sampled_size(&self) -> [u32; 2] {
        [
            self.axes[0].sampling.texels(),
            self.axes[1].sampling.texels(),
        ]
    }

    pub fn regions(&self) -> impl Iterator<Item = TileRegion> + use<> {
        let [width, height] = self.sampled_size();
        tile_regions(width, height, packed_tile_side(width, height))
    }

    fn pixel_data(&self) -> &[u8] {
        &self.image.frames[self.frame_index].pixels
    }
}

struct OverflowTile {
    image: DecodedImage,
    frame_index: usize,
    source: [u32; 4],
    axes: [AxisSampling; 2],
    region: TileRegion,
}

struct ImageAtlasPage {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    packer: ShelfPacker,
}

pub struct ImageAtlas {
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pages: Vec<ImageAtlasPage>,
    page_limit: usize,
    cache: LruCache<ImageKey, CachedTile>,
    frame_pins: HashSet<ImageKey>,
    frame_tiles: HashMap<ImageKey, CachedTile>,
    overflow_page: Option<ImageAtlasPage>,
    overflow_tiles: Vec<OverflowTile>,
    overflow_submissions: AtomicRefCell<VecDeque<wgpu::SubmissionIndex>>,
}

pub(super) struct ImageAtlasResources {
    pub(super) bind_group_layout: wgpu::BindGroupLayout,
    pub(super) sampler: wgpu::Sampler,
}

#[cfg(test)]
impl ImageAtlasResources {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let bind_group_layout = super::filterable_texture_layout(device, "image_atlas_layout");

        Self {
            bind_group_layout,
            sampler,
        }
    }
}

impl ImageAtlas {
    #[cfg(test)]
    pub fn new(device: &wgpu::Device) -> Self {
        Self::from_resources(ImageAtlasResources::new(device))
    }

    pub(super) fn from_resources(resources: ImageAtlasResources) -> Self {
        Self {
            bind_group_layout: resources.bind_group_layout,
            sampler: resources.sampler,
            pages: Vec::new(),
            page_limit: MAX_ATLAS_PAGES,
            cache: LruCache::new(NonZeroUsize::new(CACHE_CAPACITY).unwrap()),
            frame_pins: HashSet::new(),
            frame_tiles: HashMap::new(),
            overflow_page: None,
            overflow_tiles: Vec::new(),
            overflow_submissions: AtomicRefCell::new(VecDeque::with_capacity(
                MAX_OVERFLOW_SUBMISSIONS,
            )),
        }
    }

    #[cfg(test)]
    pub fn set_page_limit(
        &mut self,
        limit: usize,
    ) {
        self.page_limit = limit;
    }

    pub fn end_frame(&mut self) {
        self.frame_pins.clear();
        for (_, CachedTile { tile, .. }) in self.frame_tiles.drain() {
            if let Some(page) = self.pages.get_mut(tile.page_index) {
                page.packer.free(&tile.alloc);
            }
        }
        self.overflow_tiles.clear();
    }

    pub fn bind_group(
        &self,
        page_index: usize,
    ) -> Option<&wgpu::BindGroup> {
        self.pages.get(page_index).map(|page| &page.bind_group)
    }

    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.bind_group_layout
    }

    pub fn is_overflow(page_index: usize) -> bool {
        page_index >= MAX_ATLAS_PAGES
    }

    pub fn wait_for_overflow_capacity(
        &self,
        device: &wgpu::Device,
    ) -> Result<(), wgpu::PollError> {
        // Keep the limit across frames, including when the last frame did not
        // finish presenting. Waiting for the oldest upload leaves newer draws
        // queued.
        let mut submissions = self.overflow_submissions.borrow_mut();
        if submissions.len() == MAX_OVERFLOW_SUBMISSIONS {
            device.poll(wgpu::PollType::Wait {
                submission_index: submissions.front().cloned(),
                timeout: None,
            })?;
            submissions.pop_front();
        }
        Ok(())
    }

    pub fn record_overflow_submission(
        &self,
        submission: wgpu::SubmissionIndex,
    ) {
        let mut submissions = self.overflow_submissions.borrow_mut();
        debug_assert!(submissions.len() < MAX_OVERFLOW_SUBMISSIONS);
        submissions.push_back(submission);
    }

    pub fn encode_overflow_upload(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        page_index: usize,
    ) -> Option<&wgpu::BindGroup> {
        let page = self.overflow_page.as_ref()?;
        let tile = self
            .overflow_tiles
            .get(page_index.checked_sub(MAX_ATLAS_PAGES)?)?;
        let rgba = tile_rgba(
            &tile.region,
            &tile.image.frames[tile.frame_index].pixels,
            tile.image.width,
            tile.source,
            tile.axes,
        );
        let width = tile.region.upload_width();
        let height = tile.region.upload_height();
        let row_bytes = width * 4;
        let padded_row_bytes = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        // MAP_WRITE makes the upload buffer directly mappable so unmap does
        // not enqueue a separate wgpu staging upload ahead of this encoder.
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("inline_image_overflow_staging"),
            size: u64::from(padded_row_bytes) * u64::from(height),
            usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: true,
        });
        {
            let mut mapped = staging.slice(..).get_mapped_range_mut().ok()?;
            for (row, src) in rgba.chunks_exact(row_bytes as usize).enumerate() {
                let start = row * padded_row_bytes as usize;
                mapped.slice(start..start + src.len()).copy_from_slice(src);
            }
        }
        staging.unmap();
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row_bytes),
                    rows_per_image: None,
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: &page.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Some(&page.bind_group)
    }

    pub fn ensure_tile(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: (ViewId, ImageSourceId),
        pixels: &ImagePixels<'_>,
        region: &TileRegion,
    ) -> ImageTile {
        let key = ImageKey::new(source, pixels, region);
        if let Some(cached) = self.cache.get(&key) {
            self.frame_pins.insert(key);
            return cached.tile;
        }
        if let Some(cached) = self.frame_tiles.get(&key) {
            return cached.tile;
        }

        let tile = loop {
            if let Some(tile) = allocate_tile(self, device, region) {
                break tile;
            }
            if !evict_one_unpinned(&mut self.cache, &mut self.pages, &self.frame_pins) {
                let page_index = MAX_ATLAS_PAGES + self.overflow_tiles.len();
                self.overflow_page.get_or_insert_with(|| {
                    create_page(
                        device,
                        &self.bind_group_layout,
                        &self.sampler,
                        MAX_ATLAS_PAGES,
                    )
                });
                self.overflow_tiles.push(OverflowTile {
                    image: pixels.image.clone(),
                    frame_index: pixels.frame_index,
                    source: pixels.source,
                    axes: pixels.sampling(),
                    region: *region,
                });
                let tile = ImageTile {
                    page_index,
                    alloc: overflow_allocation(region),
                };
                self.frame_tiles.insert(key, CachedTile::new(tile, pixels));
                return tile;
            }
        };
        upload_tile(
            queue,
            &self.pages[tile.page_index].texture,
            tile.alloc,
            region,
            pixels,
        );

        let cached = CachedTile::new(tile, pixels);
        if self.cache.len() >= self.cache.cap().get()
            && !evict_one_unpinned(&mut self.cache, &mut self.pages, &self.frame_pins)
        {
            self.frame_tiles.insert(key, cached);
        } else {
            debug_assert!(self.cache.len() < self.cache.cap().get());
            self.cache.put(key, cached);
            self.frame_pins.insert(key);
        }
        tile
    }
}

fn overflow_allocation(region: &TileRegion) -> Allocation {
    Allocation {
        x: 0,
        y: 0,
        width: region.upload_width(),
        height: region.upload_height(),
    }
}

fn packed_tile_side(
    width: u32,
    height: u32,
) -> u32 {
    let half_page = IMAGE_ATLAS_SIZE / 2;
    let largest = width.max(height);
    // When both dimensions exceed half a page by a little, a single
    // rectangle leaves unusable strips on two sides. Quarter-page tiles
    // from different images can share a shelf, including their edge padding.
    if width.min(height) > half_page && largest <= half_page + half_page / 8 {
        half_page
    } else {
        IMAGE_ATLAS_SIZE
    }
}

fn allocate_tile(
    atlas: &mut ImageAtlas,
    device: &wgpu::Device,
    region: &TileRegion,
) -> Option<ImageTile> {
    if let Some(tile) = allocate_in_existing_pages(atlas, region) {
        return Some(tile);
    }
    if atlas.pages.len() >= atlas.page_limit {
        return None;
    }

    let page_index = atlas.pages.len();
    atlas.pages.push(create_page(
        device,
        &atlas.bind_group_layout,
        &atlas.sampler,
        page_index,
    ));
    atlas.pages[page_index]
        .packer
        .allocate(region.upload_width(), region.upload_height())
        .map(|alloc| ImageTile { page_index, alloc })
}

fn allocate_in_existing_pages(
    atlas: &mut ImageAtlas,
    region: &TileRegion,
) -> Option<ImageTile> {
    for (page_index, page) in atlas.pages.iter_mut().enumerate() {
        if let Some(alloc) = page
            .packer
            .allocate(region.upload_width(), region.upload_height())
        {
            return Some(ImageTile { page_index, alloc });
        }
    }
    None
}

fn create_page(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    page_index: usize,
) -> ImageAtlasPage {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("image_atlas_page"),
        size: wgpu::Extent3d {
            width: IMAGE_ATLAS_SIZE,
            height: IMAGE_ATLAS_SIZE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });

    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("image_atlas_page_bg"),
        layout: bind_group_layout,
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

    tracing::debug!(page_index, "created image atlas page");

    ImageAtlasPage {
        texture,
        bind_group,
        packer: ShelfPacker::new(IMAGE_ATLAS_SIZE),
    }
}

#[cfg(test)]
fn atlas_key(
    tab_id: ViewId,
    image_id: u64,
    frame_index: usize,
) -> ImageKey {
    ImageKey {
        tab_id,
        image_id: ImageSourceId::Inline(image_id),
        frame_allocation: 0,
        frame_index,
        source_width: 1,
        source: [0, 0, 1, 1],
        axes: [AxisSampling::Source { len: 1 }; 2],
        tile_origin: [0, 0],
    }
}

/// A sub-rectangle of a source image that fits within one atlas tile.
#[derive(Clone, Copy)]
pub(super) struct TileRegion {
    pub src_x: u32,
    pub src_y: u32,
    pub width: u32,
    pub height: u32,
    pub padding: [u32; 4],
}

impl TileRegion {
    fn upload_width(&self) -> u32 {
        self.width + self.padding[0] + self.padding[2]
    }

    fn upload_height(&self) -> u32 {
        self.height + self.padding[1] + self.padding[3]
    }
}

fn tile_span(
    start: u32,
    length: u32,
    max: u32,
) -> (u32, u32, u32) {
    let before = u32::from(start > 0);
    let remaining = length - start;
    let after = u32::from(remaining > max - before);
    (remaining.min(max - before - after), before, after)
}

fn tile_regions(
    image_width: u32,
    image_height: u32,
    max: u32,
) -> impl Iterator<Item = TileRegion> {
    let mut x = 0;
    let mut y = 0;
    std::iter::from_fn(move || {
        if y >= image_height || image_width == 0 {
            return None;
        }
        let (height, top, bottom) = tile_span(y, image_height, max);
        let (width, left, right) = tile_span(x, image_width, max);
        let region = TileRegion {
            src_x: x,
            src_y: y,
            width,
            height,
            padding: [left, top, right, bottom],
        };
        x += width;
        if x == image_width {
            x = 0;
            y += height;
        }
        Some(region)
    })
}

fn evict_one_unpinned(
    cache: &mut LruCache<ImageKey, CachedTile>,
    pages: &mut [ImageAtlasPage],
    pinned: &HashSet<ImageKey>,
) -> bool {
    let Some(key) = least_recent_unpinned_key(cache, pinned) else {
        return false;
    };
    let CachedTile { tile, .. } = cache.pop(&key).unwrap();
    pages[tile.page_index].packer.free(&tile.alloc);
    true
}

fn least_recent_unpinned_key(
    cache: &LruCache<ImageKey, CachedTile>,
    pinned: &HashSet<ImageKey>,
) -> Option<ImageKey> {
    cache
        .iter()
        .rev()
        .find(|(key, _)| !pinned.contains(key))
        .map(|(key, _)| *key)
}

fn tile_rgba(
    region: &TileRegion,
    pixels: &[u8],
    image_width: u32,
    [crop_x, crop_y, width, height]: [u32; 4],
    [x_sampling, y_sampling]: [AxisSampling; 2],
) -> Vec<u8> {
    let start_x = region.src_x - region.padding[0];
    let start_y = region.src_y - region.padding[1];
    let upload_w = region.upload_width();
    let upload_h = region.upload_height();
    let mut rgba = Vec::with_capacity(upload_w as usize * upload_h as usize * 4);
    let stride = image_width as usize;
    let data = pixels.as_chunks::<4>().0;
    let data = &data[crop_y as usize * stride + crop_x as usize..];
    if !x_sampling.is_downscaled() && !y_sampling.is_downscaled() {
        for y in start_y..start_y + upload_h {
            let offset = y as usize * stride + start_x as usize;
            for &[r, g, b, alpha] in &data[offset..offset + upload_w as usize] {
                let multiply = |channel| renderer41::paint::scale_alpha(channel, alpha);
                rgba.extend_from_slice(&[multiply(r), multiply(g), multiply(b), alpha]);
            }
        }
        return rgba;
    }
    let x_axis = x_sampling.resample_axis(start_x, upload_w);
    let y_axis = y_sampling.resample_axis(start_y, upload_h);
    let _ = resample_rows(
        data,
        stride,
        [width as usize, height as usize],
        x_axis,
        y_axis,
        |_, row| {
            for &sample in row {
                rgba.extend_from_slice(&premultiplied_rgba(sample));
            }
        },
    );
    rgba
}

fn upload_tile(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    alloc: Allocation,
    region: &TileRegion,
    pixels: &ImagePixels<'_>,
) {
    let rgba = tile_rgba(
        region,
        pixels.pixel_data(),
        pixels.image.width,
        pixels.source,
        pixels.sampling(),
    );
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: alloc.x,
                y: alloc.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        &rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(alloc.width * 4),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: alloc.width,
            height: alloc.height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const RED_SIXEL: &[u8] = b"\x1bP7q#1;2;100;0;0~\x1b\\";
    const BLUE_SIXEL: &[u8] = b"\x1bP7q#1;2;0;0;100~\x1b\\";

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn thirteen_distinct_1080_pixel_thumbnails_share_an_atlas_page() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let image = DecodedImage::single_frame(1080, 1080, [42, 12, 34, 255].repeat(1080 * 1080));
        let pixels =
            ImagePixels::new(&image, 0, [0, 0, 1080, 1080], [0.0, 0.0, 100.0, 100.0]).unwrap();
        assert_eq!(pixels.sampled_size(), [100, 100]);
        for id in 0..13 {
            let tile = atlas.ensure_tile(
                &device,
                &queue,
                (ViewId(1), ImageSourceId::Inline(id)),
                &pixels,
                &pixels.regions().next().unwrap(),
            );
            assert_eq!(tile.page_index, 0);
        }
        assert_eq!(atlas.pages.len(), 1);
        assert_eq!(atlas.cache.len(), 13);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn an_image_larger_than_the_atlas_streams_remaining_tiles() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        atlas.set_page_limit(1);
        let image = DecodedImage::single_frame(4096, 2048, vec![255; 4096 * 2048 * 4]);
        let pixels =
            ImagePixels::new(&image, 0, [0, 0, 4096, 2048], [0.0, 0.0, 4096.0, 2048.0]).unwrap();
        let tiles: Vec<_> = pixels
            .regions()
            .map(|region| {
                atlas.ensure_tile(
                    &device,
                    &queue,
                    (ViewId(1), ImageSourceId::Inline(1)),
                    &pixels,
                    &region,
                )
            })
            .collect();
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].page_index, 0);
        assert!(ImageAtlas::is_overflow(tiles[1].page_index));
        assert!(ImageAtlas::is_overflow(tiles[2].page_index));
        assert_ne!(tiles[1].page_index, tiles[2].page_index);
        assert_eq!(atlas.pages.len(), 1);
        assert_eq!(atlas.overflow_tiles.len(), 2);
        atlas.end_frame();
        assert_eq!(atlas.cache.len(), 1);
        assert!(atlas.overflow_tiles.is_empty());
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn full_atlas_streams_a_large_image_without_using_space_for_a_narrow_one() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let square = DecodedImage::single_frame(1536, 1536, vec![255; 1536 * 1536 * 4]);
        let pixels =
            ImagePixels::new(&square, 0, [0, 0, 1536, 1536], [0.0, 0.0, 1536.0, 1536.0]).unwrap();
        for id in 0..=MAX_ATLAS_PAGES {
            let tile = atlas.ensure_tile(
                &device,
                &queue,
                (ViewId(1), ImageSourceId::Inline(id as u64)),
                &pixels,
                &pixels.regions().next().unwrap(),
            );
            assert_eq!(tile.page_index, id);
        }
        let narrow = DecodedImage::single_frame(512, 700, vec![255; 512 * 700 * 4]);
        let pixels =
            ImagePixels::new(&narrow, 0, [0, 0, 512, 700], [0.0, 0.0, 512.0, 700.0]).unwrap();
        let tile = atlas.ensure_tile(
            &device,
            &queue,
            (ViewId(1), ImageSourceId::Inline(MAX_ATLAS_PAGES as u64 + 1)),
            &pixels,
            &pixels.regions().next().unwrap(),
        );
        assert!(!ImageAtlas::is_overflow(tile.page_index));
        assert_eq!(atlas.pages.len(), MAX_ATLAS_PAGES);
        assert_eq!(atlas.overflow_tiles.len(), 1);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn one_frame_can_use_more_images_than_the_persistent_cache_holds() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let mut tiles = HashSet::new();
        for index in 0..=CACHE_CAPACITY {
            let image = DecodedImage::single_frame(1, 1, vec![index as u8, 12, 34, 255]);
            let pixels = ImagePixels::new(&image, 0, [0, 0, 1, 1], [0.0, 0.0, 1.0, 1.0]).unwrap();
            let tile = atlas.ensure_tile(
                &device,
                &queue,
                (ViewId(1), ImageSourceId::Inline(index as u64)),
                &pixels,
                &pixels.regions().next().unwrap(),
            );
            assert!(tiles.insert((tile.page_index, tile.alloc.x, tile.alloc.y)));
        }
        assert_eq!(atlas.frame_tiles.len(), 1);
        atlas.end_frame();
        assert!(atlas.frame_tiles.is_empty());
        assert_eq!(atlas.cache.len(), CACHE_CAPACITY);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn repeated_kitty_placements_share_one_pinned_atlas_entry() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42,q=2;AP8A/w==\x1b\\");
        let count = CACHE_CAPACITY + 1;
        for index in 0..count {
            let row = index / 80 + 1;
            let col = index % 80 + 1;
            let id = index + 1;
            terminal.process(
                format!("\x1b[{row};{col}H\x1b_Ga=p,i=42,p={id},C=1,q=2\x1b\\").as_bytes(),
            );
        }
        let images: Vec<_> = terminal41::view::visible_image_sources(
            terminal.active(),
            terminal.viewport(),
            terminal.viewport_offset(),
            terminal.cell_height(),
            terminal.cell_width(),
            terminal.kitty_images(),
            terminal.palette(),
            std::time::Instant::now(),
        )
        .collect();
        assert_eq!(images.len(), count);
        let placements: HashSet<_> = images.iter().map(|image| image.id).collect();
        assert_eq!(placements.len(), count);
        for image in &images {
            let pixels = ImagePixels::new(
                &image.image,
                image.frame_index,
                image.source_bounds(),
                [0.0, 0.0, 1.0, 1.0],
            )
            .unwrap();
            atlas.ensure_tile(
                &device,
                &queue,
                (ViewId(1), image.into()),
                &pixels,
                &pixels.regions().next().unwrap(),
            );
        }
        assert_eq!(atlas.cache.len(), 1);
        assert_eq!(atlas.frame_pins.len(), 1);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn sixel_images_with_matching_ids_stay_cached_per_tab() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let mut first_terminal = terminal41::test_support::TestTerm::new_80x24();
        let mut second_terminal = terminal41::test_support::TestTerm::new_80x24();
        let red = sixel_output(&mut first_terminal, RED_SIXEL);
        let blue = sixel_output(&mut second_terminal, BLUE_SIXEL);
        assert_eq!(red.id, blue.id);
        assert_eq!(
            (red.image.width, red.image.height),
            (blue.image.width, blue.image.height)
        );
        assert_ne!(red.image.frames[0].pixels, blue.image.frames[0].pixels);

        let tiles: Vec<_> = [
            (ViewId(1), &red),
            (ViewId(2), &blue),
            (ViewId(1), &red),
            (ViewId(2), &blue),
        ]
        .into_iter()
        .map(|(tab_id, image)| cached_tile(&mut atlas, &device, &queue, tab_id, image))
        .collect();

        assert_ne!(
            tiles[0], tiles[1],
            "different tabs need different image tiles"
        );
        assert_eq!(
            tiles[0], tiles[2],
            "returning to a tab should hit its cache"
        );
        assert_eq!(
            tiles[1], tiles[3],
            "returning to a tab should hit its cache"
        );
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn successive_sixel_outputs_in_one_tab_use_the_requested_image() {
        let (device, queue) = graphics_device();
        for previous_outputs in [0, 4] {
            let mut atlas = ImageAtlas::new(&device);
            let mut previous_terminal = terminal41::test_support::TestTerm::new_80x24();
            let mut red_tiles = Vec::new();
            for _ in 0..previous_outputs {
                let red = sixel_output(&mut previous_terminal, RED_SIXEL);
                red_tiles.push(cached_tile(&mut atlas, &device, &queue, ViewId(1), &red));
            }

            let mut terminal = terminal41::test_support::TestTerm::new_80x24();
            let red = sixel_output(&mut terminal, RED_SIXEL);
            red_tiles.push(cached_tile(&mut atlas, &device, &queue, ViewId(2), &red));
            let reused_red_tiles: Vec<_> = (1..=4)
                .map(|id| {
                    let blue = sixel_output(&mut terminal, BLUE_SIXEL);
                    assert_eq!(blue.id, id);
                    assert_eq!(blue.image.frames[0].pixels, [0, 0, 255, 255].repeat(6));
                    let tile = cached_tile(&mut atlas, &device, &queue, ViewId(2), &blue);
                    red_tiles.contains(&tile)
                })
                .collect();

            assert_eq!(
                reused_red_tiles, [false; 4],
                "previous outputs: {previous_outputs}"
            );
        }
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn a_named_kitty_placement_gets_a_new_tile_when_its_crop_changes() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let mut terminal = terminal41::test_support::TestTerm::new_80x24();
        terminal.process(b"\x1b_Ga=t,f=32,s=2,v=1,i=42,q=2;/wAA/wAA//8=\x1b\\");
        let mut place = |x| {
            terminal.process(format!("\x1b_Ga=p,i=42,p=3,x={x},w=1,h=1,C=1,q=2\x1b\\").as_bytes());
            terminal41::view::visible_image_sources(
                terminal.active(),
                terminal.viewport(),
                terminal.viewport_offset(),
                terminal.cell_height(),
                terminal.cell_width(),
                terminal.kitty_images(),
                terminal.palette(),
                std::time::Instant::now(),
            )
            .next()
            .unwrap()
        };
        let left = place(0);
        let right = place(1);
        assert_eq!(left.id, right.id);
        assert_eq!(left.source_bounds(), [0, 0, 1, 1]);
        assert_eq!(right.source_bounds(), [1, 0, 1, 1]);
        let left_tile = cached_tile(&mut atlas, &device, &queue, ViewId(1), &left);
        let right_tile = cached_tile(&mut atlas, &device, &queue, ViewId(1), &right);
        assert_ne!(left_tile, right_tile);
        assert_eq!(
            cached_tile(&mut atlas, &device, &queue, ViewId(1), &left),
            left_tile
        );
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn reused_kitty_revision_gets_a_new_tile_when_the_frames_change() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        let source = (
            ViewId(1),
            ImageSourceId::Kitty {
                id: 42,
                revision: 1,
            },
        );
        let mut tile_for = |image: &DecodedImage| {
            let pixels = ImagePixels::new(image, 0, [0, 0, 1, 1], [0.0, 0.0, 1.0, 1.0]).unwrap();
            let region = pixels.regions().next().unwrap();
            let tile = atlas.ensure_tile(&device, &queue, source, &pixels, &region);
            atlas.end_frame();
            (tile.page_index, tile.alloc.x, tile.alloc.y)
        };

        let red = DecodedImage::single_frame(1, 1, vec![255, 0, 0, 255]);
        let red_tile = tile_for(&red);
        assert_eq!(tile_for(&red.clone()), red_tile);
        assert_eq!(Arc::strong_count(&red.frames), 1);
        assert_eq!(Arc::weak_count(&red.frames), 1);
        drop(red);

        let blue = DecodedImage::single_frame(1, 1, vec![0, 0, 255, 255]);
        let blue_tile = tile_for(&blue);
        assert_ne!(blue_tile, red_tile);
        assert_eq!(tile_for(&blue), blue_tile);
    }

    use crate::graphics_device;

    fn cached_tile(
        atlas: &mut ImageAtlas,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tab_id: ViewId,
        image: &terminal41::VisibleImage,
    ) -> (usize, u32, u32) {
        let pixels = ImagePixels::new(
            &image.image,
            image.frame_index,
            image.source_bounds(),
            [0.0, 0.0, 1.0, 1.0],
        )
        .unwrap();
        let tile = atlas.ensure_tile(
            device,
            queue,
            (tab_id, image.into()),
            &pixels,
            &pixels.regions().next().unwrap(),
        );
        atlas.end_frame();
        (tile.page_index, tile.alloc.x, tile.alloc.y)
    }

    fn sixel_output(
        terminal: &mut terminal41::test_support::TestTerm,
        bytes: &[u8],
    ) -> terminal41::VisibleImage {
        terminal.process(bytes);
        terminal41::view::visible_images(
            terminal.active(),
            terminal.viewport(),
            terminal.viewport_offset(),
            terminal.cell_height(),
            terminal.cell_width(),
            terminal.kitty_images(),
            terminal.palette(),
            std::time::Instant::now(),
        )
        .max_by_key(|image| image.id)
        .expect("visible sixel image")
    }

    #[test]
    fn cache_keys_keep_tabs_images_and_frames_distinct() {
        let keys = [
            atlas_key(ViewId(1), 0, 0),
            atlas_key(ViewId(2), 0, 0),
            atlas_key(ViewId(1), 1, 0),
            atlas_key(ViewId(1), 1 << 48, 0),
            atlas_key(ViewId(1), 1 << 63, 0),
            atlas_key(ViewId(1), 0, 1),
            atlas_key(ViewId(1), 0, 1 << 16),
        ];
        assert_eq!(HashSet::from(keys).len(), keys.len());
    }

    #[test]
    fn cache_keys_include_the_frame_allocation() {
        let source = (
            ViewId(1),
            ImageSourceId::Kitty {
                id: 42,
                revision: 1,
            },
        );
        let key_for = |image: &DecodedImage| {
            let pixels = ImagePixels::new(image, 0, [0, 0, 1, 1], [0.0, 0.0, 1.0, 1.0]).unwrap();
            ImageKey::new(source, &pixels, &pixels.regions().next().unwrap())
        };
        let red = DecodedImage::single_frame(1, 1, vec![255, 0, 0, 255]);
        let blue = DecodedImage::single_frame(1, 1, vec![0, 0, 255, 255]);
        assert_eq!(key_for(&red), key_for(&red.clone()));
        assert_ne!(key_for(&red), key_for(&blue));
    }

    fn tile_pixels(
        region: &TileRegion,
        pixels: &ImagePixels<'_>,
    ) -> Vec<u8> {
        tile_rgba(
            region,
            pixels.pixel_data(),
            pixels.image.width,
            pixels.source,
            pixels.sampling(),
        )
    }

    #[test]
    fn downscales_use_covered_screen_pixels_and_keep_one_to_one_or_upscales_at_source_size() {
        let sampled = |source, origin, display| {
            let plan = AxisPlan::new(source, origin, display).unwrap();
            (plan.sampling.is_downscaled(), plan.sampling.texels())
        };
        assert_eq!(sampled(1080, 0.0, 100.0), (true, 100));
        assert_eq!(sampled(1080, 0.0, 540.0), (true, 540));
        assert_eq!(sampled(1080, 0.0, 1079.5), (true, 1079));
        assert_eq!(sampled(1080, 0.0, 1079.6), (true, 1080));
        assert_eq!(sampled(1080, 0.0, 1080.0), (false, 1080));
        assert_eq!(sampled(1080, 0.0, 2160.0), (false, 1080));
        assert_eq!(sampled(6, 0.0, 2.9), (true, 3));
        assert_eq!(sampled(6, 0.0, 3.0), (true, 3));
        assert_eq!(sampled(6, 0.0, 3.1), (true, 3));
        assert!(AxisPlan::new(16, 0.0, 0.5).is_none());
        assert_eq!(sampled(16, 0.25, 0.5), (true, 1));
        assert_eq!(sampled(16, 0.25, 2.2), (true, 2));
        assert_eq!(sampled(16, 0.4, 2.2), (true, 3));
    }

    #[test]
    fn minification_filters_the_crop_in_premultiplied_alpha() {
        let mut row = Vec::from([0, 0, 255, 255]);
        row.extend_from_slice(&[255, 0, 0, 255, 0, 255, 0, 0].repeat(2));
        row.extend_from_slice(&[0, 0, 255, 255]);
        let image = DecodedImage::single_frame(6, 1, row);
        let pixels = ImagePixels::new(&image, 0, [1, 0, 4, 1], [0.0, 0.0, 1.0, 1.0]).unwrap();
        let region = pixels.regions().next().unwrap();
        let out = tile_pixels(&region, &pixels);
        assert!(matches!(
            out.as_slice(),
            [127, 0, 0, 127] | [128, 0, 0, 128]
        ));
    }

    #[test]
    fn lanczos3_minification_is_symmetric_across_axes_and_respects_crops() {
        let mut stripe = [[0, 0, 0, 255]; 8];
        stripe[2] = [255; 4];
        let mut crop = [[0, 255, 0, 0]; 10];
        crop[0] = [0, 0, 255, 255];
        crop[3] = [255, 0, 0, 255];
        crop[9] = [0, 0, 255, 255];

        for (pixels, source_x, has_transparent_green) in
            [(stripe.as_slice(), 0, false), (crop.as_slice(), 1, true)]
        {
            let length = pixels.len() as u32;
            let h_image = DecodedImage::single_frame(length, 1, pixels.as_flattened().to_vec());
            let h_pixels =
                ImagePixels::new(&h_image, 0, [source_x, 0, 8, 1], [0.0, 0.0, 3.0, 1.0]).unwrap();
            let h_out = tile_pixels(&h_pixels.regions().next().unwrap(), &h_pixels);

            let v_image = DecodedImage::single_frame(1, length, pixels.as_flattened().to_vec());
            let v_pixels =
                ImagePixels::new(&v_image, 0, [0, source_x, 1, 8], [0.0, 0.0, 1.0, 3.0]).unwrap();
            let v_out = tile_pixels(&v_pixels.regions().next().unwrap(), &v_pixels);

            assert_eq!(h_out, v_out);
            let out = h_out.as_chunks::<4>().0;
            assert_eq!(out.len(), 3);
            assert!(out[0][0] > out[1][0] && out[1][0] > out[2][0]);
            for &[r, g, b, a] in out {
                assert!(r <= a && g <= a && b <= a);
                if has_transparent_green {
                    assert_eq!(g, 0);
                    assert_eq!(b, 0);
                }
            }
        }
    }

    #[test]
    fn downscaling_keeps_thin_stripes_and_respects_fractional_origin_phase() {
        let row = [255, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255].repeat(3);
        for (width, height, rect) in [(9, 1, [0.0, 0.0, 3.0, 1.0]), (1, 9, [0.0, 0.0, 1.0, 3.0])] {
            let image = DecodedImage::single_frame(width, height, row.clone());
            let pixels = ImagePixels::new(&image, 0, [0, 0, width, height], rect).unwrap();
            let out = tile_pixels(&pixels.regions().next().unwrap(), &pixels);
            assert!(
                out.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| px[0] > 0 && px[3] == 255)
            );
        }

        // Fractional centering shifts cache keys when phase differs, while
        // integer translations reuse the same key.
        let image = DecodedImage::single_frame(10, 10, vec![255; 10 * 10 * 4]);
        let source = (ViewId(1), ImageSourceId::Inline(1));
        let key_at = |x: f32, y: f32| {
            let pixels = ImagePixels::new(&image, 0, [0, 0, 10, 10], [x, y, 6.5, 6.5]).unwrap();
            ImageKey::new(source, &pixels, &pixels.regions().next().unwrap())
        };
        assert_eq!(key_at(0.25, 0.5), key_at(16.25, 32.5));
        assert_ne!(key_at(0.25, 0.5), key_at(0.375, 0.5));
    }

    #[test]
    fn fractional_minification_splits_a_symmetric_translucent_stripe_equally() {
        let row = [
            [0, 0, 0, 255],
            [0, 0, 0, 255],
            [255, 0, 0, 128],
            [0, 0, 0, 255],
            [0, 0, 0, 255],
        ];
        for (width, height, rect) in [(5, 1, [0.0, 0.0, 2.0, 1.0]), (1, 5, [0.0, 0.0, 1.0, 2.0])] {
            let image = DecodedImage::single_frame(width, height, row.as_flattened().to_vec());
            let pixels = ImagePixels::new(&image, 0, [0, 0, width, height], rect).unwrap();
            let out = tile_pixels(&pixels.regions().next().unwrap(), &pixels);
            let out = out.as_chunks::<4>().0;
            assert_eq!(out[0], out[1]);
            assert!(out[0][0] > 0 && out[0][0] <= out[0][3] && out[0][3] < 255);
        }
    }

    #[test]
    fn small_image_produces_single_tile() {
        let tiles: Vec<_> = tile_regions(100, 50, 2048).collect();
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].width, 100);
        assert_eq!(tiles[0].height, 50);
        assert_eq!((tiles[0].src_x, tiles[0].src_y), (0, 0));
    }

    #[test]
    fn unpinned_eviction_skips_entries_used_by_current_frame() {
        let mut cache = LruCache::new(NonZeroUsize::new(4).unwrap());
        let keys = [
            atlas_key(ViewId(1), 0, 0),
            atlas_key(ViewId(1), 1, 0),
            atlas_key(ViewId(2), 0, 0),
            atlas_key(ViewId(2), 1, 0),
        ];
        let image = DecodedImage::single_frame(1, 1, vec![0; 4]);
        let pixels = ImagePixels::new(&image, 0, [0, 0, 1, 1], [0.0, 0.0, 1.0, 1.0]).unwrap();
        let tile = ImageTile {
            page_index: 0,
            alloc: overflow_allocation(&pixels.regions().next().unwrap()),
        };
        for key in keys {
            cache.put(key, CachedTile::new(tile, &pixels));
        }

        let pinned = HashSet::from([keys[0], keys[1]]);

        assert_eq!(least_recent_unpinned_key(&cache, &pinned), Some(keys[2]));
    }

    #[test]
    fn magnified_tile_edges_have_neighbor_texels_on_each_side_of_the_seam() {
        let tiles: Vec<_> = tile_regions(2049, 1, 2048).collect();
        assert_eq!(tiles.len(), 2);
        assert_eq!((tiles[0].src_x, tiles[0].width), (0, 2047));
        assert_eq!((tiles[1].src_x, tiles[1].width), (2047, 2));
        assert_eq!(tiles[0].padding, [0, 0, 1, 0]);
        assert_eq!(tiles[1].padding, [1, 0, 0, 0]);
    }

    #[test]
    fn non_multiple_produces_remainder_tiles() {
        let tiles: Vec<_> = tile_regions(3000, 2500, 2048).collect();
        assert_eq!(tiles.len(), 4);
        assert!(tiles.iter().any(|t| t.width == 953 && t.height == 2047));
        assert!(tiles.iter().any(|t| t.width == 953 && t.height == 453));
        assert!(tiles.iter().any(|t| t.width == 2047 && t.height == 453));
    }

    #[test]
    fn tiles_cover_whole_image_without_overlap() {
        let extents: Vec<_> = tile_regions(5000, 3000, 2048)
            .map(|tile| {
                (
                    tile.src_x..tile.src_x + tile.width,
                    tile.src_y..tile.src_y + tile.height,
                )
            })
            .collect();
        assert_eq!(
            extents,
            [
                (0..2047, 0..2047),
                (2047..4093, 0..2047),
                (4093..5000, 0..2047),
                (0..2047, 2047..3000),
                (2047..4093, 2047..3000),
                (4093..5000, 2047..3000),
            ]
        );
    }
}
