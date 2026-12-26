/// A text cell in the retained terminal document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    /// Document row ID, shared by active rows and completed command blocks.
    pub row: u64,
    /// Column (0-based) within the row.
    pub col: u32,
}

impl SelectionPoint {
    pub(super) fn as_tuple(self) -> (u64, u32) {
        (self.row, self.col)
    }
}

/// How an in-progress selection expands around the anchor/head points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionMode {
    /// Cell-granular mouse drag. A click without a drag is empty.
    Char,
    /// Rectangular (column-aligned) mouse drag. A click without a drag is
    /// empty.
    Block,
    /// Inclusive cell range, such as a search match. Equal endpoints select one
    /// cell.
    Exact,
    /// Expanded to word boundaries at each endpoint (double-click).
    Word,
    /// Whole row, end to end (triple-click).
    Line,
}

/// How an existing selection extends to a new pointer position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionExtend {
    /// Continue an in-progress drag from the original click origin.
    Drag,
    /// Extend from the top-left start of the selection, keeping rectangular
    /// mode when the selection is already rectangular.
    FromStart,
    /// Extend from the top-left start of the selection in rectangular mode.
    FromStartBlock,
}

/// Active selection state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// Fixed endpoint where selection began.
    pub anchor: SelectionPoint,
    /// Moving endpoint.
    pub head: SelectionPoint,
    /// Expansion mode for this selection.
    pub mode: SelectionMode,
    /// The cell the user originally clicked. Carried so Word/Line selections
    /// can pick the correct word/line boundary as the head end when the
    /// drag direction flips relative to where the click started.
    pub origin: SelectionPoint,
}

