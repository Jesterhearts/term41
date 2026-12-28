use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::Index;
use std::ops::IndexMut;
use std::ops::Range;

use parking_lot::Mutex;

use crate::Row;
use crate::screen::row_has_pty_cells;
use crate::screen::row_has_visible_style;

/// Keep edits and their invalidation together. A print run can borrow the same
/// row many times, so classify it once, at the next content query.
#[derive(Debug, Default)]
pub(crate) struct GridRows {
    rows: VecDeque<Row>,
    index: Mutex<Option<Box<ContentIndex>>>,
}

#[derive(Debug, Default, Clone, Copy)]
struct RowState {
    dirty: bool,
    pty_cells: bool,
    visible_cells: bool,
    exit: bool,
    visible_mark: bool,
    marked: bool,
    command: bool,
    boundary: bool,
}

impl RowState {
    fn with_marks(
        self,
        row: &Row,
    ) -> Self {
        let command = row.marks.command_start_col.is_some();
        let exit = row.marks.exit_status.is_some();
        let boundary = row.marks.output_start || exit;
        Self {
            exit,
            visible_mark: row.marks.prompt_start || boundary,
            marked: row.marks.prompt_start
                || command
                || boundary
                || row.marks.output_start_col.is_some(),
            command,
            boundary,
            ..self
        }
    }

    fn pty(self) -> bool {
        self.pty_cells || self.exit
    }
}

#[derive(Debug, Default)]
struct ContentIndex {
    states: VecDeque<RowState>,
    // Absolute positions survive front recycling without renumbering.
    origin: usize,
    dirty: VecDeque<usize>,
    marked: BTreeSet<usize>,
    pty_rows: usize,
    visible_end: usize,
    mark_end: usize,
    commands: usize,
    boundaries: usize,
    #[cfg(test)]
    classifications: usize,
}

impl ContentIndex {
    fn invalidate(
        &mut self,
        local: usize,
    ) {
        if !self.states[local].dirty {
            self.states[local].dirty = true;
            self.dirty.push_back(self.origin + local);
        }
    }

    fn replace(
        &mut self,
        local: usize,
        next: RowState,
    ) {
        let old = std::mem::replace(&mut self.states[local], next);
        self.pty_rows = self.pty_rows - old.pty() as usize + next.pty() as usize;
        self.commands = self.commands - old.command as usize + next.command as usize;
        self.boundaries = self.boundaries - old.boundary as usize + next.boundary as usize;
        if old.marked != next.marked {
            if next.marked {
                self.marked.insert(self.origin + local);
            } else {
                self.marked.remove(&(self.origin + local));
            }
        }
        if next.visible_mark {
            self.mark_end = self.mark_end.max(local + 1);
        } else if old.visible_mark && self.mark_end == local + 1 {
            self.mark_end = self
                .marked
                .iter()
                .rev()
                .map(|i| i - self.origin)
                .find(|&i| self.states[i].visible_mark)
                .map_or(0, |i| i + 1);
        }
        if next.visible_cells {
            self.visible_end = self.visible_end.max(local + 1);
        } else if self.visible_end == local + 1 {
            self.visible_end = self
                .states
                .range(..local)
                .rposition(|state| state.visible_cells)
                .map_or(0, |i| i + 1);
        }
    }

    fn refresh(
        &mut self,
        rows: &VecDeque<Row>,
    ) {
        while let Some(absolute) = self.dirty.pop_front() {
            let Some(local) = absolute.checked_sub(self.origin) else {
                continue;
            };
            let Some(row) = rows.get(local) else {
                continue;
            };
            #[cfg(test)]
            {
                self.classifications += 1;
            }
            let cells = row_has_pty_cells(row);
            self.replace(
                local,
                RowState {
                    pty_cells: cells,
                    visible_cells: cells || row.marks.bookmark || row_has_visible_style(row),
                    ..Default::default()
                }
                .with_marks(row),
            );
        }
    }
}

impl GridRows {
    /// Only for fresh, unpainted rows from `Row::new`. Use `From` for styled
    /// or populated rows so the first query classifies them.
    pub(crate) fn blank(rows: VecDeque<Row>) -> Self {
        let index = ContentIndex {
            states: vec![RowState::default(); rows.len()].into(),
            ..Default::default()
        };
        Self {
            rows,
            index: Mutex::new(Some(Box::new(index))),
        }
    }

