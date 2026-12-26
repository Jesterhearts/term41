use std::sync::Arc;

use palette::Srgb;
use terminal41::prompt::CommandBlockCommand;
use unicode_segmentation::UnicodeSegmentation;

use crate::card::CardStyle;
use crate::tab_ui::fit_menu_rows;
use crate::tab_ui::menu_row_bounds;
use crate::text::reserved_columns;

pub struct GutterMenuItem {
    pub label: &'static str,
    pub action: GutterMenuAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterMenuAction {
    Rerun,
    Copy(GutterCopyAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterCopyAction {
    Command,
    CommandAndOutput,
    Output,
}

pub const GUTTER_MENU_ITEMS: &[GutterMenuItem] = &[
    GutterMenuItem {
        label: "Rerun",
        action: GutterMenuAction::Rerun,
    },
    GutterMenuItem {
        label: "Copy command",
        action: GutterMenuAction::Copy(GutterCopyAction::Command),
    },
    GutterMenuItem {
        label: "Copy cmd+output",
        action: GutterMenuAction::Copy(GutterCopyAction::CommandAndOutput),
    },
    GutterMenuItem {
        label: "Copy output",
        action: GutterMenuAction::Copy(GutterCopyAction::Output),
    },
];

pub const POPUP_WIDTH_CELLS: f32 = 20.0;

/// Text captured from the clicked block before its document rows can move.
#[derive(Clone, Default)]
pub struct GutterPopupText {
    /// Only the authenticated, visible snapshot may be previewed and pasted.
    pub rerun: Option<String>,
    pub command: Option<CommandBlockCommand>,
    pub command_and_output: Option<String>,
    pub output: Option<String>,
}

/// State of the gutter popup while it is open.
#[derive(Clone)]
pub struct GutterPopup {
    pub view_id: view41::ViewId,
    pub text: Arc<GutterPopupText>,
    /// Mouse X position where the popup was opened, in window pixels.
    pub anchor_x: f32,
    /// Mouse Y position where the popup was opened, in window pixels.
    pub anchor_y: f32,
    /// Duration formatted as a human-readable string, if available.
    pub duration_text: Option<String>,
    /// Currently hovered menu-item index (0..GUTTER_MENU_ITEMS.len()).
    pub hovered_item: Option<usize>,
}

type Rect = (f32, f32, f32, f32);

pub struct GutterPopupLayout<'a> {
    popup: &'a GutterPopup,
    bounds: Rect,
    cell_w: f32,
    surface_w: f32,
    header_rows: usize,
    preview: Vec<&'a str>,
    items: &'static [GutterMenuItem],
}

pub struct GutterPopupPaintRow<'a> {
    pub bounds: Rect,
    pub label: &'a str,
    pub text_color: Srgb<u8>,
    pub highlighted: bool,
}

impl<'a> GutterPopupLayout<'a> {
    pub fn new(
        popup: &'a GutterPopup,
        (cell_w, cell_h): (f32, f32),
        tab_bar_h: f32,
        gutter_w: f32,
        (window_w, window_h): (f32, f32),
    ) -> Self {
        // Never offer a paste with a clipped preview. Keep hard line breaks
        // distinct by giving each logical line its own row.
        let available = window_h - tab_bar_h;
        let mut preview = Vec::new();
        let mut width = cell_w * POPUP_WIDTH_CELLS;
        if let Some(text) = popup.text.rerun.as_deref() {
            let mut columns = 0;
            for line in text.split('\n') {
                columns = columns.max(line.graphemes(true).map(reserved_columns).sum::<usize>());
                let needed = (columns + 1) as f32 * cell_w;
                let rows = GUTTER_MENU_ITEMS.len() + preview.len() + 1;
                if needed.max(width) > window_w - gutter_w || rows as f32 * cell_h > available {
                    preview.clear();
                    break;
                }
                preview.push(line);
            }
            if !preview.is_empty() {
                width = width.max((columns + 1) as f32 * cell_w);
            }
        }
        let items = &GUTTER_MENU_ITEMS[usize::from(preview.is_empty())..];
        let show_duration = popup.duration_text.is_some()
            && available >= (items.len() + preview.len() + 1) as f32 * cell_h;
        let header_rows = preview.len() + usize::from(show_duration);
        let (y, height) = fit_menu_rows(
            popup.anchor_y,
            tab_bar_h,
            window_h,
            cell_h,
            header_rows + items.len(),
        );
        let max_x = (window_w - width).max(gutter_w);
        let x = (popup.anchor_x + cell_w * 0.5).max(gutter_w).min(max_x);
        Self {
            popup,
            // Match the pixel-aligned card and item backgrounds in both
            // backends.
            bounds: (x.round(), y, width, height),
            cell_w,
            surface_w: window_w,
            header_rows,
            preview,
            items,
        }
    }

    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    pub fn text_x(&self) -> f32 {
        self.bounds.0 + self.cell_w * 0.5
    }

