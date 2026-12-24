use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use image41::DecodedImage;
use image41::kitty::KittyPlacementIndex;
use utils41::Instant;

use crate::screen;
use crate::screen::Screen;
use crate::screen::grid::Viewport;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

mod anchors;
pub(crate) mod screen_images;
pub(crate) use anchors::ScreenImages;

pub const KITTY_UNICODE_PLACEHOLDER: char = '\u{10EEEE}';

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingKittyRoot {
    /// `Some(0)` means the transmission displays an unnamed placement.
    pub(crate) placement_id: Option<u32>,
}

pub fn is_kitty_unicode_placeholder_cell(cell: &str) -> bool {
    cell.starts_with(KITTY_UNICODE_PLACEHOLDER)
}

const MAX_PLACEMENT_CELLS: u32 = 4096;
const MAX_PLACEMENT_PIXELS: u32 = 32_768;

#[derive(Clone, Copy)]
pub(crate) struct ImageLayout {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Clone, Copy)]
enum ImageFit {
    Stretch,
    PreserveAspect,
    Kitty,
}

pub(crate) fn image_layout(
    source: (u32, u32),
    bounds: (Option<u32>, Option<u32>),
    preserve_aspect: bool,
    cell_size: (u32, u32),
    offsets: (u32, u32),
) -> Option<ImageLayout> {
    let fit = if preserve_aspect {
        ImageFit::PreserveAspect
    } else {
        ImageFit::Stretch
    };
    fit_image_layout(source, bounds, cell_size, offsets, fit)
}

