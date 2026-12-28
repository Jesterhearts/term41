use smol_str::SmolStr;

use crate::Screen;
use crate::Viewport;
use crate::parser::BorrowedParams;
use crate::parser::write::translated_fill_codepoint;
use crate::screen;
use crate::screen::grid;

#[derive(Debug, Clone)]
pub(crate) struct RectAction {
    bounds: Rect<u16>,
    operation: Operation,
}

#[derive(Debug, Clone)]
enum Operation {
    Erase,
    SelectiveErase,
    Fill(char),
    Copy {
        source_page: u16,
        destination: CopyDestination,
    },
    EditAttrs {
        edit: grid::AttrEdit,
        sgr_params: Vec<u16>,
    },
}

#[derive(Debug, Clone)]
struct CopyDestination {
    top: u16,
    left: u16,
    page: u16,
}

#[derive(Debug, Clone)]
struct Rect<T> {
    top: T,
    left: T,
    bottom: T,
    right: T,
}

fn read_bounds(params: &mut impl Iterator<Item = u16>) -> Rect<u16> {
    Rect {
        top: params.next().unwrap_or(0),
        left: params.next().unwrap_or(0),
        bottom: params.next().unwrap_or(0),
        right: params.next().unwrap_or(0),
    }
}

pub(super) fn parse(
    opcode: char,
    params: BorrowedParams<'_>,
) -> Option<RectAction> {
    let mut params = params
        .iter()
        .map(|group| group.first().copied().unwrap_or(0));
    let (bounds, operation) = match opcode {
        'z' => (read_bounds(&mut params), Operation::Erase),
        '{' => (read_bounds(&mut params), Operation::SelectiveErase),
        'x' => {
            let fill = params.next().unwrap_or(0x20);
            let ch = match fill {
                32..=126 | 160..=255 => char::from(fill as u8),
                _ => return None,
            };
            (read_bounds(&mut params), Operation::Fill(ch))
        }
        'v' => {
            let bounds = read_bounds(&mut params);
            let source_page = params.next().unwrap_or(1);
            let destination = CopyDestination {
                top: params.next().unwrap_or(0),
                left: params.next().unwrap_or(0),
                page: params.next().unwrap_or(1),
            };
            (
                bounds,
                Operation::Copy {
                    source_page,
                    destination,
                },
            )
        }
        'r' | 't' => {
            let bounds = read_bounds(&mut params);
            let edit = if opcode == 'r' {
                grid::AttrEdit::Apply
            } else {
                grid::AttrEdit::Toggle
            };
            let sgr_params = params.collect();
            (bounds, Operation::EditAttrs { edit, sgr_params })
        }
        _ => return None,
    };
    Some(RectAction { bounds, operation })
}

fn resolve_coordinate(
    value: u16,
    default: u32,
    origin: u32,
    last: u32,
) -> u32 {
    if value == 0 {
        default
    } else {
        origin.saturating_add(u32::from(value) - 1).min(last)
    }
}

fn coordinate_bounds(
    screen: &Screen,
    view: &Viewport,
) -> Rect<u32> {
    let page_bottom = view.rows.saturating_sub(1);
    let page_right = view.cols.saturating_sub(1);
    if screen.origin_mode {
        Rect {
            top: screen.scroll_top.min(page_bottom),
            left: screen.left_margin.min(page_right),
            bottom: screen.scroll_bottom.min(page_bottom),
            right: screen.right_margin.min(page_right),
        }
    } else {
        Rect {
            top: 0,
            left: 0,
            bottom: page_bottom,
            right: page_right,
        }
    }
}

fn resolve_bounds(
    bounds: Rect<u16>,
    limits: Rect<u32>,
) -> Rect<u32> {
    Rect {
        top: resolve_coordinate(bounds.top, limits.top, limits.top, limits.bottom),
        left: resolve_coordinate(bounds.left, limits.left, limits.left, limits.right),
        bottom: resolve_coordinate(bounds.bottom, limits.bottom, limits.top, limits.bottom),
        right: resolve_coordinate(bounds.right, limits.right, limits.left, limits.right),
    }
}

