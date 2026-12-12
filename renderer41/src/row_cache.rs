use std::sync::Arc;

use config41::ColorPalette;
use font41::attrs::CellAttrs;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use crate::TabId;
use crate::paint::row_paintable_cols;

#[derive(Default)]
pub struct SnapshotRows {
    rows: Vec<Arc<RowSnapshot>>,
    generations: Vec<Option<u64>>,
    last_snapshot: Option<(TabId, u64, u32)>,
    changed: Vec<usize>,
}

pub enum RowChanges<'a> {
    Reset,
    Updated(&'a [usize]),
}

impl SnapshotRows {
    pub fn rows(&self) -> &[Arc<RowSnapshot>] {
        &self.rows
    }

    pub fn invalidate(&mut self) {
        self.last_snapshot = None;
    }

    /// Pad missing screen rows and reuse unchanged rows in a snapshot.
    /// Snapshot rows arrive in increasing screen order.
    pub fn update(
        &mut self,
        tab: TabId,
        snap: &TermSnapshot,
    ) -> RowChanges<'_> {
        let count = snap
            .rows
            .last()
            .map_or(0, |row| row.screen_row as usize + 1);
        let reset = self.rows.len() != count
            || self
                .last_snapshot
                .is_none_or(|(old_tab, generation, cols)| {
                    old_tab != tab
                        || cols != snap.viewport_cols
                        || (snap.reset_cached_rows && generation != snap.generation)
                });
        self.last_snapshot = Some((tab, snap.generation, snap.viewport_cols));
        self.changed.clear();

        let mut incoming = snap.rows.iter().peekable();
        if reset {
            self.rows.clear();
            self.generations.clear();
            for index in 0..count {
                let row = incoming.next_if(|row| row.screen_row as usize == index);
                self.generations.push(row.map(|row| row.generation));
                self.rows.push(row.cloned().unwrap_or_else(|| {
                    blank_row(index as u32, snap.viewport_cols, &snap.palette).into()
                }));
            }
            return RowChanges::Reset;
        }

        for (index, (cached, generation)) in
            self.rows.iter_mut().zip(&mut self.generations).enumerate()
        {
            if let Some(row) = incoming.next_if(|row| row.screen_row as usize == index) {
                if update_row(row, cached, generation) {
                    self.changed.push(index);
                }
            } else if generation.is_some()
                || (snap.viewport_cols != 0
                    && (cached.fg[0] != snap.palette.fg || cached.bg[0] != snap.palette.bg))
            {
                *cached = blank_row(index as u32, snap.viewport_cols, &snap.palette).into();
                *generation = None;
                self.changed.push(index);
            }
        }
        RowChanges::Updated(&self.changed)
    }

    /// Refresh the status row without touching the frozen terminal contents.
    pub fn update_status_row(
        &mut self,
        snap: &TermSnapshot,
    ) -> Option<usize> {
        let status = snap.status_line_row?;
        let row = snap.rows.iter().find(|row| row.screen_row == status)?;
        let index = status as usize;
        self.rows.extend(
            (self.generations.len()..=index)
                .map(|index| blank_row(index as u32, snap.viewport_cols, &snap.palette).into()),
        );
        self.generations.resize(self.rows.len(), None);
        update_row(row, &mut self.rows[index], &mut self.generations[index]).then_some(index)
    }
}

fn update_row(
    incoming: &Arc<RowSnapshot>,
    cached: &mut Arc<RowSnapshot>,
    generation: &mut Option<u64>,
) -> bool {
    if *generation == Some(incoming.generation)
        && cached.sticky_prompt == incoming.sticky_prompt
        && (!incoming.sticky_prompt || cached == incoming)
        && row_paintable_cols(cached) == row_paintable_cols(incoming)
    {
        return false;
    }
    *generation = Some(incoming.generation);
    cached.clone_from(incoming);
    true
}

