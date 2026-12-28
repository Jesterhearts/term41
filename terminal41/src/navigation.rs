use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::prompt;
use crate::screen;

#[derive(Clone, Copy)]
pub(crate) enum PromptTarget {
    Previous,
    Next,
    PreviousFailed,
    PreviousSuccessful,
}

pub(crate) fn scroll_to_prompt(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    target: PromptTarget,
    document: Option<&prompt::CommandBlockDocument>,
) {
    if screen.is_alternate() || screen::page_memory_active(screen) {
        return;
    }
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, *offset);
    let top = document_viewport_top(layout);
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
    if let Some(next_offset) = row.and_then(|row| layout.offset_for_document_row(row)) {
        *offset = next_offset;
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

/// Document row currently drawn at the top of the viewport.
///
/// Command blocks are addressed by document row, so comparing them against a
/// local row silently stops matching anything as soon as the screen has evicted
/// a block or recycled an active-grid row.
pub(crate) fn document_viewport_top(layout: screen::RenderedLayout) -> u64 {
    layout
        .local_to_document_row(layout.view_top)
        .unwrap_or(layout.archive_base)
}

#[cfg(test)]
fn scroll_document_row_to_viewport_top(
    screen: &Screen,
    viewport: &Viewport,
    offset: &mut u32,
    target: u64,
) {
    if screen.is_alternate() || screen::page_memory_active(screen) {
        return;
    }
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, *offset);
    if let Some(next_offset) = layout.offset_for_document_row(target) {
        *offset = next_offset;
    }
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

#[cfg(test)]
pub(crate) fn rendered_view_top(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    viewport_rows: u32,
) -> u32 {
    screen::RenderedLayout::compute(screen, viewport, viewport_rows, offset).view_top as u32
}

/// Find the closest prompt row at or above the top of the view.
///
/// Only consider prompts in the block that owns the top content row.
pub(crate) fn sticky_prompt_above_view<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    viewport_rows: u32,
) -> Option<StickyPrompt<'a>> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport_rows, offset);
    sticky_prompt_in_layout(screen, layout)
}

pub(crate) fn sticky_prompt_in_layout(
    screen: &Screen,
    layout: screen::RenderedLayout,
) -> Option<StickyPrompt<'_>> {
    use screen::DocumentRowRef;
    if layout.viewport_rows <= 1 || screen.is_alternate || screen::page_memory_active(screen) {
        return None;
    }
    let top = layout.local_to_document_row(layout.view_top)?;
    let (base, block, local_top) = match screen::resolve_document_row(screen, top)? {
        DocumentRowRef::Archived { base, block, local } => (base, block, local),
        DocumentRowRef::Separator => {
            let (base, block) = screen.archive.blocks_from(top).next()?;
            (base, block, block.grid.rows.len())
        }
        DocumentRowRef::Active { local, .. } => {
            let prompt_local = screen.grid.rows.previous_prompt(local)?;
            return Some(StickyPrompt {
                row: &screen.grid.rows[prompt_local],
                rendered_row: layout.active_document_origin() + prompt_local as u64,
                active_absolute_row: Some(layout.total_popped as u64 + prompt_local as u64),
            });
        }
    };
    let before_top = block
        .prompt_markers
        .partition_point(|&(row, _)| row < local_top);
    let &(prompt_local, _) = block.prompt_markers.get(before_top.checked_sub(1)?)?;
    Some(StickyPrompt {
        row: &block.grid.rows[prompt_local],
        rendered_row: base + prompt_local as u64,
        active_absolute_row: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;
    use crate::view::ScrollTarget;
    use crate::view::scroll_to_prev_failed_command;
    use crate::view::scroll_to_prev_successful_command;

    fn viewport_top(
        screen: &Screen,
        viewport: &Viewport,
        offset: u32,
    ) -> u64 {
        document_viewport_top(screen::RenderedLayout::compute(
            screen,
            viewport,
            viewport.rows,
            offset,
        ))
    }

    fn previous_prompt_row(
        term: &TestTerm,
        keep: impl Fn(&prompt::CommandBlockView) -> bool,
    ) -> u64 {
        let top = viewport_top(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.viewport_offset(),
        );
        let document = prompt::command_block_document(
            &term.inner.pane.active,
            &term.pane.metadata.command_metas,
        );
        prompt::previous_command_block_matching(&document, top, keep)
            .map(|block| block.prompt.rendered_row)
            .expect("matching previous prompt")
    }

    fn assert_top_is(
        term: &TestTerm,
        row: u64,
    ) {
        assert_eq!(
            viewport_top(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                term.viewport_offset()
            ),
            row
        );
    }

    #[test]
    fn sticky_prompt_uses_retained_blocks_and_their_separators_after_eviction() {
        let mut term = TestTerm::new(16, 4, 30, 16, 8);
        for command in 0..20 {
            emit_prompt(&mut term, &format!("$ cmd{command}"), 3, 0);
        }
        let screen = &term.inner.pane.active;
        let viewport = &term.inner.pane.viewport;
        let mut offset = term.viewport_offset();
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
            scroll_document_row_to_viewport_top(screen, viewport, &mut offset, top);
            assert_eq!(viewport_top(screen, viewport, offset), top);
            let sticky = sticky_prompt_above_view(screen, viewport, offset, viewport.rows);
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

        let document = prompt::command_block_document(
            &term.inner.pane.active,
            &term.pane.metadata.command_metas,
        );
        scroll_to_prev_failed_command(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            &mut term.inner.view.viewport_offset,
            &document,
        );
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

        let document = prompt::command_block_document(
            &term.inner.pane.active,
            &term.pane.metadata.command_metas,
        );
        scroll_to_prev_successful_command(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            &mut term.inner.view.viewport_offset,
            &document,
        );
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
            term.pane.active.archive.row_base() > 0,
            "test needs blocks to have been evicted"
        );

        let mut offsets = Vec::new();
        for _ in 0..3 {
            let target = previous_prompt_row(&term, |_| true);
            term.scroll_to(ScrollTarget::PreviousPrompt);
            assert_top_is(&term, target);
            offsets.push(term.viewport_offset());
        }
        assert!(
            offsets.windows(2).all(|pair| pair[1] > pair[0]),
            "each jump should move further up: {offsets:?}"
        );

        term.scroll_to(ScrollTarget::NextPrompt);
        assert_eq!(term.viewport_offset(), offsets[1]);
    }

    #[test]
    fn scroll_to_prev_command_stops_at_the_previous_prompt() {
        let mut term = TestTerm::new(10, 4, 200, 16, 8);
        emit_prompt(&mut term, "$ one", 3, 0);
        emit_prompt(&mut term, "$ two", 3, 4);
        emit_prompt(&mut term, "$ three", 3, 0);
        let document = prompt::command_block_document(
            &term.inner.pane.active,
            &term.pane.metadata.command_metas,
        );

        let previous_prompts = [document.blocks[2].prompt, document.blocks[1].prompt];
        for previous_prompt in previous_prompts {
            crate::view::scroll_to_prev_command(
                &term.inner.pane.active,
                &term.inner.pane.viewport,
                &mut term.inner.view.viewport_offset,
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
