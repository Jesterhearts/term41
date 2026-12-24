use config41::ColorPalette;
use font41::FallbackDependency;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::paint::row_blink_attrs;
use renderer41::text::CollectedGlyph;
use renderer41::text::collect_row_glyphs;
use renderer41::text::drcs_geometry_class;
use terminal41::DecColorState;
use terminal41::RowSnapshot;
use terminal41::RuntimeColorOverrides;
use terminal41::TermSnapshot;

/// One entry per screen row. SnapshotRows reports replacements, including
/// sticky prompts and selection changes that can reuse a row generation.
#[derive(Default)]
pub(super) struct ShapedRows {
    inputs: Option<FrameInputs>,
    rows: Vec<Option<ShapedRow>>,
    #[cfg(test)]
    misses: usize,
}

struct ShapedRow {
    glyphs: Vec<CollectedGlyph>,
    block_cursor: Option<(u32, u32)>,
    visible_cols: u32,
    blinks: CellAttrs,
    hidden: CellAttrs,
    fallback: FallbackDependency,
}

// Foregrounds determine both glyph color and where ligatures may form.
struct FrameInputs {
    palette: ColorPalette,
    runtime: RuntimeColorOverrides,
    dec: DecColorState,
    reverse: bool,
    font_generation: u64,
    drcs_generation: u64,
    geometry: Option<font41::DrcsGeometryClass>,
}

impl FrameInputs {
    fn matches(
        &self,
        snap: &TermSnapshot,
        fonts: &FontSystem,
    ) -> bool {
        let dec = &snap.dec_color;
        self.font_generation == fonts.font_generation()
            && self.drcs_generation == snap.drcs_generation
            && self.geometry == drcs_geometry_class(snap)
            && self.reverse == snap.screen_reverse
            && self.palette == snap.palette
            && self.runtime == snap.runtime_colors
            && self.dec.lookup_table == dec.lookup_table
            && self.dec.text == dec.text
            && self.dec.alternate_text == dec.alternate_text
            && self.dec.alternate_blink_text == dec.alternate_blink_text
            && self.dec.alternate_underline_text == dec.alternate_underline_text
            && self.dec.bold_blink_affects_background == dec.bold_blink_affects_background
            && self.dec.table == dec.table
    }
}

impl ShapedRows {
    #[cfg(test)]
    pub(super) fn benchmark_stats(&self) -> (usize, usize) {
        let bytes = self
            .rows
            .iter()
            .flatten()
            .map(|row| row.glyphs.capacity() * size_of::<CollectedGlyph>())
            .sum::<usize>();
        (self.misses, bytes)
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
    }

    pub(super) fn invalidate(
        &mut self,
        index: usize,
    ) {
        if let Some(entry) = self.rows.get_mut(index) {
            *entry = None;
        }
    }

    pub(super) fn begin_frame(
        &mut self,
        snap: &TermSnapshot,
        fonts: &FontSystem,
    ) {
        if !self
            .inputs
            .as_ref()
            .is_some_and(|inputs| inputs.matches(snap, fonts))
        {
            self.clear();
            self.inputs = Some(FrameInputs {
                palette: snap.palette.clone(),
                runtime: snap.runtime_colors.clone(),
                dec: snap.dec_color.clone(),
                reverse: snap.screen_reverse,
                font_generation: fonts.font_generation(),
                drcs_generation: snap.drcs_generation,
                geometry: drcs_geometry_class(snap),
            });
        }
        let count = snap
            .rows
            .last()
            .map_or(0, |row| row.screen_row as usize + 1);
        self.rows.resize_with(count, || None);
    }

