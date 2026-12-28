use super::Screen;
use super::Viewport;
use super::grid;
use super::screen_viewport;
use super::visible_row_index;
use crate::screen::placement::clear_in_range;

#[derive(Debug, Clone)]
pub struct PageMemory {
    /// Total number of lines in each logical page.
    pub lines_per_page: u32,
    /// Local row index of each page's first row inside `grid.rows`.
    pub page_starts: Vec<usize>,
    /// Currently displayed page.
    pub active_page: u32,
    /// Top visible line within the active page.
    pub display_top: u32,
}

impl PageMemory {
    pub fn page_count(&self) -> u32 {
        self.page_starts.len() as u32
    }

    pub fn active_page_start(&self) -> usize {
        self.page_starts
            .get(self.active_page as usize)
            .or_else(|| self.page_starts.last())
            .copied()
            .unwrap_or_default()
    }
}

fn page_count_for_lines(lines_per_page: u32) -> u32 {
    (144 / lines_per_page.max(1)).max(1)
}

/// Return the current or initial page count without activating page memory.
pub(crate) fn available_page_count(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen.page_memory.as_ref().map_or_else(
        || page_count_for_lines(viewport.rows),
        PageMemory::page_count,
    )
}

pub(crate) fn page_memory_active(screen: &Screen) -> bool {
    screen.page_memory.is_some()
}

fn initialize_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
    lines_per_page: u32,
    page_count: usize,
) {
    let view = screen_viewport(screen, viewport);
    let page0_start = view.top_index(screen.grid.rows.len());
    let required_rows = page0_start + page_count * lines_per_page as usize;
    screen.grid.ensure_row_count(required_rows, viewport.cols);
    let page_starts = (0..page_count)
        .map(|idx| page0_start + idx * lines_per_page as usize)
        .collect();
    screen.page_memory = Some(PageMemory {
        lines_per_page,
        page_starts,
        active_page: 0,
        display_top: 0,
    });
    screen.note_scrollback_reset();
}

/// Drop page memory and return the grid to ordinary scrollback storage.
/// The extra rows reserved for pages would otherwise appear as scrollback.
pub(crate) fn deactivate_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    let Some(page) = screen.page_memory.take() else {
        return;
    };
    let page0_start = page.page_starts.first().copied().unwrap_or(0);
    let keep = page0_start + viewport.rows as usize;
    if screen.grid.rows.len() > keep {
        clear_in_range(&mut screen.images, keep, screen.grid.rows.len());
        grid::sized::erase_split_at(&mut screen.grid, keep);
        screen
            .grid
            .record_scrolled_rows(keep..screen.grid.rows.len());
        screen.grid.rows.as_deque_mut_reset_index().truncate(keep);
    }
    screen
        .grid
        .ensure_row_count(viewport.rows as usize, viewport.cols);
    screen.cursor.row = screen.cursor.row.min(viewport.rows.saturating_sub(1));
    screen.note_scrollback_reset();
    screen.trim_scrollback(viewport);
}

/// Translate retained rows when the stride between pages changes.
#[derive(Clone, Copy)]
pub(crate) struct PageRowMap {
    first: usize,
    old_stride: usize,
    new_stride: usize,
    pages: usize,
    rows: usize,
}

impl PageRowMap {
    pub(crate) fn map(
        self,
        row: usize,
    ) -> Option<usize> {
        let Some(offset) = row.checked_sub(self.first) else {
            return Some(row);
        };
        let page = offset / self.old_stride;
        let line = offset % self.old_stride;
        (page < self.pages && line < self.rows).then(|| self.first + page * self.new_stride + line)
    }
}

