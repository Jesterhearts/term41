use std::collections::BTreeMap;

use image41::kitty::KittyPlacementIndex;

use super::PlacedImage;
use super::PlacementKind;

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
    match &image.kind {
        PlacementKind::KittyShared {
            image_id,
            generation,
            ..
        } => index.image_generation(image_id.get()) == *generation,
        _ => true,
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
                .kind
                .kitty_geometry()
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

pub(crate) fn prune_missing_parents(images: &mut BTreeMap<u64, PlacedImage>) {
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
pub(crate) fn keep_virtual_descendants(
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

pub(crate) fn move_relative_descendants(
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
pub(crate) fn retain_image_roots(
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
