//! Per-attached-view presentation state independent of canonical [`PaneCore`]
//! VTE state.

use std::ops::Range;
use std::sync::Arc;

use utils41::Instant;

use crate::PaneCore;
use crate::TermSnapshot;
use crate::ViewId;
use crate::pane::EditedRegionRef;
use crate::pane::SearchInvalidation;
use crate::pane::SnapshotInvalidation;
use crate::prompt;
use crate::screen;
use crate::screen::MIN_MAIN_ROWS;
use crate::screen::grid::RowDamage;
use crate::selection;
use crate::selection::Selection;
use crate::selection::search::SearchState;
use crate::snapshot::SnapshotState;
use crate::snapshot::SynchronizedScene;
use crate::view::ScrollTarget;
use crate::view::SearchAction;

/// How a [`ClientView`] tracks its recorded client window grid dimensions.
///
/// Rendering (`TermSnapshot`), scrollback offsets, search, selection, and
/// `host_mouse_row_at_viewport_row` always operate in the canonical pane
/// viewport (`PaneCore::viewport`) so frame updates carry canonical PTY
/// dimensions and mismatched frontends pad, clip, or scale on the client side.
/// `ClientGridSizing` records each view's client window grid size for
/// leader-promotion and resize negotiation, while keeping [`crate::Terminal`]'s
/// embedded view synchronized with protocol-driven resizes (`CSI 48 t`,
/// `DECCOLM`, status-line changes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientGridSizing {
    FollowPane { cols: u32, rows: u32 },
    Independent { cols: u32, rows: u32 },
}

impl ClientGridSizing {
    fn size(self) -> (u32, u32) {
        match self {
            Self::FollowPane { cols, rows } | Self::Independent { cols, rows } => (cols, rows),
        }
    }
}

/// Per-attached-view state for one frontend viewport attached to a
/// [`PaneCore`].
///
/// Each `ClientView` owns its own scrollback offset, recorded client window
/// grid dimensions, active text selection, incremental search state,
/// sticky-prompt cache, pre-synchronized-update frozen scene, and
/// row-generation diff baseline. Snapshots, scrolling, search, selection, and
/// mouse row mapping always project against the canonical [`PaneCore`]
/// viewport; `client_grid_size` stores each view's window grid dimensions for
/// leader sizing/promotion without cropping or re-laying out canonical frames.
/// Views are owned and updated directly by a [`crate::Terminal`] (single view)
/// or [`crate::PaneSession`] (multiple independent views), so every view stays
/// synchronized with canonical pane mutations by construction.
#[derive(Debug)]
pub struct ClientView {
    /// Unique identity of this view for snapshot ownership checks.
    view_id: ViewId,
    /// Identity of the [`PaneCore`] this view belongs to.
    pane_id: u64,
    /// Primary-screen scrollback offset (`0` = live bottom).
    pub(crate) viewport_offset: u32,
    /// Primary-screen reading position captured on entering the alternate
    /// screen so leaving the alternate screen (including mode 47) restores
    /// the scrolled-back position if primary scrollback changed.
    pub(crate) saved_primary_reading: Option<screen::ReadingPosition>,
    /// Recorded client window grid dimensions `(cols, rows)` for this view,
    /// which may differ from the pane's canonical PTY dimensions for
    /// non-leader views.
    client_grid_size: ClientGridSizing,
    /// Active text selection, if any. Positions use document row IDs so
    /// scrollback selections survive live output.
    pub(crate) selection: Option<Selection>,
    selection_revision: u64,
    pub(crate) selected_text_baseline: selection::SelectionTextBaseline,
    /// Original cell text for a selection created by closing search.
    pub(crate) search_selection_cells: Option<selection::search::SearchSelectionCells>,
    pub(crate) search: SearchState,
    /// Row-level snapshot invalidation state and sticky-prompt cache.
    pub(crate) snapshot: SnapshotState,
    /// Frozen pre-update scene captured for one `DECSET 2026` epoch.
    pub(crate) synchronized_scene: Option<(u64, Arc<SynchronizedScene>)>,
}

impl ClientView {
    fn new_with_sizing(
        pane: &PaneCore,
        client_grid_size: ClientGridSizing,
    ) -> Self {
        let view_id = ViewId::next();
        let mut snapshot = SnapshotState::default();
        let synchronized_scene = pane
            .modes
            .synchronized_update_since
            .and(pane.synchronized_scene.as_ref())
            .map(|scene| {
                // Start this view's generation counter above every generation
                // already present in the bound fallback scene so live rows
                // (including status rows copied onto the suspended snapshot)
                // can never collide with cached fallback row generations.
                snapshot.advance_generation_past(SnapshotState::max_scene_generation(scene));
                (
                    pane.synchronized_update_epoch,
                    crate::snapshot::bind_synchronized_scene_to_view(
                        scene,
                        view_id.raw(),
                        snapshot.resized_flag(),
                    ),
                )
            });
        Self {
            view_id,
            pane_id: pane.pane_id,
            viewport_offset: 0,
            saved_primary_reading: None,
            client_grid_size,
            selection: None,
            selection_revision: 0,
            selected_text_baseline: Default::default(),
            search_selection_cells: None,
            search: SearchState::new(),
            snapshot,
            synchronized_scene,
        }
    }

