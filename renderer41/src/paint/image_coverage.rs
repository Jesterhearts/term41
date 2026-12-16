use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::Range;

use crate::layout::ClipRect;
use crate::paint::pixel_edge;

#[derive(Default)]
pub struct ImageCoverage {
    bands: Vec<ImageCoverageBand>,
}

#[derive(PartialEq, Eq, Clone)]
pub struct ImageCoverageBand {
    rows: Range<i32>,
    columns: Vec<Range<i32>>,
}

impl ImageCoverage {
    /// Use the union of clipped image quads so overlapping images do not
    /// cause the cell background to be blended more than once.
    pub fn new(rects: impl IntoIterator<Item = ClipRect>) -> Self {
        let mut edges = Vec::new();
        for rect in rects {
            let [left, top, right, bottom] =
                [rect.left, rect.top, rect.right, rect.bottom].map(pixel_edge);
            if left < right && top < bottom {
                edges.extend([(top, left, right, true), (bottom, left, right, false)]);
            }
        }
        edges.sort_unstable();
        let mut bands: Vec<ImageCoverageBand> = Vec::new();
        let mut active = BTreeMap::<(i32, i32), usize>::new();
        let mut levels = edges.chunk_by(|a, b| a.0 == b.0).peekable();
        while let Some(edges) = levels.next() {
            let Some(next) = levels.peek() else {
                break;
            };
            for &(_, left, right, enters) in edges {
                if enters {
                    *active.entry((left, right)).or_default() += 1;
                } else if let Entry::Occupied(mut entry) = active.entry((left, right)) {
                    *entry.get_mut() -= 1;
                    if *entry.get() == 0 {
                        entry.remove();
                    }
                }
            }
            if active.is_empty() {
                continue;
            }
            let mut columns: Vec<Range<i32>> = Vec::new();
            for &(left, right) in active.keys() {
                if let Some(last) = columns.last_mut()
                    && last.end >= left
                {
                    last.end = last.end.max(right);
                } else {
                    columns.push(left..right);
                }
            }
            let (top, bottom) = (edges[0].0, next[0].0);
            if let Some(last) = bands.last_mut()
                && last.rows.end == top
                && last.columns == columns
            {
                last.rows.end = bottom;
            } else {
                bands.push(ImageCoverageBand {
                    rows: top..bottom,
                    columns,
                });
            }
        }
        Self { bands }
    }

    pub fn for_row(
        &self,
        top: f32,
        bottom: f32,
    ) -> &[ImageCoverageBand] {
        let start = self
            .bands
            .partition_point(|band| band.rows.end <= pixel_edge(top));
        let end = self
            .bands
            .partition_point(|band| band.rows.start < pixel_edge(bottom));
        &self.bands[start..end.max(start)]
    }
}

pub(super) fn partition_rect(
    rect: ClipRect,
    bands: &[ImageCoverageBand],
    mut emit: impl FnMut(ClipRect, bool),
) {
    let [left, mut top, right, bottom] =
        [rect.left, rect.top, rect.right, rect.bottom].map(pixel_edge);
    let mut emit_pixels = |left: i32, top: i32, right: i32, bottom: i32, covered| {
        if left < right && top < bottom {
            emit(
                ClipRect {
                    left: left as f32,
                    top: top as f32,
                    right: right as f32,
                    bottom: bottom as f32,
                },
                covered,
            );
        }
    };
    for band in bands {
        let first = band.columns.partition_point(|span| span.end <= left);
        let spans = &band.columns[first..];
        if spans.first().is_none_or(|span| span.start >= right) {
            continue;
        }
        let band_top = top.max(band.rows.start);
        let band_bottom = bottom.min(band.rows.end);
        emit_pixels(left, top, right, band_top, false);
        let mut x = left;
        for span in spans {
            if span.start >= right {
                break;
            }
            emit_pixels(x, band_top, span.start, band_bottom, false);
            x = span.end.min(right);
            emit_pixels(left.max(span.start), band_top, x, band_bottom, true);
        }
        emit_pixels(x, band_top, right, band_bottom, false);
        top = band_bottom;
    }
    emit_pixels(left, top, right, bottom, false);
}