    fn index_content(&self) -> parking_lot::MappedMutexGuard<'_, ContentIndex> {
        let mut index = parking_lot::MutexGuard::map(self.index.lock(), |slot| {
            slot.get_or_insert_with(|| {
                Box::new(ContentIndex {
                    states: vec![RowState::default(); self.len()].into(),
                    dirty: (0..self.len()).collect(),
                    ..Default::default()
                })
            })
            .as_mut()
        });
        index.refresh(&self.rows);
        index
    }

    pub(crate) fn has_pty_content(&self) -> bool {
        self.index_content().pty_rows != 0
    }

    pub(crate) fn content_len(&self) -> usize {
        let index = self.index_content();
        index.visible_end.max(index.mark_end)
    }

    pub(crate) fn has_unfinished_command(&self) -> bool {
        let index = self.index_content();
        index.commands != 0 && index.boundaries == 0
    }

    pub(crate) fn previous_prompt(
        &self,
        local: usize,
    ) -> Option<usize> {
        let index = self.index_content();
        index
            .marked
            .range(..index.origin + local)
            .rev()
            .map(|absolute| absolute - index.origin)
            .find(|&local| self.rows[local].marks.prompt_start)
    }

    /// The edit must only change shell marks. Cell data and line attributes
    /// keep their cached classification. Use indexed mutation for other edits.
    pub(crate) fn edit_shell_marks(
        &mut self,
        local: usize,
        edit: impl FnOnce(&mut Row),
    ) {
        let row = &mut self.rows[local];
        edit(row);
        if let Some(index) = self.index.get_mut()
            && !index.states[local].dirty
        {
            index.replace(local, index.states[local].with_marks(row));
        }
    }

    pub(crate) fn clear_shell_marks(&mut self) {
        let (origin, marked) = {
            let mut index = self.index_content();
            (index.origin, std::mem::take(&mut index.marked))
        };
        for absolute in marked {
            self.edit_shell_marks(absolute - origin, Row::clear_shell_marks);
        }
    }

    pub(crate) fn clear_command_starts(&mut self) {
        let commands = {
            let index = self.index_content();
            index
                .marked
                .iter()
                .map(|i| i - index.origin)
                .filter(|&i| index.states[i].command)
                .collect::<Vec<_>>()
        };
        for local in commands {
            self.edit_shell_marks(local, |row| row.marks.command_start_col = None);
        }
    }

    pub(crate) fn push_back(
        &mut self,
        row: Row,
    ) {
        if let Some(index) = self.index.get_mut() {
            index.states.push_back(RowState::default());
            index.invalidate(self.rows.len());
        }
        self.rows.push_back(row);
    }

    pub(crate) fn get_mut(
        &mut self,
        local: usize,
    ) -> Option<&mut Row> {
        (local < self.len()).then(|| &mut self[local])
    }

    pub(crate) fn pop_front(&mut self) -> Option<Row> {
        let row = self.rows.pop_front()?;
        if let Some(index) = self.index.get_mut() {
            index.replace(0, RowState::default());
            index.states.pop_front();
            index.origin += 1;
            index.visible_end = index.visible_end.saturating_sub(1);
            index.mark_end = index.mark_end.saturating_sub(1);
            if index.dirty.len() > 2 * self.rows.len() {
                index.dirty.retain(|&i| i >= index.origin);
            }
        }
        Some(row)
    }

    pub(crate) fn pop_back(&mut self) -> Option<Row> {
        let row = self.rows.pop_back()?;
        let local = self.rows.len();
        if let Some(index) = self.index.get_mut() {
            index.replace(local, RowState::default());
            index.states.pop_back();
            if index.dirty.len() > 2 * self.rows.len() {
                let end = index.origin + self.rows.len();
                index.dirty.retain(|&row| row < end);
            }
        }
        Some(row)
    }

    pub(crate) fn back_mut(&mut self) -> Option<&mut Row> {
        self.len().checked_sub(1).map(|local| &mut self[local])
    }

    pub(super) fn row_pair_mut(
        &mut self,
        src: usize,
        dst: usize,
    ) -> (&Row, &mut Row) {
        assert_ne!(src, dst);
        if let Some(index) = self.index.get_mut() {
            index.invalidate(dst);
        }
        let (src, dst) = deque_row_pair_mut(&mut self.rows, src, dst);
        (src, dst)
    }

    pub(crate) fn as_deque_mut_reset_index(&mut self) -> &mut VecDeque<Row> {
        *self.index.get_mut() = None;
        &mut self.rows
    }

    pub(crate) fn into_deque(self) -> VecDeque<Row> {
        self.rows
    }

    // Copy in scroll order before the deque rotates. Pending edits stay queued
    // by position, so a dirty source or destination needs a fresh
    // classification.
    pub(super) fn shift_region(
        &mut self,
        range: Range<usize>,
        delta: isize,
    ) -> &mut VecDeque<Row> {
        if let Some(index) = self.index.get_mut() {
            let move_row = |src: usize| {
                let dst = src.checked_add_signed(delta).expect("retained row");
                if index.states[src].dirty || index.states[dst].dirty {
                    index.invalidate(dst);
                } else {
                    index.replace(dst, index.states[src]);
                }
            };
            if delta < 0 {
                (range.start + delta.unsigned_abs()..range.end).for_each(move_row);
            } else {
                (range.start..range.end - delta as usize)
                    .rev()
                    .for_each(move_row);
            }
            let blanks = if delta < 0 {
                range.end - delta.unsigned_abs()..range.end
            } else {
                range.start..range.start + delta as usize
            };
            for local in blanks {
                index.invalidate(local);
            }
        }
        &mut self.rows
    }

    pub(crate) fn range_mut(
        &mut self,
        range: Range<usize>,
    ) -> impl DoubleEndedIterator<Item = &mut Row> {
        if let Some(index) = self.index.get_mut() {
            for local in range.clone() {
                index.invalidate(local);
            }
        }
        self.rows.range_mut(range)
    }
}

