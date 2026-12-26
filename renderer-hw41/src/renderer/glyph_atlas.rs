//! One bounded atlas per GPU queue. Windows pin entries independently until
//! submission. A miss reserves space under the allocator lock, but
//! rasterization and upload run outside it. Only requests for the same key wait
//! for publication.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::Thread;

use font41::FontSystem;
use font41::GlyphCacheKey;
use font41::GlyphRasterRequest;
use font41::RasterizedGlyph;

use crate::renderer::shelf::Allocation;
use crate::renderer::shelf::ShelfPacker;

const ATLAS_SIZE: u32 = 1024;
const MAX_ATLAS_PAGES: usize = 16;
const ATLAS_PIXEL_BUDGET: u64 = MAX_ATLAS_PAGES as u64 * ATLAS_SIZE as u64 * ATLAS_SIZE as u64;
const CACHE_CAPACITY: usize = 16384;
const SHARD_COUNT: usize = 32;
const OVERSIZED_PER_SHARD: usize = 32;
const PADDING: u32 = 4;
const X_OFFSET: u32 = PADDING / 2;
const Y_OFFSET: u32 = PADDING / 2;

/// A cached glyph: its atlas region plus the font metrics needed to position
/// the quad. Empty glyphs (zero-size whitespace) carry no allocation.
#[derive(Clone, Copy)]
pub struct GlyphSlot {
    pub page_index: usize,
    pub bearing_x: i32,
    pub bearing_y: i32,
    pub ink_rows: Option<(u32, u32)>,
    /// True for color glyphs (COLR, emoji bitmaps, ...) - the shader samples
    /// the atlas RGBA directly instead of tinting by the fg color.
    pub is_color: bool,
    /// `None` for empty glyphs, which never consume atlas space.
    alloc: Option<Allocation>,
}

impl GlyphSlot {
    pub fn is_empty(&self) -> bool {
        self.alloc.is_none()
    }

    pub fn x(&self) -> u32 {
        self.alloc.map_or(0, |a| a.x + X_OFFSET)
    }

    pub fn y(&self) -> u32 {
        self.alloc.map_or(0, |a| a.y + Y_OFFSET)
    }

    pub fn width(&self) -> u32 {
        self.alloc.map_or(0, |a| a.width - PADDING)
    }

    pub fn height(&self) -> u32 {
        self.alloc.map_or(0, |a| a.height - PADDING)
    }
}

struct GlyphAtlasPage {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    _size_buffer: wgpu::Buffer,
    packer: ShelfPacker,
}

pub struct GlyphAtlas {
    shared: Arc<GlyphAtlasResources>,
    frame_pins: HashMap<AtlasKey, Arc<Entry>>,
    bindings: [Option<wgpu::BindGroup>; MAX_ATLAS_PAGES],
    drcs_id: u64,
    capacity_missed: bool,
    capacity_blockers: Option<Vec<Weak<Entry>>>,
    capacity_wait: Option<Arc<CapacityWait>>,
}

/// Weak references let idle windows release all atlas space between draws.
pub(super) struct SceneGlyphs(Vec<(AtlasKey, Weak<Entry>)>);

struct CapacityWait {
    thread: Thread,
    blockers: Vec<Weak<Entry>>,
    ready: AtomicBool,
}

impl CapacityWait {
    fn wake_if_available(&self) -> bool {
        // Only the cache owns an evictable entry. A count of zero means
        // another frame already evicted it.
        if self.blockers.iter().any(|entry| entry.strong_count() <= 1) {
            self.ready.store(true, Ordering::Release);
            if self.thread.id() != std::thread::current().id() {
                self.thread.unpark();
            }
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AtlasKey {
    context: font41::RasterContext,
    glyph: GlyphCacheKey,
    drcs_id: u64,
}

#[derive(Default)]
struct Entry {
    resident: OnceLock<Result<Resident, AtlasMiss>>,
    referenced: AtomicBool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AtlasMiss {
    TooLarge,
    Pinned,
}

struct Resident {
    slot: GlyphSlot,
    binding: Option<wgpu::BindGroup>,
}

struct Allocator {
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pages: Vec<Option<GlyphAtlasPage>>,
    clock: VecDeque<AtlasKey>,
    all_pinned_at: Option<u64>,
    capacity: usize,
    page_limit: usize,
}

#[derive(Default)]
struct Shard {
    entries: HashMap<AtlasKey, Arc<Entry>>,
    // Size failures never consume resident slots or participate in pinning.
    oversized: VecDeque<AtlasKey>,
}

pub(super) struct GlyphAtlasResources {
    bind_group_layout: wgpu::BindGroupLayout,
    device_texture_limit: u32,
    allocator: Mutex<Allocator>,
    releases: AtomicU64,
    full_at: AtomicU64,
    capacity_waiters: Mutex<Vec<Weak<CapacityWait>>>,
    shards: [RwLock<Shard>; SHARD_COUNT],
    hash: RandomState,
}

impl GlyphAtlasResources {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph_atlas_layout"),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(8),
                    },
                    count: None,
                },
            ],
        });

        Self {
            allocator: Mutex::new(Allocator {
                bind_group_layout: bind_group_layout.clone(),
                sampler,
                pages: Vec::new(),
                clock: VecDeque::new(),
                all_pinned_at: None,
                capacity: CACHE_CAPACITY,
                page_limit: MAX_ATLAS_PAGES,
            }),
            releases: AtomicU64::new(1),
            full_at: AtomicU64::new(0),
            capacity_waiters: Mutex::default(),
            shards: Default::default(),
            hash: RandomState::new(),
            bind_group_layout,
            device_texture_limit: device.limits().max_texture_dimension_2d,
        }
    }

    fn shard(
        &self,
        key: &AtlasKey,
    ) -> &RwLock<Shard> {
        &self.shards[self.hash.hash_one(key) as usize % self.shards.len()]
    }

    fn pin(
        &self,
        key: AtlasKey,
    ) -> Result<Arc<Entry>, AtlasMiss> {
        let shard = self.shard(&key);
        {
            let shard = shard.read().unwrap();
            if let Some(entry) = shard.entries.get(&key) {
                entry.referenced.store(true, Ordering::Relaxed);
                return Ok(entry.clone());
            }
            if shard.oversized.contains(&key) {
                return Err(AtlasMiss::TooLarge);
            }
        }
        let mut shard = shard.write().unwrap();
        if shard.oversized.contains(&key) {
            return Err(AtlasMiss::TooLarge);
        }
        Ok(shard.entries.entry(key).or_default().clone())
    }

    fn record_miss(
        &self,
        key: AtlasKey,
        miss: AtlasMiss,
    ) {
        let mut shard = self.shard(&key).write().unwrap();
        if matches!(miss, AtlasMiss::TooLarge) {
            if shard.oversized.len() == OVERSIZED_PER_SHARD {
                shard.oversized.pop_front();
            }
            shard.oversized.push_back(key);
        }
        // Replace the in-flight entry atomically with the size rejection, or
        // leave the key free to retry if the problem was pinned capacity.
        shard.entries.remove(&key);
    }
}