    pub(crate) fn new_for_pane(
        pane: &PaneCore,
        cols: u32,
        rows: u32,
    ) -> Self {
        Self::new_with_sizing(
            pane,
            ClientGridSizing::Independent {
                cols: cols.max(1),
                rows: rows.max(MIN_MAIN_ROWS),
            },
        )
    }

    pub(crate) fn new_embedded(pane: &PaneCore) -> Self {
        let cols = pane.viewport.cols.max(1);
        let rows = screen::total_rows(&pane.active, &pane.viewport).max(MIN_MAIN_ROWS);
        Self::new_with_sizing(pane, ClientGridSizing::FollowPane { cols, rows })
    }

    pub(crate) fn new_ephemeral(pane: &PaneCore) -> Self {
        let mut view = Self::new_embedded(pane);
        view.synchronized_scene = None;
        view
    }

    pub(crate) fn detach_from_pane_grid_size(&mut self) {
        let (cols, rows) = self.client_grid_size.size();
        self.client_grid_size = ClientGridSizing::Independent { cols, rows };
    }

    /// Unique identity of this attached view.
    pub fn id(&self) -> ViewId {
        self.view_id
    }

    pub(crate) fn view_id_raw(&self) -> u64 {
        self.view_id.raw()
    }

    pub(crate) fn belongs_to_pane(
        &self,
        pane: &PaneCore,
    ) -> bool {
        self.pane_id == pane.pane_id
    }

    /// Recorded client window grid dimensions `(cols, rows)` for this view.
    ///
    /// Snapshots, scrollback limits, and `host_mouse_row_at_viewport_row`
    /// always use the canonical pane viewport so non-leader frontends can
    /// pad, clip, or scale canonical frames cleanly.
    pub fn client_grid_size(&self) -> (u32, u32) {
        self.client_grid_size.size()
    }

    pub(crate) fn set_client_grid_size(
        &mut self,
        cols: u32,
        rows: u32,
    ) {
        self.client_grid_size = ClientGridSizing::Independent {
            cols: cols.max(1),
            rows: rows.max(MIN_MAIN_ROWS),
        };
    }

    /// Current effective scrollback offset (`0` = live bottom). Alternate
    /// screens and active VT420 page memory always view offset `0`.
    pub fn viewport_offset(
        &self,
        pane: &PaneCore,
    ) -> u32 {
        if self.pane_id != pane.pane_id
            || self.viewport_offset == 0
            || pane.active.is_alternate
            || screen::page_memory_active(&pane.active)
        {
            return 0;
        }
        self.viewport_offset
    }

    pub fn selection(&self) -> Option<&Selection> {
        self.selection.as_ref()
    }

