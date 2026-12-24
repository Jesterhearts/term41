use crate::ColorPalette;
use crate::Row;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::Viewport;
use crate::feature;
pub(crate) use crate::image::screen_images::referenced_kitty_image_ids;
use crate::metadata::TerminalMetadata;
use crate::prompt;
use crate::resize_screen;
use crate::screen;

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
/// Only consider prompts in the block that owns the top content row.
pub(crate) fn sticky_prompt_above_view<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    viewport_rows: u32,
) -> Option<StickyPrompt<'a>> {
    if viewport_rows <= 1 {
        return None;
    }
    let top = rendered_view_top(screen, viewport, viewport_rows) as usize;
    let Some(active_top) = screen::active_row_for_local_row(screen, top) else {
        let document_top = screen.archive.row_base() + top as u64;
        let (start, block) = screen.archive.blocks_from(document_top).next()?;
        // A separator is the exclusive end of its preceding block.
        let local_top = (document_top - start) as usize;
        let before_top = block
            .prompt_markers
            .partition_point(|&(row, _)| row < local_top);
        let &(prompt_local, _) = block.prompt_markers.get(before_top.checked_sub(1)?)?;
        return Some(StickyPrompt {
            row: &block.grid.rows[prompt_local],
            rendered_row: start + prompt_local as u64,
            active_absolute_row: None,
        });
    };
    if active_top >= screen::active_block_rendered_rows_len_for_viewport(screen, viewport) {
        return None;
    }
    let prompt_local = screen
        .grid
        .rows
        .iter()
        .take(active_top)
        .rposition(|row| row.prompt_start)?;
    Some(StickyPrompt {
        row: &screen.grid.rows[prompt_local],
        rendered_row: screen::active_block_document_base(screen) + prompt_local as u64,
        active_absolute_row: Some(screen.grid.total_popped as u64 + prompt_local as u64),
    })
}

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
    use super::*;
    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;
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

    #[test]
    fn sticky_prompt_uses_retained_blocks_and_their_separators_after_eviction() {
        let mut term = TestTerm::new(16, 4, 30, 16, 8);
        for command in 0..20 {
            emit_prompt(&mut term, &format!("$ cmd{command}"), 3, 0);
        }
        let screen = &mut term.inner.active;
        let viewport = &term.inner.viewport;
        let base = screen.archive.row_base();
        assert!(base > 0);
        let first = screen.archive.blocks().front().unwrap();
        let separator = base + first.grid.rows.len() as u64;
        let first_prompt = base + first.prompt_markers.first().unwrap().0 as u64;
        let last_prompt = base + first.prompt_markers.last().unwrap().0 as u64;
        for (top, expected) in [
            (first_prompt, None),
            (separator, Some(last_prompt)),
            (separator + 1, None),
        ] {
            scroll_document_row_to_viewport_top(screen, viewport, top);
            assert_eq!(document_viewport_top(screen, viewport), top);
            let sticky = sticky_prompt_above_view(screen, viewport, viewport.rows);
            assert_eq!(
                sticky.map(|found| (found.rendered_row, found.active_absolute_row)),
                expected.map(|row| (row, None))
            );
        }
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
