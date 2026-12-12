#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use crate::ColorPalette;
use crate::PlacedImage;
use crate::Row;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::Viewport;
use crate::VisibleImage;
use crate::feature;
use crate::image::KITTY_UNICODE_PLACEHOLDER;
use crate::image::PlacementParent;
use crate::image::VirtualAnchors;
use crate::image::VirtualParent;
use crate::metadata::TerminalMetadata;
use crate::prompt;
use crate::resize_screen;
use crate::screen;
use crate::selection;

pub(crate) fn total_rows(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    viewport.rows + screen::status_line_rows(screen)
}

pub(crate) fn status_line_visible(screen: &Screen) -> bool {
    screen::status_line_visible(screen)
}

pub(crate) fn status_line_row(screen: &Screen) -> Option<&Row> {
    if !screen::status_line_visible(screen) {
        return None;
    }
    screen.status_line.as_ref().map(|status| &status.row)
}

pub(crate) fn status_line_input_caret_col(screen: &Screen) -> Option<u32> {
    (screen.active_display == screen::ActiveDisplay::Status && screen::status_line_visible(screen))
        .then_some(screen.status_line.as_ref()?.cursor.col)
}

pub(crate) fn set_default_status_display(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    palette: &ColorPalette,
    default_status_display: &mut StatusDisplayKind,
    status_display: StatusDisplayKind,
) {
    *default_status_display = status_display;
    let total_rows = total_rows(active, viewport);
    let cols = viewport.cols;
    viewport.rows =
        feature::apply_status_display_mode(active, total_rows, cols, status_display, palette);
    feature::apply_status_display_mode(stash, total_rows, cols, status_display, palette);
}

pub(crate) fn scroll_viewport_up(
    screen: &mut Screen,
    viewport: &Viewport,
    lines: u32,
) -> u32 {
    if screen::page_memory_active(screen) {
        return 0;
    }
    let max = screen::rendered_scrollback_len(screen, viewport);
    let delta = lines.min(max.saturating_sub(screen.offset));
    screen.offset += delta;
    delta
}

pub(crate) fn scroll_to_prev_prompt(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
) {
    scroll_to_prev_prompt_matching(screen, viewport, document, |_| true);
}

pub(crate) fn scroll_to_prev_failed_command(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
) {
    scroll_to_prev_prompt_matching(screen, viewport, document, |block| {
        block.state == prompt::CommandBlockState::Failed
    });
}

pub(crate) fn scroll_to_prev_command(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
) {
    scroll_to_prev_prompt_matching(screen, viewport, document, |_| true);
}

pub(crate) fn scroll_to_prev_successful_command(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
) {
    scroll_to_prev_prompt_matching(screen, viewport, document, |block| {
        block.state == prompt::CommandBlockState::Succeeded
    });
}

fn scroll_to_prev_prompt_matching(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
    keep: impl Fn(&prompt::CommandBlockView) -> bool,
) {
    let top = document_viewport_top(screen, viewport);
    if let Some(block) = prompt::previous_command_block_matching(document, top, keep) {
        scroll_document_row_to_viewport_top(screen, viewport, block.prompt.rendered_row);
    }
}

pub(crate) fn scroll_to_next_prompt(
    screen: &mut Screen,
    viewport: &Viewport,
    document: &prompt::CommandBlockDocument,
) {
    let top = document_viewport_top(screen, viewport);
    if let Some(block) = prompt::next_command_block_after(document, top) {
        scroll_document_row_to_viewport_top(screen, viewport, block.prompt.rendered_row);
    }
}

/// Local row currently drawn at the top of the viewport.
fn local_viewport_top(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    let rendered_len = screen::rendered_rows_len_for_viewport(screen, viewport);
    let max_top = rendered_len.saturating_sub(viewport.rows as usize);
    max_top.saturating_sub(screen.offset as usize)
}

/// Document row currently drawn at the top of the viewport.
///
/// Command blocks are addressed by document row, so comparing them against a
/// local row silently stops matching anything as soon as the screen has evicted
/// a block or recycled an active-grid row.
pub(crate) fn document_viewport_top(
    screen: &Screen,
    viewport: &Viewport,
) -> u64 {
    let local_top = local_viewport_top(screen, viewport);
    screen::document_row_for_local_row(screen, viewport, local_top)
        .unwrap_or(screen.rendered_row_base)
}

pub(crate) fn scroll_document_row_to_viewport_top(
    screen: &mut Screen,
    viewport: &Viewport,
    target: u64,
) {
    if screen::page_memory_active(screen) {
        return;
    }
    let Some(local_target) = screen::local_row_for_document_row(screen, viewport, target) else {
        return;
    };
    let rendered_len = screen::rendered_rows_len_for_viewport(screen, viewport);
    let max_top = rendered_len.saturating_sub(viewport.rows as usize);
    let top = local_target.min(max_top);
    let offset = max_top.saturating_sub(top) as u32;
    let max_offset = screen::rendered_scrollback_len(screen, viewport);
    screen.offset = offset.min(max_offset);
}

pub(crate) fn scroll_viewport_down(
    screen: &mut Screen,
    lines: u32,
) -> u32 {
    if screen::page_memory_active(screen) {
        return 0;
    }
    let delta = lines.min(screen.offset);
    screen.offset -= delta;
    delta
}

pub(crate) fn reset_viewport(screen: &mut Screen) {
    if screen::page_memory_active(screen) {
        return;
    }
    screen.offset = 0;
}

/// A prompt row governing the row currently at the top of the view.
///
/// The renderer pins this row in place so the prompt a command belongs to
/// stays readable while its output scrolls underneath.
pub(crate) struct StickyPrompt<'a> {
    /// The prompt row itself.
    pub(crate) row: &'a Row,
    /// Its row number in the rendered document.
    pub(crate) rendered_row: u64,
    /// Its absolute active-grid row, or `None` for a completed block.
    pub(crate) active_absolute_row: Option<u64>,
}

/// Rendered-document row currently shown at the top of the view.
///
/// `viewport_rows` is passed separately because the renderer works from a
/// published snapshot, whose row count can briefly differ from the live
/// viewport's during a resize.
pub(crate) fn rendered_view_top(
    screen: &Screen,
    viewport: &Viewport,
    viewport_rows: u32,
) -> u32 {
    let rendered_len = screen::rendered_rows_len_for_viewport(screen, viewport) as u32;
    let visible_rows = rendered_len.min(viewport_rows).max(1);
    let max_top = rendered_len.saturating_sub(visible_rows);
    max_top.saturating_sub(screen.offset)
}

