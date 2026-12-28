//! Archive completed commands and enforce the scrollback budget.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use super::Screen;
use super::active_block_has_pty_backed_content;
use super::active_block_rows_with_image_anchors;
use super::active_row_index;
use super::archive::ArchivedObservedCommand;
use super::grid;
use super::page_memory_active;
#[cfg(test)]
use super::rendered_scrollback_len;
use crate::screen::grid::Grid;
use crate::screen::grid::ReflowPosition;
use crate::screen::grid::Viewport;
use crate::screen::placement::PlacedImage;
use crate::screen::row::Row;

#[derive(Debug, Clone, Copy)]
pub(crate) enum CommandBlockTransition {
    Unchanged,
    ClearedMarks,
    Reset,
    Archived { rows: usize, trimmed_blocks: bool },
}

/// Absolute coordinates and captured text supplied when completing a block.
pub(crate) struct CommandBlockCompletion<'a> {
    pub finished: Option<(u64, u32)>,
    pub duration: Option<std::time::Duration>,
    pub observed: Option<(u64, &'a mut Option<super::ObservedCommand>)>,
}

/// Start a command block and report what happened to its former rows.
pub(crate) fn start_command_block(
    screen: &mut Screen,
    viewport: &Viewport,
    previous: Option<CommandBlockCompletion<'_>>,
) -> CommandBlockTransition {
    if page_memory_active(screen) {
        return CommandBlockTransition::Unchanged;
    }
    if active_block_is_unfinished_prompt_or_command(screen) {
        // Readline can repaint the prompt without overwriting command cells.
        if !cursor_is_on_prompt_row(screen, viewport) {
            reset_active_command_block(screen, viewport);
            return CommandBlockTransition::Reset;
        }
        screen.grid.rows.clear_command_starts();
        return CommandBlockTransition::Unchanged;
    }
    if !active_block_has_pty_backed_content(screen, viewport) {
        screen.grid.rows.clear_shell_marks();
        screen.active_command_block_started = true;
        return CommandBlockTransition::ClearedMarks;
    }
    let replacement = Grid {
        rows: VecDeque::from([Row::new_styled(
            viewport.cols,
            screen.grid.default_fg,
            screen.grid.default_fg_source,
            screen.grid.default_bg,
            screen.grid.default_bg_source,
        )])
        .into(),
        scrollback_limit: screen.grid.scrollback_limit,
        total_popped: 0,
        last_popped_wrapped: false,
        edits: grid::GridEditJournal {
            track_mutated_rows: screen.grid.edits.track_mutated_rows,
            ..Default::default()
        },
        default_fg: screen.grid.default_fg,
        default_fg_source: screen.grid.default_fg_source,
        default_bg: screen.grid.default_bg,
        default_bg_source: screen.grid.default_bg_source,
    };
    let finished = previous.as_ref().and_then(|completion| {
        let (row, col) = completion.finished?;
        let row = row.checked_sub(screen.grid.total_popped as u64)? as usize;
        (row < screen.grid.rows.len()).then_some(ReflowPosition {
            row,
            col: col as usize,
        })
    });
    let finished_rows = finished.map_or(0, |point| point.row + 1);
    let completed_rows = active_block_rows_with_image_anchors(
        screen,
        viewport,
        &screen.kitty_placements.read(),
        || None,
    )
    .max(finished_rows);
    screen.grid.ensure_row_count(completed_rows, viewport.cols);
    grid::sized::erase_split_at(&mut screen.grid, completed_rows);
    let popped = screen.grid.total_popped as u64;
    let mut damaged = std::mem::take(&mut screen.grid.edits.damaged_rows);
    for damage in &mut damaged {
        damage.row -= popped;
    }
    let mut completed =
        super::archive::ArchivedGrid::from(std::mem::replace(&mut screen.grid, replacement));
    screen.grid.edits.damaged_rows = damaged;
    completed.rows.truncate(completed_rows);
    let images = completed_block_images(&mut screen.images, completed_rows);
    let duration = previous.as_ref().and_then(|completion| completion.duration);
    let observed_command = previous.and_then(|completion| {
        let (prompt, capture) = completion.observed?;
        let prompt_row = prompt.checked_sub(completed.total_popped as u64)? as usize;
        if !completed.rows.get(prompt_row)?.marks.prompt_start {
            return None;
        }
        Some(ArchivedObservedCommand {
            prompt_row,
            capture: capture.take()?,
        })
    });
    screen
        .archive
        .append(completed, images, duration, finished, observed_command);
    let trimmed_blocks = trim_scrollback_blocks(screen, viewport);
    screen.active_command_block_started = true;
    screen.cursor.row = 0;
    screen.cursor.col = 0;
    CommandBlockTransition::Archived {
        rows: completed_rows,
        trimmed_blocks,
    }
}

fn cursor_is_on_prompt_row(
    screen: &Screen,
    viewport: &Viewport,
) -> bool {
    screen
        .grid
        .rows
        .get(active_row_index(screen, viewport))
        .is_some_and(|row| row.marks.prompt_start)
}

