use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;

use super::grid;
use super::grid::Grid;
use super::grid::ReflowPosition;
use super::resize::reflow_archived_grid;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::VirtualAnchors;
use crate::screen::placement::VirtualParent;
use crate::screen::placement::screen_images::BlockPlaceholderIdentities;
use crate::screen::placement::screen_images::PlaceholderScan;

/// Completed rows retain only the state needed by reflow.
#[derive(Debug)]
pub(crate) struct ArchivedGrid {
    pub rows: VecDeque<crate::Row>,
    pub total_popped: usize,
    last_popped_wrapped: bool,
    default_fg: palette::Srgb<u8>,
    default_fg_source: crate::ColorSource,
    pub(crate) default_bg: palette::Srgb<u8>,
    pub(crate) default_bg_source: crate::ColorSource,
}

impl From<Grid> for ArchivedGrid {
    fn from(grid: Grid) -> Self {
        Self {
            rows: grid.rows.into_deque(),
            total_popped: grid.total_popped,
            last_popped_wrapped: grid.last_popped_wrapped,
            default_fg: grid.default_fg,
            default_fg_source: grid.default_fg_source,
            default_bg: grid.default_bg,
            default_bg_source: grid.default_bg_source,
        }
    }
}

impl ArchivedGrid {
    fn take_grid(&mut self) -> Grid {
        Grid {
            rows: std::mem::take(&mut self.rows).into(),
            scrollback_limit: 0,
            total_popped: self.total_popped,
            last_popped_wrapped: self.last_popped_wrapped,
            default_fg: self.default_fg,
            default_fg_source: self.default_fg_source,
            default_bg: self.default_bg,
            default_bg_source: self.default_bg_source,
            edits: Default::default(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct CommandBlock {
    // Absolute starts survive front eviction. Width reflow recomputes them.
    base: u64,
    pub grid: ArchivedGrid,
    pub images: BTreeMap<u64, PlacedImage>,
    pub duration: Option<Duration>,
    pub observed_command: Option<ArchivedObservedCommand>,
    /// Exclusive output end in block-local coordinates.
    pub finished: Option<ReflowPosition>,
    pub(crate) prompt_markers: Vec<(usize, Option<i32>)>,
    pub(crate) placeholders: Mutex<Option<Box<BlockPlaceholderIdentities>>>,
}

#[derive(Debug)]
pub(crate) struct ArchivedObservedCommand {
    pub prompt_row: usize,
    pub capture: ObservedCommand,
}

/// Trust level of command cells captured at command start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedCommandTrust {
    /// Unauthenticated prompt, hidden cells, or blank text.
    Unverified,
    /// Authenticated visible text that cannot be safely pasted for rerun.
    VerifiedDisplayOnly,
    /// Authenticated visible text that is also safe to paste for rerun.
    Rerunnable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedCommand {
    pub(crate) text: Option<String>,
    pub(crate) trust: ObservedCommandTrust,
}

impl ObservedCommand {
    pub(crate) fn verified_text(&self) -> Option<&str> {
        matches!(
            self.trust,
            ObservedCommandTrust::VerifiedDisplayOnly | ObservedCommandTrust::Rerunnable
        )
        .then_some(self.text.as_deref())
        .flatten()
    }

    pub(crate) fn rerun_text(&self) -> Option<&str> {
        (self.trust == ObservedCommandTrust::Rerunnable)
            .then_some(self.text.as_deref())
            .flatten()
    }
}

pub(crate) fn command_block_rendered_rows_len(block: &CommandBlock) -> usize {
    block.grid.rows.len()
}

/// Completed primary-screen command blocks. The writable block lives on the
/// screen; alternate screens keep an empty archive.
#[derive(Debug, Default)]
pub(crate) struct CommandArchive {
    blocks: VecDeque<CommandBlock>,
    // Block numbers survive front eviction. A block can still be listed
    // after its last image or placeholder is erased.
    first_block: usize,
    image_blocks: VecDeque<usize>,
    relative_images: VecDeque<(usize, u64)>,
    placeholder_blocks: VecDeque<usize>,
    has_images: OnceLock<bool>,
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
    /// A second prompt hook can archive the command before our finish arrives.
    /// Match by ID because resize can move the row and eviction can remove it.
    pub(crate) fn finish_last_prompt(
        &mut self,
        id: u64,
        exit: i32,
        duration: Duration,
    ) {
        let Some(block) = self.blocks.back_mut() else {
            return;
        };
        for (index, status) in &mut block.prompt_markers {
            let Some(mut prompt) = block.grid.rows[*index].marks.authenticated_prompt else {
                continue;
            };
            if prompt.id == id && prompt.exit_status.is_none() {
                prompt.exit_status = Some(exit);
                let row = &mut block.grid.rows[*index];
                row.marks.authenticated_prompt = Some(prompt);
                row.marks.exit_status = Some(exit);
                *status = Some(exit);
                block.duration = Some(duration);
                return;
            }
        }
    }

    pub(crate) fn has_images(&self) -> bool {
        *self
            .has_images
            .get_or_init(|| self.blocks_with_images().next().is_some())
    }

    pub(crate) fn blocks(&self) -> &VecDeque<CommandBlock> {
        &self.blocks
    }

    pub(crate) fn blocks_with_images(
        &self
    ) -> impl DoubleEndedIterator<Item = (usize, &CommandBlock)> {
        self.indexed_blocks(self.image_blocks.iter())
            .filter(|(_, block)| !block.images.is_empty())
    }

    pub(crate) fn image_candidates(
        &self,
        (top, bottom): (usize, usize),
    ) -> impl Iterator<Item = (usize, &CommandBlock, &PlacedImage)> {
        let top = self.row_base + top as u64;
        let bottom = self.row_base + bottom as u64;
        let block_at = move |number: usize| &self.blocks[number - self.first_block];
        let before_top = |number| {
            let block = block_at(number);
            block.base + command_block_rendered_rows_len(block) as u64 <= top
        };
        let before_bottom = |number| block_at(number).base < bottom;
        let image_start = self
            .image_blocks
            .partition_point(|&number| before_top(number));
        let image_end = self
            .image_blocks
            .partition_point(|&number| before_bottom(number));
        let in_view = self
            .indexed_blocks(self.image_blocks.range(image_start..image_end))
            .flat_map(|(base, block)| block.images.values().map(move |image| (base, block, image)));

        // Only relative placements can escape their block's clipping bounds.
        let relative_start = self
            .relative_images
            .partition_point(|&(number, _)| before_top(number));
        let relative_end = self
            .relative_images
            .partition_point(|&(number, _)| before_bottom(number));
        let outside_view = self
            .relative_images
            .range(..relative_start)
            .chain(self.relative_images.range(relative_end..))
            .filter_map(move |&(number, id)| {
                let block = block_at(number);
                let image = block.images.get(&id)?;
                Some(((block.base - self.row_base) as usize, block, image))
            });
        in_view.chain(outside_view)
    }

    pub(crate) fn blocks_with_placeholders(&self) -> impl Iterator<Item = (usize, &CommandBlock)> {
        self.indexed_blocks(self.placeholder_blocks.iter())
    }

    pub(crate) fn blocks_with_placeholders_from(
        &self,
        row: usize,
    ) -> impl Iterator<Item = (usize, &CommandBlock)> {
        let row = self.row_base + row as u64;
        let start = self.placeholder_blocks.partition_point(|&number| {
            let block = &self.blocks[number - self.first_block];
            block.base + command_block_rendered_rows_len(block) as u64 <= row
        });
        self.indexed_blocks(self.placeholder_blocks.range(start..))
    }

    fn indexed_blocks<'a>(
        &'a self,
        numbers: impl DoubleEndedIterator<Item = &'a usize>,
    ) -> impl DoubleEndedIterator<Item = (usize, &'a CommandBlock)> {
        numbers.map(move |&number| {
            let block = &self.blocks[number - self.first_block];
            ((block.base - self.row_base) as usize, block)
        })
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
        grid: ArchivedGrid,
        images: BTreeMap<u64, PlacedImage>,
        duration: Option<Duration>,
        finished: Option<ReflowPosition>,
        observed_command: Option<ArchivedObservedCommand>,
    ) {
        let prompt_markers = command_block_prompt_markers(&grid);
        let base = self.row_base + self.rendered_rows as u64;
        let number = self.first_block + self.blocks.len();
        if !images.is_empty() {
            self.image_blocks.push_back(number);
            self.relative_images
                .extend(relative_image_ids(number, &images));
            self.has_images = OnceLock::from(true);
        }
        if has_placeholders(&grid) {
            self.placeholder_blocks.push_back(number);
            *self.kitty_anchors.get_mut() = None;
        }
        let block = CommandBlock {
            base,
            grid,
            images,
            duration,
            observed_command,
            finished,
            prompt_markers,
            placeholders: Mutex::default(),
        };
        self.rendered_rows += command_block_rendered_rows_len(&block) + 1;
        self.blocks.push_back(block);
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
        self.first_block += evicted_blocks;
        self.image_blocks.drain(
            ..self
                .image_blocks
                .partition_point(|&number| number < self.first_block),
        );
        self.relative_images.drain(
            ..self
                .relative_images
                .partition_point(|&(number, _)| number < self.first_block),
        );
        self.placeholder_blocks.drain(
            ..self
                .placeholder_blocks
                .partition_point(|&number| number < self.first_block),
        );
        *self.kitty_anchors.get_mut() = None;
        true
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.first_block = 0;
        self.image_blocks.clear();
        self.relative_images.clear();
        self.placeholder_blocks.clear();
        self.has_images.take();
        self.rendered_rows = 0;
        *self.kitty_anchors.get_mut() = None;
    }

    pub(super) fn erase_unfit_sized_text(
        &mut self,
        new_rows: u32,
        edits: &mut grid::GridEditJournal,
        track_erased_sized: bool,
        track_cell_watch: bool,
    ) {
        *self.kitty_anchors.get_mut() = None;
        let mut base = self.row_base;
        let track_damage = track_erased_sized || track_cell_watch;
        for block in &mut self.blocks {
            *block.placeholders.get_mut() = None;
            let mut grid = block.grid.take_grid();
            if track_damage {
                grid::sized::erase_outside_size_with(
                    &mut grid,
                    0,
                    usize::MAX,
                    new_rows,
                    |local, cols| {
                        let doc_row = base + local as u64;
                        if track_erased_sized {
                            edits.erased_sized_cells.push((doc_row, cols.clone()));
                        }
                        if track_cell_watch {
                            edits.record_damage(doc_row, cols, 1);
                        }
                    },
                );
            } else {
                grid::sized::erase_outside_size(&mut grid, 0, usize::MAX, new_rows);
            }
            block.grid = grid.into();
            base += command_block_rendered_rows_len(block) as u64 + 1;
        }
    }

    pub(super) fn reflow(
        &mut self,
        new_cols: u32,
        active_rows: usize,
        max_rows: usize,
        old_tops: &mut [Option<usize>],
    ) {
        *self.kitty_anchors.get_mut() = None;
        self.has_images.take();
        let old_doc_tops: Vec<Option<u64>> = old_tops
            .iter()
            .map(|top| top.map(|row| self.row_base + row as u64))
            .collect();
        let remaining_budget = max_rows.saturating_sub(active_rows);
        let mut completed_rows = 0;
        let mut first = self.blocks.len();
        let mut new_base = self.row_base + self.rendered_rows as u64;
        let mut tops_from_end: Vec<Option<usize>> = vec![None; old_tops.len()];
        let mut block_reading_rows: Vec<(usize, usize)> = Vec::new();
        // Once the newer blocks fill the budget, the ordinary whole-block
        // eviction rule would discard every older block. Skip reflowing them.
        // The block that crosses the budget can contribute at most one more
        // screen-plus-scrollback budget of text rows and its separator.
        for block in self.blocks.iter_mut().rev() {
            if completed_rows >= remaining_budget {
                break;
            }
            let old_rows = command_block_rendered_rows_len(block);
            block_reading_rows.clear();
            for (view_idx, old_top) in old_doc_tops.iter().enumerate() {
                if let Some(row) = old_top
                    .and_then(|row| row.checked_sub(block.base))
                    .filter(|&row| row <= old_rows as u64)
                    .map(|row| row as usize)
                {
                    block_reading_rows.push((view_idx, row));
                }
            }
            let mut reading_rows: Vec<Option<usize>> = block_reading_rows
                .iter()
                .map(|&(_, row)| (row < old_rows).then_some(row))
                .collect();
            let popped_before = block.grid.total_popped;
            let mut grid = block.grid.take_grid();
            reflow_archived_grid(
                &mut grid,
                &mut block.images,
                new_cols,
                max_rows,
                &mut reading_rows,
                &mut block.finished,
                &mut block.observed_command,
            );
            block.grid = grid.into();
            let popped = block.grid.total_popped - popped_before;
            // A marker on an evicted row no longer points to retained text.
            block.prompt_markers = command_block_prompt_markers(&block.grid);
            let new_rows = command_block_rendered_rows_len(block);
            completed_rows += new_rows + 1;
            for ((view_idx, _), mapped_row) in block_reading_rows.iter().copied().zip(reading_rows)
            {
                // The separator follows the block's last row at either width.
                tops_from_end[view_idx] =
                    Some(completed_rows - mapped_row.unwrap_or(new_rows).min(new_rows));
            }
            first -= 1;
            new_base = block.base + popped as u64;
        }
        self.blocks.drain(..first);
        self.row_base = new_base;
        self.first_block = 0;
        self.image_blocks.clear();
        self.relative_images.clear();
        self.placeholder_blocks.clear();
        let mut base = new_base;
        for (number, block) in self.blocks.iter_mut().enumerate() {
            *block.placeholders.get_mut() = None;
            block.base = base;
            if !block.images.is_empty() {
                self.image_blocks.push_back(number);
                self.relative_images
                    .extend(relative_image_ids(number, &block.images));
            }
            if has_placeholders(&block.grid) {
                self.placeholder_blocks.push_back(number);
            }
            base += command_block_rendered_rows_len(block) as u64 + 1;
        }
        self.rendered_rows = completed_rows;
        // A view into an evicted block moves to the oldest retained row.
        for (slot, from_end) in old_tops.iter_mut().zip(tops_from_end) {
            if slot.is_some() {
                *slot = Some(from_end.map_or(0, |distance| completed_rows - distance));
            }
        }
    }

    pub(super) fn invalidate_kitty_anchors(&mut self) {
        *self.kitty_anchors.get_mut() = None;
    }

    /// Remove images or update their geometry without changing their parent.
    /// New placements enter via `append`.
    pub(crate) fn images_mut(
        &mut self
    ) -> impl DoubleEndedIterator<Item = &mut BTreeMap<u64, PlacedImage>> {
        self.has_images.take();
        self.blocks
            .iter_mut()
            .filter(|block| !block.images.is_empty())
            .map(|block| &mut block.images)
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
            for (base, block) in self.blocks_with_placeholders() {
                scan.collect_anchors(&mut anchors, cols, base, &block.grid.rows, None);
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

fn relative_image_ids(
    number: usize,
    images: &BTreeMap<u64, PlacedImage>,
) -> impl Iterator<Item = (usize, u64)> {
    images
        .iter()
        .filter(|(_, image)| image.relative_to.is_some())
        .map(move |(&id, _)| (number, id))
}

fn has_placeholders(grid: &ArchivedGrid) -> bool {
    grid.rows.iter().any(crate::Row::may_have_kitty_placeholder)
}

fn command_block_prompt_markers(grid: &ArchivedGrid) -> Vec<(usize, Option<i32>)> {
    grid.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.marks.prompt_start)
        .map(|(index, row)| (index, row.command_exit_status()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

    fn check_sparse_blocks(archive: &CommandArchive) {
        let physical: Vec<_> = archive.blocks_with_images().map(|(base, _)| base).collect();
        let placeholders: Vec<_> = archive
            .blocks_with_placeholders()
            .map(|(base, _)| base)
            .collect();
        let mut expected_physical = Vec::new();
        let mut expected_placeholders = Vec::new();
        let mut base = 0;
        for block in archive.blocks() {
            if !block.images.is_empty() {
                expected_physical.push(base);
            }
            if has_placeholders(&block.grid) {
                expected_placeholders.push(base);
            }
            base += command_block_rendered_rows_len(block) + 1;
        }
        assert_eq!(physical, expected_physical);
        assert_eq!(placeholders, expected_placeholders);
        for row in 0..base {
            let expected: Vec<_> = archive
                .blocks_with_placeholders()
                .filter(|(base, block)| base + command_block_rendered_rows_len(block) > row)
                .map(|(base, _)| base)
                .collect();
            let actual: Vec<_> = archive
                .blocks_with_placeholders_from(row)
                .map(|(base, _)| base)
                .collect();
            assert_eq!(actual, expected);

            let visible_images: Vec<_> = archive
                .image_candidates((row, row + 1))
                .map(|(base, _, _)| base)
                .collect();
            let overlapping_images: Vec<_> = archive
                .blocks_with_images()
                .filter(|(base, block)| {
                    *base <= row && base + command_block_rendered_rows_len(block) > row
                })
                .flat_map(|(base, block)| block.images.values().map(move |_| base))
                .collect();
            assert_eq!(visible_images, overlapping_images);
        }
    }

    #[test]
    fn image_block_indexes_follow_append_eviction_reflow_and_clear() {
        let mut term = TestTerm::new(10, 4, 40, 16, 8);
        for _ in 0..16 {
            term.process(b"no images\x1b]133;A\x07");
        }
        term.process(b"pixels");
        let image = place_test_image(&mut term, 0, 0, 16);
        term.process(b"\x1b]133;A\x07");
        term.process("123456789\u{10EEEE}\x1b]133;A\x07".as_bytes());
        for _ in 0..16 {
            term.process(b"plain\x1b]133;A\x07");
        }

        let archive = &term.pane.active.archive;
        assert!(archive.row_base() > 0);
        assert_eq!(archive.blocks_with_images().count(), 1);
        assert_eq!(archive.blocks_with_placeholders().count(), 1);
        assert!(
            archive
                .blocks_with_images()
                .next()
                .unwrap()
                .1
                .images
                .contains_key(&image)
        );
        check_sparse_blocks(archive);
        term.resize(5, 4);
        check_sparse_blocks(&term.pane.active.archive);

        for images in term.pane.active.archive.images_mut() {
            images.clear();
        }
        assert!(!term.pane.active.archive.has_images());
        check_sparse_blocks(&term.pane.active.archive);
        term.process(b"\x1b[3J");
        check_sparse_blocks(&term.pane.active.archive);
    }
}