fn fit_image_layout(
    (width, height): (u32, u32),
    bounds: (Option<u32>, Option<u32>),
    (cell_width, cell_height): (u32, u32),
    (x, y): (u32, u32),
    fit: ImageFit,
) -> Option<ImageLayout> {
    if width == 0 || height == 0 || x >= cell_width || y >= cell_height {
        return None;
    }

    let (box_width, box_height) = bounds;
    let available = (
        box_width.map(|w| w.saturating_sub(x)),
        box_height.map(|h| h.saturating_sub(y)),
    );
    if available.0 == Some(0) || available.1 == Some(0) {
        return None;
    }
    let (mut fitted_width, mut fitted_height) =
        (available.0.unwrap_or(width), available.1.unwrap_or(height));
    if !matches!(fit, ImageFit::Stretch) {
        // Kitty's renderer keeps fractional dimensions. Include any partial
        // pixel on an unbounded axis when counting cells occupied by the image.
        let cover_unbounded_axis = matches!(fit, ImageFit::Kitty);
        let match_width = match available {
            (Some(w), Some(h)) => {
                Some(u64::from(w) * u64::from(height) <= u64::from(h) * u64::from(width))
            }
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        match match_width {
            Some(true) => {
                fitted_height = scaled_dimension(
                    height,
                    fitted_width,
                    width,
                    cover_unbounded_axis && box_height.is_none(),
                )?;
            }
            Some(false) => {
                fitted_width = scaled_dimension(
                    width,
                    fitted_height,
                    height,
                    cover_unbounded_axis && box_width.is_none(),
                )?;
            }
            None => {}
        }
    }
    let area_width = box_width.unwrap_or(fitted_width);
    let area_height = box_height.unwrap_or(fitted_height);
    let cols = box_width
        .unwrap_or(area_width.checked_add(x)?)
        .div_ceil(cell_width);
    let rows = box_height
        .unwrap_or(area_height.checked_add(y)?)
        .div_ceil(cell_height);
    if area_width == 0
        || area_height == 0
        || area_width > MAX_PLACEMENT_PIXELS
        || area_height > MAX_PLACEMENT_PIXELS
        || cols > MAX_PLACEMENT_CELLS
        || rows > MAX_PLACEMENT_CELLS
    {
        return None;
    }
    Some(ImageLayout {
        width: fitted_width,
        height: fitted_height,
        x: x.checked_add((available.0.unwrap_or(fitted_width) - fitted_width) / 2)?,
        y: y.checked_add((available.1.unwrap_or(fitted_height) - fitted_height) / 2)?,
        cols,
        rows,
    })
}

fn scaled_dimension(
    source: u32,
    target: u32,
    other_source: u32,
    round_up: bool,
) -> Option<u32> {
    let numerator = u64::from(source) * u64::from(target);
    let denominator = u64::from(other_source);
    let pixels = if round_up {
        numerator.div_ceil(denominator)
    } else {
        numerator / denominator
    };
    u32::try_from(pixels.max(1)).ok()
}

pub(crate) fn kitty_image_layout(
    source: (u32, u32),
    (columns, rows): (u32, u32),
    (cell_width, cell_height): (u32, u32),
    offsets: (u32, u32),
) -> Option<ImageLayout> {
    let width = columns.checked_mul(cell_width)?;
    let height = rows.checked_mul(cell_height)?;
    fit_image_layout(
        source,
        (
            (columns != 0).then_some(width),
            (rows != 0).then_some(height),
        ),
        (cell_width, cell_height),
        offsets,
        ImageFit::Kitty,
    )
}

/// Inline image placed in the terminal grid.
#[derive(Debug, Clone)]
pub struct PlacedImage {
    /// Inline pixels or a reference to shared Kitty frame data.
    pub image: PlacedImageData,
    pub(crate) placement_charge: Arc<PlacementCharge>,
    pub(crate) geometry: PlacementGeometry,
    /// Original filename supplied by an iTerm2 inline image sender.
    pub name: Option<Arc<str>>,
    /// Terminal-local image id used for storage and renderer diffing.
    pub id: u64,
    /// Kitty protocol image id, when this placement came from kitty graphics.
    pub kitty_image_id: Option<u32>,
    /// Whether Kitty commands control this placement, including images without
    /// an id.
    pub is_kitty: bool,
    /// Kitty protocol placement id, unique only together with `kitty_image_id`.
    pub kitty_placement_id: Option<u32>,
    /// A physical parent, identified by its terminal-local placement ID.
    pub relative_to: Option<RelativePlacement>,
    /// Absolute row index in `grid.rows` where the image top-left is placed.
    pub row: usize,
    /// Column position of the image top-left.
    pub col: u32,
    /// Final rendered pixel width. For sixel this matches `image.width`; for
    /// kitty this can differ when the app requested `c=` columns of display
    /// and the renderer scales the quad to fit.
    pub display_width: u32,
    /// Final rendered pixel height. For sixel this matches `image.height`;
    /// for kitty this can differ when the app requested `r=` rows of display.
    pub display_height: u32,
    /// Pixel offset from the left edge of the placement's first cell.
    pub cell_x_offset: u32,
    /// Pixel offset from the top edge of the placement's first cell.
    pub cell_y_offset: u32,
    /// Kitty z-index. Negative images render below text; zero and positive
    /// images render above text. Sixel/iTerm placements use zero.
    pub z_index: i32,
    /// Placement time for inline GIF/video playback. Kitty placements use the
    /// shared image clock instead.
    pub placed_at: Instant,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PlacementGeometry {
    Kitty(KittyPlacementGeometry),
    Sixel(SixelPlacementGeometry),
    Iterm(Option<ItermPlacementGeometry>),
    #[cfg(test)]
    TestInline,
}

/// Checked view of the placement's geometry and public compatibility fields.
/// An unnamed Kitty placement owns pixels; only a shared placement has IDs.
#[derive(Clone, Copy)]
pub(crate) enum PlacementProtocol<'a> {
    KittyInline(&'a Arc<InlineImage>, KittyPlacementGeometry),
    KittyShared {
        geometry: KittyPlacementGeometry,
        image_id: u32,
        placement_id: Option<u32>,
        generation: u64,
        source_rect: [u32; 4],
    },
    Sixel(&'a Arc<InlineImage>, SixelPlacementGeometry),
    Iterm {
        pixels: &'a Arc<InlineImage>,
        geometry: Option<ItermPlacementGeometry>,
        cell_height: u32,
        clipped_top_px: u32,
        clip_rows: Option<usize>,
    },
    #[cfg(test)]
    TestInline(&'a Arc<InlineImage>),
}

impl<'a> PlacementProtocol<'a> {
    fn kitty_geometry(self) -> Option<KittyPlacementGeometry> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => Some(geometry),
            _ => None,
        }
    }

    fn inline_pixels(self) -> Option<&'a Arc<InlineImage>> {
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
        self,
        cell_size: (u32, u32),
    ) -> Option<ImageCellFit> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                geometry.render_fit()
            }
            Self::Iterm { geometry, .. } => {
                geometry?.render_fit(cell_size).map(ImageCellFit::Iterm)
            }
            _ => None,
        }
    }

    fn clip_rows(self) -> Option<usize> {
        match self {
            Self::Iterm { clip_rows, .. } => clip_rows,
            Self::Sixel(_, geometry) => geometry.clip_rows,
            _ => None,
        }
    }

    fn clipped_top_px(self) -> u32 {
        match self {
            Self::Iterm { clipped_top_px, .. } => clipped_top_px,
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                geometry.clipped_pixels
            }
            _ => 0,
        }
    }

    fn cell_height(self) -> Option<u32> {
        match self {
            Self::KittyInline(_, geometry) | Self::KittyShared { geometry, .. } => {
                Some(geometry.cell_size.1)
            }
            Self::Sixel(_, geometry) => Some(geometry.cell_height),
            Self::Iterm { cell_height, .. } => Some(cell_height),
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct KittyPlacementGeometry {
    pub(crate) source_size: (u32, u32),
    pub(crate) cell_span: (u32, u32),
    pub(crate) offsets: (u32, u32),
    pub(crate) cell_size: (u32, u32),
    pub(crate) clipped_rows: u32,
    pub(crate) clipped_pixels: u32,
    pub(crate) crop: f64,
}

impl KittyPlacementGeometry {
    pub(crate) fn rect(
        self,
        cell_width: u32,
        row_pitch: f32,
    ) -> Option<(f32, f32, f32, f32)> {
        self.render_fit()?
            .kitty_rect(self.source_size, (cell_width as f32, row_pitch))
    }

    pub(crate) fn layout(
        self,
        cell_size: (u32, u32),
    ) -> Option<ImageLayout> {
        let (x, mut y) = self.offsets;
        if self.cell_span == (0, 0) && self.clipped_rows != 0 {
            // The offset belonged to the first row, which has been removed.
            y = 0;
        }
        kitty_image_layout(self.source_size, self.cell_span, cell_size, (x, y))
    }

    pub(crate) fn render_fit(self) -> Option<ImageCellFit> {
        let (columns, rows) = self.cell_span;
        let (x_offset, y_offset) = self.offsets;
        (columns != 0 || rows != 0).then_some(ImageCellFit::Kitty {
            columns,
            rows,
            x_offset,
            y_offset,
            trimmed_rows: self.clipped_rows,
            crop: self.crop,
            column_scale: 1,
        })
    }

    fn trimmed_layout(self) -> (f32, f32, f32, f32) {
        let (width, height) = self.cell_size;
        self.render_fit()
            .unwrap()
            .kitty_rect(self.source_size, (width as f32, height as f32))
            .unwrap()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ItermPlacementGeometry {
    pub(crate) width: image41::iterm::Dimension,
    pub(crate) height: image41::iterm::Dimension,
    pub(crate) viewport_size: (u32, u32),
    pub(crate) available_width: image41::iterm::Dimension,
    pub(crate) preserve_aspect: bool,
    pub(crate) trimmed_rows: u32,
    pub(crate) crop: Option<(u32, u32)>,
}

impl ItermPlacementGeometry {
    pub(crate) fn uses_relative_dimensions(self) -> bool {
        use image41::iterm::Dimension;

        [self.width, self.height]
            .into_iter()
            .any(|dimension| matches!(dimension, Dimension::Cells(_) | Dimension::Percent(_)))
    }

    pub(crate) fn layout(
        self,
        source_size: (u32, u32),
        (cell_width, cell_height): (u32, u32),
    ) -> Option<ImageLayout> {
        let width = Self::bound(self.width, cell_width, self.viewport_size.0)?;
        let height = Self::bound(self.height, cell_height, self.viewport_size.1)?;
        let available = self.available_width.to_pixels(cell_width, 0)?;
        let fit = |width| {
            image_layout(
                source_size,
                (width, height),
                self.preserve_aspect,
                (cell_width, cell_height),
                (0, 0),
            )
        };
        if let Some(width) = width {
            return fit(Some(width.min(available)));
        }
        // An automatic width can exceed the placement limits before fitting.
        fit(None)
            .filter(|layout| layout.width <= available)
            .or_else(|| fit(Some(available)))
    }

    fn bound(
        dimension: image41::iterm::Dimension,
        cell: u32,
        cells: u32,
    ) -> Option<Option<u32>> {
        use image41::iterm::Dimension;

        Some(match dimension {
            Dimension::Auto => None,
            Dimension::Percent(_) => Some(dimension.to_pixels(cell, cells.checked_mul(cell)?)?),
            _ => Some(dimension.to_pixels(cell, 0)?),
        })
    }

    pub(crate) fn render_fit(
        self,
        (cell_width, cell_height): (u32, u32),
    ) -> Option<ItermCellFit> {
        use image41::iterm::Dimension;

        let relative_width = matches!(self.width, Dimension::Cells(_) | Dimension::Percent(_));
        let rows = match self.height {
            Dimension::Cells(rows) => Some(rows),
            _ if relative_width => None,
            _ => return None,
        };
        Some(ItermCellFit {
            relative_width,
            nominal_cell_width: cell_width,
            fixed_height: if rows.is_none() {
                Self::bound(self.height, cell_height, self.viewport_size.1)?
            } else {
                None
            },
            width: Self::bound(self.width, cell_width, self.viewport_size.0)?,
            available_width: self.available_width.to_pixels(cell_width, 0)?,
            rows,
            nominal_cell_height: cell_height,
            preserve_aspect: self.preserve_aspect,
            trimmed_rows: self.trimmed_rows,
            crop: self.crop,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativePlacement {
    pub(crate) parent: PlacementParent,
    pub(crate) row_offset: i32,
    pub(crate) col_offset: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlacementParent {
    Physical(u64),
    /// Without matching cells the child is hidden, but the parent still
    /// exists and can acquire new placeholder cells later.
    Virtual(VirtualParent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VirtualParent {
    pub(crate) image_id: u32,
    pub(crate) placement_id: u32,
    pub(crate) identity: u64,
}

impl From<&image41::kitty::KittyVirtualPlacement> for VirtualParent {
    fn from(placement: &image41::kitty::KittyVirtualPlacement) -> Self {
        Self {
            image_id: placement.image_id,
            placement_id: placement.placement_id,
            identity: placement.identity,
        }
    }
}

pub(crate) type VirtualAnchors = std::collections::HashMap<VirtualParent, (i64, i64)>;

pub(crate) enum PlacementAnchor {
    Grid(i64, i64),
    /// Virtual descendants stay in the live placement map. Their origin is
    /// computed in rendered-document coordinates before applying offsets.
    Virtual(VirtualParent, i64, i64),
}

pub(crate) fn resolve_placement_anchor(
    images: &BTreeMap<u64, PlacedImage>,
    index: &KittyPlacementIndex,
    relative: RelativePlacement,
    replacing: Option<u64>,
) -> Result<PlacementAnchor, &'static str> {
    resolve_placement_anchor_with_depth(images, index, relative, replacing, None)
        .map(|(anchor, _)| anchor)
}

pub(crate) fn resolve_placement_anchor_with_depth(
    images: &BTreeMap<u64, PlacedImage>,
    index: &KittyPlacementIndex,
    relative: RelativePlacement,
    replacing: Option<u64>,
    excluded_image: Option<u32>,
) -> Result<(PlacementAnchor, usize), &'static str> {
    let (anchor, depth) = walk_parent_anchors(images, relative, replacing, |parent| {
        excluded_image.is_none_or(|id| parent.shared_kitty_image_id() != Some(id))
            && kitty_placement_is_current(parent, index)
    })?;
    if let PlacementAnchor::Virtual(parent, ..) = anchor
        && (excluded_image == Some(parent.image_id)
            || index
                .virtual_placement(parent.image_id, parent.placement_id)
                .is_none_or(|placement| VirtualParent::from(placement) != parent))
    {
        return Err("ENOPARENT");
    }
    Ok((anchor, depth))
}

pub(crate) fn kitty_placement_is_current(
    image: &PlacedImage,
    index: &KittyPlacementIndex,
) -> bool {
    match image.protocol() {
        Some(PlacementProtocol::KittyShared {
            image_id,
            generation,
            ..
        }) => index.image_generation(image_id) == generation,
        Some(_) => true,
        None => false,
    }
}

const MAX_RELATIVE_PLACEMENT_DEPTH: usize = 16;
pub(crate) const MAX_VIRTUAL_DESCENDANTS_PER_SCREEN: usize = 256;

fn walk_parent_anchors(
    images: &BTreeMap<u64, PlacedImage>,
    relative: RelativePlacement,
    replacing: Option<u64>,
    valid_parent: impl Fn(&PlacedImage) -> bool,
) -> Result<(PlacementAnchor, usize), &'static str> {
    let mut next_parent = relative.parent;
    let mut row_offset = i64::from(relative.row_offset);
    let mut col_offset = i64::from(relative.col_offset);
    for depth in 1..=MAX_RELATIVE_PLACEMENT_DEPTH {
        let parent_id = match next_parent {
            PlacementParent::Physical(id) => id,
            PlacementParent::Virtual(parent) => {
                return Ok((
                    PlacementAnchor::Virtual(parent, row_offset, col_offset),
                    depth,
                ));
            }
        };
        if Some(parent_id) == replacing {
            return Err("ECYCLE");
        }
        let parent = images.get(&parent_id).ok_or("ENOPARENT")?;
        if !valid_parent(parent) {
            return Err("ENOPARENT");
        }
        let Some(relative) = parent.relative_to else {
            let clipped_rows = parent
                .protocol()
                .and_then(PlacementProtocol::kitty_geometry)
                .map_or(0, |geometry| geometry.clipped_rows);
            return Ok((
                PlacementAnchor::Grid(
                    parent.row as i64 - i64::from(clipped_rows) + row_offset,
                    i64::from(parent.col) + col_offset,
                ),
                depth,
            ));
        };
        next_parent = relative.parent;
        row_offset += i64::from(relative.row_offset);
        col_offset += i64::from(relative.col_offset);
    }
    Err("ETOODEEP")
}

pub(super) fn prune_missing_parents(images: &mut BTreeMap<u64, PlacedImage>) {
    let removed: Vec<_> = images
        .values()
        .filter_map(|image| {
            let relative = image.relative_to?;
            walk_parent_anchors(images, relative, None, |_| true)
                .is_err()
                .then_some(image.id)
        })
        .collect();
    for id in removed {
        images.remove(&id);
    }
}

/// These placements track text across the screen, rather than owning a row
/// in the command block where their placement command arrived.
pub(super) fn keep_virtual_descendants(
    images: &mut BTreeMap<u64, PlacedImage>
) -> BTreeMap<u64, PlacedImage> {
    let ids: Vec<_> = images
        .values()
        .filter_map(|image| {
            let relative = image.relative_to?;
            matches!(
                walk_parent_anchors(images, relative, None, |_| true),
                Ok((PlacementAnchor::Virtual(..), _))
            )
            .then_some(image.id)
        })
        .collect();
    ids.into_iter()
        .filter_map(|id| images.remove_entry(&id))
        .collect()
}

pub(super) fn move_relative_descendants(
    source: &mut BTreeMap<u64, PlacedImage>,
    destination: &mut BTreeMap<u64, PlacedImage>,
    parent: u64,
) {
    let descendants: Vec<_> = source
        .values()
        .filter_map(|image| physical_ancestor_distance(source, image, parent).map(|_| image.id))
        .collect();
    for id in descendants {
        if let Some(image) = source.remove(&id) {
            destination.insert(id, image);
        }
    }
}

pub(crate) fn validate_descendant_depth(
    images: &BTreeMap<u64, PlacedImage>,
    parent: u64,
    parent_depth: usize,
) -> Result<(), &'static str> {
    let remaining_depth = MAX_RELATIVE_PLACEMENT_DEPTH - parent_depth;
    if images.values().any(|image| {
        physical_ancestor_distance(images, image, parent)
            .is_some_and(|depth| depth > remaining_depth)
    }) {
        return Err("ETOODEEP");
    }
    Ok(())
}

fn physical_ancestor_distance(
    images: &BTreeMap<u64, PlacedImage>,
    image: &PlacedImage,
    ancestor: u64,
) -> Option<usize> {
    let physical_parent = |image: &PlacedImage| match image.relative_to?.parent {
        PlacementParent::Physical(id) => Some(id),
        PlacementParent::Virtual(_) => None,
    };
    let first_parent = physical_parent(image)?;
    std::iter::successors(Some(first_parent), |id| physical_parent(images.get(id)?))
        .take(MAX_RELATIVE_PLACEMENT_DEPTH)
        .position(|id| id == ancestor)
        .map(|index| index + 1)
}

/// Pair a trim of the backing grid with the same trim of its image anchors.
pub(crate) fn rebase_images_after_front_trim(
    images: &mut BTreeMap<u64, PlacedImage>,
    popped: usize,
) {
    if popped == 0 {
        return;
    }
    retain_image_roots(images, |image| image.rebase_after_front_trim(popped));
}

/// Grid edits act on absolute anchors. A relative placement survives whenever
/// its root survives, even if the child's projected cell leaves the grid.
pub(super) fn retain_image_roots(
    images: &mut BTreeMap<u64, PlacedImage>,
    mut keep: impl FnMut(&mut PlacedImage) -> bool,
) {
    let count = images.len();
    images.retain(|_, image| image.relative_to.is_some() || keep(image));
    if images.len() != count {
        prune_missing_parents(images);
    }
}

pub(crate) fn positioned_anchor<'a>(
    image: &PlacedImage,
    images: &BTreeMap<u64, PlacedImage>,
    index: &KittyPlacementIndex,
    virtual_anchors: impl FnOnce() -> Option<&'a VirtualAnchors>,
    rendered_base: usize,
) -> Option<(i64, i64)> {
    if !kitty_placement_is_current(image, index) {
        return None;
    }
    positioned_kitty_anchor(
        image.relative_to,
        (image.row as i64, i64::from(image.col)),
        images,
        index,
        virtual_anchors,
        rendered_base,
    )
}

pub(crate) fn positioned_kitty_anchor<'a>(
    relative: Option<RelativePlacement>,
    grid_anchor: (i64, i64),
    images: &BTreeMap<u64, PlacedImage>,
    index: &KittyPlacementIndex,
    virtual_anchors: impl FnOnce() -> Option<&'a VirtualAnchors>,
    rendered_base: usize,
) -> Option<(i64, i64)> {
    match relative {
        Some(relative) => match resolve_placement_anchor(images, index, relative, None).ok()? {
            PlacementAnchor::Grid(row, col) => Some((row, col)),
            PlacementAnchor::Virtual(parent, row_offset, col_offset) => {
                let &(row, col) = virtual_anchors()?.get(&parent)?;
                Some((row - rendered_base as i64 + row_offset, col + col_offset))
            }
        },
        None => Some(grid_anchor),
    }
}

pub(super) fn image_screen_column(
    rows: &VecDeque<crate::Row>,
    row: i64,
    col: i64,
) -> i64 {
    let scale = usize::try_from(row)
        .ok()
        .and_then(|row| rows.get(row))
        .map_or(1, |row| row.line_attr.text_layout().0.columns_per_cell());
    col.saturating_mul(i64::from(scale))
}

impl PlacedImage {
    pub(crate) fn protocol(&self) -> Option<PlacementProtocol<'_>> {
        match (
            self.geometry,
            &self.image,
            self.is_kitty,
            self.kitty_image_id,
            self.kitty_placement_id,
        ) {
            (
                PlacementGeometry::Kitty(geometry),
                PlacedImageData::Kitty {
                    generation,
                    source_rect,
                },
                true,
                Some(image_id),
                placement_id,
            ) if image_id != 0 && placement_id != Some(0) => Some(PlacementProtocol::KittyShared {
                geometry,
                image_id,
                placement_id,
                generation: *generation,
                source_rect: *source_rect,
            }),
            (
                PlacementGeometry::Kitty(geometry),
                PlacedImageData::Inline(pixels),
                true,
                None,
                None,
            ) => Some(PlacementProtocol::KittyInline(pixels, geometry)),
            (
                PlacementGeometry::Sixel(geometry),
                PlacedImageData::Inline(pixels),
                false,
                None,
                None,
            ) => Some(PlacementProtocol::Sixel(pixels, geometry)),
            (
                PlacementGeometry::Iterm(geometry),
                PlacedImageData::Iterm {
                    image: pixels,
                    cell_height,
                    clipped_top_px,
                    clip_rows,
                },
                false,
                None,
                None,
            ) => Some(PlacementProtocol::Iterm {
                pixels,
                geometry,
                cell_height: *cell_height,
                clipped_top_px: *clipped_top_px,
                clip_rows: *clip_rows,
            }),
            #[cfg(test)]
            (PlacementGeometry::TestInline, PlacedImageData::Inline(pixels), false, None, None) => {
                Some(PlacementProtocol::TestInline(pixels))
            }
            _ => None,
        }
    }

    pub(crate) fn shared_kitty_image_id(&self) -> Option<u32> {
        match self.protocol()? {
            PlacementProtocol::KittyShared { image_id, .. } => Some(image_id),
            _ => None,
        }
    }

    pub(crate) fn shared_kitty_placement(&self) -> Option<(u32, Option<u32>)> {
        match self.protocol()? {
            PlacementProtocol::KittyShared {
                image_id,
                placement_id,
                ..
            } => Some((image_id, placement_id)),
            _ => None,
        }
    }

    pub(crate) fn is_kitty_placement(&self) -> bool {
        self.protocol()
            .and_then(PlacementProtocol::kitty_geometry)
            .is_some()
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
        let Some(protocol) = self.protocol() else {
            return false;
        };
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
        match (&mut self.geometry, &mut self.image) {
            (PlacementGeometry::Kitty(geometry), _) => {
                geometry.clipped_rows = geometry.clipped_rows.saturating_add(rows);
                geometry.clipped_pixels = geometry.clipped_pixels.saturating_add(clipped);
            }
            (PlacementGeometry::Sixel(geometry), _) => {
                geometry.clip_rows = clip_rows;
                geometry.clipped_top_px = geometry.clipped_top_px.saturating_add(clipped);
            }
            (
                PlacementGeometry::Iterm(geometry),
                PlacedImageData::Iterm {
                    clipped_top_px,
                    clip_rows: kept,
                    ..
                },
            ) => {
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
            _ => unreachable!("validated placement protocol with a cell height"),
        }
        self.row = new_row;
        self.display_height != 0
    }

    pub(crate) fn update_cell_size(
        &mut self,
        cell_size: (u32, u32),
    ) {
        if self.protocol().is_none() {
            return;
        }
        match (&mut self.geometry, &mut self.image) {
            (PlacementGeometry::Sixel(geometry), _) => {
                geometry.cell_height = cell_size.1;
            }
            (
                PlacementGeometry::Iterm(geometry),
                PlacedImageData::Iterm {
                    image,
                    cell_height,
                    clipped_top_px,
                    ..
                },
            ) => {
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
            (PlacementGeometry::Kitty(geometry), _) => {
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
            _ => {}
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
        self.geometry = PlacementGeometry::Kitty(geometry);
    }

    pub(crate) fn kitty_rect(
        &self,
        cell_width: u32,
        row_pitch: f32,
    ) -> Option<(f32, f32, f32, f32)> {
        self.protocol()?
            .kitty_geometry()?
            .rect(cell_width, row_pitch)
    }

    pub(super) fn layout_extent(
        &self,
        col: i64,
        cols: u32,
        cell_size: (u32, u32),
    ) -> Option<i64> {
        let (cell_width, cell_height) = cell_size;
        let left = i128::from(col) * i128::from(cell_width);
        let right = i128::from(cols) * i128::from(cell_width);
        if let Some((x, y, width, height)) = self.kitty_rect(cell_width, cell_height as f32) {
            let left = left as f64 + f64::from(x);
            let bottom = f64::from(y + height);
            if width > 0.0
                && height > 0.0
                && bottom > 0.0
                && left < right as f64
                && left + f64::from(width) > 0.0
            {
                return Some((bottom / f64::from(cell_height)).ceil() as i64);
            }
        } else {
            let left = left + i128::from(self.cell_x_offset);
            if left < right && left + i128::from(self.display_width) > 0 {
                return Some(self.rows_from_anchor(cell_height) as i64);
            }
        }
        None
    }

    pub(crate) fn rows_from_anchor(
        &self,
        cell_height: u32,
    ) -> usize {
        let protocol = self.protocol();
        if let Some(geometry) = protocol.and_then(PlacementProtocol::kitty_geometry)
            && let Some((_, y, _, height)) = geometry.rect(geometry.cell_size.0, cell_height as f32)
        {
            return (f64::from(y + height) / f64::from(cell_height)).ceil() as usize;
        }
        let rows = (u64::from(self.cell_y_offset) + u64::from(self.display_height))
            .div_ceil(u64::from(cell_height))
            .max(1) as usize;
        rows.min(
            protocol
                .and_then(PlacementProtocol::clip_rows)
                .unwrap_or(usize::MAX),
        )
    }
}

#[derive(Debug, Clone)]
pub enum PlacedImageData {
    Inline(Arc<InlineImage>),
    Iterm {
        image: Arc<InlineImage>,
        cell_height: u32,
        clipped_top_px: u32,
        clip_rows: Option<usize>,
    },
    Kitty {
        /// Store identity prevents a stale placement from binding to a reused
        /// image id.
        generation: u64,
        /// Source x, y, width, height. Zero dimensions use the remaining image
        /// area.
        source_rect: [u32; 4],
    },
}

#[derive(Debug, Default)]
struct InlineImageUsage {
    bytes: AtomicUsize,
    placements: AtomicUsize,
}

const MAX_PLACEMENTS: usize = 4096;
pub(crate) const MAX_DIRECT_PLACEMENTS_PER_CELL: usize = 16;

/// Kitty frame edits and sixels share this counter across both screens.
/// Each admission checks the total against the requesting protocol's limit.
/// Retained pixels have separate charges so a full store can still redraw.
#[derive(Debug, Default)]
pub(crate) struct RenderBudget(Arc<AtomicUsize>);

impl RenderBudget {
    pub(crate) fn reserve(
        &self,
        bytes: usize,
        limit: usize,
    ) -> Option<RenderCharge> {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&total| total <= limit)
            })
            .ok()?;
        Some(RenderCharge {
            used: self.0.clone(),
            bytes,
        })
    }
}

#[must_use = "hold until the rendered pixels are retained or discarded"]
pub(crate) struct RenderCharge {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for RenderCharge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct InlineImageBudget(Arc<InlineImageUsage>);

impl InlineImageBudget {
    pub(crate) fn retain(
        &self,
        image: DecodedImage,
        limit: usize,
    ) -> Option<(PlacedImageData, Arc<PlacementCharge>)> {
        let charge = self.reserve_placement(limit)?;
        Some((
            PlacedImageData::Inline(self.retain_pixels(image, limit)?),
            charge,
        ))
    }

    fn retain_pixels(
        &self,
        image: DecodedImage,
        limit: usize,
    ) -> Option<Arc<InlineImage>> {
        let bytes = decoded_bytes(&image)?;
        self.reserve_bytes(bytes, limit)?;
        Some(Arc::new(InlineImage {
            image,
            bytes,
            budget: self.clone(),
        }))
    }

    fn reserve_bytes(
        &self,
        bytes: usize,
        limit: usize,
    ) -> Option<()> {
        self.0
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&total| total <= limit)
            })
            .ok()?;
        Some(())
    }

    pub(crate) fn reserve_placement(
        &self,
        limit: usize,
    ) -> Option<Arc<PlacementCharge>> {
        self.0
            .placements
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_PLACEMENTS).then_some(count + 1)
            })
            .ok()?;
        if self.reserve_bytes(PlacementCharge::BYTES, limit).is_none() {
            self.0.placements.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(Arc::new(PlacementCharge(self.clone())))
    }
}

#[derive(Debug)]
pub(crate) struct PlacementCharge(InlineImageBudget);

impl PlacementCharge {
    pub(crate) const BYTES: usize = std::mem::size_of::<PlacedImage>()
        + std::mem::size_of::<u64>()
        + std::mem::size_of::<Self>()
        + 4 * std::mem::size_of::<usize>();
}

impl Drop for PlacementCharge {
    fn drop(&mut self) {
        self.0.0.bytes.fetch_sub(Self::BYTES, Ordering::Relaxed);
        self.0.0.placements.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn decoded_bytes(image: &DecodedImage) -> Option<usize> {
    image
        .frames
        .iter()
        .try_fold(0usize, |total, frame| total.checked_add(frame.pixels.len()))
}

/// An inline image charged to the session until its last placement is dropped.
#[derive(Debug)]
pub struct InlineImage {
    pub(crate) image: DecodedImage,
    bytes: usize,
    budget: InlineImageBudget,
}

impl Drop for InlineImage {
    fn drop(&mut self) {
        self.budget.0.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// A snapshot of an image visible in the current viewport.
#[derive(Clone)]
pub struct VisibleImage {
    /// Decoded image pixels and frames.
    pub image: DecodedImage,
    /// Original filename supplied by an iTerm2 inline image sender.
    pub name: Option<Arc<str>>,
    /// Source crop, when this snapshot still references the full frame.
    pub source_rect: Option<[u32; 4]>,
    /// Renderer cache identity, including the shared image's frame revision.
    pub id: u64,
    /// Stable placement identity used to order overlapping images.
    pub placement_order: u64,
    /// Kitty protocol image id, when available.
    pub kitty_image_id: Option<u32>,
    /// Shared pixel identity for Kitty placements of the same source frame.
    pub kitty_pixel_revision: Option<u64>,
    /// Row of the image's top edge relative to the top of the viewport.
    /// Negative when the image's top is scrolled above the viewport; the
    /// renderer clips the image to the terminal content rectangle so only the
    /// visible terminal portion is drawn.
    pub screen_row: i32,
    /// Column position.
    pub screen_col: i32,
    /// Only draw the portion of this image inside this physical Unicode
    /// placeholder cell, given as (screen row, screen column).
    pub clip_cell: Option<(u32, u32)>,
    pub clip_bottom_row: Option<u32>,
    /// Cell bounds and offsets to fit again at the renderer's actual row pitch.
    pub cell_fit: Option<ImageCellFit>,
    /// Pixel offset from the placement cell.
    pub cell_x_offset: u32,
    /// Pixel offset from the placement cell.
    pub cell_y_offset: u32,
    /// Pixels above the retained top edge. Render the full source at its
    /// original scale and clip at this edge to keep fractional source rows.
    pub clipped_top_px: u32,
    /// Final rendered pixel width (see [`PlacedImage::display_width`]).
    pub display_width: u32,
    /// Final rendered pixel height (see [`PlacedImage::display_height`]).
    pub display_height: u32,
    /// Index into `image.frames` to render. Kitty snapshots contain only the
    /// selected frame, at index zero. Inline animations use
    /// [`DecodedImage::frame_at`].
    pub frame_index: usize,
    /// Time until the next animation change, or none when no redraw is needed.
    pub next_frame_in: Option<Duration>,
    /// Vertical stacking order.
    pub z_index: i32,
}

#[derive(Debug, Clone, Copy)]
pub enum ImageCellFit {
    Kitty {
        columns: u32,
        rows: u32,
        x_offset: u32,
        y_offset: u32,
        trimmed_rows: u32,
        crop: f64,
        /// Horizontal display scale of a Unicode placeholder's text row.
        column_scale: u32,
    },
    Iterm(ItermCellFit),
}

impl ImageCellFit {
    pub fn kitty_rect(
        self,
        (source_width, source_height): (u32, u32),
        (cell_width, row_pitch): (f32, f32),
    ) -> Option<(f32, f32, f32, f32)> {
        let Self::Kitty {
            columns,
            rows,
            x_offset,
            y_offset,
            trimmed_rows,
            crop,
            column_scale,
        } = self
        else {
            return None;
        };
        let (source_width, source_height) = (
            f64::from(source_width.max(1)),
            f64::from(source_height.max(1)),
        );
        let (cell_width, row_pitch) = (f64::from(cell_width), f64::from(row_pitch));
        let (x_offset, y_offset) = (f64::from(x_offset), f64::from(y_offset));
        let box_width =
            (columns != 0).then_some((f64::from(columns) * cell_width - x_offset).max(0.0));
        let box_height = (rows != 0).then_some((f64::from(rows) * row_pitch - y_offset).max(0.0));
        // Keep the limiting axis exact and multiply before dividing on the
        // other axis. A rounded scale can push an exact edge into the next
        // cell.
        let (mut width, mut height) = match (box_width, box_height) {
            (Some(w), Some(h)) if w * source_height > h * source_width => {
                (h * source_width / source_height, h)
            }
            (Some(w), _) => (w, w * source_height / source_width),
            (None, Some(h)) => (h * source_width / source_height, h),
            (None, None) => (source_width, source_height),
        };
        let mut y = y_offset + (box_height.unwrap_or(height) - height) * 0.5;
        if trimmed_rows != 0 {
            let trimmed_px = f64::from(trimmed_rows) * row_pitch;
            let remaining = if rows == 0 {
                f64::INFINITY
            } else {
                f64::from(rows.saturating_sub(trimmed_rows)) * row_pitch
            };
            if crop >= 1.0 || remaining <= 0.0 || height <= 0.0 {
                return Some((0.0, 0.0, 0.0, 0.0));
            }
            let fitted_height = height.min(remaining / (1.0 - crop));
            width *= fitted_height / height;
            height = fitted_height;
            y = if crop > 0.0 {
                -(crop * height)
            } else {
                (y - trimmed_px).clamp(0.0, (remaining - height).max(0.0))
            };
        }
        let column_scale = f64::from(column_scale);
        Some((
            ((x_offset + (box_width.unwrap_or(width) - width) * 0.5) * column_scale) as f32,
            y as f32,
            (width * column_scale) as f32,
            height as f32,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ItermCellFit {
    pub relative_width: bool,
    pub nominal_cell_width: u32,
    pub fixed_height: Option<u32>,
    pub width: Option<u32>,
    pub available_width: u32,
    pub rows: Option<u32>,
    pub nominal_cell_height: u32,
    pub preserve_aspect: bool,
    pub trimmed_rows: u32,
    pub crop: Option<(u32, u32)>,
}

impl ItermCellFit {
    /// Returns the fitted pixel rectangle and top crop when the displayed
    /// cell pitches change the iTerm layout.
    pub fn resized_rect(
        self,
        (source_width, source_height): (u32, u32),
        (y_offset, display_height): (u32, u32),
        (column_pitch, row_pitch): (f32, f32),
    ) -> Option<(f32, f32, f32, f32, f32)> {
        let nominal_pitch = self.nominal_cell_height as f32;
        let width_scale = if self.relative_width {
            column_pitch / self.nominal_cell_width.max(1) as f32
        } else {
            1.0
        };
        let refit_rows = self.fixed_height.is_none()
            && (self.rows.is_some() || self.preserve_aspect)
            && (row_pitch < nominal_pitch || (self.rows.is_some() && row_pitch > nominal_pitch));
        if width_scale == 1.0 && !refit_rows {
            return None;
        }

        let box_h = self
            .rows
            .map(|rows| rows as f32 * row_pitch)
            .or(self.fixed_height.map(|h| h as f32))
            .or_else(|| (!self.preserve_aspect).then_some(display_height as f32));
        let source_width = source_width.max(1) as f32;
        let aspect = source_width / source_height.max(1) as f32;
        let natural_w = box_h
            .filter(|_| self.preserve_aspect)
            .map_or(source_width, |height| height * aspect);
        let box_w = self
            .width
            .map_or(natural_w, |width| width as f32 * width_scale)
            .min(self.available_width as f32 * width_scale);
        let crop_fraction = self
            .crop
            .map_or(0.0, |(clipped, full)| clipped as f32 / full as f32);
        let occupied_rows = (u64::from(y_offset) + u64::from(display_height))
            .div_ceil(u64::from(self.nominal_cell_height));
        let retained_h = occupied_rows as f32 * row_pitch;
        let height_limit = box_h
            .unwrap_or(f32::INFINITY)
            .min(retained_h / (1.0 - crop_fraction));
        let (width, height) = if self.preserve_aspect {
            (
                box_w.min(height_limit * aspect),
                height_limit.min(box_w / aspect),
            )
        } else {
            (box_w, height_limit)
        };
        let x = if self.width.is_some() {
            (box_w - width) * 0.5
        } else {
            0.0
        };
        let y = if self.crop.is_some() {
            0.0
        } else {
            ((box_h.unwrap_or(height) - height) * 0.5 - self.trimmed_rows as f32 * row_pitch)
                .clamp(0.0, (retained_h - height).max(0.0))
        };
        Some((x, y, width, height, height * crop_fraction))
    }
}

impl VisibleImage {
    pub fn source_bounds(&self) -> [u32; 4] {
        image41::kitty::source_rect(&self.image, self.source_rect.unwrap_or_default())
    }
}

/// Remove any existing image that would overlap a new image placed at
/// `(top_row, col)` spanning `height_rows` grid rows. Column match is
/// exact - sixel apps re-place images at the same column on redraw, and
/// requiring an exact col keeps two images at the same row but different
/// columns (tiled previews, side-by-side thumbnails) from clobbering each
/// other without needing a cell-width value the terminal doesn't track.
pub(super) fn retain_inline_replacement(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    anchor: (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<(PlacedImageData, Arc<PlacementCharge>)> {
    let (image, charge) =
        retain_inline_replacement_pixels(screen, image, limit, anchor, rows, cell_height)?;
    Some((PlacedImageData::Inline(image), charge))
}

fn sixel_patch_base(
    screen: &Screen,
    (row, col): (usize, u32),
) -> Option<&PlacedImage> {
    screen.images.values().rev().find(|placed| {
        placed.row == row
            && placed.col == col
            && placed.relative_to.is_none()
            && placed.z_index == 0
            && placed.cell_x_offset == 0
            && placed.cell_y_offset == 0
    })
}

pub(super) enum SixelPlan {
    Replace,
    Overlay,
    Composite {
        id: u64,
        base: DecodedImage,
        visible: std::ops::Range<usize>,
        size: (u32, u32),
        required: usize,
    },
}

pub(super) fn sixel_plan(
    screen: &Screen,
    raster: &image41::sixel::SixelRaster<'_>,
    limit: usize,
    anchor: (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<SixelPlan> {
    if !raster.transparent() {
        return replacement_fits(screen, raster.bytes(), limit, anchor, rows, cell_height)
            .then_some(SixelPlan::Replace);
    }
    if let Some(placed) = sixel_patch_base(screen, anchor)
        && let Some(plan) = composite_plan(placed, raster.size())
        && inline_placement_fits(screen, plan.output_bytes(raster), limit, anchor, |p| {
            p.id == placed.id
        })
    {
        return Some(plan);
    }
    inline_placement_fits(screen, raster.bytes(), limit, anchor, |_| false)
        .then_some(SixelPlan::Overlay)
}

fn composite_plan(
    placed: &PlacedImage,
    patch_size: (u32, u32),
) -> Option<SixelPlan> {
    let PlacementProtocol::Sixel(old, geometry) = placed.protocol()? else {
        return None;
    };
    let [old_frame] = &*old.image.frames else {
        return None;
    };
    let (old_width, old_height) = (old.image.width, placed.display_height);
    let bytes = |width, height| {
        usize::try_from(u64::from(width) * u64::from(height))
            .ok()?
            .checked_mul(4)
    };
    let bottom = geometry.clipped_top_px.checked_add(old_height)?;
    if old_width == 0
        || bottom > old.image.height
        || old_frame.pixels.len() != bytes(old_width, old.image.height)?
    {
        return None;
    }
    let size = (patch_size.0.max(old_width), patch_size.1.max(old_height));
    let required = bytes(size.0, size.1)?;
    Some(SixelPlan::Composite {
        id: placed.id,
        // Share only the frames so the budget can still reclaim the placement.
        base: old.image.clone(),
        visible: bytes(old_width, geometry.clipped_top_px)?..bytes(old_width, bottom)?,
        size,
        required,
    })
}

impl SixelPlan {
    pub(super) fn output_bytes(
        &self,
        raster: &image41::sixel::SixelRaster<'_>,
    ) -> usize {
        match self {
            Self::Composite { required, .. } => *required,
            Self::Overlay | Self::Replace => raster.bytes(),
        }
    }

    pub(super) fn same_source(
        &self,
        current: &Self,
    ) -> bool {
        match (self, current) {
            (Self::Replace, Self::Replace) | (Self::Overlay, Self::Overlay) => true,
            (
                Self::Composite {
                    id, base, visible, ..
                },
                Self::Composite {
                    id: new_id,
                    base: new_base,
                    visible: new_visible,
                    ..
                },
            ) => {
                id == new_id
                    && visible == new_visible
                    && base.width == new_base.width
                    && Arc::ptr_eq(&base.frames, &new_base.frames)
            }
            _ => false,
        }
    }
}

pub(super) fn render_sixel(
    raster: image41::sixel::SixelRaster<'_>,
    plan: &SixelPlan,
) -> Option<DecodedImage> {
    let SixelPlan::Composite {
        base,
        visible,
        size,
        ..
    } = plan
    else {
        return raster.render();
    };
    let (patch_width, patch_height) = raster.size();
    let mut image = raster.render_padded(*size)?;
    let old_stride = base.width as usize * 4;
    let overlap = base.width.min(patch_width) as usize * 4;
    let old_pixels = &base.frames[0].pixels[visible.clone()];
    let stride = image.width as usize * 4;
    for (row, (dest, source)) in Arc::get_mut(&mut image.frames)?[0]
        .pixels
        .chunks_exact_mut(stride)
        .zip(old_pixels.chunks_exact(old_stride))
        .enumerate()
    {
        // A tiny patch should only need alpha checks inside its bounds.
        let end = if row < patch_height as usize {
            overlap
        } else {
            0
        };
        dest[end..old_stride].copy_from_slice(&source[end..]);
        for (dest, source) in dest[..end]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(source.as_chunks::<4>().0)
        {
            if dest[3] == 0 {
                *dest = *source;
            }
        }
    }
    Some(image)
}

pub(super) fn retain_iterm_replacement(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    anchor: (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<(PlacedImageData, Arc<PlacementCharge>)> {
    let (image, charge) =
        retain_inline_replacement_pixels(screen, image, limit, anchor, rows, cell_height)?;
    Some((
        PlacedImageData::Iterm {
            image,
            cell_height,
            clipped_top_px: 0,
            clip_rows: None,
        },
        charge,
    ))
}

fn retain_inline_replacement_pixels(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    (row, col): (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<(Arc<InlineImage>, Arc<PlacementCharge>)> {
    let bytes = decoded_bytes(&image)?;
    if !replacement_fits(screen, bytes, limit, (row, col), rows, cell_height) {
        return None;
    }
    remove_overlapping(&mut screen.images, row, rows, col, cell_height);
    let budget = &screen.inline_image_budget;
    let charge = budget.reserve_placement(limit)?;
    Some((budget.retain_pixels(image, limit)?, charge))
}

fn replacement_fits(
    screen: &Screen,
    bytes: usize,
    limit: usize,
    (row, col): (usize, u32),
    rows: usize,
    cell_height: u32,
) -> bool {
    inline_placement_fits(screen, bytes, limit, (row, col), |placed| {
        !placed.is_kitty_placement() && overlaps(placed, row, rows, col, cell_height)
    })
}

fn inline_placement_fits(
    screen: &Screen,
    pixels: usize,
    limit: usize,
    anchor: (usize, u32),
    replaces: impl Fn(&PlacedImage) -> bool,
) -> bool {
    let usage = &screen.inline_image_budget.0;
    let mut bytes = usage.bytes.load(Ordering::Relaxed);
    let mut count = usage.placements.load(Ordering::Relaxed);
    let mut at_anchor = 0;
    for placed in screen.images.values() {
        if !replaces(placed) {
            if placed.relative_to.is_none() && (placed.row, placed.col) == anchor {
                at_anchor += 1;
            }
            continue;
        }
        // Pixels and placement metadata can outlive the grid entry
        // independently.
        if Arc::strong_count(&placed.placement_charge) == 1 {
            count -= 1;
            bytes -= PlacementCharge::BYTES;
        }
        if let Some(image) = placed.protocol().and_then(PlacementProtocol::inline_pixels)
            && Arc::strong_count(image) == 1
        {
            bytes -= image.bytes;
        }
    }
    count < MAX_PLACEMENTS
        && at_anchor < MAX_DIRECT_PLACEMENTS_PER_CELL
        && bytes
            .checked_add(PlacementCharge::BYTES)
            .and_then(|total| total.checked_add(pixels))
            .is_some_and(|total| total <= limit)
}

pub(super) fn retain_inline_kitty(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
) -> Option<(PlacedImageData, Arc<PlacementCharge>)> {
    let budget = &screen.inline_image_budget;
    let bytes = decoded_bytes(&image)?.checked_add(PlacementCharge::BYTES)?;
    if bytes > limit {
        return None;
    }
    let used = budget.0.bytes.load(Ordering::Relaxed);
    let mut reclaim = used.saturating_sub(limit - bytes);
    if reclaim != 0 {
        let mut evict = Vec::new();
        // Terminal-local placement IDs increase in insertion order.
        for (&id, placement) in screen.images.iter() {
            if let Some(PlacementProtocol::KittyInline(inline, _)) = placement.protocol()
                && Arc::strong_count(inline) == 1
            {
                evict.push(id);
                let metadata_bytes = if Arc::strong_count(&placement.placement_charge) == 1 {
                    PlacementCharge::BYTES
                } else {
                    0
                };
                reclaim = reclaim.saturating_sub(inline.bytes.saturating_add(metadata_bytes));
                if reclaim == 0 {
                    break;
                }
            }
        }
        if reclaim != 0 {
            return None;
        }
        for id in evict {
            screen.images.remove(&id);
        }
    }
    budget.retain(image, limit)
}

fn remove_overlapping(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    height_rows: usize,
    col: u32,
    cell_height: u32,
) {
    images.retain(|_, img| {
        img.is_kitty_placement() || !overlaps(img, top_row, height_rows, col, cell_height)
    });
}

fn overlaps(
    image: &PlacedImage,
    row: usize,
    rows: usize,
    col: u32,
    cell_height: u32,
) -> bool {
    image.col == col
        && row
            < image
                .row
                .saturating_add(image.rows_from_anchor(cell_height))
        && image.row < row.saturating_add(rows)
}

/// Advance the cursor after an inline image that occupies terminal rows.
///
/// Active command blocks can be shorter than the viewport. When an image moves
/// the cursor into a not-yet-materialized row, allocate that row immediately so
/// rendered-row accounting sees the same cursor position the image protocol
/// just established.
/// Returns whether the advance scrolled the grid or page viewport.
pub(crate) fn advance_cursor_after_inline_image(
    screen: &mut Screen,
    viewport: &Viewport,
    rows: u32,
) -> bool {
    if viewport.rows == 0 {
        screen.cursor.col = 0;
        return false;
    }

    let rows = rows.min(MAX_PLACEMENT_CELLS);
    let reading_position = screen::reading_position(screen, viewport);
    let bottom = viewport.rows - 1;
    let row_limit = if screen.cursor.row <= screen.scroll_bottom {
        screen.scroll_bottom
    } else {
        bottom
    };
    let move_down = rows.min(row_limit.saturating_sub(screen.cursor.row));
    if move_down != 0 {
        screen.cursor.row += move_down;
        screen::ensure_cursor_row_exists(screen, viewport);
    }
    let count = rows - move_down;
    let region = scroll::margin_scroll_region(screen, viewport);
    let full_viewport = matches!(region, ScrollRegion::Viewport);
    let scrolled = count != 0
        && screen.cursor.row == screen.scroll_bottom
        && (full_viewport || screen::cursor_within_horizontal_margins(screen));
    if scrolled {
        let view = if full_viewport {
            *viewport
        } else {
            screen::screen_viewport(screen, viewport)
        };
        if let ScrollRegion::Rows { bottom, .. } = region {
            screen.grid.clear_scroll_bottom_wrap(&view, bottom);
        }
        scroll::scroll_up(screen, &view, region, count, !screen.is_alternate);
    }
    screen.cursor.col = 0;
    screen::restore_reading_position(screen, viewport, reading_position);
    scrolled
}

/// Translate images whose top row lies within `[abs_top, abs_bottom]` by
/// `delta` rows - the visible effect of a DECSTBM region scroll. Images
/// whose new top falls outside the region are removed, matching xterm's
/// "content scrolled out of the region is gone" behavior.
pub(super) fn shift_in_region(
    images: &mut BTreeMap<u64, PlacedImage>,
    abs_top: usize,
    abs_bottom: usize,
    delta: i64,
) {
    retain_image_roots(images, |img| {
        if img.row < abs_top || img.row > abs_bottom {
            return true;
        }
        let new_row = img.row as i64 + delta;
        if new_row < abs_top as i64 {
            return img.trim_top((abs_top as i64 - new_row) as usize, abs_top);
        }
        if new_row > abs_bottom as i64 {
            return false;
        }
        img.row = new_row as usize;
        true
    });
}

/// Remove image roots whose anchor row lies within `[start, end)`.
pub(super) fn clear_in_range(
    images: &mut BTreeMap<u64, PlacedImage>,
    start: usize,
    end: usize,
) {
    retain_image_roots(images, |img| img.row < start || img.row >= end);
}

pub(super) fn clear_images_for_screen_reset(
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
) {
    retain_image_roots(images, |image| {
        if image.row >= rows.end {
            return true;
        }
        if image.row >= rows.start {
            return false;
        }
        let Some(cell_height) = image.protocol().and_then(PlacementProtocol::cell_height) else {
            return true;
        };
        // Once the reset compacts trailing blank rows, even a fragment
        // clipped to scrollback could become visible again.
        image.rows_from_anchor(cell_height) <= rows.start - image.row
    });
}

/// Remove images whose anchor cell lies inside a cleared cell range.
///
/// Rows are absolute indices in `grid.rows`; columns are half-open terminal
/// cell coordinates. Images are stored as independent placements, but their
/// lifetime follows the cell where the escape sequence placed them. Kitty
/// placements are independent of the text in those cells.
pub(super) fn clear_anchored_cells(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
) {
    if top_row >= bottom_row || left_col >= right_col {
        return;
    }

    clear_anchors_where(images, |row, col| {
        (top_row..bottom_row).contains(&row) && (left_col..right_col).contains(&col)
    });
}

pub(super) fn clip_inline_images_above_viewport(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    cols: usize,
) {
    for image in images.values_mut() {
        if image.row >= top_row || image.col as usize >= cols {
            continue;
        }
        let rows = top_row - image.row;
        let Some(protocol) = image.protocol() else {
            continue;
        };
        let kept = Some(protocol.clip_rows().map_or(rows, |kept| kept.min(rows)));
        match (&mut image.geometry, &mut image.image) {
            (PlacementGeometry::Sixel(geometry), _) => {
                let pixels = rows as u64 * u64::from(geometry.cell_height);
                let height = pixels.saturating_sub(u64::from(image.cell_y_offset));
                image.display_height = u64::from(image.display_height).min(height) as u32;
                // The erased boundary follows the grid even when row pitch
                // changes.
                geometry.clip_rows = kept;
            }
            (PlacementGeometry::Iterm(_), PlacedImageData::Iterm { clip_rows, .. }) => {
                *clip_rows = kept;
            }
            _ => {}
        }
    }
}

/// Remove anchors from consecutive destination rows whose written widths can
/// differ.
pub(super) fn clear_anchored_row_spans(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    left_col: usize,
    widths: &[usize],
) {
    clear_anchors_where(images, |row, col| {
        row.checked_sub(top_row)
            .and_then(|row| widths.get(row))
            .is_some_and(|&width| (left_col..left_col + width).contains(&col))
    });
}

fn clear_anchors_where(
    images: &mut BTreeMap<u64, PlacedImage>,
    mut contains: impl FnMut(usize, usize) -> bool,
) {
    images
        .retain(|_, image| image.is_kitty_placement() || !contains(image.row, image.col as usize));
}

/// Move image roots with the cells copied from `source` to `dest`. Inside
/// the edited rectangle, roots outside the copied range are removed.
pub(super) fn shift_anchored_columns(
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
    columns: Range<usize>,
    source: Range<usize>,
    dest: usize,
) {
    if rows.is_empty() {
        return;
    }

    retain_image_roots(images, |image| {
        let col = image.col as usize;
        if !rows.contains(&image.row) || !columns.contains(&col) {
            return true;
        }
        if !source.contains(&col) {
            return false;
        }
        image.col = (dest + (col - source.start)) as u32;
        true
    });
}

/// Move image anchors up inside a rectangular cell range, matching a
/// rectangular scroll-up operation.
pub(super) fn shift_anchored_cells_up(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
    count: usize,
) {
    if top_row >= bottom_row || left_col >= right_col || count == 0 {
        return;
    }

    let count = count.min(bottom_row - top_row);
    let removed_until = top_row + count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if img.row < removed_until {
            return false;
        }
        img.row -= count;
        true
    });
}

/// Move image anchors down inside a rectangular cell range, matching a
/// rectangular scroll-down operation.
pub(super) fn shift_anchored_cells_down(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
    count: usize,
) {
    if top_row >= bottom_row || left_col >= right_col || count == 0 {
        return;
    }

    let count = count.min(bottom_row - top_row);
    let kept_until = bottom_row - count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if img.row >= kept_until {
            return false;
        }
        img.row += count;
        true
    });
}

#[cfg(test)]
mod tests {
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