fn video_attributes(attrs: font41::attrs::CellAttrs) -> u16 {
    use font41::attrs::CellAttrs as A;
    (u16::from(attrs.contains(A::PROTECTED)) << 2)
        | (u16::from(attrs.contains(A::HIDDEN)) << 3)
        | (u16::from(attrs.intersects(A::UNDERLINE_MASK)) << 4)
        | (u16::from(attrs.contains(A::REVERSE)) << 5)
        | (u16::from(attrs.intersects(A::BLINK | A::RAPID_BLINK)) << 6)
        | (u16::from(attrs.contains(A::BOLD)) << 7)
}

pub(super) fn checksum(
    screen: &Screen,
    viewport: &Viewport,
    params: BorrowedParams<'_>,
    flags: u16,
) -> u16 {
    use screen::row::CellSpace;
    let mut values = params.iter().skip(1).map(|group| group[0]);
    let page = values.next().unwrap_or(0);
    let Some(view) = screen::page_viewport(screen, viewport, page) else {
        return 0;
    };
    let bounds = resolve_bounds(read_bounds(&mut values), coordinate_bounds(screen, &view));
    let mut sum = 0u16;
    let mut first = true;
    let full = flags & 16 != 0;
    for y in bounds.top..=bounds.bottom {
        let row = screen.grid.rows.get(view.top + y as usize);
        for x in bounds.left..=bounds.right {
            let x = x as usize;
            let cell = row.filter(|r| x < r.cells.len());
            let ch = cell.map_or(Some(' '), |r| r.cells[x].chars().next());
            let attrs = cell.map(|r| r.meta[x].attrs).unwrap_or_default();
            if ch == Some(' ') {
                let printed = cell.is_some_and(|r| r.meta[x].space() == CellSpace::Printed);
                if !printed && flags & 12 == 0 {
                    continue;
                }
                if !first && flags & 4 == 0 && attrs.is_empty() {
                    continue;
                }
            }
            let code = match ch {
                None if full => continue,
                Some(ch) if full => ch as u16,
                Some('\x7f' | '\u{ff}') => 0,
                Some(c @ (' '..='~' | '\u{80}'..='\u{9f}' | '\u{a1}'..='\u{fe}')) => c as u16 & 127,
                _ => 27,
            };
            sum = sum.wrapping_add(code);
            if flags & 2 == 0 {
                sum = sum.wrapping_add(video_attributes(attrs));
            }
            first = false;
        }
        first = false;
    }
    if flags & 1 == 0 {
        sum.wrapping_neg()
    } else {
        sum
    }
}

