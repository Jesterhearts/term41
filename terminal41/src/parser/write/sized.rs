use std::borrow::Cow;

use super::*;
use crate::LineAttr;
use crate::TextSize;
use crate::TextSlice;
use crate::text_size::Alignment;
use crate::text_size::MAX_TEXT_BYTES;

struct SizedText<'a> {
    size: TextSize,
    width: u8,
    text: Cow<'a, str>,
}

fn parse(payload: &[u8]) -> Option<SizedText<'_>> {
    let args = payload.strip_prefix(b"66;")?;
    let separator = args.iter().position(|&byte| byte == b';')?;
    let text = &args[separator + 1..];
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return None;
    }
    let metadata = std::str::from_utf8(&args[..separator]).ok()?;
    let (mut scale, mut width, mut n, mut d) = (1, 0, 0, 0);
    let (mut horizontal, mut vertical) = (Alignment::Start, Alignment::Start);
    for field in metadata.split(':').filter(|field| !field.is_empty()) {
        let (key, value) = field.split_once('=')?;
        match key {
            "s" => scale = number(value, 1, 7)?,
            "w" => width = number(value, 0, 7)?,
            "n" => n = number(value, 0, 15)?,
            "d" => d = number(value, 0, 15)?,
            "h" => horizontal = alignment(value)?,
            "v" => vertical = alignment(value)?,
            _ => {}
        }
    }
    if d != 0 && n >= d {
        return None;
    }
    let mut size = TextSize::integral(scale, scale);
    if n != 0 && d != 0 {
        size.numerator = n;
        size.denominator = d;
        size.horizontal = horizontal;
        size.vertical = vertical;
    }
    let text = String::from_utf8_lossy(text);
    let text = if text.chars().any(invalid_text_char) {
        Cow::Owned(text.chars().filter(|&ch| !invalid_text_char(ch)).collect())
    } else {
        text
    };
    (!text.is_empty()).then_some(SizedText { size, width, text })
}

fn invalid_text_char(ch: char) -> bool {
    let code = ch as u32;
    ch.is_control() || (0xfdd0..=0xfdef).contains(&code) || code & 0xffff >= 0xfffe
}

fn number(
    value: &str,
    min: u8,
    max: u8,
) -> Option<u8> {
    let number = value.parse().ok()?;
    (min..=max).contains(&number).then_some(number)
}

fn alignment(value: &str) -> Option<Alignment> {
    match value {
        "0" => Some(Alignment::Start),
        "1" => Some(Alignment::End),
        "2" => Some(Alignment::Center),
        _ => None,
    }
}

pub(crate) fn put_sized_text(
    screen: &mut Screen,
    viewport: &Viewport,
    payload: &[u8],
    insert_mode: bool,
    preserve_scrollback: bool,
    grapheme_mode: bool,
) {
    if screen.active_display != screen::ActiveDisplay::Main {
        return;
    }
    let Some(command) = parse(payload) else {
        return;
    };
    let height = u32::from(command.size.rows());
    if height > screen.scroll_bottom.saturating_sub(screen.scroll_top) + 1 || height > viewport.rows
    {
        return;
    }

    let writer = SizedWriter {
        viewport,
        size: command.size,
        insert_mode,
        preserve_scrollback,
    };
    let scale = usize::from(command.size.columns_per_cell());
    if command.width != 0 {
        let width = usize::from(command.width) * scale;
        if command.text.len() <= MAX_TEXT_BYTES
            && let Some(top) = writer.place(screen, width)
        {
            let (start, _) = command
                .text
                .grapheme_indices(true)
                .next_back()
                .expect("nonempty sized text");
            let block = TextSlice {
                col: screen.cursor.col as usize,
                width,
                row_offset: 0,
                size: command.size,
                natural_width: false,
                text: SmolStr::new(&command.text),
                last_grapheme_start: start as u16,
            };
            writer.write_run(screen, top, &[block]);
        }
        return;
    }

    screen::ensure_cursor_row_exists(screen, viewport);
    let mut clusters = command
        .text
        .graphemes(true)
        .map(|text| (text, crate::sized_grapheme_width(text)))
        .peekable();
    let mut run = Vec::new();
    while let Some((cluster, base_width)) = clusters.next() {
        if base_width == 0 {
            if (!grapheme_mode || screen.grapheme_continuation)
                && extend_predecessor(&writer, screen, cluster, grapheme_mode)
            {
                screen.grapheme_continuation = true;
            }
            continue;
        }
        if cluster.len() > MAX_TEXT_BYTES {
            continue;
        }
        let Some(top) = writer.place(screen, base_width * scale) else {
            continue;
        };
        let mut col = screen.cursor.col as usize;
        let limit = writer.run_end(screen, top);
        run.clear();
        let (mut text, mut width) = (cluster, base_width * scale);
        loop {
            run.push(TextSlice {
                col,
                width,
                row_offset: 0,
                size: command.size,
                natural_width: true,
                text: SmolStr::new(text),
                last_grapheme_start: 0,
            });
            col += width;
            let Some((next, next_width)) = clusters.next_if(|&(text, width)| {
                width != 0 && text.len() <= MAX_TEXT_BYTES && col + width * scale <= limit
            }) else {
                break;
            };
            text = next;
            width = next_width * scale;
        }
        writer.write_run(screen, top, &run);
    }
}

fn extend_predecessor(
    writer: &SizedWriter<'_>,
    screen: &mut Screen,
    cluster: &str,
    grapheme_mode: bool,
) -> bool {
    let target = WriteTarget::Main {
        preserve_top_origin_scrollback: writer.preserve_scrollback,
    };
    let viewport = writer.viewport;
    let insert_mode = writer.insert_mode;
    let cursor_col = screen.cursor.col;
    if let Some((text, width)) =
        extend_sized_predecessor(screen, viewport, target, cluster, insert_mode)
    {
        if screen.cursor.col == cursor_col {
            set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
        } else {
            set_target_last_char(screen, target, text, width);
        }
        return true;
    }

    let extension = if grapheme_mode {
        Some(GraphemeExtension::Unicode(None))
    } else if cluster.starts_with('\u{fe0f}') {
        Some(GraphemeExtension::EmojiPresentation)
    } else if cluster.starts_with(is_emoji_modifier) {
        Some(GraphemeExtension::EmojiModifier)
    } else {
        None
    };
    if extension.is_some_and(|extension| {
        extend_grapheme(screen, viewport, target, cluster, insert_mode, extension)
    }) {
        return true;
    }

    let Some((text, width)) = try_extend_prev_main_cell(screen, viewport, cluster, false) else {
        return false;
    };
    set_target_last_char_after_in_place_extension(screen, viewport, target, text, width);
    true
}

struct SizedWriter<'a> {
    viewport: &'a Viewport,
    size: TextSize,
    insert_mode: bool,
    preserve_scrollback: bool,
}