/// Find the closest prompt row at or above the top of the view.
///
/// Walks the rendered document in the same order it renders: each completed
/// command block followed by its separator row, then the active block.
pub(crate) fn sticky_prompt_above_view<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    viewport_rows: u32,
) -> Option<StickyPrompt<'a>> {
    if viewport_rows <= 1 {
        return None;
    }
    let mut idx = rendered_view_top(screen, viewport, viewport_rows);
    let mut block_start = screen.rendered_row_base;

    for block in &screen.scrollback_blocks {
        let block_rows = screen::command_block_rendered_rows_len(block) as u32;
        if idx < block_rows {
            return last_prompt_before(&block.grid.rows, idx, block_start, None);
        }
        idx -= block_rows;

        // The separator row after a completed block belongs to no block, so
        // landing on it means the block's own last row is the top content row.
        let completed_block_start = block_start;
        block_start += u64::from(block_rows);
        if idx == 0 {
            return last_prompt_before(&block.grid.rows, block_rows, completed_block_start, None);
        }
        idx -= 1;
        block_start += 1;
    }

    let active_rows = screen::active_block_rendered_rows_len_for_viewport(screen, viewport) as u32;
    if idx >= active_rows {
        return None;
    }
    let active_start = block_start + screen.grid.total_popped as u64;
    last_prompt_before(
        &screen.grid.rows,
        idx,
        active_start,
        Some(screen.grid.total_popped as u64),
    )
}

fn last_prompt_before<'a>(
    rows: &'a VecDeque<Row>,
    local_top: u32,
    block_start: u64,
    active_grid_base: Option<u64>,
) -> Option<StickyPrompt<'a>> {
    let prompt_local = rows
        .iter()
        .take(local_top as usize)
        .rposition(|row| row.prompt_start)?;
    let rendered_row = block_start + prompt_local as u64;
    Some(StickyPrompt {
        row: &rows[prompt_local],
        rendered_row,
        active_absolute_row: active_grid_base.map(|base| base + prompt_local as u64),
    })
}

pub(crate) fn visible_images(
    screen: &Screen,
    viewport: &Viewport,
    cell_size: (u32, u32),
    row_pitch: f32,
    kitty_images: &image41::kitty::KittyImageStore,
    palette: &ColorPalette,
    now: Instant,
) -> impl Iterator<Item = VisibleImage> {
    let view = selection::active_viewport(screen, viewport);
    let (viewport_top, viewport_bottom) = image_viewport_bounds(screen, view);
    let virtual_anchors = virtual_placement_anchors(screen, view.cols, kitty_images, palette);

    let mut visible = visible_physical_images(
        screen,
        cell_size,
        row_pitch,
        viewport_top,
        viewport_bottom,
        kitty_images,
        &virtual_anchors,
        now,
    );
    append_unicode_placeholder_images(
        &mut visible,
        screen,
        view,
        cell_size.1,
        cell_size.0,
        kitty_images,
        now,
    );
    visible.sort_by_key(visible_image_draw_order);
    visible.into_iter()
}

pub(crate) fn referenced_kitty_image_ids(
    screen: &Screen,
    kitty_images: &image41::kitty::KittyImageStore,
    palette: &ColorPalette,
) -> HashSet<u32> {
    let mut referenced = HashSet::new();
    for block in &screen.scrollback_blocks {
        for img in block.images.values() {
            if let Some(image_id) = img.kitty_image_id {
                referenced.insert(image_id);
            }
        }
    }
    for img in screen.images.values() {
        if let Some(image_id) = img.kitty_image_id {
            referenced.insert(image_id);
        }
        if let Some(relative) = img.relative_to
            && let PlacementParent::Virtual(parent) = relative.parent
        {
            referenced.insert(parent.image_id);
        }
    }
    append_placeholder_references(&mut referenced, screen, kitty_images, palette);
    referenced
}

fn visible_image_draw_order(img: &VisibleImage) -> (i32, i32, i32, u32, u64) {
    // Protocol z-index still chooses the image layer; page position decides
    // overlap order inside that layer so lower/rightward anchors draw last.
    (
        img.z_index,
        img.screen_row,
        img.screen_col,
        img.kitty_image_id.unwrap_or(u32::MAX),
        img.placement_order,
    )
}

fn visible_physical_images(
    screen: &Screen,
    cell_size: (u32, u32),
    row_pitch: f32,
    viewport_top: usize,
    viewport_bottom: usize,
    kitty_images: &image41::kitty::KittyImageStore,
    virtual_anchors: &VirtualAnchors,
    now: Instant,
) -> Vec<VisibleImage> {
    let mut visible = Vec::new();
    if !command_blocks_rendered_for_images(screen) {
        append_visible_physical_images(
            &mut visible,
            &screen.images,
            &screen.grid.rows,
            0,
            None,
            cell_size,
            row_pitch,
            viewport_top,
            viewport_bottom,
            kitty_images,
            virtual_anchors,
            now,
        );
        return visible;
    }

    let mut rendered_base = 0usize;
    for block in &screen.scrollback_blocks {
        let block_bottom = rendered_base + screen::command_block_rendered_rows_len(block);
        append_visible_physical_images(
            &mut visible,
            &block.images,
            &block.grid.rows,
            rendered_base,
            Some(block_bottom),
            cell_size,
            row_pitch,
            viewport_top,
            viewport_bottom,
            kitty_images,
            virtual_anchors,
            now,
        );
        rendered_base = block_bottom + 1;
    }
    append_visible_physical_images(
        &mut visible,
        &screen.images,
        &screen.grid.rows,
        rendered_base,
        None,
        cell_size,
        row_pitch,
        viewport_top,
        viewport_bottom,
        kitty_images,
        virtual_anchors,
        now,
    );
    visible
}

