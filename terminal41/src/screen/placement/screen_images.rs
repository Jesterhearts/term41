//! Screen image visibility, placeholder caching, and virtual anchor lookup.

#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;

use image41::kitty::KittyAnimationSnapshot;
use image41::kitty::KittyImageStore;
use image41::kitty::KittyPlacementIndex;
use image41::kitty::KittyPresentation;
use parking_lot::MappedMutexGuard;
use parking_lot::Mutex;
use parking_lot::MutexGuard;
use utils41::Instant;

use super::KITTY_UNICODE_PLACEHOLDER;
use super::PlacedImage;
use super::PlacementKind;
use super::PlacementParent;
use super::VirtualAnchors;
use super::VirtualParent;
use super::image_screen_column;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::VisibleImage;
use crate::screen;

#[derive(Clone)]
enum KittyPlaybackIdentity {
    Physical {
        image_id: u32,
        placement_id: u64,
    },
    Virtual {
        image_id: u32,
        placement_generation: u64,
        placement_id: u32,
    },
}

impl KittyPlaybackIdentity {
    fn image_id(&self) -> u32 {
        match *self {
            Self::Physical { image_id, .. } | Self::Virtual { image_id, .. } => image_id,
        }
    }
}

#[derive(Clone)]
enum ImagePlayback {
    Static,
    Inline {
        placed_at: Instant,
    },
    Kitty {
        animation: Arc<KittyAnimationSnapshot>,
        identity: KittyPlaybackIdentity,
    },
}

struct SnapshotImageEntry {
    image: VisibleImage,
    screen_row: i64,
    screen_col: i64,
    bottom_row: usize,
    placeholder_row: Option<u32>,
    playback: ImagePlayback,
}

/// Self-contained snapshot image data so renderers can advance inline/Kitty
/// animations and apply pitch-dependent visibility checks without locking
/// [`crate::Terminal`].
pub(crate) struct SnapshotImageSampler {
    nominal_pitch: f32,
    cell_width: u32,
    viewport_cols: u32,
    has_animations: bool,
    has_pitch_sensitive_entries: bool,
    entries: Vec<SnapshotImageEntry>,
}

impl SnapshotImageSampler {
    pub(crate) fn needs_resample(
        &self,
        row_pitch: f32,
    ) -> bool {
        self.has_animations || (self.nominal_pitch != row_pitch && self.has_pitch_sensitive_entries)
    }

    pub(crate) fn sample(
        &self,
        row_pitch: f32,
        now: Instant,
    ) -> Arc<[VisibleImage]> {
        let viewport_width = self.viewport_cols as f32 * self.cell_width as f32;
        let cell_width_f = self.cell_width as f32;
        let mut kitty_samples: HashMap<u32, KittyPresentation<'_>> = HashMap::new();
        let mut visible = Vec::with_capacity(self.entries.len());

        for entry in &self.entries {
            if entry.placeholder_row.is_none()
                && !visible_image_reaches_viewport(
                    &entry.image,
                    (entry.screen_row, entry.screen_col),
                    self.cell_width,
                    row_pitch,
                    (viewport_width, entry.bottom_row as f32 * row_pitch),
                )
            {
                continue;
            }
            let mut image = entry.image.clone();
            match &entry.playback {
                ImagePlayback::Static => {}
                ImagePlayback::Inline { placed_at } => {
                    let elapsed = now.saturating_duration_since(*placed_at);
                    let (frame_index, next_frame_in) = image.image.frame_timing(elapsed);
                    image.frame_index = frame_index;
                    image.next_frame_in = next_frame_in;
                }
                ImagePlayback::Kitty {
                    animation,
                    identity,
                } => {
                    let image_id = identity.image_id();
                    let presentation = kitty_samples
                        .entry(image_id)
                        .or_insert_with(|| animation.presentation(now));
                    image.image = presentation.image.clone();
                    image.kitty_pixel_revision = Some(presentation.revision);
                    image.next_frame_in = presentation.next_frame_in;
                    image.id = match *identity {
                        KittyPlaybackIdentity::Physical {
                            image_id,
                            placement_id,
                        } => {
                            physical_visible_image_id(image_id, presentation.revision, placement_id)
                        }
                        KittyPlaybackIdentity::Virtual {
                            image_id,
                            placement_generation,
                            placement_id,
                        } => virtual_visible_image_id(
                            image_id,
                            presentation.revision,
                            placement_generation,
                            placement_id,
                        ),
                    };
                }
            }
            if let Some(cell_row) = entry.placeholder_row
                && let Some((_, col)) = image.clip_cell
                && image.next_frame_in.is_some()
            {
                let [_, _, width, height] = image.source_bounds();
                let animated_rect = image
                    .cell_fit
                    .and_then(|fit| fit.kitty_rect((width, height), (cell_width_f, row_pitch)));
                if !placeholder_cell_intersects_rect(
                    animated_rect,
                    col,
                    cell_row,
                    image.screen_col,
                    cell_width_f,
                    row_pitch,
                ) {
                    image.next_frame_in = None;
                }
            }
            visible.push(image);
        }
        visible.into()
    }
}

