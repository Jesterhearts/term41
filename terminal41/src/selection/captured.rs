use std::sync::Arc;

use super::Selection;
use super::SelectionExtend;
use super::SelectionMode;
use super::SelectionPoint;
use super::document::rendered_row_ref;
use super::endpoints::extend_to_hit;
use super::endpoints::start_at_hit;
use super::text::append_selected_text;
use crate::Row;
use crate::RowSnapshot;
use crate::TermSnapshot;
use crate::screen::row::CellSpace;
use crate::screen::row::RowSpaces;
use crate::screen::row::RowText;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedRow {
    row: u64,
    spaces: Vec<CellSpace>,
    wrapped: bool,
    wrap_end: Option<usize>,
}

impl CapturedRow {
    pub(crate) fn new(
        row: &Row,
        index: u64,
    ) -> Self {
        Self {
            row: index,
            spaces: row.meta.iter().map(|cell| cell.space()).collect(),
            wrapped: row.wrapped,
            wrap_end: row.wrap_end,
        }
    }

    pub(crate) fn row_id(&self) -> u64 {
        self.row
    }

    pub(crate) fn is_wrapped(&self) -> bool {
        self.wrapped
    }

    pub(crate) fn text_row<'a>(
        &'a self,
        snapshot: &'a RowSnapshot,
    ) -> RowText<'a> {
        let width = self.spaces.len().min(snapshot.cells.len());
        RowText {
            cells: &snapshot.cells[..width],
            spaces: RowSpaces::Captured(&self.spaces[..width]),
            line_attr: snapshot.line_attr,
            sized_text: &snapshot.sized_text,
            wrapped: self.wrapped,
            wrap_end: self.wrap_end,
        }
    }

    pub(crate) fn matches_live_row(
        &self,
        snapshot: &RowSnapshot,
        live: &Row,
    ) -> bool {
        self.spaces
            .iter()
            .copied()
            .eq(live.meta.iter().map(|cell| cell.space()))
            && self.wrapped == live.wrapped
            && self.wrap_end == live.wrap_end
            && snapshot.cells.get(..live.cells.len()) == Some(live.cells.as_slice())
            && snapshot.line_attr == live.line_attr
            && snapshot.sized_text == live.sized_text
    }
}

struct DocumentRows(Vec<(u64, usize)>);

impl DocumentRows {
    fn new(snapshot: &TermSnapshot) -> Self {
        let mut entries: Vec<_> = snapshot
            .rows
            .iter()
            .enumerate()
            .filter_map(|(position, row)| Some((document_id(row)?, position)))
            .collect();
        entries.sort_unstable();
        Self(entries)
    }

    fn at_or_after(
        &self,
        document_row: u64,
    ) -> &[(u64, usize)] {
        &self.0[self.0.partition_point(|&(id, _)| id < document_row)..]
    }
}

fn document_id(row: &RowSnapshot) -> Option<u64> {
    row.selection_row.as_ref().map(|row| row.row)
}

pub struct CapturedSelection {
    snapshot: Arc<TermSnapshot>,
    document_rows: Arc<DocumentRows>,
    selection: Selection,
    text: Option<String>,
}

impl CapturedSelection {
    pub fn start(
        snapshot: Arc<TermSnapshot>,
        row: u32,
        col: u32,
        mode: SelectionMode,
    ) -> Option<Self> {
        let hit = hit(&snapshot, row, col, mode)?;
        let selection = start_at_hit(hit, mode);
        let document_rows = Arc::new(DocumentRows::new(&snapshot));
        Self::new(snapshot, document_rows, selection)
    }

    pub fn from_live(
        snapshot: Arc<TermSnapshot>,
        terminal: &crate::Terminal,
    ) -> Option<Self> {
        if snapshot.on_alt_screen != terminal.on_alt_screen()
            || snapshot.viewport_cols != terminal.viewport().cols
        {
            return None;
        }
        let selection = terminal.selection()?.clone();
        if selection.is_empty() {
            return None;
        }
        let document_rows = Arc::new(DocumentRows::new(&snapshot));
        let selected = Self::new(snapshot, document_rows, selection)?;
        let live = super::selection_text(terminal.selection(), terminal.active())?;
        (selected.text() == Some(live.as_str())).then_some(selected)
    }

