use std::sync::Arc;

use utils41::Instant;

mod anchors;
mod budget;
mod grid_ops;
mod layout;
mod relative;
pub(crate) mod screen_images;
mod sixel;
pub(crate) use anchors::ScreenImages;
pub(crate) use budget::InlineImage;
pub(crate) use budget::InlineImageBudget;
pub(crate) use budget::MAX_DIRECT_PLACEMENTS_PER_CELL;
pub(crate) use budget::PlacementCharge;
pub(crate) use budget::RenderBudget;
pub(crate) use budget::retain_inline_kitty;
pub(crate) use budget::retain_inline_replacement;
pub(crate) use grid_ops::advance_cursor_after_inline_image;
pub(crate) use grid_ops::clear_anchored_cells;
pub(crate) use grid_ops::clear_anchored_row_spans;
pub(crate) use grid_ops::clear_images_for_screen_reset;
pub(crate) use grid_ops::clear_in_range;
pub(crate) use grid_ops::clip_inline_images_above_viewport;
pub(crate) use grid_ops::image_screen_column;
pub(crate) use grid_ops::shift_anchored_cells_down;
pub(crate) use grid_ops::shift_anchored_cells_up;
pub(crate) use grid_ops::shift_anchored_columns;
pub(crate) use grid_ops::shift_in_region;
pub use layout::ImageCellFit;
pub(crate) use layout::ImageLayout;
pub use layout::ItermCellFit;
pub(crate) use layout::ItermPlacementGeometry;
pub(crate) use layout::KittyPlacementGeometry;
pub use layout::VisibleImage;
pub(crate) use layout::image_layout;
pub(crate) use layout::kitty_image_layout;
pub(crate) use relative::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
pub(crate) use relative::PlacementAnchor;
pub(crate) use relative::PlacementParent;
pub(crate) use relative::RelativePlacement;
pub(crate) use relative::VirtualAnchors;
pub(crate) use relative::VirtualParent;
pub(crate) use relative::keep_virtual_descendants;
pub(crate) use relative::kitty_placement_is_current;
pub(crate) use relative::move_relative_descendants;
pub(crate) use relative::positioned_anchor;
pub(crate) use relative::positioned_kitty_anchor;
pub(crate) use relative::prune_missing_parents;
pub(crate) use relative::rebase_images_after_front_trim;
pub(crate) use relative::resolve_placement_anchor;
pub(crate) use relative::resolve_placement_anchor_with_depth;
pub(crate) use relative::retain_image_roots;
pub(crate) use relative::validate_descendant_depth;
pub(crate) use sixel::SixelPlan;
pub(crate) use sixel::render_sixel;
pub(crate) use sixel::sixel_plan;

pub const KITTY_UNICODE_PLACEHOLDER: char = '\u{10EEEE}';

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingKittyRoot {
    /// `Some(0)` means the transmission displays an unnamed placement.
    pub(crate) placement_id: Option<u32>,
}

pub fn is_kitty_unicode_placeholder_cell(cell: &str) -> bool {
    cell.starts_with(KITTY_UNICODE_PLACEHOLDER)
}

/// Inline image placed in the terminal grid.
#[derive(Debug, Clone)]
pub struct PlacedImage {
    pub(crate) kind: PlacementKind,
    pub(crate) placement_charge: Arc<PlacementCharge>,
    /// Original filename supplied by an iTerm2 inline image sender.
    pub(crate) name: Option<Arc<str>>,
    /// Terminal-local image id used for storage and renderer diffing.
    pub(crate) id: u64,
    /// A physical parent, identified by its terminal-local placement ID.
    pub(crate) relative_to: Option<RelativePlacement>,
    /// Absolute row index in `grid.rows` where the image top-left is placed.
    pub(crate) row: usize,
    /// Column position of the image top-left.
    pub(crate) col: u32,
    /// Final rendered pixel width. For sixel this matches `image.width`; for
    /// kitty this can differ when the app requested `c=` columns of display
    /// and the renderer scales the quad to fit.
    pub(crate) display_width: u32,
    /// Final rendered pixel height. For sixel this matches `image.height`;
    /// for kitty this can differ when the app requested `r=` rows of display.
    pub(crate) display_height: u32,
    /// Pixel offset from the left edge of the placement's first cell.
    pub(crate) cell_x_offset: u32,
    /// Pixel offset from the top edge of the placement's first cell.
    pub(crate) cell_y_offset: u32,
    /// Kitty z-index. Negative images render below text; zero and positive
    /// images render above text. Sixel/iTerm placements use zero.
    pub(crate) z_index: i32,
    /// Placement time for inline GIF/video playback. Kitty placements use the
    /// shared image clock instead.
    pub(crate) placed_at: Instant,
}

