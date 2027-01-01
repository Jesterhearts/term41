//! Shared test builders and recording sinks for `renderer41`, `renderer-sw41`,
//! and `renderer-hw41`.

use font41::FontSystem;
use font41::GlyphRasterRequest;
use palette::Srgb;
use palette::Srgba;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;
use view41::ViewId;

use crate::frame_state::TerminalFrame;
use crate::frame_state::TerminalFrameMode;
use crate::layout::FrameLayout;
use crate::paint::CachedGlyph;
use crate::paint::ChromePaintSink;
use crate::paint::ChromeRectMode;
use crate::paint::GlyphLookup;
use crate::paint::RowGlyphSink;
use crate::row_cache::blank_row;
use crate::text::GlyphPlacement;
use crate::text::GlyphRaster;
use crate::text::TerminalGlyphPlacement;

/// Build a zero-chrome `FrameLayout` with the given cell pitch.
pub fn plain_layout(
    cell_w: f32,
    cell_h: f32,
) -> FrameLayout {
    FrameLayout {
        cell_w,
        cell_h,
        baseline: 0.0,
        gutter_px: 0.0,
        tab_bar_h: 0.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    }
}

/// Build a `TermSnapshot` populated with blank rows at `row_indices`.
pub fn blank_snapshot(
    cols: u32,
    rows: u32,
    row_indices: &[u32],
) -> TermSnapshot {
    let mut snap = terminal41::test_support::empty_snapshot(cols, rows);
    snap.rows = row_indices
        .iter()
        .map(|&screen_row| {
            let mut row = blank_row(screen_row, cols, &snap.palette);
            row.generation = screen_row as u64 + 1;
            row.into()
        })
        .collect();
    snap
}

/// Build a `TermSnapshot` populated with blank rows for `0..rows`.
pub fn full_snapshot(
    cols: u32,
    rows: u32,
) -> TermSnapshot {
    let mut snap = terminal41::test_support::empty_snapshot(cols, rows);
    snap.rows = (0..rows)
        .map(|screen_row| {
            let mut row = blank_row(screen_row, cols, &snap.palette);
            row.generation = screen_row as u64 + 1;
            row.into()
        })
        .collect();
    snap
}

/// Build a live `TerminalFrame` for view 1 with no active selection or hovered
/// link.
pub fn test_terminal_frame<'a>(
    snapshot: &'a TermSnapshot,
    images: &'a [VisibleImage],
    blink_sampled_at: Instant,
) -> TerminalFrame<'a> {
    TerminalFrame {
        view_id: ViewId(1),
        snapshot,
        images,
        mode: TerminalFrameMode::Live,
        blink_sampled_at,
        selection: None,
        hovered_link: None,
    }
}

/// Rectangle emitted to [`RecordingChromeSink`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedChromeRect {
    pub rect: (f32, f32, f32, f32),
    pub color: Srgb<u8>,
    pub alpha: u8,
    pub mode: ChromeRectMode,
}

/// Glyph placement emitted to [`RecordingChromeSink`].
#[derive(Debug, Clone)]
pub struct RecordedChromeGlyph {
    pub placement: GlyphPlacement,
    pub color: Srgb<u8>,
}

/// In-memory [`ChromePaintSink`] that rasterizes via `FontSystem` and records
/// every emitted rectangle and glyph without needing a GPU or pixel buffer.
#[derive(Default)]
pub struct RecordingChromeSink {
    pub rects: Vec<RecordedChromeRect>,
    pub glyphs: Vec<RecordedChromeGlyph>,
    pub pin_after: Option<usize>,
    lookups: usize,
}

impl ChromePaintSink for RecordingChromeSink {
    type Glyph = ();

    fn push_rect(
        &mut self,
        rect: (f32, f32, f32, f32),
        color: Srgb<u8>,
        alpha: u8,
        mode: ChromeRectMode,
    ) {
        self.rects.push(RecordedChromeRect {
            rect,
            color,
            alpha,
            mode,
        });
    }

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph> {
        let raster = request.rasterize(fonts);
        if raster.width == 0 || raster.height == 0 {
            return GlyphLookup::Empty;
        }
        if self.pin_after.is_some_and(|limit| self.lookups >= limit) {
            return GlyphLookup::Pinned;
        }
        self.lookups += 1;
        GlyphLookup::Ready(CachedGlyph {
            glyph: (),
            raster: GlyphRaster {
                size: [raster.width, raster.height],
                bearing: [raster.bearing_x, raster.bearing_y],
                ink_rows: raster.ink_rows(),
                is_color: raster.is_color,
            },
        })
    }

