use std::collections::BTreeMap;
use std::num::NonZeroU32;

use utils41::Instant;

use super::CellDimensions;
use super::deletion::remove_detached_screen_placements;
use crate::PlacedImage;
use crate::Screen;
use crate::Viewport;
use crate::screen;
use crate::screen::placement::KittyPlacementGeometry;
use crate::screen::placement::MAX_DIRECT_PLACEMENTS_PER_CELL;
use crate::screen::placement::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
use crate::screen::placement::PlacementAnchor;
use crate::screen::placement::PlacementKind;
use crate::screen::placement::PlacementParent;
use crate::screen::placement::RelativePlacement;
use crate::screen::placement::advance_cursor_after_inline_image;
use crate::screen::placement::kitty_placement_is_current;
use crate::screen::placement::move_relative_descendants;
use crate::screen::placement::resolve_placement_anchor;
use crate::screen::placement::resolve_placement_anchor_with_depth;
use crate::screen::placement::retain_inline_kitty;
use crate::screen::placement::validate_descendant_depth;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KittyPlacementAnchor {
    pub(super) row: usize,
    pub(super) col: u32,
    from_cursor: bool,
}

pub(super) struct PreparedKittyPlacement {
    placement: PlacedImage,
    existing: Option<u64>,
    rows: u32,
    cols: u32,
    move_cursor: bool,
}