impl SizedWriter<'_> {
    fn place(
        &self,
        screen: &mut Screen,
        width: usize,
    ) -> Option<usize> {
        let viewport = &screen::screen_viewport(screen, self.viewport);
        if width > viewport.cols as usize {
            return None;
        }

        screen::ensure_cursor_row_exists(screen, viewport);
        let mut fit = WriteFit::new(screen);
        let cols = fit.print_cols(screen, viewport);
        let mut wrap_end = None;
        if fit.col + width > cols {
            if screen.autowrap {
                wrap_end = early_wrap_end(screen, viewport, cols);
                fit.wrap(screen, viewport);
            } else if width <= cols.saturating_sub(screen.left_margin as usize) {
                fit.col = cols - width;
            } else {
                return None;
            }
        }
        if !fit.skip_lower_slices(screen, viewport, width) {
            return None;
        }

        let height = u32::from(self.size.rows());
        let bottom = if fit.row <= screen.scroll_bottom {
            screen.scroll_bottom
        } else {
            viewport.rows - 1
        };
        let extra = (fit.row + height).saturating_sub(bottom + 1);
        let scroll_region = (extra > 0
            && bottom == screen.scroll_bottom
            && (screen.left_margin..=screen.right_margin).contains(&(fit.col as u32)))
        .then(|| scroll::margin_scroll_region(screen, viewport));

        // Check the rows that will carry their line attributes into the write.
        // A rectangular scroll moves only cells. A whole-row scroll moves the
        // attributes too, and any newly created rows have normal attributes.
        let target_row = fit.row - extra;
        let (source_start, source_end) = match scroll_region {
            Some(ScrollRegion::Rows { .. }) => (fit.row, bottom + 1),
            Some(ScrollRegion::Viewport) => {
                let exposed =
                    extra.min(page_rows_below(screen, viewport).saturating_sub(fit.row_scrolls));
                (fit.row, bottom + 1 + exposed)
            }
            _ => (target_row, target_row + height),
        };
        if (source_start..source_end).any(|row| {
            fit.source_row(screen, viewport, row)
                .is_some_and(|row| row.line_attr != LineAttr::Normal)
        }) {
            return None;
        }
        // When the block moves up without scrolling, its top lands on a
        // different row whose lower slices are still in place.
        if extra > 0
            && scroll_region.is_none()
            && let Some(row) = fit.source_row(screen, viewport, target_row)
        {
            let cols = print_cols_at(screen, viewport.cols, fit.col as u32) as usize;
            let next = skip_lower_slices_in_row(row, fit.col, width, cols);
            if next + width > cols {
                return None;
            }
            fit.skipped_slice |= next != fit.col;
            fit.col = next;
        }

        fit.apply(screen, viewport, self.preserve_scrollback, wrap_end);
        if let Some(region) = scroll_region {
            scroll::scroll_up(screen, viewport, region, extra, self.preserve_scrollback);
        }
        screen.cursor.row = target_row;
        let view = screen::screen_viewport(screen, viewport);
        let top = screen::active_row_index(screen, &view);
        let end = top + height as usize;
        screen.grid.ensure_row_count(end, view.cols);
        Some(top)
    }

    fn run_end(
        &self,
        screen: &Screen,
        top: usize,
    ) -> usize {
        let col = screen.cursor.col as usize;
        // An insertion can move or erase the next reserved slice.
        // A block moved up from below the scroll region can straddle its
        // bottom margin. The next block must then check scrolling again.
        if self.insert_mode
            || (screen.cursor.row <= screen.scroll_bottom
                && screen.cursor.row + u32::from(self.size.rows()) > screen.scroll_bottom + 1)
        {
            return col;
        }
        let view = screen::screen_viewport(screen, self.viewport);
        let cols = main_print_cols(screen, &view) as usize;
        screen.grid.rows[top]
            .sized_text
            .iter()
            .find(|slice| slice.row_offset != 0 && slice.col >= col)
            .map_or(cols, |slice| cols.min(slice.col))
    }

    fn write_run(
        &self,
        screen: &mut Screen,
        top: usize,
        run: &[TextSlice],
    ) {
        let end = top + usize::from(self.size.rows());
        let col = screen.cursor.col as usize;
        let last = run.last().expect("nonempty sized run");
        let columns = col..last.columns().end;
        let width = columns.len();
        if self.insert_mode {
            let view = screen::screen_viewport(screen, self.viewport);
            let end_col = insert_end_col(screen, &view, screen.cursor.col);
            grid::sized::insert_columns(
                &mut screen.grid,
                &mut screen.images,
                top..end,
                col..end_col as usize,
                width,
            );
        }
        for row in top..end {
            grid::sized::erase_intersecting(&mut screen.grid, row, columns.clone(), false);
        }
        let style = screen_style(screen);
        crate::image::clear_anchored_cells(
            &mut screen.images,
            top,
            end,
            columns.start,
            columns.end,
        );
        for row_index in top..end {
            screen.grid.track_selection_row(row_index);
            let row = &mut screen.grid.rows[row_index];
            let row_offset = (row_index - top) as u8;
            if row_offset == 0 {
                for block in run {
                    write_styled_glyph(row, block.col, block.width, style, &block.text);
                }
            } else {
                if row.has_wide_cells {
                    clear_overlapping_cells(row, columns.start, columns.end, style);
                }
                row.cells[columns.clone()].fill_with(blank_cell);
                row.spaces[columns.clone()].fill(crate::screen::row::CellSpace::Ordinary);
                fill_row_style(row, col, width, style);
            }
            let index = row.sized_text.partition_point(|slice| slice.col < col);
            row.sized_text.splice(
                index..index,
                run.iter().map(|block| TextSlice {
                    row_offset,
                    ..block.clone()
                }),
            );
        }
        screen.cursor.col += width as u32;
        let (text, last_width) = if last.natural_width {
            (
                last.text.clone(),
                last.width / usize::from(self.size.columns_per_cell()),
            )
        } else {
            let text = &last.text[usize::from(last.last_grapheme_start)..];
            (SmolStr::new(text), crate::sized_grapheme_width(text))
        };
        set_target_last_char(
            screen,
            WriteTarget::Main {
                preserve_top_origin_scrollback: self.preserve_scrollback,
            },
            text,
            last_width,
        );
        screen.grapheme_continuation = true;
    }
}

pub(super) fn extend_sized_predecessor(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    suffix: &str,
    insert_mode: bool,
) -> Option<(SmolStr, usize)> {
    if !matches!(target, WriteTarget::Main { .. }) || suffix.is_ascii() {
        return None;
    }
    let active_row = screen::active_row_index(screen, viewport);
    let (row, col) = if let Some(col) = screen.cursor.col.checked_sub(1) {
        (active_row, col as usize)
    } else {
        wrapped_predecessor(screen, active_row)?
    };
    let slice = screen.grid.rows.get(row)?.sized_text_at(col)?;
    if slice.row_offset != 0
        || slice.columns().end != col + 1
        || slice.text.len().saturating_add(suffix.len()) > MAX_TEXT_BYTES
    {
        return None;
    }
    let previous = &slice.text[usize::from(slice.last_grapheme_start)..];
    let extended = SmolStr::from_iter([previous, suffix]);
    // A standalone prepend mark also has zero width, but belongs with the next
    // base.
    if extended.graphemes(true).nth(1).is_some() {
        return None;
    }
    let text = if slice.last_grapheme_start == 0 {
        extended.clone()
    } else {
        SmolStr::from_iter([slice.text.as_str(), suffix])
    };
    let width = crate::sized_grapheme_width(&extended);
    let natural_width = width * usize::from(slice.size.columns_per_cell());
    let col = slice.col;
    let occupied_width = if slice.natural_width && natural_width > slice.width && row == active_row
    {
        grow_predecessor(
            screen,
            viewport,
            row,
            &slice.clone(),
            natural_width,
            insert_mode,
        )
    } else {
        slice.width
    };
    grid::sized::replace_text(&mut screen.grid, row, col, occupied_width, text);
    Some((extended, width))
}