pub(crate) fn capture_snapshot_images(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_size: (u32, u32),
    row_pitch: f32,
    min_render_pitch: f32,
    kitty_images: &KittyImageStore,
    now: Instant,
    layout: Option<screen::RenderedLayout>,
) -> (Arc<[VisibleImage]>, Option<Arc<SnapshotImageSampler>>) {
    let entries = collect_image_entries(
        screen,
        viewport,
        offset,
        cell_size,
        row_pitch,
        Some(min_render_pitch),
        kitty_images,
        now,
        layout,
    );
    if entries.is_empty() {
        return (Arc::default(), None);
    }

    let viewport_width = viewport.cols as f32 * cell_size.0 as f32;
    let mut visible = Vec::with_capacity(entries.len());
    let mut has_animations = false;
    let mut has_pitch_sensitive_entries = false;
    for entry in &entries {
        let animated = !matches!(entry.playback, ImagePlayback::Static);
        let reaches_nominal = entry.placeholder_row.is_some()
            || visible_image_reaches_viewport(
                &entry.image,
                (entry.screen_row, entry.screen_col),
                cell_size.0,
                row_pitch,
                (viewport_width, entry.bottom_row as f32 * row_pitch),
            );
        if reaches_nominal {
            has_animations |= entry.image.next_frame_in.is_some();
        }
        if !reaches_nominal
            || (entry.placeholder_row.is_none()
                && (entry.screen_row < 0
                    || entry.image.cell_fit.is_some()
                    || entry.image.cell_y_offset != 0))
            || (entry.placeholder_row.is_some() && animated)
        {
            has_pitch_sensitive_entries = true;
        }
        if reaches_nominal {
            visible.push(entry.image.clone());
        }
    }
    let sampler = (has_animations || has_pitch_sensitive_entries).then(|| {
        Arc::new(SnapshotImageSampler {
            nominal_pitch: row_pitch,
            cell_width: cell_size.0,
            viewport_cols: viewport.cols,
            has_animations,
            has_pitch_sensitive_entries,
            entries,
        })
    });
    (visible.into(), sampler)
}

pub(crate) fn visible_images(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_size: (u32, u32),
    row_pitch: f32,
    kitty_images: &KittyImageStore,
    now: Instant,
    layout: Option<screen::RenderedLayout>,
) -> impl Iterator<Item = VisibleImage> {
    let entries = collect_image_entries(
        screen,
        viewport,
        offset,
        cell_size,
        row_pitch,
        None,
        kitty_images,
        now,
        layout,
    );
    entries.into_iter().map(|entry| entry.image)
}

fn collect_image_entries(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    cell_size: (u32, u32),
    row_pitch: f32,
    min_render_pitch: Option<f32>,
    kitty_images: &KittyImageStore,
    now: Instant,
    layout: Option<screen::RenderedLayout>,
) -> Vec<SnapshotImageEntry> {
    let index = kitty_images.placement_index();
    let virtual_anchors =
        std::cell::LazyCell::new(|| virtual_placement_anchors(screen, viewport.cols, &index));
    let layout = layout.unwrap_or_else(|| {
        let active_rows = if screen.is_alternate || screen::page_memory_active(screen) {
            screen.grid.rows.len()
        } else {
            screen::active_block_rows_with_image_anchors(screen, viewport, &index, || {
                Some(&virtual_anchors)
            })
        };
        screen::RenderedLayout::from_active_rows(
            screen,
            viewport,
            viewport.rows,
            active_rows,
            offset,
        )
    });
    // Page memory draws active images in page coordinates without archive rows.
    let top = layout.view_top - (layout.archive_rows - image_active_rendered_base(screen));
    let bounds = (top, top + layout.visible_rows);
    let mut presentations = KittyPresentations {
        store: kitty_images,
        now,
        capture_playback: min_render_pitch.is_some(),
        by_image: HashMap::new(),
        animations: HashMap::new(),
    };
    let mut entries = capture_physical_image_entries(
        screen,
        cell_size,
        row_pitch,
        min_render_pitch,
        bounds,
        viewport.cols,
        &mut presentations,
        &index,
        || Some(&virtual_anchors),
    );
    append_unicode_placeholder_entries(
        &mut entries,
        screen,
        viewport.cols,
        bounds,
        cell_size,
        row_pitch,
        &mut presentations,
        &index,
    );
    entries.sort_by_key(|entry| visible_image_draw_order(&entry.image));
    entries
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
        .filter_map(PlacedImage::shared_kitty_image_id);
    let live = screen.images.values().flat_map(|image| {
        let parent = match image.relative_to.map(|relative| relative.parent) {
            Some(PlacementParent::Virtual(parent)) => Some(parent.image_id),
            _ => None,
        };
        image.shared_kitty_image_id().into_iter().chain(parent)
    });
    archived.chain(live)
}

