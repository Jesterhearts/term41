//! Binary split-tree model and layout solver for organizing multiple `view41`
//! views in a tab.

use view41::ViewId;
use view41::ViewRect;

/// Minimum allowed fraction of a split allocated to the first child.
pub const MIN_SPLIT_RATIO: f32 = 0.1;
/// Maximum allowed fraction of a split allocated to the first child.
pub const MAX_SPLIT_RATIO: f32 = 0.9;

/// Axis along which a container divides its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAxis {
    /// Children sit side by side (left and right), separated by a vertical
    /// divider.
    Horizontal,
    /// Children stack top to bottom, separated by a horizontal divider.
    Vertical,
}

/// Direction for spatial focus movement between panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Direction in which to move a pane's boundary when resizing by keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Stable identifier for an internal split branch (and its divider).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SplitNodeId(pub u64);

enum ResizeAttempt {
    NoMatchingAncestor,
    Saturated,
    Changed,
}

#[derive(Debug, Clone, PartialEq)]
enum SplitNode {
    Leaf(ViewId),
    Branch {
        id: SplitNodeId,
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

/// Public structural representation of a [`SplitTree`] for persistence and
/// reconstruction without exposing internal node IDs.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitTreeNode<T> {
    Leaf(T),
    Branch {
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitTreeNode<T>>,
        second: Box<SplitTreeNode<T>>,
    },
}

/// Result of attempting to remove a view from a [`SplitTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseViewOutcome {
    /// The view ID was not present in the tree.
    NotFound,
    /// The removed view was the only view in the tree.
    ClosedLast,
    /// The view was removed and the tree still contains at least one view.
    Closed { new_focus: ViewId },
}

/// Non-empty binary split tree of terminal views with tracked focus and zoom
/// state.
///
/// Invariants:
/// - The tree always contains at least one leaf view.
/// - Every leaf `ViewId` in the tree is unique.
/// - `focused` is always present as a leaf in the tree.
/// - `zoomed` is only true when the tree has more than one leaf.
/// - Every branch ratio is finite and clamped to `[MIN_SPLIT_RATIO,
///   MAX_SPLIT_RATIO]`.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitTree {
    root: SplitNode,
    focused: ViewId,
    zoomed: bool,
    next_node_id: u64,
}

impl SplitTree {
    pub fn single(view_id: ViewId) -> Self {
        Self {
            root: SplitNode::Leaf(view_id),
            focused: view_id,
            zoomed: false,
            next_node_id: 1,
        }
    }

    /// Reconstruct a [`SplitTree`] from a public [`SplitTreeNode`] tree while
    /// enforcing all tree invariants (unique leaf IDs, valid focus, clamped
    /// finite branch ratios, sequential branch node IDs, and zoom cleared on a
    /// single-pane tree).
    pub fn from_nodes(
        root: SplitTreeNode<ViewId>,
        focused: ViewId,
        zoomed: bool,
    ) -> Option<Self> {
        let mut next_node_id = 1u64;
        let mut seen = std::collections::HashSet::new();
        let root = SplitNode::from_public_node(root, &mut next_node_id, &mut seen)?;
        if !seen.contains(&focused) {
            return None;
        }
        let is_split = matches!(root, SplitNode::Branch { .. });
        Some(Self {
            root,
            focused,
            zoomed: zoomed && is_split,
            next_node_id,
        })
    }

    /// Export the split tree structure, mapping each leaf [`ViewId`] in
    /// deterministic left-to-right, top-to-bottom order.
    pub fn map_nodes<T>(
        &self,
        mut map_leaf: impl FnMut(ViewId) -> T,
    ) -> SplitTreeNode<T> {
        self.root.map_nodes(&mut map_leaf)
    }

    pub fn focused(&self) -> ViewId {
        self.focused
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoomed && self.is_split()
    }

    pub fn pane_count(&self) -> usize {
        self.root.leaf_count()
    }

    pub fn is_split(&self) -> bool {
        matches!(self.root, SplitNode::Branch { .. })
    }

    pub fn contains(
        &self,
        view_id: ViewId,
    ) -> bool {
        self.root.contains(view_id)
    }

    /// Return all view IDs in deterministic left-to-right, top-to-bottom order.
    pub fn views(&self) -> Vec<ViewId> {
        let mut out = Vec::with_capacity(self.pane_count());
        self.collect_views(&mut out);
        out
    }

    /// Append all view IDs in deterministic left-to-right, top-to-bottom order.
    pub fn collect_views(
        &self,
        out: &mut Vec<ViewId>,
    ) {
        self.root.collect_views(out);
    }

    /// Split the currently focused view along `axis`, placing `new_view` in the
    /// second slot and moving focus to `new_view`.
    ///
    /// Returns false if `new_view` is already in the tree.
    pub fn split_focused(
        &mut self,
        axis: SplitAxis,
        new_view: ViewId,
    ) -> bool {
        self.split_view(self.focused, axis, new_view)
    }

