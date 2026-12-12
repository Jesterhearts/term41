use super::CommandBlock;
use super::Screen;
use super::Viewport;
use super::active_block_rendered_rows_len_for_viewport;
use super::command_block_rendered_rows_len;

/// Document row of the first retained active row. Recycled active rows leave
/// a gap after the completed blocks so surviving active rows keep their IDs.
pub(crate) fn active_block_document_base(screen: &Screen) -> u64 {
    screen.archive.row_base()
        + screen.archive.rendered_rows() as u64
        + screen.grid.total_popped as u64
}

/// Retained command blocks and the document row where each starts.
pub(crate) fn completed_document_blocks(
    screen: &Screen
) -> impl Iterator<Item = (u64, &CommandBlock)> {
    screen
        .archive
        .blocks()
        .iter()
        .scan(screen.archive.row_base(), |base, block| {
            let start = *base;
            *base += command_block_rendered_rows_len(block) as u64 + 1;
            Some((start, block))
        })
}

/// Convert a retained document index to an active block index. Completed rows
/// and separators return `None`; the caller checks the active upper bound.
pub(crate) fn active_row_for_local_row(
    screen: &Screen,
    local_row: usize,
) -> Option<usize> {
    local_row.checked_sub(screen.archive.rendered_rows())
}

/// Convert a zero-based index into retained rows to its document row ID.
pub(crate) fn document_row_for_local_row(
    screen: &Screen,
    viewport: &Viewport,
    local_row: usize,
) -> Option<u64> {
    let Some(active_row) = active_row_for_local_row(screen, local_row) else {
        return Some(screen.archive.row_base() + local_row as u64);
    };
    (active_row < active_block_rendered_rows_len_for_viewport(screen, viewport))
        .then(|| active_block_document_base(screen) + active_row as u64)
}

/// Convert a document row ID to its current index. Evicted rows, recycled
/// active rows, and rows past the rendered end return `None`.
pub(crate) fn local_row_for_document_row(
    screen: &Screen,
    viewport: &Viewport,
    document_row: u64,
) -> Option<usize> {
    let retained_offset = document_row.checked_sub(screen.archive.row_base())?;
    if retained_offset < screen.archive.rendered_rows() as u64 {
        return Some(retained_offset as usize);
    }
    let active_row =
        usize::try_from(document_row.checked_sub(active_block_document_base(screen))?).ok()?;
    (active_row < active_block_rendered_rows_len_for_viewport(screen, viewport))
        .then(|| screen.archive.rendered_rows() + active_row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::active_screen_row_at_viewport_row;
    use crate::test_support::TestTerm;

    #[test]
    fn document_rows_preserve_separators_and_skip_evicted_and_recycled_rows() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07kept\x1b]133;A\x07live");
        term.set_scrollback_policy(0);
        let screen = &mut term.inner.active;
        let viewport = &term.inner.viewport;
        assert_eq!(screen.archive.row_base(), 2);
        assert_eq!(screen.archive.rendered_rows(), 2);

        // Model recycling before history trimming can also evict the retained
        // block.
        screen.grid.total_popped = 2;
        for (local_row, expected) in [Some(2), Some(3), Some(6), None].into_iter().enumerate() {
            assert_eq!(
                document_row_for_local_row(screen, viewport, local_row),
                expected
            );
        }
        for (document_row, expected) in [
            (0, None),
            (1, None),
            (2, Some(0)),
            (3, Some(1)),
            (4, None),
            (5, None),
            (6, Some(2)),
            (7, None),
            (u64::MAX, None),
        ] {
            assert_eq!(
                local_row_for_document_row(screen, viewport, document_row),
                expected
            );
        }
        assert_eq!(
            active_screen_row_at_viewport_row(screen, viewport, false, 1),
            None
        );
        assert_eq!(
            active_screen_row_at_viewport_row(screen, viewport, false, 2),
            Some(0)
        );
    }

    #[test]
    fn document_rows_follow_completed_block_reflow_and_clear() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"abcdefghij\x1b]133;A\x07live");
        assert_eq!(term.active.archive.rendered_rows(), 2);
        term.resize(5, 3);
        assert_eq!(term.active.archive.rendered_rows(), 3);
        assert_eq!(
            document_row_for_local_row(&term.active, &term.viewport, 2),
            Some(2)
        );
        assert_eq!(active_row_for_local_row(&term.active, 2), None);
        assert_eq!(active_row_for_local_row(&term.active, 3), Some(0));

        term.process(b"\x1b[3J");
        assert_eq!(term.active.archive.rendered_rows(), 0);
        assert_eq!(active_row_for_local_row(&term.active, 0), Some(0));
    }
}
