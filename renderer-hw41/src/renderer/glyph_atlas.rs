//! Glyph atlas: lazily created texture pages packed with
//! rasterized glyphs, each backed by a [`ShelfPacker`] and a shared LRU cache
//! (`evictor::Lru`).
//!
//! Two separate resources constrain the atlas: currently-created pages (which
//! can fill up even with the cache well under capacity) and the cache's own
//! entry limit. Only entries unused by the current frame may be evicted.
//! When the frame exceeds either limit, additional glyphs are omitted and a
//! warning is logged. Returned slots stay valid until the frame is submitted.

use std::collections::HashSet;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;

use evictor::Lru;
use font41::FontSystem;
use font41::RasterizedGlyph;

use crate::renderer::shelf::Allocation;
use crate::renderer::shelf::ShelfPacker;

const ATLAS_SIZE: u32 = 1024;
const MAX_ATLAS_PAGES: usize = 16;
const ATLAS_PIXEL_BUDGET: u64 = MAX_ATLAS_PAGES as u64 * ATLAS_SIZE as u64 * ATLAS_SIZE as u64;
const CACHE_CAPACITY: usize = 16384;
const PADDING: u32 = 4;
const X_OFFSET: u32 = PADDING / 2;
const Y_OFFSET: u32 = PADDING / 2;

/// `(font_index, glyph_id, cells_wide, synthetic_bold, drcs_geometry)`. Cluster
/// span is part of the key because colour rasterisers size their output to the
/// cluster's visual footprint - the same `glyph_id` rendered at width 1
/// versus width 2 yields different bitmaps. The trailing bool distinguishes
/// the synthetic-bold variant of a colour glyph (dilated coverage) from
/// the unmodified raster. The foreground is part of the key for COLR
/// fonts, where a glyph paint can use the resolved text color.
pub type GlyphKey = (
    usize,
    u16,
    u8,
    bool,
    Option<font41::DrcsGeometryClass>,
    Option<[u8; 3]>,
    u32,
    [u32; 2],
);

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
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pages: Vec<Option<GlyphAtlasPage>>,
    cache: Lru<GlyphKey, GlyphSlot>,
    frame_pins: HashSet<GlyphKey>,
    eviction_candidates: Option<Vec<GlyphKey>>,
    font_generation: u64,
    drcs_glyphs: Option<font41::DrcsGlyphMap>,
    device_texture_limit: u32,
    page_limit: usize,
    overflow_reported: bool,
    generation: u64,
}

pub(super) struct GlyphAtlasResources {
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    device_texture_limit: u32,
}

impl GlyphAtlasResources {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph_atlas_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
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
            bind_group_layout,
            sampler,
            device_texture_limit: device.limits().max_texture_dimension_2d,
        }
    }
}

impl GlyphAtlas {
    #[cfg(test)]
    pub fn new(device: &wgpu::Device) -> Self {
        Self::from_resources(GlyphAtlasResources::new(device))
    }

    pub(super) fn from_resources(resources: GlyphAtlasResources) -> Self {
        Self {
            bind_group_layout: resources.bind_group_layout,
            sampler: resources.sampler,
            pages: Vec::new(),
            cache: Lru::new(NonZeroUsize::new(CACHE_CAPACITY).unwrap()),
            frame_pins: HashSet::new(),
            eviction_candidates: None,
            font_generation: 0,
            drcs_glyphs: None,
            device_texture_limit: resources.device_texture_limit,
            page_limit: MAX_ATLAS_PAGES,
            overflow_reported: false,
            generation: 0,
        }
    }