impl PreparedKittyPlacement {
    pub(super) fn relative_to(&self) -> Option<RelativePlacement> {
        self.placement.relative_to
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_kitty_placement(
    image: &image41::DecodedImage,
    cmd: &image41::kitty::PlacementParams,
    kitty_image_id: u32,
    store: &image41::kitty::KittyImageStore,
    screen: &mut Screen,
    cell_size: CellDimensions,
    anchor: KittyPlacementAnchor,
    inline_limit: usize,
    replacement_stash: Option<&Screen>,
) -> Result<PreparedKittyPlacement, &'static str> {
    if cmd.virtual_placement {
        return Err("EINVAL");
    }
    let KittyPlacementAnchor {
        row,
        col,
        from_cursor,
    } = anchor;

    // A second placement command for the same image generation moves the
    // placement. A new transmission with the same image ID has a new identity.
    let previous_slot = named_physical_placement(screen, store, kitty_image_id, cmd.placement_id);
    let replace_root = replacement_stash.is_some();
    let moved_slot = previous_slot.filter(|_| !replace_root);
    let existing = moved_slot.map(|(image, _)| image.id);
    let relative_to = relative_placement(cmd, screen, store)?;
    if relative_to.is_none()
        && screen
            .images
            .values()
            .filter(|placement| {
                placement.relative_to.is_none()
                    && placement.row == row
                    && placement.col == col
                    && Some(placement.id) != existing
                    && !(replace_root && placement.shared_kitty_image_id() == Some(kitty_image_id))
            })
            .nth(MAX_DIRECT_PLACEMENTS_PER_CELL - 1)
            .is_some()
    {
        return Err("ENOSPC");
    }
    let resolved_parent = if let Some(relative) = relative_to {
        let (anchor, depth) = resolve_placement_anchor_with_depth(
            &screen.images,
            &store.placement_index(),
            relative,
            existing,
            None,
        )?;
        if let Some((image, images)) = moved_slot {
            validate_descendant_depth(images, image.id, depth)?;
        }
        Some(anchor)
    } else {
        None
    };
    if let Some(PlacementAnchor::Virtual(parent, ..)) = resolved_parent {
        if parent.image_id == kitty_image_id
            && parent.placement_id == cmd.placement_id
            && cmd.placement_id != 0
        {
            return Err("ECYCLE");
        }
        let replaced_image = replace_root.then_some(kitty_image_id);
        if virtual_descendants_after_placement(screen, store, existing, replaced_image)
            >= MAX_VIRTUAL_DESCENDANTS_PER_SCREEN
        {
            return Err("ENOSPC");
        }
    }

    let source_rect = cmd.source_rect;
    let [_, _, width, height] = image41::kitty::source_rect(image, source_rect);
    let geometry = kitty_placement_geometry(cmd, (width, height), cell_size);
    let layout = geometry.layout(geometry.cell_size).ok_or("EINVAL")?;

    let (kind, placement_charge) = if let Some(image_id) = NonZeroU32::new(kitty_image_id) {
        let placement_charge = previous_slot
            .map(|(placement, _)| placement.placement_charge.clone())
            .or_else(|| {
                let stash = replacement_stash?;
                // Both screens share this budget, and replacing a root
                // removes all its old placements from either screen.
                [&*screen, stash]
                    .into_iter()
                    .flat_map(|screen| {
                        let archived = screen
                            .archive
                            .blocks_with_images()
                            .flat_map(|(_, block)| block.images.values());
                        screen.images.values().chain(archived)
                    })
                    .find(|placement| placement.shared_kitty_image_id() == Some(kitty_image_id))
                    .map(|placement| placement.placement_charge.clone())
            })
            .or_else(|| screen.inline_image_budget.reserve_placement(inline_limit))
            .ok_or("ENOSPC")?;
        let kind = PlacementKind::KittyShared {
            geometry,
            image_id,
            placement_id: NonZeroU32::new(cmd.placement_id),
            generation: store.image_generation(kitty_image_id),
            source_rect,
        };
        (kind, placement_charge)
    } else {
        let (pixels, placement_charge) = retain_inline_kitty(
            screen,
            image41::kitty::crop_source_rect(image.clone(), cmd.source_rect),
            inline_limit,
        )
        .ok_or("ENOSPC")?;
        (
            PlacementKind::KittyInline(pixels, geometry),
            placement_charge,
        )
    };

    Ok(PreparedKittyPlacement {
        existing,
        rows: layout.rows,
        cols: layout.cols,
        move_cursor: from_cursor && !cmd.no_move_cursor,
        placement: PlacedImage {
            placement_charge,
            kind,
            name: None,
            id: 0,
            relative_to,
            row,
            col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: layout.x,
            cell_y_offset: layout.y,
            z_index: cmd.z_index,
            placed_at: Instant::now(),
        },
    })
}

pub(super) fn kitty_placement_geometry(
    cmd: &image41::kitty::PlacementParams,
    source_size: (u32, u32),
    cell_size: CellDimensions,
) -> KittyPlacementGeometry {
    KittyPlacementGeometry {
        source_size,
        cell_span: (cmd.columns, cmd.rows),
        offsets: (cmd.cell_x_offset, cmd.cell_y_offset),
        cell_size: (cell_size.width, cell_size.height),
        clipped_rows: 0,
        clipped_pixels: 0,
        crop: 0.0,
    }
}

pub(super) fn commit_kitty_placement(
    prepared: PreparedKittyPlacement,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cursor_movement: config41::KittyCursorMovement,
) {
    let PreparedKittyPlacement {
        mut placement,
        existing,
        rows,
        cols,
        move_cursor,
    } = prepared;
    if let Some((kitty_image_id, Some(placement_id))) = placement.shared_kitty_placement() {
        if let Some(parent) = existing
            && let Some(images) = screen
                .archive
                .images_mut()
                .rev()
                .find(|images| images.contains_key(&parent))
        {
            move_relative_descendants(images, &mut screen.images, parent);
        }
        remove_kitty_physical_placement(screen, kitty_image_id, placement_id);
        if store
            .virtual_placement(kitty_image_id, placement_id)
            .is_some()
        {
            store.remove_virtual_placements(kitty_image_id, Some(placement_id));
            remove_detached_screen_placements(screen, store);
        }
    }

    placement.id = existing.unwrap_or_else(|| {
        let id = *next_image_id;
        *next_image_id += 1;
        id
    });
    if let PlacementKind::KittyShared {
        image_id,
        generation,
        ..
    } = &mut placement.kind
    {
        *generation = store.image_generation(image_id.get());
        store.mark_image_updated(image_id.get());
    }
    let (row, col) = (placement.row, placement.col);
    screen.images.insert(placement.id, placement);

    if move_cursor
        && screen::active_row_index(screen, viewport) == row
        && crate::screen::visible_cursor_column(screen, viewport) == col
    {
        // Kitty counts the starting row. Its written protocol counts only rows
        // crossed.
        let down = match cursor_movement {
            config41::KittyCursorMovement::Kitty => rows.saturating_sub(1),
            config41::KittyCursorMovement::Spec => rows,
        };
        advance_cursor_after_inline_image(screen, viewport, down);
        let right = crate::screen::current_row_display_cols(screen, viewport) - 1;
        screen.cursor.col = col.saturating_add(cols).min(right);
    }
}

fn virtual_descendants_after_placement(
    screen: &Screen,
    store: &image41::kitty::KittyImageStore,
    replaced: Option<u64>,
    replaced_image: Option<u32>,
) -> usize {
    let index = store.placement_index();
    let from_block = replaced.and_then(|id| {
        screen
            .archive
            .blocks_with_images()
            .rev()
            .find(|(_, block)| block.images.contains_key(&id))
            .map(|(_, block)| &block.images)
    });
    std::iter::once(&*screen.images)
        .chain(from_block)
        .flat_map(|images| {
            images.values().filter(|image| {
                // A retransmission invalidates every old placement of this
                // image, along with any placement that depends on one.
                Some(image.id) != replaced
                    && replaced_image.is_none_or(|id| image.shared_kitty_image_id() != Some(id))
                    && image.relative_to.is_some_and(|relative| {
                        // In another placement's parent chain, reaching the
                        // replaced placement means it will inherit the
                        // replacement's anchor.
                        matches!(
                            resolve_placement_anchor_with_depth(
                                images,
                                &index,
                                relative,
                                replaced,
                                replaced_image,
                            ),
                            Ok((PlacementAnchor::Virtual(..), _)) | Err("ECYCLE")
                        )
                    })
            })
        })
        .count()
}

pub(super) fn remove_kitty_physical_placement(
    screen: &mut Screen,
    image_id: u32,
    placement_id: u32,
) {
    crate::screen::retain_images(screen, |image| {
        image.shared_kitty_placement() != Some((image_id, Some(placement_id)))
    });
}

pub(super) fn placement_anchor(
    cmd: &image41::kitty::PlacementParams,
    screen: &Screen,
    viewport: &Viewport,
    store: &image41::kitty::KittyImageStore,
) -> Result<KittyPlacementAnchor, &'static str> {
    let Some(relative) = relative_placement(cmd, screen, store)? else {
        return Ok(KittyPlacementAnchor {
            row: screen::active_row_index(screen, viewport),
            col: crate::screen::visible_cursor_column(screen, viewport),
            from_cursor: true,
        });
    };
    let PlacementAnchor::Grid(row, col) =
        resolve_placement_anchor(&screen.images, &store.placement_index(), relative, None)?
    else {
        // A virtual parent can exist without any placeholder cells yet.
        return Ok(KittyPlacementAnchor {
            row: 0,
            col: 0,
            from_cursor: false,
        });
    };
    let row = usize::try_from(row).map_err(|_| "EINVAL")?;
    let col = u32::try_from(col).map_err(|_| "EINVAL")?;
    // In a compact block, images can make rows visible without allocating text
    // cells.
    if col >= viewport.cols
        || (row >= screen.grid.rows.len()
            && row >= screen::active_block_rendered_rows_len_for_viewport(screen, viewport))
    {
        return Err("EINVAL");
    }
    Ok(KittyPlacementAnchor {
        row,
        col,
        from_cursor: false,
    })
}

