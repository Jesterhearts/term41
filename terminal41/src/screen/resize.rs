use std::collections::BTreeMap;

use super::ReadingPosition;
use super::Screen;
use super::active_budget_rows;
use super::cancel_saved_interior_margin_wrap;
use super::grid;
use super::grid::Cursor;
use super::grid::Grid;
use super::grid::ReflowPosition;
use super::grid::Viewport;
use super::insertion_column;
use super::page_memory::page_rows;
use super::page_memory::resize_page_grid;
use super::reading_position;
use super::rendered_scrollback_len;
use super::resize_status_line;
use super::row_has_visible_content;
use crate::screen::current_row_display_cols;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::prune_missing_parents;
use crate::screen::placement::rebase_images_after_front_trim;

#[derive(Clone, Copy)]
pub(crate) struct ResizeScrollTarget {
    pub(crate) offset: u32,
    pub(crate) saved_reading: Option<ReadingPosition>,
}

/// Resize a single screen to new dimensions.
///
/// Reflows history and wrapped screens on width changes. Page-memory rows
/// and live rows with autowrap disabled keep their positions and clip at the
/// new width. The cursor stays in the viewport and the scroll region is reset.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resize_screen(
    screen: &mut Screen,
    old_cols: u32,
    old_rows: u32,
    new_cols: u32,
    new_rows: u32,
    positions: &mut Vec<ReflowPosition>,
    scroll_targets: &mut [ResizeScrollTarget],
    track_erased_sized: bool,
) -> Option<super::page_memory::PageRowMap> {
    let prev_mutated_rows = std::mem::take(&mut screen.grid.edits.mutated_rows);
    screen.grapheme_continuation = false;
    resize_status_line(screen, new_cols);
    if track_erased_sized {
        let active_doc_origin = super::active_document_offset(screen);
        let popped = screen.grid.total_popped;
        let mut erased = std::mem::take(&mut screen.grid.edits.erased_sized_cells);
        grid::sized::erase_outside_size_with(
            &mut screen.grid,
            0,
            usize::MAX,
            new_rows,
            |local, cols| {
                let doc_row = active_doc_origin + (popped + local) as u64;
                erased.push((doc_row, cols));
            },
        );
        screen.grid.edits.erased_sized_cells = erased;
    } else {
        grid::sized::erase_outside_size(&mut screen.grid, 0, usize::MAX, new_rows);
    }
    let track_archive_watch =
        old_cols == new_cols && new_rows < old_rows && screen.grid.edits.cell_watch.is_some();
    screen.archive.erase_unfit_sized_text(
        new_rows,
        &mut screen.grid.edits,
        track_erased_sized,
        track_archive_watch,
    );
    // Restore any pre-resize mutated_rows now that erase_outside_size (tracked
    // separately via erased_sized_cells) has finished, so subsequent scrollback
    // trims during resize keep their split sized-glyph damage.
    screen.grid.edits.mutated_rows = prev_mutated_rows;

    let old_viewport = Viewport {
        rows: old_rows,
        cols: old_cols,
        top: 0,
    };
    let new_viewport = Viewport {
        rows: new_rows,
        cols: new_cols,
        top: 0,
    };
    prepare_margin_reset(screen, &old_viewport);
    let completed_rows = screen.archive.rendered_rows();
    let has_scrolled = scroll_targets.iter().any(|target| target.offset != 0);
    let tops: Vec<Option<usize>> = if has_scrolled {
        scroll_targets
            .iter()
            .map(|target| {
                if target.offset == 0 {
                    return None;
                }
                if let Some(saved) = target.saved_reading {
                    saved.resolved_top(screen).map(|top| top as usize)
                } else {
                    reading_position(screen, &old_viewport, target.offset)
                        .map(|pos| pos.top as usize)
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut active_tops: Vec<Option<usize>> = tops
        .iter()
        .map(|top| top.and_then(|row| row.checked_sub(completed_rows)))
        .collect();
    let page_map = if let Some(page_rows) = page_rows(screen) {
        resize_page_grid(screen, &old_viewport, &new_viewport, page_rows)
    } else {
        resize_scrolling_grid(
            screen,
            old_cols,
            old_rows,
            new_cols,
            new_rows,
            positions,
            &mut active_tops,
        );
        None
    };
    let mut archived_tops: Vec<Option<usize>> = tops
        .iter()
        .map(|top| top.filter(|&row| row < completed_rows))
        .collect();
    if new_cols != old_cols {
        let active_rows = active_budget_rows(screen, &new_viewport);
        let max_rows = new_rows as usize + screen.grid.scrollback_limit as usize;
        screen
            .archive
            .reflow(new_cols, active_rows, max_rows, &mut archived_tops);
    }
    if has_scrolled {
        let new_max = rendered_scrollback_len(screen, &new_viewport);
        let new_archive_rows = screen.archive.rendered_rows();
        for (((target, top), archived_top), active_top) in scroll_targets
            .iter_mut()
            .zip(tops)
            .zip(archived_tops)
            .zip(active_tops)
        {
            if top.is_some() {
                let mapped_top = archived_top.unwrap_or(new_archive_rows + active_top.unwrap_or(0));
                target.offset = new_max.saturating_sub(mapped_top as u32);
            }
        }
    }

    reset_margins(screen, new_cols, new_rows);
    let first_new_col = screen.tab_stops.len();
    screen.tab_stops.resize(new_cols as usize, false);
    for (col, stop) in screen.tab_stops.iter_mut().enumerate().skip(first_new_col) {
        *stop = col.is_multiple_of(8);
    }
    page_map
}

fn prepare_margin_reset(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let margin_end = screen.right_margin.saturating_add(1);
    if screen.cursor.col == margin_end
        && screen.last_char.is_some()
        && margin_end < current_row_display_cols(screen, viewport)
    {
        // The one-past-margin position becomes usable when resize resets
        // margins.
        screen.cursor.col = screen.right_margin;
    }
    cancel_saved_interior_margin_wrap(screen, viewport);
}

fn reset_margins(
    screen: &mut Screen,
    cols: u32,
    rows: u32,
) {
    screen.scroll_top = 0;
    screen.scroll_bottom = rows.saturating_sub(1);
    screen.left_margin = 0;
    screen.right_margin = cols.saturating_sub(1);
}

fn resize_scrolling_grid(
    screen: &mut Screen,
    old_cols: u32,
    old_rows: u32,
    new_cols: u32,
    new_rows: u32,
    positions: &mut Vec<ReflowPosition>,
    reading_rows: &mut [Option<usize>],
) {
    let grid = &mut screen.grid;
    let images = &mut screen.images;
    let width_changed = new_cols != old_cols;
    let max_rows = new_rows as usize + grid.scrollback_limit as usize;

    // Status-line and alternate-screen transitions can shrink the grid
    // before a later resize observes the new logical height.
    let effective_old_rows = (old_rows as usize).min(grid.rows.len());
    let visible_start = grid.rows.len() - effective_old_rows;
    let tracked_len = positions.len();
    let mut track_cursor = |cursor: &Cursor| {
        let row = visible_start + (cursor.row as usize).min(effective_old_rows.saturating_sub(1));
        track_position(positions, row, cursor.col as usize)
    };
    let cursor_index = track_cursor(&screen.cursor);
    let saved_cursor_index = screen
        .saved_cursor
        .as_ref()
        .map(|saved| track_cursor(&saved.cursor));
    let reading_indices: Vec<Option<usize>> = reading_rows
        .iter()
        .map(|row| row.map(|row| track_position(positions, row, 0)))
        .collect();

    // Keep the tail through any tracked position or physical image anchor.
    let last_used_row = positions
        .iter()
        .map(|position| position.row)
        .chain(
            images
                .values()
                .filter(|image| image.relative_to.is_none())
                .map(|image| image.row),
        )
        .max()
        .unwrap_or(0);
    // Removing blank rows from a fixed screen would pull history into
    // the application grid and shift its cursor during a width change.
    if screen.autowrap || !width_changed {
        trim_unused_tail(grid, last_used_row);
    }

    let popped = if width_changed {
        let fixed_start = (!screen.autowrap).then_some(visible_start);
        reflow_grid_with_images(grid, images, new_cols, max_rows, positions, fixed_start)
    } else {
        let popped = grid.trim_to_row_budget(max_rows);
        rebase_images_after_front_trim(images, popped);
        popped
    };

    let visible_start = grid.rows.len().saturating_sub(new_rows as usize);
    let restore_cursor = |cursor: &mut Cursor, index: usize, autowrap: bool| {
        let position = positions[index];
        cursor.row = position
            .row
            .saturating_sub(popped + visible_start)
            .min(new_rows as usize - 1) as u32;
        let cursor_row = visible_start + cursor.row as usize;
        let moved = position.row != popped + cursor_row;
        if width_changed || moved {
            let row = grid.rows.get(cursor_row);
            let cols = row.map_or(new_cols, |row| row.line_attr.display_cols(new_cols));
            // Pending wrap belongs to the original row.
            cursor.col = insertion_column(
                position.col as u32,
                cols,
                row.filter(|_| !moved && autowrap),
            );
        }
    };
    restore_cursor(&mut screen.cursor, cursor_index, screen.autowrap);
    if let (Some(saved), Some(index)) = (&mut screen.saved_cursor, saved_cursor_index) {
        restore_cursor(&mut saved.cursor, index, saved.autowrap);
    }
    for (slot, index) in reading_rows.iter_mut().zip(reading_indices) {
        *slot = index.map(|index| positions[index].row.saturating_sub(popped));
    }
    positions.truncate(tracked_len);
}

/// Reflow a completed block without trimming its blank padding. If the block
/// exceeds the row limit, keep its newest rows at the resized width.
pub(super) fn reflow_archived_grid(
    grid: &mut Grid,
    images: &mut BTreeMap<u64, PlacedImage>,
    new_cols: u32,
    max_rows: usize,
    reading_rows: &mut [Option<usize>],
    finished: &mut Option<ReflowPosition>,
    observed: &mut Option<super::archive::ArchivedObservedCommand>,
) {
    let mut positions = Vec::new();
    let reading_indices: Vec<Option<usize>> = reading_rows
        .iter()
        .map(|row| row.map(|row| track_position(&mut positions, row, 0)))
        .collect();
    let finished_index = finished.map(|point| track_position(&mut positions, point.row, point.col));
    let observed_index = observed
        .as_ref()
        .map(|command| track_position(&mut positions, command.prompt_row, 0));
    let popped = reflow_grid_with_images(grid, images, new_cols, max_rows, &mut positions, None);
    *finished = finished_index.and_then(|index| {
        let point = positions[index];
        let row = point.row.checked_sub(popped)?;
        (row < grid.rows.len()).then_some(ReflowPosition {
            row,
            col: point.col,
        })
    });
    if let Some(index) = observed_index {
        let prompt_row = positions[index].row.checked_sub(popped);
        *observed = observed
            .take()
            .zip(prompt_row)
            .filter(|(_, row)| {
                grid.rows
                    .get(*row)
                    .is_some_and(|row| row.marks.prompt_start)
            })
            .map(|(mut command, row)| {
                command.prompt_row = row;
                command
            });
    }
    for (slot, index) in reading_rows.iter_mut().zip(reading_indices) {
        *slot = index.map(|index| positions[index].row.saturating_sub(popped));
    }
}

fn track_position(
    positions: &mut Vec<ReflowPosition>,
    row: usize,
    col: usize,
) -> usize {
    let index = positions.len();
    positions.push(ReflowPosition { row, col });
    index
}

fn resize_without_autowrap(
    grid: &mut Grid,
    visible_start: usize,
    new_cols: u32,
    max_rows: usize,
    positions: &mut [ReflowPosition],
) {
    // Keep the application grid out of history reflow. A text block
    // crossing the boundary cannot survive two different width policies.
    grid::sized::erase_split_at(grid, visible_start);
    // Erasing sized text records selection edits using full grid indices.
    super::page_memory::resize_fixed_rows(grid, visible_start, new_cols);
    let mut live = grid
        .rows
        .as_deque_mut_reset_index()
        .split_off(visible_start);
    let mut history_positions: Vec<_> = positions
        .iter()
        .copied()
        .filter(|p| p.row < visible_start)
        .collect();
    let before = grid.total_popped;
    grid::reflow_rows(grid, new_cols, &mut history_positions, max_rows);
    let new_start = grid.rows.len() + (grid.total_popped - before);
    grid.rows.as_deque_mut_reset_index().append(&mut live);
    let mut history = history_positions.into_iter();
    for position in positions {
        if position.row < visible_start {
            *position = history.next().expect("one mapping per history position");
        } else {
            position.row = new_start + (position.row - visible_start);
        }
    }
}

fn reflow_grid_with_images(
    grid: &mut Grid,
    images: &mut BTreeMap<u64, PlacedImage>,
    new_cols: u32,
    max_rows: usize,
    positions: &mut Vec<ReflowPosition>,
    fixed_start: Option<usize>,
) -> usize {
    let image_start = positions.len();
    let image_ids: Vec<_> = images
        .values()
        .filter(|image| image.relative_to.is_none())
        .map(|image| {
            track_position(positions, image.row, image.col as usize);
            image.id
        })
        .collect();

    let popped_before = grid.total_popped;
    if let Some(start) = fixed_start {
        resize_without_autowrap(grid, start, new_cols, max_rows, positions);
    } else {
        grid::reflow_rows(grid, new_cols, positions, max_rows);
    }
    grid.trim_to_row_budget(max_rows);
    let popped = grid.total_popped - popped_before;

    let image_positions = &positions[image_start..image_start + image_ids.len()];
    for (offset, id) in image_ids.into_iter().enumerate() {
        let position = image_positions[offset];
        let row = position.row.saturating_sub(popped);
        let retained = if let Some(line) = grid.rows.get(row) {
            let image = images.get_mut(&id).expect("tracked image");
            image.row = position.row;
            image.col = (position.col as u32).min(line.len().saturating_sub(1));
            image.rebase_after_front_trim(popped)
        } else {
            false
        };
        if !retained {
            images.remove(&id);
        }
    }
    prune_missing_parents(images);
    popped
}

fn trim_unused_tail(
    grid: &mut Grid,
    last_used_row: usize,
) {
    while grid.rows.len() > last_used_row + 1
        && grid
            .rows
            .back()
            .is_some_and(|row| !row.wrapped && !row_has_visible_content(row))
    {
        grid.rows.pop_back();
    }
}

impl Grid {
    /// Evict the oldest rows over budget and return the number removed.
    fn trim_to_row_budget(
        &mut self,
        max_rows: usize,
    ) -> usize {
        let popped = self.rows.len().saturating_sub(max_rows);
        for _ in 0..popped {
            self.pop_front_row();
        }
        popped
    }
}

impl Screen {
    /// Apply the retained history budget after a policy or page-memory change.
    pub(crate) fn trim_scrollback(
        &mut self,
        viewport: &Viewport,
    ) {
        if super::page_memory_active(self) {
            return;
        }
        let max_rows = viewport.rows as usize + self.grid.scrollback_limit as usize;
        let popped = self.grid.trim_to_row_budget(max_rows);
        rebase_images_after_front_trim(&mut self.images, popped);
        super::trim_scrollback_blocks(self, viewport);
    }
}

#[cfg(test)]
mod tests {
    use super::reading_position;
    use super::rendered_scrollback_len;
    use crate::screen::row::LineAttr;
    use crate::test_support::TestTerm;
    use crate::test_support::place_test_image;

    #[test]
    fn resizing_to_the_same_host_size_preserves_margins() {
        for status in [b"".as_slice(), b"\x1b[2$~"] {
            let mut term = TestTerm::new_80x24();
            term.process(status);
            term.process(b"\x1b[4;20r\x1b[?69h\x1b[3;70s\x1b[?6h");

            term.resize(80, 24);
            term.process(b"\x1b[999;999H\x1b[6n");
            assert_eq!(term.take_pending_output(), b"\x1b[17;68R");

            term.resize(100, 30);
            term.process(b"\x1b[999;999H\x1b[6n");
            let expected = if status.is_empty() {
                b"\x1b[30;100R"
            } else {
                b"\x1b[29;100R"
            };
            assert_eq!(term.take_pending_output(), expected);
        }
    }

    #[test]
    fn zero_height_matches_the_single_row_host_size() {
        let mut term = TestTerm::new(8, 1, 0, 16, 8);
        term.process(b"\x1b[2$~\x1b[?69h\x1b[2;6s\x1b[?6h");
        assert!(!term.status_line_visible());

        term.resize(8, 0);
        term.process(b"\x1b[99;99H\x1b[6n");

        assert_eq!(term.take_pending_output(), b"\x1b[1;5R");
    }

    #[test]
    fn shrinking_height_immediately_retires_evicted_primary_command_metadata() {
        for alternate in [false, true] {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            term.process(b"\x1b]133;A\x07$ cmd\x1b]133;B\x07\r\n\x1b]133;C\x07one\r\ntwo\r\nthree");
            let prompt = term.pane.metadata.current_prompt_row.unwrap();
            assert!(term.pane.metadata.command_metas.contains_key(&prompt));
            if alternate {
                term.process(b"\x1b[?1049h");
            }

            term.resize(10, 2);

            let primary = if alternate {
                &term.pane.stash
            } else {
                &term.pane.active
            };
            assert!(primary.grid.total_popped as u64 > prompt);
            assert!(!term.pane.metadata.command_metas.contains_key(&prompt));
        }
    }

    #[test]
    fn no_wrap_clips_live_rows_but_reflows_history() {
        let mut term = TestTerm::new(8, 3, 20, 16, 8);
        term.process(b"history!\r\n\x1b[?7labcdefghijklmno\r\nxyz\r\n\x1b[1;8H\x1b7\x1b[2;4H");
        term.resize(4, 3);
        assert_eq!(term.row_text(0), "abcd");
        assert_eq!(term.row_text(1), "xyz ");
        assert_eq!(term.pane.active.grid.rows.len(), 5);
        assert_eq!(term.pane.active.grid.rows[1].cells.concat(), "ory!");
        term.process(b"\x1b8XY");
        assert_eq!(term.row_text(0), "abcY");
        term.resize(8, 3);
        assert_eq!(term.row_text(0), "abcY    ");
        assert_eq!(term.row_text(1), "xyz     ");
    }

    #[test]
    fn clipping_sized_text_does_not_mark_selected_history_as_edited() {
        let mut term = TestTerm::new(8, 3, 20, 16, 8);
        term.process(b"keep\r\nlive\r\nxyz\r\n\x1b[?7l\x1b[1;4H\x1b]66;w=4;X\x07");
        let grid = &mut term.pane.active.grid;
        assert!(!grid.rows[1].sized_text.is_empty());
        grid.edits.cell_watch = Some(super::grid::CellWatch {
            rows: 0..=0,
            columns: super::grid::CellWatchColumns::Linear {
                first_col: 0,
                last_col: usize::MAX,
            },
        });
        super::resize_without_autowrap(grid, 1, 4, 23, &mut []);
        assert!(grid.rows[1].sized_text.is_empty());
        assert!(grid.edits.damaged_rows.is_empty());
    }

    #[test]
    fn no_wrap_history_trim_keeps_live_image_and_cursor_aligned() {
        let mut term = TestTerm::new(8, 3, 1, 16, 8);
        term.process(b"history!\r\n\x1b[?7labcdefgh\r\nxyz\r\n");
        let id = place_test_image(&mut term, 2, 2, 1);
        term.resize(4, 3);
        assert_eq!(term.pane.active.grid.rows[0].cells.concat(), "ory!");
        assert_eq!(term.cursor(), (2, 0));
        let image = &term.pane.active.images[&id];
        assert_eq!((image.row, image.col), (2, 2));
    }

    #[test]
    fn no_wrap_resize_clears_a_split_wide_glyph() {
        let mut term = TestTerm::new(8, 3, 20, 16, 8);
        term.process("\x1b[?7labc\u{754c}d\r\nxyz".as_bytes());
        term.resize(4, 3);
        assert_eq!(term.row_text(0), "abc ");
        assert_eq!(term.row_text(1), "xyz ");
        term.process(b"XY");
        assert_eq!(term.row_text(1), "xyzY");
    }

    #[test]
    fn height_resize_keeps_the_visible_column_of_pending_side_margin_wrap() {
        for page_memory in [b"".as_slice(), b"\x1b[1U"] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            term.process(page_memory);
            term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;6HX\x1b7");

            term.resize(8, 5);
            term.process(b"y");
            assert_eq!(term.row_text(0), "     y  ");

            term.process(b"\x1b[2;1H\x1b8z");
            assert_eq!(term.row_text(0), "     z  ");
        }
    }

    #[test]
    fn resize_preserves_origin_mode_cursor_on_an_implicit_blank_row() {
        for cols in [8, 10] {
            let mut term = TestTerm::new(9, 6, 100, 16, 8);
            term.resize(8, 6);
            assert_eq!(term.pane.active.grid.rows.len(), 1);
            term.process(b"\x1b[3;6r\x1b[?6h");
            assert_eq!(term.cursor(), (2, 0));

            term.resize(cols, 7);

            assert_eq!(term.cursor(), (2, 0));
            term.process(b"X");
            assert_eq!(term.cell_char(2, 0), 'X');
        }
    }

    #[test]
    fn shrinking_height_clamps_cursor_on_new_double_width_row() {
        for scrollback in [0, 100] {
            let mut term = TestTerm::new(8, 4, scrollback, 16, 8);
            term.process(b"\x1b[3;1H\x1b#6AB\x1b[4;1HZ\x1b[1;8H\x1b7");

            term.resize(8, 2);

            assert_eq!(term.cursor(), (0, 3));
            term.process(b"X");
            assert!(term.row_text(0).starts_with("AB X"));
            assert!(term.row_text(1).starts_with('Z'));
            term.process(b"\x1b8");
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn resizing_retains_blank_rows_with_dec_line_attributes() {
        for cols in [6, 8, 10] {
            for (escape, attr) in [
                (b"\x1b#3", LineAttr::DoubleHeightTop),
                (b"\x1b#4", LineAttr::DoubleHeightBottom),
                (b"\x1b#6", LineAttr::DoubleWidth),
            ] {
                let mut term = TestTerm::new(8, 4, 100, 16, 8);
                term.process(b"\x1b[3;1H");
                term.process(escape);
                term.process(b"\x1b[H");

                term.resize(cols, 3);

                assert_eq!(term.cursor(), (0, 0));
                assert_eq!(term.visible_row(2).line_attr, attr);
            }
        }
    }

    #[test]
    fn narrowing_live_mixed_rows_bounds_storage_and_keeps_positions() {
        let mut term = TestTerm::new(256, 8, 0, 16, 8);
        term.process(b"\x1b]66;s=2;B\x07\x1b[3;1H");
        let line = "ab".repeat(128);
        for _ in 0..3 {
            term.process(line.as_bytes());
            term.process(b"\r\n");
        }
        term.process(b"\x1b]66;s=2;A\x07\x1b[8;1Habcdefghijkl");
        term.process(b"\x1b[8;7H\x1b7\x1b[8;11H");
        let discarded_image = place_test_image(&mut term, 2, 199, 16);
        let retained_image = place_test_image(&mut term, 7, 8, 16);
        let tail = &mut term.pane.active.grid.rows[7];
        tail.marks.command_start_col = Some(5);
        tail.marks.output_start = true;
        tail.marks.output_start_col = Some(9);

        term.resize(4, 6);

        let grid = &term.pane.active.grid;
        assert_eq!(grid.total_popped, 193);
        assert_eq!(grid.rows.len(), 6);
        assert!(grid.rows.capacity() <= 12);
        assert_eq!(grid.rows[1].sized_text()[0].text, "A");
        assert_eq!(grid.rows[2].sized_text()[0].row_offset, 1);
        assert_eq!(grid.rows[4].marks.command_start_col, Some(1));
        assert!(grid.rows[5].marks.output_start);
        assert_eq!(grid.rows[5].marks.output_start_col, Some(1));
        assert!(!term.pane.active.images.contains_key(&discarded_image));
        let image = &term.pane.active.images[&retained_image];
        assert_eq!((image.row, image.col), (5, 0));
        assert_eq!(term.cursor(), (5, 2));
        term.process(b"\x1b8");
        assert_eq!(term.cursor(), (4, 2));
    }

    #[test]
    fn width_round_trip_keeps_many_image_anchors_and_both_cursors() {
        for mixed in [false, true] {
            let mut term = TestTerm::new(24, 96, 100, 16, 8);
            let first_line = if mixed {
                term.process(b"\x1b]66;s=2;A\x07\x1b[3;1H");
                2
            } else {
                0
            };
            for _ in 0..24 {
                term.process(b"abcdefghijklmnopqrstuvwx\r\n");
            }
            let mut anchors = Vec::new();
            // Insert in reverse reading order so placement IDs cannot stand
            // in for the ordering of the source coordinates.
            for line in (0..24).rev() {
                for col in (0..24).rev() {
                    let id = place_test_image(&mut term, first_line + line, col, 1);
                    anchors.push((
                        id,
                        (first_line + line, col),
                        (first_line + line * 3 + (col / 8) as usize, col % 8),
                    ));
                }
            }
            if mixed {
                for row in 0..2 {
                    let id = place_test_image(&mut term, row, 0, 1);
                    anchors.push((id, (row, 0), (row, 0)));
                }
            }
            term.process(
                format!(
                    "\x1b[{};14H\x1b7\x1b[{};19H",
                    first_line + 6,
                    first_line + 10
                )
                .as_bytes(),
            );

            term.resize(8, 96);
            assert_eq!(term.cursor(), (first_line as u32 + 29, 2));
            assert_eq!(term.pane.active.images.len(), anchors.len());
            for &(id, _, narrow) in &anchors {
                let image = &term.pane.active.images[&id];
                assert_eq!((image.row, image.col), narrow);
            }

            term.resize(24, 96);
            assert_eq!(term.cursor(), (first_line as u32 + 9, 18));
            assert_eq!(term.pane.active.images.len(), anchors.len());
            for (id, wide, _) in anchors {
                let image = &term.pane.active.images[&id];
                assert_eq!((image.row, image.col), wide);
            }
            term.process(b"\x1b8");
            assert_eq!(term.cursor(), (first_line as u32 + 5, 13));
        }
    }

    #[test]
    fn narrowing_removes_sized_text_that_straddles_the_history_cut() {
        let mut term = TestTerm::new(8, 2, 0, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[2;3H1234");

        term.resize(4, 2);

        assert_eq!(term.row_text(0), "  12");
        assert_eq!(term.row_text(1), "34  ");
        assert!(term.visible_row(0).sized_text().is_empty());
        assert_eq!(term.cursor(), (1, 2));
    }

    #[test]
    fn narrowing_archived_output_keeps_only_the_new_width_in_cell_storage() {
        let mut term = TestTerm::new(200, 4, 10_000, 16, 8);
        let source_rows = 32;
        let line = "ab".repeat(100);
        for _ in 0..source_rows {
            term.process(line.as_bytes());
            term.process(b"\r\n");
        }
        term.process(b"\x1b]133;A\x07");

        term.resize(2, 4);

        let rows = &term.pane.active.archive.blocks()[0].grid.rows;
        let text_rows = source_rows * 100;
        assert_eq!(rows.len(), text_rows + 1);
        assert!(
            rows.iter()
                .take(text_rows)
                .all(|row| row.cells == ["a", "b"])
        );
        assert_eq!(rows[text_rows].cells, [" ", " "]);
        let cell_slots = rows.iter().map(|row| row.cells.capacity()).sum::<usize>();
        assert!(cell_slots <= 2 * rows.len());
    }

    #[test]
    fn narrowing_oversized_archive_keeps_the_output_tail_and_newer_command() {
        let mut term = TestTerm::new(120, 4, 64, 16, 8);
        term.process(b"\x1b]133;A\x07old\x1b]133;C\x07\r\nbefore\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07big\x1b]133;C\x07\r\n");
        let discarded_image = place_test_image(&mut term, 1, 0, 16);
        for _ in 0..12 {
            term.process(&[b'x'; 120]);
            term.process(b"\r\n");
        }
        term.process(b"TAIL\x1b]133;D;23\x07");
        let tail_row = super::super::active_row_index(&term.pane.active, &term.pane.viewport);
        let retained_image = place_test_image(&mut term, tail_row, 2, 16);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07go\x1b]133;C\x07ok\x1b]133;D;7\x07");
        term.process(b"\x1b]133;A\x07live");
        assert_eq!(term.pane.active.archive.blocks().len(), 3);
        let offset = rendered_scrollback_len(&term.pane.active, &term.pane.viewport);
        term.set_viewport_offset(offset);

        term.resize(1, 4);

        let archive = &term.pane.active.archive;
        assert_eq!(archive.blocks().len(), 2);
        assert_eq!(
            reading_position(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset()
            )
            .unwrap()
            .top,
            0
        );
        let tail = &archive.blocks()[0];
        let budget = 68;
        assert_eq!(tail.grid.rows.len(), budget);
        assert!(tail.grid.rows.capacity() <= 2 * budget);
        assert!(tail.grid.total_popped > 1_000);
        assert!(tail.prompt_markers.is_empty());
        assert_eq!(tail.grid.rows[budget - 4].cells, ["T"]);
        assert_eq!(tail.grid.rows[budget - 1].cells, ["L"]);
        let finish = tail.finished.unwrap();
        assert_eq!((finish.row, finish.col), (budget - 1, 1));
        assert!(tail.duration.is_some());
        assert!(!tail.images.contains_key(&discarded_image));
        let image = &tail.images[&retained_image];
        assert_eq!((image.row, image.col), (budget - 2, 0));

        let newer = &archive.blocks()[1];
        let newer_base = archive.row_base() + budget as u64 + 1;
        assert_eq!(
            archive.blocks_from(newer_base).next().unwrap().0,
            newer_base
        );
        assert_eq!(newer.prompt_markers, [(0, Some(7))]);
        assert_eq!(newer.grid.rows[2].marks.command_start_col, Some(0));
        assert_eq!(newer.grid.rows[4].marks.output_start_col, Some(0));
        assert_eq!(
            archive.rendered_rows(),
            budget + 1 + newer.grid.rows.len() + 1
        );
    }

    #[test]
    fn resize_maps_saved_cursor_and_preserves_blank_row_with_image() {
        let mut term = TestTerm::new(8, 6, 0, 16, 8);
        term.process(b"abcdefgh\x1b[1;6H\x1b7\x1b[1;3H");
        // Add the lower image first to test out-of-order positions.
        let tail_image = place_test_image(&mut term, 4, 1, 16);
        let text_image = place_test_image(&mut term, 0, 6, 16);

        term.resize(4, 6);

        assert_eq!(term.cursor(), (0, 2));
        let anchor = |id| {
            let image = &term.pane.active.images[&id];
            (image.row, image.col)
        };
        assert_eq!(anchor(text_image), (1, 2));
        assert_eq!(anchor(tail_image), (5, 1));
        term.process(b"\x1b8");
        assert_eq!(term.cursor(), (1, 1));
    }

    #[test]
    fn resize_keeps_reading_position_on_separator_after_image_reflow() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"abcdefghij");
        let image_id = place_test_image(&mut term, 0, 7, 16);
        term.process(b"\x1b]133;A\x07start\r\none\r\ntwo\r\nthree");
        let separator = term.pane.active.archive.rendered_rows() as u32 - 1;
        let offset = rendered_scrollback_len(&term.pane.active, &term.pane.viewport) - separator;
        term.set_viewport_offset(offset);

        term.resize(5, 3);

        let reading_top = reading_position(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
        )
        .unwrap()
        .top;
        assert_eq!(reading_top, separator + 1);
        let image = &term.pane.active.archive.blocks()[0].images[&image_id];
        assert_eq!((image.row, image.col), (1, 2));
    }
}
