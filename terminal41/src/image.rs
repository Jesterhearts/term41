use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use image41::DecodedImage;
use image41::kitty::KittyPlacementIndex;

use crate::screen;
use crate::screen::Screen;
use crate::screen::grid;
use crate::screen::grid::Viewport;

pub const KITTY_UNICODE_PLACEHOLDER: char = '\u{10EEEE}';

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

pub(crate) fn image_layout(
    (width, height): (u32, u32),
    bounds: (Option<u32>, Option<u32>),
    preserve_aspect: bool,
    (cell_width, cell_height): (u32, u32),
    (x, y): (u32, u32),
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
    if preserve_aspect {
        let match_width = match available {
            (Some(w), Some(h)) => {
                Some(u64::from(w) * u64::from(height) <= u64::from(h) * u64::from(width))
            }
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        match match_width {
            Some(true) => fitted_height = scaled_dimension(height, fitted_width, width)?,
            Some(false) => fitted_width = scaled_dimension(width, fitted_height, height)?,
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
) -> Option<u32> {
    u32::try_from((u64::from(source) * u64::from(target) / u64::from(other_source)).max(1)).ok()
}

pub(crate) fn kitty_image_layout(
    source: (u32, u32),
    (columns, rows): (u32, u32),
    (cell_width, cell_height): (u32, u32),
    offsets: (u32, u32),
) -> Option<ImageLayout> {
    let width = columns.checked_mul(cell_width)?;
    let height = rows.checked_mul(cell_height)?;
    image_layout(
        source,
        (
            (columns != 0).then_some(width),
            (rows != 0).then_some(height),
        ),
        true,
        (cell_width, cell_height),
        offsets,
    )
}

/// Inline image placed in the terminal grid.
#[derive(Debug, Clone)]
pub struct PlacedImage {
    /// Inline pixels or a reference to shared Kitty frame data.
    pub image: PlacedImageData,
    pub(crate) placement_charge: Option<Arc<PlacementCharge>>,
    pub(crate) kitty_geometry: Option<KittyPlacementGeometry>,
    pub(crate) sixel_geometry: Option<SixelPlacementGeometry>,
    pub(crate) iterm_geometry: Option<ItermPlacementGeometry>,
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
pub(crate) struct SixelPlacementGeometry {
    pub(crate) cell_height: u32,
    pub(crate) clipped_top_px: u32,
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
    pub(crate) fn layout(
        self,
        cell_size: (u32, u32),
    ) -> Option<ImageLayout> {
        kitty_image_layout(self.source_size, self.cell_span, cell_size, self.offsets)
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
    pub(crate) fn uses_cell_units(self) -> bool {
        use image41::iterm::Dimension;

        matches!(self.width, Dimension::Cells(_)) || matches!(self.height, Dimension::Cells(_))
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
        let layout = fit(width.map(|w| w.min(available)))?;
        if layout.width <= available {
            Some(layout)
        } else {
            fit(Some(available))
        }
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

        let rows = match self.height {
            Dimension::Cells(rows) => Some(rows),
            Dimension::Auto
                if self.preserve_aspect && matches!(self.width, Dimension::Cells(_)) =>
            {
                None
            }
            _ => return None,
        };
        Some(ItermCellFit {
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

#[derive(Debug, Clone, Copy)]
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
    let anchor = walk_parent_anchors(images, relative, replacing, |parent| {
        kitty_placement_is_current(parent, index)
    })?;
    if let PlacementAnchor::Virtual(parent, ..) = anchor
        && index
            .virtual_placement(parent.image_id, parent.placement_id)
            .is_none_or(|placement| VirtualParent::from(placement) != parent)
    {
        return Err("ENOPARENT");
    }
    Ok(anchor)
}

pub(crate) fn kitty_placement_is_current(
    image: &PlacedImage,
    index: &KittyPlacementIndex,
) -> bool {
    match image.image {
        PlacedImageData::Kitty { generation, .. } => image
            .kitty_image_id
            .is_some_and(|id| index.image_generation(id) == generation),
        PlacedImageData::Inline(_) | PlacedImageData::Iterm { .. } => true,
    }
}

const MAX_RELATIVE_PLACEMENT_DEPTH: usize = 16;
pub(crate) const MAX_VIRTUAL_DESCENDANTS_PER_SCREEN: usize = 256;

fn walk_parent_anchors(
    images: &BTreeMap<u64, PlacedImage>,
    relative: RelativePlacement,
    replacing: Option<u64>,
    valid_parent: impl Fn(&PlacedImage) -> bool,
) -> Result<PlacementAnchor, &'static str> {
    let mut next_parent = relative.parent;
    let mut row_offset = i64::from(relative.row_offset);
    let mut col_offset = i64::from(relative.col_offset);
    for _ in 0..MAX_RELATIVE_PLACEMENT_DEPTH {
        let parent_id = match next_parent {
            PlacementParent::Physical(id) => id,
            PlacementParent::Virtual(parent) => {
                return Ok(PlacementAnchor::Virtual(parent, row_offset, col_offset));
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
                .kitty_geometry
                .map_or(0, |geometry| geometry.clipped_rows);
            return Ok(PlacementAnchor::Grid(
                parent.row as i64 - i64::from(clipped_rows) + row_offset,
                i64::from(parent.col) + col_offset,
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
                Ok(PlacementAnchor::Virtual(..))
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
        .filter_map(|image| {
            let physical_parent = |image: &PlacedImage| match image.relative_to?.parent {
                PlacementParent::Physical(id) => Some(id),
                PlacementParent::Virtual(_) => None,
            };
            let first_parent = physical_parent(image)?;
            std::iter::successors(Some(first_parent), |id| physical_parent(source.get(id)?))
                .take(MAX_RELATIVE_PLACEMENT_DEPTH)
                .any(|id| id == parent)
                .then_some(image.id)
        })
        .collect();
    for id in descendants {
        if let Some(image) = source.remove(&id) {
            destination.insert(id, image);
        }
    }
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
    match image.relative_to {
        Some(relative) => match resolve_placement_anchor(images, index, relative, None).ok()? {
            PlacementAnchor::Grid(row, col) => Some((row, col)),
            PlacementAnchor::Virtual(parent, row_offset, col_offset) => {
                let &(row, col) = virtual_anchors()?.get(&parent)?;
                Some((row - rendered_base as i64 + row_offset, col + col_offset))
            }
        },
        None => Some((image.row as i64, i64::from(image.col))),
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
    fn rebase_after_front_trim(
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
        if let Some(mut geometry) = self.kitty_geometry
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
        let cell_height = if let Some(geometry) = &mut self.kitty_geometry {
            geometry.clipped_rows = geometry.clipped_rows.saturating_add(rows);
            geometry.cell_size.1
        } else if let PlacedImageData::Iterm {
            cell_height,
            clip_rows,
            ..
        } = &mut self.image
        {
            if let Some(kept) = clip_rows {
                *kept = kept.saturating_sub(rows as usize);
                if *kept == 0 {
                    return false;
                }
            }
            *cell_height
        } else if let Some(geometry) = self.sixel_geometry {
            geometry.cell_height
        } else {
            return false;
        };
        let pixels = rows.saturating_mul(cell_height);
        let clipped = pixels.saturating_sub(self.cell_y_offset);
        self.cell_y_offset = self.cell_y_offset.saturating_sub(pixels);
        self.display_height = self.display_height.saturating_sub(clipped);
        if let Some(geometry) = &mut self.kitty_geometry {
            geometry.clipped_pixels = geometry.clipped_pixels.saturating_add(clipped);
        } else if let Some(geometry) = &mut self.sixel_geometry {
            geometry.clipped_top_px = geometry.clipped_top_px.saturating_add(clipped);
        } else if let PlacedImageData::Iterm { clipped_top_px, .. } = &mut self.image {
            *clipped_top_px = clipped_top_px.saturating_add(clipped);
            if let Some(geometry) = &mut self.iterm_geometry {
                geometry.trimmed_rows = geometry.trimmed_rows.saturating_add(rows);
                if clipped != 0 {
                    geometry.crop = Some((
                        *clipped_top_px,
                        self.display_height.saturating_add(*clipped_top_px),
                    ));
                }
            }
        }
        self.row = new_row;
        self.display_height != 0
    }

    pub(crate) fn update_cell_size(
        &mut self,
        cell_size: (u32, u32),
    ) {
        if let Some(geometry) = &mut self.sixel_geometry {
            geometry.cell_height = cell_size.1;
        }
        if let PlacedImageData::Iterm {
            image,
            cell_height,
            clipped_top_px,
            ..
        } = &mut self.image
        {
            *cell_height = cell_size.1;
            if let Some(geometry) = self.iterm_geometry {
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
        }
        if let Some(geometry) = &mut self.kitty_geometry {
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
            let pixels_above_anchor = geometry.clipped_rows.saturating_mul(cell_size.1);
            geometry.clipped_pixels = pixels_above_anchor.saturating_sub(layout.y);
            self.display_height = layout.height.saturating_sub(geometry.clipped_pixels);
            self.cell_x_offset = layout.x;
            self.cell_y_offset = layout.y.saturating_sub(pixels_above_anchor);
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
        self.kitty_geometry = Some(geometry);
    }

    pub(crate) fn clipped_top_px(&self) -> u32 {
        match self.image {
            PlacedImageData::Iterm { clipped_top_px, .. } => clipped_top_px,
            _ => self
                .kitty_geometry
                .map_or(0, |geometry| geometry.clipped_pixels),
        }
    }

    pub(crate) fn kitty_rect(
        &self,
        cell_width: u32,
        row_pitch: f32,
    ) -> Option<(f32, f32, f32, f32)> {
        let geometry = self.kitty_geometry?;
        geometry
            .render_fit()?
            .kitty_rect(geometry.source_size, (cell_width as f32, row_pitch))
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
        let rows = (u64::from(self.cell_y_offset) + u64::from(self.display_height))
            .div_ceil(u64::from(cell_height))
            .max(1) as usize;
        rows.min(self.iterm_clip_rows().unwrap_or(usize::MAX))
    }

    pub(crate) fn iterm_clip_rows(&self) -> Option<usize> {
        match self.image {
            PlacedImageData::Iterm { clip_rows, .. } => clip_rows,
            _ => None,
        }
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
    kitty_placements: AtomicUsize,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct InlineImageBudget(Arc<InlineImageUsage>);

impl InlineImageBudget {
    pub(crate) fn retain(
        &self,
        image: DecodedImage,
        limit: usize,
    ) -> Option<PlacedImageData> {
        self.retain_pixels(image, limit)
            .map(PlacedImageData::Inline)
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

    pub(crate) fn reserve_kitty_placement(
        &self,
        limit: usize,
    ) -> Option<Arc<PlacementCharge>> {
        self.0
            .kitty_placements
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < 4096).then_some(count + 1)
            })
            .ok()?;
        if self.reserve_bytes(PlacementCharge::BYTES, limit).is_none() {
            self.0.kitty_placements.fetch_sub(1, Ordering::Relaxed);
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
        self.0.0.kitty_placements.fetch_sub(1, Ordering::Relaxed);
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
    /// Only draw the portion of this image inside this Unicode placeholder
    /// cell, given as (screen row, screen column).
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
        } = self
        else {
            return None;
        };
        let (source_width, source_height) =
            (source_width.max(1) as f32, source_height.max(1) as f32);
        let box_width =
            (columns != 0).then_some((columns as f32 * cell_width - x_offset as f32).max(0.0));
        let box_height =
            (rows != 0).then_some((rows as f32 * row_pitch - y_offset as f32).max(0.0));
        let scale = match (box_width, box_height) {
            (Some(w), Some(h)) => (w / source_width).min(h / source_height),
            (Some(w), None) => w / source_width,
            (None, Some(h)) => h / source_height,
            (None, None) => 1.0,
        };
        let (mut width, mut height) = (source_width * scale, source_height * scale);
        let mut y = y_offset as f32 + (box_height.unwrap_or(height) - height) * 0.5;
        if trimmed_rows != 0 {
            let trimmed_px = trimmed_rows as f32 * row_pitch;
            let remaining = if rows == 0 {
                f32::INFINITY
            } else {
                rows.saturating_sub(trimmed_rows) as f32 * row_pitch
            };
            if crop >= 1.0 || remaining <= 0.0 || height <= 0.0 {
                return Some((0.0, 0.0, 0.0, 0.0));
            }
            let fitted_height = height.min((f64::from(remaining) / (1.0 - crop)) as f32);
            width *= fitted_height / height;
            height = fitted_height;
            y = if crop > 0.0 {
                -(crop * f64::from(height)) as f32
            } else {
                (y - trimmed_px).clamp(0.0, (remaining - height).max(0.0))
            };
        }
        Some((
            x_offset as f32 + (box_width.unwrap_or(width) - width) * 0.5,
            y,
            width,
            height,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ItermCellFit {
    pub width: Option<u32>,
    pub available_width: u32,
    pub rows: Option<u32>,
    pub nominal_cell_height: u32,
    pub preserve_aspect: bool,
    pub trimmed_rows: u32,
    pub crop: Option<(u32, u32)>,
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
) -> Option<PlacedImageData> {
    retain_inline_replacement_pixels(screen, image, limit, anchor, rows, cell_height)
        .map(PlacedImageData::Inline)
}

pub(super) fn retain_sixel_patch(
    screen: &mut Screen,
    mut patch: DecodedImage,
    limit: usize,
    (row, col): (usize, u32),
) -> Option<(PlacedImageData, (u32, u32))> {
    let size = (patch.width, patch.height);
    let budget = &screen.inline_image_budget;
    let previous = screen.images.values().rev().find(|placed| {
        placed.row == row
            && placed.col == col
            && placed.relative_to.is_none()
            && placed.z_index == 0
            && placed.cell_x_offset == 0
            && placed.cell_y_offset == 0
    });
    let composite = previous.and_then(|placed| {
        let PlacedImageData::Inline(old) = &placed.image else {
            return None;
        };
        let geometry = placed.sixel_geometry?;
        let [old_frame] = &*old.image.frames else {
            return None;
        };
        let [patch_frame] = &*patch.frames else {
            return None;
        };
        let (old_width, old_height) = (old.image.width, placed.display_height);
        let bytes = |width, height| {
            usize::try_from(u64::from(width) * u64::from(height))
                .ok()?
                .checked_mul(4)
        };
        if geometry.clipped_top_px.saturating_add(old_height) > old.image.height
            || old_frame.pixels.len() != bytes(old_width, old.image.height)?
            || patch_frame.pixels.len() != bytes(patch.width, patch.height)?
        {
            return None;
        }
        let (width, height) = (old_width.max(patch.width), old_height.max(patch.height));
        let required = bytes(width, height)?;
        let used = budget.0.bytes.load(Ordering::Relaxed);
        let reclaimable = if Arc::strong_count(old) == 1 {
            old.bytes
        } else {
            0
        };
        if used.saturating_sub(reclaimable).saturating_add(required) > limit {
            return None;
        }
        let old_stride = bytes(old_width, 1)?;
        let old_start = bytes(old_width, geometry.clipped_top_px)?;
        let old_end = bytes(old_width, geometry.clipped_top_px + old_height)?;
        let old_pixels = &old_frame.pixels[old_start..old_end];
        if (width, height) == size {
            let patch_stride = bytes(width, 1)?;
            for (dest, source) in Arc::make_mut(&mut patch.frames)[0]
                .pixels
                .chunks_exact_mut(patch_stride)
                .zip(old_pixels.chunks_exact(old_stride))
            {
                for (dest, source) in dest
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
            Some((placed.id, size, None))
        } else {
            let stride = bytes(width, 1)?;
            let mut pixels = vec![0; required];
            for (dest, source) in pixels
                .chunks_exact_mut(stride)
                .zip(old_pixels.chunks_exact(old_stride))
            {
                dest[..old_stride].copy_from_slice(source);
            }
            for (dest, source) in pixels
                .chunks_exact_mut(stride)
                .zip(patch_frame.pixels.chunks_exact(bytes(patch.width, 1)?))
            {
                for (dest, source) in dest
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<4>().0)
                {
                    if source[3] != 0 {
                        *dest = *source;
                    }
                }
            }
            Some((
                placed.id,
                (width, height),
                Some(DecodedImage::single_frame(width, height, pixels)),
            ))
        }
    });
    if let Some((id, size, composed)) = composite {
        screen.images.remove(&id);
        return Some((budget.retain(composed.unwrap_or(patch), limit)?, size));
    }
    Some((budget.retain(patch, limit)?, size))
}

pub(super) fn retain_iterm_replacement(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    anchor: (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<PlacedImageData> {
    let image = retain_inline_replacement_pixels(screen, image, limit, anchor, rows, cell_height)?;
    Some(PlacedImageData::Iterm {
        image,
        cell_height,
        clipped_top_px: 0,
        clip_rows: None,
    })
}

fn retain_inline_replacement_pixels(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    (row, col): (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<Arc<InlineImage>> {
    let budget = &screen.inline_image_budget;
    let bytes = decoded_bytes(&image)?;
    let used = budget.0.bytes.load(Ordering::Relaxed);
    if used.saturating_add(bytes) > limit {
        let reclaimable: usize = screen
            .images
            .values()
            .filter_map(|placed| {
                if !placed.is_kitty
                    && overlaps(placed, row, rows, col, cell_height)
                    && let PlacedImageData::Inline(image) | PlacedImageData::Iterm { image, .. } =
                        &placed.image
                    && Arc::strong_count(image) == 1
                {
                    Some(image.bytes)
                } else {
                    None
                }
            })
            .sum();
        if used.saturating_sub(reclaimable).saturating_add(bytes) > limit {
            return None;
        }
    }
    remove_overlapping(&mut screen.images, row, rows, col, cell_height);
    budget.retain_pixels(image, limit)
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
        for (&id, placement) in &screen.images {
            if placement.is_kitty
                && let PlacedImageData::Inline(inline) = &placement.image
                && Arc::strong_count(inline) == 1
            {
                evict.push(id);
                let metadata_bytes = placement
                    .placement_charge
                    .as_ref()
                    .filter(|charge| Arc::strong_count(charge) == 1)
                    .map_or(0, |_| PlacementCharge::BYTES);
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
    let charge = budget.reserve_kitty_placement(limit)?;
    Some((budget.retain(image, limit)?, charge))
}

fn remove_overlapping(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    height_rows: usize,
    col: u32,
    cell_height: u32,
) {
    images.retain(|_, img| img.is_kitty || !overlaps(img, top_row, height_rows, col, cell_height));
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
pub(crate) fn advance_cursor_after_inline_image(
    screen: &mut Screen,
    viewport: &Viewport,
    rows: u32,
) {
    if viewport.rows == 0 {
        screen.cursor.col = 0;
        return;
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
    let scroll = rows - move_down;
    if scroll != 0 && screen.cursor.row == screen.scroll_bottom {
        let horizontal_margins =
            screen.left_margin != 0 || screen.right_margin < viewport.cols.saturating_sub(1);
        if !horizontal_margins && screen.scroll_top == 0 && screen.scroll_bottom == bottom {
            screen::scroll_full_viewport_up(screen, viewport, scroll);
        } else if screen::cursor_within_horizontal_margins(screen) {
            let view = screen::screen_viewport(screen, viewport);
            if horizontal_margins {
                grid::scroll_up_in_rect(
                    &mut screen.grid,
                    &view,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    screen.left_margin,
                    screen.right_margin,
                    scroll,
                );
            } else {
                let preserve_top_origin_scrollback =
                    !screen.is_alternate && !screen::page_memory_active(screen);
                grid::scroll_up_in_region_with_scrollback_policy(
                    &mut screen.grid,
                    &view,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    scroll,
                    preserve_top_origin_scrollback,
                );
            }
        }
    }
    screen.cursor.col = 0;
    screen::restore_reading_position(screen, viewport, reading_position);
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

/// Remove any image whose top row lies within `[start, end)`. Used by ED 2
/// and alt-screen clear to drop images that sit on cleared cells.
pub(super) fn clear_in_range(
    images: &mut BTreeMap<u64, PlacedImage>,
    start: usize,
    end: usize,
) {
    retain_image_roots(images, |img| img.row < start || img.row >= end);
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
        if let Some(geometry) = image.sixel_geometry {
            let pixels = rows as u64 * u64::from(geometry.cell_height);
            let height = pixels.saturating_sub(u64::from(image.cell_y_offset));
            image.display_height = u64::from(image.display_height).min(height) as u32;
        } else if let PlacedImageData::Iterm { clip_rows, .. } = &mut image.image {
            *clip_rows = Some(clip_rows.map_or(rows, |kept| kept.min(rows)));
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
    images.retain(|_, image| image.is_kitty || !contains(image.row, image.col as usize));
}

/// Move image anchors left inside a rectangular cell range, matching a cell
/// copy-left operation. Anchors shifted out of the rectangle are removed.
pub(super) fn shift_anchored_cells_left(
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

    let count = count.min(right_col - left_col);
    let removed_until = left_col + count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if col < removed_until {
            return false;
        }
        img.col = (col - count) as u32;
        true
    });
}

/// Move image anchors right inside a rectangular cell range, matching a cell
/// copy-right operation. Anchors shifted out of the rectangle are removed.
pub(super) fn shift_anchored_cells_right(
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

    let count = count.min(right_col - left_col);
    let kept_until = right_col - count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if col >= kept_until {
            return false;
        }
        img.col = (col + count) as u32;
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

/// Register physical roots with the same cell mapping as the cursor.
pub(super) fn track_image_positions(
    images: &BTreeMap<u64, PlacedImage>,
    positions: &mut Vec<crate::screen::grid::ReflowPosition>,
) -> Vec<u64> {
    images
        .values()
        .filter(|img| img.relative_to.is_none())
        .map(|img| {
            positions.push(crate::screen::grid::ReflowPosition {
                row: img.row,
                col: img.col as usize,
            });
            img.id
        })
        .collect()
}

pub(super) fn restore_image_positions(
    grid: &crate::screen::grid::Grid,
    ids: Vec<u64>,
    positions: &[crate::screen::grid::ReflowPosition],
    popped: usize,
    images: &mut BTreeMap<u64, PlacedImage>,
) {
    for (id, position) in ids.into_iter().zip(positions) {
        let row = position.row.saturating_sub(popped);
        let retained = if let Some(line) = grid.rows.get(row) {
            let image = images.get_mut(&id).expect("tracked image");
            image.row = position.row;
            image.col = (position.col as u32).min(line.len().saturating_sub(1));
            image.rebase_after_front_trim(popped)
        } else {
            false
        };
        if !retained {
            images.remove(&id);
        }
    }
    prune_missing_parents(images);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn physical_images_follow_their_text_cells_when_rewrapped() {
        for archive in [false, true] {
            let mut term = TestTerm::new(8, 6, 50, 16, 8);
            if archive {
                term.process(b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07");
            }
            term.process(b"abcdefgh");
            let left = place_image(&mut term, 0, 1, 16);
            let right = place_image(&mut term, 0, 5, 16);
            if archive {
                term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07");
            }
            for (width, right_anchor) in [(4, (1, 1)), (8, (0, 5))] {
                term.resize(width, 6);
                let images = if archive {
                    &term.active.scrollback_blocks[0].images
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
        term.inner.protocol.limits.inline_graphics_decoded_bytes = 4;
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
        term.inner.protocol.limits.inline_graphics_decoded_bytes = 8;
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

    fn place_image(
        term: &mut TestTerm,
        row: usize,
        col: u32,
        height_px: u32,
    ) -> u64 {
        let id = term.images.next_image_id;
        term.images.next_image_id += 1;
        let image = term
            .active
            .inline_image_budget
            .retain(DecodedImage::single_frame(1, height_px, vec![]), usize::MAX)
            .unwrap();
        term.active.images.insert(
            id,
            PlacedImage {
                image,
                placement_charge: None,
                kitty_geometry: None,
                sixel_geometry: None,
                iterm_geometry: None,
                name: None,
                id,
                kitty_image_id: None,
                is_kitty: false,
                kitty_placement_id: None,
                relative_to: None,
                row,
                col,
                display_width: 1,
                display_height: height_px,
                cell_x_offset: 0,
                cell_y_offset: 0,
                z_index: 0,
                placed_at: Instant::now(),
            },
        );
        id
    }

    #[test]
    fn sixel_redraw_at_same_position_replaces_previous() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let id_a = place_image(&mut term, 5, 0, 32);

        remove_overlapping(&mut term.active.images, 5, 2, 0, 16);

        assert!(!term.active.images.contains_key(&id_a));
    }

    #[test]
    fn sixel_different_columns_coexist() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let id_a = place_image(&mut term, 5, 0, 32);
        let id_b = place_image(&mut term, 5, 10, 32);

        remove_overlapping(&mut term.active.images, 5, 2, 0, 16);

        assert!(!term.active.images.contains_key(&id_a));
        assert!(term.active.images.contains_key(&id_b));
    }

    #[test]
    fn scroll_region_shifts_images_up() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[1;8r");
        let id = place_image(&mut term, 5, 0, 16);
        term.process(b"\x1b[H");
        term.process(b"\x1b[2M");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.row, 3, "image should shift up by 2 rows");
    }

    #[test]
    fn scroll_region_drops_image_pushed_out_of_top() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        term.process(b"\x1b[1;8r");
        let id = place_image(&mut term, 2, 0, 16);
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
        let id = place_image(&mut term, 8, 0, 16);
        term.process(b"\x1b[2H");
        term.process(b"\x1b[2M");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.row, 8, "image outside region is unaffected");
    }

    #[test]
    fn ed_2_removes_visible_images() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 3, 0, 16);
        term.process(b"\x1b[2J");

        assert!(
            !term.active.images.contains_key(&id),
            "ED 2 should drop images on the visible area"
        );
    }

    #[test]
    fn el_removes_image_when_anchor_cell_is_cleared() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[6;4H\x1b[K");

        assert!(
            !term.active.images.contains_key(&id),
            "EL should drop an image whose anchor cell is erased"
        );
    }

    #[test]
    fn printing_removes_image_when_anchor_cell_is_overwritten() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[6;4Ha");

        assert!(
            !term.active.images.contains_key(&id),
            "printing over an image anchor cell should drop the image"
        );
    }

    #[test]
    fn insert_chars_moves_image_anchor_right() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 3, 16);

        term.process(b"\x1b[6;4H\x1b[2@");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 5);
    }

    #[test]
    fn delete_chars_moves_image_anchor_left() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 5, 16);

        term.process(b"\x1b[6;4H\x1b[2P");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 3);
    }

    #[test]
    fn insert_chars_drops_image_anchor_pushed_past_right_edge() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 9, 16);

        term.process(b"\x1b[6;9H\x1b[2@");

        assert!(
            !term.active.images.contains_key(&id),
            "ICH should drop anchors shifted past the row edge"
        );
    }

    #[test]
    fn insert_columns_moves_image_anchor_right() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 3, 16);

        term.process(b"\x1b[6;4H\x1b[2'}");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 5);
    }

    #[test]
    fn delete_columns_moves_image_anchor_left() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 5, 16);

        term.process(b"\x1b[6;4H\x1b[2'~");

        let img = term.active.images.get(&id).expect("image retained");
        assert_eq!(img.col, 3);
    }

    #[test]
    fn el_keeps_image_when_only_covered_cells_are_cleared() {
        let mut term = TestTerm::new(10, 10, 0, 16, 8);
        let id = place_image(&mut term, 5, 3, 32);

        term.process(b"\x1b[7;1H\x1b[2K");

        assert!(
            term.active.images.contains_key(&id),
            "clearing cells covered by image pixels should not drop the anchor"
        );
    }
}