impl Allocator {
    // Lock order: allocator, then one shard. A reader clones the entry under
    // the shard lock, so observing a sole owner here excludes all frame pins.
    fn evict_unused(
        &mut self,
        shared: &GlyphAtlasResources,
    ) -> bool {
        // A failed scan stays valid until a window releases pins. Read the
        // counter before scanning so a concurrent release invalidates it too.
        let releases = shared.releases.load(Ordering::Acquire);
        if self.all_pinned_at == Some(releases) {
            return false;
        }
        // Give recent hits one second chance. Bound the scan even when every
        // renderer is still using its slots.
        for _ in 0..2 * self.clock.len() {
            let key = self.clock.pop_front().unwrap();
            let mut shard = shared.shard(&key).write().unwrap();
            let entry = &shard.entries[&key];
            if Arc::strong_count(entry) > 1 || entry.referenced.swap(false, Ordering::Relaxed) {
                self.clock.push_back(key);
                continue;
            }
            let resident = entry.resident.get().unwrap().as_ref().unwrap();
            free_slot(&mut self.pages, &resident.slot);
            shard.entries.remove(&key);
            return true;
        }
        self.all_pinned_at = Some(releases);
        if self.clock.len() == self.capacity {
            shared.full_at.store(releases, Ordering::Release);
        }
        false
    }
}

impl Drop for GlyphAtlas {
    fn drop(&mut self) {
        self.cancel_capacity_wait();
        self.end_frame();
    }
}

impl GlyphAtlas {
    #[cfg(test)]
    pub(super) fn share_empty_with_capacity(
        &self,
        capacity: usize,
    ) -> Self {
        let mut allocator = self.shared.allocator.lock().unwrap();
        assert!(allocator.clock.is_empty());
        allocator.capacity = capacity;
        Self::from_resources(self.shared.clone())
    }

    #[cfg(test)]
    pub fn new(device: &wgpu::Device) -> Self {
        Self::from_resources(Arc::new(GlyphAtlasResources::new(device)))
    }

    #[cfg(test)]
    pub(super) fn with_texture_limit(
        device: &wgpu::Device,
        limit: u32,
    ) -> Self {
        let mut resources = GlyphAtlasResources::new(device);
        resources.device_texture_limit = limit;
        Self::from_resources(Arc::new(resources))
    }

    pub(super) fn from_resources(shared: Arc<GlyphAtlasResources>) -> Self {
        Self {
            shared,
            frame_pins: HashMap::new(),
            bindings: Default::default(),
            drcs_id: 0,
            capacity_missed: false,
            capacity_blockers: None,
            capacity_wait: None,
        }
    }

    /// The terminal assigns process-wide generations to downloaded glyph sets.
    pub fn begin_frame(
        &mut self,
        drcs_generation: u64,
    ) {
        assert!(
            self.frame_pins.is_empty(),
            "previous glyph frame was not submitted"
        );
        self.cancel_capacity_wait();
        self.drcs_id = drcs_generation;
        self.capacity_missed = false;
        self.capacity_blockers = None;
    }

    /// Switch the active downloaded glyph generation between panes in one
    /// frame.
    pub(super) fn set_drcs_generation(
        &mut self,
        drcs_generation: u64,
    ) {
        self.drcs_id = drcs_generation;
    }

    pub(super) fn capacity_missed(&self) -> bool {
        self.capacity_missed
    }

