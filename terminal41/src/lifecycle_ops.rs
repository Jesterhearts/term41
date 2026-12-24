#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::Arc;

use image41::kitty::KittyImageStore;
use image41::kitty::KittyPlacementIndex;
use image41::kitty::KittyPresentation;
use utils41::Instant;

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
use crate::image::image_screen_column;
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
    metadata: Option<&mut TerminalMetadata>,
) {
    *default_status_display = status_display;
    let total_rows = total_rows(active, viewport);
    let cols = viewport.cols;
    let (active_metadata, stash_metadata) = if active.is_alternate {
        (None, metadata)
    } else {
        (metadata, None)
    };
    viewport.rows = feature::apply_status_display_mode(
        active,
        total_rows,
        cols,
        status_display,
        palette,
        active_metadata,
    );
    feature::apply_status_display_mode(
        stash,
        total_rows,
        cols,
        status_display,
        palette,
        stash_metadata,
    );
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

#[derive(Clone, Copy)]
pub(crate) enum PromptTarget {
    Previous,
    Next,
    PreviousFailed,
    PreviousSuccessful,
}

pub(crate) fn scroll_to_prompt(
    screen: &mut Screen,
    viewport: &Viewport,
    target: PromptTarget,
    document: Option<&prompt::CommandBlockDocument>,
) {
    let top = document_viewport_top(screen, viewport);
    let forward = matches!(target, PromptTarget::Next);
    let keep = |succeeded| match target {
        PromptTarget::PreviousFailed => succeeded == Some(false),
        PromptTarget::PreviousSuccessful => succeeded == Some(true),
        _ => true,
    };
    let row = if let Some(document) = document {
        let block = if forward {
            prompt::next_command_block_after(document, top)
        } else {
            prompt::previous_command_block_matching(document, top, |block| {
                keep(match block.state {
                    prompt::CommandBlockState::Succeeded => Some(true),
                    prompt::CommandBlockState::Failed => Some(false),
                    _ => None,
                })
            })
        };
        block.map(|block| block.prompt.rendered_row)
    } else {
        let rows = prompt::navigation_prompt_rows(screen, |exit| keep(exit.map(|code| code == 0)));
        navigation_row(rows, top, forward)
    };
    if let Some(row) = row {
        scroll_document_row_to_viewport_top(screen, viewport, row);
    }
}

/// Pick the nearest row in the requested direction from rows in document order.
pub(crate) fn navigation_row(
    mut rows: impl Iterator<Item = u64>,
    top: u64,
    forward: bool,
) -> Option<u64> {
    if forward {
        rows.find(|&row| row > top)
    } else {
        rows.take_while(|&row| row < top).last()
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
        .unwrap_or(screen.archive.row_base())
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
    let mut block_start = screen.archive.row_base();

    for block in screen.archive.blocks() {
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
    kitty_images: &KittyImageStore,
    now: Instant,
) -> impl Iterator<Item = VisibleImage> {
    let view = selection::active_viewport(screen, viewport);
    let index = kitty_images.placement_index();
    let virtual_anchors =
        std::cell::LazyCell::new(|| virtual_placement_anchors(screen, view.cols, &index));
    let bounds = image_viewport_bounds(screen, view, &index, || Some(&virtual_anchors));
    let mut presentations = KittyPresentations {
        store: kitty_images,
        now,
        by_image: HashMap::new(),
    };
    let mut visible = visible_physical_images(
        screen,
        cell_size,
        row_pitch,
        bounds,
        view.cols,
        &mut presentations,
        &index,
        || Some(&virtual_anchors),
    );
    append_unicode_placeholder_images(
        &mut visible,
        screen,
        view.cols,
        bounds,
        cell_size,
        row_pitch,
        &mut presentations,
        &index,
    );
    visible.sort_by_key(visible_image_draw_order);
    visible.into_iter()
}

pub(crate) fn referenced_kitty_image_ids(
    screen: &Screen,
    kitty_images: &KittyImageStore,
) -> HashSet<u32> {
    let mut referenced = placed_kitty_image_ids(screen).collect();
    append_placeholder_references(&mut referenced, screen, &kitty_images.placement_index());
    referenced
}

/// Image IDs used by physical placements and their virtual parents.
pub(crate) fn placed_kitty_image_ids(screen: &Screen) -> impl Iterator<Item = u32> + '_ {
    let archived = screen
        .archive
        .blocks_with_images()
        .flat_map(|(_, block)| block.images.values())
        .filter_map(|image| image.kitty_image_id);
    let live = screen.images.values().flat_map(|image| {
        let parent = match image.relative_to.map(|relative| relative.parent) {
            Some(PlacementParent::Virtual(parent)) => Some(parent.image_id),
            _ => None,
        };
        image.kitty_image_id.into_iter().chain(parent)
    });
    archived.chain(live)
}

struct KittyPresentations<'a> {
    store: &'a KittyImageStore,
    now: Instant,
    by_image: HashMap<u32, Option<KittyPresentation<'a>>>,
}

impl KittyPresentations<'_> {
    fn get(
        &mut self,
        image_id: u32,
    ) -> Option<&KittyPresentation<'_>> {
        // The playback clock belongs to the image, even when its placements
        // use different source rectangles or live in different blocks.
        self.by_image
            .entry(image_id)
            .or_insert_with(|| self.store.presentation(image_id, self.now))
            .as_ref()
    }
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

