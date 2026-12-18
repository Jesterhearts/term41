use std::collections::BTreeMap;
use std::sync::Arc;

use super::Selection;
use super::SelectionMode;
use super::SelectionPoint;
use super::endpoints::extend_to_hit;
use super::endpoints::start_at_hit;
use super::rendered::rendered_row_ref;
use super::text::append_selected_row;
use crate::Row;
use crate::RowSnapshot;
use crate::TermSnapshot;
use crate::screen::row::CellSpace;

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
            spaces: row.spaces.clone(),
            wrapped: row.wrapped,
            wrap_end: row.wrap_end,
        }
    }

    fn text_row(
        &self,
        snapshot: &RowSnapshot,
    ) -> Row {
        let width = self.spaces.len().min(snapshot.cells.len());
        Row {
            cells: snapshot.cells[..width].to_vec(),
            spaces: self.spaces[..width].to_vec(),
            line_attr: snapshot.line_attr,
            sized_text: snapshot.sized_text.clone(),
            wrapped: self.wrapped,
            wrap_end: self.wrap_end,
            ..Row::default()
        }
    }

    fn matches_live_row(
        &self,
        snapshot: &RowSnapshot,
        live: &Row,
    ) -> bool {
        self.spaces == live.spaces
            && self.wrapped == live.wrapped
            && self.wrap_end == live.wrap_end
            && snapshot.cells.get(..live.cells.len()) == Some(live.cells.as_slice())
            && snapshot.line_attr == live.line_attr
            && snapshot.sized_text == live.sized_text
    }
}

pub struct CapturedSelection {
    snapshot: Arc<TermSnapshot>,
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
        let (point, row) = hit(&snapshot, row, col)?;
        let selection = start_at_hit((point, &row), mode, !snapshot.on_alt_screen);
        Self::new(snapshot, selection)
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
        if selection.rendered == snapshot.on_alt_screen || selection.is_empty() {
            return None;
        }
        let selected = Self::new(snapshot, selection)?;
        let live = super::selection_text(terminal.selection(), terminal.active())?;
        (selected.text() == Some(live.as_str())).then_some(selected)
    }

    pub fn extend(
        &self,
        snapshot: Arc<TermSnapshot>,
        row: u32,
        col: u32,
        restart: bool,
    ) -> Option<Self> {
        if !self.matches_scene(&snapshot) {
            return None;
        }
        let selection = if restart {
            self.selection.restart_at_ordered_start()
        } else {
            self.selection.clone()
        };
        let (point, row) = hit(&snapshot, row, col)?;
        let origin = document_row(&snapshot, selection.origin.row)?;
        let selection = extend_to_hit(&selection, &origin, (point, &row));
        Self::new(snapshot, selection)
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
        if !selection.rendered
            || selection.is_empty()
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
        let (point, row) = hit(snapshot, screen_row, col)?;
        let screen = terminal.active();
        let origin = rendered_row_ref(screen, selection.origin.row)?;
        let extended = extend_to_hit(selection, origin, (point, &row));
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
        selection: Selection,
    ) -> Option<Self> {
        let text = if selection.is_empty() {
            None
        } else {
            let rows: BTreeMap<_, _> = snapshot
                .rows
                .iter()
                .filter_map(|row| Some((row.selection_row.as_ref()?.row, row.as_ref())))
                .collect();
            let (first, last) = selection.ordered();
            let mut text = String::new();
            let mut next = first.row;
            for (&index, row) in rows.range(first.row..=last.row) {
                if index != next {
                    return None;
                }
                if row.block_separator {
                    text.push('\n');
                } else {
                    let row = row.selection_row.as_ref()?.text_row(row);
                    append_selected_row(&mut text, &row, selection.mode, index, first, last);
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
            return Some(vec![false; row.selected.len()]);
        }
        let text_row = metadata.text_row(row);
        let columns_per_cell = u32::from(row.line_attr.text_layout().0.columns_per_cell());
        Some(
            (0..row.selected.len())
                .map(|col| {
                    let (offset, col) = text_row.text_hit(col as u32 * columns_per_cell);
                    metadata
                        .row
                        .checked_sub(u64::from(offset))
                        .is_some_and(|row| self.selection.contains(SelectionPoint { row, col }))
                })
                .collect(),
        )
    }
}

fn document_row(
    snapshot: &TermSnapshot,
    index: u64,
) -> Option<Row> {
    snapshot.rows.iter().find_map(|row| {
        let metadata = row.selection_row.as_ref()?;
        (metadata.row == index).then(|| metadata.text_row(row))
    })
}

fn hit(
    snapshot: &TermSnapshot,
    screen_row: u32,
    col: u32,
) -> Option<(SelectionPoint, Row)> {
    let source = snapshot
        .rows
        .iter()
        .find(|row| row.screen_row == screen_row)?;
    let metadata = source
        .selection_row
        .as_ref()
        .filter(|_| !source.block_separator)?;
    let row = metadata.text_row(source);
    let (offset, col) = row.text_hit(col);
    let index = metadata.row.checked_sub(u64::from(offset))?;
    if offset != 0 {
        return Some((
            SelectionPoint { row: index, col },
            document_row(snapshot, index)?,
        ));
    }
    (col < row.line_attr.display_cols(row.len()))
        .then_some((SelectionPoint { row: index, col }, row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::selection_text;
    use crate::snapshot::snapshot_terminal;
    use crate::test_support::TestTerm;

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
                .extend(snapshot.clone(), 2, 3, false)
                .unwrap();

            let live = drag.as_live_selection(&snapshot, &term.inner).unwrap();
            assert_eq!(live.rendered, !alternate);
            assert_eq!(
                selection_text(Some(live), term.active()).as_deref(),
                Some("our")
            );
            term.set_selection(Some(live.clone()));
            let captured = CapturedSelection::from_live(snapshot, &term.inner).unwrap();
            assert_eq!(captured.text(), Some("our"));
        }
    }
}