    /// Split `target` along `axis`, placing `new_view` in the second slot and
    /// focusing `new_view`.
    ///
    /// Returns false if `target` is absent or `new_view` is already in the
    /// tree.
    pub fn split_view(
        &mut self,
        target: ViewId,
        axis: SplitAxis,
        new_view: ViewId,
    ) -> bool {
        if self.contains(new_view) {
            return false;
        }
        let node_id = SplitNodeId(self.next_node_id);
        if !self.root.split_leaf(target, node_id, axis, new_view) {
            return false;
        }
        self.next_node_id = self.next_node_id.wrapping_add(1);
        self.focused = new_view;
        self.zoomed = false;
        true
    }

    /// Move focus to `view_id` if present. Switching panes clears zoom.
    pub fn focus(
        &mut self,
        view_id: ViewId,
    ) -> bool {
        if !self.contains(view_id) {
            return false;
        }
        if self.focused != view_id {
            self.focused = view_id;
            self.zoomed = false;
        }
        true
    }

    /// Cycle focus to the next or previous view in traversal order.
    pub fn focus_cycle(
        &mut self,
        forward: bool,
    ) -> ViewId {
        let views = self.views();
        if views.len() <= 1 {
            return self.focused;
        }
        let index = views.iter().position(|&id| id == self.focused).unwrap_or(0);
        let next = if forward {
            (index + 1) % views.len()
        } else {
            (index + views.len() - 1) % views.len()
        };
        self.focused = views[next];
        self.zoomed = false;
        self.focused
    }

    /// Toggle zoomed state when split. Returns the resulting zoomed state.
    pub fn toggle_zoom(&mut self) -> bool {
        if !self.is_split() {
            self.zoomed = false;
            return false;
        }
        self.zoomed = !self.zoomed;
        self.zoomed
    }

    pub fn clear_zoom(&mut self) {
        self.zoomed = false;
    }

    /// Balance branch ratios along each axis proportional to child weights
    /// along that axis.
    pub fn equalize(&mut self) {
        self.root.equalize();
    }

    /// Update the split ratio of a specific branch node (for example, while
    /// dragging a divider).
    pub fn set_branch_ratio(
        &mut self,
        node_id: SplitNodeId,
        ratio: f32,
    ) -> bool {
        let clamped = clamp_ratio(ratio);
        self.root.set_branch_ratio(node_id, clamped)
    }

    /// Adjust the split boundary of `target` by `delta` (in ratio units) along
    /// `direction`.
    ///
    /// Left/Up decreases the ratio; Right/Down increases the ratio.
    pub fn resize_pane(
        &mut self,
        target: ViewId,
        direction: ResizeDirection,
        delta: f32,
    ) -> bool {
        if !delta.is_finite() || delta == 0.0 || !self.contains(target) {
            return false;
        }
        let (axis, signed_delta) = match direction {
            ResizeDirection::Left => (SplitAxis::Horizontal, -delta.abs()),
            ResizeDirection::Right => (SplitAxis::Horizontal, delta.abs()),
            ResizeDirection::Up => (SplitAxis::Vertical, -delta.abs()),
            ResizeDirection::Down => (SplitAxis::Vertical, delta.abs()),
        };
        matches!(
            self.root
                .adjust_nearest_ancestor(target, axis, signed_delta),
            ResizeAttempt::Changed
        )
    }

    /// Remove `target` from the tree, collapsing its parent branch into its
    /// sibling.
    pub fn close_view(
        &mut self,
        target: ViewId,
    ) -> CloseViewOutcome {
        if !self.contains(target) {
            return CloseViewOutcome::NotFound;
        }
        if matches!(self.root, SplitNode::Leaf(id) if id == target) {
            return CloseViewOutcome::ClosedLast;
        }
        let replacement_focus = self.root.remove_leaf(target);
        if self.focused == target {
            self.focused = replacement_focus.unwrap_or_else(|| self.root.first_leaf());
            self.zoomed = false;
        }
        if !self.is_split() {
            self.zoomed = false;
        }
        CloseViewOutcome::Closed {
            new_focus: self.focused,
        }
    }
}

impl SplitNode {
    fn from_public_node(
        node: SplitTreeNode<ViewId>,
        next_node_id: &mut u64,
        seen: &mut std::collections::HashSet<ViewId>,
    ) -> Option<Self> {
        match node {
            SplitTreeNode::Leaf(id) => seen.insert(id).then_some(Self::Leaf(id)),
            SplitTreeNode::Branch {
                axis,
                ratio,
                first,
                second,
            } => {
                let id = SplitNodeId(*next_node_id);
                *next_node_id = next_node_id.wrapping_add(1);
                let first = Self::from_public_node(*first, next_node_id, seen)?;
                let second = Self::from_public_node(*second, next_node_id, seen)?;
                Some(Self::Branch {
                    id,
                    axis,
                    ratio: clamp_ratio(ratio),
                    first: Box::new(first),
                    second: Box::new(second),
                })
            }
        }
    }