struct KittyPresentations<'a> {
    store: &'a KittyImageStore,
    now: Instant,
    capture_playback: bool,
    by_image: HashMap<u32, Option<KittyPresentation<'a>>>,
    animations: HashMap<u32, Option<Arc<KittyAnimationSnapshot>>>,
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

    fn animation(
        &mut self,
        image_id: u32,
    ) -> Option<Arc<KittyAnimationSnapshot>> {
        if !self.capture_playback {
            return None;
        }
        self.animations
            .entry(image_id)
            .or_insert_with(|| self.store.animation_snapshot(image_id, self.now))
            .clone()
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

fn capture_physical_image_entries<'a>(
    screen: &Screen,
    cell_size: (u32, u32),
    row_pitch: f32,
    min_render_pitch: Option<f32>,
    (viewport_top, viewport_bottom): (usize, usize),
    viewport_cols: u32,
    presentations: &mut KittyPresentations<'_>,
    index: &KittyPlacementIndex,
    virtual_anchors: impl Fn() -> Option<&'a VirtualAnchors>,
) -> Vec<SnapshotImageEntry> {
    let mut entries = Vec::new();
    let viewport_width = viewport_cols as f32 * cell_size.0 as f32;
    let active_base = image_active_rendered_base(screen);
    let archived = (active_base != 0)
        .then(|| {
            screen
                .archive
                .image_candidates((viewport_top, viewport_bottom))
        })
        .into_iter()
        .flatten()
        .map(|(base, block, img)| (base, Some(block), &block.images, img));
    let active = screen
        .images
        .values()
        .map(|img| (active_base, None, &*screen.images, img));

    for (rendered_base, block, images, img) in archived.chain(active) {
        if img.display_width == 0 || img.display_height == 0 {
            continue;
        }
        let protocol = &img.kind;
        let Some((row, col)) = crate::screen::placement::positioned_anchor(
            img,
            images,
            index,
            &virtual_anchors,
            rendered_base,
        ) else {
            continue;
        };
        let rendered_row = rendered_base as i64 + row;
        let clip_bottom = block
            .filter(|_| img.relative_to.is_none())
            .map(|block| rendered_base + screen::command_block_rendered_rows_len(block))
            .into_iter()
            .chain(
                protocol
                    .clip_rows()
                    .map(|rows| rendered_base + img.row + rows),
            )
            .min();
        if rendered_row >= viewport_bottom as i64
            || clip_bottom
                .is_some_and(|bottom| bottom as i64 <= rendered_row.max(viewport_top as i64))
        {
            continue;
        }
        let screen_row = rendered_row - viewport_top as i64;
        let col = match block {
            Some(block) => image_screen_column(&block.grid.rows, row, col),
            None => active_image_screen_column(screen, rendered_base, row, col),
        };
        let bottom_row = clip_bottom.unwrap_or(viewport_bottom).min(viewport_bottom) - viewport_top;
        let cell_fit = protocol.render_fit(cell_size);
        let reaches = if let Some(min_pitch) = min_render_pitch {
            physical_image_may_reach_viewport(
                img,
                cell_fit,
                (screen_row, col),
                cell_size,
                row_pitch,
                min_pitch,
                viewport_width,
            )
        } else {
            physical_image_reaches_viewport(
                img,
                (screen_row, col),
                cell_size.0,
                row_pitch,
                (viewport_width, bottom_row as f32 * row_pitch),
            )
        };
        if !reaches {
            continue;
        }
        let (image, source_rect, id, kitty_pixel_revision, frame_index, next_frame_in, playback) =
            match protocol {
                PlacementKind::KittyShared {
                    image_id,
                    source_rect,
                    ..
                } => {
                    let Some(presentation) = presentations.get(image_id.get()) else {
                        continue;
                    };
                    let id =
                        physical_visible_image_id(image_id.get(), presentation.revision, img.id);
                    let decoded = presentation.image.clone();
                    let revision = presentation.revision;
                    let next = presentation.next_frame_in;
                    let playback = if next.is_some()
                        && let Some(animation) = presentations.animation(image_id.get())
                    {
                        ImagePlayback::Kitty {
                            animation,
                            identity: KittyPlaybackIdentity::Physical {
                                image_id: image_id.get(),
                                placement_id: img.id,
                            },
                        }
                    } else {
                        ImagePlayback::Static
                    };
                    (
                        decoded,
                        Some(*source_rect),
                        id,
                        Some(revision),
                        0,
                        next,
                        playback,
                    )
                }
                inline => {
                    let Some(pixels) = inline.inline_pixels() else {
                        continue;
                    };
                    let image = &pixels.image;
                    let elapsed = presentations.now.saturating_duration_since(img.placed_at);
                    let (frame_index, next_frame_in) = image.frame_timing(elapsed);
                    let source_rect = match inline {
                        PlacementKind::Sixel(_, geometry) if img.display_height < image.height => {
                            Some([0, geometry.clipped_top_px, image.width, img.display_height])
                        }
                        _ => None,
                    };
                    let playback = if next_frame_in.is_some() {
                        ImagePlayback::Inline {
                            placed_at: img.placed_at,
                        }
                    } else {
                        ImagePlayback::Static
                    };
                    (
                        image.clone(),
                        source_rect,
                        img.id,
                        None,
                        frame_index,
                        next_frame_in,
                        playback,
                    )
                }
            };
        entries.push(SnapshotImageEntry {
            image: VisibleImage {
                image,
                source_rect,
                name: img.name.clone(),
                id,
                placement_order: img.id,
                kitty_image_id: img.shared_kitty_image_id(),
                kitty_pixel_revision,
                screen_row: screen_row as i32,
                screen_col: col.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                clip_cell: None,
                clip_bottom_row: clip_bottom.map(|row| (row - viewport_top) as u32),
                cell_fit,
                cell_x_offset: img.cell_x_offset,
                cell_y_offset: img.cell_y_offset,
                clipped_top_px: protocol.clipped_top_px(),
                display_width: img.display_width,
                display_height: img.display_height,
                frame_index,
                next_frame_in,
                z_index: img.z_index,
            },
            screen_row,
            screen_col: col,
            bottom_row,
            placeholder_row: None,
            playback,
        });
    }
    entries
}

