use std::collections::BTreeMap;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::OnceLock;

use parking_lot::Mutex;

use super::PlacedImage;
use super::clear_anchored_cells;
use super::rebase_images_after_front_trim;

type Placements = BTreeMap<u64, PlacedImage>;

#[derive(Debug, Clone, Copy)]
enum RootBounds {
    Unknown,
    // Virtual placements can have children without any physical roots.
    Empty,
    Rows(usize, usize),
}

/// Only the live screen scrolls. Archived maps always have local coordinates.
/// The map lives in `current` except while a uniform row shift is pending.
#[derive(Debug)]
pub(crate) struct ScreenImages {
    current: OnceLock<Placements>,
    pending: Mutex<Placements>,
    shift: usize,
    /// Inclusive root bounds in current grid coordinates. Any mutable access
    /// invalidates them, including insertion, reflow and partial scrolls.
    bounds: RootBounds,
}

impl Default for ScreenImages {
    fn default() -> Self {
        Self {
            current: Placements::new().into(),
            pending: Mutex::default(),
            shift: 0,
            bounds: RootBounds::Unknown,
        }
    }
}

impl ScreenImages {
    fn root_bounds(&mut self) -> RootBounds {
        if matches!(self.bounds, RootBounds::Unknown) {
            // Writes only erase non-Kitty images. They all have physical
            // anchors, so root bounds also cover every erasable placement.
            let mut rows = self
                .values()
                .filter(|image| {
                    debug_assert!(image.is_kitty || image.relative_to.is_none());
                    image.relative_to.is_none()
                })
                .map(|image| image.row);
            self.bounds = match rows.next() {
                None => RootBounds::Empty,
                Some(first) => {
                    let (min, max) = rows.fold((first, first), |(min, max), row| {
                        (min.min(row), max.max(row))
                    });
                    RootBounds::Rows(min, max)
                }
            };
        }
        self.bounds
    }

    pub(crate) fn trim_front(
        &mut self,
        popped: usize,
    ) {
        if popped == 0 {
            return;
        }
        let RootBounds::Rows(first, last) = self.root_bounds() else {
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
        self.bounds = RootBounds::Rows(first - popped, last - popped);
    }

    pub(crate) fn clear_written_cells(
        &mut self,
        row: usize,
        left: usize,
        right: usize,
    ) {
        if let RootBounds::Rows(first, last) = self.root_bounds()
            && (first..=last).contains(&row)
        {
            let before = self.len();
            clear_anchored_cells(self, row, row + 1, left, right);
            if self.len() == before {
                self.bounds = RootBounds::Rows(first, last);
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
        self.bounds = RootBounds::Unknown;
        self.current.get_mut().expect("materialized image map")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::PlacementParent;
    use crate::image::RelativePlacement;
    use crate::image::SixelPlacementGeometry;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

    #[test]
    fn text_scrolls_accumulate_until_read_or_overwrite() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        term.process(b"\x1b[6;1H");
        let id = place_test_image(&mut term, 4, 0, 16);
        term.process(b"\r\nabc\r\ndef");
        assert!(term.active.images.current.get().is_none());
        assert_eq!(term.active.images[&id].row, 2);
        term.process(b"\r\nmore");
        assert_eq!(term.active.images[&id].row, 1);
        term.process(b"\r\n\x1b[HX");
        assert!(!term.active.images.contains_key(&id));
    }

    #[test]
    fn region_scroll_moves_only_the_rebased_anchors_in_the_region() {
        let mut term = TestTerm::new(8, 8, 0, 16, 8);
        let inside = place_test_image(&mut term, 5, 0, 16);
        let footer = place_test_image(&mut term, 7, 0, 16);
        term.process(b"\x1b[2S\x1b[2;5r\x1b[S");
        assert_eq!(term.active.images[&inside].row, 2);
        assert_eq!(term.active.images[&footer].row, 5);
    }

    #[test]
    fn insertion_after_scroll_changes_the_next_cut() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        let old = place_test_image(&mut term, 5, 0, 16);
        term.active.images.trim_front(2);
        let new = place_test_image(&mut term, 0, 0, 16);
        term.active.images.trim_front(1);
        assert!(!term.active.images.contains_key(&new));
        assert_eq!(term.active.images[&old].row, 2);
    }

    #[test]
    fn clipping_preserves_relative_rows_until_the_root_is_removed() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        let root = place_test_image(&mut term, 3, 0, 32);
        let child = place_test_image(&mut term, 0, 0, 16);
        let images = &mut term.active.images;
        images.get_mut(&root).unwrap().sixel_geometry = Some(SixelPlacementGeometry {
            cell_height: 16,
            clipped_top_px: 0,
            clip_rows: None,
        });
        let relative = images.get_mut(&child).unwrap();
        relative.is_kitty = true;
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
        assert_eq!(images[&root].sixel_geometry.unwrap().clipped_top_px, 16);
        assert_eq!(images[&child].row, 0);
        images.trim_front(1);
        assert!(images.is_empty());
    }

    #[test]
    #[ignore = "run with --release --ignored --nocapture to time image scrolling"]
    fn benchmark_image_scroll() {
        use std::hint::black_box;
        use std::time::Instant;

        for count in [0, 100, 1000] {
            for deferred in [false, true] {
                let mut term = TestTerm::new(80, 24, 10000, 16, 8);
                for i in 0..count {
                    place_test_image(&mut term, 9000 + i, 0, 16);
                }
                let images = &mut term.active.images;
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