fn visible_physical_images<'a>(
    screen: &Screen,
    cell_size: (u32, u32),
    row_pitch: f32,
    viewport_rows: (usize, usize),
    viewport_cols: u32,
    presentations: &mut KittyPresentations<'_>,
    index: &KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a VirtualAnchors>,
) -> Vec<VisibleImage> {
    let mut visible = Vec::new();
    let viewport_width = viewport_cols as f32 * cell_size.0 as f32;
    if !command_blocks_rendered_for_images(screen) {
        append_visible_physical_images(
            &mut visible,
            &screen.images,
            |row, col| image_screen_column(&screen.grid.rows, row, col),
            0,
            None,
            cell_size,
            row_pitch,
            viewport_rows,
            viewport_width,
            presentations,
            index,
            &virtual_anchors,
        );
        return visible;
    }

    for (rendered_base, block) in screen.archive.blocks_with_images() {
        let block_bottom = rendered_base + screen::command_block_rendered_rows_len(block);
        append_visible_physical_images(
            &mut visible,
            &block.images,
            |row, col| image_screen_column(&block.grid.rows, row, col),
            rendered_base,
            Some(block_bottom),
            cell_size,
            row_pitch,
            viewport_rows,
            viewport_width,
            presentations,
            index,
            &virtual_anchors,
        );
    }
    let rendered_base = screen.archive.rendered_rows();
    append_visible_physical_images(
        &mut visible,
        &screen.images,
        |row, col| active_image_screen_column(screen, rendered_base, row, col),
        rendered_base,
        None,
        cell_size,
        row_pitch,
        viewport_rows,
        viewport_width,
        presentations,
        index,
        virtual_anchors,
    );
    visible
}

pub(super) fn active_image_screen_column(
    screen: &Screen,
    rendered_base: usize,
    row: i64,
    col: i64,
) -> i64 {
    if row >= 0 {
        return image_screen_column(&screen.grid.rows, row, col);
    }
    let rendered_row = rendered_base as i64 + row;
    if rendered_row < 0 {
        return col;
    }
    // Virtual descendants stay in the active image map even if the text
    // that anchors them has moved into a completed command block.
    let document_row = screen.archive.row_base() + rendered_row as u64;
    screen
        .archive
        .blocks_from(document_row)
        .next()
        .map_or(col, |(base, block)| {
            image_screen_column(&block.grid.rows, (document_row - base) as i64, col)
        })
}