/// Resize existing pages or initialize page memory for an explicit request.
pub(crate) fn resize_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
    lines_per_page: u32,
) -> Option<PageRowMap> {
    let lines_per_page = lines_per_page.max(viewport.rows).max(1);
    let page_count = page_count_for_lines(lines_per_page) as usize;
    let Some(page) = screen.page_memory.as_mut() else {
        initialize_page_memory(screen, viewport, lines_per_page, page_count);
        return None;
    };

    let page0_start = page.page_starts.first().copied().unwrap_or(0);
    let old_stride = page.lines_per_page as usize;
    let new_stride = lines_per_page as usize;
    let retained_pages = page_count.min(page.page_starts.len());
    let row_map = if old_stride != new_stride {
        let retained_rows = old_stride.min(new_stride);
        for &start in &page.page_starts[..retained_pages] {
            grid::sized::erase_split_at(&mut screen.grid, start + retained_rows);
        }

        let grid = &mut screen.grid;
        let first_moved_row = page0_start + retained_rows;
        grid.record_scrolled_rows(first_moved_row..grid.rows.len());
        let mut old_rows = grid.rows.as_deque_mut_reset_index().split_off(page0_start);
        for index in 0..page_count {
            if index < retained_pages {
                grid.rows
                    .as_deque_mut_reset_index()
                    .extend(old_rows.drain(..retained_rows));
                old_rows.drain(..old_stride - retained_rows);
            }
            grid.ensure_row_count(page0_start + (index + 1) * new_stride, viewport.cols);
        }
        let row_map = PageRowMap {
            first: page0_start,
            old_stride,
            new_stride,
            pages: retained_pages,
            rows: retained_rows,
        };
        crate::screen::placement::retain_image_roots(&mut screen.images, |image| {
            let Some(row) = row_map.map(image.row) else {
                return false;
            };
            image.row = row;
            true
        });
        Some(row_map)
    } else {
        None
    };
    page.lines_per_page = lines_per_page;
    page.page_starts = (0..page_count)
        .map(|idx| page0_start + idx * new_stride)
        .collect();
    page.active_page = page.active_page.min(page.page_count().saturating_sub(1));
    page.display_top = page
        .display_top
        .min(lines_per_page.saturating_sub(viewport.rows));
    row_map
}

pub(crate) fn page_rows(screen: &Screen) -> Option<u32> {
    screen.page_memory.as_ref().map(|page| page.lines_per_page)
}

pub(crate) fn ensure_page_memory(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    if screen.page_memory.is_none() {
        resize_page_memory(screen, viewport, viewport.rows);
    }
}

pub(crate) fn page_viewport(
    screen: &Screen,
    viewport: &Viewport,
    page_number: u16,
) -> Option<Viewport> {
    let page_number = page_number.max(1) as usize;
    let Some(page) = screen.page_memory.as_ref() else {
        return (page_number == 1).then_some(screen_viewport(screen, viewport));
    };
    let page_index = page_number - 1;
    let page_start = *page.page_starts.get(page_index)?;
    Some(Viewport {
        rows: page.lines_per_page,
        cols: viewport.cols,
        top: page_start,
    })
}

pub(crate) fn select_page<'a>(
    screen: &'a mut Screen,
    viewport: &Viewport,
    target: u32,
) -> Option<&'a mut PageMemory> {
    let page = screen.page_memory.as_mut()?;
    let target = target.min(page.page_count().saturating_sub(1));
    if page.active_page != target {
        page.active_page = target;
        let limit = page_cursor_col_limit(screen, viewport, screen.cursor.row);
        screen.cursor.col = screen.cursor.col.min(limit);
    }
    screen.page_memory.as_mut()
}

