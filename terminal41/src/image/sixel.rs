use std::sync::Arc;

use image41::DecodedImage;

use super::PlacedImage;
use super::PlacementKind;
use super::budget::inline_placement_fits;
use super::budget::replacement_fits;
use crate::Screen;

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

pub(crate) enum SixelPlan {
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

pub(crate) fn sixel_plan(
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
    let PlacementKind::Sixel(old, geometry) = &placed.kind else {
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
    pub(crate) fn output_bytes(
        &self,
        raster: &image41::sixel::SixelRaster<'_>,
    ) -> usize {
        match self {
            Self::Composite { required, .. } => *required,
            Self::Overlay | Self::Replace => raster.bytes(),
        }
    }

    pub(crate) fn same_source(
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

pub(crate) fn render_sixel(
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