#[allow(clippy::too_many_arguments)]
fn append_visible_physical_images<'a>(
    visible: &mut Vec<VisibleImage>,
    images: &BTreeMap<u64, PlacedImage>,
    screen_column: impl Fn(i64, i64) -> i64,
    rendered_base: usize,
    block_bottom: Option<usize>,
    cell_size: (u32, u32),
    row_pitch: f32,
    (viewport_top, viewport_bottom): (usize, usize),
    viewport_width: f32,
    presentations: &mut KittyPresentations<'_>,
    index: &KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a VirtualAnchors>,
) {
    for img in images.values() {
        if img.display_width == 0 || img.display_height == 0 {
            continue;
        }
        let Some((row, col)) =
            crate::image::positioned_anchor(img, images, index, &virtual_anchors, rendered_base)
        else {
            continue;
        };
        let rendered_row = rendered_base as i64 + row;
        let clip_bottom = block_bottom
            .filter(|_| img.relative_to.is_none())
            .into_iter()
            .chain(img.clip_rows().map(|rows| rendered_base + img.row + rows))
            .min();
        if rendered_row >= viewport_bottom as i64
            || clip_bottom
                .is_some_and(|bottom| bottom as i64 <= rendered_row.max(viewport_top as i64))
        {
            continue;
        }
        let screen_row = rendered_row - viewport_top as i64;
        let col = screen_column(row, col);
        let cell_fit = img
            .iterm_geometry
            .and_then(|geometry| geometry.render_fit(cell_size))
            .map(crate::ImageCellFit::Iterm)
            .or_else(|| img.kitty_geometry?.render_fit());
        let bottom = clip_bottom.unwrap_or(viewport_bottom).min(viewport_bottom);
        if !physical_image_reaches_viewport(
            img,
            cell_fit,
            (screen_row, col),
            cell_size.0,
            row_pitch,
            (viewport_width, (bottom - viewport_top) as f32 * row_pitch),
        ) {
            continue;
        }
        let (image, source_rect, id, kitty_pixel_revision, frame_index, next_frame_in) = match &img
            .image
        {
            crate::PlacedImageData::Inline(image) | crate::PlacedImageData::Iterm { image, .. } => {
                let image = &image.image;
                let elapsed = presentations.now.saturating_duration_since(img.placed_at);
                let (frame_index, next_frame_in) = image.frame_timing(elapsed);
                (
                    image.clone(),
                    img.sixel_geometry
                        .filter(|_| img.display_height < image.height)
                        .map(|geometry| {
                            [0, geometry.clipped_top_px, image.width, img.display_height]
                        }),
                    img.id,
                    None,
                    frame_index,
                    next_frame_in,
                )
            }
            crate::PlacedImageData::Kitty { source_rect, .. } => {
                let Some(image_id) = img.kitty_image_id else {
                    continue;
                };
                let Some(presentation) = presentations.get(image_id) else {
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

fn physical_image_reaches_viewport(
    image: &PlacedImage,
    cell_fit: Option<crate::ImageCellFit>,
    (screen_row, screen_col): (i64, i64),
    cell_width: u32,
    row_pitch: f32,
    (viewport_width, viewport_bottom): (f32, f32),
) -> bool {
    let fitted = match (cell_fit, &image.image) {
        (
            Some(crate::ImageCellFit::Iterm(fit)),
            crate::PlacedImageData::Iterm { image: source, .. },
        ) => fit
            .resized_rect(
                (source.image.width, source.image.height),
                (image.cell_y_offset, image.display_height),
                (cell_width as f32, row_pitch),
            )
            .map(|(x, y, width, height, crop)| (x, y, width, height - crop)),
        (Some(crate::ImageCellFit::Kitty { .. }), _) => image.kitty_rect(cell_width, row_pitch),
        _ => None,
    };
    let (x, y, width, height) = fitted.unwrap_or((
        image.cell_x_offset as f32,
        image.cell_y_offset as f32,
        image.display_width as f32,
        image.display_height as f32,
    ));
    let left = screen_col as f32 * cell_width as f32 + x;
    let anchor_y = screen_row as f32 * row_pitch;
    // A trimmed fit can extend above its anchor, but that portion is cropped.
    left.max(0.0) < (left + width).min(viewport_width)
        && (anchor_y + y.max(0.0)).max(0.0) < (anchor_y + y + height).min(viewport_bottom)
}

fn image_viewport_bounds<'a>(
    screen: &Screen,
    viewport: Viewport,
    index: &KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a VirtualAnchors>,
) -> (usize, usize) {
    if screen::page_memory_active(screen) || screen.is_alternate {
        let top = viewport.top_index(screen.grid.rows.len());
        return (top, top + viewport.rows as usize);
    }

    let rendered_len = screen.archive.rendered_rows()
        + screen::active_block_rows_with_image_anchors(screen, &viewport, index, virtual_anchors);
    let visible_rows = rendered_len.min(viewport.rows as usize).max(1);
    let max_top = rendered_len.saturating_sub(visible_rows);
    let top = max_top.saturating_sub(screen.offset as usize);
    (top, top + visible_rows)
}

fn append_placeholder_references(
    referenced: &mut HashSet<u32>,
    screen: &Screen,
    index: &KittyPlacementIndex,
) {
    if !index.has_virtual_placements() {
        return;
    }
    let mut resolved = PlaceholderLookup::default();
    let mut resolve = |identity| {
        if let Some(placement) = resolved.get(index, identity) {
            referenced.insert(placement.image_id);
        }
    };
    for (_, block) in screen.archive.blocks_with_placeholders() {
        let mut cache = block.placeholders.lock();
        if cache
            .as_ref()
            .is_none_or(|cached| cached.palette_generation != screen.palette_generation)
        {
            let mut identities = HashSet::new();
            for_each_identity(screen, &block.grid.rows, |identity| {
                identities.insert(identity);
            });
            *cache = Some(Box::new(BlockPlaceholderIdentities {
                palette_generation: screen.palette_generation,
                identities,
            }));
        }
        for &identity in &cache.as_ref().unwrap().identities {
            resolve(identity);
        }
    }
    for_each_identity(screen, &screen.grid.rows, resolve);
}

#[derive(Debug)]
pub(crate) struct BlockPlaceholderIdentities {
    palette_generation: u64,
    identities: HashSet<PlaceholderIdentity>,
}

/// Visit consecutive equal identities once, including across row boundaries.
/// Callers collect sets, so nonconsecutive duplicates are harmless.
fn for_each_identity(
    screen: &Screen,
    rows: &VecDeque<Row>,
    mut visit: impl FnMut(PlaceholderIdentity),
) {
    let mut previous = None;
    for row in rows {
        if !row.may_have_kitty_placeholder {
            continue;
        }
        let mut cached = row.kitty_placeholders.0.lock();
        // Even clipped or out-of-range cells can protect image data.
        for run in &row_summary(screen, row, &mut cached).runs {
            let identity = run.cell.identity();
            if previous.replace(identity) != Some(identity) {
                visit(identity);
            }
        }
    }
}

fn append_unicode_placeholder_images(
    visible: &mut Vec<VisibleImage>,
    screen: &Screen,
    cols: u32,
    (viewport_top, viewport_bottom): (usize, usize),
    cell_size: (u32, u32),
    row_pitch: f32,
    presentations: &mut KittyPresentations<'_>,
    index: &KittyPlacementIndex,
) {
    if !index.has_virtual_placements() {
        return;
    }
    let mut placements = HashMap::new();
    let mut append_rows = |base: usize, rows: &VecDeque<Row>| {
        let start = viewport_top.saturating_sub(base);
        let end = viewport_bottom.saturating_sub(base).min(rows.len());
        if start >= end {
            return;
        }
        append_unicode_placeholder_images_from_rows(
            visible,
            screen,
            &mut placements,
            rows.iter()
                .enumerate()
                .skip(start)
                .take(end - start)
                .map(|(row, row_cells)| (base + row, row_cells)),
            viewport_top,
            cols,
            cell_size,
            row_pitch,
            presentations,
            index,
        );
    };

    let rendered_base = image_active_rendered_base(screen);
    if rendered_base != 0 {
        for (rendered_base, block) in screen
            .archive
            .blocks_with_placeholders_from(viewport_top)
            .take_while(|(base, _)| *base < viewport_bottom)
        {
            append_rows(rendered_base, &block.grid.rows);
        }
    }
    append_rows(rendered_base, &screen.grid.rows);
}

fn command_blocks_rendered_for_images(screen: &Screen) -> bool {
    !screen.archive.blocks().is_empty() && !screen::page_memory_active(screen)
}

pub(super) fn image_active_rendered_base(screen: &Screen) -> usize {
    if !command_blocks_rendered_for_images(screen) {
        return 0;
    }
    screen.archive.rendered_rows()
}

pub(super) fn virtual_placement_anchors(
    screen: &Screen,
    cols: u32,
    index: &KittyPlacementIndex,
) -> VirtualAnchors {
    if !index.has_virtual_placements() {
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
    let mut scan = PlaceholderScan::new(index, screen);
    let base = image_active_rendered_base(screen);
    let mut anchors = if base != 0 {
        screen.archive.kitty_anchors(cols, &mut scan, &wanted)
    } else {
        VirtualAnchors::new()
    };
    scan.collect_anchors(&mut anchors, cols, base, &screen.grid.rows, Some(&wanted));
    anchors
}

/// A run advances one image column per text column. Its first cell determines
/// the origin and whether any part of the run fits the placement.
#[derive(Debug)]
struct PlaceholderRun {
    start: usize,
    end: usize,
    cell: PlaceholderCell,
}

#[derive(Debug)]
pub(crate) struct KittyPlaceholderSummary {
    palette_generation: u64,
    runs: Box<[PlaceholderRun]>,
    anchors: Option<RowAnchors>,
}

#[derive(Debug)]
struct RowAnchors {
    revision: u64,
    cols: u32,
    anchors: VirtualAnchors,
}

#[cfg(test)]
std::thread_local! {
    static ROW_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CELLS_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn row_summary<'a>(
    screen: &Screen,
    row: &Row,
    cached: &'a mut Option<Box<KittyPlaceholderSummary>>,
) -> &'a mut KittyPlaceholderSummary {
    #[cfg(test)]
    ROW_VISITS.set(ROW_VISITS.get() + 1);
    if cached
        .as_ref()
        .is_some_and(|summary| summary.palette_generation != screen.palette_generation)
    {
        *cached = None;
    }
    cached.get_or_insert_with(|| {
        #[cfg(test)]
        CELLS_SCANNED.set(CELLS_SCANNED.get() + row.cells.len());
        let mut runs: Vec<PlaceholderRun> = Vec::new();
        let mut previous = None;
        for col in 0..row.cells.len() {
            let Some(cell) = decode_placeholder_cell(screen, row, col, previous.as_ref()) else {
                previous = None;
                continue;
            };
            if let Some(prev) = previous
                && prev.identity() == cell.identity()
                && prev.row == cell.row
                && prev.col + 1 == cell.col
            {
                runs.last_mut().unwrap().end = col + 1;
            } else {
                runs.push(PlaceholderRun {
                    start: col,
                    end: col + 1,
                    cell,
                });
            }
            previous = Some(cell);
        }
        Box::new(KittyPlaceholderSummary {
            palette_generation: screen.palette_generation,
            runs: runs.into_boxed_slice(),
            anchors: None,
        })
    })
}

pub(crate) struct PlaceholderScan<'a> {
    screen: &'a Screen,
    index: &'a KittyPlacementIndex,
    resolved: PlaceholderLookup<'a>,
}

impl<'a> PlaceholderScan<'a> {
    pub(crate) fn virtual_revision(&self) -> u64 {
        self.index.virtual_revision()
    }

    fn new(
        index: &'a KittyPlacementIndex,
        screen: &'a Screen,
    ) -> Self {
        Self {
            screen,
            index,
            resolved: PlaceholderLookup::default(),
        }
    }

    fn row_anchors<'cache>(
        &mut self,
        summary: &'cache mut KittyPlaceholderSummary,
        cols: u32,
    ) -> &'cache VirtualAnchors {
        let revision = self.virtual_revision();
        if summary
            .anchors
            .as_ref()
            .is_none_or(|cached| cached.revision != revision || cached.cols != cols)
        {
            let mut anchors = VirtualAnchors::new();
            for run in &summary.runs {
                if run.start >= cols as usize {
                    break;
                }
                let cell = run.cell;
                let Some(placement) = self.resolved.get(self.index, cell.identity()) else {
                    continue;
                };
                if !placeholder_in_placement(&cell, placement) {
                    continue;
                }
                let parent = VirtualParent::from(placement);
                let top = -i64::from(cell.row);
                let left = run.start as i64 - i64::from(cell.col);
                merge_anchor(&mut anchors, parent, top, left);
            }
            summary.anchors = Some(RowAnchors {
                revision,
                cols,
                anchors,
            });
        }
        &summary.anchors.as_ref().unwrap().anchors
    }

    pub(crate) fn collect_anchors(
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
            let mut cached = row.kitty_placeholders.0.lock();
            let summary = row_summary(self.screen, row, &mut cached);
            for (&parent, &(top, left)) in self.row_anchors(summary, cols) {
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
    screen: &Screen,
    placements: &mut HashMap<(u32, u32), Option<VirtualImage>>,
    rows: impl Iterator<Item = (usize, &'a Row)>,
    viewport_top: usize,
    viewport_cols: u32,
    cell_size: (u32, u32),
    row_pitch: f32,
    presentations: &mut KittyPresentations<'_>,
    index: &KittyPlacementIndex,
) {
    let mut resolved = PlaceholderLookup::default();
    for (row_index, row) in rows {
        if !row.may_have_kitty_placeholder {
            continue;
        }
        let column_scale = u32::from(row.line_attr.text_layout().0.columns_per_cell());
        visit_resolved_placeholders(
            screen,
            row,
            row.line_attr.display_cols(viewport_cols),
            index,
            &mut resolved,
            |col, cell, placement| {
                let image_id = placement.image_id;
                let entry = placements
                    .entry((image_id, placement.placement_id))
                    .or_insert_with(|| virtual_image(presentations, placement, cell_size));
                let Some(image) = entry else {
                    return;
                };
                let screen_row = (row_index - viewport_top) as i32;
                let clip_col = col as u32 * column_scale;
                let piece = VisibleImage {
                    image: image.source.clone(),
                    source_rect: Some(image.source_rect),
                    name: None,
                    id: image.id,
                    placement_order: placement.identity,
                    kitty_image_id: Some(image_id),
                    kitty_pixel_revision: Some(image.pixel_revision),
                    screen_row: screen_row - cell.row as i32,
                    screen_col: (col as i32 - cell.col as i32) * column_scale as i32,
                    clip_cell: None,
                    clip_bottom_row: None,
                    cell_fit: Some(crate::ImageCellFit::Kitty {
                        columns: placement.columns,
                        rows: placement.rows,
                        x_offset: placement.cell_x_offset,
                        y_offset: placement.cell_y_offset,
                        trimmed_rows: 0,
                        crop: 0.0,
                        column_scale,
                    }),
                    cell_x_offset: image.layout.x.saturating_mul(column_scale),
                    cell_y_offset: image.layout.y,
                    clipped_top_px: 0,
                    display_width: image.layout.width.saturating_mul(column_scale),
                    display_height: image.layout.height,
                    frame_index: 0,
                    next_frame_in: image.next_frame_in,
                    z_index: placement.z_index,
                };
                let cell_width = cell_size.0 as f32;
                let animated_rect = piece.next_frame_in.and_then(|_| {
                    let [_, _, width, height] = piece.source_bounds();
                    piece
                        .cell_fit?
                        .kitty_rect((width, height), (cell_width, row_pitch))
                });
                // The renderer clips each piece to one physical terminal cell.
                // A cell containing only letterboxing needs no animation timer.
                for col in clip_col..(clip_col + column_scale).min(viewport_cols) {
                    let next_frame_in = piece.next_frame_in.filter(|_| {
                        let Some((x, y, width, height)) = animated_rect else {
                            return false;
                        };
                        let left = (col as i64 - i64::from(piece.screen_col)) as f32 * cell_width;
                        let top = cell.row as f32 * row_pitch;
                        x.max(left) < (x + width).min(left + cell_width)
                            && y.max(top) < (y + height).min(top + row_pitch)
                    });
                    visible.push(VisibleImage {
                        clip_cell: Some((screen_row as u32, col)),
                        next_frame_in,
                        ..piece.clone()
                    });
                }
            },
        );
    }
}

fn visit_resolved_placeholders<'a>(
    screen: &Screen,
    row: &Row,
    cols: u32,
    index: &'a KittyPlacementIndex,
    resolved: &mut PlaceholderLookup<'a>,
    mut visit: impl FnMut(usize, &PlaceholderCell, &image41::kitty::KittyVirtualPlacement),
) {
    let mut cached = row.kitty_placeholders.0.lock();
    for run in &row_summary(screen, row, &mut cached).runs {
        if run.start >= cols as usize {
            break;
        }
        let Some(placement) = resolved.get(index, run.cell.identity()) else {
            continue;
        };
        let mut cell = run.cell;
        for col in run.start..run.end.min(cols as usize) {
            if !placeholder_in_placement(&cell, placement) {
                break;
            }
            visit(col, &cell, placement);
            cell.col += 1;
        }
    }
}

fn placeholder_in_placement(
    cell: &PlaceholderCell,
    placement: &image41::kitty::KittyVirtualPlacement,
) -> bool {
    (placement.columns == 0 || cell.col < placement.columns)
        && (placement.rows == 0 || cell.row < placement.rows)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct PlaceholderIdentity {
    image_id: u32,
    placement_id: u32,
}

type ResolvedPlaceholder<'a> = Option<&'a image41::kitty::KittyVirtualPlacement>;

#[derive(Default)]
struct PlaceholderLookup<'a> {
    last: Option<(PlaceholderIdentity, ResolvedPlaceholder<'a>)>,
    by_identity: HashMap<PlaceholderIdentity, ResolvedPlaceholder<'a>>,
}

impl<'a> PlaceholderLookup<'a> {
    fn get(
        &mut self,
        index: &'a KittyPlacementIndex,
        identity: PlaceholderIdentity,
    ) -> ResolvedPlaceholder<'a> {
        if let Some((previous, placement)) = self.last
            && previous == identity
        {
            return placement;
        }
        let placement = self.by_identity.get(&identity).copied().unwrap_or_else(|| {
            let placement = index
                .virtual_placement(identity.image_id, identity.placement_id)
                .filter(|_| index.image_generation(identity.image_id) != 0);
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

impl PlaceholderCell {
    fn identity(self) -> PlaceholderIdentity {
        PlaceholderIdentity {
            image_id: self.image_id_low | (self.image_id_msb << 24),
            placement_id: self.placement_id.unwrap_or(0),
        }
    }
}

fn placeholder_color_id(
    screen: &Screen,
    source: crate::ColorSource,
    color: palette::Srgb<u8>,
) -> u32 {
    match source {
        crate::ColorSource::Indexed(index) => u32::from(index),
        _ => rgb_id(
            screen
                .row_palette
                .as_deref()
                .map_or(color, |palette| palette.text_fg(color, source)),
        ),
    }
}

fn decode_placeholder_cell(
    screen: &Screen,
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

    let image_id_low = placeholder_color_id(screen, row.fg_index[col], row.fg[col]);
    let placement_id = row.underline_color[col]
        .map(|color| placeholder_color_id(screen, row.underline_index[col], color));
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
    presentations: &mut KittyPresentations<'_>,
    placement: &image41::kitty::KittyVirtualPlacement,
    cell_size: (u32, u32),
) -> Option<VirtualImage> {
    let image_id = placement.image_id;
    let presentation = presentations.get(image_id)?;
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
    let old_total_rows = total_rows(active, viewport);
    let (old_active_rows, new_active_rows) = screen::fit_resize_rows(active, old_total_rows, rows);
    let (old_stash_rows, new_stash_rows) = screen::fit_resize_rows(stash, old_total_rows, rows);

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
    resize_screen(
        stash,
        old_cols,
        old_stash_rows,
        cols,
        new_stash_rows,
        stash_metadata,
    );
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
    use std::time::Duration;

    use super::*;
    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;
    use crate::test_support::place_test_image;
    use crate::view::ScrollTarget;
    use crate::view::scroll_to_prev_failed_command;
    use crate::view::scroll_to_prev_successful_command;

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
        let image_id = place_test_image(&mut term, 0, 0, 16);
        term.process(b"\x1b]133;A\x07new");

        assert!(!term.active.images.contains_key(&image_id));
        assert!(
            term.active.archive.blocks()[0]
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
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"old\r\nrow\r\nlast");
        assert!(!term.active.archive.has_images());
        let animated = place_test_image(&mut term, 0, 0, 16);
        place_test_image(&mut term, 0, 0, 16);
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
        let (replacement, _) = term
            .active
            .inline_image_budget
            .retain(image, usize::MAX)
            .unwrap();
        term.active.images.get_mut(&animated).unwrap().image = replacement;
        term.process(b"\x1b]133;A\x07new\r\n1\r\n2\r\n3");
        assert!(term.active.archive.has_images());
        assert_eq!(term.active.archive.blocks()[0].grid.rows.len(), 3);
        assert!(
            term.active.archive.blocks()[0]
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
        for images in term.active.archive.images_mut() {
            images.clear();
        }
        assert!(!term.active.archive.has_images());
    }

    #[test]
    fn archived_references_follow_placement_changes_without_rescanning_text() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,U=1,c=1,r=1;/wAA/w==\x1b\\");
        term.process("\x1b[38;5;42;58;5;2m\u{10EEEE}\u{10EEEE}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07new");
        let references =
            |term: &TestTerm| referenced_kitty_image_ids(term.active(), term.kitty_images());
        ROW_VISITS.set(0);
        CELLS_SCANNED.set(0);
        assert!(references(&term).is_empty());
        // Verify the counters on a cold read before checking for cache hits.
        assert!(ROW_VISITS.replace(0) > 0);
        assert!(CELLS_SCANNED.replace(0) > 0);
        term.process(b"\x1b_Ga=p,i=42,p=2,U=1,c=1,r=1,q=2\x1b\\");
        assert!(references(&term).contains(&42));
        term.process(b"\x1b_Ga=d,d=I,i=42,p=2,q=2\x1b\\");
        assert!(references(&term).is_empty());
        assert_eq!(ROW_VISITS.get(), 0);
        assert_eq!(CELLS_SCANNED.get(), 0);
        assert!(term.kitty_images().get(42).is_some());
        term.process(b"\x1b_Ga=d,d=I,i=42,p=1,q=2\x1b\\");
        assert!(term.kitty_images().get(42).is_none());
    }

    #[test]
    fn cached_placeholder_runs_follow_placement_width_and_text_edits() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,U=1,c=1,r=1;/wAA/w==\x1b\\");
        term.process("\x1b[38;5;42m\u{10EEEE}\u{10EEEE}\u{10EEEE}\x1b[0m".as_bytes());
        assert_eq!(term_visible_images(&term).len(), 1);
        CELLS_SCANNED.set(0);
        term.process(b"\x1b_Ga=p,i=42,p=1,U=1,c=3,r=1,q=2\x1b\\");
        let images = term_visible_images(&term);
        assert_eq!(images.len(), 3);
        assert!(images.iter().all(|image| image.screen_col == 0));
        assert_eq!(CELLS_SCANNED.get(), 0);
        term.process(b"\r x");
        let images = term_visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].screen_col, 2);
        assert!(CELLS_SCANNED.get() > 0);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture"]
    fn benchmark_placeholder_history() {
        for rows in [100, 1000, 10000] {
            let mut term = TestTerm::new(80, 24, rows + 100, 16, 8);
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,U=1,c=80,r=1;/wAA/w==\x1b\\");
            let line = format!("\x1b[38;5;42m{}\x1b[0m\r\n", "\u{10EEEE}".repeat(80));
            for _ in 0..rows {
                term.process(line.as_bytes());
            }
            let references =
                |term: &TestTerm| referenced_kitty_image_ids(term.active(), term.kitty_images());
            for (archived, read) in [(false, false), (false, true), (true, false), (true, true)] {
                if archived && !read {
                    term.process(b"\x1b]133;A\x07new");
                }
                assert!(references(&term).contains(&42));
                ROW_VISITS.set(0);
                CELLS_SCANNED.set(0);
                let start = Instant::now();
                for _ in 0..50 {
                    term.process(b"\x1b_Ga=p,i=42,p=2,U=1,c=1,r=1,q=2\x1b\\");
                    term.process(b"\x1b_Ga=d,d=I,i=42,p=2,q=2\x1b\\");
                    if read {
                        assert!(references(&term).contains(&42));
                    }
                }
                eprintln!(
                    "{rows} rows, archived={archived}, read={read}: {:?} per pair, {} row visits, \
                     {} cells scanned total",
                    start.elapsed() / 50,
                    ROW_VISITS.get(),
                    CELLS_SCANNED.get()
                );
            }
        }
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
    fn kitty_animation_is_shared_by_live_and_archived_physical_and_virtual_placements() {
        use image41::kitty::parse_command;

        let mut term = TestTerm::new(10, 8, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=2,U=1,c=1,r=1,q=2\x1b\\");
        term.process("\x1b[3G\x1b[38;5;42;58;5;2m\u{10EEEE}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07middle\x1b]133;A\x07");
        term.process(b"\x1b_Ga=p,i=42,p=3,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=4,U=1,c=1,r=1,q=2\x1b\\");
        term.process("\x1b[4G\x1b[38;5;42;58;5;4m\u{10EEEE}\x1b[0m".as_bytes());
        let now = Instant::now();
        let store = &mut term.inner.images.kitty_images;
        store
            .transmit_frame(
                42,
                &parse_command(b"z=200"),
                image41::DecodedImage::single_frame(1, 1, vec![0, 255, 0, 255]),
                usize::MAX,
                now,
            )
            .unwrap();
        store
            .control_animation(42, &parse_command(b"s=3,r=1,z=100"), now)
            .unwrap();

        let sample = |elapsed_ms| {
            visible_images(
                term.active(),
                term.viewport(),
                (8, 16),
                16.0,
                term.kitty_images(),
                now + Duration::from_millis(elapsed_ms),
            )
            .collect::<Vec<_>>()
        };
        let first = sample(40);
        let second = sample(100);
        assert_eq!(first.len(), 4);
        assert_eq!(second.len(), 4);
        let positions: Vec<_> = first
            .iter()
            .map(|image| {
                (
                    image.screen_row,
                    image.screen_col,
                    image.clip_cell.is_some(),
                )
            })
            .collect();
        assert_eq!(
            positions,
            [(2, 0, false), (2, 2, true), (6, 0, false), (6, 3, true)]
        );
        for (images, pixels, remaining_ms) in [
            (&first, [255, 0, 0, 255], 60),
            (&second, [0, 255, 0, 255], 200),
        ] {
            for image in images {
                assert_eq!(image.image.frames[0].pixels, pixels);
                assert_eq!(image.kitty_pixel_revision, images[0].kitty_pixel_revision);
                assert_eq!(
                    image.next_frame_in,
                    Some(Duration::from_millis(remaining_ms))
                );
            }
        }
        assert_ne!(
            first[0].kitty_pixel_revision,
            second[0].kitty_pixel_revision
        );
    }

    #[test]
    fn a_virtual_kitty_child_keeps_its_column_on_an_archived_double_width_row() {
        let mut term = TestTerm::new(15, 6, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,H=2,q=2;AP8A/w==\x1b\\");
        term.process("\x1b#6\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        let child_col = |term: &TestTerm| {
            term_visible_images(term)
                .into_iter()
                .find(|image| image.kitty_image_id == Some(8))
                .unwrap()
                .screen_col
        };
        assert_eq!(child_col(&term), 4);
        term.process(b"\x1b]133;A\x07new");
        assert_eq!(term.active.archive.blocks().len(), 1);
        assert_eq!(child_col(&term), 4);

        term.process(b"\x1b_Ga=d,d=x,x=5,q=2\x1b\\");
        assert!(
            term_visible_images(&term)
                .iter()
                .all(|image| image.kitty_image_id != Some(8))
        );
    }

    #[test]
    fn archived_kitty_anchors_and_references_follow_archive_edits() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        let placement = term.kitty_images().virtual_placement(42, 11).unwrap();
        let parent = VirtualParent::from(&placement);
        let wanted = HashSet::from([parent]);
        let referenced = |term: &TestTerm| {
            referenced_kitty_image_ids(term.active(), term.kitty_images()).contains(&42)
        };
        let anchor = |term: &TestTerm, cols| {
            let index = term.active.kitty_placements.read();
            let mut scan = PlaceholderScan::new(&index, &term.active);
            term.active
                .archive
                .kitty_anchors(cols, &mut scan, &wanted)
                .get(&parent)
                .copied()
        };

        term.process(b"old\x1b]133;A\x07");
        assert_eq!(term.active.archive.rendered_rows(), 2);
        assert_eq!(anchor(&term, 10), None);

        // Use the default foreground so a palette change changes the image ID
        // encoded in the archived placeholder.
        term.process(b"\x1b]10;#00002a\x07");
        term.process("0123456789\r\n\x1b[58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07live");
        assert_eq!(term.active.archive.rendered_rows(), 5);
        assert_eq!(anchor(&term, 10), Some((3, 0)));
        assert!(referenced(&term));

        term.process(b"\x1b]10;#00002b\x07");
        assert_eq!(anchor(&term, 10), None);
        assert!(!referenced(&term));
        term.process(b"\x1b]10;#00002a\x07");
        assert_eq!(anchor(&term, 10), Some((3, 0)));
        assert!(referenced(&term));

        // Prime the cache at the destination width so the key itself does not
        // force a refresh after reflow.
        assert_eq!(anchor(&term, 5), Some((3, 0)));
        term.resize(5, 3);
        assert_eq!(term.active.archive.rendered_rows(), 6);
        assert_eq!(anchor(&term, 5), Some((4, 0)));
        assert!(referenced(&term));

        term.set_scrollback_policy(0);
        assert_eq!(term.active.archive.row_base(), 2);
        assert_eq!(term.active.archive.rendered_rows(), 4);
        assert_eq!(anchor(&term, 5), Some((2, 0)));
        assert!(referenced(&term));

        term.process(b"\x1b[3J");
        assert_eq!(term.active.archive.rendered_rows(), 0);
        assert_eq!(anchor(&term, 5), None);
        assert!(!referenced(&term));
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
        term.set_viewport_offset(0);
        term.scroll_to(ScrollTarget::PreviousFailedCommand);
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
        term.set_viewport_offset(0);
        term.scroll_to(ScrollTarget::PreviousSuccessfulCommand);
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
            term.active.archive.row_base() > 0,
            "test needs blocks to have been evicted"
        );

        let mut offsets = Vec::new();
        for _ in 0..3 {
            let target = previous_prompt_row(&term, |_| true);
            term.scroll_to(ScrollTarget::PreviousPrompt);
            assert_top_is(&term, target);
            offsets.push(term.active.offset);
        }
        assert!(
            offsets.windows(2).all(|pair| pair[1] > pair[0]),
            "each jump should move further up: {offsets:?}"
        );

        term.scroll_to(ScrollTarget::NextPrompt);
        assert_eq!(term.active.offset, offsets[1]);
    }

    #[test]
    fn scroll_to_prev_command_stops_at_the_previous_prompt() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ one", 3, 0);
        emit_prompt(&mut term, "$ two", 3, 4);
        emit_prompt(&mut term, "$ three", 3, 0);
        let document =
            prompt::command_block_document(&term.inner.active, &term.metadata.command_metas);

        let previous_prompts = [document.blocks[2].prompt, document.blocks[1].prompt];
        for previous_prompt in previous_prompts {
            crate::view::scroll_to_prev_command(
                &mut term.inner.active,
                &term.inner.viewport,
                &document,
            );
            assert_top_is(&term, previous_prompt.rendered_row);
        }
        term.set_viewport_offset(0);
        for previous_prompt in previous_prompts {
            term.scroll_to(ScrollTarget::PreviousCommand);
            assert_top_is(&term, previous_prompt.rendered_row);
        }
    }
}