/// Grow the block in place if its trailing cells fit. Otherwise keep its
/// occupied width so the suffix can still be rendered on the existing block.
fn grow_predecessor(
    screen: &mut Screen,
    viewport: &Viewport,
    top: usize,
    slice: &TextSlice,
    width: usize,
    insert_mode: bool,
) -> usize {
    let viewport = &screen::screen_viewport(screen, viewport);
    let extra = slice.columns().end..slice.col + width;
    let display_cols = current_row_display_cols(screen, viewport);
    let cols = if slice.col <= screen.right_margin as usize {
        display_cols.min(screen.right_margin + 1)
    } else {
        display_cols
    };
    if extra.end > cols as usize
        || screen.grid.rows[top]
            .sized_text
            .iter()
            .any(|slice| slice.row_offset != 0 && slice.intersects(&extra))
    {
        return slice.width;
    }

    let rows = top..top + usize::from(slice.size.rows());
    if insert_mode {
        let end_col = insert_end_col(screen, viewport, slice.col as u32);
        grid::sized::insert_columns(
            &mut screen.grid,
            &mut screen.images,
            rows.clone(),
            extra.start..end_col as usize,
            extra.len(),
        );
    }
    for (offset, row) in rows.enumerate() {
        grid::sized::erase_intersecting(&mut screen.grid, row, extra.clone(), false);
        crate::image::clear_anchored_cells(
            &mut screen.images,
            row,
            row + 1,
            extra.start,
            extra.end,
        );
        screen.grid.track_selection_row(row);
        let row = &mut screen.grid.rows[row];
        let style = cell_style(row, slice.col);
        if row.has_wide_cells {
            clear_overlapping_cells(row, extra.start, extra.end, style);
        }
        if offset == 0 {
            if row.wrap_end.is_some_and(|end| extra.end > end) {
                row.wrap_end = None;
            }
            row.cells[extra.clone()].fill(continuation_cell());
            row.has_wide_cells = true;
        } else {
            row.cells[extra.clone()].fill_with(blank_cell);
        }
        row.spaces[extra.clone()].fill(crate::screen::row::CellSpace::Ordinary);
        fill_row_style(row, extra.start, extra.len(), style);
    }
    screen.cursor.col = extra.end as u32;
    width
}

/// Locate a write before changing cells, wrap markers, or scrollback.
/// The plan records only the columns from which to wrap and the destination.
pub(super) struct WriteFit {
    row: u32,
    col: usize,
    row_scrolls: u32,
    rectangle_cleared: bool,
    wraps: Vec<usize>,
    skipped_slice: bool,
}

impl WriteFit {
    fn new(screen: &Screen) -> Self {
        Self {
            row: screen.cursor.row,
            col: screen.cursor.col as usize,
            row_scrolls: 0,
            rectangle_cleared: false,
            wraps: Vec::new(),
            skipped_slice: false,
        }
    }

    pub(super) fn relocate_grapheme(
        screen: &Screen,
        viewport: &Viewport,
        col: usize,
        width: usize,
        overhang: bool,
    ) -> Option<(Self, usize)> {
        let mut fit = Self::new(screen);
        let mut width = width;
        if overhang {
            fit.wrap(screen, viewport);
            width = width.min(fit.print_cols(screen, viewport).saturating_sub(fit.col));
        } else {
            fit.col = col;
        }
        (width > 0 && fit.skip_lower_slices(screen, viewport, width)).then_some((fit, width))
    }

    fn print_cols(
        &self,
        screen: &Screen,
        viewport: &Viewport,
    ) -> usize {
        let attr = self
            .source_row(screen, viewport, self.row)
            .map_or(LineAttr::Normal, |row| row.line_attr);
        print_cols_at(screen, attr.display_cols(viewport.cols), self.col as u32) as usize
    }

    fn source_row<'a>(
        &self,
        screen: &'a Screen,
        viewport: &Viewport,
        mut row: u32,
    ) -> Option<&'a Row> {
        // Whole-row scrolling maps each affected row back to its original
        // position. The last rows are blank unless the page reveals more rows.
        if self.row_scrolls != 0 && row >= screen.scroll_top {
            let below = if matches!(
                scroll::full_width_scroll_region(screen, viewport),
                ScrollRegion::Viewport
            ) {
                page_rows_below(screen, viewport)
            } else {
                0
            };
            let last_source = screen.scroll_bottom + below;
            if row <= last_source {
                row += self.row_scrolls;
                if row > last_source {
                    return None;
                }
            }
        }
        screen
            .grid
            .rows
            .get(screen::visible_row_index(screen, viewport, row))
    }

    fn wrap(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
    ) {
        self.wraps.push(self.col);
        let (col, region) = soft_wrap_destination(screen, viewport, self.col as u32);
        self.col = col as usize;
        if self.row == screen.scroll_bottom {
            if matches!(region, ScrollRegion::Rectangle { .. }) {
                self.rectangle_cleared = true;
            } else {
                self.row_scrolls += 1;
                self.rectangle_cleared = false;
            }
        } else if self.row < viewport.rows - 1 {
            self.row += 1;
        }
        self.col = self.col.min(self.print_cols(screen, viewport) - 1);
    }

    fn skip_lower_slices(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
        width: usize,
    ) -> bool {
        loop {
            let cols = self.print_cols(screen, viewport);
            if self.col + width > cols {
                return false;
            }
            // A rectangular wrap starts at the left edge of the cleared
            // interval, and the fit check keeps the write inside that interval.
            if self.rectangle_cleared {
                return true;
            }
            let Some(row) = self.source_row(screen, viewport, self.row) else {
                return true;
            };
            let next = skip_lower_slices_in_row(row, self.col, width, cols);
            self.skipped_slice |= next != self.col;
            if next + width <= cols {
                self.col = next;
                return true;
            }
            if !can_wrap_past_row(screen, viewport, self.row) {
                return false;
            }
            // The slice can extend beyond the margin that caused the wrap.
            self.wrap(screen, viewport);
        }
    }

    pub(super) fn apply(
        self,
        screen: &mut Screen,
        viewport: &Viewport,
        preserve_scrollback: bool,
        mut wrap_end: Option<usize>,
    ) {
        for col in self.wraps {
            screen.cursor.col = col as u32;
            screen::ensure_cursor_row_exists(screen, viewport);
            soft_wrap(screen, viewport, preserve_scrollback, wrap_end.take());
        }
        debug_assert_eq!(screen.cursor.row, self.row);
        screen.cursor.col = self.col as u32;
        screen.grid.sized_text_changed |= self.skipped_slice;
    }
}

fn page_rows_below(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen.page_memory.as_ref().map_or(0, |page| {
        page.lines_per_page
            .saturating_sub(viewport.rows + page.display_top)
    })
}

/// Find enough contiguous cells for a write, skipping the reserved cells
/// in lower slices even when DECAWM is off.
pub(super) fn skip_lower_slices(
    screen: &mut Screen,
    viewport: &Viewport,
    width: usize,
    preserve_scrollback: bool,
) -> Option<usize> {
    loop {
        screen::ensure_cursor_row_exists(screen, viewport);
        let row = screen::active_row_index(screen, viewport);
        let col = screen.cursor.col as usize;
        let cols = main_print_cols(screen, viewport) as usize;
        if col + width > cols {
            return None;
        }
        let next_col = skip_lower_slices_in_row(&screen.grid.rows[row], col, width, cols);
        if next_col == col {
            return Some(width);
        }
        screen.grid.sized_text_changed = true;
        if next_col + width > cols && can_wrap_past_row(screen, viewport, screen.cursor.row) {
            // Wrap from the attempted write, not from the end of the slice.
            soft_wrap(screen, viewport, preserve_scrollback, None);
        } else {
            screen.cursor.col = next_col as u32;
            return (next_col + width <= cols).then_some(width);
        }
    }
}