#[allow(clippy::too_many_arguments)]
fn append_visible_physical_images(
    visible: &mut Vec<VisibleImage>,
    images: &BTreeMap<u64, PlacedImage>,
    rows: &std::collections::VecDeque<crate::Row>,
    rendered_base: usize,
    block_bottom: Option<usize>,
    cell_size: (u32, u32),
    row_pitch: f32,
    viewport_top: usize,
    viewport_bottom: usize,
    kitty_images: &image41::kitty::KittyImageStore,
    virtual_anchors: &VirtualAnchors,
    now: Instant,
) {
    for img in images.values() {
        if img.display_width == 0 || img.display_height == 0 {
            continue;
        }
        let Some((row, col)) = crate::image::positioned_anchor(
            img,
            images,
            kitty_images,
            virtual_anchors,
            rendered_base,
        ) else {
            continue;
        };
        let rendered_row = rendered_base as i64 + row;
        let clip_bottom = block_bottom.filter(|_| img.relative_to.is_none());
        if rendered_row >= viewport_bottom as i64
            || clip_bottom
                .is_some_and(|bottom| bottom as i64 <= rendered_row.max(viewport_top as i64))
        {
            continue;
        }
        let screen_row = rendered_row - viewport_top as i64;
        let cell_fit = img
            .iterm_geometry
            .and_then(|geometry| geometry.render_fit(cell_size))
            .map(crate::ImageCellFit::Iterm)
            .or_else(|| img.kitty_geometry?.render_fit());
        let reaches_viewport = if let Some(
            fit @ crate::ImageCellFit::Kitty {
                trimmed_rows: 1.., ..
            },
        ) = cell_fit
        {
            kitty_image_reaches_viewport(
                fit,
                img.kitty_geometry.unwrap().source_size,
                screen_row,
                cell_size.0,
                row_pitch,
            )
        } else {
            screen_row + img.rows_from_anchor(cell_size.1) as i64 > 0
                || image_reaches_viewport_at_reduced_pitch(img, screen_row, cell_size, row_pitch)
        };
        if !reaches_viewport {
            continue;
        }
        let scale = usize::try_from(row)
            .ok()
            .and_then(|row| rows.get(row))
            .map_or(1, |row| row.line_attr.text_layout().0.columns_per_cell());
        let col = col.saturating_mul(i64::from(scale));
        let (image, source_rect, id, kitty_pixel_revision, frame_index, next_frame_in) =
            match &img.image {
                crate::PlacedImageData::Inline(image)
                | crate::PlacedImageData::Iterm { image, .. } => {
                    let image = &image.image;
                    let elapsed = now.saturating_duration_since(img.placed_at);
                    let (frame_index, next_frame_in) = image.frame_timing(elapsed);
                    (
                        image.clone(),
                        (img.sixel_cell_height.is_some() && img.display_height < image.height)
                            .then(|| {
                                [
                                    0,
                                    image.height - img.display_height,
                                    image.width,
                                    img.display_height,
                                ]
                            }),
                        img.id,
                        None,
                        frame_index,
                        next_frame_in,
                    )
                }
                crate::PlacedImageData::Kitty {
                    generation,
                    source_rect,
                } => {
                    let Some(image_id) = img.kitty_image_id else {
                        continue;
                    };
                    if kitty_images.image_generation(image_id) != *generation {
                        continue;
                    }
                    let Some(presentation) = kitty_images.presentation(image_id, now) else {
                        continue;
                    };
                    let id = physical_visible_image_id(image_id, presentation.revision, img.id);
                    (
                        presentation.image.clone(),
                        Some(*source_rect),
                        id,
                        Some(presentation.revision),
                        0,
                        presentation.next_frame_in,
                    )
                }
            };
        visible.push(VisibleImage {
            image,
            source_rect,
            name: img.name.clone(),
            id,
            placement_order: img.id,
            kitty_image_id: img.kitty_image_id,
            kitty_pixel_revision,
            screen_row: screen_row as i32,
            screen_col: col.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            clip_cell: None,
            clip_bottom_row: clip_bottom.map(|row| (row - viewport_top) as u32),
            cell_fit,
            cell_x_offset: img.cell_x_offset,
            cell_y_offset: img.cell_y_offset,
            clipped_top_px: img.clipped_top_px(),
            display_width: img.display_width,
            display_height: img.display_height,
            frame_index,
            next_frame_in,
            z_index: img.z_index,
        });
    }
}

fn image_reaches_viewport_at_reduced_pitch(
    img: &PlacedImage,
    screen_row: i64,
    (cell_width, cell_height): (u32, u32),
    row_pitch: f32,
) -> bool {
    if !(row_pitch > 0.0 && row_pitch < cell_height as f32)
        || img
            .iterm_geometry
            .is_some_and(|geometry| geometry.render_fit((cell_width, cell_height)).is_some())
    {
        return false;
    }
    if let Some(geometry) = img.kitty_geometry
        && let Some(fit) = geometry.render_fit()
    {
        return kitty_image_reaches_viewport(
            fit,
            geometry.source_size,
            screen_row,
            cell_width,
            row_pitch,
        );
    }
    let bottom = img.cell_y_offset as f32 + img.display_height as f32;
    screen_row as f32 * row_pitch + bottom > 0.0
}

fn kitty_image_reaches_viewport(
    fit: crate::ImageCellFit,
    source_size: (u32, u32),
    screen_row: i64,
    cell_width: u32,
    row_pitch: f32,
) -> bool {
    if let crate::ImageCellFit::Kitty {
        rows,
        trimmed_rows: trimmed_rows @ 1..,
        ..
    } = fit
        && rows != 0
        && screen_row + i64::from(rows.saturating_sub(trimmed_rows)) <= 0
    {
        return false;
    }
    let (_, y, w, h) = fit
        .kitty_rect(source_size, (cell_width as f32, row_pitch))
        .unwrap();
    w > 0.0 && h > 0.0 && screen_row as f32 * row_pitch + (y + h) > 0.0
}

fn image_viewport_bounds(
    screen: &Screen,
    viewport: Viewport,
) -> (usize, usize) {
    if !command_blocks_rendered_for_images(screen) {
        let top = viewport.top_index(screen.grid.rows.len());
        return (top, top + viewport.rows as usize);
    }

    let rendered_len = screen::rendered_rows_len_for_viewport(screen, &viewport);
    let visible_rows = rendered_len.min(viewport.rows as usize).max(1);
    let max_top = rendered_len.saturating_sub(visible_rows);
    let top = max_top.saturating_sub(screen.offset as usize);
    (top, top + visible_rows)
}

fn append_placeholder_references(
    referenced: &mut HashSet<u32>,
    screen: &Screen,
    kitty_images: &image41::kitty::KittyImageStore,
    palette: &ColorPalette,
) {
    if !kitty_images.has_virtual_placements() {
        return;
    }
    let mut scan = PlaceholderScan::new(screen, kitty_images, palette);
    let rows = screen
        .scrollback_blocks
        .iter()
        .flat_map(|block| block.grid.rows.iter())
        .chain(screen.grid.rows.iter());
    for row in rows {
        if !row.may_have_kitty_placeholder {
            continue;
        }
        let mut cached = row.kitty_placeholders.lock();
        let summary = scan.row_summary(row, &mut cached, None);
        referenced.extend(summary.references.iter().copied());
    }
}

fn append_unicode_placeholder_images(
    visible: &mut Vec<VisibleImage>,
    screen: &Screen,
    viewport: Viewport,
    cell_height: u32,
    cell_width: u32,
    kitty_images: &image41::kitty::KittyImageStore,
    now: Instant,
) {
    let (viewport_top, viewport_bottom) = image_viewport_bounds(screen, viewport);
    let mut placements = HashMap::new();
    let mut append_rows = |base: usize, rows: &VecDeque<Row>| {
        let start = viewport_top.saturating_sub(base);
        let end = viewport_bottom.saturating_sub(base).min(rows.len());
        if start >= end {
            return;
        }
        append_unicode_placeholder_images_from_rows(
            visible,
            &mut placements,
            rows.iter()
                .enumerate()
                .skip(start)
                .take(end - start)
                .map(|(row, row_cells)| (base + row, row_cells)),
            viewport_top,
            viewport.cols,
            cell_height,
            cell_width,
            kitty_images,
            now,
        );
    };

    let mut rendered_base = 0usize;
    if command_blocks_rendered_for_images(screen) {
        for block in &screen.scrollback_blocks {
            append_rows(rendered_base, &block.grid.rows);
            rendered_base += screen::command_block_rendered_rows_len(block) + 1;
        }
    }
    append_rows(rendered_base, &screen.grid.rows);
}