pub(super) fn relative_placement(
    cmd: &image41::kitty::PlacementParams,
    screen: &Screen,
    store: &image41::kitty::KittyImageStore,
) -> Result<Option<RelativePlacement>, &'static str> {
    if cmd.parent_image_id == 0 && cmd.parent_placement_id == 0 {
        return Ok(None);
    }
    if cmd.virtual_placement {
        return Err("EINVAL");
    }
    let parent = find_physical_placement(
        &screen.images,
        store,
        cmd.parent_image_id,
        cmd.parent_placement_id,
    )
    .map(|image| PlacementParent::Physical(image.id))
    .or_else(|| {
        store
            .placement_index()
            .virtual_placement(cmd.parent_image_id, cmd.parent_placement_id)
            .map(|placement| PlacementParent::Virtual(placement.into()))
    })
    .ok_or("ENOPARENT")?;

    Ok(Some(RelativePlacement {
        parent,
        row_offset: cmd.relative_row_offset,
        col_offset: cmd.relative_col_offset,
    }))
}

pub(super) fn named_physical_placement<'a>(
    screen: &'a Screen,
    store: &image41::kitty::KittyImageStore,
    image_id: u32,
    placement_id: u32,
) -> Option<(&'a PlacedImage, &'a BTreeMap<u64, PlacedImage>)> {
    if image_id == 0 || placement_id == 0 {
        return None;
    }
    let archived = screen
        .archive
        .blocks_with_images()
        .rev()
        .map(|(_, block)| &block.images);
    std::iter::once(&*screen.images)
        .chain(archived)
        .find_map(|images| {
            let image = find_physical_placement(images, store, image_id, placement_id)?;
            Some((image, images))
        })
}

