use std::sync::Arc;

use image41::DecodedImage;
use image41::sixel::SixelRaster;
use palette::Srgb;
use utils41::Instant;
use vtepp::Params;

use super::layout::image_layout;
use crate::PaneCore;
use crate::PlacedImage;
use crate::Screen;
use crate::offload::OffloadJob;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::screen::placement::PlacementKind;
use crate::screen::placement::SixelPlacementGeometry;
use crate::screen::placement::advance_cursor_after_inline_image;
use crate::screen::placement::budget::RenderCharge;
use crate::screen::placement::budget::inline_placement_fits;
use crate::screen::placement::budget::replacement_fits;
use crate::screen::placement::retain_inline_replacement;
use crate::snapshot_dirty::DirtyHint;
use crate::snapshot_dirty::ProtocolBaseline;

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

fn plan_sixel_placement(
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

pub(super) fn render_sixel(
    raster: &image41::sixel::SixelRaster<'_>,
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

fn sixel_placement(
    terminal: &PaneCore,
    size: (u32, u32),
) -> Option<((usize, u32), u32)> {
    let layout = image_layout(
        size,
        (None, None),
        false,
        (terminal.metrics.cell_width, terminal.metrics.cell_height),
        (0, 0),
    )?;
    let row = screen::active_row_index(&terminal.active, &terminal.viewport);
    let col = crate::screen::visible_cursor_column(&terminal.active, &terminal.viewport);
    Some(((row, col), layout.rows))
}

pub(super) fn sixel_plan(
    terminal: &PaneCore,
    raster: &image41::sixel::SixelRaster<'_>,
) -> Option<SixelPlan> {
    let (anchor, rows) = sixel_placement(terminal, raster.size())?;
    plan_sixel_placement(
        &terminal.active,
        raster,
        terminal.protocol.limits.inline_graphics_decoded_bytes,
        anchor,
        rows as usize,
        terminal.metrics.cell_height,
    )
}

pub(crate) struct SixelMeasureOffload {
    params: Params,
    payload: Vec<u8>,
    limit: usize,
    background: Srgb<u8>,
}

pub(crate) struct CompletedSixelMeasureOffload {
    raster: Option<SixelRaster<'static>>,
}

impl SixelMeasureOffload {
    pub(crate) fn new(
        params: Params,
        payload: Vec<u8>,
        limit: usize,
        background: Srgb<u8>,
    ) -> Self {
        Self {
            params,
            payload,
            limit,
            background,
        }
    }

    pub(crate) fn run(self) -> CompletedSixelMeasureOffload {
        let raster = image41::sixel::measure_sixel_owned(
            self.params,
            self.payload,
            self.limit,
            self.background,
        );
        CompletedSixelMeasureOffload { raster }
    }
}

pub(crate) struct SixelRenderOffload {
    raster: SixelRaster<'static>,
    plan: SixelPlan,
    charge: RenderCharge,
    attempt: u8,
}

pub(crate) struct CompletedSixelRenderOffload {
    raster: SixelRaster<'static>,
    plan: SixelPlan,
    image: Option<DecodedImage>,
    charge: RenderCharge,
    attempt: u8,
}

impl SixelRenderOffload {
    pub(crate) fn run(self) -> CompletedSixelRenderOffload {
        let image = render_sixel(&self.raster, &self.plan);
        CompletedSixelRenderOffload {
            raster: self.raster,
            plan: self.plan,
            image,
            charge: self.charge,
            attempt: self.attempt,
        }
    }
}

pub(crate) fn complete_sixel_measure(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedSixelMeasureOffload,
) -> Option<Box<OffloadJob>> {
    let raster = completed.raster?;
    let plan = sixel_plan(access.pane(), &raster)?;
    prepare_sixel_render(access.pane(), raster, plan, 0)
}

pub(crate) fn complete_sixel_render(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedSixelRenderOffload,
) -> Option<Box<OffloadJob>> {
    let CompletedSixelRenderOffload {
        raster,
        plan,
        image,
        charge,
        attempt,
    } = completed;
    let image = image?;
    let (pane, views) = access.parts();
    let baseline = ProtocolBaseline::capture(pane, views, true);
    match try_place_sixel(pane, &raster, image, plan) {
        Ok(hint) => {
            baseline.reconcile(pane, views, hint);
            drop(charge);
            None
        }
        Err(retry_plan) => {
            drop(charge);
            // Allow one retry for a resize so repeated changes cannot stall
            // the parser.
            if attempt == 0 {
                prepare_sixel_render(access.pane(), raster, retry_plan, 1)
            } else {
                None
            }
        }
    }
}

fn prepare_sixel_render(
    pane: &PaneCore,
    raster: SixelRaster<'static>,
    plan: SixelPlan,
    attempt: u8,
) -> Option<Box<OffloadJob>> {
    let charge = pane.images.render_budget.reserve(
        plan.output_bytes(&raster),
        pane.protocol.limits.inline_graphics_decoded_bytes,
    )?;
    Some(Box::new(OffloadJob::SixelRender(SixelRenderOffload {
        raster,
        plan,
        charge,
        attempt,
    })))
}

/// Return a new plan when the pixels need to be rendered again.
pub(super) fn try_place_sixel(
    terminal: &mut PaneCore,
    raster: &image41::sixel::SixelRaster<'_>,
    image: DecodedImage,
    plan: SixelPlan,
) -> Result<DirtyHint, SixelPlan> {
    if raster.transparent() {
        // Recheck the budget and base under the same lock as removal.
        let Some(current) = sixel_plan(terminal, raster) else {
            return Ok(DirtyHint::NONE);
        };
        if !plan.same_source(&current) {
            return Err(current);
        }
    }
    Ok(place_sixel_image(terminal, image, raster.size(), plan))
}

pub(crate) fn place_sixel_image(
    terminal: &mut PaneCore,
    image: DecodedImage,
    patch_size: (u32, u32),
    plan: SixelPlan,
) -> DirtyHint {
    let Some(((row, col), image_rows)) = sixel_placement(terminal, patch_size) else {
        return DirtyHint::NONE;
    };
    let limit = terminal.protocol.limits.inline_graphics_decoded_bytes;
    let (display_width, display_height) = (image.width, image.height);
    let retained = match plan {
        SixelPlan::Replace => retain_inline_replacement(
            &mut terminal.active,
            image,
            limit,
            (row, col),
            image_rows as usize,
            terminal.metrics.cell_height,
        ),
        SixelPlan::Overlay | SixelPlan::Composite { .. } => {
            if let SixelPlan::Composite { id, .. } = plan {
                terminal.active.images.remove(&id);
            }
            terminal.active.inline_image_budget.retain(image, limit)
        }
    };
    let Some((image, placement_charge)) = retained else {
        return DirtyHint::NONE;
    };

    let id = terminal.images.next_image_id;
    terminal.images.next_image_id += 1;
    terminal.active.images.insert(
        id,
        PlacedImage {
            placement_charge,
            kind: PlacementKind::Sixel(
                image,
                SixelPlacementGeometry {
                    cell_height: terminal.metrics.cell_height,
                    clipped_top_px: 0,
                    clip_rows: None,
                },
            ),
            name: None,
            id,
            relative_to: None,
            row,
            col,
            display_width,
            display_height,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            placed_at: Instant::now(),
        },
    );

    let scrolled =
        advance_cursor_after_inline_image(&mut terminal.active, &terminal.viewport, image_rows);
    if scrolled {
        DirtyHint::SCREEN
    } else {
        DirtyHint::CURSOR_ROWS
    }
}