    pub(super) fn scene_glyphs(&self) -> SceneGlyphs {
        SceneGlyphs(
            self.frame_pins
                .iter()
                .map(|(&key, entry)| (key, Arc::downgrade(entry)))
                .collect(),
        )
    }

    /// Eviction checks the pin count under the shard write lock. Upgrading
    /// a weak reference alone could race with reuse of the same texture slot.
    pub(super) fn pin_scene(
        &mut self,
        scene: &SceneGlyphs,
    ) -> bool {
        for (key, previous) in &scene.0 {
            let Some(entry) = self.shared.shard(key).try_read().ok().and_then(|shard| {
                shard
                    .entries
                    .get(key)
                    .filter(|entry| Arc::as_ptr(entry) == previous.as_ptr())
                    .cloned()
            }) else {
                self.end_frame();
                return false;
            };
            let resident = entry.resident.get().unwrap().as_ref().unwrap();
            if let Some(binding) = &resident.binding {
                self.bindings[resident.slot.page_index].get_or_insert_with(|| binding.clone());
            }
            self.frame_pins.insert(*key, entry);
        }
        true
    }

    pub(super) fn watch_capacity(&mut self) {
        self.capacity_blockers = Some(Vec::new());
    }

    fn record_capacity_blockers(&mut self) {
        let Some(blockers) = &mut self.capacity_blockers else {
            return;
        };
        let shared = &self.shared;
        // A later draw can use a slot that another window held at the miss.
        // Only this frame's pins at the time of the miss are excluded.
        blockers.extend(
            shared
                .allocator
                .lock()
                .unwrap()
                .clock
                .iter()
                .filter(|key| !self.frame_pins.contains_key(*key))
                .map(|key| Arc::downgrade(&shared.shard(key).read().unwrap().entries[key])),
        );
    }

    /// Register before dropping this frame's pins. The release checks both
    /// these blockers and any blockers released before registration.
    pub(super) fn notify_on_capacity(&mut self) {
        let Some(blockers) = self
            .capacity_blockers
            .take()
            .filter(|blockers| !blockers.is_empty())
        else {
            return;
        };
        let wait = Arc::new(CapacityWait {
            thread: std::thread::current(),
            blockers,
            ready: AtomicBool::new(false),
        });
        let mut waiters = self.shared.capacity_waiters.lock().unwrap();
        if !wait.wake_if_available() {
            waiters.retain(|waiter| waiter.strong_count() != 0);
            waiters.push(Arc::downgrade(&wait));
        }
        self.capacity_wait = Some(wait);
    }

    pub(super) fn capacity_ready(&self) -> bool {
        self.capacity_wait
            .as_ref()
            .is_some_and(|wait| wait.ready.load(Ordering::Acquire))
    }

    pub(super) fn cancel_capacity_wait(&mut self) {
        self.capacity_wait = None;
    }

    /// Release pins only after commands using this frame's slots are submitted.
    pub fn end_frame(&mut self) {
        if !self.frame_pins.is_empty() {
            let mut waiters = self.shared.capacity_waiters.lock().unwrap();
            self.frame_pins.clear();
            self.shared.releases.fetch_add(1, Ordering::Release);
            waiters.retain(|waiter| {
                waiter
                    .upgrade()
                    .is_some_and(|wait| !wait.wake_if_available())
            });
        }
        self.bindings.fill(None);
    }

    pub fn bind_group(
        &self,
        page_index: usize,
    ) -> Option<&wgpu::BindGroup> {
        self.bindings.get(page_index)?.as_ref()
    }

    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.shared.bind_group_layout
    }

    /// Look up a glyph in the cache or rasterize and upload on miss. Returns
    /// an error if the glyph is too large or the pinned working set has
    /// exhausted capacity. Existing frame slots stay valid.
    pub(super) fn ensure_cached(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font_system: &FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> Result<GlyphSlot, AtlasMiss> {
        let glyph = request.cache_key(font_system);
        let key = AtlasKey {
            context: font_system.raster_context(),
            glyph,
            drcs_id: if glyph.uses_downloaded_glyphs() {
                self.drcs_id
            } else {
                0
            },
        };
        if let Some(entry) = self.frame_pins.get(&key) {
            return Ok(entry.resident.get().unwrap().as_ref().unwrap().slot);
        }

        let shared = &self.shared;
        let entry = shared.pin(key)?;
        let resident = entry.resident.get_or_init(|| {
            let result = shared.populate(device, queue, font_system, request, key);
            if let Err(miss) = result {
                shared.record_miss(key, miss);
            }
            result
        });
        let resident = match resident {
            Ok(resident) => resident,
            Err(miss) => {
                if matches!(miss, AtlasMiss::Pinned) && !self.capacity_missed {
                    warn!("glyph atlas could not fit all visible glyphs");
                    self.capacity_missed = true;
                    self.record_capacity_blockers();
                }
                return Err(*miss);
            }
        };
        let slot = resident.slot;
        if let Some(binding) = &resident.binding {
            self.bindings[slot.page_index].get_or_insert_with(|| binding.clone());
        }
        self.frame_pins.insert(key, entry);
        Ok(slot)
    }
}