    fn map_nodes<T>(
        &self,
        map_leaf: &mut impl FnMut(ViewId) -> T,
    ) -> SplitTreeNode<T> {
        match self {
            Self::Leaf(id) => SplitTreeNode::Leaf(map_leaf(*id)),
            Self::Branch {
                axis,
                ratio,
                first,
                second,
                ..
            } => SplitTreeNode::Branch {
                axis: *axis,
                ratio: *ratio,
                first: Box::new(first.map_nodes(map_leaf)),
                second: Box::new(second.map_nodes(map_leaf)),
            },
        }
    }

    fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    fn contains(
        &self,
        target: ViewId,
    ) -> bool {
        match self {
            Self::Leaf(id) => *id == target,
            Self::Branch { first, second, .. } => first.contains(target) || second.contains(target),
        }
    }

    fn first_leaf(&self) -> ViewId {
        match self {
            Self::Leaf(id) => *id,
            Self::Branch { first, .. } => first.first_leaf(),
        }
    }

    fn last_leaf(&self) -> ViewId {
        match self {
            Self::Leaf(id) => *id,
            Self::Branch { second, .. } => second.last_leaf(),
        }
    }

    fn collect_views(
        &self,
        out: &mut Vec<ViewId>,
    ) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Branch { first, second, .. } => {
                first.collect_views(out);
                second.collect_views(out);
            }
        }
    }

    fn split_leaf(
        &mut self,
        target: ViewId,
        node_id: SplitNodeId,
        axis: SplitAxis,
        new_view: ViewId,
    ) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                let existing = *id;
                *self = Self::Branch {
                    id: node_id,
                    axis,
                    ratio: 0.5,
                    first: Box::new(Self::Leaf(existing)),
                    second: Box::new(Self::Leaf(new_view)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Branch { first, second, .. } => {
                first.split_leaf(target, node_id, axis, new_view)
                    || second.split_leaf(target, node_id, axis, new_view)
            }
        }
    }

    fn set_branch_ratio(
        &mut self,
        node_id: SplitNodeId,
        ratio: f32,
    ) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Branch {
                id,
                ratio: current,
                first,
                second,
                ..
            } => {
                if *id == node_id {
                    *current = ratio;
                    return true;
                }
                first.set_branch_ratio(node_id, ratio) || second.set_branch_ratio(node_id, ratio)
            }
        }
    }

    fn axis_weight(
        &self,
        axis: SplitAxis,
    ) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch {
                axis: node_axis,
                first,
                second,
                ..
            } => {
                if *node_axis == axis {
                    first.axis_weight(axis) + second.axis_weight(axis)
                } else {
                    1
                }
            }
        }
    }

    fn equalize(&mut self) {
        if let Self::Branch {
            axis,
            ratio,
            first,
            second,
            ..
        } = self
        {
            let w1 = first.axis_weight(*axis) as f32;
            let w2 = second.axis_weight(*axis) as f32;
            *ratio = clamp_ratio(w1 / (w1 + w2));
            first.equalize();
            second.equalize();
        }
    }

    fn min_span(
        &self,
        axis: SplitAxis,
        constraints: LayoutConstraints,
    ) -> u32 {
        match self {
            Self::Leaf(_) => match axis {
                SplitAxis::Horizontal => constraints.min_pane_width,
                SplitAxis::Vertical => constraints.min_pane_height,
            },
            Self::Branch {
                axis: node_axis,
                first,
                second,
                ..
            } => {
                let first_min = first.min_span(axis, constraints);
                let second_min = second.min_span(axis, constraints);
                if *node_axis == axis {
                    first_min
                        .saturating_add(constraints.divider_px)
                        .saturating_add(second_min)
                } else {
                    first_min.max(second_min)
                }
            }
        }
    }

    /// Adjust the innermost ancestor branch matching `axis` that contains
    /// `target`.
    fn adjust_nearest_ancestor(
        &mut self,
        target: ViewId,
        axis: SplitAxis,
        delta: f32,
    ) -> ResizeAttempt {
        match self {
            Self::Leaf(_) => ResizeAttempt::NoMatchingAncestor,
            Self::Branch {
                axis: node_axis,
                ratio,
                first,
                second,
                ..
            } => {
                let in_first = first.contains(target);
                let in_second = !in_first && second.contains(target);
                if !in_first && !in_second {
                    return ResizeAttempt::NoMatchingAncestor;
                }
                let child_result = if in_first {
                    first.adjust_nearest_ancestor(target, axis, delta)
                } else {
                    second.adjust_nearest_ancestor(target, axis, delta)
                };
                match child_result {
                    ResizeAttempt::Changed => return ResizeAttempt::Changed,
                    ResizeAttempt::Saturated => return ResizeAttempt::Saturated,
                    ResizeAttempt::NoMatchingAncestor => {}
                }
                if *node_axis == axis {
                    let next = clamp_ratio(*ratio + delta);
                    if (next - *ratio).abs() > f32::EPSILON {
                        *ratio = next;
                        return ResizeAttempt::Changed;
                    }
                    return ResizeAttempt::Saturated;
                }
                ResizeAttempt::NoMatchingAncestor
            }
        }
    }

    /// Remove `target` from a non-leaf subtree and return the suggested
    /// replacement focus.
    fn remove_leaf(
        &mut self,
        target: ViewId,
    ) -> Option<ViewId> {
        let Self::Branch { first, second, .. } = self else {
            return None;
        };
        if matches!(first.as_ref(), Self::Leaf(id) if *id == target) {
            let promoted = std::mem::replace(second.as_mut(), Self::Leaf(target));
            let focus = promoted.first_leaf();
            *self = promoted;
            return Some(focus);
        }
        if matches!(second.as_ref(), Self::Leaf(id) if *id == target) {
            let promoted = std::mem::replace(first.as_mut(), Self::Leaf(target));
            let focus = promoted.last_leaf();
            *self = promoted;
            return Some(focus);
        }
        first
            .remove_leaf(target)
            .or_else(|| second.remove_leaf(target))
    }
}