fn command_blocks_rendered_for_images(screen: &Screen) -> bool {
    !screen.scrollback_blocks.is_empty() && !screen::page_memory_active(screen)
}

pub(super) fn image_active_rendered_base(screen: &Screen) -> usize {
    if !command_blocks_rendered_for_images(screen) {
        return 0;
    }
    screen
        .scrollback_blocks
        .iter()
        .map(|block| screen::command_block_rendered_rows_len(block) + 1)
        .sum()
}

pub(super) fn virtual_placement_anchors(
    screen: &Screen,
    cols: u32,
    store: &image41::kitty::KittyImageStore,
    palette: &ColorPalette,
) -> VirtualAnchors {
    if !store.has_virtual_placements() {
        return VirtualAnchors::new();
    }
    let wanted: HashSet<_> = screen
        .images
        .values()
        .filter_map(|image| match image.relative_to?.parent {
            PlacementParent::Virtual(parent) => Some(parent),
            PlacementParent::Physical(_) => None,
        })
        .collect();
    if wanted.is_empty() {
        return VirtualAnchors::new();
    }

    // A placeholder outside the viewport can still anchor a visible child.
    let mut scan = PlaceholderScan::new(screen, store, palette);
    let (base, mut anchors) = if command_blocks_rendered_for_images(screen) {
        completed_block_anchors(screen, cols, &mut scan, &wanted)
    } else {
        (0, VirtualAnchors::new())
    };
    scan.collect_anchors(&mut anchors, cols, base, &screen.grid.rows, Some(&wanted));
    anchors
}

#[derive(Debug)]
pub(crate) struct ArchivedKittyAnchors {
    revision: u64,
    cols: u32,
    palette: Arc<ColorPalette>,
    rendered_rows: usize,
    anchors: VirtualAnchors,
}

fn completed_block_anchors(
    screen: &Screen,
    cols: u32,
    scan: &mut PlaceholderScan<'_>,
    wanted: &HashSet<VirtualParent>,
) -> (usize, VirtualAnchors) {
    let revision = scan.store.virtual_placement_revision();
    let mut cached = screen.archived_kitty_anchors.lock();
    if cached.as_ref().is_none_or(|cached| {
        cached.revision != revision
            || cached.cols != cols
            || !Arc::ptr_eq(&cached.palette, &scan.palette)
    }) {
        // Completed grids change only on archival, eviction, resize or palette
        // remapping. Cache one origin per virtual placement, not per cell.
        let mut anchors = VirtualAnchors::new();
        let mut rendered_rows = 0;
        for block in &screen.scrollback_blocks {
            scan.collect_anchors(&mut anchors, cols, rendered_rows, &block.grid.rows, None);
            rendered_rows += screen::command_block_rendered_rows_len(block) + 1;
        }
        *cached = Some(ArchivedKittyAnchors {
            revision,
            cols,
            palette: scan.palette.clone(),
            rendered_rows,
            anchors,
        });
    }
    let cached = cached.as_ref().unwrap();
    let anchors = wanted
        .iter()
        .filter_map(|parent| cached.anchors.get(parent).map(|&anchor| (*parent, anchor)))
        .collect();
    (cached.rendered_rows, anchors)
}

/// One entry per resolved placement or referenced image in a row. Origins
/// are relative to the row, so whole-row scrolling can reuse this summary.
#[derive(Debug)]
pub(crate) struct KittyPlaceholderSummary {
    revision: u64,
    cols: u32,
    palette: Arc<ColorPalette>,
    anchors: VirtualAnchors,
    references: HashSet<u32>,
}

struct PlaceholderScan<'a> {
    palette: Arc<ColorPalette>,
    store: &'a image41::kitty::KittyImageStore,
    resolved: PlaceholderLookup<'a>,
}

impl<'a> PlaceholderScan<'a> {
    fn new(
        screen: &Screen,
        store: &'a image41::kitty::KittyImageStore,
        palette: &'a ColorPalette,
    ) -> Self {
        let mut cached = screen.kitty_placeholder_palette.lock();
        if cached.as_deref() != Some(palette) {
            *cached = Some(Arc::new(palette.clone()));
        }
        Self {
            palette: cached.as_ref().unwrap().clone(),
            store,
            resolved: PlaceholderLookup::default(),
        }
    }

    fn row_summary<'cache>(
        &mut self,
        row: &Row,
        cached: &'cache mut Option<Box<KittyPlaceholderSummary>>,
        cols: Option<u32>,
    ) -> &'cache KittyPlaceholderSummary {
        let revision = self.store.virtual_placement_revision();
        if cached.as_ref().is_none_or(|summary| {
            summary.revision != revision
                || !Arc::ptr_eq(&summary.palette, &self.palette)
                || cols.is_some_and(|cols| cols != summary.cols)
        }) {
            let cols = cols
                .or(cached.as_ref().map(|summary| summary.cols))
                .unwrap_or(row.len());
            let mut anchors = VirtualAnchors::new();
            let mut references = HashSet::new();
            let mut previous = None;
            let mut last_reference = None;
            let mut last_anchor = None;
            for col in 0..row.cells.len() {
                let Some(cell) = decode_placeholder_cell(row, col, previous.as_ref()) else {
                    previous = None;
                    continue;
                };
                previous = Some(cell);
                let Some(placement) = self.resolved.get(self.store, &cell) else {
                    continue;
                };
                // Retained cells can protect image data even when they are
                // clipped or their coordinates are outside the placement.
                if last_reference.replace(placement.image_id) != Some(placement.image_id) {
                    references.insert(placement.image_id);
                }
                if col >= cols as usize || !placeholder_in_placement(&cell, placement) {
                    continue;
                }
                let parent = VirtualParent::from(placement);
                let top = -i64::from(cell.row);
                let left = col as i64 - i64::from(cell.col);
                let candidate = (parent, top, left);
                if last_anchor.replace(candidate) != Some(candidate) {
                    merge_anchor(&mut anchors, parent, top, left);
                }
            }
            *cached = Some(Box::new(KittyPlaceholderSummary {
                revision,
                cols,
                palette: self.palette.clone(),
                anchors,
                references,
            }));
        }
        cached.as_deref().unwrap()
    }

    fn collect_anchors(
        &mut self,
        anchors: &mut VirtualAnchors,
        cols: u32,
        base: usize,
        rows: &VecDeque<Row>,
        wanted: Option<&HashSet<VirtualParent>>,
    ) {
        for (index, row) in rows.iter().enumerate() {
            if !row.may_have_kitty_placeholder {
                continue;
            }
            let mut cached = row.kitty_placeholders.lock();
            let summary = self.row_summary(row, &mut cached, Some(cols));
            for (&parent, &(top, left)) in &summary.anchors {
                if wanted.is_none_or(|wanted| wanted.contains(&parent)) {
                    merge_anchor(anchors, parent, (base + index) as i64 + top, left);
                }
            }
        }
    }
}

