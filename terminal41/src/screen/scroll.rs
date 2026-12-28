use super::Screen;
use super::grid;
use super::grid::Viewport;
use super::page_memory_active;
use super::screen_viewport;

#[derive(Clone, Copy)]
pub(crate) enum ScrollRegion {
    /// Scrolling up advances the viewport and can retain ejected rows.
    Viewport,
    /// Scroll whole rows without advancing the page view.
    Rows { top: u32, bottom: u32 },
    /// Scroll only the columns between the screen's horizontal margins.
    Rectangle { top: u32, bottom: u32 },
}

pub(crate) fn margin_scroll_region(
    screen: &Screen,
    viewport: &Viewport,
) -> ScrollRegion {
    if screen.left_margin != 0 || screen.right_margin < viewport.cols.saturating_sub(1) {
        ScrollRegion::Rectangle {
            top: screen.scroll_top,
            bottom: screen.scroll_bottom,
        }
    } else {
        full_width_scroll_region(screen, viewport)
    }
}

pub(crate) fn full_width_scroll_region(
    screen: &Screen,
    viewport: &Viewport,
) -> ScrollRegion {
    if screen.scroll_top == 0 && screen.scroll_bottom == viewport.rows - 1 {
        ScrollRegion::Viewport
    } else {
        ScrollRegion::Rows {
            top: screen.scroll_top,
            bottom: screen.scroll_bottom,
        }
    }
}

pub(crate) fn preserves_top_origin_scrollback(
    screen: &Screen,
    requested: bool,
) -> bool {
    requested && !page_memory_active(screen)
}

pub(crate) fn scroll_up(
    screen: &mut Screen,
    viewport: &Viewport,
    region: ScrollRegion,
    count: u32,
    preserve_top_origin_scrollback: bool,
) {
    screen.scroll_generation = screen.scroll_generation.wrapping_add(1);
    match region {
        ScrollRegion::Viewport => scroll_full_viewport_up(screen, viewport, count),
        ScrollRegion::Rows { top, bottom } => {
            let preserve = preserves_top_origin_scrollback(screen, preserve_top_origin_scrollback);
            grid::scroll_up_in_region_with_scrollback_policy(
                &mut screen.grid,
                viewport,
                &mut screen.images,
                top,
                bottom,
                count,
                preserve,
            );
        }
        ScrollRegion::Rectangle { top, bottom } => grid::scroll_up_in_rect(
            &mut screen.grid,
            viewport,
            &mut screen.images,
            top,
            bottom,
            screen.left_margin,
            screen.right_margin,
            count,
        ),
    }
}

pub(crate) fn scroll_down(
    screen: &mut Screen,
    viewport: &Viewport,
    region: ScrollRegion,
    count: u32,
) {
    screen.scroll_generation = screen.scroll_generation.wrapping_add(1);
    let (top, bottom) = match region {
        ScrollRegion::Viewport => (0, viewport.rows - 1),
        ScrollRegion::Rows { top, bottom } => (top, bottom),
        ScrollRegion::Rectangle { top, bottom } => {
            grid::scroll_down_in_rect(
                &mut screen.grid,
                viewport,
                &mut screen.images,
                top,
                bottom,
                screen.left_margin,
                screen.right_margin,
                count,
            );
            return;
        }
    };
    grid::scroll_down_in_region(
        &mut screen.grid,
        viewport,
        &mut screen.images,
        top,
        bottom,
        count,
    );
}

fn scroll_full_viewport_up(
    screen: &mut Screen,
    viewport: &Viewport,
    count: u32,
) {
    if let Some(page) = &mut screen.page_memory {
        let max_top = page.lines_per_page.saturating_sub(viewport.rows);
        let advance = count.min(max_top.saturating_sub(page.display_top));
        page.display_top = (page.display_top + advance).min(max_top);
        let count = count - advance;
        if count == 0 {
            return;
        }
        let view = screen_viewport(screen, viewport);
        // At the end of a page, eject rows within the view without shifting
        // the backing indices of the other pages.
        grid::scroll_up_in_region(
            &mut screen.grid,
            &view,
            &mut screen.images,
            0,
            view.rows - 1,
            count,
        );
    } else {
        let popped_before = screen.grid.total_popped;
        for _ in 0..count {
            screen.grid.push_visible_row(viewport);
        }
        screen
            .images
            .trim_front(screen.grid.total_popped - popped_before);
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    #[test]
    fn counted_scroll_consumes_the_remainder_at_a_page_boundary() {
        for scroll in [b"\x1b[2S".as_slice(), b"\x1b[S\x1b[S"] {
            let mut term = TestTerm::new_80x24();
            term.allow_host_resize();
            term.process(b"\x1b[1U\x1b[1V\x1b[25tA\r\nB\r\nC\x1b[1U\x1b[HNEXT\x1b[1V");
            term.process(scroll);
            assert_eq!(term.row_text(0).trim_end(), "C");

            term.process(b"\x1b[1U");
            assert_eq!(term.row_text(0).trim_end(), "NEXT");
        }
    }

    #[test]
    fn partial_scroll_in_a_tall_page_keeps_header_and_footer_fixed() {
        for scroll in [b"\x1b[2S".as_slice(), b"\x1b[S\x1b[S"] {
            let mut term = TestTerm::new_80x24();
            term.allow_host_resize();
            term.process(b"\x1b[1 P\x1b[25tH\r\nA\r\nB\r\nC\r\nF\x1b[2;4r");
            term.process(scroll);
            for (row, expected) in ['H', 'C', ' ', ' ', 'F'].into_iter().enumerate() {
                assert_eq!(term.cell_char(row as u32, 0), expected);
            }
        }
    }

    #[test]
    fn top_origin_partial_scroll_does_not_move_page_backing_rows() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[1U\x1b[HNEXT\x1b[1VA\r\nB\r\nC\r\nD\x1b[1;3r");
        let rows_before = term.pane.active.grid.rows.len();

        term.process(b"\x1b[2S");
        assert_eq!(term.pane.active.grid.rows.len(), rows_before);
        assert_eq!(term.row_text(0).trim_end(), "C");
        assert_eq!(term.row_text(3).trim_end(), "D");

        term.process(b"\x1b[1U");
        assert_eq!(term.row_text(0).trim_end(), "NEXT");
    }

    #[test]
    fn counted_scroll_moves_only_cells_inside_both_margins() {
        let mut term = TestTerm::new(6, 5, 10, 16, 8);
        term.process(b"0aaa0\r\n1bbb1\r\n2ccc2\r\n3ddd3\r\n4eee4");
        term.process(b"\x1b[2;4r\x1b[?69h\x1b[2;4s\x1b[2S");
        let rows = |term: &TestTerm| (0..5).map(|row| term.row_text(row)).collect::<Vec<_>>();
        assert_eq!(
            rows(&term),
            ["0aaa0 ", "1ddd1 ", "2   2 ", "3   3 ", "4eee4 "]
        );

        term.process(b"\x1b[2T");
        assert_eq!(
            rows(&term),
            ["0aaa0 ", "1   1 ", "2   2 ", "3ddd3 ", "4eee4 "]
        );
        assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
    }
}