/// Pixel constraints used to resolve a [`SplitTree`] into concrete rectangles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutConstraints {
    pub divider_px: u32,
    pub min_pane_width: u32,
    pub min_pane_height: u32,
}

impl Default for LayoutConstraints {
    fn default() -> Self {
        Self {
            divider_px: 2,
            min_pane_width: 1,
            min_pane_height: 1,
        }
    }
}

/// Concrete pixel rectangle assigned to a visible view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneSlot {
    pub view_id: ViewId,
    pub rect: ViewRect,
}

/// Concrete pixel rectangle for a divider between two split subtrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divider {
    pub node_id: SplitNodeId,
    pub axis: SplitAxis,
    pub rect: ViewRect,
    /// Full pixel rectangle of the branch container that owns this divider.
    pub container: ViewRect,
    /// Minimum span required by the first child subtree along `axis`.
    pub min_first_span: u32,
    /// Minimum span required by the second child subtree along `axis`.
    pub min_second_span: u32,
}

/// Resolved rectangles for all visible panes and dividers in a tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SplitLayout {
    pub panes: Vec<PaneSlot>,
    pub dividers: Vec<Divider>,
}

impl SplitLayout {
    pub fn pane_rect(
        &self,
        view_id: ViewId,
    ) -> Option<ViewRect> {
        self.panes
            .iter()
            .find(|slot| slot.view_id == view_id)
            .map(|slot| slot.rect)
    }
}

/// Result of hit-testing a point against a [`SplitLayout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitHit {
    Pane { view_id: ViewId, rect: ViewRect },
    Divider(Divider),
    None,
}

/// Resolve `tree` into concrete pane and divider rectangles inside `area`.
pub fn layout_split_tree(
    tree: &SplitTree,
    area: ViewRect,
    constraints: LayoutConstraints,
) -> SplitLayout {
    if tree.is_zoomed() {
        return SplitLayout {
            panes: vec![PaneSlot {
                view_id: tree.focused(),
                rect: area,
            }],
            dividers: Vec::new(),
        };
    }
    layout_split_tree_unzoomed(tree, area, constraints)
}

/// Resolve `tree` into concrete pane and divider rectangles inside `area`,
/// ignoring zoom state.
pub fn layout_split_tree_unzoomed(
    tree: &SplitTree,
    area: ViewRect,
    constraints: LayoutConstraints,
) -> SplitLayout {
    let mut layout = SplitLayout {
        panes: Vec::with_capacity(tree.pane_count()),
        dividers: Vec::with_capacity(tree.pane_count().saturating_sub(1)),
    };
    layout_node(&tree.root, area, constraints, &mut layout);
    layout
}

fn layout_node(
    node: &SplitNode,
    area: ViewRect,
    constraints: LayoutConstraints,
    out: &mut SplitLayout,
) {
    match node {
        SplitNode::Leaf(view_id) => {
            out.panes.push(PaneSlot {
                view_id: *view_id,
                rect: area,
            });
        }
        SplitNode::Branch {
            id,
            axis,
            ratio,
            first,
            second,
        } => {
            let min_first = first.min_span(*axis, constraints);
            let min_second = second.min_span(*axis, constraints);
            let (first_rect, divider_rect, second_rect) = match axis {
                SplitAxis::Horizontal => {
                    let divider = effective_divider(area.width, constraints.divider_px);
                    let usable = area.width.saturating_sub(divider);
                    let first_w = compute_first_span(usable, *ratio, min_first, min_second);
                    split_rect_horizontal(area, first_w, divider)
                }
                SplitAxis::Vertical => {
                    let divider = effective_divider(area.height, constraints.divider_px);
                    let usable = area.height.saturating_sub(divider);
                    let first_h = compute_first_span(usable, *ratio, min_first, min_second);
                    split_rect_vertical(area, first_h, divider)
                }
            };
            if !divider_rect.is_empty() {
                out.dividers.push(Divider {
                    node_id: *id,
                    axis: *axis,
                    rect: divider_rect,
                    container: area,
                    min_first_span: min_first,
                    min_second_span: min_second,
                });
            }
            layout_node(first, first_rect, constraints, out);
            layout_node(second, second_rect, constraints, out);
        }
    }
}

