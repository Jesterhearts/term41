use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use config41::TerminalLimits;
use font41::DRCS_GLYPHS_PER_SET;
use font41::DrcsGeometryClass;
use font41::DrcsGlyphDef;
use font41::DrcsGlyphMap;
use font41::encode_drcs_cell;
use smol_str::SmolStr;

use crate::charset::CharacterSet;

const NUMBERED_BUFFER_COUNT: usize = 2;
const MAX_BUFFERS: usize = 256;
// Budget for the shared definition, bitmap allocation and spare hash buckets.
// Sparse buffers also pay for their table, designation and directory entries.
const GLYPH_OVERHEAD: usize = 128;
const BUFFER_OVERHEAD: usize = 256;
static NEXT_GLYPH_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharsetSize {
    Cs94,
    Cs96,
}

#[derive(Debug, Clone)]
pub struct GlyphPattern {
    pub width: u8,
    pub height: u8,
    pub full_cell: bool,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Buffer {
    designator: Vec<u8>,
    charset_size: CharsetSize,
    serial: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CustomGlyphStore {
    soft_fonts: SoftFontBuffers,
    glossary: VectorGlyphGlossary,
    render: RenderGlyphs,
}

pub use CustomGlyphStore as DrcsStore;

#[derive(Debug, Clone)]
struct SoftFontBuffers {
    buffers: Vec<Option<Buffer>>,
    next_serial: u64,
    total_storage_bytes: usize,
}

impl Default for SoftFontBuffers {
    fn default() -> Self {
        Self {
            buffers: vec![None; NUMBERED_BUFFER_COUNT],
            next_serial: 1,
            total_storage_bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct VectorGlyphGlossary {
    storage_bytes: usize,
}

#[derive(Debug, Clone, Default)]
struct RenderGlyphs {
    map: DrcsGlyphMap,
    generation: u64,
}

impl RenderGlyphs {
    fn bump_generation(&mut self) {
        // Snapshots from different tabs can reach the same renderer.
        self.generation = NEXT_GLYPH_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

impl CustomGlyphStore {
    pub fn clear(&mut self) {
        self.soft_fonts.buffers.fill(None);
        self.soft_fonts.total_storage_bytes = 0;
        self.glossary = VectorGlyphGlossary::default();
        self.render = RenderGlyphs::default();
    }

    pub(crate) fn render_generation(&self) -> u64 {
        self.render.generation
    }

    pub fn render_glyphs(&self) -> DrcsGlyphMap {
        self.render.map.clone()
    }

    pub fn has_registration(
        &self,
        slot: font41::glyph::Slot,
    ) -> bool {
        self.render.map.registration(slot).is_some()
    }

    pub(crate) fn register(
        &mut self,
        slot: font41::glyph::Slot,
        glyph: font41::glyph::Glyph,
        limit: usize,
    ) -> Result<(), &'static str> {
        self.glossary.register(&mut self.render, slot, glyph, limit)
    }

    pub(crate) fn clear_registration(
        &mut self,
        slot: Option<font41::glyph::Slot>,
    ) {
        self.glossary.clear(&mut self.render, slot);
    }

    pub fn designation_for_buffer(
        &self,
        buffer_id: u8,
    ) -> Option<&[u8]> {
        self.soft_fonts.designation_for_buffer(buffer_id)
    }

    pub fn charset_for_designator(
        &self,
        designator: &[u8],
        size: CharsetSize,
    ) -> Option<CharacterSet> {
        self.soft_fonts.charset_for_designator(designator, size)
    }

    pub fn define(
        &mut self,
        params: &[u16],
        payload: &[u8],
        limits: TerminalLimits,
    ) -> Option<(u8, CharsetSize)> {
        self.soft_fonts
            .define(&mut self.render, params, payload, limits)
    }
}

impl VectorGlyphGlossary {
    fn register(
        &mut self,
        render: &mut RenderGlyphs,
        slot: font41::glyph::Slot,
        glyph: font41::glyph::Glyph,
        limit: usize,
    ) -> Result<(), &'static str> {
        let previous = render.map.registration(slot);
        let used = self.storage_bytes - previous.map_or(0, font41::glyph::Glyph::storage_bytes)
            + glyph.storage_bytes();
        if used > limit {
            return Err("no_space");
        }
        if previous != Some(&glyph) {
            Arc::make_mut(&mut render.map).register(slot, glyph);
            self.storage_bytes = used;
            render.bump_generation();
        }
        Ok(())
    }

    fn clear(
        &mut self,
        render: &mut RenderGlyphs,
        slot: Option<font41::glyph::Slot>,
    ) {
        let removed = match slot {
            Some(slot) => render
                .map
                .registration(slot)
                .map_or(0, font41::glyph::Glyph::storage_bytes),
            None => self.storage_bytes,
        };
        if removed != 0 {
            Arc::make_mut(&mut render.map).clear_registration(slot);
            self.storage_bytes -= removed;
            render.bump_generation();
        }
    }
}

impl SoftFontBuffers {
    fn designation_for_buffer(
        &self,
        buffer_id: u8,
    ) -> Option<&[u8]> {
        self.buffers
            .get(buffer_id as usize)
            .and_then(|buffer| buffer.as_ref())
            .map(|buffer| buffer.designator.as_slice())
    }

    fn charset_for_designator(
        &self,
        designator: &[u8],
        size: CharsetSize,
    ) -> Option<CharacterSet> {
        self.buffers
            .iter()
            .enumerate()
            .filter_map(|(idx, buffer)| Some((idx, buffer.as_ref()?)))
            .filter(|(_, buffer)| buffer.designator == designator && buffer.charset_size == size)
            .max_by_key(|(_, buffer)| buffer.serial)
            .map(|(idx, buffer)| CharacterSet::Drcs(idx as u8, buffer.charset_size))
    }

    fn define(
        &mut self,
        render: &mut RenderGlyphs,
        params: &[u16],
        payload: &[u8],
        limits: TerminalLimits,
    ) -> Option<(u8, CharsetSize)> {
        if payload.len() > limits.drcs_payload_bytes {
            warn!("DRCS load payload too large, ignoring");
            return None;
        }
        let Some(load) = parse_load(params, payload) else {
            warn!("Failed to parse DRCS load, ignoring");
            return None;
        };
        let buffer_idx = match load.target {
            BufferTarget::FirstEmpty => self.buffers[..NUMBERED_BUFFER_COUNT]
                .iter()
                .position(Option::is_none)
                .unwrap_or(0),
            BufferTarget::Numbered(index) => index,
            BufferTarget::Extended => {
                let Some(index) = self.extended_buffer_index(&load.designator) else {
                    warn!("DRCS store has no free buffer for an oversized matrix");
                    return None;
                };
                index
            }
        };

        let previous = self.buffers[buffer_idx].as_ref();
        let retains_buffer = previous.is_some_and(|buffer| {
            buffer.designator == load.designator && buffer.charset_size == load.charset_size
        });
        let retains_geometry = |geometry| {
            retains_buffer
                && load.erase_control != 2
                && (load.erase_control != 0 || geometry != load.geometry)
        };
        let id = buffer_idx as u8;
        let mut total_storage_bytes = self.total_storage_bytes;
        if previous.is_none() {
            total_storage_bytes += BUFFER_OVERHEAD;
        }
        let mut erased = 0;
        if !retains_geometry(load.geometry) {
            for (&(geometry, _), glyph) in render.map.buffer_glyphs(id) {
                if !retains_geometry(geometry) {
                    total_storage_bytes -= glyph_storage_bytes(glyph);
                    erased += 1;
                }
            }
        }

        // An entirely rejected load must leave the old fonts and designation
        // intact.
        let mut accepted = Vec::new();
        let mut changed = false;
        for (slot, pattern) in load.glyphs {
            let glyph = DrcsGlyphDef {
                glyph_id: glyph_id(id, slot as u16),
                width: pattern.width,
                height: pattern.height,
                full_cell: pattern.full_cell,
                pixels: pattern.pixels,
            };
            let key = (load.geometry, glyph.glyph_id);
            let old = render.map.get(&key);
            let previous_size = old
                .filter(|_| retains_geometry(load.geometry))
                .map_or(0, glyph_storage_bytes);
            let new_size = glyph_storage_bytes(&glyph);
            let total_after_replacement = total_storage_bytes - previous_size + new_size;
            if total_after_replacement > limits.drcs_storage_bytes {
                warn!("DRCS store is full, cannot load more glyphs");
                continue;
            }
            total_storage_bytes = total_after_replacement;
            changed |= old != Some(&glyph);
            accepted.push((key, glyph));
        }
        if accepted.is_empty() {
            return None;
        }

        // Identical downloads still update designation precedence. An erase
        // can also remove slots that the download did not replace.
        if changed || erased > accepted.len() {
            let glyphs = Arc::make_mut(&mut render.map);
            if erased != 0 {
                let geometry = (retains_buffer && load.erase_control == 0).then_some(load.geometry);
                glyphs.erase(id, geometry);
            }
            for (key, glyph) in accepted {
                glyphs.insert(key, glyph);
            }
            render.bump_generation();
        }

        self.total_storage_bytes = total_storage_bytes;
        self.buffers[buffer_idx] = Some(Buffer {
            designator: load.designator,
            charset_size: load.charset_size,
            serial: self.next_serial,
        });
        self.next_serial += 1;
        Some((buffer_idx as u8, load.charset_size))
    }

    fn extended_buffer_index(
        &mut self,
        designator: &[u8],
    ) -> Option<usize> {
        let extended = &self.buffers[NUMBERED_BUFFER_COUNT..];
        if let Some(index) = extended
            .iter()
            .position(|buffer| {
                buffer
                    .as_ref()
                    .is_some_and(|buffer| buffer.designator == designator)
            })
            .or_else(|| extended.iter().position(Option::is_none))
        {
            return Some(NUMBERED_BUFFER_COUNT + index);
        }
        let index = self.buffers.len();
        if index == MAX_BUFFERS {
            return None;
        }
        self.buffers.push(None);
        Some(index)
    }
}

#[derive(Debug)]
enum BufferTarget {
    FirstEmpty,
    Numbered(usize),
    Extended,
}

#[derive(Debug)]
struct LoadRequest {
    target: BufferTarget,
    erase_control: u16,
    geometry: DrcsGeometryClass,
    charset_size: CharsetSize,
    designator: Vec<u8>,
    glyphs: Vec<(usize, GlyphPattern)>,
}

pub fn translate_byte(
    buffer_id: u8,
    charset_size: CharsetSize,
    byte: u8,
) -> Option<SmolStr> {
    let table_index = match charset_size {
        CharsetSize::Cs94 => {
            if !(0x21..=0x7E).contains(&byte) {
                return None;
            }
            byte - 0x21
        }
        CharsetSize::Cs96 => {
            if !(0x20..=0x7F).contains(&byte) {
                return None;
            }
            byte - 0x20
        }
    };
    encode_drcs_cell(glyph_id(buffer_id, table_index as u16))
}

fn glyph_id(
    buffer_id: u8,
    table_index: u16,
) -> u16 {
    buffer_id as u16 * DRCS_GLYPHS_PER_SET + table_index
}

fn parse_load(
    params: &[u16],
    payload: &[u8],
) -> Option<LoadRequest> {
    let font_number = params.first().copied().unwrap_or(0);
    if usize::from(font_number) > NUMBERED_BUFFER_COUNT {
        return None;
    }
    let pcn = params.get(1).copied().unwrap_or(0);
    let erase_control = params.get(2).copied().unwrap_or(0);
    let pcmw = params.get(3).copied().unwrap_or(0);
    let pss = params.get(4).copied().unwrap_or(0);
    let pt = params.get(5).copied().unwrap_or(0);
    let pcmh = params.get(6).copied().unwrap_or(0);
    let pcss = params.get(7).copied().unwrap_or(0);

    // The bundled icon demo uses oversized matrices for several sets with the
    // same font number. Keep this extension outside the numbered VT510 buffers.
    let target = if pcmw > 10 || (pcmh > 16 && !(2..=4).contains(&pcmw)) {
        BufferTarget::Extended
    } else if font_number == 0 {
        BufferTarget::FirstEmpty
    } else {
        BufferTarget::Numbered(usize::from(font_number - 1))
    };
    let charset_size = match pcss {
        0 => CharsetSize::Cs94,
        1 => CharsetSize::Cs96,
        _ => return None,
    };
    let start_index = start_index(charset_size, pcn)?;
    let geometry = parse_geometry(pss)?;
    let (designator, bitmap_bytes) = split_designator(payload)?;
    let (glyph_width, glyph_height) = matrix_dimensions(geometry, pcmw, pcmh);
    let full_cell = pt == 2;
    let mut glyphs = vec![];

    for (offset, pattern) in bitmap_bytes
        .split(|&b| b == b';')
        .take(charset_len(charset_size) - start_index)
        .enumerate()
    {
        if let Some(glyph) = parse_pattern(pattern, glyph_width, glyph_height, full_cell) {
            glyphs.push((start_index + offset, glyph));
        }
    }
    if glyphs.is_empty() {
        return None;
    }

    Some(LoadRequest {
        target,
        erase_control,
        geometry,
        charset_size,
        designator,
        glyphs,
    })
}

fn split_designator(payload: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut idx = 0;
    while idx < payload.len() && idx < 2 && (0x20..=0x2F).contains(&payload[idx]) {
        idx += 1;
    }
    if idx >= payload.len() || !(0x30..=0x7E).contains(&payload[idx]) {
        return None;
    }
    idx += 1;
    Some((payload[..idx].to_vec(), &payload[idx..]))
}

fn parse_geometry(pss: u16) -> Option<DrcsGeometryClass> {
    match pss {
        0 | 1 => Some(DrcsGeometryClass::Col80Line24),
        2 => Some(DrcsGeometryClass::Col132Line24),
        11 => Some(DrcsGeometryClass::Col80Line36),
        12 => Some(DrcsGeometryClass::Col132Line36),
        21 => Some(DrcsGeometryClass::Col80Line48),
        22 => Some(DrcsGeometryClass::Col132Line48),
        _ => None,
    }
}

fn default_dimensions(geometry: DrcsGeometryClass) -> (u8, u8) {
    match geometry {
        DrcsGeometryClass::Col80Line24 => (10, 16),
        DrcsGeometryClass::Col132Line24 => (6, 16),
        DrcsGeometryClass::Col80Line36 => (10, 10),
        DrcsGeometryClass::Col132Line36 => (6, 10),
        DrcsGeometryClass::Col80Line48 => (10, 8),
        DrcsGeometryClass::Col132Line48 => (6, 8),
    }
}

fn matrix_dimensions(
    geometry: DrcsGeometryClass,
    width: u16,
    height: u16,
) -> (u8, u8) {
    // VT200 width codes specify a fixed matrix and ignore Pcmh.
    if (2..=4).contains(&width) {
        return (width as u8 + 3, 10);
    }
    let (default_width, default_height) = default_dimensions(geometry);
    let width = if width == 0 {
        default_width
    } else {
        width.min(16) as u8
    };
    let height = if height == 0 {
        default_height
    } else {
        height.min(16) as u8
    };
    (width, height)
}

fn charset_len(size: CharsetSize) -> usize {
    match size {
        CharsetSize::Cs94 => 94,
        CharsetSize::Cs96 => 96,
    }
}

fn start_index(
    charset_size: CharsetSize,
    pcn: u16,
) -> Option<usize> {
    match charset_size {
        // VT soft-font downloads commonly use PCN=0 to mean "start at the
        // first printable slot" for 94-character sets. Rejecting that causes
        // the whole load to be discarded, which then leaves any subsequent
        // sampler output rendering as raw ASCII.
        CharsetSize::Cs94 => match pcn {
            0 | 1 => Some(0),
            2..=94 => Some((pcn - 1) as usize),
            _ => None,
        },
        CharsetSize::Cs96 => (pcn <= 95).then_some(pcn as usize),
    }
}

fn parse_pattern(
    pattern: &[u8],
    width: u8,
    height: u8,
    full_cell: bool,
) -> Option<GlyphPattern> {
    let width = width.max(1);
    let height = height.max(1);
    if pattern.is_empty() {
        return None;
    }
    let mut pixels = vec![0u8; width as usize * height as usize];
    let mut has_sixel = false;
    for (group, chunk) in pattern
        .split(|&b| b == b'/')
        .take(usize::from(height).div_ceil(6))
        .enumerate()
    {
        for (x, &sixel) in chunk.iter().take(usize::from(width)).enumerate() {
            if !(b'?'..=b'~').contains(&sixel) {
                continue;
            }
            has_sixel = true;
            let bits = sixel - b'?';
            for bit in 0..6 {
                let y = group * 6 + bit;
                if y >= height as usize {
                    break;
                }
                if bits & (1 << bit) != 0 {
                    pixels[y * width as usize + x] = 1;
                }
            }
        }
    }
    has_sixel.then_some(GlyphPattern {
        width,
        height,
        full_cell,
        pixels,
    })
}

fn glyph_storage_bytes(glyph: &DrcsGlyphDef) -> usize {
    GLYPH_OVERHEAD + glyph.pixels.len()
}

#[cfg(test)]
mod integration_tests {
    use std::sync::Arc;

    use config41::TerminalLimits;
    use font41::DrcsGeometryClass;

    use crate::test_support::TestTerm;

    const VTREX_GLYPH_BYTES: &[u8; 8] = b":</`wWna";

    fn vtrex_soft_font_terminal() -> TestTerm {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for pcn in [15u16, 26, 28, 55, 64, 65, 78, 87] {
            term.process(format!("\x1bP1;{pcn};1;6;0;2;16;0{{ @~~~~~~\x1b\\").as_bytes());
        }
        term
    }

    #[test]
    fn decdld_loads_and_designates_soft_charset() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1b( @!");

        let expected = font41::encode_drcs_char(0).unwrap();
        let actual = term.visible_row(0).cells[0].chars().next().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn del_reaches_the_last_96_character_downloaded_slot() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            term.process(b"\x1bP1;95;1;6;0;2;16;1{ @~\x1b\\\x1b- @\x0e\x7f");
            let last_slot = font41::encode_drcs_cell(95).unwrap();
            assert_eq!(term.visible_row(0).cells()[0], last_slot);
            assert_eq!(term.cursor_col(), 1);
            let glyphs = term.drcs_render_glyphs();
            assert!(glyphs.contains_key(&(DrcsGeometryClass::Col80Line24, 95)));
        }
    }

    #[test]
    fn sized_literal_private_use_text_does_not_select_a_downloaded_slot() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        for (sizing, input, expected) in [
            ("", "\u{f0001}\u{e007f}", "\u{f0001}\u{e007f}"),
            ("w=1", "\u{f0001}\u{e007f}", "\u{f0001}\u{e007f}"),
            ("w=1", "\u{f0001}\0", "\u{f0001}"),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1bP1;2{ @~\x1b\\\x1b( @\"\x1b(B");
            term.process(format!("\x1b]66;{sizing};{input}\x07").as_bytes());
            let glyphs = term.drcs_render_glyphs();
            let context = Some(font41::DrcsContext {
                geometry: DrcsGeometryClass::Col80Line24,
                glyphs: &glyphs,
            });
            let row = term.visible_row(0);
            assert_eq!(row.sized_text()[0].text, expected);
            let shaped = fonts.shape_row_with_drcs(
                &row.cells()[..2],
                &row.meta[..2]
                    .iter()
                    .map(|cell| cell.attrs)
                    .collect::<Vec<_>>(),
                context,
            );
            assert!(shaped.iter().any(|glyph| glyph.col == 0
                && glyph.font_id == font41::FontId::Drcs
                && glyph.glyph_id == 1));
            assert!(shaped.iter().any(|glyph| glyph.col == 1));
            assert!(
                shaped
                    .iter()
                    .all(|glyph| glyph.col != 1 || glyph.font_id != font41::FontId::Drcs)
            );
        }
    }

    #[test]
    fn undefined_soft_charset_slot_does_not_render_as_a_nerd_font_icon() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1bP1;1{ @~\x1b\\\x1b( @!\"\x1b(B\u{f0001}".as_bytes());
        let mut fonts = font41::FontSystem::embedded(16.0, 1);

        for is_defined in [false, true] {
            let glyphs = term.drcs_render_glyphs();
            let context = Some(font41::DrcsContext {
                geometry: DrcsGeometryClass::Col80Line24,
                glyphs: &glyphs,
            });
            let row = term.visible_row(0);
            assert_eq!(term.cursor_col(), 3);
            let shaped = fonts.shape_row_with_drcs(
                &row.cells()[..3],
                &row.meta[..3]
                    .iter()
                    .map(|cell| cell.attrs)
                    .collect::<Vec<_>>(),
                context,
            );
            let slot = shaped.iter().find(|glyph| glyph.col == 1);
            if is_defined {
                let slot = slot.unwrap();
                assert_eq!((slot.font_id, slot.glyph_id), (font41::FontId::Drcs, 1));
                let raster = font41::GlyphRasterRequest {
                    drcs: context,
                    ..font41::GlyphRasterRequest::unscaled(slot, [0; 3])
                }
                .rasterize(&fonts);
                assert!(!raster.bitmap.is_empty());
            } else {
                assert!(slot.is_none());
                term.process(b"\x1bP1;2;1{ @~\x1b\\");
            }
            let literal = shaped.iter().find(|glyph| glyph.col == 2).unwrap();
            assert_ne!(literal.font_id, font41::FontId::Drcs);
        }
    }

    #[test]
    fn soft_charset_cells_copy_and_search_without_the_internal_tag() {
        use crate::selection::SelectionMode;
        use crate::selection::selection_text;
        use crate::selection::start_rendered_selection;
        use crate::view::SearchAction;

        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?1049h\x1bP1;1{ @~\x1b\\\x1b( @!\u{301}\x1b(BX".as_bytes());
        let selected = start_rendered_selection(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            0,
            0,
            SelectionMode::Line,
        );
        assert_eq!(
            selection_text(selected.as_ref(), term.active()).as_deref(),
            Some("\u{f0000}X")
        );
        term.open_search();
        term.update_search(SearchAction::Append("\u{f0000}X"));
        term.refresh_search_for_test(None);
        assert_eq!(term.view.search.matches().len(), 1);
        let matched = term.view.search.matches()[0];
        assert_eq!((matched.start_col, matched.end_col), (0, 1));

        term.open_search();
        term.update_search(SearchAction::Append("\0"));
        term.refresh_search_for_test(None);
        assert!(term.view.search.matches().is_empty());
    }

    #[test]
    fn decdld_empty_patterns_do_not_shift_the_following_glyphs() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~;;@\x1b\\");

        let glyphs = term.drcs_render_glyphs();
        let geometry = DrcsGeometryClass::Col80Line24;
        assert_eq!(&glyphs[&(geometry, 0)].pixels[..7], &[1, 0, 0, 0, 0, 0, 1]);
        assert!(!glyphs.contains_key(&(geometry, 1)));
        assert_eq!(&glyphs[&(geometry, 2)].pixels[..7], &[1, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn decdld_rejects_patterns_without_sixels_and_accepts_blank_sixels() {
        let mut term = TestTerm::new_80x24();
        let slot = (DrcsGeometryClass::Col80Line24, 0);
        term.process(b"\x1bP1;1;0;6;0;2;16;0{ @~~~\x1b\\");
        let original = term.drcs_render_glyphs()[&slot].pixels.clone();
        assert!(original.contains(&1));

        term.process(b"\x1bP1;1;0;6;0;2;16;0{ @!!!\x1b\\");
        assert_eq!(term.drcs_render_glyphs()[&slot].pixels, original);

        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @!!!;@\x1b\\");
        let glyphs = term.drcs_render_glyphs();
        assert_eq!(glyphs[&slot].pixels, original);
        assert_eq!(glyphs[&(slot.0, 1)].pixels[0], 1);

        term.process(b"\x1bP1;1;0;6;0;2;16;0{ @???\x1b\\");
        assert!(
            term.drcs_render_glyphs()[&slot]
                .pixels
                .iter()
                .all(|&p| p == 0)
        );
    }

    #[test]
    fn decdld_accepts_pcn_zero_with_space_intermediate_designation() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;0;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1b( @!");

        let expected = font41::encode_drcs_char(0).unwrap();
        let actual = term.visible_row(0).cells[0].chars().next().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn decdld_selects_numbered_buffers_and_designates_the_latest_match() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let second_buffer = font41::DRCS_GLYPHS_PER_SET;
        let geometry = DrcsGeometryClass::Col80Line24;
        let wide_geometry = DrcsGeometryClass::Col132Line24;
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~\x1b\\\x1b( @!");
        term.process(b"\x1bP1;1;1;6;2;2;16;0{ @~\x1b\\");
        term.process(b"\x1bP2;1;1;6;0;2;16;0{ @?\x1b\\\x1b( @!");
        let glyphs = term.drcs_render_glyphs();
        assert_eq!(glyphs[&(geometry, 0)].pixels[0], 1);
        assert_eq!(glyphs[&(geometry, second_buffer)].pixels[0], 0);
        assert!(glyphs.contains_key(&(wide_geometry, 0)));

        term.process(b"\x1bP1;2;1;6;0;2;16;0{ X~\x1b\\\x1b( @!\x1b( X\"");
        let glyphs = term.drcs_render_glyphs();
        assert!(!glyphs.contains_key(&(geometry, 0)));
        assert!(!glyphs.contains_key(&(wide_geometry, 0)));
        assert!(glyphs.contains_key(&(geometry, 1)));
        assert!(glyphs.contains_key(&(geometry, second_buffer)));
        let row = term.visible_row(0);
        let actual = &row.cells()[..4];
        let expected =
            [0, second_buffer, second_buffer, 1].map(|id| font41::encode_drcs_cell(id).unwrap());
        assert_eq!(actual, expected);
    }

    #[test]
    fn decdld_zero_uses_an_empty_buffer_then_reuses_buffer_one() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP2;1{ @~\x1b\\\x1bP0;1{ X~\x1b\\");
        term.process(b"\x1b( X!\x1b( @!");
        term.process(b"\x1bP0;2{ X~\x1b\\\x1bP3;3{ X~\x1b\\");
        let glyphs = term.drcs_render_glyphs();
        let geometry = DrcsGeometryClass::Col80Line24;
        let second_buffer = font41::DRCS_GLYPHS_PER_SET;
        assert!(!glyphs.contains_key(&(geometry, 0)));
        assert!(glyphs.contains_key(&(geometry, 1)));
        assert!(!glyphs.contains_key(&(geometry, 2)));
        assert!(glyphs.contains_key(&(geometry, second_buffer)));
        let row = term.visible_row(0);
        let actual = &row.cells()[..2];
        assert_eq!(
            actual,
            [0, second_buffer].map(|id| font41::encode_drcs_cell(id).unwrap())
        );
    }

    #[test]
    fn decdld_vt200_width_codes_select_fixed_matrices() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let geometry = DrcsGeometryClass::Col80Line24;
        for (code, width) in [(2, 5), (3, 6), (4, 7)] {
            term.process(format!("\x1bP1;1;0;{code};0;2;1;0{{ @~~~~~~~/~~~~~~~\x1b\\").as_bytes());
            let glyphs = term.drcs_render_glyphs();
            let glyph = &glyphs[&(geometry, 0)];
            assert_eq!((glyph.width, glyph.height), (width, 10));
            assert_eq!(glyph.pixels, vec![1; usize::from(width) * 10]);
        }
    }

    #[test]
    fn decdld_limits_downloads_to_the_remaining_character_positions() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let geometry = DrcsGeometryClass::Col80Line24;
        term.process(b"\x1bP1;94;1;6;0;2;16;0{ @~;~\x1b\\\x1b( @~");
        let glyphs = term.drcs_render_glyphs();
        assert_eq!(glyphs.len(), 1);
        assert!(glyphs.contains_key(&(geometry, 93)));
        assert_eq!(
            term.visible_row(0).cells[0].chars().next(),
            font41::encode_drcs_char(93)
        );

        term.process(b"\x1bP1;94;1;6;0;2;16;1{ @~;~;~\x1b\\");
        let glyphs = term.drcs_render_glyphs();
        assert_eq!(glyphs.len(), 2);
        assert!(glyphs.contains_key(&(geometry, 94)));
        assert!(glyphs.contains_key(&(geometry, 95)));
    }

    #[test]
    fn snapshots_publish_live_glyph_redefinitions_but_reject_oversized_loads() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;0;1;6;0;2;16;0{ @~~~~~~\x1b\\\x1b( @!");
        let before = crate::snapshot::snapshot_terminal(&mut term.inner);
        let key = (DrcsGeometryClass::Col80Line24, 0);
        assert!(
            before.drcs_glyphs[&key]
                .pixels
                .iter()
                .any(|&pixel| pixel != 0)
        );

        term.inner.pane.protocol.limits.drcs_payload_bytes = 4;
        term.process(b"\x1bP1;0;1;6;0;2;16;0{ @??????\x1b\\");
        let rejected = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(rejected.drcs_generation, before.drcs_generation);
        assert!(Arc::ptr_eq(&rejected.drcs_glyphs, &before.drcs_glyphs));

        term.inner.pane.protocol.limits.drcs_payload_bytes = 128;
        term.process(b"\x1bP1;0;1;6;0;2;16;0{ @??????\x1b\\");
        let after = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(after.rows[0].cells, before.rows[0].cells);
        assert_ne!(after.drcs_generation, before.drcs_generation);
        assert_ne!(
            after.drcs_glyphs[&key].pixels,
            before.drcs_glyphs[&key].pixels
        );
    }

    #[test]
    fn tiny_glyphs_pay_for_each_variant_and_release_space_on_erase() {
        let mut term = TestTerm::new_80x24();
        term.inner.pane.protocol.limits.drcs_storage_bytes = 256 + 2 * (128 + 1);
        term.process(b"\x1bP1;1;1;1;0;2;1;0{ @~\x1b\\");
        term.process(b"\x1bP1;1;1;1;2;2;1;0{ @~;~\x1b\\");
        let before = term.drcs_render_glyphs();
        assert_eq!(before.len(), 2);
        assert!(before.contains_key(&(DrcsGeometryClass::Col132Line24, 0)));

        term.process(b"\x1bP1;1;2;1;0;2;1;0{ @~\x1b\\");
        assert_eq!(term.drcs_render_glyphs().len(), 1);
        term.process(b"\x1bP1;2;1;1;0;2;1;0{ @~\x1b\\");
        assert_eq!(term.drcs_render_glyphs().len(), 2);
    }

    #[test]
    fn snapshots_share_unchanged_definitions() {
        let mut term = TestTerm::new_80x24();
        let download = b"\x1bP1;1;0;1;0;2;1;0{ @~;~\x1b\\";
        term.process(download);
        let before = crate::snapshot::snapshot_terminal(&mut term.inner);
        term.process(download);
        let repeated = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(before.drcs_generation, repeated.drcs_generation);
        assert!(Arc::ptr_eq(&before.drcs_glyphs, &repeated.drcs_glyphs));

        term.process(b"\x1bP1;1;1;1;0;2;1;0{ @?\x1b\\");
        let after = term.drcs_render_glyphs();
        let geometry = DrcsGeometryClass::Col80Line24;
        assert_eq!(before.drcs_glyphs[&(geometry, 0)].pixels, [1]);
        assert_eq!(after[&(geometry, 0)].pixels, [0]);
        assert!(std::ptr::eq(
            &before.drcs_glyphs[&(geometry, 1)],
            &after[&(geometry, 1)]
        ));
    }

    #[test]
    fn decdld_over_budget_replacement_preserves_existing_glyph() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.inner.pane.protocol.limits.drcs_storage_bytes =
            super::BUFFER_OVERHEAD + super::GLYPH_OVERHEAD + 6 * 16;
        let geometry = DrcsGeometryClass::Col80Line24;
        let key = (geometry, 0);
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~\x1b\\");
        let before = term.drcs_render_glyphs();

        term.process(b"\x1bP1;1;1;7;0;2;16;0{ @?\x1b\\");
        term.process(b"\x1bP1;2;1;6;0;2;16;0{ @~\x1b\\");
        let after = term.drcs_render_glyphs();
        assert_eq!(after.len(), 1);
        assert_eq!(after[&key].pixels, before[&key].pixels);

        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @?\x1b\\");
        assert_eq!(term.drcs_render_glyphs()[&key].pixels, vec![0; 6 * 16]);
    }

    #[test]
    fn decdld_rejected_download_does_not_shadow_working_font() {
        let mut term = TestTerm::new_80x24();
        term.inner.pane.protocol.limits.drcs_storage_bytes =
            super::BUFFER_OVERHEAD + super::GLYPH_OVERHEAD + 6 * 16;
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~\x1b\\");
        let before = crate::snapshot::snapshot_terminal(&mut term.inner);

        term.process(b"\x1bP2;1;0;6;0;2;16;0{ @?\x1b\\\x1b( @!");
        let after = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(
            term.visible_row(0).cells()[0].chars().next(),
            font41::encode_drcs_char(0)
        );
        assert_eq!(after.drcs_generation, before.drcs_generation);
        assert!(Arc::ptr_eq(&after.drcs_glyphs, &before.drcs_glyphs));
    }

    #[test]
    fn bundled_selftest_drcs_script_renders_soft_glyphs() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let script = include_str!("../../selftest41/resources/icon.drcs")
            .replace('\u{0090}', "\x1bP")
            .replace('\u{009c}', "\x1b\\")
            .replace('\n', "\r\n");
        term.process(script.as_bytes());

        let glyphs = term.drcs_render_glyphs();
        let geometry = DrcsGeometryClass::Col80Line24;
        for row in 0..16 {
            let actual = term.visible_row(row).cells[0].chars().next().unwrap();
            assert!(glyphs.keys().any(|&(class, id)| {
                class == geometry && font41::encode_drcs_char(id) == Some(actual)
            }));
        }
    }

    #[test]
    fn decdld_94_charset_maps_colon_to_its_own_glyph_slot() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;26;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1b( @:");

        let expected = font41::encode_drcs_char((b':' - b'!') as u16).unwrap();
        let actual = term.visible_row(0).cells[0].chars().next().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn vtrex_cactus_snippet_writes_soft_glyphs_into_two_rows() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;55;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1bP1;87;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1b( @");
        term.process(b"\x1b[10;30Hw\x08\x1bMW");

        let lower = term.visible_row(9).cells[29].chars().next().unwrap();
        let upper = term.visible_row(8).cells[29].chars().next().unwrap();
        assert_eq!(
            lower,
            font41::encode_drcs_char((b'w' - b'!') as u16).unwrap()
        );
        assert_eq!(
            upper,
            font41::encode_drcs_char((b'W' - b'!') as u16).unwrap()
        );
    }

    #[test]
    fn vtrex_trex_snippet_writes_soft_glyphs_into_two_rows() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;15;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1bP1;26;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1bP1;28;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1bP1;64;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1b( @");
        term.process(b"\x1b[7;8H:<\x08\x08\x0b/`");

        let top_left = term.visible_row(6).cells[7].chars().next().unwrap();
        let top_right = term.visible_row(6).cells[8].chars().next().unwrap();
        let bottom_left = term.visible_row(7).cells[7].chars().next().unwrap();
        let bottom_right = term.visible_row(7).cells[8].chars().next().unwrap();
        assert_eq!(
            top_left,
            font41::encode_drcs_char((b':' - b'!') as u16).unwrap()
        );
        assert_eq!(
            top_right,
            font41::encode_drcs_char((b'<' - b'!') as u16).unwrap()
        );
        assert_eq!(
            bottom_left,
            font41::encode_drcs_char((b'/' - b'!') as u16).unwrap()
        );
        assert_eq!(
            bottom_right,
            font41::encode_drcs_char((b'`' - b'!') as u16).unwrap()
        );
    }

    #[test]
    fn vtrex_soft_font_load_contains_trex_and_cactus_glyph_defs() {
        let term = vtrex_soft_font_terminal();
        let glyphs = term.drcs_render_glyphs();
        let geometry = font41::DrcsGeometryClass::Col80Line24;

        for &byte in VTREX_GLYPH_BYTES {
            let glyph_id = byte as u16 - b'!' as u16;
            assert!(
                glyphs.contains_key(&(geometry, glyph_id)),
                "missing DRCS glyph for byte {byte:?} -> id {glyph_id}"
            );
        }
    }

    #[test]
    fn vtrex_trex_and_cactus_drcs_glyphs_rasterize_non_empty() {
        let term = vtrex_soft_font_terminal();

        let mut font_system = font41::FontSystem::embedded(16.0, 1);
        let glyphs = term.drcs_render_glyphs();
        let context = font41::DrcsContext {
            geometry: font41::DrcsGeometryClass::Col80Line24,
            glyphs: &glyphs,
        };

        for &byte in VTREX_GLYPH_BYTES {
            let glyph_id = byte as u16 - b'!' as u16;
            let shaped = font_system.shape_row_with_drcs(
                &[font41::encode_drcs_cell(glyph_id).unwrap()],
                &[font41::attrs::CellAttrs::default()],
                Some(context),
            );
            let raster = font41::GlyphRasterRequest {
                drcs: Some(context),
                ..font41::GlyphRasterRequest::unscaled(&shaped[0], [0; 3])
            }
            .rasterize(&font_system);
            assert!(
                raster.width > 0 && raster.height > 0 && !raster.bitmap.is_empty(),
                "empty raster for byte {byte:?} -> id {glyph_id}"
            );
        }
    }

    #[test]
    fn vtrex_page_composition_copies_cactus_and_trex_to_visible_page() {
        let mut term = vtrex_soft_font_terminal();

        term.process(b"\x1b[?64l");
        term.process(b"\x1b[2 P\x1b( @");
        term.process(b"\x1b[10;30Hw\x08\x1bMW");
        let page2 =
            crate::screen::page_viewport(&term.pane.active, &term.pane.viewport, 2).unwrap();
        assert_eq!(
            term.pane.active.grid.rows[page2.top + 9].cells[29]
                .chars()
                .next()
                .unwrap(),
            font41::encode_drcs_char((b'w' - b'!') as u16).unwrap()
        );
        term.process(b"\x1b[1;1;10;30;2;1;1;3$v");
        let page3 =
            crate::screen::page_viewport(&term.pane.active, &term.pane.viewport, 3).unwrap();
        assert_eq!(
            term.pane.active.grid.rows[page3.top + 9].cells[29]
                .chars()
                .next()
                .unwrap(),
            font41::encode_drcs_char((b'w' - b'!') as u16).unwrap()
        );
        term.process(b"\x1b[3 P\x1b[7;8H:<\x08\x08\x0b/`");
        assert_eq!(
            term.pane.active.grid.rows[page3.top + 6].cells[7]
                .chars()
                .next()
                .unwrap(),
            font41::encode_drcs_char((b':' - b'!') as u16).unwrap()
        );
        term.process(b"\x1b[1 P\x1b[1;1;10;30;3;1;1;1$v");

        let cactus_lower = term.visible_row(9).cells[29].chars().next().unwrap();
        let cactus_upper = term.visible_row(8).cells[29].chars().next().unwrap();
        let trex_top_left = term.visible_row(6).cells[7].chars().next().unwrap();
        let trex_top_right = term.visible_row(6).cells[8].chars().next().unwrap();
        let trex_bottom_left = term.visible_row(7).cells[7].chars().next().unwrap();
        let trex_bottom_right = term.visible_row(7).cells[8].chars().next().unwrap();

        assert_eq!(
            cactus_lower,
            font41::encode_drcs_char((b'w' - b'!') as u16).unwrap()
        );
        assert_eq!(
            cactus_upper,
            font41::encode_drcs_char((b'W' - b'!') as u16).unwrap()
        );
        assert_eq!(
            trex_top_left,
            font41::encode_drcs_char((b':' - b'!') as u16).unwrap()
        );
        assert_eq!(
            trex_top_right,
            font41::encode_drcs_char((b'<' - b'!') as u16).unwrap()
        );
        assert_eq!(
            trex_bottom_left,
            font41::encode_drcs_char((b'/' - b'!') as u16).unwrap()
        );
        assert_eq!(
            trex_bottom_right,
            font41::encode_drcs_char((b'`' - b'!') as u16).unwrap()
        );
    }

    #[test]
    fn ris_clears_loaded_soft_charsets() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1bP1;1;1;6;0;2;16;0{ @~~~~~~\x1b\\");
        term.process(b"\x1bc");
        term.process(b"\x1b( @!");
        assert_eq!(term.visible_row(0).cells[0].as_str(), "!");
    }

    #[test]
    fn oversized_drcs_payload_is_discarded() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let mut seq = b"\x1bP1;1;1;6;0;2;16;0{ @".to_vec();
        seq.extend(std::iter::repeat_n(
            b'~',
            TerminalLimits::default().drcs_payload_bytes + 32,
        ));
        seq.extend_from_slice(b"\x1b\\");
        term.process(&seq);
        term.process(b"\x1b( @!");
        assert_eq!(term.visible_row(0).cells[0].as_str(), "!");
    }
}