fn find_physical_placement<'a>(
    images: &'a BTreeMap<u64, PlacedImage>,
    store: &image41::kitty::KittyImageStore,
    image_id: u32,
    placement_id: u32,
) -> Option<&'a PlacedImage> {
    let index = store.placement_index();
    images.values().find(|image| {
        image.shared_kitty_placement()
            == Some((image_id, (placement_id != 0).then_some(placement_id)))
            && kitty_placement_is_current(image, &index)
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "file-media")]
    use crate::graphics::file::tests::submit_kitty_transmission;
    #[cfg(feature = "file-media")]
    use crate::graphics::file::tests::write_temp_payload;
    #[cfg(feature = "file-media")]
    use crate::graphics::tests::kitty_virtual_rgba;
    use crate::graphics::tests::visible_images;
    use crate::screen::placement::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
    use crate::test_support::TestTerm;

    #[test]
    fn one_row_image_at_the_bottom_scrolls_only_under_the_spec_policy() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(b"top\r\nmiddle\r\n\x1b_Ga=T,i=1,f=32,s=1,v=1,r=1,c=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.cursor(), (2, 1));
        assert!(term.row_text(0).starts_with("top"));

        let mut config = config41::Config::default();
        config.compatibility.kitty_cursor_movement = config41::KittyCursorMovement::Spec;
        term.apply_settings((&config).into());
        term.process(b"\x1b_Ga=p,i=1,r=1,c=1,q=2\x1b\\");
        assert_eq!(term.cursor(), (2, 2));
        assert!(term.row_text(0).starts_with("middle"));
    }

    #[test]
    fn kitty_placement_moves_right_and_down_unless_cursor_is_preserved() {
        let mut term = TestTerm::new_80x24();
        term.pane.kitty_cursor_movement = config41::KittyCursorMovement::Spec;
        term.process(b"\x1b_Ga=t,i=1,f=32,s=1,v=1;/wAA/w==\x1b\\");
        term.take_pending_output();
        for (columns, cursor_policy, reply) in [
            (1, 0, &b"\x1b[3;6R"[..]),
            (5, 0, &b"\x1b[3;10R"[..]),
            (1, 1, &b"\x1b[2;5R"[..]),
        ] {
            term.process(
                format!(
                    "\x1b[2;5H\x1b_Ga=p,i=1,c={columns},r=1,C={cursor_policy},q=2\x1b\\\x1b[6n"
                )
                .as_bytes(),
            );
            assert_eq!(term.take_pending_output(), reply);
        }
    }

    #[test]
    fn relative_kitty_placement_can_anchor_to_an_image_only_row() {
        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07>");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,r=3,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.pane.active.grid.rows.len(), 1);

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,V=1;AP8A/w==\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=12;OK\x1b\\");
        assert_eq!(term.pane.active.grid.rows.len(), 1);
        assert_eq!(term.cursor(), (0, 1));
        let child = visible_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(8))
            .unwrap();
        assert_eq!((child.screen_row, child.screen_col), (3, 1));

        term.process(b"\x1b_Ga=p,i=8,p=12,P=7,Q=11,V=3\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=12;EINVAL\x1b\\");
    }

    #[test]
    #[cfg(feature = "file-media")]
    fn kitty_retransmission_counts_only_surviving_virtual_descendants() {
        let pixels = [0, 0, 255, 255];
        let path = write_temp_payload("replace-virtual-descendant", &pixels);
        let limit = MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
        for file in [None, Some(path.as_path())] {
            let mut term = TestTerm::new_80x24();
            term.process(&kitty_virtual_rgba(7, &[255; 8]));
            term.process(b"\x1b_Ga=T,i=8,p=1,P=7,f=32,s=1,v=1,q=2;AP8A/w==\x1b\\");
            term.process(b"\x1b_Ga=T,i=9,P=8,Q=1,f=32,s=1,v=1,q=2;AP8A/w==\x1b\\");
            term.process(b"\x1b_Ga=p,i=8,p=3,U=1,c=1,r=1,q=2\x1b\\");
            term.process(b"\x1b_Ga=T,i=11,P=8,Q=3,f=32,s=1,v=1,q=2;AP8A/w==\x1b\\");
            term.process(b"\x1b_Ga=t,i=10,f=32,s=1,v=1,q=2;AP8A/w==\x1b\\");
            for placement in 1..=limit - 3 {
                term.process(format!("\x1b_Ga=p,i=10,p={placement},P=7,q=2\x1b\\").as_bytes());
            }
            assert_eq!(term.pane.active.images.len(), limit);
            term.take_pending_output();

            term.process(b"\x1b_Ga=T,i=12,P=7,f=32,s=1,v=1;AP8A/w==\x1b\\");
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=12;ENOSPC\x1b\\");

            let response =
                submit_kitty_transmission(&mut term, "a=T,i=8,p=2,P=7,f=32,s=1,v=1", &pixels, file);
            assert_eq!(response, b"\x1b_Gi=8,p=2;OK\x1b\\");
            assert_eq!(term.pane.active.images.len(), limit - 2);
            let replacement = term
                .pane
                .active
                .images
                .values()
                .find(|image| image.shared_kitty_image_id() == Some(8))
                .unwrap();
            assert_eq!(replacement.shared_kitty_placement(), Some((8, Some(2))));
            assert!(
                term.pane
                    .active
                    .images
                    .values()
                    .all(|image| { matches!(image.shared_kitty_image_id(), Some(8 | 10)) })
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[cfg(feature = "file-media")]
    fn kitty_transmit_and_place_use_non_square_cells_for_cursor_advance() {
        let pixels = [255; 8 * 17 * 4];
        let path = write_temp_payload("non-square-cells", &pixels);
        for file in [None, Some(path.as_path())] {
            let mut term = TestTerm::new_80x24();
            term.set_cell_dimensions(7, 19);
            term.process(b"\x1b[2;5H");
            let response =
                submit_kitty_transmission(&mut term, "a=T,i=47,f=32,s=8,v=17", &pixels, file);
            assert_eq!(response, b"\x1b_Gi=47;OK\x1b\\");
            term.process(b"\x1b[6n");
            assert_eq!(term.take_pending_output(), b"\x1b[2;7R");

            term.process(b"\x1b[5;10H\x1b_Ga=p,i=47\x1b\\\x1b[6n");
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=47;OK\x1b\\\x1b[5;12R");
            let images = visible_images(&term);
            assert_eq!(images.len(), 2);
            assert_eq!((images[0].screen_row, images[0].screen_col), (1, 4));
            assert_eq!((images[1].screen_row, images[1].screen_col), (4, 9));
        }
        std::fs::remove_file(path).unwrap();
    }
}