fn can_wrap_past_row(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> bool {
    row < viewport.rows - 1 || row == screen.scroll_bottom
}

pub(super) fn skip_lower_slices_in_row(
    row: &Row,
    mut col: usize,
    width: usize,
    cols: usize,
) -> usize {
    for slice in &row.sized_text {
        if slice.row_offset != 0 && slice.intersects(&(col..col + width)) {
            col = slice.columns().end;
            if col + width > cols {
                break;
            }
        }
    }
    col
}

#[cfg(test)]
mod tests {
    use crate::selection::SelectionMode;
    use crate::selection::extend_rendered_selection;
    use crate::selection::selection_text;
    use crate::selection::start_rendered_selection;
    use crate::snapshot::snapshot_terminal;
    use crate::test_support::TestTerm;
    use crate::view::SearchAction;

    #[test]
    fn wrapping_sized_text_keeps_printed_cells_and_excludes_padding() {
        for (input, expected) in [
            (b"abcde".as_slice(), "abcdeX"),
            (b"abc  ", "abc  X"),
            (b"abc", "abcX"),
        ] {
            let mut term = TestTerm::new(6, 3, 10, 16, 8);
            term.process(b"\x1b[?1049h");
            term.process(input);
            term.process(b"\x1b[1;4H\x1b]66;w=4;X\x07");

            let start = start_rendered_selection(
                term.active(),
                term.viewport(),
                true,
                0,
                0,
                SelectionMode::Line,
            )
            .unwrap();
            let selection =
                extend_rendered_selection(&start, term.active(), term.viewport(), true, 0, 1);
            assert_eq!(
                selection_text(selection.as_ref(), term.active()).as_deref(),
                Some(expected)
            );
            term.open_search();
            term.update_search(SearchAction::Append(expected));
            term.refresh_search_matches(None);
            assert_eq!(term.search.matches.len(), 1);
        }
    }

    #[test]
    fn reports_explicit_width_and_integer_scale() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\r\x1b[6n\x1b]66;w=2;");
        term.process(b"; \x07\x1b[6n\x1b]66;s=2; \x1b\\\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;1R\x1b[1;3R\x1b[1;5R");
        assert_eq!(term.visible_row(0).cells()[0], "; ");
        assert_eq!(term.visible_row(1).sized_text_at(3).unwrap().row_offset, 1);
    }

    #[test]
    fn fractional_text_uses_the_same_grid_rectangle() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]66;s=3:w=2:n=1:d=3:v=2:h=1;ABC\x07");
        assert_eq!(term.cursor(), (0, 6));
        let snap = snapshot_terminal(&mut term.inner);
        let top = &snap.rows[0].sized_text[0];
        let middle = &snap.rows[1].sized_text[0];
        assert_eq!(top.columns(), 0..6);
        let (left, scale) = top.size.horizontal_layout(6);
        assert!((left - 4.0).abs() < 0.00001);
        assert_eq!(scale, 1.0);
        assert_eq!(middle.size.vertical_layout(middle.row_offset), (0.0, 1.0));
        assert_eq!(middle.text, "ABC");
    }

    #[test]
    fn natural_width_keeps_clusters_together_and_rejects_invalid_size() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b]66;s=2;e\u{301}🐈\x07\x1b]66;s=8;x\x07".as_bytes());
        assert_eq!(term.cursor_col(), 6);
        let row = term.visible_row(0);
        let text = row.sized_text();
        assert_eq!(text.len(), 2);
        assert_eq!(text[0].text, "e\u{301}");
        assert_eq!(text[1].columns(), 2..6);
    }

    #[test]
    fn repeat_uses_the_final_cluster_at_its_unscaled_width() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?2027h\x1b]66;s=2;ab\u{754c}\x07\x1b[2b".as_bytes());
        let row = term.visible_row(0);
        assert_eq!(row.sized_text().len(), 3);
        assert_eq!(row.cells()[8], "\u{754c}");
        assert_eq!(row.cells()[10], "\u{754c}");
        assert_eq!(term.cursor_col(), 12);
    }

    #[test]
    fn natural_insertions_recheck_the_margin_after_each_cluster() {
        let mut term = TestTerm::new(9, 3, 10, 16, 8);
        term.process(b"\x1b[1;4H\x1b]66;s=3;x\x07");
        // The first insertion shifts x past the margin. The second starts
        // inside the margins, so it leaves x in place.
        term.process(b"\x1b[?69h\x1b[4;6s\x1b[H\x1b[4h\x1b]66;s=3;ab\x07");
        assert_eq!(term.cursor(), (0, 6));
        assert_eq!(term.visible_row(0).cells()[6], "x");
        assert_eq!(term.visible_row(2).sized_text_at(6).unwrap().text, "x");
    }

    #[test]
    fn natural_runs_match_separate_writes_across_placement_boundaries() {
        for setup in [
            "\x1b[1;5H\x1b]66;s=2;X\x07\x1b[2;1H",
            "\x1b[?69h\x1b[2;9s\x1b[1;2H",
            "\x1b[?7l\x1b[1;3H",
            "\x1b[1;3r\x1b[4;1H",
            "\x1b]66;s=2;abcdef\x07\x1b[1;3H\x1b[4h",
        ] {
            let mut together = TestTerm::new(12, 4, 10, 16, 8);
            let mut separate = TestTerm::new(12, 4, 10, 16, 8);
            together.process(setup.as_bytes());
            separate.process(setup.as_bytes());
            let clusters = [
                "a",
                "b",
                "\u{0600}\u{301}",
                "\u{754c}",
                "c",
                "e\u{301}",
                "f",
                "g",
            ];
            together.process(format!("\x1b]66;s=2;{}\x07", clusters.concat()).as_bytes());
            for cluster in clusters {
                separate.process(format!("\x1b]66;s=2;{cluster}\x07").as_bytes());
            }
            assert_eq!(together.cursor(), separate.cursor(), "{setup:?}");
            for row in 0..4 {
                let actual = together.visible_row(row);
                let expected = separate.visible_row(row);
                assert_eq!(actual.cells(), expected.cells(), "{setup:?} row {row}");
                assert_eq!(
                    actual.sized_text(),
                    expected.sized_text(),
                    "{setup:?} row {row}"
                );
            }
        }
    }

    #[test]
    fn natural_width_uses_kitty_rules_for_flags_conjuncts_and_selectors() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b]66;;🇦क्क❤\u{fe0f}\x07".as_bytes());
        let row = term.visible_row(0);
        let slices = row.sized_text();
        assert_eq!(
            slices.iter().map(|slice| slice.width).collect::<Vec<_>>(),
            [2, 1, 2]
        );
        assert_eq!(term.cursor_col(), 5);
    }

    #[test]
    fn natural_width_keeps_a_prepend_mark_with_its_visible_base() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b]66;s=2;\u{0600}1\x07".as_bytes());

        let row = term.visible_row(0);
        let slices = row.sized_text();
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].text, "\u{0600}1");
        assert_eq!(slices[0].columns(), 0..2);
        assert_eq!(term.cursor_col(), 2);
    }

    #[test]
    fn a_prepend_mark_after_sized_text_joins_the_next_base() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2027h\x1b]66;s=2;A\x07");
        term.process("\u{0600}".as_bytes());
        term.process(b"1");

        let row = term.visible_row(0);
        assert_eq!(row.sized_text()[0].text, "A");
        assert_eq!(&row.cells()[2..4], &["\u{0600}1", ""]);
        assert_eq!(term.cursor(), (0, 4));
    }

    #[test]
    fn variation_selector_grows_natural_width_but_preserves_explicit_width() {
        for mode in ["", "\x1b[?2027h"] {
            for (width_arg, expected_width) in [("", 4), (":w=1", 2)] {
                let mut term = TestTerm::new_80x24();
                term.process(format!("{mode}\x1b]66;s=2{width_arg};\u{2764}\x07").as_bytes());
                term.process("\u{fe0f}".as_bytes());

                assert_eq!(term.cursor(), (0, expected_width as u32));
                for row in 0..2 {
                    let visible = term.visible_row(row);
                    let slice = &visible.sized_text()[0];
                    assert_eq!(slice.text, "\u{2764}\u{fe0f}");
                    assert_eq!(slice.columns(), 0..expected_width);
                }
                assert_eq!(term.visible_row(0).cells()[0], "\u{2764}\u{fe0f}");
                assert!(
                    term.visible_row(0).cells()[1..expected_width]
                        .iter()
                        .all(|cell| cell.is_empty())
                );
                term.process(b"\x1b[2;1HX");
                assert_eq!(term.visible_row(1).cells()[expected_width], "X");
            }
        }
    }

    #[test]
    fn legacy_repeat_after_a_sized_regional_indicator_writes_new_cells() {
        let mut term = TestTerm::new_80x24();
        term.emoji_compatibility_mode = config41::EmojiCompatibilityMode::On;
        term.process("\x1b]66;s=2;\u{1f1fa}\x07\x1b[2bX".as_bytes());

        let row = term.visible_row(0);
        assert_eq!(row.sized_text()[0].text, "\u{1f1fa}");
        assert_eq!(&row.cells()[4..7], &["\u{1f1fa}", "\u{1f1fa}", "X"]);
        assert_eq!(term.cursor(), (0, 7));
    }

    #[test]
    fn sized_text_growth_in_insert_mode_shifts_both_rows() {
        let mut term = TestTerm::new_80x24();
        term.process(b"AB\x1b[2;1HCD\x1b[1;1H\x1b[4h");
        term.process("\x1b]66;s=2;\u{2764}\x07\u{fe0f}".as_bytes());

        assert_eq!(term.cursor(), (0, 4));
        assert_eq!(&term.visible_row(0).cells()[4..6], &["A", "B"]);
        assert_eq!(&term.visible_row(1).cells()[4..6], &["C", "D"]);
    }

    #[test]
    fn sized_text_insertion_moves_both_slices_and_discards_a_clipped_block() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[1;3H\x1b]66;s=2;B\x07\x1b[1;6H\x1b]66;s=2;C\x07");
        term.process(b"\x1b[H\x1b[4h\x1b]66;s=2;A\x07");

        assert_eq!(term.cursor(), (0, 2));
        assert_eq!(term.visible_row(0).cells()[4], "B");
        for row in 0..2 {
            let visible = term.visible_row(row);
            let slices = visible.sized_text();
            assert_eq!(slices.len(), 2);
            assert_eq!(slices[0].text, "A");
            assert_eq!(slices[0].columns(), 0..2);
            assert_eq!(slices[1].text, "B");
            assert_eq!(slices[1].columns(), 4..6);
            assert_eq!(slices[1].row_offset, row as u8);
        }
    }

    #[test]
    fn sized_text_insertion_discards_a_block_extending_below_the_shift() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[1;3H\x1b]66;s=3;B\x07\x1b[H\x1b[4h\x1b]66;s=2;A\x07");

        assert_eq!(term.visible_row(0).sized_text().len(), 1);
        assert_eq!(term.visible_row(1).sized_text().len(), 1);
        assert!(term.visible_row(2).sized_text().is_empty());
        assert_eq!(term.visible_row(0).cells()[2], " ");
    }

    #[test]
    fn sized_text_growth_in_insert_mode_moves_a_following_block() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(
            "\x1b[1;3H\x1b]66;s=2;B\x07\x1b[H\x1b]66;s=2;\u{2764}\x07\x1b[4h\u{fe0f}".as_bytes(),
        );

        assert_eq!(term.cursor(), (0, 4));
        assert_eq!(term.visible_row(0).cells()[4], "B");
        for row in 0..2 {
            let visible = term.visible_row(row);
            let slices = visible.sized_text();
            assert_eq!(slices.len(), 2);
            assert_eq!(slices[0].columns(), 0..4);
            assert_eq!(slices[1].text, "B");
            assert_eq!(slices[1].columns(), 4..6);
            assert_eq!(slices[1].row_offset, row as u8);
        }
    }

    #[test]
    fn a_sized_variation_selector_preserves_the_span_when_growth_does_not_fit() {
        let mut term = TestTerm::new(5, 4, 10, 16, 8);
        term.process("\x1b[1;4H\x1b]66;s=2;\u{2764}\x07\u{fe0f}".as_bytes());

        assert_eq!(term.cursor(), (0, 5));
        for row in 0..2 {
            let visible = term.visible_row(row);
            let slice = &visible.sized_text()[0];
            assert_eq!(slice.text, "\u{2764}\u{fe0f}");
            assert_eq!(slice.columns(), 3..5);
        }
    }

    #[test]
    fn a_combining_write_updates_every_slice_of_an_explicit_block() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b]66;s=2:w=1;CA\x07\u{301}".as_bytes());
        assert_eq!(term.cursor_col(), 2);
        assert_eq!(term.visible_row(0).cells()[0], "CA\u{301}");
        assert_eq!(term.visible_row(1).sized_text()[0].text, "CA\u{301}");
    }

    #[test]
    fn accents_do_not_attach_to_lower_slices_after_cursor_movement() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            term.process(b"\x1b]66;s=2:w=1;CA\x07\x1b[2;3H");
            term.process("\u{301}".as_bytes());
            assert_eq!(term.cursor(), (1, 2));
            assert_eq!(term.visible_row(0).sized_text()[0].text, "CA");
            assert_eq!(term.visible_row(1).sized_text()[0].text, "CA");
        }
    }

    #[test]
    fn repeat_after_extending_sized_text_uses_only_the_last_grapheme() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            term.process("\x1b]66;s=2:w=1;\u{754c}A\x07\u{301}".as_bytes());
            term.process("\u{323}\x1b[b".as_bytes());
            let row = term.visible_row(0);
            assert_eq!(row.sized_text()[0].text, "\u{754c}A\u{301}\u{323}");
            assert_eq!(&row.cells()[2..4], &["A\u{301}\u{323}", " "]);
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn repeat_after_a_sized_accent_uses_the_accented_ordinary_cell() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            term.process("A\x1b]66;s=2;\u{0301}\x07\x1b[b".as_bytes());

            assert_eq!(
                &term.visible_row(0).cells()[..2],
                &["A\u{0301}", "A\u{0301}"]
            );
            assert_eq!(term.cursor(), (0, 2));
        }
    }

    #[test]
    fn a_sized_accent_after_addressing_outside_the_margin_does_not_wrap() {
        for base in ["A", "\x1b]66;w=1;A\x07"] {
            let mut term = TestTerm::new(10, 4, 10, 16, 8);
            term.process(b"\x1b[?69h\x1b[3;6s\x1b[6G");
            term.process(base.as_bytes());
            term.process("\x1b[7G\x1b]66;;\u{0301}\x07\x1b[6nX".as_bytes());

            assert_eq!(term.take_pending_output(), b"\x1b[1;7R");
            assert_eq!(&term.visible_row(0).cells()[5..7], &["A\u{0301}", "X"]);
            assert_eq!(term.cursor(), (0, 7));
        }
    }

    #[test]
    fn a_sized_variation_selector_grows_an_ordinary_heart() {
        for mode in ["", "\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("{mode}\u{2764}\x1b]66;s=2;\u{fe0f}\x07X").as_bytes());

            assert_eq!(
                &term.visible_row(0).cells()[..3],
                &["\u{2764}\u{fe0f}", "", "X"]
            );
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn a_sized_keycap_suffix_grows_an_ordinary_digit() {
        for mode in ["", "\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("{mode}1\x1b]66;;\u{fe0f}\u{20e3}\x07X").as_bytes());

            let row = term.visible_row(0);
            assert_eq!(&row.cells()[..3], &["1\u{fe0f}\u{20e3}", "", "X"]);
            assert!(row.sized_text().is_empty());
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn a_sized_wide_combining_mark_uses_the_bases_columns() {
        for mode in ["", "\x1b[?2027h"] {
            for (base, sized) in [("\u{304b}", false), ("\x1b]66;;\u{304b}\x07", true)] {
                let mut term = TestTerm::new_80x24();
                term.process(format!("{mode}{base}\x1b]66;;\u{3099}\x07X").as_bytes());

                let row = term.visible_row(0);
                assert_eq!(&row.cells()[..3], &["\u{304b}\u{3099}", "", "X"]);
                assert_eq!(term.cursor(), (0, 3));
                if sized {
                    let [slice] = row.sized_text() else {
                        panic!("expected one sized slice");
                    };
                    assert_eq!(slice.text, "\u{304b}\u{3099}");
                    assert_eq!(slice.columns(), 0..2);
                } else {
                    assert!(row.sized_text().is_empty());
                }
            }
        }
    }

    #[test]
    fn a_sized_skin_tone_modifier_uses_the_emoji_bases_columns() {
        for mode in ["", "\x1b[?2027h"] {
            for (base, sized) in [("\u{1f44d}", false), ("\x1b]66;;\u{1f44d}\x07", true)] {
                let mut term = TestTerm::new_80x24();
                term.process(format!("{mode}{base}\x1b]66;;\u{1f3fd}\x07X").as_bytes());

                let row = term.visible_row(0);
                assert_eq!(&row.cells()[..3], &["\u{1f44d}\u{1f3fd}", "", "X"]);
                assert_eq!(term.cursor(), (0, 3));
                if sized {
                    let [slice] = row.sized_text() else {
                        panic!("expected one sized slice");
                    };
                    assert_eq!(slice.text, "\u{1f44d}\u{1f3fd}");
                    assert_eq!(slice.columns(), 0..2);
                } else {
                    assert!(row.sized_text().is_empty());
                }
            }
        }
    }

    #[test]
    fn a_sized_skin_tone_modifier_widens_a_text_presentation_base() {
        for mode in ["", "\x1b[?2027h"] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("{mode}\u{261d}\x1b]66;;\u{1f3fd}\x07X").as_bytes());

            let row = term.visible_row(0);
            assert_eq!(&row.cells()[..3], &["\u{261d}\u{1f3fd}", "", "X"]);
            assert!(row.sized_text().is_empty());
            assert_eq!(term.cursor(), (0, 3));
        }
    }

    #[test]
    fn sized_accents_respect_cursor_motion_in_grapheme_mode() {
        for (base, bare, accented) in [
            ("A", "A", "A\u{0301}"),
            ("\x1b]66;w=1;A\x07", "A", "A\u{0301}"),
            (" ", " ", " \u{0301}"),
        ] {
            for (motion, expected) in [("", accented), ("\x1b[1;2H", bare)] {
                let mut term = TestTerm::new_80x24();
                term.process(b"\x1b[?2027h");
                term.process(format!("{base}{motion}\x1b]66;;\u{0301}\x07").as_bytes());
                assert_eq!(term.visible_row(0).cells()[0], expected);
                assert_eq!(term.cursor(), (0, 1));
            }
        }
    }

    #[test]
    fn writes_skip_lower_slices_and_erasure_clears_the_whole_block() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[1;3H\x1b]66;s=2:w=2;AB\x07");
        term.process(b"\x1b[?7l\x1b[2;1H1234");
        assert_eq!(term.cursor(), (1, 8));
        assert_eq!(term.row_text(1), "12    34  ");
        term.process(b"\x1b[2;4H\x1b[X");
        assert!(term.visible_row(0).sized_text().is_empty());
        assert!(term.visible_row(1).sized_text().is_empty());
        assert_eq!(term.row_text(0), "          ");
        assert_eq!(term.row_text(1), "12    34  ");
    }

    #[test]
    fn skipping_a_lower_slice_wraps_inside_the_original_margins() {
        for (text, width) in [("X", 1), ("\u{754c}", 2), ("\x1b]66;w=1;X\x07", 1)] {
            let mut term = TestTerm::new(8, 4, 10, 16, 8);
            term.process(b"\x1b[3;1HL a\x1b[4;1Hl\x1b[3;5H\x1b]66;s=2:w=2;AB\x07");
            term.process(b"\x1b[?69h\x1b[3;6s\x1b[4;5H");
            term.process(text.as_bytes());

            assert_eq!(term.visible_row(2).cells()[0], "L");
            assert_eq!(term.visible_row(3).cells()[0], "l");
            assert_eq!(term.visible_row(1).cells()[2], "a");
            assert_eq!(
                term.visible_row(3).cells()[2],
                if width == 1 { "X" } else { text }
            );
            assert_eq!(term.cursor(), (3, 2 + width));
        }
    }

    #[test]
    fn blocked_ascii_write_drops_only_one_byte_regardless_of_input_chunks() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            for split in 0..=2 {
                let mut term = TestTerm::new(4, 4, 10, 16, 8);
                term.process(mode);
                term.process(b"\x1b[3;3H\x1b]66;s=2;A\x07\x1b[1;3r\x1b[4;3H");
                term.process(&b"XY"[..split]);
                term.process(&b"XY"[split..]);

                assert_eq!(term.row_text(3), "Y   ");
                assert_eq!(term.visible_row(3).sized_text_at(2).unwrap().row_offset, 1);
                assert_eq!(term.cursor(), (3, 1));
            }
        }
    }

    #[test]
    fn keycap_growth_skips_lower_slices() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[?2027h\x1b[1;3H\x1b]66;s=2;A\x07\x1b[2;2H1");
        term.process("\u{FE0F}\u{20E3}".as_bytes());

        assert_eq!(term.visible_row(0).sized_text()[0].text, "A");
        let row = term.visible_row(1);
        assert_eq!(row.sized_text_at(2).unwrap().row_offset, 1);
        assert_eq!(row.cells()[1], " ");
        assert_eq!(row.cells()[4], "1\u{FE0F}\u{20E3}");
        assert!(row.cells()[5].is_empty());
        assert_eq!(term.cursor(), (1, 6));
    }

    #[test]
    fn keycap_growth_stays_narrow_if_the_last_row_is_blocked() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b[?2027h\x1b[3;3H\x1b]66;s=2;A\x07");
        term.process(b"\x1b[1;3r\x1b[4;2H1");
        term.process("\u{FE0F}\u{20E3}".as_bytes());

        assert_eq!(term.visible_row(2).sized_text_at(2).unwrap().text, "A");
        let row = term.visible_row(3);
        assert_eq!(row.sized_text_at(2).unwrap().row_offset, 1);
        assert_eq!(row.cells()[1], "1\u{FE0F}\u{20E3}");
        assert_eq!(term.cursor(), (3, 2));
    }

    #[test]
    fn keycap_growth_stays_at_the_edge_if_the_wrapped_row_is_blocked() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b[?2027h\x1b[3;2H\x1b]66;s=2;A\x07\x1b[1;2r\x1b[3;4H1");
        term.process("\u{FE0F}".as_bytes());

        assert_eq!(term.visible_row(2).cells()[3], "1\u{FE0F}");
        assert_eq!(term.visible_row(3).sized_text_at(1).unwrap().row_offset, 1);
        assert!(!term.visible_row(2).wrapped);
        assert_eq!(term.cursor(), (2, 4));
    }

    #[test]
    fn keycap_growth_wraps_and_scrolls_when_the_destination_can_fit() {
        let mut term = TestTerm::new(4, 4, 10, 16, 8);
        term.process(b"\x1b[?2027h\x1b[3;2H\x1b]66;s=2;A\x07\x1b[3;4H1");
        term.process("\u{FE0F}".as_bytes());

        assert_eq!(term.visible_row(1).cells()[3], " ");
        assert_eq!(term.visible_row(2).sized_text_at(1).unwrap().row_offset, 1);
        assert_eq!(term.visible_row(3).cells()[0], "1\u{FE0F}");
        assert!(term.visible_row(3).cells()[1].is_empty());
        assert_eq!(term.cursor(), (3, 2));
    }

    #[test]
    fn overwriting_the_top_and_splitting_a_block_update_all_rows() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[?1049h\x1b]66;s=2;A\x07");
        let old = snapshot_terminal(&mut term.inner).rows[1].generation;
        term.process(b"\x1b[1;2HX");
        let snap = snapshot_terminal(&mut term.inner);
        assert!(snap.rows[1].generation > old);
        assert!(snap.rows[1].sized_text.is_empty());
        assert_eq!(term.row_text(0), " X        ");
        term.process(b"\x1b[1;1H\x1b]66;s=3;A\x07\x1b[2;1H\x1b[L");
        assert!((0..4).all(|row| term.visible_row(row).sized_text().is_empty()));
    }

    #[test]
    fn lower_slices_resolve_to_the_link_and_copy_the_anchor_once() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(
            b"\x1b[?1049h\x1b]8;;https://example.com\x07\x1b]66;s=2:w=2;AB\x07\x1b]8;;\x07",
        );
        assert_eq!(term.hyperlink_at(1, 3), Some("https://example.com"));
        let selection = start_rendered_selection(
            term.inner.active(),
            term.inner.viewport(),
            true,
            3,
            1,
            SelectionMode::Word,
        );
        assert_eq!(
            selection_text(selection.as_ref(), term.inner.active()).as_deref(),
            Some("AB")
        );
    }

    #[test]
    fn one_row_blocks_reflow_without_splitting_their_columns() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"abc\x1b]66;w=3;de\x07");
        term.inner.resize(5, 4);
        let row = term
            .inner
            .active()
            .grid
            .rows
            .iter()
            .find(|row| !row.sized_text().is_empty())
            .unwrap();
        assert_eq!(row.sized_text()[0].columns(), 0..3);
        term.inner.resize(10, 4);
        let row = term
            .inner
            .active()
            .grid
            .rows
            .iter()
            .find(|row| !row.sized_text().is_empty())
            .unwrap();
        assert_eq!(row.sized_text()[0].columns(), 3..6);
        assert_eq!(row.cells()[3], "de");
    }

    #[test]
    fn retired_rows_keep_sized_text_until_history_cuts_the_block() {
        let mut term = TestTerm::new(10, 3, 1, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[3;1H\n");
        assert_eq!(term.grid_row(0).sized_text()[0].text, "A");
        assert_eq!(term.visible_row(0).sized_text()[0].row_offset, 1);
        term.process(b"\n");
        assert!(term.grid_row(0).sized_text().is_empty());
    }

    #[test]
    fn erase_display_22_moves_sized_text_into_history() {
        let mut term = TestTerm::new(10, 3, 10, 16, 8);
        term.process(b"\x1b]66;s=2;A\x07\x1b[22J");
        assert_eq!(term.grid_row(0).sized_text()[0].text, "A");
        assert_eq!(term.grid_row(1).sized_text()[0].row_offset, 1);
        assert!((0..3).all(|row| term.visible_row(row).sized_text().is_empty()));
    }

    #[test]
    fn column_edits_move_whole_one_row_blocks_and_erase_split_blocks() {
        let mut term = TestTerm::new(10, 3, 10, 16, 8);
        term.process(b"ab\x1b]66;w=3;CD\x07\x1b[1;2H\x1b[2@");
        assert_eq!(term.visible_row(0).sized_text()[0].columns(), 4..7);
        term.process(b"\x1b[2P");
        assert_eq!(term.visible_row(0).sized_text()[0].columns(), 2..5);
        term.process(b"\x1b[1;4H\x1b[P");
        assert!(term.visible_row(0).sized_text().is_empty());
        assert_eq!(term.row_text(0), "ab        ");
    }

    #[test]
    fn a_block_at_the_bottom_scrolls_to_fit_and_clears_if_too_wide_to_reflow() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[4;8H\x1b]66;s=3;A\x07");
        assert_eq!(term.cursor(), (1, 10));
        for (offset, row) in (1..4).enumerate() {
            let visible = term.visible_row(row);
            let slice = &visible.sized_text()[0];
            assert_eq!(slice.columns(), 7..10);
            assert_eq!(usize::from(slice.row_offset), offset);
        }
        term.inner.resize(8, 4);
        assert!(term.inner.active().grid.rows.iter().any(|row| {
            row.sized_text_at(0)
                .is_some_and(|slice| slice.text == "A" && slice.row_offset == 0)
        }));
        term.inner.resize(2, 4);
        assert!(
            term.inner
                .active()
                .grid
                .rows
                .iter()
                .all(|row| row.sized_text().is_empty())
        );
    }

    #[test]
    fn rejected_sized_text_on_a_double_width_row_does_not_scroll() {
        for margins in [b"".as_slice(), b"\x1b[?69h\x1b[2;7s"] {
            let mut term = TestTerm::new(8, 3, 10, 16, 8);
            term.process(b"first\r\nsecond\r\n\x1b#6last");
            term.process(margins);
            term.process(b"\x1b[3;2H");
            let before: Vec<_> = (0..3).map(|row| term.row_text(row)).collect();

            term.process(b"\x1b]66;s=2;A\x07");

            for (row, text) in before.iter().enumerate() {
                assert_eq!(&term.row_text(row as u32), text);
                assert!(term.visible_row(row as u32).sized_text().is_empty());
            }
            assert_eq!(term.cursor(), (2, 1));
        }
    }

    #[test]
    fn rejected_sized_text_does_not_resume_graphemes_after_cursor_motion() {
        for command in [b"\x1b]66;s=2;X\x07".as_slice(), b"\x1b]66;w=2;s=2;X\x07"] {
            let mut term = TestTerm::new(8, 3, 10, 16, 8);
            term.process(b"\x1b[?2027hA\x1b[1;2H\x1b#6");
            term.process(command);
            term.process("\u{0301}".as_bytes());

            assert_eq!(term.visible_row(0).cells()[0], "A");
            assert!(term.visible_row(0).sized_text().is_empty());
        }
    }

    #[test]
    fn sized_text_wider_than_the_horizontal_margins_does_not_wrap_or_scroll() {
        for row in [3, 2] {
            let mut term = TestTerm::new(8, 3, 10, 16, 8);
            term.process(b"first\r\nsecond\r\nthird\x1b[?69h\x1b[2;4s");
            term.process(format!("\x1b[{row};2H\x1b]66;w=4;A\x07").as_bytes());

            assert_eq!(term.row_text(0), "first   ");
            assert_eq!(term.row_text(1), "second  ");
            assert_eq!(term.row_text(2), "third   ");
            assert_eq!(term.cursor(), (row - 1, 1));
        }
    }

    #[test]
    fn rejected_sized_text_does_not_advance_the_view_into_a_double_width_page_row() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        let viewport = term.inner.viewport;
        crate::screen::resize_page_memory(&mut term.inner.active, &viewport, 4);
        term.process(b"first\r\nsecond\r\nthird\x1b[3;2H");
        term.grid_row_mut(3).line_attr = crate::LineAttr::DoubleWidth;

        term.process(b"\x1b]66;s=2;A\x07");

        assert_eq!(term.row_text(0), "first   ");
        assert_eq!(term.row_text(2), "third   ");
        assert!(term.visible_row(2).sized_text().is_empty());
        assert_eq!(term.cursor(), (2, 1));
    }

    #[test]
    fn rejected_sized_text_does_not_wrap_into_a_double_width_page_row() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        let viewport = term.inner.viewport;
        crate::screen::resize_page_memory(&mut term.inner.active, &viewport, 4);
        term.process(b"first\r\nsecond\r\nthird\x1b[3;8H");
        term.grid_row_mut(3).line_attr = crate::LineAttr::DoubleWidth;

        term.process(b"\x1b]66;w=2;A\x07");

        assert_eq!(term.row_text(0), "first   ");
        assert_eq!(term.row_text(2), "third   ");
        assert!(!term.visible_row(2).wrapped);
        assert_eq!(term.cursor(), (2, 7));
    }

    #[test]
    fn sized_text_scrolls_only_inside_the_margins() {
        let mut term = TestTerm::new(6, 4, 10, 16, 8);
        term.process(b"0aaaa0\r\n1bbbb1\r\n2cccc2\r\n3dddd3");
        term.process(b"\x1b[2;4r\x1b[?69h\x1b[2;5s\x1b[4;2H\x1b]66;s=2;A\x07");

        assert_eq!(term.row_text(0), "0aaaa0");
        assert_eq!(term.row_text(1), "1cccc1");
        assert_eq!(term.row_text(2), "2Add2");
        assert_eq!(term.row_text(3), "3    3");
        assert_eq!(term.visible_row(3).sized_text_at(1).unwrap().row_offset, 1);
        assert_eq!(term.cursor(), (2, 3));
    }

    #[test]
    fn sized_text_outside_either_horizontal_margin_does_not_scroll() {
        for (col, expected) in [
            (1, ["0aaaaaa0", "1bbbbbb1", "Accccc2", "  ddddd3"]),
            (7, ["0aaaaaa0", "1bbbbbb1", "2cccccA", "3ddddd  "]),
        ] {
            let mut term = TestTerm::new(8, 4, 10, 16, 8);
            term.process(b"0aaaaaa0\r\n1bbbbbb1\r\n2cccccc2\r\n3dddddd3");
            term.process(b"\x1b[2;4r\x1b[?69h\x1b[3;6s");
            term.process(format!("\x1b[4;{col}H\x1b]66;s=2;A\x07").as_bytes());

            for (row, text) in expected.into_iter().enumerate() {
                assert_eq!(term.row_text(row as u32), text, "row {}", row + 1);
            }
            assert_eq!(term.cursor(), (2, col + 1));
        }
    }

    #[test]
    fn sized_text_shifted_up_to_fit_skips_lower_slices_at_its_destination() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[2;1H\x1b]66;s=2;A\x07");
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[4;1H\x1b]66;s=2;B\x07");

        assert_eq!(term.cursor(), (2, 4));
        assert_eq!(term.visible_row(1).cells()[0], "A");
        assert_eq!(term.visible_row(2).sized_text_at(0).unwrap().row_offset, 1);
        assert_eq!(term.visible_row(2).cells()[2], "B");
        assert_eq!(term.visible_row(3).sized_text_at(2).unwrap().row_offset, 1);
    }

    #[test]
    fn sized_text_shifted_up_to_fit_is_rejected_if_its_destination_is_blocked() {
        let mut term = TestTerm::new(8, 4, 10, 16, 8);
        term.process(b"\x1b[2;1H\x1b]66;s=2:w=3;A\x07");
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[4;1H\x1b]66;s=2;B\x07");

        assert_eq!(term.cursor(), (3, 0));
        assert_eq!(term.visible_row(1).cells()[0], "A");
        assert_eq!(term.visible_row(2).sized_text_at(0).unwrap().row_offset, 1);
        assert!(term.visible_row(3).sized_text().is_empty());
    }

    #[test]
    fn triple_sized_output_reflows_between_real_shell_prompts() {
        let mut term = TestTerm::new(60, 24, 100, 16, 8);
        for _ in 0..2 {
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07printf\r\n\x1b]133;C\x07");
            term.process(b"\x1b]66;s=3;Triple sized text\x07\r\n\r\n\r\n");
            term.process(b"\x1b]133;D;0\x07");
        }
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");

        for (width, anchor_rows) in [(18, 3), (21, 3), (60, 1), (17, 4), (60, 1)] {
            term.inner.resize(width, 24);
            let screen = term.inner.active();
            assert_eq!(screen.archive.blocks().len(), 2);
            for block in screen.archive.blocks() {
                let rows = &block.grid.rows;
                let prompts: Vec<_> = rows.iter().filter(|row| row.prompt_start).collect();
                assert_eq!(prompts.len(), 1);
                assert!(prompts[0].cells().concat().starts_with("$ printf"));
                assert_eq!(prompts[0].exit_status, Some(0));
                assert_eq!(rows.iter().filter(|row| row.output_start).count(), 1);
                assert_eq!(
                    rows.iter()
                        .filter(|row| {
                            row.sized_text().iter().any(|slice| slice.row_offset == 0)
                        })
                        .count(),
                    anchor_rows
                );
                let text: String = rows
                    .iter()
                    .flat_map(|row| row.sized_text())
                    .filter(|slice| slice.row_offset == 0)
                    .map(|slice| slice.text.as_str())
                    .collect();
                assert_eq!(text, "Triple sized text");
                assert_eq!(rows.len(), 1 + 3 * anchor_rows + 1);
            }
            let mut live_prompts = screen.grid.rows.iter().filter(|row| row.prompt_start);
            assert_eq!(live_prompts.next().unwrap().cells()[0], "$");
            assert!(live_prompts.next().is_none());
            let document =
                crate::prompt::command_block_document(screen, &term.inner.metadata.command_metas);
            assert_eq!(document.blocks.len(), 3);
            for block in &document.blocks[..2] {
                assert_eq!(
                    block.output.as_deref().map(str::trim_end),
                    Some("Triple sized text")
                );
            }
        }
    }

    #[test]
    fn mixed_grid_operations_keep_sized_blocks_consistent() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        let mut random = 17823_u32;
        for _ in 0..500 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            let row = (random >> 5) % term.inner.viewport().rows + 1;
            let col = (random >> 9) % term.inner.viewport().cols + 1;
            term.process(format!("\x1b[{row};{col}H").as_bytes());
            match random % 14 {
                0 => term
                    .inner
                    .resize(3 + (random >> 12) % 14, 2 + (random >> 16) % 5),
                1 => term.process(b"\x1b]66;s=2;wider\x07"),
                2 => term.process(b"\x1b]66;w=3;hi\x1b\\"),
                3 => term.process(b"xyz\r\n"),
                4 => term.process(b"\x1b[4@"),
                5 => term.process(b"\x1b[2P"),
                6 => term.process(b"\x1b[3X"),
                7 => term.process(b"\x1b[L"),
                8 => term.process(b"\x1b[M"),
                9 => term.process(b"\x1b[S"),
                10 => term.process(b"\x1b[T"),
                11 => term.process(b"\x1b[J"),
                12 => term.process(b"\x1b[3J"),
                _ => term.process(b"\x1b[22J"),
            }
            let rows = &term.inner.active().grid.rows;
            for (row_index, row) in rows.iter().enumerate() {
                for slice in row.sized_text() {
                    let top = row_index - usize::from(slice.row_offset);
                    assert!(slice.columns().end <= row.cells().len());
                    assert_eq!(rows[top].cells()[slice.col], slice.text);
                    for offset in 0..slice.size.rows() {
                        let peer = rows[top + usize::from(offset)]
                            .sized_text_at(slice.col)
                            .unwrap();
                        assert_eq!(peer.row_offset, offset);
                        assert_eq!(peer.columns(), slice.columns());
                        assert_eq!(peer.size, slice.size);
                        assert_eq!(peer.text, slice.text);
                    }
                }
            }
        }
    }
}