    fn push_glyph(
        &mut self,
        _glyph: &Self::Glyph,
        placement: GlyphPlacement,
        color: Srgb<u8>,
    ) {
        self.glyphs.push(RecordedChromeGlyph { placement, color });
    }
}

/// Glyph placement emitted to [`RecordingRowGlyphSink`].
#[derive(Debug, Clone)]
pub struct RecordedRowGlyph {
    pub placement: TerminalGlyphPlacement,
    pub fg: Srgba<u8>,
    pub raster_foreground: [u8; 3],
}

/// In-memory [`RowGlyphSink`] for testing shared row glyph placement and
/// atlas-pinning retry handling directly inside `renderer41`.
#[derive(Default)]
pub struct RecordingRowGlyphSink {
    pub glyphs: Vec<RecordedRowGlyph>,
    pub pinned_count: usize,
    pub pin_after: Option<usize>,
    lookups: usize,
}

impl RecordingRowGlyphSink {
    pub fn lookup_count(&self) -> usize {
        self.lookups
    }
}

impl RowGlyphSink for RecordingRowGlyphSink {
    type Glyph = [u8; 3];

    fn lookup_glyph(
        &mut self,
        fonts: &mut FontSystem,
        request: GlyphRasterRequest<'_>,
    ) -> GlyphLookup<Self::Glyph> {
        let raster = request.rasterize(fonts);
        if raster.width == 0 || raster.height == 0 {
            return GlyphLookup::Empty;
        }
        if self.pin_after.is_some_and(|limit| self.lookups >= limit) {
            return GlyphLookup::Pinned;
        }
        self.lookups += 1;
        GlyphLookup::Ready(CachedGlyph {
            glyph: request.foreground,
            raster: GlyphRaster {
                size: [raster.width, raster.height],
                bearing: [raster.bearing_x, raster.bearing_y],
                ink_rows: raster.ink_rows(),
                is_color: raster.is_color,
            },
        })
    }

    fn push_glyph(
        &mut self,
        &raster_foreground: &Self::Glyph,
        placement: TerminalGlyphPlacement,
        fg: Srgba<u8>,
    ) {
        self.glyphs.push(RecordedRowGlyph {
            placement,
            fg,
            raster_foreground,
        });
    }

    fn on_glyph_pinned(&mut self) {
        self.pinned_count += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::paint::emit_row_glyphs;
    use crate::paint::paint_status_line_chrome;
    use crate::text::collect_row_glyphs;

    #[test]
    fn recording_row_glyph_sink_tracks_placements_and_atlas_pins() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut snap = full_snapshot(4, 1);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.cells[0] = "A".into();
        row.cells[1] = "B".into();
        row.cells[2] = "C".into();
        let layout = plain_layout(fonts.cell_width() as f32, fonts.cell_height() as f32);
        let glyphs = collect_row_glyphs(&mut fonts, &snap, &snap.rows[0], 4, false, false);
        assert_eq!(glyphs.len(), 4);

        let mut sink = RecordingRowGlyphSink {
            pin_after: Some(2),
            ..Default::default()
        };
        let ctx = crate::paint::RowEmitContext::new(
            &snap,
            &snap.rows[0],
            &layout,
            (0.0, layout.cell_h),
            false,
            None,
        );
        emit_row_glyphs(&mut sink, &mut fonts, &ctx, &glyphs);
        assert_eq!(sink.glyphs.len(), 2);
        assert_eq!(sink.pinned_count, 1);
    }

    #[test]
    fn recording_chrome_sink_captures_status_line_borders_and_marker() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut snap = full_snapshot(8, 2);
        snap.status_line_row = Some(1);
        let layout = FrameLayout::new(&fonts, 12, false, 64);
        let mut sink = RecordingChromeSink::default();

        paint_status_line_chrome(&mut sink, &mut fonts, &snap, 160.0, &layout);

        assert_eq!(sink.rects.len(), 4);
        assert_eq!(sink.glyphs.len(), 1);
    }
}
