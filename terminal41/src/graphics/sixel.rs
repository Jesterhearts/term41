use utils41::Instant;

use crate::PlacedImage;
use crate::Terminal;
use crate::image::SixelPlan;
use crate::processing::TerminalAccess;
use crate::screen;
use crate::snapshot_dirty;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;

fn sixel_placement(
    terminal: &Terminal,
    size: (u32, u32),
) -> Option<((usize, u32), u32)> {
    let layout = crate::image::image_layout(
        size,
        (None, None),
        false,
        (terminal.cell_width, terminal.cell_height),
        (0, 0),
    )?;
    let row = screen::active_row_index(&terminal.active, &terminal.viewport);
    let col = crate::parser::visible_cursor_column(&terminal.active, &terminal.viewport);
    Some(((row, col), layout.rows))
}

pub(super) fn sixel_plan(
    terminal: &Terminal,
    raster: &image41::sixel::SixelRaster<'_>,
) -> Option<SixelPlan> {
    let (anchor, rows) = sixel_placement(terminal, raster.size())?;
    crate::image::sixel_plan(
        &terminal.active,
        raster,
        terminal.protocol.limits.inline_graphics_decoded_bytes,
        anchor,
        rows as usize,
        terminal.cell_height,
    )
}

pub(crate) fn render_and_place_sixel(
    access: &mut TerminalAccess<'_, '_>,
    raster: image41::sixel::SixelRaster<'_>,
) {
    let Some(mut plan) = sixel_plan(access.terminal(), &raster) else {
        return;
    };
    // Allow one retry for a resize. Repeated changes must not stall PTY
    // processing.
    for _ in 0..2 {
        let terminal = access.terminal();
        let Some(_charge) = terminal.images.render_budget.reserve(
            plan.output_bytes(&raster),
            terminal.protocol.limits.inline_graphics_decoded_bytes,
        ) else {
            return;
        };
        let Some(image) = access.without_lock(|| crate::image::render_sixel(raster.clone(), &plan))
        else {
            return;
        };
        let Some(retry) = try_place_sixel(access.terminal(), &raster, image, plan) else {
            return;
        };
        plan = retry;
    }
}

/// Return a new plan only when the pixels need to be rendered again.
pub(super) fn try_place_sixel(
    terminal: &mut Terminal,
    raster: &image41::sixel::SixelRaster<'_>,
    image: image41::DecodedImage,
    plan: SixelPlan,
) -> Option<SixelPlan> {
    if raster.transparent() {
        // Recheck the budget and base under the same lock as removal.
        let current = sixel_plan(terminal, raster)?;
        if !plan.same_source(&current) {
            return Some(current);
        }
    }
    place_sixel_image(terminal, image, raster.size(), plan);
    None
}

pub(crate) fn place_sixel_image(
    terminal: &mut Terminal,
    image: image41::DecodedImage,
    patch_size: (u32, u32),
    plan: SixelPlan,
) {
    let Some(((row, col), image_rows)) = sixel_placement(terminal, patch_size) else {
        return;
    };
    let dirty_before = snapshot_dirty::snapshot_dirty_baseline(terminal);
    let limit = terminal.protocol.limits.inline_graphics_decoded_bytes;
    let (display_width, display_height) = (image.width, image.height);
    let retained = match plan {
        SixelPlan::Replace => crate::image::retain_inline_replacement(
            &mut terminal.active,
            image,
            limit,
            (row, col),
            image_rows as usize,
            terminal.cell_height,
        ),
        SixelPlan::Overlay | SixelPlan::Composite { .. } => {
            if let SixelPlan::Composite { id, .. } = plan {
                terminal.active.images.remove(&id);
            }
            terminal.active.inline_image_budget.retain(image, limit)
        }
    };
    let Some((image, placement_charge)) = retained else {
        return;
    };

    let id = terminal.images.next_image_id;
    terminal.images.next_image_id += 1;
    terminal.active.images.insert(
        id,
        PlacedImage {
            placement_charge,
            kind: crate::image::PlacementKind::Sixel(
                image,
                crate::image::SixelPlacementGeometry {
                    cell_height: terminal.cell_height,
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

    let scrolled = crate::image::advance_cursor_after_inline_image(
        &mut terminal.active,
        &terminal.viewport,
        image_rows,
    );
    terminal.invalidate_scrolled_selection();
    terminal.invalidate_edited_selection();
    snapshot_dirty::mark_snapshot_dirty_after(
        terminal,
        dirty_before,
        if scrolled {
            SnapshotDirtyScope::All
        } else {
            SnapshotDirtyScope::CursorRows
        },
        SearchDirtyScope::Snapshot,
    );
}
