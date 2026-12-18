use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;

use super::grid;
use super::grid::Grid;
use super::grid::ReflowPosition;
use super::palette_sync::PaletteColorRemap;
use super::resize::reflow_archived_grid;
use crate::image::PlacedImage;
use crate::image::VirtualAnchors;
use crate::image::VirtualParent;
use crate::lifecycle_ops::PlaceholderScan;
use crate::selection::Selection;
use crate::selection::SelectionMode;

#[derive(Debug)]
pub(crate) struct CommandBlock {
    // Absolute starts survive front eviction. Width reflow recomputes them.
    base: u64,
    pub grid: Grid,
    pub images: BTreeMap<u64, PlacedImage>,
    pub duration: Option<Duration>,
    /// Exclusive output end in block-local coordinates.
    pub finished: Option<ReflowPosition>,
    pub(crate) prompt_markers: Vec<(usize, Option<i32>)>,
}

pub(crate) fn command_block_rendered_rows_len(block: &CommandBlock) -> usize {
    block.grid.rows.len()
}

/// Completed primary-screen command blocks. The writable block lives on the
/// screen; alternate screens keep an empty archive.
#[derive(Debug, Default)]
pub(crate) struct CommandArchive {
    blocks: VecDeque<CommandBlock>,
    // Avoid scanning every completed command on each text-only publication.
    has_images: OnceLock<bool>,
    /// Sum of retained block heights, including one separator per block.
    rendered_rows: usize,
    /// Document row of the first retained block. Advance it on eviction so
    /// surviving rows keep the identities used by selections and search.
    row_base: u64,
    kitty_anchors: Mutex<Option<ArchivedKittyAnchors>>,
    /// Resizing can erase text without changing archived row identities.
    watched_selection: Option<Selection>,
    selection_text_changed: bool,
}

#[derive(Debug)]
struct ArchivedKittyAnchors {
    revision: u64,
    cols: u32,
    anchors: VirtualAnchors,
}

impl CommandArchive {
    pub(crate) fn has_images(&self) -> bool {
        *self
            .has_images
            .get_or_init(|| self.blocks.iter().any(|block| !block.images.is_empty()))
    }

    pub(crate) fn blocks(&self) -> &VecDeque<CommandBlock> {
        &self.blocks
    }

    /// Start with the block containing `row` (including its separator), or
    /// the first retained block if `row` was evicted.
    pub(crate) fn blocks_from(
        &self,
        row: u64,
    ) -> impl Iterator<Item = (u64, &CommandBlock)> {
        let first = if row >= self.row_base + self.rendered_rows as u64 {
            self.blocks.len()
        } else if row <= self.row_base {
            0
        } else {
            self.blocks.partition_point(|block| block.base <= row) - 1
        };
        self.blocks.range(first..).map(|block| (block.base, block))
    }

    pub(crate) fn blocks_through(
        &self,
        row: u64,
    ) -> impl DoubleEndedIterator<Item = (u64, &CommandBlock)> {
        let end = self.blocks.partition_point(|block| block.base <= row);
        self.blocks.range(..end).map(|block| (block.base, block))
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
        finished: Option<ReflowPosition>,
    ) {
        let prompt_markers = command_block_prompt_markers(&grid);
        if !images.is_empty() {
            self.has_images = OnceLock::from(true);
        }
        let block = CommandBlock {
            base: self.row_base + self.rendered_rows as u64,
            grid,
            images,
            duration,
            finished,
            prompt_markers,
        };
        self.rendered_rows += command_block_rendered_rows_len(&block) + 1;
        self.blocks.push_back(block);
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
        if self
            .blocks
            .drain(..evicted_blocks)
            .any(|block| !block.images.is_empty())
        {
            self.has_images.take();
        }
        self.rendered_rows -= evicted_rows;
        self.row_base += evicted_rows as u64;
        *self.kitty_anchors.get_mut() = None;
        true
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.has_images.take();
        self.rendered_rows = 0;
        *self.kitty_anchors.get_mut() = None;
    }

    pub(crate) fn watch_selection(
        &mut self,
        selection: Option<&Selection>,
    ) {
        self.watched_selection = selection
            .filter(|selection| selection.rendered && !selection.is_empty())
            .cloned();
        self.selection_text_changed = false;
    }