/// Evict whole command blocks from the front of the document once the budget
/// has no room left for them.
pub(crate) fn trim_scrollback_blocks(
    screen: &mut Screen,
    viewport: &Viewport,
) -> bool {
    let max_rows = viewport.rows as usize + screen.grid.scrollback_limit as usize;
    let active_rows = active_budget_rows(screen, viewport);
    screen.archive.trim(active_rows, max_rows)
}

// Use stored rows so trimming stays O(blocks) on the PTY path.
pub(super) fn active_budget_rows(
    screen: &Screen,
    viewport: &Viewport,
) -> usize {
    match &screen.page_memory {
        Some(page) => {
            page.page_starts.first().copied().unwrap_or_default() + viewport.rows as usize
        }
        None => screen.grid.rows.len(),
    }
}

fn active_block_is_unfinished_prompt_or_command(screen: &Screen) -> bool {
    screen.active_command_block_started && screen.grid.rows.has_unfinished_command()
}

fn reset_active_command_block(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    screen.grid.rows.as_deque_mut_reset_index().clear();
    screen.grid.rows.push_back(Row::new_styled(
        viewport.cols,
        screen.grid.default_fg,
        screen.grid.default_fg_source,
        screen.grid.default_bg,
        screen.grid.default_bg_source,
    ));
    screen.grid.total_popped = 0;
    screen.grid.last_popped_wrapped = false;
    screen.images.clear();
    screen.active_command_block_started = true;
    screen.cursor.row = 0;
    screen.cursor.col = 0;
    screen.note_scrollback_reset();
}

pub(crate) fn clear_command_history_blocks(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    if page_memory_active(screen) {
        return;
    }
    screen.archive.clear();
    screen.note_scrollback_reset();
    screen.cursor.row = screen.cursor.row.min(viewport.rows.saturating_sub(1));
}

fn completed_block_images(
    images: &mut BTreeMap<u64, PlacedImage>,
    completed_rows: usize,
) -> BTreeMap<u64, PlacedImage> {
    let virtual_descendants = crate::screen::placement::keep_virtual_descendants(images);
    let mut completed = std::mem::replace(images, virtual_descendants);
    // A relative image belongs to its parent's block even if its offset draws
    // it over the separator or a later block.
    completed.retain(|_, image| image.relative_to.is_some() || image.row < completed_rows);
    crate::screen::placement::prune_missing_parents(&mut completed);
    completed
}

#[cfg(test)]
mod tests {
    use crate::screen::integration_tests::run_command_block;
    use crate::test_support::TestTerm;

    fn retained_rows(term: &TestTerm) -> usize {
        term.pane.active.archive.rendered_rows()
            + super::active_budget_rows(&term.pane.active, &term.pane.viewport)
    }

    /// Rows the oldest retained block would take with it, which is how far
    /// retention is allowed to run past the budget: the block is only evicted
    /// once the rows behind it fill the budget on their own.
    fn oldest_block_rows(term: &TestTerm) -> usize {
        term.pane
            .active
            .archive
            .blocks()
            .front()
            .map_or(0, |block| {
                crate::screen::command_block_rendered_rows_len(block) + 1
            })
    }

    #[test]
    fn empty_prompts_discard_abandoned_metadata() {
        use crate::selection::Selection;
        use crate::selection::SelectionMode;
        use crate::selection::SelectionPoint;

        let mut term = TestTerm::new(20, 120, 0, 16, 8);
        term.process(b"\x1b]133;A\x07");
        let anchor = SelectionPoint { row: 0, col: 0 };
        term.set_selection(Some(Selection {
            anchor,
            head: anchor,
            origin: anchor,
            mode: SelectionMode::Exact,
        }));
        let revision = term.selection_revision();
        for _ in 0..100 {
            term.process(b"\r\n\x1b]133;A\x07");
            assert_eq!(term.pane.metadata.command_metas.len(), 1);
            assert_eq!(term.selection_revision(), revision);
        }
        assert_eq!(term.pane.active.cursor.row, 100);
        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn completed_command_blocks_are_evicted_to_respect_the_scrollback_limit() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        let budget = term.pane.viewport.rows as usize + 12;

        for command in 0..40 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
            let ceiling = budget + oldest_block_rows(&term);
            assert!(
                retained_rows(&term) <= ceiling,
                "retained {} rows against a ceiling of {ceiling} after command {command}",
                retained_rows(&term)
            );
        }

