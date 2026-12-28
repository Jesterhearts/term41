use std::collections::BTreeMap;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::OnceLock;

use parking_lot::Mutex;

use super::PlacedImage;
use super::clear_anchored_cells;
use super::rebase_images_after_front_trim;

type Placements = BTreeMap<u64, PlacedImage>;

#[derive(Debug, Clone, Copy, Default)]
struct ImageBounds {
    roots: Option<(usize, usize)>,
    erasable: Option<(usize, usize)>,
}

fn include_row(
    bounds: &mut Option<(usize, usize)>,
    row: usize,
) {
    *bounds = Some(bounds.map_or((row, row), |(first, last)| (first.min(row), last.max(row))));
}

/// Only the live screen scrolls. Archived maps always have local coordinates.
/// The map lives in `current` except while a uniform row shift is pending.
#[derive(Debug)]
pub(crate) struct ScreenImages {
    current: OnceLock<Placements>,
    pending: Mutex<Placements>,
    shift: usize,
    /// Inclusive row bounds in current grid coordinates. Mutable map access
    /// invalidates them, including insertion, reflow and partial scrolls.
    bounds: Option<ImageBounds>,
}

impl Default for ScreenImages {
    fn default() -> Self {
        Self {
            current: Placements::new().into(),
            pending: Mutex::default(),
            shift: 0,
            bounds: Some(ImageBounds::default()),
        }
    }
}

impl ScreenImages {
    pub(crate) fn has_placements(&self) -> bool {
        // An unmaterialized shift always contains at least one root.
        self.current.get().is_none_or(|images| !images.is_empty())
    }

    fn bounds(&mut self) -> ImageBounds {
        if let Some(bounds) = self.bounds {
            return bounds;
        }
        let mut bounds = ImageBounds::default();
        for image in self.values() {
            debug_assert!(image.is_kitty_placement() || image.relative_to.is_none());
            if image.relative_to.is_none() {
                include_row(&mut bounds.roots, image.row);
            }
            if !image.is_kitty_placement() {
                include_row(&mut bounds.erasable, image.row);
            }
        }
        self.bounds = Some(bounds);
        bounds
    }

    pub(crate) fn trim_front(
        &mut self,
        popped: usize,
    ) {
        if popped == 0 {
            return;
        }
        let bounds = self.bounds();
        let Some((first, last)) = bounds.roots else {
            return;
        };
        if popped > first {
            // Preserve per-scroll crop rounding, budget release and pruning
            // of children as soon as the cut reaches a root.
            rebase_images_after_front_trim(self, popped);
            return;
        }
        if let Some(images) = self.current.take() {
            debug_assert!(self.pending.get_mut().is_empty());
            *self.pending.get_mut() = images;
            self.shift = 0;
        }
        self.shift += popped;
        self.bounds = Some(ImageBounds {
            roots: Some((first - popped, last - popped)),
            erasable: bounds
                .erasable
                .map(|(first, last)| (first - popped, last - popped)),
        });
    }

    pub(crate) fn clear_written_cells(
        &mut self,
        row: usize,
        left: usize,
        right: usize,
    ) {
        let bounds = self.bounds();
        if let Some((first, last)) = bounds.erasable
            && (first..=last).contains(&row)
        {
            let before = self.len();
            clear_anchored_cells(self, row, row + 1, left, right);
            if self.len() == before {
                self.bounds = Some(bounds);
            }
        }
    }
}

impl Deref for ScreenImages {
    type Target = Placements;

    fn deref(&self) -> &Placements {
        // A snapshot can be the first reader after a scroll. OnceLock
        // publishes the moved map to all readers without copying placements.
        self.current.get_or_init(|| {
            let mut images = std::mem::take(&mut *self.pending.lock());
            for image in images
                .values_mut()
                .filter(|image| image.relative_to.is_none())
            {
                image.row -= self.shift;
            }
            images
        })
    }
}

impl DerefMut for ScreenImages {
    fn deref_mut(&mut self) -> &mut Placements {
        let _ = Deref::deref(self);
        self.bounds = None;
        self.current.get_mut().expect("materialized image map")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::placement::KittyPlacementGeometry;
    use crate::screen::placement::PlacementKind;
    use crate::screen::placement::PlacementParent;
    use crate::screen::placement::RelativePlacement;
    use crate::screen::placement::SixelPlacementGeometry;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

    #[test]
    fn text_scrolls_accumulate_until_read_or_overwrite() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        term.process(b"\x1b[6;1H");
        let id = place_test_image(&mut term, 4, 0, 16);
        term.process(b"\r\nabc\r\ndef");
        assert!(term.pane.active.images.current.get().is_none());
        assert_eq!(term.pane.active.images[&id].row, 2);
        term.process(b"\r\nmore");
        assert_eq!(term.pane.active.images[&id].row, 1);
        term.process(b"\r\n\x1b[HX");
        assert!(!term.pane.active.images.contains_key(&id));
    }

