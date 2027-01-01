use smol_str::SmolStr;
use unicode_segmentation::UnicodeSegmentation;

use super::Overlay;
use super::QueryLine;
use crate::CommandPaletteView;
use crate::PreeditField;
use crate::PreeditState;
use crate::card::CardStyle;
use crate::layout::FrameLayout;

struct PaletteLayout {
    x: f32,
    y: f32,
    width: f32,
    text_cells: usize,
    first_row: usize,
    visible_rows: usize,
    header_padding: usize,
    footer_padding: usize,
}

impl PaletteLayout {
    fn bounds(
        &self,
        cell_h: f32,
    ) -> (f32, f32, f32, f32) {
        let height =
            (self.visible_rows + self.header_padding + self.footer_padding + 1) as f32 * cell_h;
        (self.x, self.y, self.width, height)
    }
}

pub fn command_palette_contains(
    view: &CommandPaletteView,
    cell: (f32, f32),
    surface: (f32, f32),
    tab_bar_h: f32,
    (x, y): (f32, f32),
) -> bool {
    palette_layout(view, cell, surface, tab_bar_h)
        .is_some_and(|panel| crate::layout::point_in_rect(x, y, panel.bounds(cell.1)))
}

pub fn command_palette_row_at(
    view: &CommandPaletteView,
    cell: (f32, f32),
    surface: (f32, f32),
    tab_bar_h: f32,
    (x, y): (f32, f32),
) -> Option<usize> {
    let panel = palette_layout(view, cell, surface, tab_bar_h)?;
    let rows_y = panel.y + (panel.header_padding + 1) as f32 * cell.1;
    crate::layout::point_in_rect(
        x,
        y,
        (
            panel.x,
            rows_y,
            panel.width,
            panel.visible_rows as f32 * cell.1,
        ),
    )
    .then(|| panel.first_row + ((y - rows_y) / cell.1) as usize)
}

pub fn command_palette_can_accept(
    view: &CommandPaletteView,
    cell: (f32, f32),
    surface: (f32, f32),
    tab_bar_h: f32,
) -> bool {
    palette_layout(view, cell, surface, tab_bar_h)
        .is_some_and(|panel| panel.visible_rows > 0 && panel.text_cells > 0)
}

pub fn command_palette_row_truncated(
    view: &CommandPaletteView,
    cell: (f32, f32),
    surface: (f32, f32),
    tab_bar_h: f32,
    row: usize,
) -> bool {
    let Some(label) = view.labels.get(row) else {
        return false;
    };
    let Some(panel) = palette_layout(view, cell, surface, tab_bar_h) else {
        return true;
    };
    let display_cols: usize = label
        .graphemes(true)
        .map(crate::text::reserved_columns)
        .sum();
    display_cols > panel.text_cells
}

