use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ops::Range;

use utils41::Instant;

use super::CellDimensions;
use super::animation;
use super::file::record_spatial_delete;
use crate::PlacedImage;
use crate::Screen;
use crate::Viewport;
use crate::image::VirtualAnchors;
use crate::image::image_screen_column;
use crate::image::kitty_placement_is_current;
use crate::image::positioned_anchor;
use crate::image::resolve_placement_anchor;
use crate::image::screen_images;
use crate::screen;

pub(super) fn kitty_delete_selector_supported(selector: u8) -> bool {
    matches!(
        selector.to_ascii_lowercase(),
        0 | b'a' | b'c' | b'f' | b'i' | b'n' | b'p' | b'q' | b'r' | b'x' | b'y' | b'z'
    )
}

pub(super) struct SpatialDelete {
    rows: Option<Range<i64>>,
    columns: Option<Range<i64>>,
    layer: Option<i32>,
}

impl SpatialDelete {
    pub(super) fn from_command(
        cmd: &image41::kitty::KittyCommand,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let selector = cmd.delete.to_ascii_lowercase();
        let (rows, columns) = match selector {
            0 | b'a' => return Some(Self::visible(screen, viewport)),
            b'c' => {
                let row = screen::active_row_index(screen, viewport);
                let col = crate::parser::visible_cursor_column(screen, viewport);
                (Some(row), Some(cell_screen_columns(screen, row, col)))
            }
            b'p' | b'q' | b'y' => {
                let view = screen::screen_viewport(screen, viewport);
                let row =
                    view.top_index(screen.grid.rows.len()) + cmd.src_y.saturating_sub(1) as usize;
                let col = cmd.src_x.saturating_sub(1);
                let columns = (selector != b'y').then(|| cell_screen_columns(screen, row, col));
                (Some(row), columns)
            }
            b'x' => {
                let col = i64::from(cmd.src_x.saturating_sub(1));
                (None, Some(col..col + 1))
            }
            _ => return None,
        };
        Some(Self {
            rows: rows.map(|row| row as i64..row as i64 + 1),
            columns,
            layer: (selector == b'q').then_some(cmd.z_index),
        })
    }

    fn visible(
        screen: &Screen,
        viewport: &Viewport,
    ) -> Self {
        let view = screen::screen_viewport(screen, viewport);
        let top = view.top_index(screen.grid.rows.len()) as i64;
        Self {
            rows: Some(top..top + i64::from(view.rows)),
            columns: Some(0..i64::from(view.cols)),
            layer: None,
        }
    }