fn merge_anchor(
    anchors: &mut VirtualAnchors,
    parent: VirtualParent,
    top: i64,
    left: i64,
) {
    anchors
        .entry(parent)
        .and_modify(|anchor| {
            anchor.0 = anchor.0.min(top);
            anchor.1 = anchor.1.min(left);
        })
        .or_insert((top, left));
}

#[allow(clippy::too_many_arguments)]
fn append_unicode_placeholder_images_from_rows<'a>(
    visible: &mut Vec<VisibleImage>,
    placements: &mut HashMap<(u32, u32), Option<VirtualImage>>,
    rows: impl Iterator<Item = (usize, &'a Row)>,
    viewport_top: usize,
    viewport_cols: u32,
    cell_height: u32,
    cell_width: u32,
    kitty_images: &image41::kitty::KittyImageStore,
    now: Instant,
) {
    let mut resolved = PlaceholderLookup::default();
    for (row_index, row) in rows {
        if !row.may_have_kitty_placeholder {
            continue;
        }
        visit_resolved_placeholders(
            row,
            viewport_cols,
            kitty_images,
            &mut resolved,
            |col, cell, placement| {
                let image_id = placement.image_id;
                let entry = placements
                    .entry((image_id, placement.placement_id))
                    .or_insert_with(|| {
                        virtual_image(
                            kitty_images,
                            image_id,
                            placement,
                            (cell_width, cell_height),
                            now,
                        )
                    });
                let Some(image) = entry else {
                    return;
                };
                let screen_row = (row_index - viewport_top) as i32;
                visible.push(VisibleImage {
                    image: image.source.clone(),
                    source_rect: Some(image.source_rect),
                    name: None,
                    id: image.id,
                    placement_order: placement.identity,
                    kitty_image_id: Some(image_id),
                    kitty_pixel_revision: Some(image.pixel_revision),
                    screen_row: screen_row - cell.row as i32,
                    screen_col: col as i32 - cell.col as i32,
                    clip_cell: Some((screen_row as u32, col as u32)),
                    clip_bottom_row: None,
                    cell_fit: Some(crate::ImageCellFit::Kitty {
                        columns: placement.columns,
                        rows: placement.rows,
                        x_offset: placement.cell_x_offset,
                        y_offset: placement.cell_y_offset,
                        trimmed_rows: 0,
                        crop: 0.0,
                    }),
                    cell_x_offset: image.layout.x,
                    cell_y_offset: image.layout.y,
                    clipped_top_px: 0,
                    display_width: image.layout.width,
                    display_height: image.layout.height,
                    frame_index: 0,
                    next_frame_in: image.next_frame_in,
                    z_index: placement.z_index,
                });
            },
        );
    }
}

fn visit_resolved_placeholders<'a>(
    row: &Row,
    cols: u32,
    store: &'a image41::kitty::KittyImageStore,
    resolved: &mut PlaceholderLookup<'a>,
    mut visit: impl FnMut(usize, &PlaceholderCell, &image41::kitty::KittyVirtualPlacement),
) {
    let mut previous = None;
    for col in 0..row.cells.len().min(cols as usize) {
        let Some(cell) = decode_placeholder_cell(row, col, previous.as_ref()) else {
            previous = None;
            continue;
        };
        if let Some(placement) = resolved.get(store, &cell)
            && placeholder_in_placement(&cell, placement)
        {
            visit(col, &cell, placement);
        }
        previous = Some(cell);
    }
}

fn placeholder_in_placement(
    cell: &PlaceholderCell,
    placement: &image41::kitty::KittyVirtualPlacement,
) -> bool {
    (placement.columns == 0 || cell.col < placement.columns)
        && (placement.rows == 0 || cell.row < placement.rows)
}

type PlaceholderIdentity = (u32, Option<u32>, u32);

type ResolvedPlaceholder<'a> = Option<&'a image41::kitty::KittyVirtualPlacement>;

#[derive(Default)]
struct PlaceholderLookup<'a> {
    last: Option<(PlaceholderIdentity, ResolvedPlaceholder<'a>)>,
    by_identity: HashMap<PlaceholderIdentity, ResolvedPlaceholder<'a>>,
}

impl<'a> PlaceholderLookup<'a> {
    fn get(
        &mut self,
        store: &'a image41::kitty::KittyImageStore,
        cell: &PlaceholderCell,
    ) -> ResolvedPlaceholder<'a> {
        let identity = (cell.image_id_low, cell.placement_id, cell.image_id_msb);
        if let Some((previous, placement)) = self.last
            && previous == identity
        {
            return placement;
        }
        let placement = self.by_identity.get(&identity).copied().unwrap_or_else(|| {
            let image_id = cell.image_id_low | (cell.image_id_msb << 24);
            let placement = store
                .virtual_placement(image_id, cell.placement_id.unwrap_or(0))
                .filter(|_| store.get(image_id).is_some());
            if self.by_identity.len() < 4096 {
                self.by_identity.insert(identity, placement);
            }
            placement
        });
        self.last = Some((identity, placement));
        placement
    }
}

#[derive(Debug, Clone, Copy)]
struct PlaceholderCell {
    row: u32,
    col: u32,
    image_id_msb: u32,
    image_id_low: u32,
    placement_id: Option<u32>,
}

fn placeholder_color_id(
    source: crate::ColorSource,
    color: palette::Srgb<u8>,
) -> u32 {
    match source {
        crate::ColorSource::Indexed(index) => u32::from(index),
        _ => rgb_id(color),
    }
}

