use std::sync::Arc;

use config41::ColorPalette;
use terminal41::HoveredUrlRow;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::selection::CapturedSelection;
use view41::ViewId;

use crate::frame_state::captured_selection_changed;
use crate::paint::row_paintable_cols;

#[derive(Clone, Copy)]
struct LastSnapshot {
    view: ViewId,
    source: (u64, u64),
    reset_generation: u64,
    viewport_cols: u32,
}

#[derive(Default)]
pub struct SnapshotRows {
    rows: Vec<Arc<RowSnapshot>>,
    // Compare new snapshots with the source, before captured highlights.
    sources: Vec<Option<Arc<RowSnapshot>>>,
    selection: Option<Arc<CapturedSelection>>,
    hovered_link: Vec<HoveredUrlRow>,
    last_snapshot: Option<LastSnapshot>,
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
        view: ViewId,
        snap: &TermSnapshot,
    ) -> RowChanges<'_> {
        self.update_with_selection(view, snap, None)
    }

    pub fn selection_changed(
        &self,
        selection: Option<&Arc<CapturedSelection>>,
    ) -> bool {
        captured_selection_changed(self.selection.as_ref(), selection)
    }

    pub fn hovered_link_changed(
        &self,
        hovered_link: Option<&[HoveredUrlRow]>,
    ) -> bool {
        self.hovered_link.as_slice() != hovered_link.unwrap_or(&[])
    }

    /// Project captured highlights only when the capture or source row changes.
    pub fn update_with_selection(
        &mut self,
        view: ViewId,
        snap: &TermSnapshot,
        selection: Option<&Arc<CapturedSelection>>,
    ) -> RowChanges<'_> {
        self.update_with_overlays(view, snap, selection, None)
    }

    /// Project captured selection highlights and hovered plain-text URL
    /// underlines onto cached rows, reporting only the rows whose painted
    /// output changed.
    pub fn update_with_overlays(
        &mut self,
        view: ViewId,
        snap: &TermSnapshot,
        selection: Option<&Arc<CapturedSelection>>,
        hovered_link: Option<&[HoveredUrlRow]>,
    ) -> RowChanges<'_> {
        let count = snap
            .rows
            .last()
            .map_or(0, |row| row.screen_row as usize + 1);
        let source = snap.visuals.source_id();
        let reset = self.rows.len() != count
            || self.last_snapshot.is_none_or(|last| {
                last.view != view
                    || last.source != source
                    || last.viewport_cols != snap.viewport_cols
                    || last.reset_generation != snap.reset_generation
            });
        self.last_snapshot = Some(LastSnapshot {
            view,
            source,
            reset_generation: snap.reset_generation,
            viewport_cols: snap.viewport_cols,
        });
        self.changed.clear();
        let selection_changed = self.selection_changed(selection);
        self.selection = selection.cloned();
        let selection = selection.map(Arc::as_ref);
        let hovered_slice = hovered_link.unwrap_or(&[]);
        let hovered_changed = self.hovered_link.as_slice() != hovered_slice;
        if hovered_changed {
            self.hovered_link.clear();
            self.hovered_link.extend_from_slice(hovered_slice);
        }

        let mut incoming = snap.rows.iter().peekable();
        if reset {
            self.rows.clear();
            self.sources.clear();
            for index in 0..count {
                let row = incoming.next_if(|row| row.screen_row as usize == index);
                self.sources.push(row.cloned());
                self.rows.push(match row {
                    Some(row) => {
                        let mask = selection.and_then(|selection| selection.highlight_mask(row));
                        let links = hovered_link_mask(row, hovered_slice);
                        highlighted_row(row, mask, links)
                    }
                    None => blank_row(index as u32, snap.viewport_cols, &snap.palette).into(),
                });
            }
            return RowChanges::Reset;
        }

        for (index, (cached, source)) in self.rows.iter_mut().zip(&mut self.sources).enumerate() {
            if let Some(row) = incoming.next_if(|row| row.screen_row as usize == index) {
                if update_row(
                    row,
                    cached,
                    source,
                    selection,
                    selection_changed,
                    hovered_slice,
                    hovered_changed,
                ) {
                    self.changed.push(index);
                }
            } else if source.is_some()
                || (snap.viewport_cols != 0
                    && (cached.fg[0] != snap.palette.fg || cached.bg[0] != snap.palette.bg))
            {
                *cached = blank_row(index as u32, snap.viewport_cols, &snap.palette).into();
                *source = None;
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
            (self.sources.len()..=index)
                .map(|index| blank_row(index as u32, snap.viewport_cols, &snap.palette).into()),
        );
        self.sources.resize(self.rows.len(), None);
        update_row(
            row,
            &mut self.rows[index],
            &mut self.sources[index],
            self.selection.as_deref(),
            false,
            &[],
            false,
        )
        .then_some(index)
    }
}