impl From<VecDeque<Row>> for GridRows {
    fn from(rows: VecDeque<Row>) -> Self {
        Self {
            rows,
            index: Mutex::new(None),
        }
    }
}

impl IntoIterator for GridRows {
    type IntoIter = std::collections::vec_deque::IntoIter<Row>;
    type Item = Row;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

impl Deref for GridRows {
    type Target = VecDeque<Row>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

pub(super) fn deque_row_pair_mut(
    rows: &mut VecDeque<Row>,
    a: usize,
    b: usize,
) -> (&mut Row, &mut Row) {
    assert_ne!(a, b);
    let (front, back) = rows.as_mut_slices();
    let split = front.len();
    match (a < split, b < split) {
        (true, true) => slice_row_pair_mut(front, a, b),
        (false, false) => slice_row_pair_mut(back, a - split, b - split),
        (true, false) => (&mut front[a], &mut back[b - split]),
        (false, true) => (&mut back[a - split], &mut front[b]),
    }
}

fn slice_row_pair_mut(
    rows: &mut [Row],
    a: usize,
    b: usize,
) -> (&mut Row, &mut Row) {
    let [a, b] = rows
        .get_disjoint_mut([a, b])
        .expect("distinct retained rows");
    (a, b)
}

impl Index<usize> for GridRows {
    type Output = Row;