    pub fn extend(
        &self,
        snapshot: Arc<TermSnapshot>,
        row: u32,
        col: u32,
        extend: SelectionExtend,
    ) -> Option<Self> {
        if !self.matches_scene(&snapshot) {
            return None;
        }
        // Reuse the index across highlight and status updates. Only the
        // document ID at each vector position determines the index.
        let document_rows = if Arc::ptr_eq(&self.snapshot, &snapshot)
            || self
                .snapshot
                .rows
                .iter()
                .zip(&snapshot.rows)
                .all(|(old, new)| document_id(old) == document_id(new))
        {
            self.document_rows.clone()
        } else {
            Arc::new(DocumentRows::new(&snapshot))
        };
        let selection = match extend {
            SelectionExtend::Drag => self.selection.clone(),
            SelectionExtend::FromStart | SelectionExtend::FromStartBlock => {
                let rectangular = extend == SelectionExtend::FromStartBlock;
                let (start, _) = self.selection.ordered();
                let scale = document_rows
                    .at_or_after(start.row)
                    .first()
                    .filter(|&&(id, _)| id == start.row)
                    .map_or(1, |&(_, position)| {
                        u32::from(
                            snapshot.rows[position]
                                .line_attr
                                .text_layout()
                                .0
                                .columns_per_cell(),
                        )
                    });
                self.selection.restart_for_extension(rectangular, scale)
            }
        };
        let hit = hit(&snapshot, row, col, selection.mode)?;
        let &(id, position) = document_rows.at_or_after(selection.origin.row).first()?;
        if id != selection.origin.row {
            return None;
        }
        let row = &snapshot.rows[position];
        let origin = row.selection_row.as_ref()?.text_row(row);
        let selection = extend_to_hit(&selection, origin, hit);
        Self::new(snapshot, document_rows, selection)
    }

    /// Extend a retained document drag to a displayed hit after autoscroll
    /// has moved the origin out of view. Validate the displayed portion against
    /// live rows; the snapshot has no text for the offscreen part.
    pub fn extend_live_from_offscreen_origin(
        snapshot: &TermSnapshot,
        terminal: &crate::Terminal,
        screen_row: u32,
        col: u32,
    ) -> Option<Selection> {
        let selection = terminal.selection()?;
        if selection.is_empty()
            || snapshot.on_alt_screen
            || terminal.on_alt_screen()
            || snapshot.viewport_cols != terminal.viewport().cols
            || snapshot.rows.iter().any(|row| {
                row.selection_row
                    .as_ref()
                    .is_some_and(|row| row.row == selection.origin.row)
            })
        {
            return None;
        }
        let hit = hit(snapshot, screen_row, col, selection.mode)?;
        let screen = terminal.active();
        let origin = rendered_row_ref(screen, selection.origin.row)?;
        let extended = extend_to_hit(selection, origin.text(), hit);
        let (first, last) = extended.ordered();
        for row in &snapshot.rows {
            let Some(metadata) = &row.selection_row else {
                continue;
            };
            if row.screen_row != screen_row && !(first.row..=last.row).contains(&metadata.row) {
                continue;
            }
            let live = rendered_row_ref(screen, metadata.row);
            let matches = match live {
                Some(live) => metadata.matches_live_row(row, live),
                None => row.block_separator,
            };
            if !matches {
                return None;
            }
        }
        Some(extended)
    }

