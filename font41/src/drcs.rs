use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use smol_str::SmolStr;
use smol_str::SmolStrBuilder;

use crate::RasterizedGlyph;

/// Sentinel font index used for DRCS glyphs in shaped output.
pub const FONT_INDEX: usize = usize::MAX - 1;
/// Number of glyph slots in one DEC DRCS character set.
pub const GLYPHS_PER_SET: u16 = 128;
const PUA_BASE: u32 = 0xF0000;
// NUL cannot enter a cell through terminal text or an OSC 66 payload, so
// literal private-use text cannot be mistaken for a downloaded glyph.
const CELL_SUFFIX: char = '\0';

/// Terminal geometry class used when selecting a DRCS glyph variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeometryClass {
    /// 80 columns by 24 lines.
    Col80Line24,
    /// 132 columns by 24 lines.
    Col132Line24,
    /// 80 columns by 36 lines.
    Col80Line36,
    /// 132 columns by 36 lines.
    Col132Line36,
    /// 80 columns by 48 lines.
    Col80Line48,
    /// 132 columns by 48 lines.
    Col132Line48,
}

/// One DRCS glyph definition decoded from the terminal protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphDef {
    /// Glyph id within the loaded DRCS set.
    pub glyph_id: u16,
    /// Source glyph width in pixels.
    pub width: u8,
    /// Source glyph height in pixels.
    pub height: u8,
    /// Whether the glyph should scale to the full terminal cell.
    pub full_cell: bool,
    /// Source bitmap coverage, one byte per source pixel.
    pub pixels: Vec<u8>,
}

/// Shared map of DRCS glyph definitions keyed by geometry and glyph id.
pub type GlyphMap = Arc<GlyphTable>;

type Key = (GeometryClass, u16);
type Buffer = HashMap<Key, Arc<GlyphDef>>;

/// Snapshots share unchanged buffers and individual glyphs within edited
/// buffers.
#[derive(Debug, Clone, Default)]
pub struct GlyphTable {
    buffers: Vec<Option<Arc<Buffer>>>,
    // DEC uses 256 sets of 128 slots. The upper half of the renderer's
    // u16 id space is available for APC glyphs.
    glossary: HashMap<crate::glyph::Slot, Arc<crate::glyph::Glyph>>,
}

impl GlyphTable {
    pub fn registration(
        &self,
        slot: crate::glyph::Slot,
    ) -> Option<&crate::glyph::Glyph> {
        self.glossary.get(&slot).map(Arc::as_ref)
    }

    pub fn register(
        &mut self,
        slot: crate::glyph::Slot,
        glyph: crate::glyph::Glyph,
    ) {
        self.glossary.insert(slot, Arc::new(glyph));
    }

    pub fn clear_registration(
        &mut self,
        slot: Option<crate::glyph::Slot>,
    ) {
        if let Some(slot) = slot {
            self.glossary.remove(&slot);
        } else {
            self.glossary.clear();
        }
    }

    fn buffer(
        &self,
        index: usize,
    ) -> Option<&Buffer> {
        self.buffers.get(index)?.as_deref()
    }

    pub fn get(
        &self,
        key: &Key,
    ) -> Option<&GlyphDef> {
        self.buffer(usize::from(key.1 / GLYPHS_PER_SET))?
            .get(key)
            .map(Arc::as_ref)
    }

    pub fn contains_key(
        &self,
        key: &Key,
    ) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.buffers
            .iter()
            .flatten()
            .map(|buffer| buffer.len())
            .sum::<usize>()
            + self.glossary.len()
    }

    pub fn is_empty(&self) -> bool {
        self.glossary.is_empty() && self.buffers.iter().all(Option::is_none)
    }

    pub fn keys(&self) -> impl Iterator<Item = &Key> {
        self.buffers
            .iter()
            .flatten()
            .flat_map(|buffer| buffer.keys())
    }

    pub fn buffer_glyphs(
        &self,
        id: u8,
    ) -> impl Iterator<Item = (&Key, &GlyphDef)> {
        self.buffer(usize::from(id))
            .into_iter()
            .flatten()
            .map(|(key, glyph)| (key, glyph.as_ref()))
    }

    pub fn insert(
        &mut self,
        key: Key,
        glyph: GlyphDef,
    ) {
        let index = usize::from(key.1 / GLYPHS_PER_SET);
        if index >= self.buffers.len() {
            self.buffers.resize(index + 1, None);
        }
        let buffer = self.buffers[index].get_or_insert_with(Arc::default);
        Arc::make_mut(buffer).insert(key, Arc::new(glyph));
    }

    /// Erase one geometry, or the complete buffer when geometry is absent.
    pub fn erase(
        &mut self,
        id: u8,
        geometry: Option<GeometryClass>,
    ) {
        let Some(slot) = self.buffers.get_mut(usize::from(id)) else {
            return;
        };
        if let (Some(buffer), Some(geometry)) = (slot.as_mut(), geometry) {
            let glyphs = Arc::make_mut(buffer);
            glyphs.retain(|key, _| key.0 != geometry);
            if !glyphs.is_empty() {
                glyphs.shrink_to_fit();
                return;
            }
        }
        *slot = None;
    }
}