impl Selection {
    /// Normalize to (start, end) with start <= end in document order.
    pub fn ordered(&self) -> (SelectionPoint, SelectionPoint) {
        if self.anchor.as_tuple() <= self.head.as_tuple() {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Inclusive column bounds `(left, right)` spanned by the selection
    /// endpoints.
    pub fn column_bounds(&self) -> (u32, u32) {
        if self.anchor.col <= self.head.col {
            (self.anchor.col, self.head.col)
        } else {
            (self.head.col, self.anchor.col)
        }
    }

    /// Inclusive logical column bounds `(left, right)` for a rectangular
    /// selection on a row whose cells span `columns_per_cell` screen columns.
    pub(crate) fn block_logical_columns(
        &self,
        columns_per_cell: u32,
    ) -> (u32, u32) {
        let scale = columns_per_cell.max(1);
        let (left, right) = self.column_bounds();
        (left / scale, right / scale)
    }

    pub fn restart_at_ordered_start(&self) -> Self {
        self.restart_for_extension(self.mode == SelectionMode::Block, 1)
    }

    /// Anchor a Shift-click extension at the visual top-left corner of the
    /// selection.
    ///
    /// When converting a non-rectangular selection into a rectangular one,
    /// `start_columns_per_cell` scales the logical start column into a screen
    /// column so double-width rows keep the same visual left edge.
    pub fn restart_for_extension(
        &self,
        rectangular: bool,
        start_columns_per_cell: u32,
    ) -> Self {
        let (start, _) = self.ordered();
        let (mode, col) = if rectangular || self.mode == SelectionMode::Block {
            let col = if self.mode == SelectionMode::Block {
                self.column_bounds().0
            } else {
                start.col.saturating_mul(start_columns_per_cell.max(1))
            };
            (SelectionMode::Block, col)
        } else {
            (SelectionMode::Char, start.col)
        };
        let point = SelectionPoint {
            row: start.row,
            col,
        };
        Self {
            anchor: point,
            head: point,
            mode,
            origin: point,
        }
    }

    /// A Char- or Block-mode selection that has not been dragged off the anchor
    /// is empty. Right-click paste treats it that way so a bare click followed
    /// by a right-click pastes instead of copying a single cell.
    pub fn is_empty(&self) -> bool {
        matches!(self.mode, SelectionMode::Char | SelectionMode::Block) && self.anchor == self.head
    }

    /// Returns true if the given document cell is covered by this selection.
    /// Both endpoints are inclusive so the cell under the release point is
    /// visually selected, matching xterm/alacritty behavior.
    pub fn contains(
        &self,
        point: SelectionPoint,
    ) -> bool {
        self.contains_in_row(point, 1)
    }

    pub(crate) fn contains_in_row(
        &self,
        point: SelectionPoint,
        columns_per_cell: u32,
    ) -> bool {
        let (start, end) = self.ordered();
        match self.mode {
            SelectionMode::Line => point.row >= start.row && point.row <= end.row,
            SelectionMode::Block => {
                let (left, right) = self.block_logical_columns(columns_per_cell);
                point.row >= start.row
                    && point.row <= end.row
                    && point.col >= left
                    && point.col <= right
            }
            SelectionMode::Char | SelectionMode::Exact | SelectionMode::Word => {
                if point.row < start.row || point.row > end.row {
                    return false;
                }
                if start.row == end.row {
                    point.col >= start.col && point.col <= end.col
                } else if point.row == start.row {
                    point.col >= start.col
                } else if point.row == end.row {
                    point.col <= end.col
                } else {
                    true
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(
        row: u64,
        col: u32,
    ) -> SelectionPoint {
        SelectionPoint { row, col }
    }

    fn sel(
        anchor: SelectionPoint,
        head: SelectionPoint,
        mode: SelectionMode,
    ) -> Selection {
        Selection {
            anchor,
            head,
            mode,
            origin: anchor,
        }
    }

    #[test]
    fn ordered_swaps_when_anchor_after_head() {
        let s = sel(pt(5, 10), pt(2, 3), SelectionMode::Char);
        assert_eq!(s.ordered(), (pt(2, 3), pt(5, 10)));
    }

    #[test]
    fn empty_char_selection_is_empty() {
        let s = sel(pt(3, 4), pt(3, 4), SelectionMode::Char);
        assert!(s.is_empty());
    }

    #[test]
    fn word_selection_is_never_empty() {
        let s = sel(pt(3, 4), pt(3, 4), SelectionMode::Word);
        assert!(!s.is_empty());
    }

    #[test]
    fn contains_inclusive_on_both_ends_single_row() {
        let s = sel(pt(0, 3), pt(0, 7), SelectionMode::Char);
        assert!(!s.contains(pt(0, 2)));
        assert!(s.contains(pt(0, 3)));
        assert!(s.contains(pt(0, 5)));
        assert!(s.contains(pt(0, 7)));
        assert!(!s.contains(pt(0, 8)));
    }

    #[test]
    fn contains_multi_row_excludes_cells_before_start_col() {
        let s = sel(pt(0, 5), pt(2, 3), SelectionMode::Char);
        assert!(!s.contains(pt(0, 4)));
        assert!(s.contains(pt(0, 5)));
        assert!(s.contains(pt(0, 79))); // anywhere in first row past start
        assert!(s.contains(pt(1, 0))); // The entire middle row.
        assert!(s.contains(pt(2, 0))); // last row up to end_col
        assert!(s.contains(pt(2, 3)));
        assert!(!s.contains(pt(2, 4)));
    }

    #[test]
    fn line_mode_covers_full_rows() {
        let s = sel(pt(1, 5), pt(3, 2), SelectionMode::Line);
        assert!(!s.contains(pt(0, 100)));
        assert!(s.contains(pt(1, 0)));
        assert!(s.contains(pt(2, 42))); // middle row
        assert!(s.contains(pt(3, 999)));
        assert!(!s.contains(pt(4, 0)));
    }

    #[test]
    fn block_selection_empty_only_when_endpoints_match() {
        assert!(sel(pt(2, 4), pt(2, 4), SelectionMode::Block).is_empty());
        assert!(!sel(pt(2, 4), pt(2, 5), SelectionMode::Block).is_empty());
        assert!(!sel(pt(2, 4), pt(3, 4), SelectionMode::Block).is_empty());
    }

    #[test]
    fn block_contains_covers_rectangle_in_all_drag_directions() {
        let corners = [
            (pt(1, 2), pt(3, 5)),
            (pt(3, 5), pt(1, 2)),
            (pt(1, 5), pt(3, 2)),
            (pt(3, 2), pt(1, 5)),
        ];
        for (anchor, head) in corners {
            let s = sel(anchor, head, SelectionMode::Block);
            assert!(!s.contains(pt(0, 3)));
            assert!(!s.contains(pt(1, 1)));
            assert!(s.contains(pt(1, 2)));
            assert!(s.contains(pt(2, 4)));
            assert!(s.contains(pt(3, 5)));
            assert!(!s.contains(pt(2, 6)));
            assert!(!s.contains(pt(4, 3)));
        }
    }

    #[test]
    fn block_contains_in_row_scales_double_width_columns() {
        let s = sel(pt(0, 2), pt(2, 5), SelectionMode::Block);
        assert!(!s.contains_in_row(pt(1, 0), 2));
        assert!(s.contains_in_row(pt(1, 1), 2));
        assert!(s.contains_in_row(pt(1, 2), 2));
        assert!(!s.contains_in_row(pt(1, 3), 2));
    }

    #[test]
    fn restart_for_extension_preserves_or_converts_rectangular_mode() {
        let block = sel(pt(1, 6), pt(3, 2), SelectionMode::Block);
        let restarted = block.restart_for_extension(false, 1);
        assert_eq!(restarted.mode, SelectionMode::Block);
        assert_eq!(restarted.anchor, pt(1, 2));
        assert_eq!(restarted.origin, pt(1, 2));

        let linear = sel(pt(2, 3), pt(4, 1), SelectionMode::Char);
        let converted = linear.restart_for_extension(true, 2);
        assert_eq!(converted.mode, SelectionMode::Block);
        assert_eq!(converted.anchor, pt(2, 6));
        assert_eq!(converted.origin, pt(2, 6));

        let linear_kept = linear.restart_for_extension(false, 2);
        assert_eq!(linear_kept.mode, SelectionMode::Char);
        assert_eq!(linear_kept.anchor, pt(2, 3));
    }
}