    pub(super) fn at_anchor(
        &self,
        (row, col): (i64, i64),
        z_index: i32,
        cell_size: CellDimensions,
    ) -> Option<SpatialDeleteHit> {
        if self.layer.is_some_and(|layer| layer != z_index) {
            return None;
        }
        let relative_pixels = |range: &Range<i64>, anchor: i64, pitch: u32| {
            let edge = |cell| (i128::from(cell) - i128::from(anchor)) * i128::from(pitch);
            edge(range.start)..edge(range.end)
        };
        let rows = self
            .rows
            .as_ref()
            .map(|rows| relative_pixels(rows, row, cell_size.height));
        let columns = self
            .columns
            .as_ref()
            .map(|cols| relative_pixels(cols, col, cell_size.width));
        Some(SpatialDeleteHit {
            rows,
            columns,
            cell_size,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SpatialDeleteHit {
    rows: Option<Range<i128>>,
    columns: Option<Range<i128>>,
    pub(super) cell_size: CellDimensions,
}

impl SpatialDeleteHit {
    pub(super) fn can_hit_untrimmed(&self) -> bool {
        self.rows.as_ref().is_none_or(|rows| rows.end > 0)
            && self.columns.as_ref().is_none_or(|cols| cols.end > 0)
    }

    pub(super) fn intersects(
        &self,
        (left, top, width, height): (f32, f32, f32, f32),
    ) -> bool {
        let overlaps = |range: &Range<i128>, start: f32, end: f32| {
            f64::from(start).max(range.start as f64) < f64::from(end).min(range.end as f64)
        };
        // Crop any part of a trimmed image above its anchor.
        self.rows
            .as_ref()
            .is_none_or(|rows| overlaps(rows, top.max(0.0), top + height))
            && self
                .columns
                .as_ref()
                .is_none_or(|cols| overlaps(cols, left, left + width))
    }
}

pub(super) fn handle_kitty_delete(
    cmd: &image41::kitty::KittyCommand,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    store: &mut image41::kitty::KittyImageStore,
    chunked: &mut image41::kitty::ChunkedTransmission,
    cell_size: CellDimensions,
) {
    chunked.clear();
    if !kitty_delete_selector_supported(cmd.delete) {
        return;
    }
    let uppercase = cmd.delete.is_ascii_uppercase();
    let selector = cmd.delete.to_ascii_lowercase();
    let mut affected = HashSet::new();
    if uppercase && selector != b'f' {
        for screen in [&*screen, &*stash] {
            affected.extend(screen_images::placed_kitty_image_ids(screen));
        }
    }
    let virtual_anchors = if matches!(selector, 0 | b'a' | b'c' | b'p' | b'q' | b'x' | b'y') {
        screen_images::virtual_placement_anchors(screen, viewport.cols, &store.placement_index())
    } else {
        VirtualAnchors::new()
    };
    let rendered_base = screen_images::image_active_rendered_base(screen);
    match selector {
        b'f' => {
            if let Ok(id) = animation::existing_image_id(cmd, store) {
                let _ = store.delete_frame(id, cmd.rows, uppercase, Instant::now());
                if store.get(id).is_none() {
                    crate::screen::retain_images(screen, |img| {
                        img.shared_kitty_image_id() != Some(id)
                    });
                }
            }
        }
        b'i' | b'n' => {
            let Some(id) = store.resolve_existing_id(cmd) else {
                return;
            };
            if uppercase
                && (cmd.placement_id == 0
                    || store.virtual_placement(id, cmd.placement_id).is_some())
            {
                affected.insert(id);
            }
            if cmd.placement_id != 0 {
                crate::screen::retain_images(screen, |img| {
                    img.shared_kitty_placement() != Some((id, Some(cmd.placement_id)))
                });
                store.remove_virtual_placements(id, Some(cmd.placement_id));
            } else {
                crate::screen::retain_images(screen, |img| img.shared_kitty_image_id() != Some(id));
                if uppercase {
                    crate::screen::retain_images(stash, |img| {
                        img.shared_kitty_image_id() != Some(id)
                    });
                }
                store.remove_virtual_placements(id, None);
            }
        }
        0 | b'a' | b'c' | b'p' | b'q' | b'x' | b'y' => {
            let spatial = SpatialDelete::from_command(cmd, screen, viewport)
                .expect("validated spatial selector");
            delete_spatial_placements(
                screen,
                store,
                cell_size,
                &virtual_anchors,
                rendered_base,
                &spatial,
            );
        }
        b'r' => {
            let lo = cmd.src_x;
            let hi = cmd.src_y;
            crate::screen::retain_images(screen, |img| {
                img.shared_kitty_image_id()
                    .map(|id| id < lo || id > hi)
                    .unwrap_or(true)
            });
            store.remove_virtual_placements_range(lo, hi);
            if uppercase {
                affected.extend(store.image_ids().filter(|id| (lo..=hi).contains(id)));
            }
        }
        b'z' => {
            crate::screen::retain_images(screen, |img| {
                !img.is_kitty_placement() || img.z_index != cmd.z_index
            });
        }
        _ => unreachable!("validated Kitty delete selector"),
    }
    let detached = remove_detached_screen_placements(screen, store);
    let stashed_detached = remove_detached_screen_placements(stash, store);
    if uppercase {
        affected.extend(detached);
        affected.extend(stashed_detached);
    }
    reclaim_kitty_images(affected, [screen, stash], store);
}

pub(super) fn reclaim_kitty_images(
    mut affected: HashSet<u32>,
    screens: [&Screen; 2],
    store: &mut image41::kitty::KittyImageStore,
) {
    if affected.is_empty() {
        return;
    }
    for screen in screens {
        for id in screen_images::placed_kitty_image_ids(screen) {
            affected.remove(&id);
            if affected.is_empty() {
                return;
            }
        }
    }
    // Placeholder text can only reference images with a virtual placement.
    // Keep those images even if the text is offscreen or temporarily absent.
    for id in affected {
        if store.virtual_placement(id, 0).is_none() {
            store.remove(id);
        }
    }
}

pub(super) fn remove_detached_screen_placements(
    screen: &mut Screen,
    store: &image41::kitty::KittyImageStore,
) -> Vec<u32> {
    std::iter::once(&mut *screen.images)
        .chain(screen.archive.images_mut())
        .flat_map(|images| remove_detached_placements(images, store))
        .collect()
}

fn remove_detached_placements(
    images: &mut BTreeMap<u64, PlacedImage>,
    store: &image41::kitty::KittyImageStore,
) -> impl Iterator<Item = u32> {
    let index = store.placement_index();
    images.retain(|_, image| kitty_placement_is_current(image, &index));
    let removed: Vec<_> = images
        .values()
        .filter_map(|image| {
            let relative = image.relative_to?;
            resolve_placement_anchor(images, &index, relative, None)
                .is_err()
                .then_some(image.id)
        })
        .collect();
    removed
        .into_iter()
        .filter_map(|id| images.remove(&id)?.shared_kitty_image_id())
        .collect::<Vec<_>>()
        .into_iter()
}

fn remove_positioned_kitty(
    screen: &mut Screen,
    store: &image41::kitty::KittyImageStore,
    virtual_anchors: &VirtualAnchors,
    rendered_base: usize,
    mut matches: impl FnMut(&PlacedImage, (i64, i64)) -> bool,
) {
    let index = store.placement_index();
    let removed: Vec<_> = screen
        .images
        .values()
        // A cell-size change can hide a placement even when its render fit has a rectangle.
        .filter(|image| {
            image.is_kitty_placement() && image.display_width != 0 && image.display_height != 0
        })
        .filter_map(|image| {
            let (row, col) = positioned_anchor(
                image,
                &screen.images,
                &index,
                || Some(virtual_anchors),
                rendered_base,
            )?;
            // All rows of the image use the anchor row's horizontal scale.
            let col = screen_images::active_image_screen_column(screen, rendered_base, row, col);
            matches(image, (row, col)).then_some(image.id)
        })
        .collect();
    for id in removed {
        screen.images.remove(&id);
    }
}

fn delete_spatial_placements(
    screen: &mut Screen,
    store: &image41::kitty::KittyImageStore,
    cell_size: CellDimensions,
    virtual_anchors: &VirtualAnchors,
    rendered_base: usize,
    spatial: &SpatialDelete,
) {
    remove_positioned_kitty(
        screen,
        store,
        virtual_anchors,
        rendered_base,
        |image, anchor| {
            spatial
                .at_anchor(anchor, image.z_index, cell_size)
                .is_some_and(|hit| {
                    hit.intersects(
                        image
                            .kitty_rect(cell_size.width, cell_size.height as f32)
                            .unwrap_or((
                                image.cell_x_offset as f32,
                                image.cell_y_offset as f32,
                                image.display_width as f32,
                                image.display_height as f32,
                            )),
                    )
                })
        },
    );
}

pub(crate) fn erase_visible_kitty_placements(terminal: &mut crate::Terminal) {
    let spatial = SpatialDelete::visible(&terminal.active, &terminal.viewport);
    record_spatial_delete(terminal, &spatial);
    let cell_size = CellDimensions::from_terminal(terminal);
    let screen = &mut terminal.active;
    if !screen.images.values().any(PlacedImage::is_kitty_placement) {
        return;
    }
    let store = &mut terminal.images.kitty_images;
    let virtual_anchors = screen_images::virtual_placement_anchors(
        screen,
        terminal.viewport.cols,
        &store.placement_index(),
    );
    let rendered_base = screen_images::image_active_rendered_base(screen);
    delete_spatial_placements(
        screen,
        store,
        cell_size,
        &virtual_anchors,
        rendered_base,
        &spatial,
    );
    remove_detached_screen_placements(screen, store);
}

fn cell_screen_columns(
    screen: &Screen,
    row: usize,
    col: u32,
) -> Range<i64> {
    let rows = &screen.grid.rows;
    let row = row as i64;
    let col = i64::from(col);
    image_screen_column(rows, row, col)..image_screen_column(rows, row, col + 1)
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    use crate::graphics::tests::kitty_placeholder;
    use crate::graphics::tests::kitty_virtual_rgba;
    use crate::graphics::tests::visible_images;
    use crate::test_support::TestTerm;

    #[test]
    fn kitty_cursor_and_deletion_include_fractionally_covered_rows() {
        let mut term = TestTerm::new(5, 5, 50, 16, 8);
        let pixels = BASE64.encode([255, 0, 0, 255].repeat(10 * 21));
        term.process(format!("\x1b_Ga=T,f=32,s=10,v=21,i=7,c=1;{pixels}\x1b\\").as_bytes());

        let images = visible_images(&term);
        let (_, _, _, height) = images[0]
            .cell_fit
            .unwrap()
            .kitty_rect((10, 21), (8.0, 16.0))
            .unwrap();
        assert!(height > 16.0 && height < 17.0);
        let cursor_after_image = term.cursor();
        term.process(b"\x1b_Ga=d,d=y,y=2\x1b\\");
        assert_eq!(
            (cursor_after_image, visible_images(&term).len()),
            ((1, 1), 0)
        );
    }

    #[test]
    fn kitty_delete_preserves_images_that_end_exactly_at_a_cell_edge() {
        for (size, span, expected, miss, hit) in [
            ((21, 42), "c=3", (24.0, 48.0), "d=y,y=4", "d=y,y=3"),
            ((42, 21), "r=3", (96.0, 48.0), "d=x,x=13", "d=x,x=12"),
        ] {
            let mut term = TestTerm::new(16, 5, 50, 16, 8);
            let (width, height) = size;
            let pixels = BASE64.encode([255, 0, 0, 255].repeat((width * height) as usize));
            term.process(
                format!("\x1b_Ga=T,f=32,s={width},v={height},i=7,{span},C=1;{pixels}\x1b\\")
                    .as_bytes(),
            );
            term.process(format!("\x1b_Ga=d,{miss}\x1b\\").as_bytes());
            let images = visible_images(&term);
            assert_eq!(images.len(), 1, "{miss}");
            let (width, height) = expected;
            assert_eq!(
                images[0].cell_fit.unwrap().kitty_rect(size, (8.0, 16.0)),
                Some((0.0, 0.0, width, height))
            );
            term.process(format!("\x1b_Ga=d,{hit}\x1b\\").as_bytes());
            assert!(visible_images(&term).is_empty(), "{hit}");
        }
    }

    #[test]
    fn kitty_delete_hits_fractional_edges_of_centered_images() {
        for (width, height, cols, rows, miss, hit) in [
            (8, 17, 1, 3, "d=y,y=4", "d=y,y=3"),
            (8, 16, 1, 3, "d=y,y=3", "d=y,y=2"),
            (9, 32, 3, 2, "d=x,x=4", "d=x,x=3"),
            (8, 32, 3, 2, "d=x,x=3", "d=x,x=2"),
        ] {
            let mut term = TestTerm::new(5, 5, 50, 16, 8);
            let pixels = BASE64.encode([255, 0, 0, 255].repeat(width * height));
            term.process(
                format!(
                    "\x1b_Ga=T,f=32,s={width},v={height},i=7,c={cols},r={rows},C=1;{pixels}\x1b\\"
                )
                .as_bytes(),
            );
            term.process(format!("\x1b_Ga=d,{miss}\x1b\\").as_bytes());
            assert_eq!(visible_images(&term).len(), 1);
            term.process(format!("\x1b_Ga=d,{hit}\x1b\\").as_bytes());
            assert!(visible_images(&term).is_empty(), "{hit}");
        }
    }

    #[test]
    fn kitty_bulk_delete_and_screen_clears_include_visible_fractional_rows() {
        let pixels = BASE64.encode([255, 0, 0, 255].repeat(8 * 17));
        for erase in [b"\x1b_Ga=d,d=a\x1b\\".as_slice(), b"\x1b[2J", b"\x1bc"] {
            let mut term = TestTerm::new(5, 5, 50, 16, 8);
            term.process(
                format!("\x1b_Ga=T,f=32,s=8,v=17,i=7,c=1,r=3,C=1;{pixels}\x1b\\").as_bytes(),
            );
            term.process(b"\x1b[5;1H\n\n");
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].screen_row, -2);

            term.process(erase);
            assert!(visible_images(&term).is_empty(), "{erase:?}");
            assert!(term.kitty_images().get(7).is_some());
        }
    }

    #[test]
    fn kitty_bulk_delete_preserves_images_outside_the_right_edge() {
        let mut term = TestTerm::new(10, 4, 20, 16, 8);
        term.process(b"\x1b[1;10H\x1b_Ga=T,f=32,s=1,v=1,i=7,c=6,r=1,C=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[2;10H\x1b_Ga=T,f=32,s=1,v=1,i=8,c=3,r=1,C=1;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\x1b_Ga=d,d=a\x1b\\");
        assert!(visible_images(&term).is_empty());
        term.resize(16, 4);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(7));
    }

    #[test]
    fn kitty_spatial_deletes_preserve_a_placement_hidden_by_cell_size() {
        for delete in [
            b"\x1b_Ga=d,d=A\x1b\\".as_slice(),
            b"\x1b_Ga=d,d=Y,y=1\x1b\\",
            b"\x1b_Ga=d,d=X,x=2\x1b\\",
            b"\x1b[2J",
        ] {
            let mut term = TestTerm::new(10, 4, 20, 16, 8);
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,c=2,X=7,C=1,q=2;/wAA/w==\x1b\\");
            let placement_id = visible_images(&term)[0].id;
            term.set_cell_dimensions(6, 16);
            assert!(visible_images(&term).is_empty());

            term.process(delete);
            assert!(visible_images(&term).is_empty());
            term.set_cell_dimensions(8, 16);
            let images = visible_images(&term);
            assert_eq!(images.len(), 1, "{delete:?}");
            assert_eq!(images[0].id, placement_id);

            term.process(delete);
            assert!(visible_images(&term).is_empty(), "{delete:?}");
        }
    }

    #[test]
    fn malformed_kitty_delete_selectors_preserve_placements_and_pixels() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=1,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=7,p=2,C=1,q=2\x1b\\");

        for selector in [
            "d=I,i=7,p=invalid",
            "d=I,i=7,p",
            "p=,d=I,i=7",
            "d=I,i=7,p=1suffix",
            "d=I,i=7,p=4294967296",
            "d=I,i=7suffix",
            " d=i,i=7",
            "d=",
            "d=All",
            "d=P,x=1,y=invalid",
            "d=Z,z=invalid",
        ] {
            term.process(format!("\x1b_Ga=d,{selector}\x1b\\").as_bytes());
            assert_eq!(visible_images(&term).len(), 2, "{selector}");
            assert!(term.kitty_images().get(7).is_some(), "{selector}");
        }
        assert!(
            term.take_pending_output()
                .starts_with(b"\x1b_Gi=7;EINVAL\x1b\\")
        );

        term.process(b"\x1b_Ga=d,d=I,i=7,p=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=d,d=I,i=7\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.kitty_images().get(7).is_none());
    }

    #[test]
    fn malformed_kitty_action_preserves_placements_and_pixels() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=display,i=7\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EINVAL\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert!(term.kitty_images().get(7).is_some());
    }