    /// Discard all cached glyphs. Called when the DPI scale factor changes
    /// so every glyph is re-rasterized at the new resolution.
    pub fn clear(&mut self) {
        assert!(
            self.frame_pins.is_empty(),
            "cannot clear glyphs referenced by an unfinished frame"
        );
        self.cache = Lru::new(NonZeroUsize::new(self.cache.capacity()).unwrap());
        self.pages.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Pin every slot returned during this frame until submission. Font and
    /// DRCS replacements invalidate rasters even when their dimensions match.
    pub fn begin_frame(
        &mut self,
        font_generation: u64,
        glyphs: &font41::DrcsGlyphMap,
    ) {
        assert!(
            self.frame_pins.is_empty(),
            "previous glyph frame was not submitted"
        );
        if self.font_generation != font_generation {
            self.clear();
            self.font_generation = font_generation;
        } else if self.drcs_glyphs.as_ref().is_none_or(|previous| {
            !(Arc::ptr_eq(previous, glyphs) || previous.is_empty() && glyphs.is_empty())
        }) {
            let outdated: Vec<_> = self
                .cache
                .keys()
                .filter(|key| key.0 == font41::DRCS_FONT_INDEX)
                .copied()
                .collect();
            for key in outdated {
                if let Some(slot) = self.cache.remove(&key) {
                    free_slot(&mut self.pages, &slot);
                    self.generation = self.generation.wrapping_add(1);
                }
            }
        }
        self.drcs_glyphs = Some(glyphs.clone());
        self.overflow_reported = false;
        self.eviction_candidates = None;
    }

    /// Release pins only after commands using this frame's slots are submitted.
    pub fn end_frame(&mut self) {
        self.frame_pins.clear();
    }

    fn evict_unused(&mut self) -> bool {
        if self.frame_pins.len() == self.cache.len() {
            return false;
        }
        let candidates = self.eviction_candidates.get_or_insert_with(|| {
            let mut candidates: Vec<_> = self
                .cache
                .keys()
                .filter(|key| !self.frame_pins.contains(key))
                .copied()
                .collect();
            candidates.reverse();
            candidates
        });
        let key =
            std::iter::from_fn(|| candidates.pop()).find(|key| !self.frame_pins.contains(key));
        let Some(slot) = key.and_then(|key| self.cache.remove(&key)) else {
            return false;
        };
        free_slot(&mut self.pages, &slot);
        self.generation = self.generation.wrapping_add(1);
        true
    }

    fn report_full_frame(&mut self) {
        if !self.overflow_reported {
            warn!("glyph atlas frame capacity exceeded; omitting additional glyphs");
            self.overflow_reported = true;
        }
    }

    #[cfg(test)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn bind_group(
        &self,
        page_index: usize,
    ) -> Option<&wgpu::BindGroup> {
        self.pages
            .get(page_index)?
            .as_ref()
            .map(|page| &page.bind_group)
    }

    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.bind_group_layout
    }

    /// Look up a glyph in the cache or rasterize and upload on miss. Returns
    /// `None` if the glyph is too large or the frame's pinned working set has
    /// exhausted the entry or texture capacity. Existing frame slots stay
    /// valid.
    ///
    /// Set `synthetic_bold` to thicken the raster when the caller needs bold
    /// text and shaping could not select a bold face.
    pub fn ensure_cached(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font_system: &FontSystem,
        font_index: usize,
        glyph_id: u16,
        cells_wide: u8,
        synthetic_bold: bool,
        drcs: Option<(font41::DrcsGeometryClass, font41::DrcsGlyphMap)>,
        foreground: [u8; 3],
        x_scale: f32,
    ) -> Option<GlyphSlot> {
        self.ensure_cached_with_scale(
            device,
            queue,
            font_system,
            font_index,
            glyph_id,
            cells_wide,
            synthetic_bold,
            drcs,
            foreground,
            x_scale,
            [1.0, 1.0],
        )
    }

    pub fn ensure_cached_with_scale(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font_system: &FontSystem,
        font_index: usize,
        glyph_id: u16,
        cells_wide: u8,
        synthetic_bold: bool,
        drcs: Option<(font41::DrcsGeometryClass, font41::DrcsGlyphMap)>,
        foreground: [u8; 3],
        x_scale: f32,
        raster_scale: [f32; 2],
    ) -> Option<GlyphSlot> {
        let drcs = drcs.filter(|_| font_index == font41::DRCS_FONT_INDEX);
        let key = (
            font_index,
            glyph_id,
            cells_wide,
            synthetic_bold,
            drcs.as_ref().map(|(g, _)| *g),
            font_system.colr_foreground(font_index, foreground),
            x_scale.to_bits(),
            raster_scale.map(f32::to_bits),
        );

        if let Some(slot) = self.cache.get(&key).copied() {
            self.frame_pins.insert(key);
            return Some(slot);
        }

        if self.cache.len() >= self.cache.capacity() && !self.evict_unused() {
            self.report_full_frame();
            return None;
        }

        let context = drcs.as_ref().map(|(geometry, glyphs)| font41::DrcsContext {
            geometry: *geometry,
            glyphs,
        });
        let glyph = font_system.rasterize_styled_glyph_with_scale(
            font_index,
            glyph_id,
            cells_wide as u32,
            context,
            foreground,
            synthetic_bold,
            x_scale,
            raster_scale,
        );

        let dimensions = if glyph.width == 0 || glyph.height == 0 {
            None
        } else {
            let Some(dimensions) =
                GlyphDimensions::new(glyph.width, glyph.height, self.device_texture_limit)
            else {
                warn!(
                    "glyph {glyph_id} too large for atlas page ({}x{})",
                    glyph.width, glyph.height
                );
                return None;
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
        if let Some(dimensions) = dimensions {
            let tile = loop {
                if let Some(tile) = allocate_glyph(self, device, dimensions) {
                    break tile;
                }
                if !self.evict_unused() {
                    self.report_full_frame();
                    return None;
                }
            };
            upload_glyph(
                queue,
                &self.pages[tile.page_index].as_ref().unwrap().texture,
                &tile.alloc,
                &glyph,
            );
            slot.page_index = tile.page_index;
            slot.alloc = Some(tile.alloc);
            if font_index != font41::DRCS_FONT_INDEX
                || context.is_some_and(|context| font41::drcs_fills_cell(context, glyph_id))
            {
                slot.ink_rows = glyph.ink_rows();
            }
        }
        if release_evicted(&mut self.pages, self.cache.insert(key, slot)) {
            self.generation = self.generation.wrapping_add(1);
        }
        self.frame_pins.insert(key);
        Some(slot)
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
    atlas: &mut GlyphAtlas,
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

/// Return the packer region owned by a cache entry that `insert()` just
/// evicted, if any. Empty-glyph slots carry no allocation.
fn release_evicted(
    pages: &mut [Option<GlyphAtlasPage>],
    evicted: Option<GlyphSlot>,
) -> bool {
    if let Some(slot) = evicted {
        free_slot(pages, &slot);
        true
    } else {
        false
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
    use std::collections::HashMap;

    use super::*;
    use crate::graphics_device;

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
                .collect::<HashMap<_, _>>(),
        )
    }

    fn cache_glyph(
        atlas: &mut GlyphAtlas,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        fonts: &mut FontSystem,
        glyphs: &font41::DrcsGlyphMap,
        id: u16,
    ) -> Option<GlyphSlot> {
        let geometry = font41::DrcsGeometryClass::Col80Line24;
        let shaped = fonts.shape_row_with_drcs(
            &[smol_str::SmolStr::new(
                font41::encode_drcs_char(id).unwrap().to_string(),
            )],
            &[font41::attrs::CellAttrs::default()],
            Some(font41::DrcsContext { geometry, glyphs }),
        );
        let glyph = &shaped[0];
        atlas.ensure_cached(
            device,
            queue,
            fonts,
            glyph.font_index,
            glyph.glyph_id,
            1,
            false,
            Some((geometry, glyphs.clone())),
            [0; 3],
            glyph.x_scale,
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
        atlas.page_limit = 1;
        let mut fonts = FontSystem::new(None, 256.0, 1);
        fonts.set_scale_factor(4.0);
        let attrs = [font41::attrs::CellAttrs::empty()];
        let dash = fonts.shape_row(&["\u{2e3b}".into()], &attrs).remove(0);
        let letter = fonts.shape_row(&["H".into()], &attrs).remove(0);
        let raster = fonts.rasterize_glyph(dash.font_index, dash.glyph_id, dash.cells_wide.into());
        assert!(raster.width > ATLAS_SIZE);
        assert!(
            raster
                .bitmap
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        );

        let glyphs = Arc::default();
        let cache = |atlas: &mut GlyphAtlas, glyph: &font41::ShapedGlyph| {
            atlas.ensure_cached(
                &device,
                &queue,
                &fonts,
                glyph.font_index,
                glyph.glyph_id,
                glyph.cells_wide,
                false,
                None,
                [0; 3],
                glyph.x_scale,
            )
        };
        atlas.begin_frame(fonts.font_generation(), &glyphs);
        let letter_slot = cache(&mut atlas, &letter).unwrap();
        let page = atlas.pages[letter_slot.page_index].as_ref().unwrap();
        assert_eq!(
            (page.texture.width(), page.texture.height()),
            (ATLAS_SIZE, ATLAS_SIZE)
        );
        assert!(cache(&mut atlas, &dash).is_none());
        assert_eq!(
            cache(&mut atlas, &letter).unwrap().page_index,
            letter_slot.page_index
        );
        queue.submit([]);
        atlas.end_frame();

        atlas.begin_frame(fonts.font_generation(), &glyphs);
        let slot = cache(&mut atlas, &dash).unwrap();
        assert!(!slot.is_empty());
        assert_eq!(slot.ink_rows, raster.ink_rows());
        assert_eq!((slot.width(), slot.height()), (raster.width, raster.height));
        assert_eq!(
            (slot.bearing_x, slot.bearing_y),
            (raster.bearing_x, raster.bearing_y)
        );
        let page = atlas.pages[slot.page_index].as_ref().unwrap();
        assert!(page.texture.width() > ATLAS_SIZE);
        assert!(page.texture.height() < ATLAS_SIZE);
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
        atlas.begin_frame(fonts.font_generation(), &snap.drcs_glyphs);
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
                .ensure_cached_with_scale(
                    &device,
                    &queue,
                    &fonts,
                    glyph.font_index,
                    glyph.glyph_id,
                    glyph.cells_wide,
                    glyph.synth_bold,
                    None,
                    [glyph.fg.red, glyph.fg.green, glyph.fg.blue],
                    glyph.x_scale,
                    glyph.raster_scale(),
                )
                .unwrap()
        });
        let location = |slot: GlyphSlot| (slot.page_index, slot.x(), slot.y());
        assert_eq!(atlas.cache.len(), 3);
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
                    glyph.font_index,
                    glyph.glyph_id,
                    1,
                    bold,
                    None,
                    [0; 3],
                    glyph.x_scale,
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
        atlas.page_limit = 1;
        let mut fonts = FontSystem::new(None, 18.0, 1);
        fonts.cell_width = 600;
        fonts.cell_height = 600;
        let glyphs = downloadable_glyphs(255);
        atlas.begin_frame(fonts.font_generation(), &glyphs);
        let first = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        let generation = atlas.generation();
        assert!(cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).is_none());
        let hit = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        assert_eq!(
            (hit.page_index, hit.x(), hit.y()),
            (first.page_index, first.x(), first.y())
        );
        assert_eq!(atlas.generation(), generation);
        queue.submit([]);
        atlas.end_frame();

        atlas.begin_frame(fonts.font_generation(), &glyphs);
        let next = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).unwrap();
        assert_eq!(
            (next.page_index, next.x(), next.y()),
            (first.page_index, first.x(), first.y())
        );
        assert_ne!(atlas.generation(), generation);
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
        atlas.begin_frame(fonts.font_generation(), &before.drcs_glyphs);
        cache_glyph(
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
        let generation = atlas.generation();

        terminal.process(b"\x1bP1;0;1;6;0;2;16;0{ @??????\x1b\\");
        terminal41::publish_terminal_snapshot(&mut terminal.inner, &mut publisher);
        let after = output.read();
        assert_eq!(after.rows[0].cells, before.rows[0].cells);
        assert_ne!(after.drcs_generation, before.drcs_generation);
        atlas.begin_frame(fonts.font_generation(), &after.drcs_glyphs);
        assert_ne!(atlas.generation(), generation);
        cache_glyph(
            &mut atlas,
            &device,
            &queue,
            &mut fonts,
            &after.drcs_glyphs,
            0,
        )
        .unwrap();
        queue.submit([]);
        atlas.end_frame();
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn cache_capacity_keeps_hits_pinned_and_replacements_invalidate() {
        let (device, queue) = graphics_device();
        let mut atlas = GlyphAtlas::new(&device);
        atlas.cache = Lru::new(NonZeroUsize::new(2).unwrap());
        let mut fonts = FontSystem::new(None, 18.0, 1);
        let glyphs = downloadable_glyphs(255);
        atlas.begin_frame(fonts.font_generation(), &glyphs);
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).unwrap();
        assert!(cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 2).is_none());
        queue.submit([]);
        atlas.end_frame();

        atlas.begin_frame(fonts.font_generation(), &glyphs);
        let hit = cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 2).unwrap();
        assert!(cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 1).is_none());
        let still_pinned =
            cache_glyph(&mut atlas, &device, &queue, &mut fonts, &glyphs, 0).unwrap();
        assert_eq!((hit.x(), hit.y()), (still_pinned.x(), still_pinned.y()));
        queue.submit([]);
        atlas.end_frame();

        let generation = atlas.generation();
        let replacement = downloadable_glyphs(0);
        atlas.begin_frame(fonts.font_generation(), &replacement);
        assert_ne!(atlas.generation(), generation);
        assert!(atlas.cache.is_empty());
        cache_glyph(&mut atlas, &device, &queue, &mut fonts, &replacement, 0).unwrap();
        queue.submit([]);
        atlas.end_frame();

        let generation = atlas.generation();
        atlas.begin_frame(fonts.font_generation() + 1, &replacement);
        assert_ne!(atlas.generation(), generation);
        assert!(atlas.cache.is_empty());
        atlas.end_frame();

        let empty_tab = Arc::new(HashMap::new());
        atlas.begin_frame(fonts.font_generation() + 1, &empty_tab);
        let generation = atlas.generation();
        atlas.end_frame();
        let another_empty_tab = Arc::new(HashMap::new());
        atlas.begin_frame(fonts.font_generation() + 1, &another_empty_tab);
        assert_eq!(atlas.generation(), generation);
        atlas.end_frame();
    }
}