    pub(crate) fn selection_text_changed(&mut self) -> bool {
        std::mem::take(&mut self.selection_text_changed)
    }

    pub(super) fn erase_unfit_sized_text(
        &mut self,
        new_rows: u32,
    ) {
        *self.kitty_anchors.get_mut() = None;
        let mut base = self.row_base;
        for block in &mut self.blocks {
            self.selection_text_changed |= self
                .watched_selection
                .as_ref()
                .is_some_and(|selection| selects_unfit_text(block, base, selection, new_rows));
            grid::sized::erase_outside_size(&mut block.grid, usize::MAX, new_rows);
            base += command_block_rendered_rows_len(block) as u64 + 1;
        }
    }

    pub(super) fn reflow(
        &mut self,
        new_cols: u32,
        active_rows: usize,
        max_rows: usize,
        old_top: Option<usize>,
    ) -> Option<usize> {
        *self.kitty_anchors.get_mut() = None;
        self.has_images.take();
        let old_top = old_top.map(|row| self.row_base + row as u64);
        let remaining_budget = max_rows.saturating_sub(active_rows);
        let mut completed_rows = 0;
        let mut first = self.blocks.len();
        let mut new_base = self.row_base + self.rendered_rows as u64;
        let mut top_from_end = None;
        // Once the newer blocks fill the budget, the ordinary whole-block
        // eviction rule would discard every older block. Skip reflowing them.
        // The block that crosses the budget can contribute at most one more
        // screen-plus-scrollback budget of text rows and its separator.
        for block in self.blocks.iter_mut().rev() {
            if completed_rows >= remaining_budget {
                break;
            }
            let old_rows = command_block_rendered_rows_len(block);
            let row_here = old_top
                .and_then(|row| row.checked_sub(block.base))
                .filter(|&row| row <= old_rows as u64)
                .map(|row| row as usize);
            let reading_row = row_here.filter(|&row| row < old_rows);
            let popped_before = block.grid.total_popped;
            let mapped_row = reflow_archived_grid(
                &mut block.grid,
                &mut block.images,
                new_cols,
                max_rows,
                reading_row,
                &mut block.finished,
            );
            let popped = block.grid.total_popped - popped_before;
            // A marker on an evicted row no longer points to retained text.
            block.prompt_markers = command_block_prompt_markers(&block.grid);
            let new_rows = command_block_rendered_rows_len(block);
            completed_rows += new_rows + 1;
            if row_here.is_some() {
                // The separator follows the block's last row at either width.
                top_from_end = Some(completed_rows - mapped_row.unwrap_or(new_rows).min(new_rows));
            }
            first -= 1;
            new_base = block.base + popped as u64;
        }
        self.blocks.drain(..first);
        self.row_base = new_base;
        let mut base = new_base;
        for block in &mut self.blocks {
            block.base = base;
            base += command_block_rendered_rows_len(block) as u64 + 1;
        }
        self.rendered_rows = completed_rows;
        // A view into an evicted block moves to the oldest retained row.
        old_top.map(|_| top_from_end.map_or(0, |distance| completed_rows - distance))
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
        self.has_images.take();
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

fn selects_unfit_text(
    block: &CommandBlock,
    base: u64,
    selection: &Selection,
    new_rows: u32,
) -> bool {
    let (start, end) = selection.ordered();
    let first = start.row.saturating_sub(base);
    let stop = end
        .row
        .saturating_add(1)
        .saturating_sub(base)
        .min(command_block_rendered_rows_len(block) as u64);
    (first..stop).any(|local| {
        let row = base + local;
        let mut columns = 0..usize::MAX;
        if selection.mode != SelectionMode::Line {
            if row == start.row {
                columns.start = start.col as usize;
            }
            if row == end.row {
                columns.end = (end.col as usize).saturating_add(1);
            }
        }
        block.grid.rows[local as usize]
            .sized_text
            .iter()
            .any(|slice| {
                slice.row_offset == 0
                    && u32::from(slice.size.rows()) > new_rows
                    && slice.intersects(&columns)
            })
    })
}

fn command_block_prompt_markers(grid: &Grid) -> Vec<(usize, Option<i32>)> {
    grid.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.prompt_start)
        .map(|(index, row)| (index, row.exit_status))
        .collect()
}