pub(crate) fn active_image_screen_column(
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

fn visible_image_pixel_rect(
    image: &VisibleImage,
    cell_width: u32,
    row_pitch: f32,
) -> (f32, f32, f32, f32) {
    let fitted = match image.cell_fit {
        Some(crate::ImageCellFit::Iterm(fit)) => {
            let [_, _, source_w, source_h] = image.source_bounds();
            fit.resized_rect(
                (source_w, source_h),
                (image.cell_y_offset, image.display_height),
                (cell_width as f32, row_pitch),
            )
            .map(|(x, y, width, height, crop)| (x, y, width, height - crop))
        }
        Some(fit @ crate::ImageCellFit::Kitty { .. }) => {
            let [_, _, source_w, source_h] = image.source_bounds();
            fit.kitty_rect((source_w, source_h), (cell_width as f32, row_pitch))
        }
        None => None,
    };
    fitted.unwrap_or((
        image.cell_x_offset as f32,
        image.cell_y_offset as f32,
        image.display_width as f32,
        image.display_height as f32,
    ))
}

fn rect_reaches_viewport(
    (x, y, width, height): (f32, f32, f32, f32),
    (screen_row, screen_col): (i64, i64),
    cell_width: u32,
    row_pitch: f32,
    (viewport_width, viewport_bottom): (f32, f32),
) -> bool {
    let left = screen_col as f32 * cell_width as f32 + x;
    let anchor_y = screen_row as f32 * row_pitch;
    // A trimmed fit can extend above its anchor, but that portion is cropped.
    left.max(0.0) < (left + width).min(viewport_width)
        && (anchor_y + y.max(0.0)).max(0.0) < (anchor_y + y + height).min(viewport_bottom)
}

fn visible_image_reaches_viewport(
    image: &VisibleImage,
    pos: (i64, i64),
    cell_width: u32,
    row_pitch: f32,
    viewport: (f32, f32),
) -> bool {
    rect_reaches_viewport(
        visible_image_pixel_rect(image, cell_width, row_pitch),
        pos,
        cell_width,
        row_pitch,
        viewport,
    )
}

/// Conservative reachability check across `[min_pitch, +inf)` so offscreen
/// scrollback images are discarded at capture time while placements visible at
/// any supported render pitch (including undersized panes with Find open) are
/// kept.
fn physical_image_may_reach_viewport(
    img: &PlacedImage,
    cell_fit: Option<crate::ImageCellFit>,
    (screen_row, screen_col): (i64, i64),
    cell_size: (u32, u32),
    _row_pitch: f32,
    min_pitch: f32,
    viewport_width: f32,
) -> bool {
    let cell_w = cell_size.0 as f32;
    match cell_fit {
        Some(crate::ImageCellFit::Kitty {
            columns,
            rows,
            x_offset,
            trimmed_rows,
            ..
        }) => {
            if columns > 0 {
                let left = screen_col as f32 * cell_w + x_offset as f32;
                let right = screen_col as f32 * cell_w + columns as f32 * cell_w;
                if left.max(0.0) >= right.min(viewport_width) {
                    return false;
                }
            }
            if screen_row >= 0 {
                return true;
            }
            if rows > 0 {
                screen_row + i64::from(rows.saturating_sub(trimmed_rows)) > 0
            } else {
                let (_, y, _, height) = img.pixel_rect(cell_size.0, min_pitch);
                y + height > (-screen_row) as f32 * min_pitch
            }
        }
        Some(crate::ImageCellFit::Iterm(fit)) => {
            if screen_row >= 0 {
                return true;
            }
            let (_, y, _, height) = img.pixel_rect(cell_size.0, cell_size.1.max(1) as f32);
            let reaches_by_pixels = y + height > (-screen_row) as f32 * min_pitch;
            fit.rows
                .is_some_and(|rows| screen_row + i64::from(rows) > 0)
                || reaches_by_pixels
        }
        None => {
            let left = screen_col as f32 * cell_w + img.cell_x_offset as f32;
            let right = left + img.display_width as f32;
            if left.max(0.0) >= right.min(viewport_width) {
                return false;
            }
            if screen_row >= 0 {
                return true;
            }
            (img.cell_y_offset as f32 + img.display_height as f32)
                > (-screen_row) as f32 * min_pitch
        }
    }
}

fn physical_image_reaches_viewport(
    image: &PlacedImage,
    pos: (i64, i64),
    cell_width: u32,
    row_pitch: f32,
    viewport: (f32, f32),
) -> bool {
    rect_reaches_viewport(
        image.pixel_rect(cell_width, row_pitch),
        pos,
        cell_width,
        row_pitch,
        viewport,
    )
}

fn placeholder_cell_intersects_rect(
    animated_rect: Option<(f32, f32, f32, f32)>,
    col: u32,
    cell_row: u32,
    image_screen_col: i32,
    cell_width: f32,
    row_pitch: f32,
) -> bool {
    animated_rect.is_some_and(|(x, y, width, height)| {
        let left = (col as i64 - i64::from(image_screen_col)) as f32 * cell_width;
        let top = cell_row as f32 * row_pitch;
        x.max(left) < (x + width).min(left + cell_width)
            && y.max(top) < (y + height).min(top + row_pitch)
    })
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
        let Some(summary) = placeholder_summary(screen, row) else {
            continue;
        };
        // Even clipped or out-of-range cells can protect image data.
        for run in &summary.runs {
            let identity = run.cell.identity();
            if previous.replace(identity) != Some(identity) {
                visit(identity);
            }
        }
    }
}

