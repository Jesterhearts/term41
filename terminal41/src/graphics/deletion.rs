use std::collections::BTreeMap;
use std::collections::HashSet;

use image41::kitty::DeleteSelector;
use image41::kitty::KittyDeleteTarget;
use utils41::Instant;

use super::SpatialPlacementDelete;
use super::animation;
use super::spatial::resolve_spatial_hit;
use crate::PlacedImage;
use crate::Screen;
use crate::image::kitty_placement_is_current;
use crate::image::resolve_placement_anchor;
use crate::image::screen_images;

pub(super) fn handle_kitty_delete(
    target: KittyDeleteTarget,
    screen: &mut Screen,
    stash: &mut Screen,
    store: &mut image41::kitty::KittyImageStore,
    spatial: Option<&SpatialPlacementDelete>,
) {
    let KittyDeleteTarget {
        selector,
        free_data,
    } = target;
    if selector == DeleteSelector::Unsupported {
        return;
    }
    let mut affected = HashSet::new();
    if free_data && !matches!(selector, DeleteSelector::Frame { .. }) {
        for screen in [&*screen, &*stash] {
            affected.extend(screen_images::placed_kitty_image_ids(screen));
        }
    }
    match selector {
        DeleteSelector::Frame {
            image,
            frame_number,
        } => {
            if let Ok(id) = animation::existing_image_id(image, store) {
                let _ = store.delete_frame(id, frame_number, free_data, Instant::now());
                if store.get(id).is_none() {
                    crate::screen::retain_images(screen, |img| {
                        img.shared_kitty_image_id() != Some(id)
                    });
                }
            }
        }
        DeleteSelector::Image {
            image,
            placement_id,
        } => {
            let Some(id) = store.resolve_existing_id(image) else {
                return;
            };
            if free_data
                && (placement_id == 0 || store.virtual_placement(id, placement_id).is_some())
            {
                affected.insert(id);
            }
            if placement_id != 0 {
                crate::screen::retain_images(screen, |img| {
                    img.shared_kitty_placement() != Some((id, Some(placement_id)))
                });
                store.remove_virtual_placements(id, Some(placement_id));
            } else {
                crate::screen::retain_images(screen, |img| img.shared_kitty_image_id() != Some(id));
                if free_data {
                    crate::screen::retain_images(stash, |img| {
                        img.shared_kitty_image_id() != Some(id)
                    });
                }
                store.remove_virtual_placements(id, None);
            }
        }
        DeleteSelector::Spatial(_) => {
            let spatial = spatial.expect("validated spatial selector");
            delete_spatial_placements(screen, store, spatial);
        }
        DeleteSelector::ImageRange { first, last } => {
            crate::screen::retain_images(screen, |img| {
                img.shared_kitty_image_id()
                    .map(|id| id < first || id > last)
                    .unwrap_or(true)
            });
            store.remove_virtual_placements_range(first, last);
            if free_data {
                affected.extend(store.image_ids().filter(|id| (first..=last).contains(id)));
            }
        }
        DeleteSelector::Layer(layer) => {
            crate::screen::retain_images(screen, |img| {
                !img.is_kitty_placement() || img.z_index != layer
            });
        }
        DeleteSelector::Unsupported => unreachable!("unsupported selector handled above"),
    }
    let detached = remove_detached_screen_placements(screen, store);
    let stashed_detached = remove_detached_screen_placements(stash, store);
    if free_data {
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

pub(super) fn delete_spatial_placements(
    screen: &mut Screen,
    store: &image41::kitty::KittyImageStore,
    delete: &SpatialPlacementDelete,
) {
    let cell_size = delete.cell_size;
    let index = store.placement_index();
    let removed: Vec<_> = screen
        .images
        .values()
        // A cell-size change can hide a placement even when its render fit has a rectangle.
        .filter(|image| {
            image.is_kitty_placement() && image.display_width != 0 && image.display_height != 0
        })
        .filter_map(|image| {
            if !kitty_placement_is_current(image, &index) {
                return None;
            }
            let hit = resolve_spatial_hit(
                delete,
                screen,
                &index,
                image.relative_to,
                (image.row as i64, i64::from(image.col)),
                image.z_index,
            )?;
            hit.intersects(image.pixel_rect(cell_size.width, cell_size.height as f32))
                .then_some(image.id)
        })
        .collect();
    for id in removed {
        screen.images.remove(&id);
    }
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
        assert!(term.inner.pane.images.kitty_images.get(7).is_some());
        assert!(term.inner.pane.images.kitty_images.get(8).is_some());
        assert!(
            term.pane
                .active
                .images
                .values()
                .any(|image| image.shared_kitty_image_id() == Some(7))
        );
    }

    #[test]
    fn kitty_spatial_deletes_with_max_coordinates_preserve_scrollback_images() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[3;1H\n\n");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.pane.active.grid.rows.len(), 5);

        let max = u32::MAX;
        for selector in [
            format!("d=Y,y={max}"),
            format!("d=p,x=1,y={max}"),
            format!("d=q,x=1,y={max},z=0"),
            format!("d=p,x={max},y=1"),
            format!("d=X,x={max}"),
        ] {
            term.process(format!("\x1b_Ga=d,{selector}\x1b\\").as_bytes());
            assert!(term.take_pending_output().is_empty(), "{selector}");
            assert!(term.kitty_images().get(7).is_some(), "{selector}");
            assert!(
                term.pane
                    .active
                    .images
                    .values()
                    .any(|image| image.shared_kitty_image_id() == Some(7)),
                "{selector}"
            );
        }

        assert_eq!(term.scroll_viewport_up(2), 2);
        assert_eq!(visible_images(&term)[0].kitty_image_id, Some(7));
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
        assert!(term.inner.pane.images.kitty_images.get(7).is_some());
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
        assert_eq!(term.pane.active.images.len(), 1);

        term.process(b"\x1b_Ga=d,d=i,i=42,p=11,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert!(term.pane.active.images.is_empty());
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
        assert_eq!(term.pane.active.images.len(), 1);
        assert_eq!(
            term.pane
                .active
                .images
                .values()
                .next()
                .unwrap()
                .shared_kitty_image_id(),
            Some(7)
        );
    }
}