impl std::ops::Index<&Key> for GlyphTable {
    type Output = GlyphDef;

    fn index(
        &self,
        key: &Key,
    ) -> &GlyphDef {
        self.get(key).expect("missing DRCS glyph")
    }
}

impl FromIterator<(Key, GlyphDef)> for GlyphTable {
    fn from_iter<T: IntoIterator<Item = (Key, GlyphDef)>>(iter: T) -> Self {
        let mut table = Self::default();
        for (key, glyph) in iter {
            table.insert(key, glyph);
        }
        table
    }
}

/// Session-local downloadable fonts used by one shaping or rasterization call.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    pub geometry: GeometryClass,
    pub glyphs: &'a GlyphMap,
}

pub fn fills_cell(
    context: Context<'_>,
    glyph_id: u16,
) -> bool {
    crate::glyph::Slot::from_id(glyph_id).is_some()
        || resolve_glyph(context.glyphs, context.geometry, glyph_id)
            .is_some_and(|glyph| glyph.full_cell)
}

/// Encode the private-use scalar that identifies a slot within a DRCS cell.
/// Use [`encode_cell`] to construct a cell for shaping.
pub fn encode_char(glyph_id: u16) -> Option<char> {
    char::from_u32(PUA_BASE + glyph_id as u32)
}

/// Encode a slot written through a designated downloadable character set.
pub fn encode_cell(glyph_id: u16) -> Option<SmolStr> {
    let mut cell = SmolStrBuilder::new();
    cell.push(encode_char(glyph_id)?);
    cell.push(CELL_SUFFIX);
    Some(cell.finish())
}

pub fn decode_cell(cell: &str) -> Option<u16> {
    let mut chars = cell.strip_suffix(CELL_SUFFIX)?.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let cp = ch as u32;
    if !(PUA_BASE..PUA_BASE + (u16::MAX as u32) + 1).contains(&cp) {
        return None;
    }
    Some((cp - PUA_BASE) as u16)
}

/// Strip the marker from a downloaded cell before copying or searching its
/// text.
pub fn cell_text(cell: &str) -> &str {
    if decode_cell(cell).is_some() {
        return &cell[..cell.len() - CELL_SUFFIX.len_utf8()];
    }
    cell
}

pub(crate) fn is_defined(
    context: Context<'_>,
    glyph_id: u16,
) -> bool {
    resolve_glyph(context.glyphs, context.geometry, glyph_id).is_some()
}

pub fn rasterize(
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    ascent: f32,
    context: Option<Context<'_>>,
) -> RasterizedGlyph {
    let Some(context) = context else {
        return empty();
    };
    let Some(glyph) = resolve_glyph(context.glyphs, context.geometry, glyph_id) else {
        return empty();
    };

    let gw = glyph.width.max(1) as u32;
    let gh = glyph.height.max(1) as u32;
    let target_w = if glyph.full_cell {
        cell_width.max(gw)
    } else {
        gw.min(cell_width.max(1))
    };
    let target_h = if glyph.full_cell {
        cell_height.max(gh)
    } else {
        gh.min(cell_height.max(1))
    };

    let draw_w = target_w.min(cell_width.max(1));
    let draw_h = target_h.min(cell_height.max(1));
    let offset_x = ((cell_width.max(draw_w) - draw_w) / 2) as i32;
    let offset_y = ((cell_height.max(draw_h) - draw_h) / 2) as i32;
    let mut bitmap = vec![0u8; (draw_w * draw_h * 4) as usize];

    for y in 0..draw_h {
        let src_rows = source_span(y, gh, draw_h);
        for x in 0..draw_w {
            let src_cols = source_span(x, gw, draw_w);
            let has_ink = src_rows.clone().any(|src_y| {
                src_cols.clone().any(|src_x| {
                    let src_idx = (src_y * gw + src_x) as usize;
                    glyph.pixels.get(src_idx).copied().unwrap_or(0) != 0
                })
            });
            if has_ink {
                let dst_idx = ((y * draw_w + x) * 4) as usize;
                bitmap[dst_idx + 3] = 255;
            }
        }
    }

    RasterizedGlyph {
        bitmap,
        width: draw_w,
        height: draw_h,
        bearing_x: offset_x,
        bearing_y: ascent.floor() as i32 - offset_y,
        is_color: false,
    }
}

fn source_span(
    position: u32,
    source_len: u32,
    target_len: u32,
) -> Range<u32> {
    let start = position * source_len / target_len;
    let end = (position + 1) * source_len / target_len;
    // Shrinking assigns every source pixel to a bucket. Enlarging keeps one
    // sample per pixel.
    start..end.max(start + 1)
}

fn resolve_glyph(
    glyphs: &GlyphMap,
    geometry: GeometryClass,
    glyph_id: u16,
) -> Option<&GlyphDef> {
    glyphs
        .get(&(geometry, glyph_id))
        .or_else(|| fallback_glyph(glyphs, geometry, glyph_id))
}

