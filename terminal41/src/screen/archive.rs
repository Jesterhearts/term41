use std::collections::BTreeMap;
use std::collections::HashSet;
use std::time::Duration;

use parking_lot::Mutex;

use super::grid;
use super::grid::Grid;
use super::palette_sync::PaletteColorRemap;
use crate::image::PlacedImage;
use crate::image::VirtualAnchors;
use crate::image::VirtualParent;
use crate::image::restore_image_positions;
use crate::image::track_image_positions;
use crate::lifecycle_ops::PlaceholderScan;

#[derive(Debug)]
pub(crate) struct CommandBlock {
    pub grid: Grid,
    pub images: BTreeMap<u64, PlacedImage>,
    pub duration: Option<Duration>,
    pub(crate) prompt_markers: Vec<(usize, Option<i32>)>,
}

pub(crate) fn command_block_rendered_rows_len(block: &CommandBlock) -> usize {
    block.grid.rows.len()
}

/// Completed primary-screen command blocks. The writable block lives on the
/// screen; alternate screens keep an empty archive.
#[derive(Debug, Default)]
pub(crate) struct CommandArchive {
    blocks: Vec<CommandBlock>,
    /// Sum of retained block heights, including one separator per block.
    rendered_rows: usize,
    /// Document row of the first retained block. Advance it on eviction so
    /// surviving rows keep the identities used by selections and search.
    row_base: u64,
    kitty_anchors: Mutex<Option<ArchivedKittyAnchors>>,
}

#[derive(Debug)]
struct ArchivedKittyAnchors {
    revision: u64,
    cols: u32,
    anchors: VirtualAnchors,
}

impl CommandArchive {
    pub(crate) fn blocks(&self) -> &[CommandBlock] {
        &self.blocks
    }

    pub(crate) fn rendered_rows(&self) -> usize {
        self.rendered_rows
    }

    pub(crate) fn row_base(&self) -> u64 {
        self.row_base
    }

    pub(super) fn append(
        &mut self,
        grid: Grid,
        images: BTreeMap<u64, PlacedImage>,
        duration: Option<Duration>,
    ) {
        let prompt_markers = command_block_prompt_markers(&grid);
        let block = CommandBlock {
            grid,
            images,
            duration,
            prompt_markers,
        };
        self.rendered_rows += command_block_rendered_rows_len(&block) + 1;
        self.blocks.push(block);
        *self.kitty_anchors.get_mut() = None;
    }

    /// Evict only blocks whose successors and the active grid already fill
    /// the row budget. Evicting as soon as the budget is exceeded can discard
    /// an entire command to reclaim just a few rows.
    pub(super) fn trim(
        &mut self,
        active_rows: usize,
        max_rows: usize,
    ) -> bool {
        let mut retained = self.rendered_rows + active_rows;
        let mut evicted_blocks = 0;
        let mut evicted_rows = 0;
        for block in &self.blocks {
            let block_rows = command_block_rendered_rows_len(block) + 1;
            if retained.saturating_sub(block_rows) < max_rows {
                break;
            }
            retained -= block_rows;
            evicted_rows += block_rows;
            evicted_blocks += 1;
        }
        if evicted_blocks == 0 {
            return false;
        }
        self.blocks.drain(..evicted_blocks);
        self.rendered_rows -= evicted_rows;
        self.row_base += evicted_rows as u64;
        *self.kitty_anchors.get_mut() = None;
        true
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.rendered_rows = 0;
        *self.kitty_anchors.get_mut() = None;
    }

    pub(super) fn erase_unfit_sized_text(
        &mut self,
        new_rows: u32,
    ) {
        *self.kitty_anchors.get_mut() = None;
        for block in &mut self.blocks {
            grid::sized::erase_outside_size(&mut block.grid, usize::MAX, new_rows);
        }
    }

    pub(super) fn reflow(
        &mut self,
        new_cols: u32,
        mut old_top: Option<usize>,
    ) -> Option<usize> {
        *self.kitty_anchors.get_mut() = None;
        let mut completed_rows = 0;
        let mut new_top = None;
        for block in &mut self.blocks {
            let old_rows = command_block_rendered_rows_len(block);
            let row_here = old_top.filter(|&row| row <= old_rows);
            let mut positions: Vec<_> = row_here
                .filter(|&row| row < old_rows)
                .map(|row| grid::ReflowPosition { row, col: 0 })
                .into_iter()
                .collect();
            let image_start = positions.len();
            let ids = track_image_positions(&block.images, &mut positions);
            grid::reflow_rows(&mut block.grid, new_cols, &mut positions, usize::MAX);
            block.prompt_markers = command_block_prompt_markers(&block.grid);
            restore_image_positions(
                &block.grid,
                ids,
                &positions[image_start..],
                0,
                &mut block.images,
            );
            let new_rows = command_block_rendered_rows_len(block);
            if row_here.is_some() {
                let row = positions[..image_start]
                    .first()
                    .map_or(new_rows, |position| position.row);
                new_top = Some(completed_rows + row);
            }
            old_top = old_top.and_then(|row| row.checked_sub(old_rows + 1));
            completed_rows += new_rows + 1;
        }
        self.rendered_rows = completed_rows;
        new_top
    }

    pub(super) fn remap_palette(
        &mut self,
        remap: &PaletteColorRemap<'_>,
    ) {
        *self.kitty_anchors.get_mut() = None;
        for block in &mut self.blocks {
            remap.remap_archived_grid(&mut block.grid);
        }
    }

    /// Physical image changes do not affect Unicode placeholders in the grid.
    pub(crate) fn images_mut(
        &mut self
    ) -> impl DoubleEndedIterator<Item = &mut BTreeMap<u64, PlacedImage>> {
        self.blocks.iter_mut().map(|block| &mut block.images)
    }

    pub(crate) fn kitty_anchors(
        &self,
        cols: u32,
        scan: &mut PlaceholderScan<'_>,
        wanted: &HashSet<VirtualParent>,
    ) -> VirtualAnchors {
        let revision = scan.virtual_revision();
        let mut cache = self.kitty_anchors.lock();
        if cache
            .as_ref()
            .is_none_or(|cached| cached.revision != revision || cached.cols != cols)
        {
            // Cache one origin per virtual placement, not per cell. Later
            // callers can ask for a different subset without scanning again.
            let mut anchors = VirtualAnchors::new();
            let mut rendered_rows = 0;
            for block in &self.blocks {
                scan.collect_anchors(&mut anchors, cols, rendered_rows, &block.grid.rows, None);
                rendered_rows += command_block_rendered_rows_len(block) + 1;
            }
            *cache = Some(ArchivedKittyAnchors {
                revision,
                cols,
                anchors,
            });
        }
        let cached = cache.as_ref().unwrap();
        wanted
            .iter()
            .filter_map(|parent| cached.anchors.get(parent).map(|&anchor| (*parent, anchor)))
            .collect()
    }
}

fn command_block_prompt_markers(grid: &Grid) -> Vec<(usize, Option<i32>)> {
    grid.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.prompt_start)
        .map(|(index, row)| (index, row.exit_status))
        .collect()
}