fn update_row(
    incoming: &Arc<RowSnapshot>,
    cached: &mut Arc<RowSnapshot>,
    source: &mut Option<Arc<RowSnapshot>>,
    selection: Option<&CapturedSelection>,
    selection_changed: bool,
    hovered_link: &[HoveredUrlRow],
    hovered_changed: bool,
) -> bool {
    let compare_contents = selection.is_some() || selection_changed;
    let same_source = source
        .as_ref()
        .is_some_and(|old| same_source_row(old, incoming, compare_contents));
    if same_source && !selection_changed && !hovered_changed {
        return false;
    }
    let mask = selection.and_then(|selection| selection.highlight_mask(incoming));
    let links = hovered_link_mask(incoming, hovered_link);
    if same_source
        && cached.selected == mask.as_deref().unwrap_or(&incoming.selected)
        && cached.has_link == links.as_deref().unwrap_or(&incoming.has_link)
    {
        return false;
    }
    *source = Some(incoming.clone());
    *cached = highlighted_row(incoming, mask, links);
    true
}

fn hovered_link_mask(
    row: &RowSnapshot,
    hovered_link: &[HoveredUrlRow],
) -> Option<Vec<bool>> {
    let mut mask: Option<Vec<bool>> = None;
    for span in hovered_link {
        if span.screen_row != row.screen_row {
            continue;
        }
        let start = (span.start_col as usize).min(row.has_link.len());
        let end = (span.end_col as usize).min(row.has_link.len());
        if start >= end || row.has_link[start..end].iter().all(|&linked| linked) {
            continue;
        }
        let links = mask.get_or_insert_with(|| row.has_link.clone());
        links[start..end].fill(true);
    }
    mask
}

fn same_source_row(
    old: &Arc<RowSnapshot>,
    incoming: &Arc<RowSnapshot>,
    compare_contents: bool,
) -> bool {
    if Arc::ptr_eq(old, incoming) {
        return true;
    }
    if incoming.sticky_prompt || compare_contents {
        return old == incoming;
    }
    old.generation == incoming.generation
        && !old.sticky_prompt
        && old.selected == incoming.selected
        && row_paintable_cols(old) == row_paintable_cols(incoming)
}

fn highlighted_row(
    row: &Arc<RowSnapshot>,
    mask: Option<Vec<bool>>,
    links: Option<Vec<bool>>,
) -> Arc<RowSnapshot> {
    let replace_selected = mask.as_ref().is_some_and(|mask| row.selected != *mask);
    let replace_links = links.is_some();
    if replace_selected || replace_links {
        let mut highlighted = row.as_ref().clone();
        if replace_selected && let Some(mask) = mask {
            highlighted.selected = mask;
        }
        if let Some(links) = links {
            highlighted.has_link = links;
        }
        return highlighted.into();
    }
    row.clone()
}