fn append_unicode_placeholder_entries(
    entries: &mut Vec<SnapshotImageEntry>,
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
        append_unicode_placeholder_entries_from_rows(
            entries,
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

fn append_unicode_placeholder_entries_from_rows<'a>(
    entries: &mut Vec<SnapshotImageEntry>,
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
        if !row.may_have_kitty_placeholder() {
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
                let playback = if let Some(animation) = &image.animation {
                    ImagePlayback::Kitty {
                        animation: Arc::clone(animation),
                        identity: KittyPlaybackIdentity::Virtual {
                            image_id,
                            placement_generation: placement.generation,
                            placement_id: placement.placement_id,
                        },
                    }
                } else {
                    ImagePlayback::Static
                };
                let cell_width = cell_size.0 as f32;
                let animated_rect = piece.next_frame_in.and_then(|_| {
                    let [_, _, width, height] = piece.source_bounds();
                    piece
                        .cell_fit?
                        .kitty_rect((width, height), (cell_width, row_pitch))
                });
                for col in clip_col..(clip_col + column_scale).min(viewport_cols) {
                    let next_frame_in = piece.next_frame_in.filter(|_| {
                        placeholder_cell_intersects_rect(
                            animated_rect,
                            col,
                            cell.row,
                            piece.screen_col,
                            cell_width,
                            row_pitch,
                        )
                    });
                    let piece_row = i64::from(piece.screen_row);
                    let piece_col = i64::from(piece.screen_col);
                    entries.push(SnapshotImageEntry {
                        image: VisibleImage {
                            clip_cell: Some((screen_row as u32, col)),
                            next_frame_in,
                            ..piece.clone()
                        },
                        screen_row: piece_row,
                        screen_col: piece_col,
                        bottom_row: 0,
                        placeholder_row: Some(cell.row),
                        playback: playback.clone(),
                    });
                }
            },
        );
    }
}