fn decode_placeholder_cell(
    row: &Row,
    col: usize,
    previous: Option<&PlaceholderCell>,
) -> Option<PlaceholderCell> {
    let cell = row.cells.get(col)?;
    let mut chars = cell.chars();
    if chars.next() != Some(KITTY_UNICODE_PLACEHOLDER) {
        return None;
    }

    let mut marks = [None; 3];
    for (idx, ch) in chars.filter_map(kitty_diacritic_value).take(3).enumerate() {
        marks[idx] = Some(ch);
    }
    if marks[2].is_some_and(|msb| msb > u32::from(u8::MAX)) {
        return None;
    }

    let image_id_low = placeholder_color_id(row.fg_index[col], row.fg[col]);
    let placement_id =
        row.underline_color[col].map(|color| placeholder_color_id(row.underline_index[col], color));
    let same_style = previous
        .is_some_and(|prev| prev.image_id_low == image_id_low && prev.placement_id == placement_id);
    let mut decoded = PlaceholderCell {
        row: marks[0].unwrap_or(0),
        col: marks[1].unwrap_or(0),
        image_id_msb: marks[2].unwrap_or(0),
        image_id_low,
        placement_id,
    };

    if let Some(prev) = previous.filter(|_| same_style) {
        match (marks[0], marks[1], marks[2]) {
            (None, None, None) => {
                decoded.row = prev.row;
                decoded.col = prev.col + 1;
                decoded.image_id_msb = prev.image_id_msb;
            }
            (Some(row), None, None) if row == prev.row => {
                decoded.col = prev.col + 1;
                decoded.image_id_msb = prev.image_id_msb;
            }
            (Some(row), Some(col), None) if row == prev.row && col == prev.col + 1 => {
                decoded.image_id_msb = prev.image_id_msb;
            }
            _ => {}
        }
    }

    Some(decoded)
}

fn rgb_id(color: palette::Srgb<u8>) -> u32 {
    (u32::from(color.red) << 16) | (u32::from(color.green) << 8) | u32::from(color.blue)
}

struct VirtualImage {
    source: image41::DecodedImage,
    source_rect: [u32; 4],
    id: u64,
    pixel_revision: u64,
    layout: crate::image::ImageLayout,
    next_frame_in: Option<std::time::Duration>,
}

fn virtual_image(
    kitty_images: &image41::kitty::KittyImageStore,
    image_id: u32,
    placement: &image41::kitty::KittyVirtualPlacement,
    cell_size: (u32, u32),
    now: Instant,
) -> Option<VirtualImage> {
    let presentation = kitty_images.presentation(image_id, now)?;
    let source_rect = [
        placement.src_x,
        placement.src_y,
        placement.src_w,
        placement.src_h,
    ];
    let image = presentation.image;
    let [_, _, width, height] = image41::kitty::source_rect(image, source_rect);
    let layout = crate::image::kitty_image_layout(
        (width, height),
        (placement.columns, placement.rows),
        cell_size,
        (placement.cell_x_offset, placement.cell_y_offset),
    )?;
    Some(VirtualImage {
        source: image.clone(),
        source_rect,
        id: virtual_visible_image_id(
            image_id,
            presentation.revision,
            placement.generation,
            placement.placement_id,
        ),
        layout,
        pixel_revision: presentation.revision,
        next_frame_in: presentation.next_frame_in,
    })
}

fn virtual_visible_image_id(
    image_id: u32,
    image_generation: u64,
    placement_generation: u64,
    placement_id: u32,
) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for value in [
        image_id as u64,
        image_generation,
        placement_generation,
        placement_id as u64,
    ] {
        hash ^= value;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash | (1_u64 << 63)
}

fn physical_visible_image_id(
    image_id: u32,
    revision: u64,
    placement_id: u64,
) -> u64 {
    // Physical and virtual placement counters can have the same value. Keep
    // their cache keys in separate namespaces even when their crops differ.
    let hash = virtual_visible_image_id(image_id, revision, placement_id, 0);
    (hash & ((1_u64 << 62) - 1)) | (1_u64 << 62)
}

fn kitty_diacritic_value(ch: char) -> Option<u32> {
    KITTY_DIACRITICS
        .binary_search(&ch)
        .ok()
        .map(|idx| idx as u32)
}

// The rowcolumn-diacritics.txt table in the Kitty graphics protocol.
const KITTY_DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