impl GlyphAtlasResources {
    fn populate(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font_system: &FontSystem,
        request: GlyphRasterRequest<'_>,
        key: AtlasKey,
    ) -> Result<Resident, AtlasMiss> {
        // Only the entry limit precludes every miss. When texture space runs
        // out, a smaller glyph may still fit without eviction.
        if self.full_at.load(Ordering::Acquire) == self.releases.load(Ordering::Acquire) {
            return Err(AtlasMiss::Pinned);
        }
        let glyph = request.rasterize(font_system);

        let dimensions = if glyph.width == 0 || glyph.height == 0 {
            None
        } else {
            let Some(dimensions) =
                GlyphDimensions::new(glyph.width, glyph.height, self.device_texture_limit)
            else {
                warn!(
                    "glyph {} too large for atlas page ({}x{})",
                    request.glyph_id, glyph.width, glyph.height
                );
                return Err(AtlasMiss::TooLarge);
            };
            Some(dimensions)
        };

        let mut slot = GlyphSlot {
            page_index: 0,
            bearing_x: glyph.bearing_x,
            bearing_y: glyph.bearing_y,
            ink_rows: None,
            is_color: glyph.is_color,
            alloc: None,
        };
        let mut atlas = self.allocator.lock().unwrap();
        if atlas.clock.len() == atlas.capacity && !atlas.evict_unused(self) {
            return Err(AtlasMiss::Pinned);
        }
        let upload = if let Some(dimensions) = dimensions {
            let tile = loop {
                if let Some(tile) = allocate_glyph(&mut atlas, device, dimensions) {
                    break tile;
                }
                if !atlas.evict_unused(self) {
                    return Err(AtlasMiss::Pinned);
                }
            };
            slot.page_index = tile.page_index;
            slot.alloc = Some(tile.alloc);
            let page = atlas.pages[tile.page_index].as_ref().unwrap();
            Some((page.texture.clone(), page.bind_group.clone(), tile.alloc))
        } else {
            None
        };
        atlas.clock.push_back(key);
        drop(atlas);

        // The initializer holds a pin until the write is queued. Other windows
        // can only observe the slot after OnceLock publishes the result.
        let binding = upload.map(|(texture, binding, alloc)| {
            upload_glyph(queue, &texture, &alloc, &glyph);
            if !key.glyph.is_drcs()
                || request
                    .drcs_context()
                    .is_some_and(|context| font41::drcs_fills_cell(context, request.glyph_id))
            {
                slot.ink_rows = glyph.ink_rows();
            }
            binding
        });
        Ok(Resident { slot, binding })
    }
}

#[derive(Clone, Copy)]
struct GlyphDimensions {
    width: u32,
    height: u32,
    page_width: u32,
    page_height: u32,
}

impl GlyphDimensions {
    fn new(
        width: u32,
        height: u32,
        device_limit: u32,
    ) -> Option<Self> {
        let width = width.checked_add(PADDING)?;
        let height = height.checked_add(PADDING)?;
        if width.max(height) > device_limit || pixel_count(width, height) > ATLAS_PIXEL_BUDGET {
            return None;
        }
        let standard_size = ATLAS_SIZE.min(device_limit);
        let (page_width, page_height) = if width.max(height) <= standard_size {
            (standard_size, standard_size)
        } else {
            let rounded = |axis: u32| {
                axis.checked_next_power_of_two()
                    .unwrap_or(device_limit)
                    .min(device_limit)
            };
            let (w, h) = (rounded(width), rounded(height));
            if pixel_count(w, h) <= ATLAS_PIXEL_BUDGET {
                (w, h)
            } else {
                (width, height)
            }
        };
        Some(Self {
            width,
            height,
            page_width,
            page_height,
        })
    }
}

fn pixel_count(
    width: u32,
    height: u32,
) -> u64 {
    u64::from(width) * u64::from(height)
}

#[derive(Clone, Copy)]
struct GlyphTile {
    page_index: usize,
    alloc: Allocation,
}

fn allocate_glyph(
    atlas: &mut Allocator,
    device: &wgpu::Device,
    dimensions: GlyphDimensions,
) -> Option<GlyphTile> {
    let GlyphDimensions {
        width,
        height,
        page_width,
        page_height,
    } = dimensions;
    let mut used_pixels = 0;
    let mut live_pages = 0;
    for (page_index, page) in atlas.pages.iter_mut().enumerate() {
        if let Some(page) = page {
            if let Some(alloc) = page.packer.allocate(width, height) {
                return Some(GlyphTile { page_index, alloc });
            }
            used_pixels += pixel_count(page.texture.width(), page.texture.height());
            live_pages += 1;
        }
    }

    let new_pixels = pixel_count(page_width, page_height);
    let pages_fit = |live_pages, used_pixels| {
        live_pages < atlas.page_limit && used_pixels + new_pixels <= ATLAS_PIXEL_BUDGET
    };
    for page in &mut atlas.pages {
        if pages_fit(live_pages, used_pixels) {
            break;
        }
        if let Some(existing) = page.as_ref().filter(|p| p.packer.is_empty()) {
            used_pixels -= pixel_count(existing.texture.width(), existing.texture.height());
            live_pages -= 1;
            *page = None;
        }
    }
    if !pages_fit(live_pages, used_pixels) {
        return None;
    }

    let page_index = atlas
        .pages
        .iter()
        .position(Option::is_none)
        .unwrap_or(atlas.pages.len());
    let mut page = create_page(
        device,
        &atlas.bind_group_layout,
        &atlas.sampler,
        page_index,
        page_width,
        page_height,
    );
    let alloc = page.packer.allocate(width, height)?;
    if page_index == atlas.pages.len() {
        atlas.pages.push(Some(page));
    } else {
        atlas.pages[page_index] = Some(page);
    }
    Some(GlyphTile { page_index, alloc })
}