        assert!(!term.pane.active.archive.blocks().is_empty());
        assert!(term.pane.active.archive.row_base() > 0);
    }

    #[test]
    fn eviction_stops_while_the_budget_still_has_room() {
        let mut term = TestTerm::new(20, 4, 200, 16, 8);
        for command in 0..20 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        let history = retained_rows(&term);

        // Shrink the budget to well under the history the session built up.
        // Blocks go whole, so retention lands somewhere in [budget, budget +
        // oldest block] -- what it must not do is keep evicting past the
        // budget and hand back a document shorter than the user asked for.
        let budget = term.pane.viewport.rows as usize + 12;
        term.set_scrollback_policy(12);

        assert!(history > budget, "test needs more history than the budget");
        assert!(
            retained_rows(&term) >= budget,
            "retained only {} rows of a {budget} row budget",
            retained_rows(&term)
        );
        assert!(retained_rows(&term) <= budget + oldest_block_rows(&term));
    }

    /// A command whose output fills the budget on its own used to take the
    /// whole document with it: the next prompt closed it into a block, the
    /// block plus the fresh grid sat one row over budget, and evicting whole
    /// blocks then left a screen with nothing to scroll back through.
    #[test]
    fn a_command_that_fills_the_budget_still_leaves_scrollback_behind() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }

        run_command_block(&mut term, "$long", 200);
        // The shell draws its next prompt, closing the long command's block.
        term.process(b"\x1b]133;A\x07$next\x1b]133;B\x07");

        let viewport = term.inner.pane.viewport;
        assert!(
            super::rendered_scrollback_len(&term.inner.pane.active, &viewport) > 0,
            "the long command's output should still be reachable by scrolling"
        );
    }

    #[test]
    fn dec_page_transitions_do_not_charge_page_storage_to_scrollback() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        term.allow_host_resize();
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        term.process(
            b"\x1b]133;A\x07$next\x1b]133;B\x07\r\n\x1b]133;C\x07next\r\nmore\r\nlast\r\n",
        );
        let history = term.pane.active.archive.blocks().len();
        let base = term.pane.active.archive.row_base();
        let rows = retained_rows(&term);
        let live_rows = term.pane.active.grid.rows.len();
        let budget = term.pane.viewport.rows as usize + 12;
        assert!(history > 0);
        assert!(live_rows > term.pane.viewport.rows as usize);

        for sequence in [b"\x1b[1U".as_slice(), b"\x1b[25t", b"\x1b[1V", b"\x1b[1U"] {
            term.process(sequence);
            assert!(term.pane.active.grid.rows.len() > budget);
            assert_eq!(term.pane.active.archive.blocks().len(), history);
            assert_eq!(term.pane.active.archive.row_base(), base);
            assert_eq!(retained_rows(&term), rows);
        }

        term.process(b"\x1b[!p");
        assert!(term.pane.active.page_memory.is_none());
        assert_eq!(term.pane.active.grid.rows.len(), live_rows);
        assert_eq!(term.pane.active.archive.blocks().len(), history);
        assert_eq!(retained_rows(&term), rows);
    }

    #[test]
    fn a_single_long_command_evicts_older_blocks_as_it_grows() {
        let mut term = TestTerm::new(20, 4, 12, 16, 8);
        let budget = term.pane.viewport.rows as usize + 12;
        for command in 0..5 {
            run_command_block(&mut term, &format!("$cmd{command}"), 3);
        }
        assert!(!term.pane.active.archive.blocks().is_empty());

        term.process(b"\x1b]133;A\x07$long\x1b]133;B\x07\r\n\x1b]133;C\x07");
        for line in 0..200 {
            term.process(format!("long-out{line}\r\n").as_bytes());
        }

        assert!(
            term.pane.active.archive.blocks().is_empty(),
            "a command that fills the whole budget should push every older block out"
        );
        assert!(retained_rows(&term) <= budget);
    }

    #[test]
    fn evicting_blocks_keeps_surviving_rendered_row_identities_stable() {
        let mut term = TestTerm::new(20, 4, 40, 16, 8);
        for command in 0..6 {
            run_command_block(&mut term, &format!("$cmd{command}"), 2);
        }

        let commands_by_rendered_row = |term: &TestTerm| {
            crate::prompt::command_block_document(
                &term.pane.active,
                &term.pane.metadata.command_metas,
            )
            .blocks
            .into_iter()
            .map(|block| {
                (
                    block.prompt.rendered_row,
                    block.command.map(|command| command.text),
                )
            })
            .collect::<Vec<_>>()
        };
        let before = commands_by_rendered_row(&term);
        assert!(before.len() > 3);
        assert!(before.iter().all(|(_, command)| command.is_some()));

        // Shrinking the budget evicts the oldest blocks. Every block that
        // survives has to keep the rendered row it already had, because
        // selections and search spans are holding those numbers.
        term.set_scrollback_policy(6);

        assert!(term.pane.active.archive.row_base() > 0);
        let after = commands_by_rendered_row(&term);
        assert!(
            after.len() < before.len(),
            "expected the shrunk budget to evict blocks"
        );
        assert!(after.len() > 1, "expected some blocks to survive");
        for (rendered_row, command) in &after {
            assert_eq!(
                before
                    .iter()
                    .find(|(row, _)| row == rendered_row)
                    .map(|(_, command)| command),
                Some(command),
                "rendered row {rendered_row} changed identity across eviction"
            );
        }
    }
}
