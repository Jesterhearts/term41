use super::TabId;

/// Number of cell widths reserved for each window control button.
pub(crate) const BUTTON_CELLS: f32 = 3.0;

/// Total width of the window control buttons in cell widths.
pub(crate) const BUTTONS_REGION_CELLS: f32 = BUTTON_CELLS * 3.0;

/// Minimum draggable space between the new tab button and window controls.
pub(crate) const MIN_TITLEBAR_DRAG_CELLS: f32 = BUTTON_CELLS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabBarHover {
    Tab(usize),
    NewTab,
    Minimize,
    Maximize,
    Close,
}

pub struct TabMenuItem {
    pub label: &'static str,
    pub action: TabMenuAction,
}

#[derive(Clone, Copy)]
pub enum TabMenuAction {
    NewTabToRight,
    CloseTab,
    CloseOtherTabs,
    MoveTabToNewWindow,
}

pub const TAB_MENU_ITEMS: &[TabMenuItem] = &[
    TabMenuItem {
        label: "New tab to the right",
        action: TabMenuAction::NewTabToRight,
    },
    TabMenuItem {
        label: "Close tab",
        action: TabMenuAction::CloseTab,
    },
    TabMenuItem {
        label: "Close others",
        action: TabMenuAction::CloseOtherTabs,
    },
    TabMenuItem {
        label: "Move Tab to New Window",
        action: TabMenuAction::MoveTabToNewWindow,
    },
];

pub const TAB_MENU_WIDTH_CELLS: f32 = 24.0;
const MENU_MARGIN_CELLS: f32 = 0.5;

type Rect = (f32, f32, f32, f32);

/// Shared pixel-aligned geometry for floating popup menus (`TabMenuLayout` and
/// `GutterPopupLayout`), keeping clamping, row slicing, hit testing, and
/// overlay construction in one place.
pub(crate) struct PopupMenuGeometry {
    bounds: Rect,
    cell_w: f32,
    surface_w: f32,
    total_rows: usize,
}

impl PopupMenuGeometry {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        anchor: (f32, f32),
        min_x: f32,
        width: f32,
        total_rows: usize,
        (cell_w, cell_h): (f32, f32),
        tab_bar_h: f32,
        (window_w, window_h): (f32, f32),
    ) -> Self {
        let (y, height) = fit_menu_rows(anchor.1, tab_bar_h, window_h, cell_h, total_rows);
        // Card painting rounds the edges to pixels. Snap the anchor once so
        // text placement and hit testing use the same edges as the card.
        let max_x = (window_w - width).max(min_x);
        let x = anchor.0.max(min_x).min(max_x).round();
        Self {
            bounds: (x, y, width, height),
            cell_w,
            surface_w: window_w,
            total_rows,
        }
    }

    pub(crate) fn bounds(&self) -> Rect {
        self.bounds
    }

    pub(crate) fn text_x(&self) -> f32 {
        self.bounds.0 + self.cell_w * MENU_MARGIN_CELLS
    }

    pub(crate) fn row_bounds(
        &self,
        index: usize,
    ) -> Rect {
        menu_row_bounds(self.bounds, self.total_rows, index)
    }

    pub(crate) fn item_rows<'b, T>(
        &self,
        header_rows: usize,
        items: &'b [T],
    ) -> impl Iterator<Item = (&'b T, Rect)> + 'b {
        let bounds = self.bounds;
        let total_rows = self.total_rows;
        items
            .iter()
            .enumerate()
            .map(move |(idx, item)| (item, menu_row_bounds(bounds, total_rows, header_rows + idx)))
    }

    pub(crate) fn item_at<T, A>(
        &self,
        header_rows: usize,
        items: &[T],
        (x, y): (f32, f32),
        action: impl Fn(&T) -> A,
    ) -> Option<(A, usize)> {
        self.item_rows(header_rows, items)
            .enumerate()
            .find_map(|(idx, (item, bounds))| {
                crate::layout::point_in_rect(x, y, bounds).then(|| (action(item), idx))
            })
    }

    pub(crate) fn to_overlay<'a>(
        &self,
        rows: impl Iterator<Item = (&'a str, Rect, palette::Srgb<u8>, bool)>,
        style: &crate::card::CardStyle,
        fonts: &mut font41::FontSystem,
    ) -> crate::overlay::Overlay {
        crate::overlay::menu_overlay(
            self.bounds,
            self.text_x(),
            (self.cell_w, self.surface_w),
            rows,
            style,
            fonts,
        )
    }
}