    /// Whether a non-empty selection is active in this view.
    pub fn has_selection(&self) -> bool {
        self.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    /// Read the current search state.
    pub fn search(&self) -> &SearchState {
        &self.search
    }

    /// Whether live image and sticky-prompt geometry still belongs to this
    /// view's snapshot.
    pub fn matches_render_snapshot(
        &self,
        pane: &PaneCore,
        snapshot: &TermSnapshot,
    ) -> bool {
        // Mutations mark rows dirty before the producer publishes their next
        // snapshot. Checking the live generation also covers that interval.
        snapshot
            .visuals
            .matches_owner(pane.pane_id, self.view_id.raw())
            && self.snapshot.generation() == snapshot.generation
            && self.snapshot.reset_generation() == snapshot.reset_generation
            && pane.viewport.cols == snapshot.viewport_cols
            && pane.viewport.rows == snapshot.viewport_rows
            && self.viewport_offset(pane) == snapshot.viewport_offset
            && pane.active.is_alternate == snapshot.on_alt_screen
    }

    pub(crate) fn invalidate_snapshot_rows(&mut self) {
        self.snapshot.mark_all();
    }

    pub(crate) fn on_scrollback_reset(&mut self) {
        self.viewport_offset = 0;
        self.saved_primary_reading = None;
        self.snapshot.mark_all();
    }

    pub(crate) fn clamp_viewport_offset(
        &mut self,
        pane: &PaneCore,
    ) {
        if self.viewport_offset == 0 {
            return;
        }
        let (primary, vp) = pane.primary_screen_and_viewport();
        if pane.active.is_alternate
            && let Some(saved) = self.saved_primary_reading
        {
            screen::restore_reading_position(primary, &vp, &mut self.viewport_offset, Some(saved));
            self.saved_primary_reading = (self.viewport_offset != 0)
                .then(|| screen::reading_position(primary, &vp, self.viewport_offset))
                .flatten();
            return;
        }
        let max = screen::rendered_scrollback_len(primary, &vp);
        let clamped = self.viewport_offset.min(max);
        if clamped != self.viewport_offset {
            self.viewport_offset = clamped;
            if pane.active.is_alternate {
                self.saved_primary_reading = (clamped != 0)
                    .then(|| screen::reading_position(primary, &vp, clamped))
                    .flatten();
            } else {
                self.snapshot.mark_all();
            }
        }
    }

    pub(crate) fn on_screen_switched(
        &mut self,
        pane: &PaneCore,
        entered_alt: bool,
        pre_action_reading: Option<screen::ReadingPosition>,
    ) {
        if entered_alt {
            self.saved_primary_reading = pre_action_reading.or_else(|| {
                let (primary, vp) = pane.primary_screen_and_viewport();
                (self.viewport_offset != 0)
                    .then(|| screen::reading_position(primary, &vp, self.viewport_offset))
                    .flatten()
            });
        } else if let Some(saved) = self.saved_primary_reading.take()
            && screen::restore_reading_position(
                &pane.active,
                &pane.viewport,
                &mut self.viewport_offset,
                Some(saved),
            )
        {
            self.snapshot.mark_all();
        }
        self.clear_selection_internal();
        self.search.invalidate();
        self.snapshot.mark_all();
    }

    pub(crate) fn on_presentation_changed(&mut self) {
        self.search.invalidate();
        self.snapshot.mark_all();
    }

    pub(crate) fn set_selection_for_pane(
        &mut self,
        pane: &PaneCore,
        selection: Option<Selection>,
    ) {
        self.selection = selection;
        self.search_selection_cells = None;
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.selected_text_baseline = selection::SelectionTextBaseline::capture(
            self.selection.as_ref(),
            &pane.active,
            &pane.viewport,
        );
        self.snapshot.mark_all();
    }

    pub(crate) fn clear_selection_internal(&mut self) -> bool {
        let cleared = self.selection.take().is_some();
        if cleared {
            self.clear_selection_after_take();
        }
        cleared
    }

    fn clear_selection_after_take(&mut self) {
        self.search_selection_cells = None;
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.selected_text_baseline = Default::default();
        self.snapshot.mark_all();
    }

    pub(crate) fn watch_selected_rows(
        &self,
        pane: &mut PaneCore,
    ) {
        let offset = screen::active_document_offset(&pane.active);
        let edits = &mut pane.active.grid.edits;
        edits.document_offset = offset;
        edits.cell_watch = self
            .selection
            .as_ref()
            .filter(|selection| !selection.is_empty())
            .map(|selection| {
                let (start, end) = selection.ordered();
                let columns = match selection.mode {
                    selection::SelectionMode::Line => screen::grid::CellWatchColumns::Linear {
                        first_col: 0,
                        last_col: usize::MAX,
                    },
                    selection::SelectionMode::Block => {
                        let (left, right) = selection.column_bounds();
                        screen::grid::CellWatchColumns::Rectangular {
                            left_col: left as usize,
                            right_col: right as usize,
                        }
                    }
                    selection::SelectionMode::Char
                    | selection::SelectionMode::Exact
                    | selection::SelectionMode::Word => screen::grid::CellWatchColumns::Linear {
                        first_col: start.col as usize,
                        last_col: end.col as usize,
                    },
                };
                screen::grid::CellWatch {
                    rows: start.row..=end.row,
                    columns,
                }
            });
    }

    /// Single-view fast path: check `damaged_rows` recorded by `cell_watch`.
    /// Returns whether the selection was cleared.
    pub(crate) fn invalidate_damaged_selection(
        &mut self,
        pane: &PaneCore,
        damaged: &[RowDamage],
    ) -> bool {
        if damaged.is_empty() || self.selection.is_none() {
            return false;
        }
        let mut text = String::new();
        let mut cell_scratch = Vec::new();
        let changed = self.selection.as_ref().is_some_and(|selection| {
            damaged.iter().any(|damage| {
                !self.selected_text_baseline.matches_row(
                    selection,
                    &pane.active,
                    damage.row,
                    &mut text,
                ) || self.search_selection_cells.as_ref().is_some_and(|cells| {
                    !cells.matches_row(
                        selection,
                        &pane.active,
                        pane.viewport.cols,
                        damage.row,
                        &mut cell_scratch,
                    )
                })
            })
        });
        if changed {
            self.clear_selection_internal();
        }
        changed
    }

    /// Check whether any in-place scrolled rows intersect this view's
    /// selection and clear it if so. Returns whether the selection was cleared.
    pub(crate) fn invalidate_scrolled_selection(
        &mut self,
        pane: &PaneCore,
        scrolled_rows: &[Range<usize>],
    ) -> bool {
        if scrolled_rows.is_empty() || self.selection.is_none() {
            return false;
        }
        let offset = screen::active_document_offset(&pane.active);
        let intersects = self.selection.as_ref().is_some_and(|selection| {
            let (start, end) = selection.ordered();
            scrolled_rows.iter().any(|rows| {
                let first = offset + rows.start as u64;
                let end_exclusive = offset + rows.end as u64;
                (first <= end.row && start.row < end_exclusive)
                    || (first..end_exclusive).contains(&selection.origin.row)
            })
        });
        if intersects {
            self.clear_selection_internal();
        }
        intersects
    }

    /// Multi-view path: validate selection against an action's mutated region,
    /// wrap-changed rows, and sized-text changes.
    ///
    /// Combining-character edits on a wrapped predecessor row already record
    /// exact cell spans in `edited` via `track_cell_damage`, so predecessor
    /// row tracking is reserved for search and snapshot invalidation.
    pub(crate) fn invalidate_mutated_selection(
        &mut self,
        pane: &PaneCore,
        edited: Option<EditedRegionRef<'_>>,
        wrap_rows: Option<&Range<u64>>,
        sized_text_changed: bool,
        bounds_may_have_shrunk: bool,
    ) -> bool {
        let Some(selection) = self.selection.as_ref() else {
            return false;
        };
        if bounds_may_have_shrunk && self.selection_endpoints_invalid(pane) {
            return self.clear_selection_internal();
        }
        // An empty selection represents a pending click awaiting drag. Its
        // baseline is intentionally uncaptured, so skip text-damage checks
        // while keeping endpoint and scroll invalidation above.
        if selection.is_empty() {
            return false;
        }
        if uncaptured_baseline_hit_for(&self.selected_text_baseline, selection, edited, wrap_rows)
            || self.search_selection_cells.as_ref().is_some_and(|cells| {
                uncaptured_search_cells_hit(cells, selection, edited, wrap_rows)
            })
            || unbaselined_selection_hit_for(
                &self.selected_text_baseline,
                selection,
                edited,
                wrap_rows,
            )
        {
            return self.clear_selection_internal();
        }
        if sized_text_changed && edited.is_none() && wrap_rows.is_none() {
            return self.validate_selection_against_pane(pane);
        }
        self.validate_touched_selection_rows(pane, edited, wrap_rows)
    }

    fn selection_row_changed(
        &self,
        selection: &Selection,
        pane: &PaneCore,
        row: u64,
        text: &mut String,
        cell_scratch: &mut Vec<u8>,
    ) -> bool {
        !self
            .selected_text_baseline
            .matches_row(selection, &pane.active, row, text)
            || self.search_selection_cells.as_ref().is_some_and(|cells| {
                cells.contains_row(row)
                    && !cells.matches_row(
                        selection,
                        &pane.active,
                        pane.viewport.cols,
                        row,
                        cell_scratch,
                    )
            })
    }

    fn validate_touched_selection_rows(
        &mut self,
        pane: &PaneCore,
        edited: Option<EditedRegionRef<'_>>,
        wrap_rows: Option<&Range<u64>>,
    ) -> bool {
        enum CheckedRows {
            None,
            One(u64),
            Many(std::collections::HashSet<u64>),
        }

        impl CheckedRows {
            #[inline]
            fn insert(
                &mut self,
                row: u64,
            ) -> bool {
                match self {
                    Self::None => {
                        *self = Self::One(row);
                        true
                    }
                    Self::One(first) if *first == row => false,
                    Self::One(first) => {
                        let mut set = std::collections::HashSet::with_capacity(4);
                        set.insert(*first);
                        set.insert(row);
                        *self = Self::Many(set);
                        true
                    }
                    Self::Many(set) => set.insert(row),
                }
            }
        }

        let Some(selection) = self.selection.as_ref() else {
            return false;
        };
        let (start, end) = selection.ordered();
        let mut text = String::new();
        let mut cell_scratch = Vec::new();
        let mut checked = CheckedRows::None;
        let mut changed = false;

        if let Some(edited) = edited {
            let doc_origin = edited.doc_origin;
            for span in &edited.region.cell_spans {
                let lo = (doc_origin + span.rows.start as u64).max(start.row);
                let hi = (doc_origin + span.rows.end as u64).min(end.row.saturating_add(1));
                for row in lo..hi {
                    if selection_intersects_cell_range_for(selection, row, &span.cols, span.scale)
                        && checked.insert(row)
                        && self.selection_row_changed(
                            selection,
                            pane,
                            row,
                            &mut text,
                            &mut cell_scratch,
                        )
                    {
                        changed = true;
                        break;
                    }
                }
                if changed {
                    break;
                }
            }
            if !changed {
                for span in &edited.region.wrap_padding_spans {
                    let lo = (doc_origin + span.rows.start as u64).max(start.row);
                    // Wrap-padding edits only affect selections that continue
                    // past this row onto a subsequent row.
                    let hi = (doc_origin + span.rows.end as u64).min(end.row);
                    for row in lo..hi {
                        if selection_intersects_cell_range_for(
                            selection, row, &span.cols, span.scale,
                        ) && checked.insert(row)
                            && self.selection_row_changed(
                                selection,
                                pane,
                                row,
                                &mut text,
                                &mut cell_scratch,
                            )
                        {
                            changed = true;
                            break;
                        }
                    }
                    if changed {
                        break;
                    }
                }
            }
            if !changed {
                for range in &edited.region.full_rows {
                    let lo = (doc_origin + range.start as u64).max(start.row);
                    let hi = (doc_origin + range.end as u64).min(end.row.saturating_add(1));
                    for row in lo..hi {
                        if checked.insert(row)
                            && self.selection_row_changed(
                                selection,
                                pane,
                                row,
                                &mut text,
                                &mut cell_scratch,
                            )
                        {
                            changed = true;
                            break;
                        }
                    }
                    if changed {
                        break;
                    }
                }
            }
        }
        if !changed && let Some(range) = wrap_rows {
            let lo = range.start.max(start.row);
            let hi = range.end.min(end.row.saturating_add(1));
            for row in lo..hi {
                if checked.insert(row)
                    && self.selection_row_changed(
                        selection,
                        pane,
                        row,
                        &mut text,
                        &mut cell_scratch,
                    )
                {
                    changed = true;
                    break;
                }
            }
        }
        if changed {
            self.clear_selection_internal();
        }
        changed
    }

    pub(crate) fn validate_retained_selection(
        &mut self,
        pane: &PaneCore,
        scrolled_rows: &[Range<usize>],
        damaged_rows: &[RowDamage],
    ) {
        if self.invalidate_scrolled_selection(pane, scrolled_rows) {
            return;
        }
        if self.invalidate_damaged_selection(pane, damaged_rows) {
            return;
        }
        if self.selection_endpoints_invalid(pane) {
            self.clear_selection_internal();
        }
    }

    fn selection_endpoints_invalid(
        &self,
        pane: &PaneCore,
    ) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            let layout = screen::RenderedLayout::compute(
                &pane.active,
                &pane.viewport,
                pane.viewport.rows,
                self.viewport_offset(pane),
            );
            // Images can extend the rendered layout past the stored text rows.
            [selection.anchor, selection.head, selection.origin]
                .into_iter()
                .any(|point| {
                    layout.document_row_to_local(point.row).is_none()
                        || selection::rendered_row_ref(&pane.active, point.row).is_none()
                })
        })
    }

    fn validate_selection_against_pane(
        &mut self,
        pane: &PaneCore,
    ) -> bool {
        if self.selection.is_none() {
            return false;
        }
        if self.selection_endpoints_invalid(pane) {
            return self.clear_selection_internal();
        }
        let mut text = String::new();
        let mut cell_scratch = Vec::new();
        let changed = self.selection.as_ref().is_some_and(|selection| {
            self.selected_text_baseline.row_ids().any(|row| {
                !self
                    .selected_text_baseline
                    .matches_row(selection, &pane.active, row, &mut text)
                    || self.search_selection_cells.as_ref().is_some_and(|cells| {
                        cells.contains_row(row)
                            && !cells.matches_row(
                                selection,
                                &pane.active,
                                pane.viewport.cols,
                                row,
                                &mut cell_scratch,
                            )
                    })
            })
        });
        if changed {
            self.clear_selection_internal();
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_geometry_changed(
        &mut self,
        pane: &PaneCore,
        cols_changed: bool,
        scrolled_rows: &[Range<usize>],
        erased_sized_cells: &[(u64, Range<usize>)],
        damaged_rows: &[RowDamage],
        pending_edited: Option<EditedRegionRef<'_>>,
        pending_wrap_rows: Option<&Range<u64>>,
        pending_sized_text_changed: bool,
    ) {
        self.snapshot.invalidate_grid();
        if matches!(self.client_grid_size, ClientGridSizing::FollowPane { .. }) {
            self.client_grid_size = ClientGridSizing::FollowPane {
                cols: pane.viewport.cols.max(1),
                rows: screen::total_rows(&pane.active, &pane.viewport).max(MIN_MAIN_ROWS),
            };
        }
        if cols_changed {
            self.clear_selection_internal();
        } else {
            let unbaselined_erased_hit = self
                .selection
                .as_ref()
                .filter(|selection| !selection.is_empty())
                .is_some_and(|selection| {
                    erased_sized_cells.iter().any(|(row, cols)| {
                        selection_intersects_cell_range_for(selection, *row, cols, 1)
                            && (!self.selected_text_baseline.contains_row(*row)
                                || self
                                    .selected_text_baseline
                                    .uncaptured_rows()
                                    .is_some_and(|range| range.contains(row))
                                || self
                                    .search_selection_cells
                                    .as_ref()
                                    .and_then(|cells| cells.uncaptured_rows())
                                    .is_some_and(|range| range.contains(row)))
                    })
                });
            if unbaselined_erased_hit {
                self.clear_selection_internal();
            } else {
                self.validate_retained_selection(pane, scrolled_rows, damaged_rows);
                self.invalidate_mutated_selection(
                    pane,
                    pending_edited,
                    pending_wrap_rows,
                    pending_sized_text_changed,
                    false,
                );
                self.validate_selection_against_pane(pane);
            }
            if let Some(selection) = self.selection.as_ref() {
                self.selected_text_baseline = selection::SelectionTextBaseline::capture(
                    Some(selection),
                    &pane.active,
                    &pane.viewport,
                );
                if self.search_selection_cells.is_some() {
                    self.search_selection_cells = selection::search::SearchSelectionCells::capture(
                        selection,
                        &pane.active,
                        &pane.viewport,
                    );
                }
            }
        }
        self.search.invalidate();
        self.snapshot.mark_all();
    }

    pub(crate) fn apply_snapshot_invalidation(
        &mut self,
        snapshot: SnapshotInvalidation,
        extra_row: Option<u64>,
    ) {
        if !self.snapshot.has_published_layout() {
            self.snapshot.mark_all();
            return;
        }
        match snapshot {
            SnapshotInvalidation::All => self.snapshot.mark_all(),
            SnapshotInvalidation::StatusLine => {
                if let Some(row) = self.snapshot.published_status_line_row() {
                    self.snapshot.mark_row(row);
                } else {
                    self.snapshot.mark_all();
                }
            }
            SnapshotInvalidation::DocumentRows { first, last } => {
                self.snapshot
                    .mark_sticky_prompt_if_document_row_touched(first, last);
                for doc_row in first..=last {
                    if let Some(screen_row) = self.snapshot.published_document_row(doc_row) {
                        self.snapshot.mark_row(screen_row);
                    }
                }
                if let Some(extra) = extra_row {
                    self.snapshot
                        .mark_sticky_prompt_if_document_row_touched(extra, extra);
                    if let Some(screen_row) = self.snapshot.published_document_row(extra) {
                        self.snapshot.mark_row(screen_row);
                    }
                }
            }
        }
    }

    pub(crate) fn apply_search_invalidation(
        &mut self,
        search: &SearchInvalidation,
        extra_row: Option<u64>,
        wrap_rows: Option<&Range<u64>>,
    ) {
        if matches!(search, SearchInvalidation::Full) {
            self.search.invalidate();
            return;
        }
        if !self.search.is_active() || self.search.query().is_empty() {
            return;
        }
        match search {
            SearchInvalidation::None => {}
            SearchInvalidation::Full => unreachable!(),
            SearchInvalidation::Rows(range) => self.search.invalidate_rows(range.clone()),
            SearchInvalidation::UnwrappedRows(range) => {
                self.search.invalidate_unwrapped_rows(range.clone())
            }
        }
        if let Some(row) = extra_row {
            self.search.invalidate_rows(row..row + 1);
        }
        if let Some(rows) = wrap_rows {
            self.search.invalidate_rows(rows.clone());
        }
    }

    pub(crate) fn apply_command_block_transition(
        &mut self,
        transition: screen::CommandBlockTransition,
        active_base: u64,
        popped: u64,
    ) -> bool {
        if self
            .selection
            .as_ref()
            .is_some_and(|current| current.ordered().1.row >= active_base)
            && matches!(transition, screen::CommandBlockTransition::Archived { .. })
        {
            self.selected_text_baseline.rebase_rows(active_base, popped);
            if let Some(cells) = &mut self.search_selection_cells {
                cells.rebase_rows(active_base, popped);
            }
        }
        let had_selection = self.selection.is_some();
        let changed = crate::osc::shell_integration::update_selection_after_prompt(
            &mut self.selection,
            transition,
            active_base,
            popped,
        );
        if had_selection && self.selection.is_none() {
            self.clear_selection_after_take();
        }
        changed
    }

    pub(crate) fn apply_clear_history(
        &mut self,
        completed_rows: u64,
        first_active_row: u64,
        first_visible: u64,
    ) -> bool {
        let Some(selection) = self.selection.as_mut() else {
            return false;
        };
        if selection.ordered().0.row.min(selection.origin.row) < first_active_row + first_visible {
            self.clear_selection_internal();
            return true;
        }
        if completed_rows != 0 {
            for point in [
                &mut selection.anchor,
                &mut selection.head,
                &mut selection.origin,
            ] {
                point.row -= completed_rows;
            }
            self.selected_text_baseline
                .rebase_rows(first_active_row, completed_rows);
            if let Some(cells) = &mut self.search_selection_cells {
                cells.rebase_rows(first_active_row, completed_rows);
            }
            return true;
        }
        false
    }

    pub(crate) fn scroll_viewport_up(
        &mut self,
        pane: &PaneCore,
        lines: u32,
    ) -> u32 {
        if pane.active.is_alternate() || screen::page_memory_active(&pane.active) {
            return 0;
        }
        let max = screen::rendered_scrollback_len(&pane.active, &pane.viewport);
        let delta = lines.min(max.saturating_sub(self.viewport_offset));
        self.viewport_offset += delta;
        if delta != 0 {
            self.invalidate_snapshot_rows();
        }
        delta
    }

    pub(crate) fn scroll_viewport_down(
        &mut self,
        pane: &PaneCore,
        lines: u32,
    ) -> u32 {
        if self.viewport_offset == 0
            || pane.active.is_alternate()
            || screen::page_memory_active(&pane.active)
        {
            return 0;
        }
        let delta = lines.min(self.viewport_offset);
        self.viewport_offset -= delta;
        if delta != 0 {
            self.invalidate_snapshot_rows();
        }
        delta
    }

    pub(crate) fn set_viewport_offset(
        &mut self,
        pane: &PaneCore,
        offset: u32,
    ) {
        if pane.active.is_alternate() || screen::page_memory_active(&pane.active) {
            return;
        }
        let max = screen::rendered_scrollback_len(&pane.active, &pane.viewport);
        let offset = offset.min(max);
        if self.viewport_offset != offset {
            self.viewport_offset = offset;
            self.invalidate_snapshot_rows();
        }
    }

    pub(crate) fn scroll_to(
        &mut self,
        pane: &PaneCore,
        target: ScrollTarget,
    ) {
        if pane.active.is_alternate() || screen::page_memory_active(&pane.active) {
            return;
        }
        let prompt_target = match target {
            ScrollTarget::PreviousMark | ScrollTarget::NextMark => None,
            ScrollTarget::PreviousPrompt | ScrollTarget::PreviousCommand => {
                Some(crate::navigation::PromptTarget::Previous)
            }
            ScrollTarget::NextPrompt => Some(crate::navigation::PromptTarget::Next),
            ScrollTarget::PreviousFailedCommand => {
                Some(crate::navigation::PromptTarget::PreviousFailed)
            }
            ScrollTarget::PreviousSuccessfulCommand => {
                Some(crate::navigation::PromptTarget::PreviousSuccessful)
            }
        };
        if let Some(target) = prompt_target {
            crate::navigation::scroll_to_prompt(
                &pane.active,
                &pane.viewport,
                &mut self.viewport_offset,
                target,
                None,
            );
        } else if let Some(offset) =
            self.bookmark_offset(pane, matches!(target, ScrollTarget::NextMark))
        {
            self.viewport_offset = offset;
        }
        self.invalidate_snapshot_rows();
    }

    fn bookmark_offset(
        &self,
        pane: &PaneCore,
        forward: bool,
    ) -> Option<u32> {
        let screen = &pane.active;
        if screen.is_alternate() || screen::page_memory_active(screen) {
            return None;
        }
        let layout = screen::RenderedLayout::compute(
            screen,
            &pane.viewport,
            pane.viewport.rows,
            self.viewport_offset(pane),
        );
        let top = crate::navigation::document_viewport_top(layout);
        let marks =
            screen::document_row_blocks(screen, layout.archive_base).flat_map(|(base, rows)| {
                rows.iter()
                    .enumerate()
                    .filter(|(_, row)| row.marks.bookmark)
                    .map(move |(i, _)| base + i as u64)
            });
        layout.offset_for_document_row(crate::navigation::navigation_row(marks, top, forward)?)
    }

    /// Update search, selection, and viewport as one presentation change for
    /// this view. Returns whether selection state changed so the caller can
    /// refresh pane selection tracking.
    pub(crate) fn update_search_with_deadline(
        &mut self,
        pane: &PaneCore,
        action: SearchAction<'_>,
        deadline: Instant,
    ) -> bool {
        let mut selection_changed = false;
        let mut layout = screen::RenderedLayout::compute(
            &pane.active,
            &pane.viewport,
            pane.viewport.rows,
            self.viewport_offset(pane),
        );
        if !matches!(
            action,
            SearchAction::Append(_) | SearchAction::Backspace | SearchAction::ToggleRegex
        ) {
            layout = self.refresh_search_matches(pane, layout, Some(deadline));
        }
        let current_offset = self.viewport_offset(pane);
        let offset = match action {
            SearchAction::Open | SearchAction::OpenRegex => {
                if self.search_selection_cells.is_some() {
                    selection_changed |= self.clear_selection_internal();
                }
                let mode = if matches!(action, SearchAction::OpenRegex) {
                    selection::SearchMode::Regex
                } else {
                    selection::SearchMode::Literal
                };
                selection::open_search_with_mode(&mut self.search, mode);
                current_offset
            }
            SearchAction::ToggleRegex => {
                selection::search::toggle_regex(&mut self.search);
                self.refresh_search_matches(pane, layout, Some(deadline));
                self.viewport_offset(pane)
            }
            SearchAction::Close => {
                let mut selection = None;
                selection::close_search(&mut self.search, &mut selection);
                if let Some(selection) = selection {
                    let cells = selection::search::SearchSelectionCells::capture(
                        &selection,
                        &pane.active,
                        &pane.viewport,
                    );
                    if let Some(cells) = cells {
                        self.set_selection_for_pane(pane, Some(selection));
                        self.search_selection_cells = Some(cells);
                        selection_changed = true;
                    }
                }
                current_offset
            }
            SearchAction::Append(text) => {
                selection::search::edit_query(&mut self.search, |query| query.push_str(text));
                self.refresh_search_matches(pane, layout, Some(deadline));
                self.viewport_offset(pane)
            }
            SearchAction::Backspace => {
                selection::search::edit_query(&mut self.search, |query| {
                    query.pop();
                });
                self.refresh_search_matches(pane, layout, Some(deadline));
                self.viewport_offset(pane)
            }
            SearchAction::Previous => {
                selection::search::step_search(&mut self.search, layout, current_offset, -1)
            }
            SearchAction::Next => {
                selection::search::step_search(&mut self.search, layout, current_offset, 1)
            }
        };
        if !pane.active.is_alternate() && !screen::page_memory_active(&pane.active) {
            self.viewport_offset = offset.min(layout.max_offset());
        }
        self.invalidate_snapshot_rows();
        selection_changed
    }

    pub(crate) fn refresh_search_matches(
        &mut self,
        pane: &PaneCore,
        layout: screen::RenderedLayout,
        deadline: Option<Instant>,
    ) -> screen::RenderedLayout {
        let changed = self
            .search
            .refresh_if_dirty(&pane.active, &pane.viewport, layout, deadline);
        let current_offset = self.viewport_offset(pane);
        if let Some(offset) =
            selection::search::apply_pending_navigation(&mut self.search, layout, current_offset)
        {
            let clamped = offset.min(layout.max_offset());
            if !pane.active.is_alternate() && !screen::page_memory_active(&pane.active) {
                self.viewport_offset = clamped;
            }
            self.invalidate_snapshot_rows();
            layout.with_offset(self.viewport_offset(pane))
        } else {
            if changed {
                self.invalidate_snapshot_rows();
            }
            layout
        }
    }

    pub(crate) fn copy_selection(
        &self,
        pane: &PaneCore,
        kind: clip41::ClipboardKind,
    ) {
        selection::copy_selection(&pane.clipboard, self.selection.as_ref(), &pane.active, kind);
    }

    pub(crate) fn select_command_for_prompt(
        &mut self,
        pane: &PaneCore,
        prompt: prompt::PromptRef,
    ) -> bool {
        let mut selection = None;
        prompt::select_command_for_prompt(
            &mut selection,
            prompt,
            &pane.metadata.command_metas,
            &pane.active,
        );
        if selection.is_some() {
            self.set_selection_for_pane(pane, selection);
            true
        } else {
            false
        }
    }
}

fn unbaselined_selection_hit_for(
    baseline: &selection::SelectionTextBaseline,
    selection: &Selection,
    edited_rows: Option<EditedRegionRef<'_>>,
    wrap_rows: Option<&Range<u64>>,
) -> bool {
    let (start, end) = selection.ordered();
    let total_selected_rows = u128::from(end.row - start.row) + 1;
    if (baseline.captured_row_count() as u128) >= total_selected_rows {
        return false;
    }
    let range_hits_unbaselined = |range: &Range<u64>| {
        if range.is_empty() {
            return false;
        }
        let overlap_start = range.start.max(start.row);
        let overlap_end = range.end.min(end.row.saturating_add(1));
        (overlap_start..overlap_end).any(|row| !baseline.contains_row(row))
    };
    let edited_hit = edited_rows.is_some_and(|edited| {
        let doc_origin = edited.doc_origin;
        edited.region.cell_spans.iter().any(|span| {
            if span.rows.is_empty() || span.cols.is_empty() {
                return false;
            }
            let overlap_start = (doc_origin + span.rows.start as u64).max(start.row);
            let overlap_end = (doc_origin + span.rows.end as u64).min(end.row.saturating_add(1));
            (overlap_start..overlap_end).any(|row| {
                !baseline.contains_row(row)
                    && selection_intersects_cell_range_for(selection, row, &span.cols, span.scale)
            })
        }) || edited.region.wrap_padding_spans.iter().any(|span| {
            if span.rows.is_empty() || span.cols.is_empty() {
                return false;
            }
            let overlap_start = (doc_origin + span.rows.start as u64).max(start.row);
            let overlap_end = (doc_origin + span.rows.end as u64).min(end.row);
            (overlap_start..overlap_end).any(|row| {
                !baseline.contains_row(row)
                    && selection_intersects_cell_range_for(selection, row, &span.cols, span.scale)
            })
        }) || edited.region.full_rows.iter().any(|range| {
            let doc_range = doc_origin + range.start as u64..doc_origin + range.end as u64;
            range_hits_unbaselined(&doc_range)
        })
    });
    edited_hit || wrap_rows.is_some_and(range_hits_unbaselined)
}

fn uncaptured_range_hit(
    uncaptured: &std::ops::RangeInclusive<u64>,
    selection: &Selection,
    edited_rows: Option<EditedRegionRef<'_>>,
    wrap_rows: Option<&Range<u64>>,
) -> bool {
    let (_, end) = selection.ordered();
    let overlaps = |range: &Range<u64>| {
        !range.is_empty() && range.start <= *uncaptured.end() && *uncaptured.start() < range.end
    };
    let edited_hit = edited_rows.is_some_and(|edited| {
        let doc_origin = edited.doc_origin;
        edited.region.cell_spans.iter().any(|span| {
            if span.rows.is_empty() || span.cols.is_empty() {
                return false;
            }
            let lo = (doc_origin + span.rows.start as u64).max(*uncaptured.start());
            let hi = (doc_origin + span.rows.end as u64).min(uncaptured.end().saturating_add(1));
            lo < hi
                && (lo..hi).any(|row| {
                    selection_intersects_cell_range_for(selection, row, &span.cols, span.scale)
                })
        }) || edited.region.wrap_padding_spans.iter().any(|span| {
            if span.rows.is_empty() || span.cols.is_empty() {
                return false;
            }
            let lo = (doc_origin + span.rows.start as u64).max(*uncaptured.start());
            let hi = (doc_origin + span.rows.end as u64)
                .min(uncaptured.end().saturating_add(1))
                .min(end.row);
            lo < hi
                && (lo..hi).any(|row| {
                    selection_intersects_cell_range_for(selection, row, &span.cols, span.scale)
                })
        }) || edited.region.full_rows.iter().any(|range| {
            let doc_range = doc_origin + range.start as u64..doc_origin + range.end as u64;
            overlaps(&doc_range)
        })
    });
    edited_hit || wrap_rows.is_some_and(overlaps)
}

fn uncaptured_baseline_hit_for(
    baseline: &selection::SelectionTextBaseline,
    selection: &Selection,
    edited_rows: Option<EditedRegionRef<'_>>,
    wrap_rows: Option<&Range<u64>>,
) -> bool {
    baseline.uncaptured_rows().is_some_and(|uncaptured| {
        uncaptured_range_hit(uncaptured, selection, edited_rows, wrap_rows)
    })
}

fn uncaptured_search_cells_hit(
    cells: &selection::search::SearchSelectionCells,
    selection: &Selection,
    edited_rows: Option<EditedRegionRef<'_>>,
    wrap_rows: Option<&Range<u64>>,
) -> bool {
    cells.uncaptured_rows().is_some_and(|uncaptured| {
        uncaptured_range_hit(uncaptured, selection, edited_rows, wrap_rows)
    })
}

fn selection_intersects_cell_range_for(
    selection: &Selection,
    doc_row: u64,
    cols: &Range<usize>,
    columns_per_cell: u8,
) -> bool {
    if cols.is_empty() {
        return false;
    }
    let (start, end) = selection.ordered();
    if doc_row < start.row || doc_row > end.row {
        return false;
    }
    match selection.mode {
        selection::SelectionMode::Line => true,
        selection::SelectionMode::Block => {
            let scale = usize::from(columns_per_cell.max(1));
            let col_start = cols.start.saturating_mul(scale);
            let col_end = cols.end.saturating_mul(scale);
            let (left, right) = selection.column_bounds();
            col_start <= right as usize && col_end > left as usize
        }
        selection::SelectionMode::Char
        | selection::SelectionMode::Exact
        | selection::SelectionMode::Word => {
            let outside = (doc_row == start.row && cols.end <= start.col as usize)
                || (doc_row == end.row && cols.start > end.col as usize);
            !outside
        }
    }
}