    #[test]
    fn text_over_kitty_only_roots_does_not_materialize_scrolled_images() {
        const PLACEMENTS: usize = 16;
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        term.process(b"\x1b[5;1H\x1b_Ga=T,f=32,s=1,v=1,i=7,p=1,C=1,q=2;/wAA/w==\x1b\\");
        for placement in 2..=PLACEMENTS {
            term.process(format!("\x1b_Ga=p,i=7,p={placement},C=1,q=2\x1b\\").as_bytes());
        }
        assert_eq!(term.pane.active.images.len(), PLACEMENTS);

        term.process(b"\x1b[6;1H\n\x1b[4;1Htext");
        assert!(term.pane.active.images.current.get().is_none());
        assert_eq!(term.pane.active.images.len(), PLACEMENTS);
        assert!(term.pane.active.images.values().all(|image| image.row == 3));
    }

    #[test]
    fn region_scroll_moves_only_the_rebased_anchors_in_the_region() {
        let mut term = TestTerm::new(8, 8, 0, 16, 8);
        let inside = place_test_image(&mut term, 5, 0, 16);
        let footer = place_test_image(&mut term, 7, 0, 16);
        term.process(b"\x1b[2S\x1b[2;5r\x1b[S");
        assert_eq!(term.pane.active.images[&inside].row, 2);
        assert_eq!(term.pane.active.images[&footer].row, 5);
    }

    #[test]
    fn insertion_after_scroll_changes_the_next_cut() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        let old = place_test_image(&mut term, 5, 0, 16);
        term.pane.active.images.trim_front(2);
        let new = place_test_image(&mut term, 0, 0, 16);
        term.pane.active.images.trim_front(1);
        assert!(!term.pane.active.images.contains_key(&new));
        assert_eq!(term.pane.active.images[&old].row, 2);
    }

    #[test]
    fn clipping_preserves_relative_rows_until_the_root_is_removed() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        let root = place_test_image(&mut term, 3, 0, 32);
        let child = place_test_image(&mut term, 0, 0, 16);
        let images = &mut term.pane.active.images;
        let image = images.get_mut(&root).unwrap();
        let pixels = image.kind.inline_pixels().unwrap().clone();
        image.kind = PlacementKind::Sixel(
            pixels,
            SixelPlacementGeometry {
                cell_height: 16,
                clipped_top_px: 0,
                clip_rows: None,
            },
        );
        let relative = images.get_mut(&child).unwrap();
        let pixels = relative.kind.inline_pixels().unwrap().clone();
        relative.kind = PlacementKind::KittyInline(
            pixels,
            KittyPlacementGeometry {
                source_size: (1, 16),
                cell_span: (0, 0),
                offsets: (0, 0),
                cell_size: (8, 16),
                clipped_rows: 0,
                clipped_pixels: 0,
                crop: 0.0,
            },
        );
        relative.relative_to = Some(RelativePlacement {
            parent: PlacementParent::Physical(root),
            row_offset: 1,
            col_offset: 0,
        });
        images.trim_front(2);
        images.clear_written_cells(2, 0, 1);
        assert!(images.current.get().is_none());
        images.trim_front(1);
        images.trim_front(1);
        assert_eq!(images[&root].display_height, 16);
        let PlacementKind::Sixel(_, geometry) = &images[&root].kind else {
            panic!("expected a sixel placement");
        };
        assert_eq!(geometry.clipped_top_px, 16);
        assert_eq!(images[&child].row, 0);
        images.trim_front(1);
        assert!(images.is_empty());
    }

    #[test]
    #[ignore = "run with --release --ignored --nocapture to time image scrolling"]
    fn benchmark_image_scroll() {
        use std::hint::black_box;

        use utils41::Instant;

        for count in [0, 100, 1000] {
            for deferred in [false, true] {
                let mut term = TestTerm::new(80, 24, 10000, 16, 8);
                for i in 0..count {
                    place_test_image(&mut term, 9000 + i, 0, 16);
                }
                let images = &mut term.pane.active.images;
                let start = Instant::now();
                if deferred {
                    for _ in 0..8000 {
                        images.trim_front(1);
                        images.clear_written_cells(10023, 0, 80);
                    }
                } else {
                    let images: &mut Placements = images;
                    for _ in 0..8000 {
                        rebase_images_after_front_trim(images, 1);
                        clear_anchored_cells(images, 10023, 10024, 0, 80);
                    }
                }
                let rows = black_box(images.values().map(|image| image.row).sum::<usize>());
                let elapsed = start.elapsed();
                assert_eq!(rows, (1000..1000 + count).sum::<usize>());
                eprintln!("{count} placements, deferred={deferred}: {elapsed:?}");
            }
        }
    }
}