fn palette_layout(
    palette_view: &CommandPaletteView,
    (cell_w, cell_h): (f32, f32),
    (surface_w, surface_h): (f32, f32),
    tab_bar_h: f32,
) -> Option<PaletteLayout> {
    if cell_w <= 0.0 || cell_h <= 0.0 || surface_w < cell_w || surface_h < tab_bar_h + cell_h {
        return None;
    }
    let surface_cols = (surface_w / cell_w).floor().max(1.0) as usize;
    let max_label_cells = palette_view
        .labels
        .iter()
        .chain([&palette_view.query])
        .map(|label| {
            label
                .graphemes(true)
                .take(62)
                .map(crate::text::reserved_columns)
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    let width_cells = (max_label_cells + 2).clamp(28, 64).min(surface_cols);
    let width = width_cells as f32 * cell_w;
    let x = ((surface_w - width) * 0.5).floor().max(0.0);
    let total_rows = ((surface_h - tab_bar_h) / cell_h).floor() as usize;
    let top_margin = total_rows.saturating_sub(4).min(3);
    let available_rows = total_rows - top_margin;
    let header_padding = usize::from(available_rows >= 3);
    let footer_padding = usize::from(available_rows >= 4);
    let y = tab_bar_h + top_margin as f32 * cell_h;
    let visible_rows = palette_view
        .labels
        .len()
        .min(available_rows - 1 - header_padding - footer_padding);
    let selected = palette_view
        .selected
        .min(palette_view.labels.len().saturating_sub(1));
    let first_row = (selected + 1)
        .saturating_sub(visible_rows)
        .min(palette_view.labels.len().saturating_sub(visible_rows));
    Some(PaletteLayout {
        x,
        y,
        width,
        text_cells: if width_cells > 2 {
            width_cells - 2
        } else {
            width_cells
        },
        first_row,
        visible_rows,
        header_padding,
        footer_padding,
    })
}

fn action_label_cells(
    fonts: &mut font41::FontSystem,
    label: &str,
    cols: usize,
) -> Vec<SmolStr> {
    let whole = super::cells(fonts, label, cols);
    if whole.iter().map(|cell| cell.len()).sum::<usize>() == label.len() {
        return whole;
    }

    // The distinguishing part may be two words, such as "New Window".
    let ellipsis = "\u{2026}";
    let width = super::columns(fonts, ellipsis);
    let Some(budget) = cols.checked_sub(width).filter(|&budget| budget > 0) else {
        return whole;
    };
    let balanced_prefix = budget / 2;
    let suffix_limit = budget - (budget / 5).max(1);
    let prefix_budget = label
        .rmatch_indices(' ')
        .nth(1)
        .map(|(index, _)| {
            label[index + 1..]
                .graphemes(true)
                .map(|grapheme| super::columns(fonts, grapheme))
                .sum::<usize>()
        })
        .filter(|&suffix_cols| suffix_cols <= suffix_limit)
        .map_or(balanced_prefix, |suffix_cols| {
            balanced_prefix.min(budget - suffix_cols)
        });
    let mut prefix = super::cells(fonts, label, prefix_budget);
    let (suffix, suffix_cols) = super::trailing_columns(fonts, label, budget - prefix.len());
    prefix.extend(super::cells(fonts, ellipsis, width));
    prefix.extend(super::cells(fonts, suffix, suffix_cols));
    prefix
}

pub fn command_palette(
    palette_view: &CommandPaletteView,
    layout: &FrameLayout,
    style: &CardStyle,
    surface: (f32, f32),
    preedit: Option<&PreeditState>,
    fonts: &mut font41::FontSystem,
) -> Overlay {
    let mut overlay = Overlay::default();
    let Some(panel) = palette_layout(
        palette_view,
        (layout.cell_w, layout.cell_h),
        surface,
        layout.tab_bar_h,
    ) else {
        return overlay;
    };
    let PaletteLayout {
        x: panel_x,
        y: panel_y,
        width: panel_w,
        text_cells,
        first_row,
        visible_rows,
        header_padding,
        ..
    } = panel;

    let selected = palette_view
        .selected
        .min(palette_view.labels.len().saturating_sub(1));
    let query_y = panel_y + header_padding as f32 * layout.cell_h;
    let text_x = panel_x
        + if panel_w > 2.0 * layout.cell_w {
            layout.cell_w
        } else {
            0.0
        };

    let text_fg = style.text;
    overlay.card(panel.bounds(layout.cell_h), style);
    overlay.item(
        (panel_x, query_y, panel_w, layout.cell_h),
        style,
        style.control,
    );

    if palette_view.show_cursor {
        QueryLine {
            x: text_x,
            y: query_y,
            right: panel_x + panel_w,
            cols: text_cells,
        }
        .paint(
            &mut overlay,
            &palette_view.query,
            preedit.filter(|state| state.field == PreeditField::CommandPalette),
            layout,
            text_fg,
            fonts,
        );
    } else {
        overlay.label(
            super::cells(fonts, &palette_view.query, text_cells),
            text_x,
            query_y,
            text_fg,
        );
    }

    for (visible_idx, (item_idx, label)) in palette_view
        .labels
        .iter()
        .enumerate()
        .skip(first_row)
        .take(visible_rows)
        .enumerate()
    {
        let row_y = query_y + (visible_idx + 1) as f32 * layout.cell_h;
        if item_idx == selected {
            overlay.item(
                (panel_x, row_y, panel_w, layout.cell_h),
                style,
                style.highlight,
            );
        }

        overlay.label(
            action_label_cells(fonts, label, text_cells),
            text_x,
            row_y,
            text_fg,
        );
    }
    overlay
}

#[cfg(test)]
mod tests {
    use config41::keybindings::Action;

    use super::*;

    #[test]
    fn osc_default_colors_cannot_hide_the_palette_controls() {
        use palette::Srgb;
        use palette::color_difference::Wcag21RelativeContrast;
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]10;#646464\x07\x1b]11;#646464\x07");
        let (_, output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.output_buffer();
        assert_eq!(snap.palette.fg, Srgb::new(100, 100, 100));
        assert_eq!(snap.palette.fg, snap.palette.bg);

        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let layout = FrameLayout::new(&fonts, 0, true, 320);
        let style = CardStyle::new(&snap.palette, layout.cell_h);
        let overlays = crate::Overlays {
            dialog: Some(crate::Dialog::Palette(std::sync::Arc::new(
                CommandPaletteView {
                    query: "Open".into(),
                    labels: vec!["Open tab".into(), "Open window".into()],
                    selected: 1,
                    show_cursor: true,
                },
            ))),
            ..Default::default()
        };
        let overlay = overlays
            .resolve()
            .dialog_overlay(&layout, &style, (900.0, 320.0), &mut fonts)
            .unwrap();
        let backgrounds = [style.control, style.surface, style.highlight];
        assert_eq!(overlay.labels.len(), backgrounds.len());
        for (label, bg) in overlay.labels.iter().zip(backgrounds) {
            let text: Srgb<f32> = label.color.into_format();
            assert!(text.has_min_contrast_text(bg.into_format()));
        }
        assert_ne!(style.highlight, style.surface);
        let selected = &overlay.labels[2];
        assert!(overlay.rects.iter().any(|paint| {
            paint.color == style.highlight
                && paint.rect.1 > selected.y
                && paint.rect.1 < selected.y + layout.cell_h
        }));
    }

    #[test]
    fn long_paths_show_their_distinct_endings_in_the_query() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let layout = FrameLayout::new(&fonts, 0, true, 320);
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        for ending in ["-one", "\u{754c}-two"] {
            let view = CommandPaletteView {
                query: format!("Open new tab in dir: /{}{}", "x".repeat(96), ending),
                labels: vec!["Open new tab in dir:".into()],
                selected: 0,
                show_cursor: true,
            };
            let overlay = command_palette(&view, &layout, &style, (900.0, 320.0), None, &mut fonts);
            assert!(overlay.labels[0].cells.concat().ends_with(ending));
        }
    }

    #[test]
    fn wide_query_and_labels_respect_the_panel_columns() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let layout = FrameLayout::new(&fonts, 0, true, 320);
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let view = CommandPaletteView {
            query: "\u{754c}".into(),
            labels: vec!["\u{754c}".repeat(10)],
            selected: 0,
            show_cursor: true,
        };
        let overlay = command_palette(
            &view,
            &layout,
            &style,
            (7.0 * layout.cell_w, 320.0),
            None,
            &mut fonts,
        );
        let query = &overlay.labels[0];
        assert_eq!(query.cells.len(), 2);
        let caret_x = query.x + 2.0 * layout.cell_w;
        assert!(overlay.rects.iter().any(|paint| {
            paint.rect.0 == caret_x && paint.rect.1 == query.y + 2.0 && paint.rect.2 == 1.0
        }));
        let label = &overlay.labels[1].cells;
        assert!(label.len() <= 5);
        assert!(label.concat().contains('\u{2026}'));
    }

    #[test]
    fn narrow_palette_shows_each_log_level() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let layout = FrameLayout::new(&fonts, 0, true, 320);
        let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
        let labels = Action::command_palette_actions()
            .into_iter()
            .filter(|action| matches!(action, Action::SetLogLevel(_)))
            .map(|action| action.palette_label().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), 6);
        let view = CommandPaletteView {
            query: "Set log level".into(),
            labels,
            selected: 5,
            show_cursor: true,
        };
        let overlay = command_palette(
            &view,
            &layout,
            &style,
            (18.0 * layout.cell_w, 320.0),
            None,
            &mut fonts,
        );
        assert_eq!(overlay.labels.len(), 7);
        for (row, full_label) in overlay.labels[1..].iter().zip(&view.labels) {
            assert!(row.cells.len() <= 16);
            assert!(
                row.cells
                    .concat()
                    .ends_with(full_label.split(' ').next_back().unwrap())
            );
        }
    }

    #[test]
    fn narrow_palette_distinguishes_the_move_tab_actions() {
        let mut fonts = font41::FontSystem::embedded(18.0, 1);
        let view = CommandPaletteView {
            query: "Move Tab".into(),
            labels: [Action::MoveTabToNewWindow, Action::MoveTabToWindow]
                .map(|action| action.palette_label().to_owned())
                .to_vec(),
            selected: 0,
            show_cursor: true,
        };
        for (cell_width, ellipsis_width) in [(10, 1), (5, 2)] {
            fonts
                .set_cell_dimensions(cell_width, fonts.cell_height())
                .unwrap();
            assert_eq!(
                super::super::columns(&mut fonts, "\u{2026}"),
                ellipsis_width
            );
            let layout = FrameLayout::new(&fonts, 0, true, 320);
            let style = CardStyle::new(&config41::ColorPalette::default(), layout.cell_h);
            let overlay = command_palette(
                &view,
                &layout,
                &style,
                (16.0 * layout.cell_w, 320.0),
                None,
                &mut fonts,
            );
            let new_window = &overlay.labels[1].cells;
            let existing_window = &overlay.labels[2].cells;
            assert!(new_window.len() <= 14);
            assert!(existing_window.len() <= 14);
            assert!(new_window.concat().ends_with("New Window"));
            assert!(existing_window.concat().ends_with("to Window"));
        }
    }

    #[test]
    fn clicking_a_scrolled_picker_selects_the_visible_window() {
        let view = CommandPaletteView {
            query: "Move Tab to Window".into(),
            labels: (1..=8).map(|id| format!("Window {id}")).collect(),
            selected: 5,
            show_cursor: false,
        };
        let row_at =
            |x, y| command_palette_row_at(&view, (10.0, 20.0), (400.0, 190.0), 30.0, (x, y));
        assert_eq!(row_at(200.0, 140.0), Some(4));
        assert_eq!(row_at(200.0, 160.0), Some(5));
        assert_eq!(row_at(58.0, 160.0), None);
        assert_eq!(row_at(200.0, 180.0), None);
    }

    #[test]
    fn short_palette_keeps_the_selected_row_visible_and_clickable() {
        let view = CommandPaletteView {
            query: "Open".into(),
            labels: (0..9).map(|i| format!("Open option {i}")).collect(),
            selected: 7,
            show_cursor: true,
        };
        let cell = (10.0, 20.0);
        let bar = 20.0;
        for rows in [3.0, 6.0] {
            let surface = (400.0, bar + rows * cell.1);
            let panel = palette_layout(&view, cell, surface, bar).unwrap();
            let y = panel.y
                + (panel.header_padding + 1 + view.selected - panel.first_row) as f32 * cell.1;
            assert!(command_palette_can_accept(&view, cell, surface, bar));
            assert_eq!(
                command_palette_row_at(&view, cell, surface, bar, (200.0, y)),
                Some(7)
            );
        }
        assert!(!command_palette_can_accept(&view, cell, (400.0, 40.0), bar));
    }
}