    #[test]
    fn kitty_cursor_movement_and_deletion_agree_at_the_right_margin() {
        for position in [b"\x1b[1;5H".as_slice(), b"abcde"] {
            let mut term = TestTerm::new(5, 4, 50, 16, 8);
            term.process(position);
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,r=2;/wAA/w==\x1b\\");
            assert_eq!(term.cursor(), (1, 4));
            term.process(b"\x1b[1;1Habcde\x1b_Ga=d,d=c\x1b\\");
            assert!(visible_images(&term).is_empty());
        }
    }

    #[test]
    fn kitty_delete_hit_tests_use_the_rendered_column_of_a_double_width_anchor() {
        for (miss, hit) in [
            (
                "\x1b[2;3H\x1b_Ga=d,d=c\x1b\\",
                "\x1b[2;5H\x1b_Ga=d,d=c\x1b\\",
            ),
            ("\x1b_Ga=d,d=p,x=3,y=2\x1b\\", "\x1b_Ga=d,d=p,x=5,y=2\x1b\\"),
            (
                "\x1b_Ga=d,d=q,x=3,y=2,z=0\x1b\\",
                "\x1b_Ga=d,d=q,x=5,y=2,z=0\x1b\\",
            ),
            ("\x1b_Ga=d,d=x,x=3\x1b\\", "\x1b_Ga=d,d=x,x=5\x1b\\"),
            (
                "\x1b[1;2H\x1b_Ga=d,d=c\x1b\\",
                "\x1b[1;3H\x1b_Ga=d,d=c\x1b\\",
            ),
        ] {
            let mut term = TestTerm::new(10, 4, 20, 16, 8);
            term.process(b"\x1b#6\x1b[1;3H\x1b_Ga=T,f=32,s=1,v=1,r=2,C=1,q=2;/wAA/w==\x1b\\");
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            assert_eq!((images[0].screen_row, images[0].screen_col), (0, 4));

            term.process(miss.as_bytes());
            assert_eq!(visible_images(&term).len(), 1, "{miss:?}");
            term.process(hit.as_bytes());
            assert!(visible_images(&term).is_empty(), "{hit:?}");
        }
    }