    pub(super) fn glyphs(
        &mut self,
        fonts: &mut FontSystem,
        snap: &TermSnapshot,
        row: &RowSnapshot,
        visible_cols: u32,
        block_cursor: Option<(u32, u32)>,
        blink_off: bool,
        rapid_blink_off: bool,
    ) -> &[CollectedGlyph] {
        let mut hidden = CellAttrs::empty();
        hidden.set(CellAttrs::BLINK, blink_off);
        hidden.set(CellAttrs::RAPID_BLINK, rapid_blink_off);
        let entry = &mut self.rows[row.screen_row as usize];
        if entry.as_ref().is_some_and(|cached| {
            cached.visible_cols != visible_cols
                || cached.block_cursor != block_cursor
                || cached.hidden != hidden & cached.blinks
                || !cached.fallback.is_current(fonts)
        }) {
            *entry = None;
        }
        let cached = entry.get_or_insert_with(|| {
            #[cfg(test)]
            {
                self.misses += 1;
            }
            let misses = fonts.fallback_misses();
            let glyphs = collect_row_glyphs(
                fonts,
                snap,
                row,
                row.screen_row,
                visible_cols,
                block_cursor,
                blink_off,
                rapid_blink_off,
            );
            let blinks = row_blink_attrs(snap, row);
            ShapedRow {
                glyphs,
                block_cursor,
                visible_cols,
                blinks,
                hidden: hidden & blinks,
                fallback: fonts.fallback_since(misses),
            }
        });
        &cached.glyphs
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use renderer41::TabId;
    use renderer41::frame_state::TerminalFrameMode;
    use utils41::Instant;

    use super::super::GlyphCache;
    use super::super::Overlays;
    use super::super::StartupChrome;
    use super::super::TerminalFrameCache;
    use super::super::paint_frame;
    use super::super::tests::test_frame;
    use super::super::tests::test_snapshot;
    use super::*;

    #[test]
    fn row_reuse_follows_snapshot_changes_and_paint_inputs() {
        let mut terminal = TerminalFrameCache::default();
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut snap = test_snapshot(4, 3, &[0, 1, 2]);
        for row in &mut snap.rows {
            Arc::make_mut(row).cells.fill("A".into());
        }
        Arc::make_mut(&mut snap.rows[0]).attrs[1] = CellAttrs::BLINK;
        Arc::make_mut(&mut snap.rows[1]).attrs[2] = CellAttrs::RAPID_BLINK;
        snap.cursor = None;
        snap.cursor_style.shape = config41::CursorShape::Block;
        let now = Instant::now();
        let mut draw = |snap: &TermSnapshot, fonts: &mut FontSystem, tab, slow, rapid| {
            let mut paint = |terminal: &mut TerminalFrameCache| {
                let mut frame = terminal.prepare_frame(
                    &renderer41::frame_state::TerminalFrame {
                        tab_id: TabId(tab),
                        ..test_frame(snap, &[], now)
                    },
                    now,
                );
                frame.blink_off = slow;
                frame.rapid_blink_off = rapid;
                let size =
                    winit::dpi::PhysicalSize::new(4 * fonts.cell_width, 3 * fonts.cell_height);
                let mut pixels = vec![0; (size.width * size.height) as usize];
                paint_frame(
                    &mut pixels,
                    size,
                    fonts,
                    &mut GlyphCache::new(),
                    &mut terminal.paint,
                    terminal.rows.rows(),
                    frame,
                    TerminalFrameMode::Live,
                    now,
                    false,
                    None,
                    None,
                    &Overlays::default().resolve(),
                    StartupChrome::default(),
                );
                pixels
            };
            let before = terminal.paint.shaped.misses;
            assert_eq!(
                paint(&mut terminal),
                paint(&mut TerminalFrameCache::default())
            );
            terminal.paint.shaped.misses - before
        };
        assert_eq!(draw(&snap, &mut fonts, 1, false, false), 3);
        assert_eq!(draw(&snap, &mut fonts, 1, false, false), 0);
        assert_eq!(draw(&snap, &mut fonts, 1, true, false), 1);
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 1);
        snap.cursor = Some((0, 0));
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 1);
        snap.cursor = Some((2, 1));
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 2);
        let row = Arc::make_mut(&mut snap.rows[1]);
        row.cells[0] = "B".into();
        row.generation += 1;
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 1);
        snap.screen_reverse = true;
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 3);
        snap.palette.cursor_text = Some(palette::Srgb::new(23, 45, 67));
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 3);
        snap.dec_color.lookup_table = terminal41::DecColorLookupTable::Alternate;
        assert_eq!(draw(&snap, &mut fonts, 1, true, true), 3);
        assert_eq!(draw(&snap, &mut fonts, 1, false, false), 0);
        fonts.set_scale_factor(1.0001);
        assert_eq!(draw(&snap, &mut fonts, 1, false, false), 3);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = "C".into();
        assert_eq!(draw(&snap, &mut fonts, 2, false, false), 3);
    }

    #[test]
    #[cfg(feature = "window")]
    #[ignore = "requires installed system fallback fonts; run separately with --ignored"]
    fn fallback_publication_only_retries_provisional_rows() {
        let mut fonts = FontSystem::new(None, 16.0, 1);
        fonts.wake_when_fonts_ready(std::thread::current());
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        let wait = |fonts: &mut FontSystem| {
            while !fonts.sync_loaded_fonts() {
                assert!(Instant::now() < deadline, "font worker did not publish");
                std::thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        };
        while fonts.font_discovery_pending() {
            wait(&mut fonts);
        }
        let generation = fonts.font_generation();
        let mut cache = ShapedRows::default();
        let mut snap = test_snapshot(1, 2, &[0, 1]);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = "A".into();
        Arc::make_mut(&mut snap.rows[1]).cells[0] = "\u{0378}".into();
        let mut draw = |fonts: &mut FontSystem| {
            cache.begin_frame(&snap, fonts);
            let before = cache.misses;
            for row in &snap.rows {
                cache.glyphs(fonts, &snap, row, 1, None, false, false);
            }
            cache.misses - before
        };
        let misses = fonts.fallback_misses();
        assert_eq!(draw(&mut fonts), 2);
        assert_ne!(fonts.fallback_misses(), misses, "expected a coverage scan");
        assert_eq!(draw(&mut fonts), 0);
        wait(&mut fonts);
        assert_eq!(fonts.font_generation(), generation);
        assert_eq!(draw(&mut fonts), 1);
        assert_eq!(draw(&mut fonts), 0);
    }

    #[test]
    fn downloaded_glyphs_follow_definition_and_geometry_changes() {
        let mut cache = ShapedRows::default();
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut snap = test_snapshot(1, 1, &[0]);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = font41::encode_drcs_cell(0).unwrap();
        let mut draw = |snap: &TermSnapshot| {
            cache.begin_frame(snap, &fonts);
            let glyphs = cache.glyphs(&mut fonts, snap, &snap.rows[0], 1, None, false, false);
            glyphs
                .iter()
                .any(|g| g.font_index == font41::DRCS_FONT_INDEX && g.fills_cell)
        };
        assert!(!draw(&snap));
        // Without a matching variant DRCS can reuse another geometry's bitmap.
        for (geometry, full_cell) in [
            (font41::DrcsGeometryClass::Col80Line24, true),
            (font41::DrcsGeometryClass::Col80Line36, false),
        ] {
            Arc::make_mut(&mut snap.drcs_glyphs).insert(
                (geometry, 0),
                font41::DrcsGlyphDef {
                    glyph_id: 0,
                    width: 3,
                    height: 4,
                    full_cell,
                    pixels: vec![1; 12],
                },
            );
        }
        snap.drcs_generation += 1;
        assert!(draw(&snap));
        snap.total_rows = 36;
        assert!(!draw(&snap));
    }
}
