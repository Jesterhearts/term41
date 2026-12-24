use unicode_segmentation::UnicodeSegmentation;

#[cfg(test)]
use crate::Row;
use crate::screen::row::RowText;

/// Expand a cell to the word boundary containing it.
///
/// Returns the inclusive `(start_col, end_col)` range covered by the
/// Unicode word-bound segment at `col`. If `col` is out of range the cell
/// itself is returned as a degenerate range.
#[cfg(test)]
fn expand_to_word(
    row: &Row,
    col: u32,
) -> (u32, u32) {
    word_columns(row.text(), col)
}

pub(super) fn word_columns(
    row: RowText<'_>,
    col: u32,
) -> (u32, u32) {
    let col = col as usize;
    if col >= row.cells.len() {
        return (col as u32, col as u32);
    }
    if let Some(slice) = crate::TextSlice::at(row.sized_text, col) {
        return (slice.col as u32, (slice.columns().end - 1) as u32);
    }
    let col = row.grapheme_start(col);

    // Build the row text and a per-cell byte offset so grapheme-cluster cells
    // map bidirectionally to column indices.
    let mut text = String::new();
    let mut cell_byte_starts: Vec<usize> = Vec::with_capacity(row.cells.len() + 1);
    for cell in row.cells {
        cell_byte_starts.push(text.len());
        text.push_str(font41::drcs_cell_text(cell));
    }
    cell_byte_starts.push(text.len());

    let click_byte = cell_byte_starts[col];

    for (start_byte, segment) in text.split_word_bound_indices() {
        let end_byte = start_byte + segment.len();
        if click_byte >= start_byte && click_byte < end_byte {
            let start_col = byte_to_col(&cell_byte_starts, start_byte) as u32;
            let end_col = byte_to_col(&cell_byte_starts, end_byte) as u32;
            return (start_col, end_col.saturating_sub(1));
        }
    }
    (col as u32, col as u32)
}

fn byte_to_col(
    cell_byte_starts: &[usize],
    byte: usize,
) -> usize {
    cell_byte_starts
        .iter()
        .rposition(|&b| b <= byte)
        .unwrap_or(0)
}

/// Expand a point to cover a full row in Line mode. Returns the inclusive
/// column range; the caller pairs this with the row to produce start/end
/// selection points.
#[cfg(test)]
fn expand_to_line(row: &Row) -> (u32, u32) {
    line_columns(row.text())
}

pub(super) fn line_columns(row: RowText<'_>) -> (u32, u32) {
    (0, (row.cells.len() as u32).saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColorPalette;
    use crate::test_support::TestTerm;

    fn row_from(text: &str) -> Row {
        let pal = ColorPalette::default();
        let mut r = Row::new(text.chars().count() as u32, pal.fg, pal.bg);
        let mut buf = [0u8; 4];
        for (i, c) in text.chars().enumerate() {
            r.cells[i] = smol_str::SmolStr::new_inline(c.encode_utf8(&mut buf));
        }
        r
    }

    #[test]
    fn expand_to_word_picks_word_around_col() {
        let row = row_from("hello world foo");
        // click on `l` in hello
        assert_eq!(expand_to_word(&row, 3), (0, 4));
        // click on space - the whitespace run is the segment
        assert_eq!(expand_to_word(&row, 5), (5, 5));
        // click on `r` in world
        assert_eq!(expand_to_word(&row, 8), (6, 10));
    }

    #[test]
    fn expand_to_word_handles_punctuation_as_own_segment() {
        let row = row_from("foo=bar");
        assert_eq!(expand_to_word(&row, 0), (0, 2)); // foo
        assert_eq!(expand_to_word(&row, 3), (3, 3)); // =
        assert_eq!(expand_to_word(&row, 4), (4, 6)); // bar
    }

    #[test]
    fn both_halves_of_a_wide_character_select_the_same_word() {
        let mut term = TestTerm::new_80x24();
        term.process("\u{754c}=next".as_bytes());
        let row = &term.visible_row(0);
        assert_eq!(expand_to_word(row, 0), (0, 1));
        assert_eq!(expand_to_word(row, 1), (0, 1));
        assert_eq!(expand_to_word(row, 2), (2, 2));
    }

    #[test]
    fn expand_to_line_covers_full_row() {
        let row = row_from("hello");
        assert_eq!(expand_to_line(&row), (0, 4));
    }
}