/// Extra hit-testing margin (in physical pixels) around each split divider so
/// pointer clicks and URL hover agree on the divider resize zone.
pub const DIVIDER_HIT_SLOP: u32 = 4;

/// Hit-test `(x, y)` in host pixel coordinates against dividers (expanded by
/// `divider_hit_slop`) and then panes.
pub fn hit_test_layout(
    layout: &SplitLayout,
    x: f64,
    y: f64,
    divider_hit_slop: u32,
) -> SplitHit {
    for &divider in &layout.dividers {
        let expanded = expand_divider_hit_rect(divider, divider_hit_slop);
        if expanded.contains_point(x, y) {
            return SplitHit::Divider(divider);
        }
    }
    for &slot in &layout.panes {
        if slot.rect.contains_point(x, y) {
            return SplitHit::Pane {
                view_id: slot.view_id,
                rect: slot.rect,
            };
        }
    }
    SplitHit::None
}

/// Compute the new clamped branch ratio when dragging `divider` to host
/// coordinates `(x, y)`.
pub fn divider_ratio_at(
    divider: Divider,
    x: f64,
    y: f64,
    constraints: LayoutConstraints,
) -> f32 {
    let (origin, total, coord) = match divider.axis {
        SplitAxis::Horizontal => (divider.container.x, divider.container.width, x),
        SplitAxis::Vertical => (divider.container.y, divider.container.height, y),
    };
    let div_px = effective_divider(total, constraints.divider_px);
    let usable = total.saturating_sub(div_px);
    if usable == 0 {
        return 0.5;
    }
    let offset =
        (coord - f64::from(origin) - f64::from(div_px) * 0.5).clamp(0.0, f64::from(usable));
    let raw_ratio = (offset / f64::from(usable)) as f32;
    let min_sum = divider
        .min_first_span
        .saturating_add(divider.min_second_span);
    let (low, high) = if usable >= min_sum {
        let low =
            (divider.min_first_span as f32 / usable as f32).clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
        let high =
            (1.0 - divider.min_second_span as f32 / usable as f32).clamp(low, MAX_SPLIT_RATIO);
        (low, high)
    } else {
        (MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    };
    clamp_ratio(raw_ratio.clamp(low, high))
}

/// Find the closest neighboring pane in `direction` from `from` inside
/// `layout`.
pub fn find_neighbor_pane(
    layout: &SplitLayout,
    from: ViewId,
    direction: FocusDirection,
) -> Option<ViewId> {
    let source = layout.pane_rect(from)?;
    let (src_cx, src_cy) = rect_center(source);

    let mut best: Option<(u8, i64, i64, ViewId)> = None;
    for &slot in &layout.panes {
        if slot.view_id == from || slot.rect.is_empty() {
            continue;
        }
        let (gap, perp_overlap) = match direction {
            FocusDirection::Left => {
                if slot.rect.right() > source.x {
                    continue;
                }
                (
                    i64::from(source.x) - i64::from(slot.rect.right()),
                    span_overlap(source.y, source.bottom(), slot.rect.y, slot.rect.bottom()),
                )
            }
            FocusDirection::Right => {
                if slot.rect.x < source.right() {
                    continue;
                }
                (
                    i64::from(slot.rect.x) - i64::from(source.right()),
                    span_overlap(source.y, source.bottom(), slot.rect.y, slot.rect.bottom()),
                )
            }
            FocusDirection::Up => {
                if slot.rect.bottom() > source.y {
                    continue;
                }
                (
                    i64::from(source.y) - i64::from(slot.rect.bottom()),
                    span_overlap(source.x, source.right(), slot.rect.x, slot.rect.right()),
                )
            }
            FocusDirection::Down => {
                if slot.rect.y < source.bottom() {
                    continue;
                }
                (
                    i64::from(slot.rect.y) - i64::from(source.bottom()),
                    span_overlap(source.x, source.right(), slot.rect.x, slot.rect.right()),
                )
            }
        };
        let (dst_cx, dst_cy) = rect_center(slot.rect);
        let perp_distance = match direction {
            FocusDirection::Left | FocusDirection::Right => (src_cy - dst_cy).abs(),
            FocusDirection::Up | FocusDirection::Down => (src_cx - dst_cx).abs(),
        };
        // Prefer candidates that overlap the source edge along the
        // perpendicular axis.
        let overlap_rank = u8::from(perp_overlap == 0);
        let key = (overlap_rank, gap, perp_distance);
        if best.is_none_or(|(r, g, p, _)| key < (r, g, p)) {
            best = Some((overlap_rank, gap, perp_distance, slot.view_id));
        }
    }
    best.map(|(_, _, _, id)| id)
}

fn split_rect_horizontal(
    area: ViewRect,
    left_width: u32,
    divider_width: u32,
) -> (ViewRect, ViewRect, ViewRect) {
    let left_w = left_width.min(area.width);
    let remaining = area.width.saturating_sub(left_w);
    let div_w = divider_width.min(remaining);
    let right_w = remaining.saturating_sub(div_w);
    let div_x = area.x.saturating_add(left_w);
    let right_x = div_x.saturating_add(div_w);
    (
        ViewRect::new(area.x, area.y, left_w, area.height),
        ViewRect::new(div_x, area.y, div_w, area.height),
        ViewRect::new(right_x, area.y, right_w, area.height),
    )
}

fn split_rect_vertical(
    area: ViewRect,
    top_height: u32,
    divider_height: u32,
) -> (ViewRect, ViewRect, ViewRect) {
    let top_h = top_height.min(area.height);
    let remaining = area.height.saturating_sub(top_h);
    let div_h = divider_height.min(remaining);
    let bottom_h = remaining.saturating_sub(div_h);
    let div_y = area.y.saturating_add(top_h);
    let bottom_y = div_y.saturating_add(div_h);
    (
        ViewRect::new(area.x, area.y, area.width, top_h),
        ViewRect::new(area.x, div_y, area.width, div_h),
        ViewRect::new(area.x, bottom_y, area.width, bottom_h),
    )
}

fn clamp_ratio(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        return 0.5;
    }
    ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
}