pub(super) fn apply(
    screen: &mut Screen,
    viewport: &Viewport,
    action: RectAction,
) {
    let source_page = match &action.operation {
        Operation::Copy {
            source_page,
            destination,
        } => {
            let last_page = (*source_page).max(destination.page);
            // Activation leaves scrollback, so check both pages first.
            if u32::from(last_page) > screen::available_page_count(screen, viewport) {
                return;
            }
            if last_page > 1 {
                screen::ensure_page_memory(screen, viewport);
            }
            *source_page
        }
        _ => screen
            .page_memory
            .as_ref()
            .map_or(1, |page| page.active_page as u16 + 1),
    };
    let Some(view) = screen::page_viewport(screen, viewport, source_page) else {
        return;
    };
    let Rect {
        top,
        left,
        bottom,
        right,
    } = resolve_bounds(action.bounds, coordinate_bounds(screen, &view));

    match action.operation {
        // A stream can start farther right than it ends when it spans multiple
        // rows.
        Operation::EditAttrs { edit, sgr_params } => grid::edit_attrs_rect(
            &mut screen.grid,
            &view,
            top,
            left,
            bottom,
            right,
            &sgr_params,
            screen.attr_change_extent,
            edit,
        ),
        _ if top > bottom || left > right => {}
        Operation::Erase => grid::erase_rect(
            &mut screen.grid,
            &view,
            &mut screen.images,
            top,
            left,
            bottom,
            right,
        ),
        Operation::SelectiveErase => grid::erase_rect_selective(
            &mut screen.grid,
            &view,
            &mut screen.images,
            top,
            left,
            bottom,
            right,
        ),
        Operation::Fill(ch) => {
            let mut buf = [0; 4];
            let text = translated_fill_codepoint(screen, ch)
                .unwrap_or_else(|| SmolStr::new(ch.encode_utf8(&mut buf)));
            grid::fill_rect(
                &mut screen.grid,
                &view,
                &mut screen.images,
                top,
                left,
                bottom,
                right,
                text,
                &screen.pen,
            );
        }
        Operation::Copy { destination, .. } => {
            let Some(dst_view) = screen::page_viewport(screen, viewport, destination.page) else {
                return;
            };
            let limits = coordinate_bounds(screen, &dst_view);
            let dst_top =
                resolve_coordinate(destination.top, limits.top, limits.top, limits.bottom);
            let dst_left =
                resolve_coordinate(destination.left, limits.left, limits.left, limits.right);
            let bottom = top + (bottom - top).min(limits.bottom - dst_top);
            let right = left + (right - left).min(limits.right - dst_left);
            grid::copy_rect(
                &mut screen.grid,
                &view,
                &mut screen.images,
                top,
                left,
                bottom,
                right,
                dst_top,
                dst_left,
                &dst_view,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use font41::attrs::CellAttrs;

    use crate::selection::SelectionMode;
    use crate::selection::extend_selection;
    use crate::selection::start_selection;
    use crate::test_support::TestTerm;

    #[test]
    fn deccra_copies_between_pages() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1U\x1b[1;1HZ");
        assert_eq!(
            term.cell_char(0, 0),
            'Z',
            "page 2 receives printable writes"
        );
        term.process(b"\x1b[1V\x1b[1;1;1;1;2;1;1;1$v");
        assert_eq!(term.cell_char(0, 0), 'Z', "page 1 receives the copy");
        term.process(b"\x1b[1U");
        assert_eq!(term.cell_char(0, 0), 'Z', "page 2 keeps the source cell");
    }

    #[test]
    fn deccra_rejects_unavailable_pages_without_leaving_scrollback() {
        let mut term = TestTerm::new_80x24();
        for _ in 0..25 {
            term.process(b"X\r\n");
        }
        assert_eq!(term.scroll_viewport_up(1), 1);

        for command in [b"\x1b[1;1;1;1;7;1;1;1$v", b"\x1b[1;1;1;1;1;1;1;7$v"] {
            term.process(command);
            assert!(term.pane.active.page_memory.is_none());
            assert_eq!(term.viewport_offset(), 1);
        }
    }

    #[test]
    fn deccra_can_initialize_page_memory_to_copy_to_the_last_available_page() {
        let mut term = TestTerm::new_80x24();
        term.process(b"X\x1b[1;1;1;1;1;1;1;6$v\x1b[6 P");
        assert_eq!(term.cell_char(0, 0), 'X');
    }

    #[test]
    fn deccra_defaults_both_pages_to_page_one() {
        let mut term = TestTerm::new(3, 3, 10, 16, 8);
        term.process(b"A\x1b[1UB\x1b[1;1;1;1;;2;2$v");
        assert_eq!(term.row_text(0), "B  ");
        assert_eq!(term.row_text(1), "   ");
        term.process(b"\x1b[1V");
        assert_eq!(term.row_text(0), "A  ");
        assert_eq!(term.row_text(1), " A ");
    }

    #[test]
    fn copy_can_read_beyond_the_visible_rows_of_another_page() {
        let mut term = TestTerm::new(5, 36, 10, 16, 8);
        term.allow_host_resize();
        term.process(b"\x1b[2 P\x1b[72t\x1b[88;37;1;37;1$x");
        assert_eq!(term.cell_char(35, 0), ' ');
        term.process(b"\x1b[36;1H\n");
        assert_eq!(term.cell_char(35, 0), 'X');
        term.process(b"\x1b[1V\x1b[37;1;37;1;2;10;1;1$v");
        assert_eq!(term.cell_char(9, 0), 'X');
        term.process(b"\x1bc");
        assert_eq!(term.total_rows(), 36);
        assert!(term.effects.resize_request.is_none());
    }

    #[test]
    fn decsera_skips_protected_cells() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1\"qA\x1b[0\"qB\x1b[1;1;1;2${");
        assert_eq!(term.cell_char(0, 0), 'A');
        assert_eq!(term.cell_char(0, 1), ' ');
    }

    #[test]
    fn deccara_and_decrara_use_vt420_opcodes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"X\x1b[1;1;1;1;1$r");
        assert!(term.visible_row(0).meta[0].attrs.contains(CellAttrs::BOLD));
        term.process(b"\x1b[1;1;1;1;1$t");
        assert!(!term.visible_row(0).meta[0].attrs.contains(CellAttrs::BOLD));
    }

    #[test]
    fn decsace_switches_between_stream_and_rectangle_extent() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1;2HA\x1b[3;2HB");

        term.process(b"\x1b[1;2;3;2;1$r");
        assert!(term.visible_row(0).meta[1].attrs.contains(CellAttrs::BOLD));
        assert!(!term.visible_row(1).meta[1].attrs.contains(CellAttrs::BOLD));
        assert!(term.visible_row(2).meta[1].attrs.contains(CellAttrs::BOLD));

        term.process(b"\x1b[2*x\x1b[1;2;3;2;1$r");
        assert!(term.visible_row(1).meta[1].attrs.contains(CellAttrs::BOLD));
    }

    #[test]
    fn rectangle_coordinates_default_and_clip_to_page_bounds() {
        let mut term = TestTerm::new(3, 3, 10, 16, 8);
        term.process(b"\x1b[88;1;1;3;3$x\x1b[2;2;0;0$z\x1b[99;99;99;99$z");
        assert_eq!(term.row_text(0), "XXX");
        assert_eq!(term.row_text(1), "X  ");
        assert_eq!(term.row_text(2), "X  ");
        term.process(b"\x1b[89;99;99;99;99$x\x1b[2;2;;;1$r");
        assert_eq!(term.row_text(2), "X Y");
        assert!(term.visible_row(2).meta[2].attrs.contains(CellAttrs::BOLD));
    }

    #[test]
    fn fill_and_copy_use_the_current_origin() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[2;4r\x1b[?6h");
        term.process(b"\x1b[65;1;1;1;1$x\x1b[1;1;1;1;1;2;2;1$v");
        assert_eq!(term.row_text(0), "          ");
        assert_eq!(term.row_text(1), "  A       ");
        assert_eq!(term.row_text(2), "   A      ");
    }

    #[test]
    fn origin_relative_fill_clips_omitted_and_oversized_coordinates_to_margins() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[2;4r\x1b[?6h\x1b[65$x");
        assert_eq!(term.row_text(0), "          ");
        assert_eq!(term.row_text(1), "  AAAA    ");
        assert_eq!(term.row_text(2), "  AAAA    ");
        assert_eq!(term.row_text(3), "  AAAA    ");
        assert_eq!(term.row_text(4), "          ");

        term.process(b"\x1b[66;99;99;99;99$x");
        assert_eq!(term.row_text(3), "  AAAB    ");
        assert_eq!(term.row_text(4), "          ");
    }

    #[test]
    fn origin_relative_copy_clips_the_destination_to_both_margins() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[2;4r\x1b[?6h");
        term.process(b"\x1b[65;1;1;2;3$x\x1b[1;1;2;3;1;3;4;1$v");
        assert_eq!(term.row_text(3), "     A    ");
        assert_eq!(term.row_text(4), "          ");
    }

    #[test]
    fn rectangular_edits_after_resize() {
        let cases: &[(&[u8], &str, &str)] = &[
            (b"\x1b[1;1;5;2$z", "  CDE", "     "),
            (b"\x1b[1;1;5;2${", "  CDE", "     "),
            (b"\x1b[88;1;1;5;2$x", "XXCDE", "XX   "),
            (b"\x1b[1;1;1;5;1;5;1;1$v", "ABCDE", "ABCDE"),
            (b"\x1b[5;1;5;2;1;1;1;1$v", "  CDE", "     "),
        ];
        for &(command, first, last) in cases {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(command);

            assert_eq!(term.row_text(0), first, "{command:?}");
            assert_eq!(term.row_text(4), last, "{command:?}");
            assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        }
    }

    #[test]
    fn rectangle_edits_in_wide_wrap_gap_survive_copy_search_and_reflow() {
        let fill = b"\x1b[88;1;6;1;6$x".as_slice();
        let copy = b"\x1b[3;1;3;1;1;1;6;1$v".as_slice();
        for edit in [fill, copy] {
            let mut term = TestTerm::new(6, 4, 100, 16, 8);
            term.process("abcde\u{754c}\r\nX".as_bytes());
            term.process(edit);

            let start = start_selection(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                0,
                0,
                SelectionMode::Char,
            )
            .unwrap();
            let selection = extend_selection(
                &start,
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                0,
                1,
            );
            assert_eq!(
                crate::selection::selection_text(selection.as_ref(), &term.pane.active).as_deref(),
                Some("abcdeX\u{754c}"),
            );
            term.inner.update_search(crate::view::SearchAction::Open);
            term.inner
                .update_search(crate::view::SearchAction::Append("abcdeX"));
            assert_eq!(term.view.search.matches().len(), 1);
            term.resize(10, 4);
            assert!(term.row_text(0).starts_with("abcdeX\u{754c}"));
        }
    }

    #[test]
    fn rectangular_attribute_edits_after_resize() {
        for extent in [1, 2] {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"ABCDE\r\nFGHIJ");
            term.resize(5, 5);
            term.process(format!("\x1b[{extent}*x\x1b[1;1;5;2;1$r").as_bytes());

            assert!(term.visible_row(0).meta[0].attrs.contains(CellAttrs::BOLD));
            assert_eq!(
                term.visible_row(4).meta[0].attrs.contains(CellAttrs::BOLD),
                extent == 2
            );
            term.process(b"\x1b[1;1;5;2;1$t");

            assert!(!term.visible_row(0).meta[0].attrs.contains(CellAttrs::BOLD));
            assert!(!term.visible_row(4).meta[0].attrs.contains(CellAttrs::BOLD));
            term.process(b"\x1b[1;1;5;2;1$t");
            assert!(term.visible_row(0).meta[0].attrs.contains(CellAttrs::BOLD));
            assert_eq!(
                term.visible_row(4).meta[0].attrs.contains(CellAttrs::BOLD),
                extent == 2
            );
            assert_eq!(term.pane.active.grid.scrollback_len(&term.pane.viewport), 0);
        }
    }

    #[test]
    fn stream_attribute_edits_allow_decreasing_columns_and_skip_trailing_blanks() {
        for operation in ['r', 't'] {
            let mut term = TestTerm::new(6, 4, 10, 16, 8);
            term.process(b"ABCD\r\nEF\r\nGHI");
            term.process(format!("\x1b[1;3;3;1;1${operation}").as_bytes());

            let bold_columns = |row| {
                term.visible_row(row)
                    .meta
                    .iter()
                    .enumerate()
                    .filter_map(|(col, cell)| cell.attrs.contains(CellAttrs::BOLD).then_some(col))
                    .collect::<Vec<_>>()
            };
            assert_eq!(bold_columns(0), [2, 3], "{operation}: first row");
            assert_eq!(bold_columns(1), [0, 1], "{operation}: middle row");
            assert_eq!(bold_columns(2), [0], "{operation}: last row");
        }
    }
}