    fn new(
        snapshot: Arc<TermSnapshot>,
        document_rows: Arc<DocumentRows>,
        selection: Selection,
    ) -> Option<Self> {
        let text = if selection.is_empty() {
            None
        } else {
            let (first, last) = selection.ordered();
            let mut text = String::new();
            let mut next = first.row;
            let mut rows = document_rows.at_or_after(first.row).iter().peekable();
            while let Some(&(index, position)) = rows.next() {
                if index > last.row {
                    break;
                }
                // The last displayed copy of a document row supplies its text.
                if rows.peek().is_some_and(|&&(id, _)| id == index) {
                    continue;
                }
                if index != next {
                    return None;
                }
                let row = &snapshot.rows[position];
                if row.block_separator {
                    text.push('\n');
                } else {
                    let row = row.selection_row.as_ref()?.text_row(row);
                    append_selected_text(&mut text, row, selection.mode, index, first, last);
                }
                next += 1;
            }
            if next <= last.row {
                return None;
            }
            Some(text)
        };
        Some(Self {
            snapshot,
            document_rows,
            selection,
            text,
        })
    }

    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// Reuse the drag endpoints once the presented scene matches live rows.
    pub fn as_live_selection(
        &self,
        presented: &Arc<TermSnapshot>,
        terminal: &crate::Terminal,
    ) -> Option<&Selection> {
        (terminal.matches_render_snapshot(presented) && self.matches_scene(presented))
            .then_some(&self.selection)
    }

    pub fn matches_scene(
        &self,
        snapshot: &Arc<TermSnapshot>,
    ) -> bool {
        if Arc::ptr_eq(&self.snapshot, snapshot) {
            return true;
        }
        let (first, last) = self.selection.ordered();
        let selected_rows =
            first.row.min(self.selection.origin.row)..=last.row.max(self.selection.origin.row);
        let selected = |row: &RowSnapshot| {
            row.selection_row.as_ref().is_some_and(|metadata| {
                selected_rows.contains(&metadata.row)
                    || row.sized_text.iter().any(|slice| {
                        metadata
                            .row
                            .checked_sub(u64::from(slice.row_offset))
                            .is_some_and(|anchor| selected_rows.contains(&anchor))
                    })
            })
        };
        self.snapshot.on_alt_screen == snapshot.on_alt_screen
            && self.snapshot.viewport_cols == snapshot.viewport_cols
            && self.snapshot.viewport_rows == snapshot.viewport_rows
            && self.snapshot.viewport_offset == snapshot.viewport_offset
            && self.snapshot.search_active == snapshot.search_active
            && self.snapshot.status_line_row == snapshot.status_line_row
            && self.snapshot.rows.len() == snapshot.rows.len()
            && self
                .snapshot
                .rows
                .iter()
                .zip(&snapshot.rows)
                .all(|(old, new)| {
                    Arc::ptr_eq(old, new)
                        || (!selected(old) && !selected(new))
                        || old.screen_row == new.screen_row
                            && old.sticky_prompt == new.sticky_prompt
                            && old.block_separator == new.block_separator
                            && old.selection_row == new.selection_row
                            && old.line_attr == new.line_attr
                            && old.cells == new.cells
                            && old.sized_text == new.sized_text
                })
    }

    pub fn apply_highlights(
        &self,
        snapshot: &mut TermSnapshot,
    ) {
        for row in &mut snapshot.rows {
            if let Some(mask) = self.highlight_mask(row)
                && row.selected != mask
            {
                Arc::make_mut(row).selected = mask;
            }
        }
    }

    /// Return the captured highlight mask for a document row, if applicable.
    pub fn highlight_mask(
        &self,
        row: &RowSnapshot,
    ) -> Option<Vec<bool>> {
        let metadata = row.selection_row.as_ref()?;
        if self.text.is_none() || row.block_separator {
            return Some(Vec::new());
        }
        let text_row = metadata.text_row(row);
        let columns_per_cell = u32::from(row.line_attr.text_layout().0.columns_per_cell());
        let cols = row.line_attr.display_cols(row.cells.len() as u32);
        let mut flags = (0..cols).map(|col| {
            let (offset, col) = text_row.logical_text_hit(col);
            let scale = if offset == 0 { columns_per_cell } else { 1 };
            metadata
                .row
                .checked_sub(u64::from(offset))
                .is_some_and(|row| {
                    self.selection
                        .contains_in_row(SelectionPoint { row, col }, scale)
                })
        });
        let Some(first) = flags.position(|selected| selected) else {
            return Some(Vec::new());
        };
        let mut mask = Vec::with_capacity(cols as usize);
        mask.resize(first, false);
        mask.push(true);
        mask.extend(flags);
        Some(mask)
    }
}