    fn index(
        &self,
        local: usize,
    ) -> &Row {
        &self.rows[local]
    }
}

impl IndexMut<usize> for GridRows {
    fn index_mut(
        &mut self,
        local: usize,
    ) -> &mut Row {
        if let Some(index) = self.index.get_mut() {
            index.invalidate(local);
        }
        &mut self.rows[local]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::row_has_visible_content;
    use crate::snapshot::snapshot_terminal;
    use crate::test_support::TestTerm;

    fn check(rows: &GridRows) {
        assert_eq!(
            rows.content_len(),
            rows.iter()
                .rposition(row_has_visible_content)
                .map_or(0, |i| i + 1)
        );
        assert_eq!(
            rows.has_pty_content(),
            rows.iter()
                .any(|r| row_has_pty_cells(r) || r.marks.exit_status.is_some())
        );
        assert_eq!(
            rows.has_unfinished_command(),
            rows.iter().any(|r| r.marks.command_start_col.is_some())
                && !rows
                    .iter()
                    .any(|r| r.marks.output_start || r.marks.exit_status.is_some())
        );
    }

    #[test]
    fn previous_prompt_skips_other_marks_and_tracks_recycled_rows() {
        let mut rows = GridRows::blank(vec![Row::default(); 6].into());
        rows.edit_shell_marks(1, |row| row.marks.prompt_start = true);
        rows.edit_shell_marks(3, |row| row.marks.output_start = true);
        rows.edit_shell_marks(4, |row| row.marks.prompt_start = true);
        assert_eq!(rows.previous_prompt(1), None);
        assert_eq!(rows.previous_prompt(4), Some(1));
        assert_eq!(rows.previous_prompt(5), Some(4));

        rows.pop_front().unwrap();
        assert_eq!(rows.previous_prompt(3), Some(0));
        rows[0].marks.prompt_start = false;
        assert_eq!(rows.previous_prompt(3), None);
        assert_eq!(rows.previous_prompt(4), Some(3));
        rows.clear_shell_marks();
        assert_eq!(rows.previous_prompt(4), None);
    }

    #[test]
    fn blank_prompt_markers_and_snapshots_do_not_classify_cells() {
        let mut term = TestTerm::new(256, 100, 10, 16, 8);
        for _ in 0..4 {
            for (input, end) in [
                (b"\x1b[100H\x1b]133;A\x07".as_slice(), 100),
                (b"\x1b[H\x1b]633;A\x07".as_slice(), 1),
            ] {
                term.process(input);
                snapshot_terminal(&mut term.inner);
                snapshot_terminal(&mut term.inner);
                assert_eq!(term.pane.active.grid.rows.content_len(), end);
                assert!(!term.pane.active.grid.rows.has_pty_content());
                assert!(term.pane.active.archive.blocks().is_empty());
                assert_eq!(
                    term.pane.active.grid.rows.index_content().classifications,
                    0
                );
            }
        }
    }

    #[test]
    fn clearing_marks_preserves_cells_and_removes_exit_status_content() {
        let mut term = TestTerm::new_80x24();
        term.process(b"x\x1b[9H\x1b]133;C\x07");
        let rows = &mut term.inner.pane.active.grid.rows;
        rows.edit_shell_marks(3, |row| row.marks.command_start_col = Some(2));
        rows.edit_shell_marks(12, |row| row.marks.exit_status = Some(0));
        check(rows);
        rows.clear_command_starts();
        assert_eq!(rows[3].marks.command_start_col, None);
        assert_eq!(rows.content_len(), 13);
        rows.clear_shell_marks();
        check(rows);
        assert_eq!(rows.content_len(), 1);
        assert!(rows.has_pty_content());
        rows.edit_shell_marks(12, |row| row.marks.exit_status = Some(0));
        rows[0] = rows[1].clone();
        assert!(rows.has_pty_content());
        rows.clear_shell_marks();
        assert!(!rows.has_pty_content());
        assert_eq!(rows.content_len(), 0);
    }

    #[test]
    fn region_scroll_only_classifies_edits_and_new_blanks() {
        let mut term = TestTerm::new(80, 24, 10, 16, 8);
        term.process(b"\x1b[2;22r\x1b[8H\x1b]133;A\x07text");
        check(&term.pane.active.grid.rows);
        let before = term.pane.active.grid.rows.index_content().classifications;
        term.process(b"\x1b[S");
        check(&term.pane.active.grid.rows);
        assert_eq!(term.pane.active.grid.rows.content_len(), 7);
        assert_eq!(
            term.pane.active.grid.rows.index_content().classifications,
            before + 1
        );
        term.process(b"\x1b[15Hpending\x1b[T");
        check(&term.pane.active.grid.rows);
        assert_eq!(term.pane.active.grid.rows.content_len(), 16);
    }

    #[test]
    fn height_only_resize_keeps_classifications_for_retained_rows() {
        let mut term = TestTerm::new(80, 24, 10, 16, 8);
        term.process(b"text");
        let before = term.pane.active.grid.rows.index_content().classifications;
        term.resize(80, 12);
        check(&term.pane.active.grid.rows);
        assert_eq!(
            term.pane.active.grid.rows.index_content().classifications,
            before
        );
    }

    #[test]
    fn content_matches_rows_after_edits_moves_recycling_and_reflow() {
        let mut term = TestTerm::new(10, 5, 2, 16, 8);
        for input in [
            "\x1b[5H ",
            "\x1b[2K",
            "\x1b[41m\x1b[2K\x1b[0m",
            "\x1b[H\x1b]633;A\x07",
            "\x1b[2H\x1b]133;B\x07",
            "\x1b[3H\x1b]133;C\x07",
            "\x1b]133;D;0\x07",
            "\x1b[H\x1b[L",
            "\x1b[M",
            "\x1b[2;4r\x1b[S",
            "\x1b[T",
            "\x1b[r",
            "\x1b[5Htext\r\n\r\n\r\n\r\n\r\n\r\n",
            "\x1b[3J",
            "\x1b[2J",
            "\x1b[Hlong wrapped text",
        ] {
            term.process(input.as_bytes());
            check(&term.pane.active.grid.rows);
        }
        for width in [4, 16] {
            term.resize(width, 5);
            check(&term.pane.active.grid.rows);
        }
    }
}