pub fn blank_row(
    screen_row: u32,
    cols: u32,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cols = cols as usize;
    RowSnapshot {
        screen_row,
        generation: 0,
        cells: vec![smol_str::SmolStr::new_inline(" "); cols],
        attrs: vec![CellAttrs::default(); cols],
        fg: vec![palette.fg; cols],
        bg: vec![palette.bg; cols],
        fg_source: vec![terminal41::ColorSource::Default; cols],
        bg_source: vec![terminal41::ColorSource::Default; cols],
        underline_color: vec![None; cols],
        has_link: vec![false; cols],
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        selected: vec![false; cols],
        matched: vec![false; cols],
        active_match: vec![false; cols],
        prompt_start: false,
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
    }
}

#[cfg(test)]
mod tests {
    use palette::Srgb;

    use super::*;

    #[test]
    fn sparse_rows_follow_width_palette_and_extent_changes() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        snap.rows = vec![
            blank_row(0, 80, &snap.palette).into(),
            blank_row(1, 80, &snap.palette).into(),
        ];
        let tab = TabId(1);
        let mut cache = SnapshotRows::default();
        cache.update(tab, &snap);
        assert_eq!(cache.rows().len(), 2);

        snap.rows.push(blank_row(5, 80, &snap.palette).into());
        snap.status_line_row = Some(5);
        assert!(matches!(cache.update(tab, &snap), RowChanges::Reset));
        let blank = cache.rows()[2].clone();
        assert!(matches!(cache.update(tab, &snap), RowChanges::Updated([])));
        assert!(Arc::ptr_eq(&cache.rows()[2], &blank));

        snap.palette.bg = Srgb::new(2, 3, 4);
        assert!(matches!(
            cache.update(tab, &snap),
            RowChanges::Updated([2, 3, 4])
        ));
        let blank = &cache.rows()[2];
        assert_eq!(blank.bg[0], Srgb::new(2, 3, 4));
        assert_eq!(
            crate::paint::resolve_painted_cell(&snap, blank, 2, 0, None, true).fill_bg,
            None
        );

        snap.viewport_cols = 3;
        snap.rows = vec![
            blank_row(0, 3, &snap.palette).into(),
            blank_row(5, 3, &snap.palette).into(),
        ];
        assert!(matches!(cache.update(tab, &snap), RowChanges::Reset));
        for (index, row) in cache.rows().iter().enumerate() {
            assert_eq!(row.screen_row as usize, index);
            assert_eq!(row_paintable_cols(row), 3);
        }
    }

    #[test]
    fn extending_a_frozen_status_row_pads_each_gap_with_its_own_screen_index() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        snap.rows.truncate(1);
        let mut cache = SnapshotRows::default();
        cache.update(TabId(1), &snap);
        let first = cache.rows()[0].clone();

        snap.status_line_row = Some(4);
        snap.rows
            .push(blank_row(4, snap.viewport_cols, &snap.palette).into());
        assert_eq!(cache.update_status_row(&snap), Some(4));
        assert!(Arc::ptr_eq(&cache.rows()[0], &first));
        assert_eq!(
            cache
                .rows()
                .iter()
                .map(|row| row.screen_row)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn sticky_prompt_replaces_same_generation_and_can_be_unpinned() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        let original = snap.rows[0].clone();
        let mut pinned = original.as_ref().clone();
        pinned.sticky_prompt = true;
        pinned.cells[0] = "$".into();

        let tab = TabId(1);
        let mut cache = SnapshotRows::default();
        cache.update(tab, &snap);
        snap.rows[0] = pinned.into();
        assert!(matches!(cache.update(tab, &snap), RowChanges::Updated([0])));
        assert_eq!(cache.rows()[0].cells[0], "$");
        Arc::make_mut(&mut snap.rows[0]).cells[0] = ">".into();
        assert!(matches!(cache.update(tab, &snap), RowChanges::Updated([0])));
        assert_eq!(cache.rows()[0].cells[0], ">");
        snap.rows[0] = original;
        assert!(matches!(cache.update(tab, &snap), RowChanges::Updated([0])));
        assert_eq!(cache.rows()[0].cells[0], " ");
    }
}