fn create_page(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    page_index: usize,
    width: u32,
    height: u32,
) -> GlyphAtlasPage {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("glyph_atlas_page"),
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
    });

    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let size_buffer = wgpu::util::DeviceExt::create_buffer_init(
        device,
        &wgpu::util::BufferInitDescriptor {
            label: Some("glyph_atlas_size"),
            contents: bytemuck::cast_slice(&[width as f32, height as f32]),
            usage: wgpu::BufferUsages::UNIFORM,
        },
    );

    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph_atlas_page_bg"),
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
            wgpu::BindGroupEntry {
                binding: 2,
                resource: size_buffer.as_entire_binding(),
            },
        ],
    });

    tracing::debug!(page_index, "created glyph atlas page");

    GlyphAtlasPage {
        texture,
        bind_group,
        _size_buffer: size_buffer,
        packer: ShelfPacker::new_rect(width, height),
    }
}

fn free_slot(
    pages: &mut [Option<GlyphAtlasPage>],
    slot: &GlyphSlot,
) {
    if let Some(alloc) = slot.alloc
        && let Some(Some(page)) = pages.get_mut(slot.page_index)
    {
        page.packer.free(&alloc);
    }
}

fn upload_glyph(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    alloc: &Allocation,
    glyph: &RasterizedGlyph,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: alloc.x + X_OFFSET,
                y: alloc.y + Y_OFFSET,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        &glyph.bitmap,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(glyph.width * 4),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: glyph.width,
            height: glyph.height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::graphics_device;

    fn page_texture(
        atlas: &GlyphAtlas,
        slot: GlyphSlot,
    ) -> wgpu::Texture {
        atlas.shared.allocator.lock().unwrap().pages[slot.page_index]
            .as_ref()
            .unwrap()
            .texture
            .clone()
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn downloaded_glyphs_stay_distinct_while_windows_overlap() {
        let (device, queue) = graphics_device();
        let mut a = GlyphAtlas::new(&device);
        let mut b = GlyphAtlas::from_resources(a.shared.clone());
        a.shared.allocator.lock().unwrap().capacity = 2;
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let solid = downloadable_glyphs(255);
        let blank = downloadable_glyphs(0);
        a.begin_frame(1);
        b.begin_frame(2);
        let old = cache_glyph(&mut a, &device, &queue, &mut fonts, &solid, 0).unwrap();
        let new = cache_glyph(&mut b, &device, &queue, &mut fonts, &blank, 0).unwrap();
        assert_ne!(old.ink_rows, new.ink_rows);
        for id in [1, 2] {
            assert!(cache_glyph(&mut b, &device, &queue, &mut fonts, &blank, id).is_err());
        }
        let hit = cache_glyph(&mut a, &device, &queue, &mut fonts, &solid, 0).unwrap();
        assert_eq!(hit.ink_rows, old.ink_rows);
        drop(a);
        assert!(cache_glyph(&mut b, &device, &queue, &mut fonts, &blank, 1).is_ok());
        queue.submit([]);
        b.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn concurrent_windows_share_one_upload_and_release_pins_independently() {
        let (device, queue) = graphics_device();
        let shared = Arc::new(GlyphAtlasResources::new(&device));
        shared.allocator.lock().unwrap().capacity = 1;
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let shape = |fonts: &mut FontSystem, text: &str| {
            fonts
                .shape_row(&[text.into()], &[font41::attrs::CellAttrs::empty()])
                .remove(0)
        };
        let first = shape(&mut fonts, "H");
        let second = shape(&mut fonts, "X");
        let start = std::sync::Barrier::new(2);
        let render = |fonts: FontSystem, drcs| {
            let mut atlas = GlyphAtlas::from_resources(shared.clone());
            atlas.begin_frame(drcs);
            start.wait();
            let slot = atlas
                .ensure_cached(
                    &device,
                    &queue,
                    &fonts,
                    GlyphRasterRequest::unscaled(&first, [0; 3]),
                )
                .unwrap();
            assert!(atlas.bind_group(slot.page_index).is_some());
            atlas
        };
        let (mut a, mut b) = std::thread::scope(|scope| {
            let other = scope.spawn(|| render(FontSystem::new(None, 18.0, 1), 1));
            (render(fonts.fork(), 2), other.join().unwrap())
        });
        assert!(Arc::ptr_eq(
            a.frame_pins.values().next().unwrap(),
            b.frame_pins.values().next().unwrap()
        ));
        let scene = a.scene_glyphs();
        queue.submit([]);
        a.end_frame();
        assert!(a.pin_scene(&scene));
        assert!(a.bindings.iter().any(Option::is_some));
        a.end_frame();
        a.begin_frame(2);
        let request = GlyphRasterRequest::unscaled(&second, [0; 3]);
        assert!(matches!(
            a.ensure_cached(&device, &queue, &fonts, request),
            Err(AtlasMiss::Pinned)
        ));
        queue.submit([]);
        b.end_frame();
        assert!(a.ensure_cached(&device, &queue, &fonts, request).is_ok());
        assert!(!b.pin_scene(&scene));
        queue.submit([]);
        a.end_frame();
    }

    fn downloadable_glyphs(coverage: u8) -> font41::DrcsGlyphMap {
        Arc::new(
            (0..3)
                .map(|glyph_id| {
                    (
                        (font41::DrcsGeometryClass::Col80Line24, glyph_id),
                        font41::DrcsGlyphDef {
                            glyph_id,
                            width: 1,
                            height: 1,
                            full_cell: true,
                            pixels: vec![coverage],
                        },
                    )
                })
                .collect(),
        )
    }

    fn cache_glyph(
        atlas: &mut GlyphAtlas,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        fonts: &mut FontSystem,
        glyphs: &font41::DrcsGlyphMap,
        id: u16,
    ) -> Result<GlyphSlot, AtlasMiss> {
        let geometry = font41::DrcsGeometryClass::Col80Line24;
        let shaped = fonts.shape_row_with_drcs(
            &[font41::encode_drcs_cell(id).unwrap()],
            &[font41::attrs::CellAttrs::default()],
            Some(font41::DrcsContext { geometry, glyphs }),
        );
        let glyph = &shaped[0];
        atlas.ensure_cached(
            device,
            queue,
            fonts,
            GlyphRasterRequest {
                cells_wide: 1,
                drcs: Some(font41::DrcsContext { geometry, glyphs }),
                ..GlyphRasterRequest::unscaled(glyph, [0; 3])
            },
        )
    }

    #[test]
    fn oversized_page_dimensions_respect_device_and_texture_budget() {
        let wide = GlyphDimensions::new(1539, 69, 2048).unwrap();
        assert_eq!((wide.page_width, wide.page_height), (2048, 128));
        let tall = GlyphDimensions::new(69, 1539, 1600).unwrap();
        assert_eq!((tall.page_width, tall.page_height), (128, 1600));
        assert!(GlyphDimensions::new(1539, 69, 1539).is_none());
        assert!(GlyphDimensions::new(8192, 8192, 16384).is_none());
        assert!(GlyphDimensions::new(u32::MAX, 1, 16384).is_none());
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn bundled_three_em_dash_uses_an_oversized_page_without_replacing_pinned_glyphs() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        atlas.shared.allocator.lock().unwrap().page_limit = 1;
        let mut fonts = FontSystem::new(None, 256.0, 1);
        fonts.set_scale_factor(4.0);
        let attrs = [font41::attrs::CellAttrs::empty()];
        let dash = fonts.shape_row(&["\u{2e3b}".into()], &attrs).remove(0);
        let letter = fonts.shape_row(&["H".into()], &attrs).remove(0);
        let raster = GlyphRasterRequest::unscaled(&dash, [0; 3]).rasterize(&fonts);
        assert!(raster.width > ATLAS_SIZE);
        assert!(
            raster
                .bitmap
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        );

        let cache = |atlas: &mut GlyphAtlas, glyph: &font41::ShapedGlyph| {
            atlas.ensure_cached(
                &device,
                &queue,
                &fonts,
                GlyphRasterRequest::unscaled(glyph, [0; 3]),
            )
        };
        atlas.begin_frame(0);
        let letter_slot = cache(&mut atlas, &letter).unwrap();
        let page = page_texture(&atlas, letter_slot);
        assert_eq!((page.width(), page.height()), (ATLAS_SIZE, ATLAS_SIZE));
        assert!(matches!(cache(&mut atlas, &dash), Err(AtlasMiss::Pinned)));
        assert_eq!(
            cache(&mut atlas, &letter).unwrap().page_index,
            letter_slot.page_index
        );
        queue.submit([]);
        atlas.end_frame();

        atlas.begin_frame(0);
        let slot = cache(&mut atlas, &dash).unwrap();
        assert!(!slot.is_empty());
        assert_eq!(slot.ink_rows, raster.ink_rows());
        assert_eq!((slot.width(), slot.height()), (raster.width, raster.height));
        assert_eq!(
            (slot.bearing_x, slot.bearing_y),
            (raster.bearing_x, raster.bearing_y)
        );
        let page = page_texture(&atlas, slot);
        assert!(page.width() > ATLAS_SIZE);
        assert!(page.height() < ATLAS_SIZE);
        let hit = cache(&mut atlas, &dash).unwrap();
        assert_eq!(
            (hit.page_index, hit.x(), hit.y()),
            (slot.page_index, slot.x(), slot.y())
        );
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn terminal_atlas_distinguishes_raster_axes_and_reuses_double_height_halves() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::new(None, 20.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"H\r\n\x1b#6H\r\n\x1b#3H\r\n\x1b#4H");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        atlas.begin_frame(snap.drcs_generation);
        let [normal, wide, top, bottom] = [0, 1, 2, 3].map(|row| {
            let glyph = renderer41::text::collect_row_glyphs(
                &mut fonts,
                snap,
                &snap.rows[row as usize],
                row,
                1,
                None,
                false,
                false,
            )
            .remove(0);
            atlas
                .ensure_cached(&device, &queue, &fonts, glyph.raster_request(None))
                .unwrap()
        });
        let location = |slot: GlyphSlot| (slot.page_index, slot.x(), slot.y());
        assert_eq!(atlas.frame_pins.len(), 3);
        assert_ne!(location(normal), location(wide));
        assert_ne!(location(wide), location(top));
        assert_eq!(location(top), location(bottom));
        assert!(wide.width() > normal.width());
        assert_eq!(wide.height(), normal.height());
        assert!(top.height() > wide.height());
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn synthetic_bold_has_a_distinct_gpu_atlas_entry() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::new(None, 16.0, 2);
        let glyph = fonts
            .shape_row(&["H".into()], &[font41::attrs::CellAttrs::empty()])
            .remove(0);
        let mut lookup = |bold| {
            atlas
                .ensure_cached(
                    &device,
                    &queue,
                    &fonts,
                    GlyphRasterRequest {
                        cells_wide: 1,
                        synthetic_bold: bold,
                        ..GlyphRasterRequest::unscaled(&glyph, [0; 3])
                    },
                )
                .unwrap()
        };
        let location = |glyph: GlyphSlot| (glyph.page_index, glyph.x(), glyph.y());
        let regular = lookup(false);
        let bold = lookup(true);
        assert_ne!(location(regular), location(bold));
        assert!(bold.width() > regular.width());
        assert_eq!(location(regular), location(lookup(false)));
        assert_eq!(location(bold), location(lookup(true)));
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn pinned_texture_slots_survive_exhaustion_until_submission() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        atlas.shared.allocator.lock().unwrap().page_limit = 1;
        let mut fonts = FontSystem::new(None, 18.0, 1);
        fonts.set_cell_dimensions(600, 600).unwrap();
        let glyphs = downloadable_glyphs(255);
        atlas.begin_frame(1);
        let first = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        assert!(matches!(
            cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1),
            Err(AtlasMiss::Pinned)
        ));
        assert!(atlas.capacity_missed());
        let hit = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        assert_eq!(
            (hit.page_index, hit.x(), hit.y()),
            (first.page_index, first.x(), first.y())
        );
        queue.submit([]);
        atlas.end_frame();

        atlas.begin_frame(1);
        assert!(!atlas.capacity_missed());
        let next = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).unwrap();
        assert_eq!(
            (next.page_index, next.x(), next.y()),
            (first.page_index, first.x(), first.y())
        );
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn oversized_glyphs_are_cached_across_frames_and_windows() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::with_texture_limit(&device, 32);
        let mut competing = atlas.share_empty_with_capacity(1);
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let glyphs = downloadable_glyphs(255);
        competing.begin_frame(1);
        cache_glyph(&mut competing, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        let mut regular = fonts.fork();
        let mut waiter = GlyphAtlas::from_resources(atlas.shared.clone());

        fonts.set_cell_dimensions(64, 64).unwrap();
        atlas.begin_frame(1);
        assert!(matches!(
            cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0),
            Err(AtlasMiss::TooLarge)
        ));
        atlas.end_frame();

        // Once capacity is known to be pinned, a cold lookup skips rasterizing.
        // The cached size failure must still win in both windows.
        assert!(matches!(
            cache_glyph(&mut competing, &device, &queue, &mut regular, &glyphs, 2),
            Err(AtlasMiss::Pinned)
        ));
        for window in [&mut atlas, &mut waiter] {
            window.begin_frame(1);
            assert!(matches!(
                cache_glyph(window, &device, &queue, &mut fonts, &glyphs, 0),
                Err(AtlasMiss::TooLarge)
            ));
            assert!(!window.capacity_missed());
        }
        waiter.begin_frame(2);
        assert!(matches!(
            cache_glyph(&mut waiter, &device, &queue, &mut fonts, &glyphs, 0),
            Err(AtlasMiss::Pinned)
        ));
        queue.submit([]);
        competing.end_frame();
        waiter.begin_frame(1);
        assert!(cache_glyph(&mut waiter, &device, &queue, &mut regular, &glyphs, 2).is_ok());
        queue.submit([]);
        waiter.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn oversized_glyph_cache_evicts_old_keys_without_using_resident_slots() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::with_texture_limit(&device, 32);
        let mut fonts = FontSystem::new(None, 18.0, 1);
        fonts.set_cell_dimensions(64, 64).unwrap();
        let glyphs = downloadable_glyphs(255);
        for generation in 1..=(SHARD_COUNT * OVERSIZED_PER_SHARD + 1) as u64 {
            atlas.begin_frame(generation);
            assert!(matches!(
                cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0),
                Err(AtlasMiss::TooLarge)
            ));
        }
        let mut retained = 0;
        for shard in &atlas.shared.shards {
            let shard = shard.read().unwrap();
            assert!(shard.entries.is_empty());
            assert!(shard.oversized.len() <= OVERSIZED_PER_SHARD);
            retained += shard.oversized.len();
        }
        assert!(retained <= SHARD_COUNT * OVERSIZED_PER_SHARD);
        assert!(atlas.shared.allocator.lock().unwrap().clock.is_empty());
        assert!(atlas.frame_pins.is_empty());
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn registered_color_glyphs_pin_a_slot_per_foreground() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::embedded(16., 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(terminal41::test_support::FOREGROUND_SQUARE);
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        atlas.begin_frame(snap.drcs_generation);
        let ctx = font41::DrcsContext {
            geometry: font41::DrcsGeometryClass::Col80Line24,
            glyphs: &snap.drcs_glyphs,
        };
        let row = fonts.shape_row_with_drcs(
            &["\u{100000}".into()],
            &[font41::attrs::CellAttrs::empty()],
            Some(ctx),
        );
        for rgb in [[255, 0, 0], [0, 0, 255], [255, 0, 0]] {
            let request = GlyphRasterRequest {
                drcs: Some(ctx),
                ..GlyphRasterRequest::unscaled(&row[0], rgb)
            };
            let slot = atlas
                .ensure_cached(&device, &queue, &fonts, request)
                .unwrap();
            assert!(slot.is_color && !slot.is_empty());
        }
        assert_eq!(atlas.frame_pins.len(), 2);
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn a_terminal_snapshot_refreshes_a_glyph_already_on_screen() {
        use terminal41::test_support::TestTerm;

        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let mut terminal = TestTerm::new_80x24();
        terminal.process(b"\x1bP1;0;1;6;0;2;16;0{ @~~~~~~\x1b\\\x1b( @!");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
        let before = output.read().clone();
        atlas.begin_frame(before.drcs_generation);
        let old = cache_glyph(
            &mut atlas,
            &device,
            &queue,
            &mut fonts,
            &before.drcs_glyphs,
            0,
        )
        .unwrap();
        queue.submit([]);
        atlas.end_frame();

        terminal.process(b"\x1bP1;0;1;6;0;2;16;0{ @??????\x1b\\");
        terminal41::publish_terminal_snapshot(&mut terminal.inner, &mut publisher);
        let after = output.read();
        assert_eq!(after.rows[0].cells, before.rows[0].cells);
        assert_ne!(after.drcs_generation, before.drcs_generation);
        atlas.begin_frame(after.drcs_generation);
        let new = cache_glyph(
            &mut atlas,
            &device,
            &queue,
            &mut fonts,
            &after.drcs_glyphs,
            0,
        )
        .unwrap();
        assert_ne!(old.ink_rows, new.ink_rows);
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn cache_capacity_keeps_hits_pinned_and_replacements_invalidate() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        atlas.shared.allocator.lock().unwrap().capacity = 2;
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let glyphs = downloadable_glyphs(255);
        atlas.begin_frame(1);
        atlas.watch_capacity();
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).unwrap();
        assert!(cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 2).is_err());
        queue.submit([]);
        atlas.notify_on_capacity();
        atlas.end_frame();
        assert!(!atlas.capacity_ready());

        atlas.begin_frame(1);
        let hit = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 2).unwrap();
        assert!(cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).is_err());
        let still_pinned =
            cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        assert_eq!((hit.x(), hit.y()), (still_pinned.x(), still_pinned.y()));
        queue.submit([]);
        atlas.end_frame();

        let replacement = downloadable_glyphs(0);
        atlas.begin_frame(2);
        let new = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &replacement, 0).unwrap();
        assert_ne!(hit.ink_rows, new.ink_rows);
        queue.submit([]);
        atlas.end_frame();

        fonts.set_scale_factor(2.0);
        atlas.begin_frame(2);
        let scaled = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &replacement, 0).unwrap();
        assert!(scaled.width() > new.width());
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn releasing_the_last_foreign_pin_wakes_a_waiting_frame() {
        let (device, queue) = graphics_device();
        let mut first = GlyphAtlas::new(&device);
        let mut second = first.share_empty_with_capacity(1);
        let mut waiting = GlyphAtlas::from_resources(first.shared.clone());
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let glyphs = downloadable_glyphs(255);
        for atlas in [&mut first, &mut second] {
            atlas.begin_frame(1);
            cache_glyph(atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        }
        queue.submit([]);

        let (registered, registration) = std::sync::mpsc::channel();
        let (repaint, repainted) = std::sync::mpsc::channel();
        let host = std::thread::spawn(move || {
            waiting.begin_frame(1);
            waiting.watch_capacity();
            assert!(cache_glyph(&mut waiting, &device, &queue, &mut fonts, &glyphs, 1).is_err());
            waiting.notify_on_capacity();
            waiting.end_frame();
            registered
                .send(waiting.capacity_wait.as_ref().unwrap().clone())
                .unwrap();
            while !waiting.capacity_ready() {
                std::thread::park();
            }
            waiting.begin_frame(1);
            assert!(cache_glyph(&mut waiting, &device, &queue, &mut fonts, &glyphs, 1).is_ok());
            queue.submit([]);
            waiting.end_frame();
            repaint.send(()).unwrap();
        });
        let timeout = std::time::Duration::from_secs(5);
        let wait = registration.recv_timeout(timeout).unwrap();
        first.end_frame();
        assert!(!wait.ready.load(Ordering::Acquire));
        second.end_frame();
        repainted.recv_timeout(timeout).unwrap();
        host.join().unwrap();
    }
}