fn page_cursor_col_limit(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> u32 {
    let index = visible_row_index(screen, viewport, row);
    let cols = screen.grid.rows.get(index).map_or(viewport.cols, |row| {
        row.line_attr.display_cols(viewport.cols)
    });
    cols.saturating_sub(1)
}

pub(super) fn resize_page_grid(
    screen: &mut Screen,
    old_viewport: &Viewport,
    new_viewport: &Viewport,
    lines_per_page: u32,
) -> Option<PageRowMap> {
    let logical_view = |screen: &Screen| {
        screen
            .page_memory
            .as_ref()
            .map(|page| (page.active_page, page.display_top))
    };
    let old_view = logical_view(screen);
    let old_cols = old_viewport.cols;
    let new_cols = new_viewport.cols;
    let row_map = if new_viewport.rows != old_viewport.rows {
        resize_page_memory(
            screen,
            &Viewport {
                cols: old_cols,
                ..*new_viewport
            },
            lines_per_page,
        )
    } else {
        None
    };

    // Page starts and cursor rows address fixed slots. Reflowing or trimming
    // the grid as scrollback would shift those slots and could discard pages.
    if new_cols != old_cols {
        resize_fixed_rows(&mut screen.grid, 0, new_cols);
    }
    let view_changed = logical_view(screen) != old_view;
    let resize_cursor = |mut cursor: grid::Cursor| {
        let row = cursor.row.min(new_viewport.rows.saturating_sub(1));
        // A height-only resize preserves pending wrap on the original row.
        if new_cols != old_cols || view_changed || row != cursor.row {
            cursor.col = cursor
                .col
                .min(page_cursor_col_limit(screen, new_viewport, row));
        }
        cursor.row = row;
        cursor
    };
    let cursor = resize_cursor(screen.cursor);
    screen.saved_cursor = screen.saved_cursor.map(|mut saved| {
        saved.cursor = resize_cursor(saved.cursor);
        saved
    });
    screen.cursor = cursor;
    screen.note_scrollback_reset();
    row_map
}

pub(super) fn resize_fixed_rows(
    grid: &mut grid::Grid,
    first_row: usize,
    new_cols: u32,
) {
    grid::sized::erase_outside_size(grid, first_row, new_cols as usize, u32::MAX);
    for row in grid
        .rows
        .as_deque_mut_reset_index()
        .iter_mut()
        .skip(first_row)
    {
        let cols = row.line_attr.display_cols(row.len());
        let new_display_cols = row.line_attr.display_cols(new_cols);
        if new_cols < row.len() && row.has_wide_cells {
            // The cuts can split different glyphs on DEC wide rows.
            // A one-column row can retain a clipped anchor for growth.
            for cut in [new_display_cols, new_cols] {
                if cut > 1 {
                    row.erase_wide_at_cut(
                        cut as usize,
                        grid.default_fg,
                        grid.default_fg_source,
                        grid.default_bg,
                        grid.default_bg_source,
                    );
                }
            }
        }
        if row.wrapped {
            row.wrap_end = Some(
                row.wrap_end
                    .unwrap_or(cols as usize)
                    .min(cols.min(new_display_cols) as usize),
            );
        }
        row.resize_styled(
            new_cols,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
        if cols == 1
            && new_display_cols > 1
            && row.wrap_end == Some(1)
            && row.grapheme_span_at(0).is_some_and(|span| span.end == 2)
        {
            row.wrap_end = Some(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;
    use crate::view::reset_viewport;
    use crate::view::scroll_viewport_up;

    #[test]
    fn hard_reset_restores_scrolling_after_page_memory_activation() {
        let mut term = TestTerm::new(20, 5, 1000, 16, 8);
        for i in 0..20 {
            term.process(format!("line{i}\r\n").as_bytes());
        }
        let viewport = term.inner.pane.viewport;
        assert!(
            scroll_viewport_up(
                &term.inner.pane.active,
                &viewport,
                &mut term.inner.view.viewport_offset,
                5
            ) > 0
        );
        reset_viewport(
            &term.inner.pane.active,
            &mut term.inner.view.viewport_offset,
        );

        // Explicit page selection activates VT420 page memory.
        term.process(b"\x1b[1U");
        let viewport = term.inner.pane.viewport;
        assert_eq!(
            scroll_viewport_up(
                &term.inner.pane.active,
                &viewport,
                &mut term.inner.view.viewport_offset,
                5
            ),
            0
        );

        term.process(b"\x1bc");
        assert!(term.inner.pane.active.page_memory.is_none());
        assert!(
            term.inner.pane.active.grid.rows.len() < 144,
            "hard reset should drop the page-memory padding rather than leave it as scrollback"
        );

        for i in 0..20 {
            term.process(format!("after{i}\r\n").as_bytes());
        }
        let viewport = term.inner.pane.viewport;
        assert!(
            scroll_viewport_up(
                &term.inner.pane.active,
                &viewport,
                &mut term.inner.view.viewport_offset,
                5
            ) > 0
        );
    }

    #[test]
    fn leaving_page_memory_applies_the_current_scrollback_budget() {
        let mut term = TestTerm::new(8, 3, 20, 16, 8);
        term.process(b"old\r\nnewer\r\nkeep\r\nstill\r\nlast");
        term.process(b"\x1b[1Uother page");
        term.set_scrollback_policy(1);
        assert!(term.pane.active.grid.rows.len() > 4);

        term.process(b"\x1b[!p");

        assert!(term.pane.active.page_memory.is_none());
        assert_eq!(term.pane.active.grid.total_popped, 1);
        assert_eq!(term.pane.active.grid.rows.len(), 4);
        assert_eq!(
            term.pane.active.grid.rows[0].cells.concat().trim_end(),
            "newer"
        );
        assert_eq!(term.row_text(2).trim_end(), "last");
    }

    #[test]
    fn growing_page_stride_preserves_adjacent_pages() {
        let mut term = TestTerm::new_80x24();
        term.process(b"A\x1b_Ga=T,f=32,s=1,v=1,i=1,C=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[1UB\x1b_Ga=T,f=32,s=1,v=1,i=2,C=1;AP8A/w==\x1b\\\x1b[1V");
        term.resize(80, 25);
        assert_eq!(term.row_text(0).trim_end(), "A");
        assert_eq!(term.row_text(24).trim_end(), "");
        term.process(b"\x1b[1U");
        assert_eq!(term.row_text(0).trim_end(), "B");
        let anchors: Vec<_> = term
            .pane
            .active
            .images
            .values()
            .map(|image| (image.row, image.col))
            .collect();
        assert_eq!(anchors, [(0, 1), (25, 1)]);
    }

    #[test]
    fn growing_page_stride_moves_shell_integration_rows() {
        for resize_while_in_alternate in [false, true] {
            let mut term = TestTerm::new(12, 6, 100, 16, 8);
            term.process(b"\x1b]133;A\x07first\x1b]133;D;3\x07");
            term.process(b"\x1b[1U\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07out");
            assert_eq!(term.pane.metadata.current_prompt_row, Some(6));
            if resize_while_in_alternate {
                term.process(b"\x1b[?47h");
            }

            term.resize(12, 8);
            if resize_while_in_alternate {
                term.process(b"\x1b[?47l");
            }
            term.process(b"\x1b]133;D;7\x07");

            assert_eq!(term.pane.metadata.current_prompt_row, Some(8));
            assert!(!term.pane.metadata.command_metas.contains_key(&6));
            let meta = &term.pane.metadata.command_metas[&8];
            assert_eq!((meta.command_row, meta.command_col), (Some(8), Some(2)));
            assert_eq!((meta.output_row, meta.output_col), (Some(9), Some(0)));
            assert_eq!((meta.finished_row, meta.finished_col), (Some(9), Some(3)));
            assert_eq!(term.visible_row(0).marks.exit_status, Some(7));
            term.process(b"\x1b[1V");
            assert_eq!(term.visible_row(0).marks.exit_status, Some(3));
        }
    }

    #[test]
    fn shrinking_page_stride_drops_only_each_pages_truncated_rows() {
        let mut term = TestTerm::new_80x24();
        term.allow_host_resize();
        term.process(b"\x1b[1U\x1b[1V\x1b[25tA");
        term.process(b"\x1b[1U\x1b[HB\x1b[1V\x1b[1;2HC\x1b[S\x1b[24;1HZ");
        term.process(b"\x1b[24t");
        assert_eq!(term.row_text(0).trim_end(), "AC");
        assert_eq!(term.row_text(23).trim_end(), "");
        term.process(b"\x1b[1U");
        assert_eq!(term.row_text(0).trim_end(), "B");
    }

    #[test]
    fn host_resize_preserves_page_rows_with_small_scrollback_limit() {
        for new_cols in [4, 5, 6] {
            let mut term = TestTerm::new(5, 6, 100, 16, 8);
            term.process(b"12345\x1b[1UABCDE\r\nFGHIJ\x1b[2;3H");

            term.resize(new_cols, 5);

            let retained_cols = new_cols.min(5) as usize;
            assert_eq!(term.row_text(0).trim_end(), &"ABCDE"[..retained_cols]);
            assert_eq!(term.row_text(1).trim_end(), &"FGHIJ"[..retained_cols]);
            assert_eq!(term.cursor(), (1, 2));
            term.process(b"\x1b[1V");
            assert_eq!(term.row_text(0).trim_end(), &"12345"[..retained_cols]);
        }
    }

    #[test]
    fn narrowing_a_page_erases_a_split_wide_glyph() {
        let mut term = TestTerm::new(4, 4, 100, 16, 8);
        term.process("\x1b[1Uab界".as_bytes());
        assert_eq!(term.visible_row(0).cells(), &["a", "b", "界", ""]);

        term.resize(3, 4);
        assert_eq!(term.visible_row(0).cells(), &["a", "b", " "]);
        term.resize(4, 4);
        assert_eq!(term.visible_row(0).cells(), &["a", "b", " ", " "]);
    }

    #[test]
    fn narrowing_a_page_erases_glyphs_split_at_the_dec_display_width() {
        for line_attr in [3, 4, 6] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            term.process(format!("\x1b[1U\x1b#{line_attr}ab界").as_bytes());
            assert_eq!(&term.visible_row(0).cells()[..4], &["a", "b", "界", ""]);

            term.resize(6, 4);
            assert_eq!(&term.visible_row(0).cells()[..3], &["a", "b", " "]);
            term.resize(8, 4);
            assert_eq!(&term.visible_row(0).cells()[..4], &["a", "b", " ", " "]);
        }
    }

    #[test]
    fn growing_a_dec_page_row_restores_its_one_column_wide_anchor() {
        for line_attr in [3, 4, 6] {
            for narrow_cols in [1, 2, 3] {
                let mut term = TestTerm::new(4, 4, 100, 16, 8);
                term.process(format!("\x1b[1U\x1b#{line_attr}界Z").as_bytes());
                assert!(term.visible_row(0).wrapped);

                term.resize(narrow_cols, 4);
                assert_eq!(term.visible_row(0).cells()[0], "界");
                term.resize(4, 4);
                assert_eq!(&term.visible_row(0).cells()[..3], &["界", "", " "]);
                assert_eq!(term.visible_row(0).wrap_end, Some(2));
                assert_eq!(term.cell_char(1, 0), 'Z');
            }
        }
    }

    #[test]
    fn narrowing_a_page_clamps_the_cursor_to_the_double_width_row() {
        for restore in [false, true] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            term.process(b"\x1b[1U\x1b#6abc");
            if restore {
                term.process(b"\x1b7\x1b[2;1H");
            }

            term.resize(6, 4);
            if restore {
                term.process(b"\x1b8");
            }

            assert_eq!(term.cursor(), (0, 2));
            term.process(b"X");
            assert_eq!(term.row_text(0), "abX   ");
            assert_eq!(term.row_text(1), "      ");
        }
    }

    #[test]
    fn shrinking_a_page_clamps_cursors_moved_to_a_double_width_row() {
        for col in [5, 8] {
            let mut term = TestTerm::new(8, 4, 100, 16, 8);
            term.process(format!("\x1b[V\x1b[3;1H\x1b#6abc\x1b[4;{col}H\x1b7").as_bytes());

            term.resize(8, 3);

            assert_eq!(term.cursor(), (2, 3));
            term.process(b"\x1b[H\x1b8");
            assert_eq!(term.cursor(), (2, 3));
            term.process(b"X");
            assert_eq!(term.row_text(2), "abcX    ");
        }
    }

    #[test]
    fn changing_pages_clamps_the_cursor_to_the_destination_row_width() {
        for (source, destination, command) in
            [(1, 2, "\x1b[2 P"), (1, 2, "\x1b[1 Q"), (2, 1, "\x1b[1 R")]
        {
            let mut term = TestTerm::new_80x24();
            term.process(
                format!("\x1b[{destination} P\x1b[3;1H\x1b#6\x1b[{source} P\x1b[3;60H").as_bytes(),
            );

            term.process(command.as_bytes());

            assert_eq!(term.cursor(), (2, 39));
            term.process(b"X");
            assert_eq!(term.cell_char(2, 39), 'X');
            assert_eq!(term.cell_char(3, 0), ' ');
        }
    }

    #[test]
    fn height_only_resize_preserves_saved_pending_wrap() {
        for rows in [3, 5] {
            let mut term = TestTerm::new(4, 4, 100, 16, 8);
            term.process(b"\x1b[Vabcd\x1b7\x1b[H");
            term.resize(4, rows);
            term.process(b"\x1b8X");

            assert_eq!(term.row_text(0), "abcd");
            assert_eq!(term.row_text(1), "X   ");
        }
    }

    #[test]
    fn full_viewport_scroll_at_end_of_page_keeps_other_pages_intact() {
        for command in [b"\x1b[S".as_slice(), b"\n", b"\x1bD", b"\x1bE"] {
            let mut term = TestTerm::new(5, 6, 100, 16, 8);
            term.process(b"12345\x1b[1UABCDE\r\nFGHIJ\x1b[6;1H");

            term.process(command);

            assert_eq!(term.row_text(0), "FGHIJ");
            assert_eq!(term.row_text(5), "     ");
            term.process(b"\x1b[1V");
            assert_eq!(term.row_text(0), "12345");
        }
    }

    #[test]
    fn applying_settings_keeps_live_pages_outside_the_scrollback_limit() {
        let mut term = TestTerm::new(5, 6, 2, 16, 8);
        term.process(b"12345\x1b[1UABCDE");
        let config = config41::Config {
            scrollback_lines: 2,
            ..Default::default()
        };
        term.inner
            .apply_settings(crate::settings::RuntimeSettings::from(&config));
        assert_eq!(term.row_text(0), "ABCDE");
        term.process(b"\x1b[1V");
        assert_eq!(term.row_text(0), "12345");
    }

    #[test]
    fn line_feed_advances_the_view_within_a_long_page() {
        let mut term = TestTerm::new(5, 6, 100, 16, 8);
        term.process(b"\x1b[72tABCDE\r\nFGHIJ\x1b[6;1H");

        term.process(b"\n");

        assert_eq!(term.row_text(0), "FGHIJ");
        assert_eq!(term.grid_row(0).cells.concat(), "ABCDE");
    }
}