fn command_blocks_rendered_for_images(screen: &Screen) -> bool {
    !screen.archive.blocks().is_empty() && !screen::page_memory_active(screen)
}

pub(crate) fn image_active_rendered_base(screen: &Screen) -> usize {
    if !command_blocks_rendered_for_images(screen) {
        return 0;
    }
    screen.archive.rendered_rows()
}

pub(crate) fn virtual_placement_anchors(
    screen: &Screen,
    cols: u32,
    index: &KittyPlacementIndex,
) -> VirtualAnchors {
    virtual_placement_anchors_with_pending(screen, cols, index, std::iter::empty())
}

pub(crate) fn virtual_placement_anchors_with_pending(
    screen: &Screen,
    cols: u32,
    index: &KittyPlacementIndex,
    pending: impl Iterator<Item = VirtualParent>,
) -> VirtualAnchors {
    let parents = screen
        .images
        .values()
        .filter_map(|image| match image.relative_to?.parent {
            PlacementParent::Virtual(parent) => Some(parent),
            PlacementParent::Physical(_) => None,
        });
    virtual_placement_anchors_for(screen, cols, index, parents.chain(pending))
}

fn virtual_placement_anchors_for(
    screen: &Screen,
    cols: u32,
    index: &KittyPlacementIndex,
    parents: impl Iterator<Item = VirtualParent>,
) -> VirtualAnchors {
    if !index.has_virtual_placements() {
        return VirtualAnchors::new();
    }
    let wanted: HashSet<_> = parents.collect();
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
struct KittyPlaceholderSummary {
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

/// The summary moves with the row and is dropped when the row is evicted.
#[derive(Debug, Default)]
pub(crate) struct PlaceholderRowCache {
    summary: Mutex<Option<KittyPlaceholderSummary>>,
}

impl Clone for PlaceholderRowCache {
    fn clone(&self) -> Self {
        // A copied row can have different cells or a different palette.
        Self::default()
    }
}

impl PlaceholderRowCache {
    pub(crate) fn invalidate(&mut self) {
        *self.summary.get_mut() = None;
    }
}

fn placeholder_summary<'a>(
    screen: &Screen,
    row: &'a Row,
) -> Option<MappedMutexGuard<'a, KittyPlaceholderSummary>> {
    let mut summary = row.placeholder_cache.as_ref()?.summary.lock();
    #[cfg(test)]
    ROW_VISITS.set(ROW_VISITS.get() + 1);
    if summary
        .as_ref()
        .is_none_or(|cached| cached.palette_generation != screen.palette_generation)
    {
        *summary = Some(scan_placeholder_row(screen, row));
    }
    Some(MutexGuard::map(summary, |summary| {
        summary.as_mut().unwrap()
    }))
}