    fn row_bounds(
        &self,
        index: usize,
    ) -> Rect {
        menu_row_bounds(self.bounds, self.header_rows + self.items.len(), index)
    }

    pub fn item_rows(&self) -> impl Iterator<Item = (&'static GutterMenuItem, Rect)> + '_ {
        self.items
            .iter()
            .enumerate()
            .map(move |(idx, item)| (item, self.row_bounds(self.header_rows + idx)))
    }

    /// Paint the duration and command above the actions in hit-test order.
    pub fn paint_rows(
        &self,
        style: &CardStyle,
    ) -> impl Iterator<Item = GutterPopupPaintRow<'a>> + '_ {
        let duration = self
            .popup
            .duration_text
            .as_deref()
            .filter(|_| self.header_rows > self.preview.len())
            .map(|label| (label, self.row_bounds(0), style.muted, false));
        let text_color = style.text;
        let offset = self.header_rows - self.preview.len();
        let preview =
            self.preview.iter().enumerate().map(move |(index, &line)| {
                (line, self.row_bounds(offset + index), text_color, false)
            });
        let hovered_item = self.popup.hovered_item;
        let items = self
            .item_rows()
            .enumerate()
            .map(move |(idx, (item, bounds))| {
                (item.label, bounds, text_color, hovered_item == Some(idx))
            });
        duration.into_iter().chain(preview).chain(items).map(
            move |(label, bounds, text_color, highlighted)| GutterPopupPaintRow {
                bounds,
                label,
                text_color,
                highlighted,
            },
        )
    }

    pub fn to_overlay(
        &self,
        style: &CardStyle,
        fonts: &mut font41::FontSystem,
    ) -> crate::overlay::Overlay {
        crate::overlay::menu_overlay(
            self.bounds,
            self.text_x(),
            (self.cell_w, self.surface_w),
            self.paint_rows(style)
                .map(|row| (row.label, row.bounds, row.text_color, row.highlighted)),
            style,
            fonts,
        )
    }

    /// Find the action and hover index at a window position. The header has no
    /// action.
    pub fn item_at(
        &self,
        (x, y): (f32, f32),
    ) -> Option<(GutterMenuAction, usize)> {
        self.item_rows()
            .enumerate()
            .find_map(|(idx, (item, bounds))| {
                crate::layout::point_in_rect(x, y, bounds).then_some((item.action, idx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rerun_requires_the_entire_preview_to_fit() {
        let popup = GutterPopup {
            view_id: view41::ViewId(1),
            text: Arc::new(GutterPopupText {
                rerun: Some(" echo hello world again \nnext".into()),
                ..Default::default()
            }),
            anchor_x: 3.0,
            anchor_y: 50.0,
            duration_text: Some("5s".into()),
            hovered_item: None,
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), 16.0);
        let layout = |size| GutterPopupLayout::new(&popup, (8.0, 16.0), 24.0, 12.0, size);
        let full = layout((240.0, 120.0));
        let rows: Vec<_> = full.paint_rows(&style).collect();
        assert_eq!(rows[0].label, " echo hello world again ");
        assert_eq!(rows[1].label, "next");
        assert_eq!(rows[2].label, "Rerun");
        assert_eq!(full.item_at((13.0, 25.0)), None);
        assert_eq!(
            full.item_at((13.0, 57.0)),
            Some((GutterMenuAction::Rerun, 0))
        );
        for size in [(240.0, 119.0), (180.0, 140.0)] {
            let clipped = layout(size);
            assert!(
                clipped
                    .item_rows()
                    .all(|(item, _)| item.action != GutterMenuAction::Rerun)
            );
        }
    }

    #[test]
    fn short_window_keeps_actions_visible_at_the_expense_of_the_header() {
        let popup = GutterPopup {
            view_id: view41::ViewId(1),
            text: Default::default(),
            anchor_x: 3.0,
            anchor_y: 50.0,
            duration_text: Some("5s".into()),
            hovered_item: None,
        };
        let style = CardStyle::new(&config41::ColorPalette::default(), 16.0);
        for height in [87.0, 70.0, 47.0, 16.0] {
            let layout = GutterPopupLayout::new(&popup, (8.0, 16.0), 24.0, 12.0, (200.0, height));
            let rows: Vec<_> = layout.paint_rows(&style).collect();
            let copies = &GUTTER_MENU_ITEMS[1..];
            assert_eq!(rows.len(), copies.len());
            for (index, row) in rows.iter().enumerate() {
                let (x, y, _, row_h) = row.bounds;
                assert_eq!(row.label, copies[index].label);
                assert!(y >= 0.0 && y + row_h <= height);
                assert_eq!(
                    layout.item_at((x, y + row_h / 2.0)),
                    Some((copies[index].action, index))
                );
            }
        }
    }

    #[test]
    fn hit_testing_uses_the_visible_action_rows_with_or_without_a_header() {
        for duration in [None, Some("\u{e9}".repeat(20))] {
            let popup = GutterPopup {
                view_id: view41::ViewId(1),
                text: Default::default(),
                anchor_x: 3.0,
                anchor_y: 51.75,
                duration_text: duration,
                hovered_item: Some(1),
            };
            let layout = GutterPopupLayout::new(&popup, (8.0, 16.0), 24.0, 12.0, (200.0, 128.0));
            let (left, top, width, height) = layout.bounds();
            let style = CardStyle::new(&config41::ColorPalette::default(), 16.0);
            let mut paint_rows = layout.paint_rows(&style);
            assert_eq!(left, 12.0);
            if popup.duration_text.is_some() {
                assert_eq!(top, 52.0);
                assert_eq!(layout.item_at((left, top)), None);
                let header = paint_rows.next().expect("duration header");
                assert_eq!(header.bounds, (left, top, width, 16.0));
                assert_eq!(header.label, popup.duration_text.as_deref().unwrap());
                let mut fonts = font41::FontSystem::embedded(16.0, 1);
                let overlay = layout.to_overlay(&style, &mut fonts);
                assert!(overlay.labels[0].cells.len() <= 19);
                assert!(overlay.labels[0].cells.concat().ends_with('\u{2026}'));
                assert_eq!(header.text_color, style.muted);
                assert!(!header.highlighted);
            } else {
                assert_eq!(top, 52.0);
            }
            for (idx, (item, (x, y, w, h))) in layout.item_rows().enumerate() {
                let row = paint_rows.next().expect("action row");
                assert_eq!(row.bounds, (x, y, w, h));
                assert_eq!(row.label, item.label);
                assert_eq!(row.text_color, style.text);
                assert_eq!(row.highlighted, idx == 1);
                assert_eq!(layout.item_at((x, y)), Some((item.action, idx)));
                assert_eq!(
                    layout.item_at((x + w - 1.0, y + h - 1.0)),
                    Some((item.action, idx))
                );
                assert_eq!(layout.item_at((left + width, y)), None);
            }
            assert!(paint_rows.next().is_none());
            assert_eq!(layout.item_at((left, top + height)), None);
        }
    }
}