    #[test]
    fn uppercase_kitty_deletion_releases_data_only_after_the_last_placement() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=8,C=1,q=2\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=42,p=9,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=d,d=I,i=42,p=8\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert!(term.kitty_images().get(42).is_some());
        term.process(b"\x1b_Ga=d,d=P,x=1,y=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.kitty_images().get(42).is_none());
    }

    #[test]
    fn lowercase_kitty_parent_deletion_keeps_the_shared_image_reusable() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=8,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=9,P=42,Q=8,H=2,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 2);

        term.process(b"\x1b_Ga=d,d=i,i=42,p=8\x1b\\");
        assert!(visible_images(&term).is_empty());
        term.process(b"\x1b_Ga=p,i=42,C=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
    }

    #[test]
    fn uppercase_kitty_delete_by_image_id_removes_placements_on_both_screens() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b[?1049h\x1b_Ga=p,i=42,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=d,d=I,i=42\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.kitty_images().get(42).is_none());
        term.process(b"\x1b[?1049l");
        assert!(visible_images(&term).is_empty());
    }

    #[test]
    fn kitty_full_erase_removes_visible_placements_and_keeps_scrollback() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\\x1b[2K\x1b[0J");
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\x1b[3;1H\n\x1b_Ga=T,f=32,s=1,v=1,i=8,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[2J");
        assert!(visible_images(&term).is_empty());
        assert!(term.inner.images.kitty_images.get(7).is_some());
        assert!(term.inner.images.kitty_images.get(8).is_some());
        assert!(
            term.active
                .images
                .values()
                .any(|image| image.kitty_image_id == Some(7))
        );
    }

    #[test]
    fn kitty_erase_22_matches_full_erase_on_alternate_screen_and_page_memory() {
        for (setup, return_to_other_page) in [
            (b"\x1b[?47h".as_slice(), b"\x1b[?47l".as_slice()),
            (b"\x1b[2 P", b"\x1b[1 P"),
        ] {
            for erase in [b"\x1b[2J".as_slice(), b"\x1b[22J"] {
                let mut term = TestTerm::new(10, 3, 20, 16, 8);
                term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
                term.process(setup);
                term.process(b"\x1b[Htext\x1b_Ga=T,f=32,s=1,v=1,i=8,C=1,q=2;AP8A/w==\x1b\\");
                assert_eq!(visible_images(&term).len(), 1);
                assert_eq!(visible_images(&term)[0].kitty_image_id, Some(8));

                term.process(erase);
                assert!(
                    term.row_text(0).trim_end().is_empty(),
                    "{setup:?}: {erase:?}"
                );
                assert!(visible_images(&term).is_empty(), "{setup:?}: {erase:?}");
                assert_eq!(
                    term.kitty_images().get(8).unwrap().frames[0].pixels,
                    [0, 255, 0, 255]
                );

                term.process(return_to_other_page);
                let images = visible_images(&term);
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].kitty_image_id, Some(7));
            }
        }
    }

    #[test]
    fn kitty_erase_22_moves_primary_placements_into_scrollback() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        // Keep the cursor on the last row so the erased viewport counts as
        // three rendered rows, even after it is blank.
        term.process(b"text\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\\x1b[3;1H");
        term.process(b"\x1b[22J");
        assert!(term.row_text(0).trim_end().is_empty());
        assert!(visible_images(&term).is_empty());

        assert_eq!(term.scroll_viewport_up(3), 3);
        assert_eq!(term.row_text(0).trim_end(), "text");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(7));
    }

    #[test]
    fn kitty_delete_all_preserves_a_virtual_placement_before_its_text_arrives() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(&kitty_virtual_rgba(7, &[255; 8]));
        term.process(b"\x1b_Ga=p,i=7,p=1,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=d,d=A\x1b\\");
        assert!(visible_images(&term).is_empty());
        term.process(kitty_placeholder(7).as_bytes());
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(7));
        assert!(images[0].clip_cell.is_some());
    }

    #[test]
    fn kitty_delete_all_does_not_drop_an_image_still_used_by_placeholder_text() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(&kitty_virtual_rgba(7, &[255; 8]));
        term.process(kitty_placeholder(7).as_bytes());
        term.process(b"\x1b[3;1H\n\x1b_Ga=p,i=7,p=1,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\x1b_Ga=d,d=A\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.inner.images.kitty_images.get(7).is_some());
        term.scroll_viewport_up(1);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert!(images[0].clip_cell.is_some());
    }

    #[test]
    fn relative_kitty_placement_follows_a_moved_parent_and_can_be_deleted_by_cell() {
        let mut term = TestTerm::new(15, 5, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        let child_position = |term: &TestTerm| {
            visible_images(term)
                .into_iter()
                .find(|image| image.kitty_image_id == Some(8))
                .unwrap()
                .screen_col
        };
        assert_eq!(child_position(&term), 2);
        term.process(b"\x1b[1;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        assert_eq!(child_position(&term), 6);
        term.process(b"\x1b_Ga=d,d=p,x=7,y=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert_eq!(visible_images(&term)[0].kitty_image_id, Some(7));
    }

    #[test]
    fn deleting_a_virtual_kitty_parent_does_not_rebind_its_child() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.active.images.len(), 1);

        term.process(b"\x1b_Ga=d,d=i,i=42,p=11,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert!(term.active.images.is_empty());
    }

    #[test]
    fn kitty_row_delete_addresses_the_visible_screen_after_scrolling() {
        let mut term = TestTerm::new(15, 5, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=T,f=32,s=1,v=1,i=8,C=1,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[5;1H\n");
        assert_eq!(visible_images(&term)[0].kitty_image_id, Some(8));

        term.process(b"\x1b_Ga=d,d=y,y=1,q=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.active.images.len(), 1);
        assert_eq!(
            term.active.images.values().next().unwrap().kitty_image_id,
            Some(7)
        );
    }
}