fn document_row(
    snapshot: &TermSnapshot,
    index: u64,
) -> Option<RowText<'_>> {
    snapshot.rows.iter().find_map(|row| {
        let metadata = row.selection_row.as_ref()?;
        (metadata.row == index).then(|| metadata.text_row(row))
    })
}

fn hit(
    snapshot: &TermSnapshot,
    screen_row: u32,
    col: u32,
    mode: SelectionMode,
) -> Option<(SelectionPoint, RowText<'_>)> {
    let source = snapshot
        .rows
        .iter()
        .find(|row| row.screen_row == screen_row)?;
    let metadata = source
        .selection_row
        .as_ref()
        .filter(|_| !source.block_separator)?;
    let row = metadata.text_row(source);
    if mode == SelectionMode::Block {
        return (col < snapshot.viewport_cols.max(row.cells.len() as u32)).then_some((
            SelectionPoint {
                row: metadata.row,
                col,
            },
            row,
        ));
    }
    let (offset, col) = row.text_hit(col);
    let index = metadata.row.checked_sub(u64::from(offset))?;
    if offset != 0 {
        return Some((
            SelectionPoint { row: index, col },
            document_row(snapshot, index)?,
        ));
    }
    (col < row.line_attr.display_cols(row.cells.len() as u32))
        .then_some((SelectionPoint { row: index, col }, row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::selection_text;
    use crate::snapshot::snapshot_terminal;
    use crate::test_support::TestTerm;

    #[test]
    fn captured_drag_reuses_row_positions_and_reindexes_changed_scenes() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"one\r\ntwo\r\nthree");
        let snapshot = Arc::new(snapshot_terminal(&mut term.inner));
        let drag = CapturedSelection::start(snapshot.clone(), 0, 0, SelectionMode::Char).unwrap();
        let mut scene = (*snapshot).clone();
        Arc::make_mut(&mut scene.rows[0]).selected = vec![true];
        let extended = drag
            .extend(Arc::new(scene.clone()), 0, 1, SelectionExtend::Drag)
            .unwrap();
        assert_eq!(extended.text(), Some("on"));
        assert!(Arc::ptr_eq(&drag.document_rows, &extended.document_rows));

        scene.rows.swap(1, 2);
        let extended = drag
            .extend(Arc::new(scene.clone()), 2, 4, SelectionExtend::Drag)
            .unwrap();
        assert_eq!(extended.text(), Some("one\ntwo\nthree"));
        assert!(!Arc::ptr_eq(&drag.document_rows, &extended.document_rows));

        Arc::make_mut(&mut scene.rows[2]).selection_row = None;
        assert!(
            drag.extend(Arc::new(scene), 2, 4, SelectionExtend::Drag)
                .is_none()
        );
    }

    #[test]
    fn captured_drag_round_trips_to_live_selection_on_both_screens() {
        for alternate in [false, true] {
            let mut term = TestTerm::new(8, 3, 100, 16, 8);
            if alternate {
                term.process(b"\x1b[?1049h");
            }
            term.process(b"one\r\ntwo\r\nthree\r\nfour");
            let snapshot = Arc::new(snapshot_terminal(&mut term.inner));
            let drag = CapturedSelection::start(snapshot.clone(), 2, 1, SelectionMode::Char)
                .unwrap()
                .extend(snapshot.clone(), 2, 3, SelectionExtend::Drag)
                .unwrap();

            let live = drag.as_live_selection(&snapshot, &term.inner).unwrap();
            assert_eq!(
                selection_text(Some(live), term.active()).as_deref(),
                Some("our")
            );
            term.set_selection(Some(live.clone()));
            let captured = CapturedSelection::from_live(snapshot, &term.inner).unwrap();
            assert_eq!(captured.text(), Some("our"));
        }
    }

    #[test]
    fn captured_block_drag_highlights_double_width_rows_and_converts_on_shift_alt() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"01234567\r\n\x1b#6ABCD\r\nabcdefgh");
        let snapshot = Arc::new(snapshot_terminal(&mut term.inner));

        // Drag top-right (row 0, col 5) to bottom-left (row 2, col 2).
        let block = CapturedSelection::start(snapshot.clone(), 0, 5, SelectionMode::Block)
            .unwrap()
            .extend(snapshot.clone(), 2, 2, SelectionExtend::Drag)
            .unwrap();
        assert_eq!(block.text(), Some("2345\nBC\ncdef"));
        assert_eq!(
            block.highlight_mask(&snapshot.rows[0]).as_deref(),
            Some(&[false, false, true, true, true, true, false, false][..])
        );
        assert_eq!(
            block.highlight_mask(&snapshot.rows[1]).as_deref(),
            Some(&[false, true, true, false][..])
        );

        // Shift-click without Alt keeps rectangular mode from top-left (0, 2).
        let shifted = block
            .extend(snapshot.clone(), 1, 3, SelectionExtend::FromStart)
            .unwrap();
        assert_eq!(shifted.selection.mode, SelectionMode::Block);
        assert_eq!(shifted.text(), Some("23\nB"));

        // Round-trip through live selection.
        let live = block.as_live_selection(&snapshot, &term.inner).unwrap();
        term.set_selection(Some(live.clone()));
        let from_live = CapturedSelection::from_live(snapshot.clone(), &term.inner).unwrap();
        assert_eq!(from_live.text(), Some("2345\nBC\ncdef"));

        // Shift+Alt-click on a Char selection starting on the double-width row
        // at 'B' (logical col 1 = screen col 2) converts to Block at col 2.
        let linear = CapturedSelection::start(snapshot.clone(), 1, 2, SelectionMode::Char)
            .unwrap()
            .extend(snapshot.clone(), 1, 5, SelectionExtend::Drag)
            .unwrap();
        assert_eq!(linear.text(), Some("BC"));
        let converted = linear
            .extend(snapshot.clone(), 2, 5, SelectionExtend::FromStartBlock)
            .unwrap();
        assert_eq!(converted.selection.mode, SelectionMode::Block);
        assert_eq!(converted.text(), Some("BC\ncdef"));
    }

    #[test]
    fn captured_block_extends_live_from_offscreen_origin() {
        let mut term = TestTerm::new(8, 2, 100, 16, 8);
        term.process(b"012345\r\nabcdef\r\nABCDEF");
        let start =
            crate::selection::start_document_selection(term.active(), 0, 2, SelectionMode::Block)
                .unwrap();
        let initial =
            crate::selection::extend_document_selection(&start, term.active(), 1, 4).unwrap();
        term.set_selection(Some(initial));

        // Scroll viewport down to rows 1..=2 so row 0 (origin) is offscreen.
        let snapshot = Arc::new(snapshot_terminal(&mut term.inner));
        let extended =
            CapturedSelection::extend_live_from_offscreen_origin(&snapshot, &term.inner, 1, 3)
                .unwrap();
        assert_eq!(extended.mode, SelectionMode::Block);
        assert_eq!(
            selection_text(Some(&extended), term.active()).as_deref(),
            Some("23\ncd\nCD")
        );
    }

    #[test]
    fn matches_scene_keeps_selection_when_preceding_row_loses_wrap() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(b"0123456789word");
        let before = Arc::new(snapshot_terminal(&mut term.inner));
        assert!(
            before.rows[0]
                .selection_row
                .as_ref()
                .is_some_and(CapturedRow::is_wrapped)
        );

        let captured = CapturedSelection::start(before.clone(), 1, 0, SelectionMode::Char)
            .unwrap()
            .extend(before, 1, 3, SelectionExtend::Drag)
            .unwrap();
        assert_eq!(captured.text(), Some("word"));

        // Erasing row 0 clears row 0's wrap bit without changing row 1's text.
        term.process(b"\x1b[1;1H\x1b[2K");
        let after = Arc::new(snapshot_terminal(&mut term.inner));
        assert!(captured.matches_scene(&after));
    }
}