fn effective_divider(
    available: u32,
    requested: u32,
) -> u32 {
    if available <= 2 {
        0
    } else {
        requested.min(available.saturating_sub(2))
    }
}

fn compute_first_span(
    usable: u32,
    ratio: f32,
    min_first: u32,
    min_second: u32,
) -> u32 {
    if usable == 0 {
        return 0;
    }
    let ideal = (f64::from(usable) * f64::from(clamp_ratio(ratio))).round() as u32;
    let min_sum = min_first.saturating_add(min_second);
    if usable >= min_sum {
        ideal.clamp(min_first, usable.saturating_sub(min_second))
    } else {
        ideal.clamp(1.min(usable), usable.saturating_sub(1).max(1.min(usable)))
    }
}

fn expand_divider_hit_rect(
    divider: Divider,
    slop: u32,
) -> ViewRect {
    match divider.axis {
        SplitAxis::Horizontal => {
            let x = divider.rect.x.saturating_sub(slop);
            let right = divider.rect.right().saturating_add(slop);
            ViewRect::new(
                x,
                divider.rect.y,
                right.saturating_sub(x),
                divider.rect.height,
            )
        }
        SplitAxis::Vertical => {
            let y = divider.rect.y.saturating_sub(slop);
            let bottom = divider.rect.bottom().saturating_add(slop);
            ViewRect::new(
                divider.rect.x,
                y,
                divider.rect.width,
                bottom.saturating_sub(y),
            )
        }
    }
}

fn rect_center(rect: ViewRect) -> (i64, i64) {
    (
        i64::from(rect.x) + i64::from(rect.width) / 2,
        i64::from(rect.y) + i64::from(rect.height) / 2,
    )
}

