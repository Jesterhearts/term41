use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use image41::DecodedImage;

use super::PlacedImage;
use super::PlacementKind;
use crate::Screen;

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
#[derive(Debug, Default, Clone)]
pub(crate) struct RenderBudget(Arc<AtomicUsize>);

impl RenderBudget {
    #[cfg(test)]
    pub(crate) fn used(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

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
    ) -> Option<(Arc<InlineImage>, Arc<PlacementCharge>)> {
        let charge = self.reserve_placement(limit)?;
        Some((self.retain_pixels(image, limit)?, charge))
    }

    fn retain_pixels(
        &self,
        image: DecodedImage,
        limit: usize,
    ) -> Option<Arc<InlineImage>> {
        let bytes = image.byte_len()?;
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

/// An inline image charged to the session until its last placement is dropped.
#[derive(Debug)]
pub(crate) struct InlineImage {
    pub(crate) image: DecodedImage,
    bytes: usize,
    budget: InlineImageBudget,
}

impl Drop for InlineImage {
    fn drop(&mut self) {
        self.budget.0.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

pub(crate) fn retain_inline_replacement(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
    (row, col): (usize, u32),
    rows: usize,
    cell_height: u32,
) -> Option<(Arc<InlineImage>, Arc<PlacementCharge>)> {
    let bytes = image.byte_len()?;
    if !replacement_fits(screen, bytes, limit, (row, col), rows, cell_height) {
        return None;
    }
    remove_overlapping(&mut screen.images, row, rows, col, cell_height);
    let budget = &screen.inline_image_budget;
    let charge = budget.reserve_placement(limit)?;
    Some((budget.retain_pixels(image, limit)?, charge))
}

pub(crate) fn replacement_fits(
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

pub(crate) fn inline_placement_fits(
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
        if let Some(image) = placed.kind.inline_pixels()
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

pub(crate) fn retain_inline_kitty(
    screen: &mut Screen,
    image: DecodedImage,
    limit: usize,
) -> Option<(Arc<InlineImage>, Arc<PlacementCharge>)> {
    let budget = &screen.inline_image_budget;
    let bytes = image.byte_len()?.checked_add(PlacementCharge::BYTES)?;
    if bytes > limit {
        return None;
    }
    let used = budget.0.bytes.load(Ordering::Relaxed);
    let mut reclaim = used.saturating_sub(limit - bytes);
    if reclaim != 0 {
        let mut evict = Vec::new();
        // Terminal-local placement IDs increase in insertion order.
        for (&id, placement) in screen.images.iter() {
            if let PlacementKind::KittyInline(inline, _) = &placement.kind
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

/// Replace overlapping images in the same column so tiled images can coexist.
pub(super) fn remove_overlapping(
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
