//! Image atlas: lazily-created 2048^2 texture pages packed with images
//! (potentially tiled), each backed by a [`ShelfPacker`] and a shared LRU
//! cache.
//!
//! Images that exceed a page are split into tiles of at most
//! `IMAGE_ATLAS_SIZE` on each side; each tile is packed independently. The
//! renderer walks the cached tile list and emits one quad per tile.
//!
//! Eviction has two triggers: all allocated pages are full and the page limit
//! has been reached (handled by popping the LRU and returning each of its tile
//! regions to its page until the new allocation fits), and a full cache
//! (entries used by the current frame may temporarily spill into a separate
//! map). The page cap keeps a single terminal process from pinning excessive
//! GPU texture memory during long inline-image or animated-image sessions.

use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroUsize;

use evictor::Lru;
use image41::DecodedImage;
use renderer41::TabId;

use crate::renderer::shelf::Allocation;
use crate::renderer::shelf::ShelfPacker;

pub const IMAGE_ATLAS_SIZE: u32 = 2048;
const MAX_ATLAS_PAGES: usize = 12;
const CACHE_CAPACITY: usize = 256;

/// Image ids are terminal-local, but the atlas is shared by all tabs.
/// Keep each component intact: kitty virtual placements use full-width ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ImageKey {
    tab_id: TabId,
    image_id: ImageSourceId,
    frame_index: usize,
    source: [u32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ImageSourceId {
    Inline(u64),
    Kitty { id: u32, revision: u64 },
}

impl From<&terminal41::VisibleImage> for ImageSourceId {
    fn from(image: &terminal41::VisibleImage) -> Self {
        match image.kitty_image_id.zip(image.kitty_pixel_revision) {
            Some((id, revision)) => Self::Kitty { id, revision },
            None => Self::Inline(image.id),
        }
    }
}

/// A single rectangular tile of an image in the atlas.
///
/// Images can be split into a grid to fit or share an atlas page.
#[derive(Clone, Copy)]
pub struct ImageTile {
    pub page_index: usize,
    pub alloc: Allocation,
    /// Offset of this tile's top-left within the source image (in pixels).
    pub src_x: u32,
    pub src_y: u32,
    pub padding: [u32; 4],
}

pub struct ImageEntry {
    pub tiles: Vec<ImageTile>,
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
    cache: Lru<ImageKey, ImageEntry>,
    frame_pins: HashSet<ImageKey>,
    frame_images: HashMap<ImageKey, ImageEntry>,
}

impl ImageAtlas {
    pub fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image_atlas_layout"),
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
        });

        Self {
            bind_group_layout,
            sampler,
            pages: Vec::new(),
            cache: Lru::new(NonZeroUsize::new(CACHE_CAPACITY).unwrap()),
            frame_pins: HashSet::new(),
            frame_images: HashMap::new(),
        }
    }

    /// Start a new renderer frame. Entries touched after this point are
    /// protected from eviction until [`Self::end_frame`], because emitted
    /// geometry contains direct atlas coordinates into those entries.
    pub fn begin_frame(&mut self) {
        self.frame_pins.clear();
    }

    pub fn end_frame(&mut self) {
        self.frame_pins.clear();
        for (_, entry) in self.frame_images.drain() {
            free_tiles(&mut self.pages, &entry.tiles);
        }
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

    /// Look up a specific frame of an image in the cache, tiling and
    /// uploading on miss. Returns `None` only if a tile cannot be packed
    /// even after full eviction (impossible given that tiles are bounded
    /// by the atlas size) or the requested frame index is out of range.
    ///
    /// Static images pass `frame_index = 0`; animated images pass the
    /// current frame index, and each frame is packed independently under
    /// a composite `(tab_id, image_id, frame_index)` cache key. This means a
    /// 20-frame animation occupies up to 20 atlas entries, and LRU
    /// eviction can rotate them like any other cached image.
    pub fn ensure_cached(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tab_id: TabId,
        image_id: ImageSourceId,
        frame_index: usize,
        image: &DecodedImage,
        [src_x, src_y, width, height]: [u32; 4],
    ) -> Option<&ImageEntry> {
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
        let key = ImageKey {
            tab_id,
            image_id,
            frame_index,
            source: [src_x, src_y, width, height],
        };
        if self.cache.contains_key(&key) {
            self.frame_pins.insert(key);
            return self.cache.get(&key);
        }

        if self.frame_images.contains_key(&key) {
            return self.frame_images.get(&key);
        }

        let regions = tile_regions(width, height, packed_tile_side(width, height));
        let mut tiles: Vec<ImageTile> = Vec::with_capacity(regions.len());

        for region in &regions {
            let tile = loop {
                if let Some(tile) = allocate_tile(self, device, region) {
                    break tile;
                }
                if !evict_one_unpinned(&mut self.cache, &mut self.pages, &self.frame_pins) {
                    // All allocated pages are full, the page limit has been
                    // reached, and no unpinned cached entry exists to evict.
                    free_tiles(&mut self.pages, &tiles);
                    warn!(
                        "image {image_id:?} frame {frame_index} tile {}x{} does not fit in atlas",
                        region.width, region.height
                    );
                    return None;
                }
            };
            upload_tile(
                queue,
                &self.pages[tile.page_index].texture,
                &tile,
                image.width,
                (src_x, src_y),
                &frame.pixels,
            );
            tiles.push(tile);
        }

        if self.cache.len() >= self.cache.capacity()
            && !evict_one_unpinned(&mut self.cache, &mut self.pages, &self.frame_pins)
        {
            return Some(self.frame_images.entry(key).or_insert(ImageEntry { tiles }));
        }

        let evicted = self.cache.insert(key, ImageEntry { tiles });
        if let Some(entry) = evicted {
            free_tiles(&mut self.pages, &entry.tiles);
        }
        self.frame_pins.insert(key);
        self.cache.get(&key)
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
    if atlas.pages.len() >= MAX_ATLAS_PAGES {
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
        .map(|alloc| ImageTile {
            page_index,
            alloc,
            src_x: region.src_x,
            src_y: region.src_y,
            padding: region.padding,
        })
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
            return Some(ImageTile {
                page_index,
                alloc,
                src_x: region.src_x,
                src_y: region.src_y,
                padding: region.padding,
            });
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
    tab_id: TabId,
    image_id: u64,
    frame_index: usize,
) -> ImageKey {
    ImageKey {
        tab_id,
        image_id: ImageSourceId::Inline(image_id),
        frame_index,
        source: [0, 0, 1, 1],
    }
}

/// A sub-rectangle of a source image that fits within one atlas tile.
#[derive(Clone, Copy)]
struct TileRegion {
    src_x: u32,
    src_y: u32,
    width: u32,
    height: u32,
    padding: [u32; 4],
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

/// Split an image into tiles no larger than `max` on each side. Images that
/// already fit produce a single tile covering the whole image.
fn tile_regions(
    image_width: u32,
    image_height: u32,
    max: u32,
) -> Vec<TileRegion> {
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < image_height {
        let (h, top, bottom) = tile_span(y, image_height, max);
        let mut x = 0;
        while x < image_width {
            let (w, left, right) = tile_span(x, image_width, max);
            tiles.push(TileRegion {
                src_x: x,
                src_y: y,
                width: w,
                height: h,
                padding: [left, top, right, bottom],
            });
            x += w;
        }
        y += h;
    }
    tiles
}

fn evict_one_unpinned(
    cache: &mut Lru<ImageKey, ImageEntry>,
    pages: &mut [ImageAtlasPage],
    pinned: &HashSet<ImageKey>,
) -> bool {
    match least_recent_unpinned_key(cache, pinned) {
        Some(key) => {
            let Some(entry) = cache.remove(&key) else {
                return false;
            };
            free_tiles(pages, &entry.tiles);
            true
        }
        None => false,
    }
}

fn least_recent_unpinned_key(
    cache: &Lru<ImageKey, ImageEntry>,
    pinned: &HashSet<ImageKey>,
) -> Option<ImageKey> {
    cache.keys().find(|key| !pinned.contains(key)).copied()
}

fn free_tiles(
    pages: &mut [ImageAtlasPage],
    tiles: &[ImageTile],
) {
    for tile in tiles {
        if let Some(page) = pages.get_mut(tile.page_index) {
            page.packer.free(&tile.alloc);
        }
    }
}

fn upload_tile(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    tile: &ImageTile,
    image_width: u32,
    (src_x, src_y): (u32, u32),
    pixels: &[u8],
) {
    // Point write_texture at the sub-rectangle by offsetting into the source
    // buffer; `bytes_per_row` stays at the full image stride so wgpu walks
    // the right distance between rows.
    let bytes_per_pixel = 4;
    let row_stride = image_width * bytes_per_pixel;
    let offset = (src_y + tile.src_y - tile.padding[1]) as usize * row_stride as usize
        + (src_x + tile.src_x - tile.padding[0]) as usize * bytes_per_pixel as usize;
    let tile_stride = tile.alloc.width * bytes_per_pixel;
    let mut premultiplied = Vec::with_capacity(tile_stride as usize * tile.alloc.height as usize);
    for row in pixels[offset..]
        .chunks(row_stride as usize)
        .take(tile.alloc.height as usize)
    {
        for &[r, g, b, alpha] in row[..tile_stride as usize].as_chunks::<4>().0 {
            let multiply = |channel| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
            premultiplied.extend_from_slice(&[multiply(r), multiply(g), multiply(b), alpha]);
        }
    }

    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: tile.alloc.x,
                y: tile.alloc.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        &premultiplied,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(tile_stride),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: tile.alloc.width,
            height: tile.alloc.height,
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
    fn thirteen_distinct_1080_pixel_images_fit_in_one_frame() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        atlas.begin_frame();
        for id in 0..13 {
            let image =
                DecodedImage::single_frame(1080, 1080, [id as u8, 12, 34, 255].repeat(1080 * 1080));
            let entry = atlas
                .ensure_cached(
                    &device,
                    &queue,
                    TabId(1),
                    ImageSourceId::Inline(id),
                    0,
                    &image,
                    [0, 0, 1080, 1080],
                )
                .expect("every image in the contact sheet fits");
            let pixels: u32 = entry
                .tiles
                .iter()
                .map(|tile| {
                    let [l, t, r, b] = tile.padding;
                    (tile.alloc.width - l - r) * (tile.alloc.height - t - b)
                })
                .sum();
            assert_eq!(pixels, 1080 * 1080);
        }
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn large_square_images_leave_room_for_a_narrow_image() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        atlas.begin_frame();
        let square = DecodedImage::single_frame(1536, 1536, vec![255; 1536 * 1536 * 4]);
        for id in 0..12 {
            assert!(
                atlas
                    .ensure_cached(
                        &device,
                        &queue,
                        TabId(1),
                        ImageSourceId::Inline(id),
                        0,
                        &square,
                        [0, 0, 1536, 1536],
                    )
                    .is_some()
            );
        }
        let narrow = DecodedImage::single_frame(512, 700, vec![255; 512 * 700 * 4]);
        assert!(
            atlas
                .ensure_cached(
                    &device,
                    &queue,
                    TabId(1),
                    ImageSourceId::Inline(12),
                    0,
                    &narrow,
                    [0, 0, 512, 700],
                )
                .is_some()
        );
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn one_frame_can_use_more_images_than_the_persistent_cache_holds() {
        let (device, queue) = graphics_device();
        let mut atlas = ImageAtlas::new(&device);
        atlas.begin_frame();
        let mut tiles = HashSet::new();
        for index in 0..=CACHE_CAPACITY {
            let image = DecodedImage::single_frame(1, 1, vec![index as u8, 12, 34, 255]);
            let entry = atlas
                .ensure_cached(
                    &device,
                    &queue,
                    TabId(1),
                    ImageSourceId::Inline(index as u64),
                    0,
                    &image,
                    [0, 0, 1, 1],
                )
                .expect("image fits in the atlas texture");
            let tile = entry.tiles[0];
            assert!(tiles.insert((tile.page_index, tile.alloc.x, tile.alloc.y)));
        }
        assert_eq!(atlas.frame_images.len(), 1);
        atlas.end_frame();
        assert!(atlas.frame_images.is_empty());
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
        atlas.begin_frame();
        for image in &images {
            assert!(
                atlas
                    .ensure_cached(
                        &device,
                        &queue,
                        TabId(1),
                        image.into(),
                        image.frame_index,
                        &image.image,
                        image.source_bounds(),
                    )
                    .is_some()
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
            (TabId(1), &red),
            (TabId(2), &blue),
            (TabId(1), &red),
            (TabId(2), &blue),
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
                red_tiles.push(cached_tile(&mut atlas, &device, &queue, TabId(1), &red));
            }

            let mut terminal = terminal41::test_support::TestTerm::new_80x24();
            let red = sixel_output(&mut terminal, RED_SIXEL);
            red_tiles.push(cached_tile(&mut atlas, &device, &queue, TabId(2), &red));
            let reused_red_tiles: Vec<_> = (1..=4)
                .map(|id| {
                    let blue = sixel_output(&mut terminal, BLUE_SIXEL);
                    assert_eq!(blue.id, id);
                    assert_eq!(blue.image.frames[0].pixels, [0, 0, 255, 255].repeat(6));
                    let tile = cached_tile(&mut atlas, &device, &queue, TabId(2), &blue);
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
        let left_tile = cached_tile(&mut atlas, &device, &queue, TabId(1), &left);
        let right_tile = cached_tile(&mut atlas, &device, &queue, TabId(1), &right);
        assert_ne!(left_tile, right_tile);
        assert_eq!(
            cached_tile(&mut atlas, &device, &queue, TabId(1), &left),
            left_tile
        );
    }

    use crate::graphics_device;

    fn cached_tile(
        atlas: &mut ImageAtlas,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tab_id: TabId,
        image: &terminal41::VisibleImage,
    ) -> (usize, u32, u32) {
        atlas.begin_frame();
        let entry = atlas
            .ensure_cached(
                device,
                queue,
                tab_id,
                image.into(),
                image.frame_index,
                &image.image,
                image.source_bounds(),
            )
            .expect("cached sixel image");
        assert_eq!(entry.tiles.len(), 1);
        let tile = entry.tiles[0];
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
            atlas_key(TabId(1), 0, 0),
            atlas_key(TabId(2), 0, 0),
            atlas_key(TabId(1), 1, 0),
            atlas_key(TabId(1), 1 << 48, 0),
            atlas_key(TabId(1), 1 << 63, 0),
            atlas_key(TabId(1), 0, 1),
            atlas_key(TabId(1), 0, 1 << 16),
        ];
        assert_eq!(HashSet::from(keys).len(), keys.len());
    }

    #[test]
    fn small_image_produces_single_tile() {
        let tiles = tile_regions(100, 50, 2048);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].width, 100);
        assert_eq!(tiles[0].height, 50);
        assert_eq!((tiles[0].src_x, tiles[0].src_y), (0, 0));
    }

    #[test]
    fn unpinned_eviction_skips_entries_used_by_current_frame() {
        let mut cache = Lru::new(NonZeroUsize::new(4).unwrap());
        let keys = [
            atlas_key(TabId(1), 0, 0),
            atlas_key(TabId(1), 1, 0),
            atlas_key(TabId(2), 0, 0),
            atlas_key(TabId(2), 1, 0),
        ];
        for key in keys {
            cache.insert(key, ImageEntry { tiles: Vec::new() });
        }

        let pinned = HashSet::from([keys[0], keys[1]]);

        assert_eq!(least_recent_unpinned_key(&cache, &pinned), Some(keys[2]));
    }

    #[test]
    fn magnified_tile_edges_have_neighbor_texels_on_each_side_of_the_seam() {
        let tiles = tile_regions(2049, 1, 2048);
        assert_eq!(tiles.len(), 2);
        assert_eq!((tiles[0].src_x, tiles[0].width), (0, 2047));
        assert_eq!((tiles[1].src_x, tiles[1].width), (2047, 2));
        assert_eq!(tiles[0].padding, [0, 0, 1, 0]);
        assert_eq!(tiles[1].padding, [1, 0, 0, 0]);
    }

    #[test]
    fn non_multiple_produces_remainder_tiles() {
        let tiles = tile_regions(3000, 2500, 2048);
        assert_eq!(tiles.len(), 4);
        assert!(tiles.iter().any(|t| t.width == 953 && t.height == 2047));
        assert!(tiles.iter().any(|t| t.width == 953 && t.height == 453));
        assert!(tiles.iter().any(|t| t.width == 2047 && t.height == 453));
    }

    #[test]
    fn tiles_cover_whole_image_without_overlap() {
        let tiles = tile_regions(5000, 3000, 2048);
        let total: u64 = tiles.iter().map(|t| t.width as u64 * t.height as u64).sum();
        assert_eq!(total, 5000u64 * 3000u64);
    }
}
