use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::paint::RowColorInputs;
use renderer41::paint::row_blink_attrs;
use renderer41::text::CollectedGlyph;
use renderer41::text::collect_row_glyphs;
use renderer41::text::drcs_geometry_class;
use terminal41::RowSnapshot;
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
}

// Foregrounds determine both glyph color and where ligatures may form.
struct FrameInputs {
    colors: RowColorInputs,
    font_generation: u64,
    drcs_generation: u64,
    geometry: font41::DrcsGeometryClass,
}

impl FrameInputs {
    fn matches(
        &self,
        snap: &TermSnapshot,
        fonts: &FontSystem,
    ) -> bool {
        self.font_generation == fonts.font_generation()
            && self.drcs_generation == snap.drcs_generation
            && self.geometry == drcs_geometry_class(snap)
            && self.colors.matches(snap)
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
                colors: RowColorInputs::new(snap),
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
        }) {
            *entry = None;
        }
        let cached = entry.get_or_insert_with(|| {
            #[cfg(test)]
            {
                self.misses += 1;
            }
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
            }
        });
        &cached.glyphs
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use renderer41::Overlays;
    use renderer41::frame_state::TerminalFrame;
    use utils41::Instant;
    use view41::ViewId;

    use super::super::painter::Painter;
    use super::super::painter::StartupChrome;
    use super::super::tests::test_frame;
    use super::super::tests::test_snapshot;
    use super::*;

    #[test]
    fn row_reuse_follows_snapshot_changes_and_paint_inputs() {
        let now = Instant::now();
        let mut painter = Painter::terminal(FontSystem::embedded(16.0, 1), now);
        let mut snap = test_snapshot(4, 3, &[0, 1, 2]);
        for row in &mut snap.rows {
            Arc::make_mut(row).cells.fill("A".into());
        }
        Arc::make_mut(&mut snap.rows[0]).attrs[1] = CellAttrs::BLINK;
        Arc::make_mut(&mut snap.rows[1]).attrs[2] = CellAttrs::RAPID_BLINK;
        snap.cursor = None;
        snap.cursor_style.blink = false;
        snap.cursor_style.shape = config41::CursorShape::Block;
        let mut draw = |snap: &TermSnapshot, scale: Option<f32>, tab, slow, rapid| {
            let elapsed_ms = match (slow, rapid) {
                (false, false) => 0,
                (false, true) => 250,
                (true, false) => 500,
                (true, true) => 750,
            };
            let sampled_at = now + Duration::from_millis(elapsed_ms);
            if let Some(scale) = scale {
                painter.font_system.set_scale_factor(scale);
                painter.glyph_cache.clear();
            }
            let view_id = ViewId(tab);
            let before = painter
                .pane_caches
                .get(&view_id)
                .map_or(0, |cache| cache.paint.shaped.misses);
            let size = (
                4 * painter.font_system.cell_width(),
                3 * painter.font_system.cell_height(),
            );
            let mut cached_pixels = vec![0; (size.0 * size.1) as usize];
            painter.draw(
                &mut cached_pixels,
                size,
                TerminalFrame {
                    view_id,
                    ..test_frame(snap, &[], sampled_at)
                },
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            let mut fresh = Painter::terminal(FontSystem::embedded(16.0, 1), now);
            if let Some(scale) = scale {
                fresh.font_system.set_scale_factor(scale);
            }
            let mut fresh_pixels = vec![0; (size.0 * size.1) as usize];
            fresh.draw(
                &mut fresh_pixels,
                size,
                TerminalFrame {
                    view_id,
                    ..test_frame(snap, &[], sampled_at)
                },
                &Overlays::default().resolve(),
                StartupChrome::default(),
            );
            assert_eq!(cached_pixels, fresh_pixels);
            painter.pane_caches[&view_id].paint.shaped.misses - before
        };
        assert_eq!(draw(&snap, None, 1, false, false), 3);
        assert_eq!(draw(&snap, None, 1, false, false), 0);
        assert_eq!(draw(&snap, None, 1, true, false), 1);
        assert_eq!(draw(&snap, None, 1, true, true), 1);
        snap.cursor = Some((0, 0));
        assert_eq!(draw(&snap, None, 1, true, true), 1);
        snap.cursor = Some((2, 1));
        assert_eq!(draw(&snap, None, 1, true, true), 2);
        let row = Arc::make_mut(&mut snap.rows[1]);
        row.cells[0] = "B".into();
        row.generation += 1;
        assert_eq!(draw(&snap, None, 1, true, true), 1);
        snap.screen_reverse = true;
        assert_eq!(draw(&snap, None, 1, true, true), 3);
        std::sync::Arc::make_mut(&mut snap.palette).cursor_text =
            Some(palette::Srgb::new(23, 45, 67));
        assert_eq!(draw(&snap, None, 1, true, true), 3);
        std::sync::Arc::make_mut(&mut snap.dec_color).lookup_table =
            terminal41::DecColorLookupTable::Alternate;
        assert_eq!(draw(&snap, None, 1, true, true), 3);
        assert_eq!(draw(&snap, None, 1, false, false), 0);
        assert_eq!(draw(&snap, Some(1.0001), 1, false, false), 3);
        Arc::make_mut(&mut snap.rows[0]).cells[0] = "C".into();
        assert_eq!(draw(&snap, Some(1.0001), 2, false, false), 3);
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
                .any(|g| g.font_id == font41::FontId::Drcs && g.fills_cell)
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