fn scan_placeholder_row(
    screen: &Screen,
    row: &Row,
) -> KittyPlaceholderSummary {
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
    KittyPlaceholderSummary {
        palette_generation: screen.palette_generation,
        runs: runs.into_boxed_slice(),
        anchors: None,
    }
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
            let Some(mut summary) = placeholder_summary(self.screen, row) else {
                continue;
            };
            for (&parent, &(top, left)) in self.row_anchors(&mut summary, cols) {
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

fn visit_resolved_placeholders<'a>(
    screen: &Screen,
    row: &Row,
    cols: u32,
    index: &'a KittyPlacementIndex,
    resolved: &mut PlaceholderLookup<'a>,
    mut visit: impl FnMut(usize, &PlaceholderCell, &image41::kitty::KittyVirtualPlacement),
) {
    let Some(summary) = placeholder_summary(screen, row) else {
        return;
    };
    for run in &summary.runs {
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

    let image_id_low = placeholder_color_id(screen, row.meta[col].fg_index(), row.meta[col].fg);
    let placement_id = row.meta[col]
        .underline_color
        .map(|color| placeholder_color_id(screen, row.meta[col].underline_index(), color));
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
    layout: crate::graphics::layout::ImageLayout,
    next_frame_in: Option<std::time::Duration>,
    animation: Option<Arc<KittyAnimationSnapshot>>,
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
    let image = presentation.image.clone();
    let revision = presentation.revision;
    let next_frame_in = presentation.next_frame_in;
    let [_, _, width, height] = image41::kitty::source_rect(&image, source_rect);
    let layout = crate::graphics::layout::kitty_image_layout(
        (width, height),
        (placement.columns, placement.rows),
        cell_size,
        (placement.cell_x_offset, placement.cell_y_offset),
    )?;
    let animation = next_frame_in.and_then(|_| presentations.animation(image_id));
    Some(VirtualImage {
        source: image,
        source_rect,
        id: virtual_visible_image_id(
            image_id,
            revision,
            placement.generation,
            placement.placement_id,
        ),
        layout,
        pixel_revision: revision,
        next_frame_in,
        animation,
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::navigation::rendered_view_top;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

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
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.inner.viewport_offset(),
            term.inner.cell_height(),
            term.inner.cell_width(),
            &term.inner.pane.images.kitty_images,
            &term.inner.pane.colors.palette,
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
                crate::view::cursor_viewport_row(&term.pane.active, &term.pane.viewport) as i32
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

        assert!(!term.pane.active.images.contains_key(&image_id));
        assert!(
            term.pane.active.archive.blocks()[0]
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

        let viewport = term.inner.pane.viewport;
        crate::view::scroll_viewport_up(
            &term.inner.pane.active,
            &viewport,
            &mut term.inner.view.viewport_offset,
            2,
        );
        let images = term_visible_images(&term);
        let image = images
            .iter()
            .find(|image| image.id == image_id)
            .expect("completed block image visible after scrolling back");
        assert_eq!(image.screen_row, 0);
    }

    #[test]
    fn archived_relative_image_can_reach_a_viewport_beyond_its_block() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"old");
        let parent = place_test_image(&mut term, 0, 0, 16);
        let child = place_test_image(&mut term, 0, 0, 16);
        term.pane.active.images.get_mut(&child).unwrap().relative_to =
            Some(crate::screen::placement::RelativePlacement {
                parent: PlacementParent::Physical(parent),
                row_offset: 0,
                col_offset: 1,
            });
        term.process(b"\x1b]133;A\x07new\r\n1\r\n2\r\n3");
        assert_eq!(term.pane.active.archive.rendered_rows(), 2);
        assert_eq!(
            rendered_view_top(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                4
            ),
            2
        );
        assert_eq!(
            term.pane
                .active
                .archive
                .image_candidates((2, 6))
                .map(|(_, _, image)| image.id)
                .collect::<Vec<_>>(),
            [child],
        );
        let images = crate::view::visible_image_sources_at_pitch(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            6.0,
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect::<Vec<_>>();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, child);
        assert_eq!((images[0].screen_row, images[0].screen_col), (-2, 1));
        assert_eq!(images[0].clip_bottom_row, None);
        assert_eq!(
            term.pane
                .active
                .archive
                .image_candidates((0, 4))
                .map(|(_, _, image)| image.id)
                .collect::<Vec<_>>(),
            [parent, child],
        );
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
                term.viewport_offset(),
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
        assert!(!term.pane.active.archive.has_images());
        let animated = place_test_image(&mut term, 0, 0, 16);
        place_test_image(&mut term, 0, 0, 16);
        let frame_delay = Duration::from_millis(100);
        let now = Instant::now();
        let animated_placement = term.pane.active.images.get_mut(&animated).unwrap();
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
            .pane
            .active
            .inline_image_budget
            .retain(image, usize::MAX)
            .unwrap();
        term.pane.active.images.get_mut(&animated).unwrap().kind =
            PlacementKind::TestInline(replacement);
        term.process(b"\x1b]133;A\x07new\r\n1\r\n2\r\n3");
        assert!(term.pane.active.archive.has_images());
        assert_eq!(term.pane.active.archive.blocks()[0].grid.rows.len(), 3);
        assert!(
            term.pane.active.archive.blocks()[0]
                .images
                .contains_key(&animated)
        );
        assert_eq!(
            rendered_view_top(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                4
            ),
            4
        );
        let images = |term: &TestTerm, pitch, sampled_at| {
            crate::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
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
        for images in term.pane.active.archive.images_mut() {
            images.clear();
        }
        assert!(!term.pane.active.archive.has_images());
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
    fn live_placeholder_rows_keep_their_summaries_above_4096_rows() {
        const ROWS: usize = 4200;
        let mut term = TestTerm::new(8, 4, ROWS as u32, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=1,U=1,c=1,r=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[38;5;42m");
        term.process("\u{10EEEE}\r\n".repeat(ROWS - 1).as_bytes());
        term.process("\u{10EEEE}\x1b[0m".as_bytes());
        let references =
            |term: &TestTerm| referenced_kitty_image_ids(term.active(), term.kitty_images());

        CELLS_SCANNED.set(0);
        assert!(references(&term).contains(&42));
        assert_eq!(CELLS_SCANNED.replace(0), ROWS * 8);
        for _ in 0..2 {
            assert!(references(&term).contains(&42));
            assert_eq!(CELLS_SCANNED.get(), 0);
        }

        term.process(b"\rX");
        assert!(references(&term).contains(&42));
        assert_eq!(CELLS_SCANNED.replace(0), 8);

        term.set_scrollback_policy(0);
        assert!(references(&term).contains(&42));
        assert_eq!(CELLS_SCANNED.get(), 0);
        term.process(b"\x1b[2J");
        assert!(!references(&term).contains(&42));
        assert_eq!(CELLS_SCANNED.get(), 0);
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
        use image41::kitty::AnimationControlParams;
        use image41::kitty::AnimationPlayback;
        use image41::kitty::FrameTransmitParams;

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
        let store = &mut term.inner.pane.images.kitty_images;
        store
            .transmit_frame(
                42,
                &FrameTransmitParams {
                    gap_ms: 200,
                    ..Default::default()
                },
                image41::DecodedImage::single_frame(1, 1, vec![0, 255, 0, 255]),
                usize::MAX,
                now,
            )
            .unwrap();
        store
            .control_animation(
                42,
                &AnimationControlParams {
                    playback: AnimationPlayback::Running,
                    timed_frame: 1,
                    gap_ms: 100,
                    ..Default::default()
                },
                now,
            )
            .unwrap();

        let sample = |elapsed_ms| {
            visible_images(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                (8, 16),
                16.0,
                term.kitty_images(),
                now + Duration::from_millis(elapsed_ms),
                None,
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
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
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
            let index = term.pane.active.kitty_placements.read();
            let mut scan = PlaceholderScan::new(&index, &term.pane.active);
            term.pane
                .active
                .archive
                .kitty_anchors(cols, &mut scan, &wanted)
                .get(&parent)
                .copied()
        };

        term.process(b"old\x1b]133;A\x07");
        assert_eq!(term.pane.active.archive.rendered_rows(), 2);
        assert_eq!(anchor(&term, 10), None);

        // Use the default foreground so a palette change changes the image ID
        // encoded in the archived placeholder.
        term.process(b"\x1b]10;#00002a\x07");
        term.process("0123456789\r\n\x1b[58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07live");
        assert_eq!(term.pane.active.archive.rendered_rows(), 5);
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
        assert_eq!(term.pane.active.archive.rendered_rows(), 6);
        assert_eq!(anchor(&term, 5), Some((4, 0)));
        assert!(referenced(&term));

        term.set_scrollback_policy(0);
        assert_eq!(term.pane.active.archive.row_base(), 2);
        assert_eq!(term.pane.active.archive.rendered_rows(), 4);
        assert_eq!(anchor(&term, 5), Some((2, 0)));
        assert!(referenced(&term));

        term.process(b"\x1b[3J");
        assert_eq!(term.pane.active.archive.rendered_rows(), 0);
        assert_eq!(anchor(&term, 5), None);
        assert!(!referenced(&term));
    }
}