#[derive(Debug, Clone)]
pub(crate) enum PlacementKind {
    KittyInline(Arc<InlineImage>, KittyPlacementGeometry),
    KittyShared {
        geometry: KittyPlacementGeometry,
        image_id: std::num::NonZeroU32,
        placement_id: Option<std::num::NonZeroU32>,
        generation: u64,
        source_rect: [u32; 4],
    },
    Sixel(Arc<InlineImage>, SixelPlacementGeometry),
    Iterm {
        pixels: Arc<InlineImage>,
        geometry: Option<ItermPlacementGeometry>,
        cell_height: u32,
        clipped_top_px: u32,
        clip_rows: Option<usize>,
    },
    #[cfg(test)]
    TestInline(Arc<InlineImage>),
}

impl PlacementKind {
    fn kitty_geometry(&self) -> Option<KittyPlacementGeometry> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => Some(*geometry),
            _ => None,
        }
    }

    pub(crate) fn inline_pixels(&self) -> Option<&Arc<InlineImage>> {
        match self {
            Self::KittyShared { .. } => None,
            Self::KittyInline(pixels, _) | Self::Sixel(pixels, _) | Self::Iterm { pixels, .. } => {
                Some(pixels)
            }
            #[cfg(test)]
            Self::TestInline(pixels) => Some(pixels),
        }
    }

    fn render_fit(
        &self,
        cell_size: (u32, u32),
    ) -> Option<ImageCellFit> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                geometry.render_fit()
            }
            Self::Iterm { geometry, .. } => {
                (*geometry)?.render_fit(cell_size).map(ImageCellFit::Iterm)
            }
            _ => None,
        }
    }

    fn clip_rows(&self) -> Option<usize> {
        match self {
            Self::Iterm { clip_rows, .. } => *clip_rows,
            Self::Sixel(_, geometry) => geometry.clip_rows,
            _ => None,
        }
    }

    fn clipped_top_px(&self) -> u32 {
        match self {
            Self::Iterm { clipped_top_px, .. } => *clipped_top_px,
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                geometry.clipped_pixels
            }
            _ => 0,
        }
    }

    fn cell_height(&self) -> Option<u32> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                Some(geometry.cell_size.1)
            }
            Self::Sixel(_, geometry) => Some(geometry.cell_height),
            Self::Iterm { cell_height, .. } => Some(*cell_height),
            #[cfg(test)]
            Self::TestInline(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SixelPlacementGeometry {
    pub(crate) cell_height: u32,
    pub(crate) clipped_top_px: u32,
    pub(crate) clip_rows: Option<usize>,
}

impl PlacedImage {
    pub(crate) fn shared_kitty_image_id(&self) -> Option<u32> {
        match &self.kind {
            PlacementKind::KittyShared { image_id, .. } => Some(image_id.get()),
            _ => None,
        }
    }

    pub(crate) fn shared_kitty_placement(&self) -> Option<(u32, Option<u32>)> {
        match &self.kind {
            PlacementKind::KittyShared {
                image_id,
                placement_id,
                ..
            } => Some((image_id.get(), placement_id.map(std::num::NonZeroU32::get))),
            _ => None,
        }
    }

    pub(crate) fn is_kitty_placement(&self) -> bool {
        self.kind.kitty_geometry().is_some()
    }

    pub(super) fn rebase_after_front_trim(
        &mut self,
        popped: usize,
    ) -> bool {
        if let Some(row) = self.row.checked_sub(popped) {
            self.row = row;
            true
        } else {
            self.trim_top(popped - self.row, 0)
        }
    }

    fn trim_top(
        &mut self,
        rows: usize,
        new_row: usize,
    ) -> bool {
        let rows = u32::try_from(rows).unwrap_or(u32::MAX);
        let protocol = &self.kind;
        if let Some(mut geometry) = protocol.kitty_geometry()
            && geometry.render_fit().is_some()
        {
            if self.display_height == 0 {
                return false;
            }
            let (_, y, _, height) = geometry.trimmed_layout();
            let pixels = f64::from(rows) * f64::from(geometry.cell_size.1);
            if pixels >= f64::from(y + height) {
                return false;
            }
            geometry.crop = (geometry.crop
                + (pixels - f64::from(y.max(0.0))).max(0.0) / f64::from(height))
            .min(1.0);
            geometry.clipped_rows = geometry.clipped_rows.saturating_add(rows);
            self.row = new_row;
            self.update_trimmed_kitty_layout(geometry);
            return self.display_height != 0;
        }
        let Some(cell_height) = protocol.cell_height() else {
            return false;
        };
        let clip_rows = protocol
            .clip_rows()
            .map(|kept| kept.saturating_sub(rows as usize));
        if clip_rows == Some(0) {
            return false;
        }
        let pixels = rows.saturating_mul(cell_height);
        let clipped = pixels.saturating_sub(self.cell_y_offset);
        self.cell_y_offset = self.cell_y_offset.saturating_sub(pixels);
        self.display_height = self.display_height.saturating_sub(clipped);
        match &mut self.kind {
            PlacementKind::KittyInline(_, geometry)
            | PlacementKind::KittyShared { geometry, .. } => {
                geometry.clipped_rows = geometry.clipped_rows.saturating_add(rows);
                geometry.clipped_pixels = geometry.clipped_pixels.saturating_add(clipped);
            }
            PlacementKind::Sixel(_, geometry) => {
                geometry.clip_rows = clip_rows;
                geometry.clipped_top_px = geometry.clipped_top_px.saturating_add(clipped);
            }
            PlacementKind::Iterm {
                geometry,
                clipped_top_px,
                clip_rows: kept,
                ..
            } => {
                *kept = clip_rows;
                *clipped_top_px = clipped_top_px.saturating_add(clipped);
                if let Some(geometry) = geometry {
                    geometry.trimmed_rows = geometry.trimmed_rows.saturating_add(rows);
                    if clipped != 0 {
                        geometry.crop = Some((
                            *clipped_top_px,
                            self.display_height.saturating_add(*clipped_top_px),
                        ));
                    }
                }
            }
            #[cfg(test)]
            PlacementKind::TestInline(_) => unreachable!("test placements have no cell height"),
        }
        self.row = new_row;
        self.display_height != 0
    }

    pub(crate) fn update_cell_size(
        &mut self,
        cell_size: (u32, u32),
    ) {
        match &mut self.kind {
            PlacementKind::Sixel(_, geometry) => {
                geometry.cell_height = cell_size.1;
            }
            PlacementKind::Iterm {
                geometry,
                pixels: image,
                cell_height,
                clipped_top_px,
                ..
            } => {
                *cell_height = cell_size.1;
                let Some(geometry) = geometry else {
                    return;
                };
                let Some(layout) =
                    geometry.layout((image.image.width, image.image.height), cell_size)
                else {
                    self.display_width = 0;
                    self.display_height = 0;
                    return;
                };
                let trimmed_px = geometry.trimmed_rows.saturating_mul(cell_size.1);
                *clipped_top_px = geometry.crop.map_or(0, |(clipped, full)| {
                    (u64::from(clipped) * u64::from(layout.height) / u64::from(full)) as u32
                });
                self.display_width = layout.width;
                self.display_height = layout.height.saturating_sub(*clipped_top_px);
                self.cell_x_offset = layout.x;
                self.cell_y_offset = if geometry.crop.is_some() {
                    0
                } else {
                    layout.y.saturating_sub(trimmed_px)
                };
            }
            PlacementKind::KittyInline(_, geometry)
            | PlacementKind::KittyShared { geometry, .. } => {
                let Some(layout) = geometry.layout(cell_size) else {
                    self.display_width = 0;
                    self.display_height = 0;
                    return;
                };
                geometry.cell_size = cell_size;
                if geometry.clipped_rows != 0 && geometry.render_fit().is_some() {
                    let geometry = *geometry;
                    self.update_trimmed_kitty_layout(geometry);
                    return;
                }
                self.display_width = layout.width;
                // Native placements keep their original pixel scale. Only
                // scrolling changes the retained source pixels.
                self.display_height = layout.height.saturating_sub(geometry.clipped_pixels);
                self.cell_x_offset = layout.x;
                self.cell_y_offset = layout.y;
            }
            #[cfg(test)]
            PlacementKind::TestInline(_) => {}
        }
    }

    fn update_trimmed_kitty_layout(
        &mut self,
        mut geometry: KittyPlacementGeometry,
    ) {
        let (x, y, width, height) = geometry.trimmed_layout();
        self.cell_x_offset = x as u32;
        self.cell_y_offset = y as u32;
        self.display_width = width.ceil() as u32;
        self.display_height = ((y + height).ceil() as u32).saturating_sub(self.cell_y_offset);
        geometry.clipped_pixels = (-y) as u32;
        match &mut self.kind {
            PlacementKind::KittyInline(_, stored)
            | PlacementKind::KittyShared {
                geometry: stored, ..
            } => *stored = geometry,
            _ => unreachable!("only Kitty placements use Kitty layout"),
        }
    }

    pub(crate) fn pixel_rect(
        &self,
        cell_width: u32,
        row_pitch: f32,
    ) -> (f32, f32, f32, f32) {
        let fitted = match &self.kind {
            PlacementKind::Iterm {
                pixels,
                geometry: Some(geometry),
                cell_height,
                ..
            } => geometry
                .render_fit((cell_width, *cell_height))
                .and_then(|fit| {
                    fit.resized_rect(
                        (pixels.image.width, pixels.image.height),
                        (self.cell_y_offset, self.display_height),
                        (cell_width as f32, row_pitch),
                    )
                })
                .map(|(x, y, width, height, crop)| (x, y, width, height - crop)),
            PlacementKind::KittyInline(_, geometry)
            | PlacementKind::KittyShared { geometry, .. } => {
                geometry.pixel_rect(cell_width, row_pitch)
            }
            _ => None,
        };
        fitted.unwrap_or((
            self.cell_x_offset as f32,
            self.cell_y_offset as f32,
            self.display_width as f32,
            self.display_height as f32,
        ))
    }

    pub(crate) fn rows_from_anchor(
        &self,
        cell_height: u32,
    ) -> usize {
        let protocol = &self.kind;
        if let Some(geometry) = protocol.kitty_geometry()
            && let Some((_, y, _, height)) =
                geometry.pixel_rect(geometry.cell_size.0, cell_height as f32)
        {
            return (f64::from(y + height) / f64::from(cell_height)).ceil() as usize;
        }
        let rows = (u64::from(self.cell_y_offset) + u64::from(self.display_height))
            .div_ceil(u64::from(cell_height))
            .max(1) as usize;
        rows.min(protocol.clip_rows().unwrap_or(usize::MAX))
    }
}

#[cfg(test)]
mod tests {
    use image41::DecodedImage;

    use super::budget::remove_overlapping;
    use super::*;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

    #[test]
    fn physical_images_follow_their_text_cells_when_rewrapped() {
        for archive in [false, true] {
            let mut term = TestTerm::new(8, 6, 50, 16, 8);
            if archive {
                term.process(b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07");
            }
            term.process(b"abcdefgh");
            let left = place_test_image(&mut term, 0, 1, 16);
            let right = place_test_image(&mut term, 0, 5, 16);
            if archive {
                term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07");
            }
            for (width, right_anchor) in [(4, (1, 1)), (8, (0, 5))] {
                term.resize(width, 6);
                let images = if archive {
                    &term.active.archive.blocks()[0].images
                } else {
                    &term.active.images
                };
                let anchor = |id| (images[&id].row, images[&id].col);
                assert_eq!(anchor(left), (0, 1));
                assert_eq!(anchor(right), right_anchor);
            }
        }
    }

    #[test]
    fn sixel_can_replace_an_image_at_the_inline_budget_limit() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_decoded_bytes = PlacementCharge::BYTES + 4;
        term.inner
            .place_sixel_image(DecodedImage::single_frame(1, 1, vec![0; 4]));
        let old = *term.active.images.keys().next().unwrap();
        term.process(b"\x1b[H");
        term.inner
            .place_sixel_image(DecodedImage::single_frame(2, 1, vec![0; 8]));
        assert!(term.active.images.contains_key(&old));
        term.inner
            .place_sixel_image(DecodedImage::single_frame(1, 1, vec![255; 4]));
        assert_eq!(term.active.images.len(), 1);
        assert!(!term.active.images.contains_key(&old));
    }

    #[test]
    fn inline_pixels_share_a_budget_between_screens() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_decoded_bytes = 2 * (PlacementCharge::BYTES + 4);
        let make_image = || DecodedImage::single_frame(1, 1, vec![255; 4]);
        term.inner.place_sixel_image(make_image());
        term.process(b"\x1b[?1049h");
        term.inner.place_sixel_image(make_image());
        term.process(b"\x1b[1;2H");
        term.inner.place_sixel_image(make_image());
        assert_eq!(term.active.images.len(), 1);
        term.process(b"\x1b[?1049l\x1b[1;2H");
        term.inner.place_sixel_image(make_image());
        assert_eq!(term.active.images.len(), 2);
    }

    #[test]
    fn sixel_redraw_at_same_position_replaces_previous() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let id_a = place_test_image(&mut term, 5, 0, 32);

        remove_overlapping(&mut term.active.images, 5, 2, 0, 16);

        assert!(!term.active.images.contains_key(&id_a));
    }

    #[test]
    fn sixel_different_columns_coexist() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let id_a = place_test_image(&mut term, 5, 0, 32);
        let id_b = place_test_image(&mut term, 5, 10, 32);

        remove_overlapping(&mut term.active.images, 5, 2, 0, 16);

        assert!(!term.active.images.contains_key(&id_a));
        assert!(term.active.images.contains_key(&id_b));
    }

    #[test]
    fn kitty_cursor_scroll_breaks_the_wrap_into_a_fixed_footer() {
        use crate::selection::SelectionMode;
        use crate::selection::extend_selection;
        use crate::selection::selection_text;
        use crate::selection::start_selection;

        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"\x1b[3;1HABCDE\x1b[2;3r\x1b[3;1H");
        // A two-row placement moves down one row under Kitty's cursor policy.
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=2,q=2;/wAA/w==\x1b\\");
        assert_eq!(term.cursor(), (2, 1));
        term.process(b"\x1b[3;1HXYZ");

        for width in [4, 8] {
            term.resize(width, 4);
            let start =
                start_selection(&term.active, &term.viewport, 0, 1, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, &term.active, &term.viewport, 0, 3);
            assert_eq!(
                selection_text(selection.as_ref(), &term.active).as_deref(),
                Some("ABCD\nXYZ\nE"),
                "width {width}"
            );
        }
    }

    #[test]
    fn scroll_region_shifts_images_up() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[1;8r");
        let id = place_test_image(&mut term, 5, 0, 16);
        term.process(b"\x1b[H");
        term.process(b"\x1b[2M");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.row, 3, "image should shift up by 2 rows");
    }

    #[test]
    fn scroll_region_drops_image_pushed_out_of_top() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[1;8r");
        let id = place_test_image(&mut term, 2, 0, 16);
        term.process(b"\x1b[H");
        term.process(b"\x1b[5M");

        assert!(
            !term.active.images.contains_key(&id),
            "image scrolled past region top should be dropped"
        );
    }

    #[test]
    fn scroll_region_preserves_images_outside_region() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[2;5r");
        let id = place_test_image(&mut term, 8, 0, 16);
        term.process(b"\x1b[2H");
        term.process(b"\x1b[2M");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.row, 8, "image outside region is unaffected");
    }

    #[test]
    fn ed_2_removes_visible_images() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 3, 0, 16);
        term.process(b"\x1b[2J");

        assert!(
            !term.active.images.contains_key(&id),
            "ED 2 should drop images on the visible area"
        );
    }

    #[test]
    fn el_removes_image_when_anchor_cell_is_cleared() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[6;4H\x1b[K");

        assert!(
            !term.active.images.contains_key(&id),
            "EL should drop an image whose anchor cell is erased"
        );
    }

    #[test]
    fn printing_removes_image_when_anchor_cell_is_overwritten() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[6;4Ha");

        assert!(
            !term.active.images.contains_key(&id),
            "printing over an image anchor cell should drop the image"
        );
    }

    #[test]
    fn insert_chars_moves_image_anchor_right() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 3, 16);

        term.process(b"\x1b[6;4H\x1b[2@");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 5);
    }

    #[test]
    fn delete_chars_moves_image_anchor_left() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 5, 16);

        term.process(b"\x1b[6;4H\x1b[2P");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 3);
    }

    #[test]
    fn insert_chars_drops_image_anchor_pushed_past_right_edge() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 9, 16);

        term.process(b"\x1b[6;9H\x1b[2@");

        assert!(
            !term.active.images.contains_key(&id),
            "ICH should drop anchors shifted past the row edge"
        );
    }

    #[test]
    fn insert_columns_moves_image_anchor_right() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 3, 16);

        term.process(b"\x1b[6;4H\x1b[2'}");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 5);
    }

    #[test]
    fn delete_columns_moves_image_anchor_left() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 5, 16);

        term.process(b"\x1b[6;4H\x1b[2'~");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 3);
    }

    #[test]
    fn column_edits_clip_anchors_at_the_rectangle_edges() {
        for (edit, clipped_col, moved_col, expected) in
            [(b'}', 4, 4, "AB CDF"), (b'~', 2, 2, "ABDE F")]
        {
            let mut term = TestTerm::new(6, 4, 0, 16, 8);
            term.process(b"123456\r\nABCDEF\r\nabcdef\r\n789012");
            term.process(b"\x1b[2;3r\x1b[?69h\x1b[2;5s\x1b[2;3H");
            let outside = [(0, 3), (1, 1), (1, 5), (3, 3)]
                .map(|(row, col)| (place_test_image(&mut term, row, col, 16), (row, col)));
            let moved = place_test_image(&mut term, 1, 3, 16);
            let clipped = place_test_image(&mut term, 2, clipped_col, 16);

            term.process(&[0x1b, b'[', b'\'', edit]);

            assert_eq!(term.row_text(1), expected);
            assert_eq!(term.active.images[&moved].col, moved_col);
            assert!(!term.active.images.contains_key(&clipped));

            term.process(&[0x1b, b'[', b'9', b'\'', edit]);

            assert_eq!(term.row_text(1), "AB   F");
            assert_eq!(term.row_text(2), "ab   f");
            assert_eq!(term.active.images.len(), outside.len());
            for (id, anchor) in outside {
                let image = &term.active.images[&id];
                assert_eq!((image.row, image.col), anchor);
            }
        }
    }

    #[test]
    fn character_edits_clip_anchors_at_the_double_width_display_limit() {
        for edit in [b"\x1b[9@", b"\x1b[9P"] {
            let mut term = TestTerm::new(8, 2, 0, 16, 8);
            term.process(b"\x1b#6ABCD\x1b[1;2H");
            let kept = place_test_image(&mut term, 0, 0, 16);
            let clipped = place_test_image(&mut term, 0, 3, 16);
            let hidden = place_test_image(&mut term, 0, 4, 16);
            let next_row = place_test_image(&mut term, 1, 3, 16);

            term.process(edit);

            assert_eq!(term.row_text(0).trim_end(), "A");
            assert!(!term.active.images.contains_key(&clipped));
            assert_eq!(term.active.images[&kept].col, 0);
            assert_eq!(term.active.images[&hidden].col, 4);
            assert_eq!(term.active.images[&next_row].col, 3);
        }
    }

    #[test]
    fn el_keeps_image_when_only_covered_cells_are_cleared() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_test_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[7;1H\x1b[2K");

        assert!(
            term.active.images.contains_key(&id),
            "clearing cells covered by image pixels should not drop the anchor"
        );
    }
}