/// Pixel-aligned bounds shared by tab menu painting and pointer hit testing.
pub struct TabMenuLayout {
    menu: PopupMenuGeometry,
}

pub struct TabMenuPaintRow {
    pub bounds: Rect,
    pub label: &'static str,
    pub highlighted: bool,
}

impl TabMenuLayout {
    /// Cell dimensions and the tab bar height are in whole window pixels.
    pub fn new(
        anchor_x: f32,
        cell: (f32, f32),
        tab_bar_h: f32,
        window: (f32, f32),
    ) -> Self {
        let width = cell.0 * TAB_MENU_WIDTH_CELLS;
        Self {
            menu: PopupMenuGeometry::new(
                (anchor_x, tab_bar_h),
                0.0,
                width,
                TAB_MENU_ITEMS.len(),
                cell,
                tab_bar_h,
                window,
            ),
        }
    }

    pub fn bounds(&self) -> Rect {
        self.menu.bounds()
    }

    pub fn text_x(&self) -> f32 {
        self.menu.text_x()
    }

    pub fn item_rows(&self) -> impl Iterator<Item = (&'static TabMenuItem, Rect)> + '_ {
        self.menu.item_rows(0, TAB_MENU_ITEMS)
    }

    /// Return the visible labels and highlights in hit-test order.
    pub fn paint_rows(
        &self,
        hovered_item: Option<usize>,
    ) -> impl Iterator<Item = TabMenuPaintRow> + '_ {
        self.item_rows()
            .enumerate()
            .map(move |(idx, (item, bounds))| TabMenuPaintRow {
                bounds,
                label: item.label,
                highlighted: hovered_item == Some(idx),
            })
    }

    pub fn to_overlay(
        &self,
        hovered_item: Option<usize>,
        style: &crate::card::CardStyle,
        fonts: &mut font41::FontSystem,
    ) -> crate::overlay::Overlay {
        self.menu.to_overlay(
            self.paint_rows(hovered_item)
                .map(|row| (row.label, row.bounds, style.text, row.highlighted)),
            style,
            fonts,
        )
    }

    /// Find the action and hover index within the menu's half-open row bounds.
    pub fn item_at(
        &self,
        pos: (f32, f32),
    ) -> Option<(TabMenuAction, usize)> {
        self.menu
            .item_at(0, TAB_MENU_ITEMS, pos, |item| item.action)
    }
}

fn fit_menu_rows(
    anchor_y: f32,
    tab_bar_h: f32,
    window_h: f32,
    cell_h: f32,
    rows: usize,
) -> (f32, f32) {
    let height = (rows as f32 * cell_h).min(window_h);
    let max_y = window_h - height;
    // Use space in the tab bar before reducing the height of each action.
    let y = anchor_y.max(tab_bar_h).min(max_y).round();
    (y, height)
}

fn menu_row_bounds(
    (x, y, width, height): Rect,
    rows: usize,
    index: usize,
) -> Rect {
    let row_h = height / rows as f32;
    let edge = |index| {
        let offset = index as f32 * row_h;
        // Match card painting without losing any fractional space when the
        // entire window has fewer pixels than there are actions.
        if row_h >= 1.0 { offset.round() } else { offset }
    };
    let top = edge(index);
    (x, y + top, width, edge(index + 1) - top)
}

