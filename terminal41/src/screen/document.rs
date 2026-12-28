use super::CommandBlock;
use super::Screen;
use super::Viewport;
use super::active_block_rendered_rows_len_for_viewport;

/// The retained document and the window onto it. Local indices are dense,
/// while document IDs can have a gap before the active rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderedLayout {
    pub archive_base: u64,
    pub archive_rows: usize,
    pub active_rows: usize,
    pub total_popped: usize,
    pub viewport_rows: usize,
    pub visible_rows: usize,
    pub row_offset: usize,
    pub view_top: usize,
    pub active_view_top: usize,
    fixed_view: bool,
}

impl RenderedLayout {
    pub(crate) fn compute(
        screen: &Screen,
        viewport: &Viewport,
        viewport_rows: u32,
        offset: u32,
    ) -> Self {
        let active_rows = if screen.is_alternate() || super::page_memory_active(screen) {
            screen.grid.rows.len()
        } else {
            active_block_rendered_rows_len_for_viewport(screen, viewport)
        };
        Self::from_active_rows(screen, viewport, viewport_rows, active_rows, offset)
    }

    pub(crate) fn from_active_rows(
        screen: &Screen,
        viewport: &Viewport,
        viewport_rows: u32,
        active_rows: usize,
        offset: u32,
    ) -> Self {
        let fixed_view = screen.is_alternate() || super::page_memory_active(screen);
        let (archive_base, archive_rows) = if screen.is_alternate() {
            (0, 0)
        } else {
            (screen.archive.row_base(), screen.archive.rendered_rows())
        };
        let active_view_top =
            super::screen_viewport(screen, viewport).top_index(screen.grid.rows.len());
        let viewport_rows = viewport_rows as usize;
        // Once the active grid holds scrollback, keep the full live viewport
        // pinned to active_view_top so trailing blank rows do not pull
        // scrollback into view at offset 0.
        let active_rows = if !fixed_view && active_view_top > 0 {
            active_rows.max((active_view_top + viewport_rows).min(screen.grid.rows.len()))
        } else {
            active_rows
        };
        let total_rows = archive_rows + active_rows;
        let visible_rows = if fixed_view {
            viewport_rows
        } else {
            total_rows.max(1).min(viewport_rows)
        };
        let view_top = if fixed_view {
            archive_rows + active_view_top
        } else {
            total_rows
                .saturating_sub(viewport_rows)
                .saturating_sub(offset as usize)
        };
        Self {
            archive_base,
            archive_rows,
            active_rows,
            total_popped: screen.grid.total_popped,
            viewport_rows,
            visible_rows,
            row_offset: viewport_rows - visible_rows,
            view_top,
            active_view_top,
            fixed_view,
        }
    }

    pub(crate) fn is_fixed(self) -> bool {
        self.fixed_view
    }

    pub(crate) fn with_offset(
        mut self,
        offset: u32,
    ) -> Self {
        if !self.fixed_view {
            self.view_top = self.max_offset().saturating_sub(offset) as usize;
        }
        self
    }

    pub(crate) fn total_rows(self) -> usize {
        self.archive_rows + self.active_rows
    }

    pub(crate) fn viewport_row_to_local(
        self,
        row: u32,
    ) -> Option<usize> {
        let row = row as usize;
        let displayed = row.checked_sub(self.row_offset)?;
        (displayed < self.visible_rows).then_some(self.view_top + displayed)
    }

    pub(crate) fn active_document_origin(self) -> u64 {
        self.archive_base + self.archive_rows as u64 + self.total_popped as u64
    }

    pub(crate) fn local_to_document_row(
        self,
        row: usize,
    ) -> Option<u64> {
        if row < self.archive_rows {
            return Some(self.archive_base + row as u64);
        }
        let active = row - self.archive_rows;
        (active < self.active_rows).then(|| self.active_document_origin() + active as u64)
    }

    pub(crate) fn document_row_to_local(
        self,
        row: u64,
    ) -> Option<usize> {
        let retained = row.checked_sub(self.archive_base)?;
        if retained < self.archive_rows as u64 {
            return Some(retained as usize);
        }
        let active = usize::try_from(row.checked_sub(self.active_document_origin())?).ok()?;
        (active < self.active_rows).then(|| self.archive_rows + active)
    }

    pub(crate) fn max_offset(self) -> u32 {
        if self.fixed_view {
            return 0;
        }
        u32::try_from(self.total_rows().saturating_sub(self.viewport_rows)).unwrap_or(u32::MAX)
    }

    pub(crate) fn offset_for_document_row(
        self,
        row: u64,
    ) -> Option<u32> {
        let local = u32::try_from(self.document_row_to_local(row)?).unwrap_or(u32::MAX);
        Some(self.max_offset().saturating_sub(local))
    }