pub fn blank_row(
    screen_row: u32,
    cols: u32,
    palette: &ColorPalette,
) -> RowSnapshot {
    RowSnapshot::blank(screen_row, 0, cols as usize, palette.fg, palette.bg)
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
        let tab = ViewId(1);
        let mut cache = SnapshotRows::default();
        cache.update(tab, &snap);
        assert_eq!(cache.rows().len(), 2);

        snap.rows.push(blank_row(5, 80, &snap.palette).into());
        snap.status_line_row = Some(5);
        assert!(matches!(cache.update(tab, &snap), RowChanges::Reset));
        let blank = cache.rows()[2].clone();
        assert!(matches!(cache.update(tab, &snap), RowChanges::Updated([])));
        assert!(Arc::ptr_eq(&cache.rows()[2], &blank));

        std::sync::Arc::make_mut(&mut snap.palette).bg = Srgb::new(2, 3, 4);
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
        cache.update(ViewId(1), &snap);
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

        let tab = ViewId(1);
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

    #[test]
    fn captured_selection_reuses_untouched_rows_and_updates_changed_content() {
        use terminal41::selection::SelectionExtend;
        use terminal41::selection::SelectionMode;
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new(8, 3, 0, 16, 8);
        term.process(b"first\r\nsecond\r\nthird");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let original = output.read().clone();
        let start = CapturedSelection::start(original.clone(), 1, 0, SelectionMode::Char).unwrap();
        let selection = Arc::new(
            start
                .extend(original.clone(), 1, 2, SelectionExtend::Drag)
                .unwrap(),
        );
        let tab = ViewId(1);
        let mut cache = SnapshotRows::default();
        cache.update(tab, &original);

        assert!(matches!(
            cache.update_with_selection(tab, &original, Some(&selection)),
            RowChanges::Updated([1])
        ));
        let highlighted = cache.rows()[1].clone();
        assert_eq!(&highlighted.selected[..4], &[true, true, true, false]);

        term.process(b"!");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        let next = output.read().clone();
        assert!(selection.matches_scene(&next));
        assert!(matches!(
            cache.update_with_selection(tab, &next, Some(&selection)),
            RowChanges::Updated([2])
        ));
        assert!(Arc::ptr_eq(&cache.rows()[1], &highlighted));
        assert_eq!(cache.rows()[2].cells[5], "!");
        let replacement = Arc::new(start.extend(original, 1, 2, SelectionExtend::Drag).unwrap());
        assert!(matches!(
            cache.update_with_selection(tab, &next, Some(&replacement)),
            RowChanges::Updated([])
        ));
        assert!(Arc::ptr_eq(&cache.rows()[1], &highlighted));

        // Like a host projection, a changed row may retain its publication
        // generation. Reapply the mask to the replacement source row.
        let mut edited = next.as_ref().clone();
        Arc::make_mut(&mut edited.rows[1]).cells[0] = "S".into();
        assert!(matches!(
            cache.update_with_selection(tab, &edited, Some(&replacement)),
            RowChanges::Updated([1])
        ));
        assert_eq!(cache.rows()[1].cells[0], "S");
        assert_eq!(&cache.rows()[1].selected[..4], &[true, true, true, false]);
        assert!(matches!(
            cache.update_with_selection(tab, &edited, Some(&replacement)),
            RowChanges::Updated([])
        ));

        assert!(matches!(
            cache.update(tab, &edited),
            RowChanges::Updated([1])
        ));
        assert!(Arc::ptr_eq(&cache.rows()[1], &edited.rows[1]));
    }

    #[test]
    fn shape_change_during_synchronized_update_still_resets_row_cache_on_live_snapshot() {
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new(8, 2, 10, 16, 8);
        term.process(b"main0\r\nmain1");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let first = output.read().clone();
        let tab = ViewId(1);
        let mut cache = SnapshotRows::default();
        assert!(matches!(
            cache.update_with_selection(tab, &first, None),
            RowChanges::Reset
        ));

        // Change SnapshotShape (main -> alternate screen with identical size)
        // while a synchronized update is active and publish an intermediate
        // snapshot that the renderer skips while presenting synchronized_scene.
        term.process(b"\x1b[?2026h\x1b[?1049h\x1b[Halt0\r\nalt1");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        let partial = output.read().clone();
        assert!(partial.synchronized_update_active);
        assert!(partial.reset_generation > first.reset_generation);

        // End the synchronized update and publish the final live snapshot.
        term.process(b"\x1b[?2026l");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        let final_live = output.read().clone();
        assert!(!final_live.synchronized_update_active);
        assert_eq!(final_live.reset_generation, partial.reset_generation);
        assert_eq!(final_live.rows.len(), first.rows.len());

        // Consuming only the final live snapshot must still return Reset.
        assert!(matches!(
            cache.update_with_selection(tab, &final_live, None),
            RowChanges::Reset
        ));
        assert_eq!(cache.rows()[0].cells.concat().trim_end(), "alt0");
        // Re-applying the same snapshot is idempotent.
        assert!(matches!(
            cache.update_with_selection(tab, &final_live, None),
            RowChanges::Updated([])
        ));
    }

    #[test]
    fn dropped_intermediate_snapshot_after_shape_change_still_resets_row_cache() {
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new(8, 2, 10, 16, 8);
        term.process(b"main0\r\nmain1");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let first = output.read().clone();
        let tab = ViewId(1);
        let mut cache = SnapshotRows::default();
        assert!(matches!(
            cache.update_with_selection(tab, &first, None),
            RowChanges::Reset
        ));

        // Trigger a SnapshotShape change and publish two snapshots
        // back-to-back into the triple buffer before the consumer reads,
        // overwriting the first snapshot.
        term.process(b"\x1b[?1049h\x1b[Halt0\r\nalt1");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        term.process(b"!");
        terminal41::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        let latest = output.read().clone();
        assert!(latest.reset_generation > first.reset_generation);
        assert_eq!(latest.rows.len(), first.rows.len());

        // Feeding only the second snapshot must still trigger
        // RowChanges::Reset.
        assert!(matches!(
            cache.update_with_selection(tab, &latest, None),
            RowChanges::Reset
        ));
        assert_eq!(cache.rows()[1].cells.concat().trim_end(), "alt1!");
    }

    #[test]
    fn hovered_link_overlay_updates_only_affected_rows() {
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new(30, 3, 10, 16, 8);
        term.process(b"\x1b[?1049hrow0\r\nvisit https://example.com\r\nrow2");
        let snap = terminal41::snapshot_terminal(&mut term.inner);
        let tab = ViewId(1);
        let mut cache = SnapshotRows::default();
        assert!(matches!(
            cache.update_with_overlays(tab, &snap, None, None),
            RowChanges::Reset
        ));
        assert!(cache.rows()[1].has_link.iter().all(|&linked| !linked));

        let hovered = [HoveredUrlRow {
            screen_row: 1,
            start_col: 6,
            end_col: 25,
        }];
        assert!(matches!(
            cache.update_with_overlays(tab, &snap, None, Some(&hovered)),
            RowChanges::Updated([1])
        ));
        assert!(!cache.rows()[1].has_link[5]);
        assert!(cache.rows()[1].has_link[6..25].iter().all(|&linked| linked));
        assert!(!cache.rows()[1].has_link[25]);

        // Re-applying the same hovered link is a no-op.
        assert!(matches!(
            cache.update_with_overlays(tab, &snap, None, Some(&hovered)),
            RowChanges::Updated([])
        ));

        // Clearing the hovered link restores only row 1.
        assert!(matches!(
            cache.update_with_overlays(tab, &snap, None, None),
            RowChanges::Updated([1])
        ));
        assert!(cache.rows()[1].has_link.iter().all(|&linked| !linked));
    }
}