fn span_overlap(
    a_start: u32,
    a_end: u32,
    b_start: u32,
    b_end: u32,
) -> u32 {
    a_end.min(b_end).saturating_sub(a_start.max(b_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONSTRAINTS: LayoutConstraints = LayoutConstraints {
        divider_px: 2,
        min_pane_width: 20,
        min_pane_height: 20,
    };

    #[test]
    fn split_and_close_maintain_focus_and_structure() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(!tree.is_split());
        assert_eq!(tree.pane_count(), 1);
        assert_eq!(tree.focused(), ViewId(1));
        assert_eq!(tree.close_view(ViewId(1)), CloseViewOutcome::ClosedLast);

        // Duplicate view IDs are rejected.
        assert!(!tree.split_focused(SplitAxis::Horizontal, ViewId(1)));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert_eq!(tree.focused(), ViewId(2));
        assert!(tree.is_split());
        assert_eq!(tree.views(), vec![ViewId(1), ViewId(2)]);

        assert!(tree.split_focused(SplitAxis::Vertical, ViewId(3)));
        assert_eq!(tree.views(), vec![ViewId(1), ViewId(2), ViewId(3)]);
        assert_eq!(tree.focused(), ViewId(3));

        assert_eq!(
            tree.close_view(ViewId(3)),
            CloseViewOutcome::Closed {
                new_focus: ViewId(2)
            }
        );
        assert_eq!(tree.views(), vec![ViewId(1), ViewId(2)]);
        assert_eq!(tree.focused(), ViewId(2));

        assert_eq!(
            tree.close_view(ViewId(2)),
            CloseViewOutcome::Closed {
                new_focus: ViewId(1)
            }
        );
        assert!(!tree.is_split());
        assert_eq!(tree.views(), vec![ViewId(1)]);
    }

    #[test]
    fn layout_and_navigation_work_for_nested_splits() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Vertical, ViewId(3)));
        let area = ViewRect::new(0, 24, 202, 102);
        let layout = layout_split_tree(&tree, area, CONSTRAINTS);

        assert_eq!(layout.panes.len(), 3);
        assert_eq!(layout.dividers.len(), 2);
        assert_eq!(
            layout.pane_rect(ViewId(1)),
            Some(ViewRect::new(0, 24, 100, 102))
        );
        assert_eq!(
            layout.pane_rect(ViewId(2)),
            Some(ViewRect::new(102, 24, 100, 50))
        );
        assert_eq!(
            layout.pane_rect(ViewId(3)),
            Some(ViewRect::new(102, 76, 100, 50))
        );

        assert_eq!(
            find_neighbor_pane(&layout, ViewId(1), FocusDirection::Right),
            Some(ViewId(2))
        );
        assert_eq!(
            find_neighbor_pane(&layout, ViewId(2), FocusDirection::Down),
            Some(ViewId(3))
        );
        assert_eq!(
            find_neighbor_pane(&layout, ViewId(3), FocusDirection::Up),
            Some(ViewId(2))
        );
        assert_eq!(
            find_neighbor_pane(&layout, ViewId(3), FocusDirection::Left),
            Some(ViewId(1))
        );
        assert_eq!(
            find_neighbor_pane(&layout, ViewId(1), FocusDirection::Left),
            None
        );
    }

    #[test]
    fn zoom_hides_sibling_panes_and_clears_on_focus_change_or_split() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(!tree.toggle_zoom());
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.toggle_zoom());
        assert!(tree.is_zoomed());

        let area = ViewRect::new(0, 20, 200, 100);
        let zoomed = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(
            zoomed.panes,
            vec![PaneSlot {
                view_id: ViewId(2),
                rect: area
            }]
        );
        assert!(zoomed.dividers.is_empty());

        assert!(tree.focus(ViewId(1)));
        assert!(!tree.is_zoomed());
        assert!(tree.toggle_zoom());
        assert!(tree.split_focused(SplitAxis::Vertical, ViewId(3)));
        assert!(!tree.is_zoomed());
    }

    #[test]
    fn hit_test_and_divider_drag_update_ratio() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        let area = ViewRect::new(0, 0, 202, 100);
        let layout = layout_split_tree(&tree, area, CONSTRAINTS);

        // Divider is at x = 100..102; slop = 3 catches x = 98.
        let hit = hit_test_layout(&layout, 98.0, 50.0, 3);
        let SplitHit::Divider(divider) = hit else {
            panic!("expected divider hit, got {hit:?}");
        };
        let ratio = divider_ratio_at(divider, 151.0, 50.0, CONSTRAINTS);
        assert!((ratio - 0.75).abs() < 0.02, "ratio was {ratio}");
        assert!(tree.set_branch_ratio(divider.node_id, ratio));

        let updated = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(updated.pane_rect(ViewId(1)).unwrap().width, 150);
        assert_eq!(updated.pane_rect(ViewId(2)).unwrap().width, 50);
    }

    #[test]
    fn equalize_balances_three_column_splits_evenly() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(3)));
        tree.equalize();

        let no_divider = LayoutConstraints {
            divider_px: 0,
            ..CONSTRAINTS
        };
        let exact = layout_split_tree(&tree, ViewRect::new(0, 0, 300, 100), no_divider);
        assert_eq!(exact.pane_rect(ViewId(1)).unwrap().width, 100);
        assert_eq!(exact.pane_rect(ViewId(2)).unwrap().width, 100);
        assert_eq!(exact.pane_rect(ViewId(3)).unwrap().width, 100);

        let with_dividers = layout_split_tree(&tree, ViewRect::new(0, 0, 304, 100), CONSTRAINTS);
        let widths: Vec<u32> = [ViewId(1), ViewId(2), ViewId(3)]
            .into_iter()
            .map(|id| with_dividers.pane_rect(id).unwrap().width)
            .collect();
        assert_eq!(widths.iter().sum::<u32>(), 300);
        assert!(widths.iter().all(|&w| w.abs_diff(100) <= 1));
    }

    #[test]
    fn keyboard_resize_adjusts_nearest_matching_axis_and_clamps() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.resize_pane(ViewId(1), ResizeDirection::Right, 0.1));
        let area = ViewRect::new(0, 0, 202, 100);
        let layout = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(layout.pane_rect(ViewId(1)).unwrap().width, 120);
        assert_eq!(layout.pane_rect(ViewId(2)).unwrap().width, 80);

        // Extreme resize clamps at MAX_SPLIT_RATIO.
        assert!(tree.resize_pane(ViewId(1), ResizeDirection::Right, 10.0));
        let clamped = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(clamped.pane_rect(ViewId(1)).unwrap().width, 180);
        assert_eq!(clamped.pane_rect(ViewId(2)).unwrap().width, 20);
    }

    #[test]
    fn nested_split_layout_respects_subtree_minimum_sizes() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(3)));
        // 64px wide with two 2px dividers fits [20, 20, 20] exactly.
        let layout = layout_split_tree(&tree, ViewRect::new(0, 0, 64, 100), CONSTRAINTS);
        assert_eq!(layout.pane_rect(ViewId(1)).unwrap().width, 20);
        assert_eq!(layout.pane_rect(ViewId(2)).unwrap().width, 20);
        assert_eq!(layout.pane_rect(ViewId(3)).unwrap().width, 20);
    }

    #[test]
    fn saturated_inner_resize_does_not_spill_into_outer_ancestor() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(3)));

        let area = ViewRect::new(0, 0, 204, 100);
        let initial_left = layout_split_tree(&tree, area, CONSTRAINTS)
            .pane_rect(ViewId(1))
            .unwrap()
            .width;

        // Grow the middle pane rightward until its inner split saturates.
        assert!(tree.resize_pane(ViewId(2), ResizeDirection::Right, 10.0));
        let saturated_layout = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(
            saturated_layout.pane_rect(ViewId(1)).unwrap().width,
            initial_left
        );

        // Further rightward resizes stay saturated instead of adjusting the
        // outer split.
        assert!(!tree.resize_pane(ViewId(2), ResizeDirection::Right, 0.1));
        let after = layout_split_tree(&tree, area, CONSTRAINTS);
        assert_eq!(after.pane_rect(ViewId(1)).unwrap().width, initial_left);
        assert_eq!(after, saturated_layout);
    }

    #[test]
    fn tiny_and_zero_areas_do_not_panic_or_overflow() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Vertical, ViewId(3)));
        for area in [
            ViewRect::new(0, 0, 0, 0),
            ViewRect::new(0, 0, 1, 1),
            ViewRect::new(0, 0, 2, 2),
            ViewRect::new(0, 0, 3, 3),
        ] {
            let layout = layout_split_tree(&tree, area, CONSTRAINTS);
            assert_eq!(layout.panes.len(), 3);
        }
    }

    #[test]
    fn map_and_reconstruct_preserve_structure_ratios_focus_and_zoom() {
        let mut tree = SplitTree::single(ViewId(1));
        assert!(tree.split_focused(SplitAxis::Horizontal, ViewId(2)));
        assert!(tree.split_focused(SplitAxis::Vertical, ViewId(3)));
        assert!(tree.resize_pane(ViewId(1), ResizeDirection::Right, 0.15));
        assert!(tree.focus(ViewId(2)));
        assert!(tree.toggle_zoom());

        let exported = tree.map_nodes(|id| ViewId(id.0 + 10));
        let rebuilt = SplitTree::from_nodes(exported.clone(), ViewId(12), true).unwrap();
        assert_eq!(rebuilt.views(), vec![ViewId(11), ViewId(12), ViewId(13)]);
        assert_eq!(rebuilt.focused(), ViewId(12));
        assert!(rebuilt.is_zoomed());
        assert_eq!(rebuilt.map_nodes(|id| id), exported);

        // Duplicate leaf IDs or missing focus are rejected.
        let dup = SplitTreeNode::Branch {
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            first: Box::new(SplitTreeNode::Leaf(ViewId(1))),
            second: Box::new(SplitTreeNode::Leaf(ViewId(1))),
        };
        assert!(SplitTree::from_nodes(dup, ViewId(1), false).is_none());
        assert!(SplitTree::from_nodes(exported, ViewId(99), false).is_none());

        // Single-leaf tree clears zoom and out-of-range/NaN ratios clamp
        // safely.
        let single =
            SplitTree::from_nodes(SplitTreeNode::Leaf(ViewId(7)), ViewId(7), true).unwrap();
        assert!(!single.is_zoomed());
        let extreme = SplitTreeNode::Branch {
            axis: SplitAxis::Vertical,
            ratio: f32::NAN,
            first: Box::new(SplitTreeNode::Leaf(ViewId(1))),
            second: Box::new(SplitTreeNode::Leaf(ViewId(2))),
        };
        let clamped = SplitTree::from_nodes(extreme, ViewId(1), false).unwrap();
        let SplitTreeNode::Branch { ratio, .. } = clamped.map_nodes(|id| id) else {
            panic!("expected branch");
        };
        assert_eq!(ratio, 0.5);
    }
}