    pub(crate) fn cursor_viewport_row(
        self,
        cursor_row: u32,
        view_top: usize,
    ) -> u32 {
        let cursor = self.archive_rows + self.active_view_top + cursor_row as usize;
        (self.row_offset + cursor.saturating_sub(view_top))
            .min(self.viewport_rows.saturating_sub(1)) as u32
    }
}

pub(crate) enum DocumentRowRef<'a> {
    Archived {
        base: u64,
        block: &'a CommandBlock,
        local: usize,
    },
    Separator,
    Active {
        local: usize,
    },
}

/// Resolve a retained document ID. Implicit blank rows have no stored row.
pub(crate) fn resolve_document_row(
    screen: &Screen,
    doc_row: u64,
) -> Option<DocumentRowRef<'_>> {
    if doc_row < screen.archive.row_base() + screen.archive.rendered_rows() as u64 {
        let (base, block) = screen.archive.blocks_from(doc_row).next()?;
        let local = usize::try_from(doc_row.checked_sub(base)?).ok()?;
        return Some(if local < block.grid.rows.len() {
            DocumentRowRef::Archived { base, block, local }
        } else {
            DocumentRowRef::Separator
        });
    }
    let local = usize::try_from(doc_row.checked_sub(active_block_document_base(screen))?).ok()?;
    (local < screen.grid.rows.len()).then_some(DocumentRowRef::Active { local })
}

/// Document row of the first retained active row. Recycled active rows leave
/// a gap after the completed blocks so surviving active rows keep their IDs.
pub(crate) fn active_block_document_base(screen: &Screen) -> u64 {
    active_document_offset(screen) + screen.grid.total_popped as u64
}

/// Add this offset to an absolute active-grid row to get its document ID.
pub(crate) fn active_document_offset(screen: &Screen) -> u64 {
    screen.archive.row_base() + screen.archive.rendered_rows() as u64
}

/// Stored rows in document order. Gaps and block separators have no stored row.
pub(crate) fn document_row_blocks(
    screen: &Screen,
    start: u64,
) -> impl Iterator<Item = (u64, &std::collections::VecDeque<crate::Row>)> {
    screen
        .archive
        .blocks_from(start)
        .map(|(base, block)| (base, &block.grid.rows))
        .chain(std::iter::once((
            active_block_document_base(screen),
            &*screen.grid.rows,
        )))
}

/// Retained command blocks and the document row where each starts.
pub(crate) fn completed_document_blocks(
    screen: &Screen
) -> impl Iterator<Item = (u64, &CommandBlock)> {
    screen.archive.blocks_from(screen.archive.row_base())
}

/// Convert a retained document index to an active block index. Completed rows
/// and separators return `None`; the caller checks the active upper bound.
#[cfg(test)]
pub(crate) fn active_row_for_local_row(
    screen: &Screen,
    local_row: usize,
) -> Option<usize> {
    local_row.checked_sub(screen.archive.rendered_rows())
}

/// Convert a zero-based index into retained rows to its document row ID.
#[cfg(test)]
pub(crate) fn document_row_for_local_row(
    screen: &Screen,
    viewport: &Viewport,
    local_row: usize,
) -> Option<u64> {
    RenderedLayout::compute(screen, viewport, viewport.rows, 0).local_to_document_row(local_row)
}