fn fallback_glyph(
    glyphs: &GlyphMap,
    requested: GeometryClass,
    glyph_id: u16,
) -> Option<&GlyphDef> {
    let requested_cols = geometry_cols(requested);
    let requested_lines = geometry_lines(requested);
    [
        GeometryClass::Col80Line24,
        GeometryClass::Col80Line36,
        GeometryClass::Col80Line48,
        GeometryClass::Col132Line24,
        GeometryClass::Col132Line36,
        GeometryClass::Col132Line48,
    ]
    .into_iter()
    .filter_map(|geometry| {
        glyphs
            .get(&(geometry, glyph_id))
            .map(|glyph| (geometry, glyph))
    })
    .min_by_key(|(geometry, _)| {
        (
            geometry_cols(*geometry) != requested_cols,
            requested_lines.abs_diff(geometry_lines(*geometry)),
        )
    })
    .map(|(_, glyph)| glyph)
}

fn geometry_cols(geometry: GeometryClass) -> u32 {
    match geometry {
        GeometryClass::Col80Line24 | GeometryClass::Col80Line36 | GeometryClass::Col80Line48 => 80,
        GeometryClass::Col132Line24 | GeometryClass::Col132Line36 | GeometryClass::Col132Line48 => {
            132
        }
    }
}

fn geometry_lines(geometry: GeometryClass) -> u32 {
    match geometry {
        GeometryClass::Col80Line24 | GeometryClass::Col132Line24 => 24,
        GeometryClass::Col80Line36 | GeometryClass::Col132Line36 => 36,
        GeometryClass::Col80Line48 | GeometryClass::Col132Line48 => 48,
    }
}

fn empty() -> RasterizedGlyph {
    RasterizedGlyph {
        bitmap: vec![],
        width: 0,
        height: 0,
        bearing_x: 0,
        bearing_y: 0,
        is_color: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_pixel_glyph(glyph_id: u16) -> GlyphDef {
        GlyphDef {
            glyph_id,
            width: 1,
            height: 1,
            full_cell: false,
            pixels: vec![1],
        }
    }

    #[test]
    fn decode_requires_a_tagged_private_use_scalar() {
        assert_eq!(decode_cell(&encode_cell(1).unwrap()), Some(1));
        assert_eq!(decode_cell("\u{f0001}"), None);
        assert_eq!(decode_cell("\u{f0001}\u{e007f}"), None);
        assert_eq!(decode_cell("X\0"), None);
    }

    #[test]
    fn rasterize_preserves_a_single_pixel_when_downscaling() {
        let glyph_id = 7;
        let geometry = GeometryClass::Col80Line24;
        let mut pixels = vec![0; 100];
        pixels[99] = 1;
        let glyphs = Arc::new(
            [(
                (geometry, glyph_id),
                GlyphDef {
                    glyph_id,
                    width: 10,
                    height: 10,
                    full_cell: false,
                    pixels,
                },
            )]
            .into_iter()
            .collect(),
        );
        let context = Context {
            geometry,
            glyphs: &glyphs,
        };
        let raster = rasterize(glyph_id, 8, 8, 6.0, Some(context));
        let mut expected = vec![0; 8 * 8 * 4];
        *expected.last_mut().unwrap() = 255;
        assert_eq!((raster.width, raster.height), (8, 8));
        assert_eq!(raster.bitmap, expected);
    }

    #[test]
    fn rasterize_falls_back_to_same_column_geometry() {
        let glyph_id = 7;
        let glyphs: GlyphMap = Arc::new(
            [(
                (GeometryClass::Col80Line24, glyph_id),
                single_pixel_glyph(glyph_id),
            )]
            .into_iter()
            .collect(),
        );
        let context = Context {
            geometry: GeometryClass::Col80Line48,
            glyphs: &glyphs,
        };
        let raster = rasterize(glyph_id, 10, 8, 6.0, Some(context));
        assert!(raster.width > 0);
        assert!(raster.height > 0);
        assert!(raster.bitmap.iter().any(|&b| b != 0));
    }

    #[test]
    fn rasterize_prefers_matching_column_family() {
        let glyph_id = 9;
        let glyphs: GlyphMap = Arc::new(
            [
                (
                    (GeometryClass::Col80Line24, glyph_id),
                    GlyphDef {
                        pixels: vec![1],
                        ..single_pixel_glyph(glyph_id)
                    },
                ),
                (
                    (GeometryClass::Col132Line48, glyph_id),
                    GlyphDef {
                        pixels: vec![0],
                        ..single_pixel_glyph(glyph_id)
                    },
                ),
            ]
            .into_iter()
            .collect(),
        );
        let context = Context {
            geometry: GeometryClass::Col80Line48,
            glyphs: &glyphs,
        };
        let raster = rasterize(glyph_id, 10, 8, 6.0, Some(context));
        assert!(raster.bitmap.iter().any(|&b| b != 0));
    }
}