/// The content and placement of a tab in the title bar.
pub struct TabInfo<'a> {
    pub label: &'a str,
    pub active: bool,
    pub activity: Option<&'a terminal41::TabActivity>,
    /// Left edge in window pixels while the pointer is dragging the tab.
    pub drag_left: Option<f32>,
}

/// A tab bar entry occupies one slot, including a reserved drop position.
pub enum TabBarEntry<'a> {
    Tab(TabInfo<'a>),
    DropSlot,
}

/// State of the tab context popup while it is open.
#[derive(Clone)]
pub struct TabContextMenu {
    pub tab_id: TabId,
    /// Pixel position where the popup was opened.
    pub x: f32,
    pub hovered_item: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_anchor_uses_the_painted_edges_for_hits() {
        let layout = TabMenuLayout::new(20.75, (8.0, 16.0), 24.0, (400.0, 100.0));
        assert_eq!(layout.bounds(), (21.0, 24.0, 192.0, 64.0));
        assert_eq!(layout.text_x(), 25.0);
        assert!(layout.item_at((20.875, 32.0)).is_none());
        assert!(layout.item_at((21.0, 23.875)).is_none());
        assert!(matches!(
            layout.item_at((21.0, 39.875)),
            Some((TabMenuAction::NewTabToRight, 0))
        ));
        assert!(matches!(
            layout.item_at((212.875, 40.0)),
            Some((TabMenuAction::CloseTab, 1))
        ));
        assert!(layout.item_at((213.0, 40.0)).is_none());
        assert!(layout.item_at((21.0, 88.0)).is_none());
    }

    #[test]
    fn menu_shifts_left_to_fit_when_possible() {
        let layout = TabMenuLayout::new(200.75, (8.0, 16.0), 24.0, (300.0, 100.0));
        assert_eq!(layout.bounds(), (108.0, 24.0, 192.0, 64.0));

        let narrow = TabMenuLayout::new(50.75, (8.0, 16.0), 24.0, (100.0, 100.0));
        assert_eq!(narrow.bounds(), (0.0, 24.0, 192.0, 64.0));
    }

    #[test]
    fn short_window_keeps_every_menu_row_in_bounds() {
        for height in [80.0, 64.0, 47.0, 16.0] {
            let layout = TabMenuLayout::new(20.75, (8.0, 16.0), 24.0, (400.0, height));
            for (index, row) in layout.paint_rows(None).enumerate() {
                let (x, y, _, row_h) = row.bounds;
                assert!(y >= 0.0 && y + row_h <= height);
                assert_eq!(y.fract(), 0.0);
                assert_eq!(layout.item_at((x, y + row_h / 2.0)).unwrap().1, index);
            }
            assert!(layout.item_at((21.0, height)).is_none());
        }
    }

    #[test]
    fn paint_rows_highlight_the_hit_item() {
        let layout = TabMenuLayout::new(20.75, (8.0, 16.0), 24.0, (400.0, 100.0));
        let (_, hovered_item) = layout.item_at((21.0, 40.0)).unwrap();
        let rows: Vec<_> = layout
            .paint_rows(Some(hovered_item))
            .map(|row| (row.label, row.bounds, row.highlighted))
            .collect();
        assert_eq!(
            rows,
            [
                ("New tab to the right", (21.0, 24.0, 192.0, 16.0), false),
                ("Close tab", (21.0, 40.0, 192.0, 16.0), true),
                ("Close others", (21.0, 56.0, 192.0, 16.0), false),
                ("Move Tab to New Window", (21.0, 72.0, 192.0, 16.0), false),
            ]
        );
    }

    #[test]
    fn narrow_menu_labels_fit_between_margins() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let layout = TabMenuLayout::new(0.0, (8.0, 16.0), 0.0, (32.0, 120.0));
        let style = crate::card::CardStyle::consent(16.0);
        let overlay = layout.to_overlay(None, &style, &mut fonts);
        assert!(overlay.labels.iter().all(|label| label.cells.len() <= 3));
    }
}