/// Convert a document row ID to its current index. Evicted rows, recycled
/// active rows, and rows past the rendered end return `None`.
#[cfg(test)]
fn local_row_for_document_row(
    screen: &Screen,
    viewport: &Viewport,
    document_row: u64,
) -> Option<usize> {
    RenderedLayout::compute(screen, viewport, viewport.rows, 0).document_row_to_local(document_row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::active_screen_row_at_viewport_row;
    use crate::test_support::TestTerm;

    fn check_block_index(screen: &Screen) {
        let archive = &screen.archive;
        let mut base = archive.row_base();
        for block in archive.blocks() {
            let separator = base + block.grid.rows.len() as u64;
            for row in base..=separator {
                let (start, found) = archive.blocks_from(row).next().unwrap();
                assert_eq!(start, base);
                assert!(std::ptr::eq(found, block));
                assert_eq!(archive.blocks_through(row).next_back().unwrap().0, base);
            }
            base = separator + 1;
        }
        assert_eq!(base, archive.row_base() + archive.rendered_rows() as u64);
        assert!(archive.blocks_from(base).next().is_none());
    }

    #[test]
    fn archive_index_tracks_eviction_reflow_and_clear() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        for _ in 0..40 {
            term.process(b"abcdefghi\x1b]133;A\x07");
            check_block_index(&term.pane.active);
        }
        assert!(term.pane.active.archive.row_base() > 0);
        for cols in [4, 12] {
            term.resize(cols, 3);
            assert!(term.pane.active.archive.blocks().len() > 1);
            check_block_index(&term.pane.active);
        }
        term.process(b"\x1b[3J");
        assert!(term.pane.active.archive.blocks().is_empty());
        check_block_index(&term.pane.active);
        term.process(b"more\x1b]133;A\x07");
        check_block_index(&term.pane.active);
    }

    #[test]
    fn document_rows_preserve_separators_and_skip_evicted_and_recycled_rows() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"old\x1b]133;A\x07kept\x1b]133;A\x07live");
        term.set_scrollback_policy(0);
        let screen = &mut term.inner.pane.active;
        let viewport = &term.inner.pane.viewport;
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
            active_screen_row_at_viewport_row(screen, viewport, 0, 1),
            None
        );
        assert_eq!(
            active_screen_row_at_viewport_row(screen, viewport, 0, 2),
            Some(0)
        );
    }

    #[test]
    fn document_rows_follow_completed_block_reflow_and_clear() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"abcdefghij\x1b]133;A\x07live");
        assert_eq!(term.pane.active.archive.rendered_rows(), 2);
        term.resize(5, 3);
        assert_eq!(term.pane.active.archive.rendered_rows(), 3);
        assert_eq!(
            document_row_for_local_row(&term.pane.active, &term.pane.viewport, 2),
            Some(2)
        );
        assert_eq!(active_row_for_local_row(&term.pane.active, 2), None);
        assert_eq!(active_row_for_local_row(&term.pane.active, 3), Some(0));

        term.process(b"\x1b[3J");
        assert_eq!(term.pane.active.archive.rendered_rows(), 0);
        assert_eq!(active_row_for_local_row(&term.pane.active, 0), Some(0));
    }

    #[test]
    fn main_screen_partial_scroll_with_trailing_blank_keeps_live_rows_aligned() {
        let mut term = TestTerm::new(20, 45, 100, 16, 8);
        // Populate rows 0..44 (1-indexed 1..44), leaving row 44 (1-indexed 45)
        // blank.
        for row in 0..44u32 {
            term.process(format!("\x1b[{};1Hrow-{row:02}", row + 1).as_bytes());
        }
        // Move cursor to row 42 (1-indexed 43), then run top-origin partial
        // DECSTBM scroll-up by 3 rows and reset the scroll region.
        term.process(b"\x1b[43;1H\x1b[1;40r\x1b[40;1H\x1b[3S\x1b[;r\x1b[43;1H");

        let assert_live_alignment = |term: &mut TestTerm| {
            let layout = RenderedLayout::compute(
                &term.pane.active,
                &term.pane.viewport,
                term.pane.viewport.rows,
                term.viewport_offset(),
            );
            assert_eq!(layout.active_view_top, 3);
            assert_eq!(
                layout.view_top,
                layout.archive_rows + layout.active_view_top
            );
            assert_eq!(layout.row_offset, 0);
            assert_eq!(layout.visible_rows, 45);

            let snap = crate::snapshot::snapshot_terminal(&mut term.inner);
            assert_eq!(snap.rows.len(), 45);
            for row in 0..45u32 {
                let expected = term.row_text(row);
                let actual: String = snap.rows[row as usize]
                    .cells
                    .iter()
                    .map(|c| c.as_str())
                    .collect();
                assert_eq!(actual, expected, "snapshot row {row} drifted from live row");
                assert_eq!(snap.rows[row as usize].screen_row, row);
            }
            // Rows 0..37 show former rows 3..40; rows 37..40 are freshly
            // scrolled-in blanks; rows 40..44 preserve the footer; row 44 is
            // blank.
            assert_eq!(term.row_text(0).trim_end(), "row-03");
            assert_eq!(term.row_text(36).trim_end(), "row-39");
            assert_eq!(term.row_text(37).trim_end(), "");
            assert_eq!(term.row_text(39).trim_end(), "");
            assert_eq!(term.row_text(40).trim_end(), "row-40");
            assert_eq!(term.row_text(43).trim_end(), "row-43");
            assert_eq!(term.row_text(44).trim_end(), "");
        };

        assert_live_alignment(&mut term);
        let initial_view_top = crate::navigation::rendered_view_top(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            45,
        );

        // Moving the cursor onto the blank bottom row and back must not shift
        // rendered_view_top or any rendered row index.
        term.process(b"\x1b[45;1H");
        assert_eq!(
            crate::navigation::rendered_view_top(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                45
            ),
            initial_view_top
        );
        assert_live_alignment(&mut term);

        term.process(b"\x1b[43;1H");
        assert_eq!(
            crate::navigation::rendered_view_top(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                45
            ),
            initial_view_top
        );
        assert_live_alignment(&mut term);

        // Scrolling back reveals the 3 ejected rows without losing offset 0
        // alignment.
        assert_eq!(term.scroll_viewport_up(3), 3);
        let scrolled = crate::snapshot::snapshot_terminal(&mut term.inner);
        let top_row: String = scrolled.rows[0].cells.iter().map(|c| c.as_str()).collect();
        assert_eq!(top_row.trim_end(), "row-00");
        term.set_viewport_offset(0);
        assert_live_alignment(&mut term);
    }
}