pub(crate) fn resize(
    active: &mut Screen,
    stash: &mut Screen,
    viewport: &mut Viewport,
    cols: u32,
    rows: u32,
    metadata: &mut TerminalMetadata,
    on_alt_screen: bool,
) {
    let old_cols = viewport.cols;
    let old_active_rows = viewport.rows;
    let old_total_rows = old_active_rows + screen::status_line_rows(active);
    let old_stash_rows = old_total_rows.saturating_sub(screen::status_line_rows(stash));
    let new_active_rows = screen::fit_status_line(active, rows);
    let new_stash_rows = screen::fit_status_line(stash, rows);

    let (active_metadata, stash_metadata) = if on_alt_screen {
        (None, Some(metadata))
    } else {
        (Some(metadata), None)
    };
    resize_screen(
        active,
        old_cols,
        old_active_rows,
        cols,
        new_active_rows,
        active_metadata,
    );
    if screen::page_memory_active(active)
        && let Some(page_rows) = screen::page_rows(active)
    {
        screen::resize_page_memory(
            active,
            &Viewport {
                rows: new_active_rows,
                cols,
                top: 0,
            },
            page_rows,
        );
    }

    resize_screen(
        stash,
        old_cols,
        old_stash_rows,
        cols,
        new_stash_rows,
        stash_metadata,
    );
    if screen::page_memory_active(stash)
        && let Some(page_rows) = screen::page_rows(stash)
    {
        screen::resize_page_memory(
            stash,
            &Viewport {
                rows: new_stash_rows,
                cols,
                top: 0,
            },
            page_rows,
        );
    }

    viewport.cols = cols;
    viewport.rows = new_active_rows;

    // Reflowing to a narrower window turns one stored row into several, so the
    // retained blocks can land over budget even though no new output arrived.
    screen::trim_scrollback_blocks(active, viewport);
    screen::trim_scrollback_blocks(
        stash,
        &Viewport {
            rows: new_stash_rows,
            cols,
            top: 0,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    fn emit_prompt(
        term: &mut TestTerm,
        label: &str,
        output_lines: u32,
        exit: i32,
    ) {
        term.process(b"\x1b]133;A\x1b\\");
        term.process(label.as_bytes());
        term.process(b"\x1b]133;B\x1b\\");
        term.process(b"\n\x1b]133;C\x1b\\");
        for i in 0..output_lines {
            term.process(format!("out{i}\n").as_bytes());
        }
        term.process(format!("\x1b]133;D;{exit}\x1b\\").as_bytes());
    }

    fn previous_prompt_row(
        term: &TestTerm,
        keep: impl Fn(&prompt::CommandBlockView) -> bool,
    ) -> u64 {
        let top = document_viewport_top(&term.inner.active, &term.inner.viewport);
        let document =
            prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);
        prompt::previous_command_block_matching(&document, top, keep)
            .map(|block| block.prompt.rendered_row)
            .expect("matching previous prompt")
    }

    fn assert_top_is(
        term: &TestTerm,
        row: u64,
    ) {
        assert_eq!(
            document_viewport_top(&term.inner.active, &term.inner.viewport),
            row
        );
    }

    fn visible_image(
        id: u64,
        screen_row: i32,
        screen_col: u32,
        z_index: i32,
    ) -> VisibleImage {
        VisibleImage {
            image: image41::DecodedImage::single_frame(1, 1, vec![0, 0, 0, 255]),
            name: None,
            source_rect: None,
            id,
            placement_order: id,
            kitty_image_id: None,
            kitty_pixel_revision: None,
            screen_row,
            screen_col: screen_col as i32,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width: 1,
            display_height: 1,
            frame_index: 0,
            next_frame_in: None,
            z_index,
        }
    }

    fn placed_test_image(
        term: &mut TestTerm,
        row: usize,
    ) -> u64 {
        let id = term.images.next_image_id;
        term.images.next_image_id += 1;
        let image = term
            .active
            .inline_image_budget
            .retain(
                image41::DecodedImage::single_frame(1, 16, vec![0, 0, 0, 255]),
                usize::MAX,
            )
            .unwrap();
        term.active.images.insert(
            id,
            PlacedImage {
                image,
                placement_charge: None,
                kitty_geometry: None,
                sixel_cell_height: None,
                iterm_geometry: None,
                name: None,
                id,
                kitty_image_id: None,
                is_kitty: false,
                kitty_placement_id: None,
                relative_to: None,
                row,
                col: 0,
                display_width: 1,
                display_height: 16,
                cell_x_offset: 0,
                cell_y_offset: 0,
                z_index: 0,
                placed_at: Instant::now(),
            },
        );
        id
    }

    fn term_visible_images(term: &TestTerm) -> Vec<VisibleImage> {
        crate::view::visible_images(
            &term.inner.active,
            &term.inner.viewport,
            term.inner.cell_height(),
            term.inner.cell_width(),
            &term.inner.images.kitty_images,
            &term.inner.palette,
            Instant::now(),
        )
        .collect()
    }

    #[test]
    fn sixel_cursor_advance_allocates_rows_before_scroll_calculation() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"old");
        term.process(b"\x1b]133;A\x07new");
        term.process(b"\x1b[3;1H");

        term.inner
            .place_sixel_image(image41::DecodedImage::single_frame(1, 32, vec![255; 128]));

        let images = term_visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].screen_row, 1,
            "two-row sixel placed on row 3 should scroll up and leave the cursor row visible"
        );
    }

    #[test]
    fn completed_sixel_output_does_not_overlap_the_next_prompt() {
        for (preset, bands, height) in [(7, 1, 6), (2, 1, 30), (0, 4, 48), (7, 11, 66), (0, 8, 96)]
        {
            let mut term = TestTerm::new(40, 4, 100, 16, 8);
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07cat image.six\r\n\x1b]133;C\x07");
            let bands = "~-".repeat(bands - 1);
            term.process(format!("\x1bP{preset}q{bands}~\x1b\\").as_bytes());

            term.process(b"\x1b]133;D;0\x07\r\x1b]133;A\x07$ next\x1b]133;B\x07");

            let images = term_visible_images(&term);
            assert_eq!(images.len(), 1, "height {height}");
            let image = &images[0];
            assert_eq!(image.display_height, height);
            let image_bottom = image.screen_row * 16 + image.display_height as i32;
            let prompt_top =
                crate::view::cursor_viewport_row(&term.active, &term.viewport, term.on_alt_screen)
                    as i32
                    * 16;
            assert!(
                image_bottom <= prompt_top,
                "height {height}: image ends at pixel {image_bottom}, prompt starts at \
                 {prompt_top}"
            );
        }
    }

    #[test]
    fn visible_images_draw_in_row_major_order_within_z_index() {
        let mut images = [
            visible_image(1, 2, 10, 0),
            visible_image(2, 3, 0, 0),
            visible_image(3, 2, 5, 0),
            visible_image(4, 1, 20, 0),
        ];

        images.sort_by_key(visible_image_draw_order);

        let ids: Vec<u64> = images.iter().map(|image| image.id).collect();
        assert_eq!(ids, vec![4, 3, 1, 2]);
    }

    #[test]
    fn visible_images_keep_protocol_z_index_primary() {
        let mut images = [visible_image(1, 10, 0, 0), visible_image(2, 0, 0, 1)];

        images.sort_by_key(visible_image_draw_order);

        let ids: Vec<u64> = images.iter().map(|image| image.id).collect();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn physical_images_move_into_completed_command_blocks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);

        term.process(b"old");
        let image_id = placed_test_image(&mut term, 0);
        term.process(b"\x1b]133;A\x07new");

        assert!(!term.active.images.contains_key(&image_id));
        assert!(
            term.active.scrollback_blocks[0]
                .images
                .contains_key(&image_id)
        );

        term.process(b"\r\none\r\ntwo\r\nthree");
        assert!(
            term_visible_images(&term)
                .iter()
                .all(|image| image.id != image_id),
            "completed block image should scroll out with its block"
        );

        let viewport = term.inner.viewport;
        crate::view::scroll_viewport_up(&mut term.inner.active, &viewport, 2);
        let images = term_visible_images(&term);
        let image = images
            .iter()
            .find(|image| image.id == image_id)
            .expect("completed block image visible after scrolling back");
        assert_eq!(image.screen_row, 0);
    }

    #[test]
    fn trimmed_kitty_tail_is_culled_using_its_fitted_height() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[2;4r\x1b[2;1H\x1b_Ga=T,f=32,s=1,v=1,i=7,r=3,C=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[4;1H\n\x1b[r\x1b[4;1H\n\n\n");
        let images = |term: &TestTerm, pitch| {
            crate::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.cell_height(),
                term.cell_width(),
                pitch,
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect::<Vec<_>>()
        };
        assert!(images(&term, 16.0).is_empty());
        assert!(images(&term, 12.8).is_empty());
        assert_eq!(term.scroll_viewport_up(1), 1);
        let visible = images(&term, 12.8);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].screen_row, -1);
    }

    #[test]
    fn reduced_pitch_preserves_archive_clips_and_animation() {
        use std::time::Duration;

        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"old\r\nrow\r\nlast");
        let animated = placed_test_image(&mut term, 0);
        placed_test_image(&mut term, 0);
        let frame_delay = Duration::from_millis(100);
        let now = Instant::now();
        let animated_placement = term.active.images.get_mut(&animated).unwrap();
        animated_placement.placed_at = now;
        animated_placement.cell_y_offset = 10;
        let image = image41::DecodedImage {
            width: 1,
            height: 16,
            frames: Arc::from([
                image41::Frame {
                    pixels: vec![0; 64],
                    delay: frame_delay,
                },
                image41::Frame {
                    pixels: vec![255; 64],
                    delay: frame_delay,
                },
            ]),
            play_count: None,
        };
        let replacement = term
            .active
            .inline_image_budget
            .retain(image, usize::MAX)
            .unwrap();
        term.active.images.get_mut(&animated).unwrap().image = replacement;
        term.process(b"\x1b]133;A\x07new\r\n1\r\n2\r\n3");
        assert_eq!(term.active.scrollback_blocks[0].grid.rows.len(), 3);
        assert!(
            term.active.scrollback_blocks[0]
                .images
                .contains_key(&animated)
        );
        assert_eq!(rendered_view_top(&term.active, &term.viewport, 4), 4);
        let images = |term: &TestTerm, pitch, sampled_at| {
            crate::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.cell_height(),
                term.cell_width(),
                pitch,
                term.kitty_images(),
                term.palette(),
                sampled_at,
            )
            .collect::<Vec<_>>()
        };
        assert!(images(&term, 6.0, now).is_empty());
        assert_eq!(term.scroll_viewport_up(2), 2);
        assert!(images(&term, 16.0, now).is_empty());
        let visible = images(&term, 12.8, now + frame_delay);
        assert_eq!(visible.len(), 1);
        let image = &visible[0];
        assert_eq!(image.id, animated);
        assert_eq!(image.screen_row, -2);
        assert_eq!(image.clip_bottom_row, Some(1));
        assert_eq!(image.frame_index, 1);
        assert_eq!(image.next_frame_in, Some(frame_delay));
    }

    #[test]
    fn placeholder_images_render_from_completed_command_blocks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=1;/wAA/w==\x1b\\");
        term.process("\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\x1b[39m".as_bytes());
        term.process(b"\x1b]133;A\x07new");

        let images = term_visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(42));
        assert_eq!(images[0].screen_row, 0);
        assert_eq!(images[0].screen_col, 0);
    }

    #[test]
    fn hard_reset_restores_scrolling_after_page_memory_activation() {
        let mut term = TestTerm::new(20, 5, 1000, 16, 8);
        for i in 0..20 {
            term.process(format!("line{i}\r\n").as_bytes());
        }
        let viewport = term.inner.viewport;
        assert!(scroll_viewport_up(&mut term.inner.active, &viewport, 5) > 0);
        reset_viewport(&mut term.inner.active);

        // Explicit page selection activates VT420 page memory.
        term.process(b"\x1b[1U");
        let viewport = term.inner.viewport;
        assert_eq!(scroll_viewport_up(&mut term.inner.active, &viewport, 5), 0);

        term.process(b"\x1bc");
        assert!(term.inner.active.page_memory.is_none());
        assert!(
            term.inner.active.grid.rows.len() < 144,
            "hard reset should drop the page-memory padding rather than leave it as scrollback"
        );

        for i in 0..20 {
            term.process(format!("after{i}\r\n").as_bytes());
        }
        let viewport = term.inner.viewport;
        assert!(scroll_viewport_up(&mut term.inner.active, &viewport, 5) > 0);
    }

    #[test]
    fn scroll_to_prev_failed_command_skips_successful_commands() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ ok1", 3, 0);
        emit_prompt(&mut term, "$ bad", 3, 7);
        emit_prompt(&mut term, "$ ok2", 3, 0);
        emit_prompt(&mut term, "$ ok3", 3, 0);
        let target = previous_prompt_row(&term, |block| {
            block.state == prompt::CommandBlockState::Failed
        });

        let document =
            prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);
        scroll_to_prev_failed_command(&mut term.inner.active, &term.inner.viewport, &document);

        assert_top_is(&term, target);
    }

    #[test]
    fn scroll_to_prev_successful_command_skips_failed_commands() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ ok1", 3, 0);
        emit_prompt(&mut term, "$ bad1", 3, 2);
        emit_prompt(&mut term, "$ bad2", 3, 3);
        emit_prompt(&mut term, "$ ok2", 3, 0);
        let target = previous_prompt_row(&term, |block| {
            block.state == prompt::CommandBlockState::Succeeded
        });

        let document =
            prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);
        scroll_to_prev_successful_command(&mut term.inner.active, &term.inner.viewport, &document);

        assert_top_is(&term, target);
    }

    /// Prompt navigation compares the viewport top against prompt rows, and
    /// those are document rows. Once the screen has evicted a block the two
    /// row spaces no longer coincide, and comparing the local top against
    /// them put every prompt out of reach: nothing was ever "above" the
    /// viewport, so the jump silently did nothing.
    #[test]
    fn prompt_navigation_still_walks_after_blocks_are_evicted() {
        let mut term = TestTerm::new(10, 4, 20, 16, 8);
        for command in 0..20 {
            emit_prompt(&mut term, &format!("$ cmd{command}"), 3, 0);
        }
        assert!(
            term.active.rendered_row_base > 0,
            "test needs blocks to have been evicted"
        );

        let mut offsets = Vec::new();
        for _ in 0..3 {
            let document =
                prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);
            let target = previous_prompt_row(&term, |_| true);
            scroll_to_prev_prompt(&mut term.inner.active, &term.inner.viewport, &document);
            assert_top_is(&term, target);
            offsets.push(term.active.offset);
        }
        assert!(
            offsets.windows(2).all(|pair| pair[1] > pair[0]),
            "each jump should move further up: {offsets:?}"
        );

        let document =
            prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);
        scroll_to_next_prompt(&mut term.inner.active, &term.inner.viewport, &document);
        assert!(
            term.active.offset < offsets[offsets.len() - 1],
            "the next-prompt jump should come back down"
        );
    }

    #[test]
    fn scroll_to_prev_command_matches_previous_prompt_navigation() {
        let mut command_term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut command_term, "$ one", 3, 0);
        emit_prompt(&mut command_term, "$ two", 3, 4);
        emit_prompt(&mut command_term, "$ three", 3, 0);
        let mut prompt_term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut prompt_term, "$ one", 3, 0);
        emit_prompt(&mut prompt_term, "$ two", 3, 4);
        emit_prompt(&mut prompt_term, "$ three", 3, 0);

        let command_document = prompt::command_block_document(
            &command_term.inner.active,
            &command_term.metadata.command_metas,
        );
        let prompt_document = prompt::command_block_document(
            &prompt_term.inner.active,
            &prompt_term.metadata.command_metas,
        );

        scroll_to_prev_command(
            &mut command_term.inner.active,
            &command_term.inner.viewport,
            &command_document,
        );
        scroll_to_prev_prompt(
            &mut prompt_term.inner.active,
            &prompt_term.inner.viewport,
            &prompt_document,
        );

        assert_eq!(command_term.active.offset, prompt_term.active.offset);
    }
}
