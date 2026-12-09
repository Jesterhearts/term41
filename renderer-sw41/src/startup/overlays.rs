use std::collections::HashMap;
use std::sync::Arc;

use config41::ColorPalette;
use font41::FontSystem;
use font41::RasterizedGlyph;
use font41::attrs::CellAttrs;
use renderer41::Overlays;
use renderer41::PreeditState;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::overlay::Overlay;
use renderer41::overlay::{
    self,
};
use terminal41::TermSnapshot;

use super::StartupGlyphKey;
use super::blit_glyph;
use super::cached_glyph;
use super::paint_card_spans;

pub(super) struct OverlayPainter<'a> {
    pub font_system: &'a mut FontSystem,
    pub glyph_cache: &'a mut HashMap<StartupGlyphKey, Arc<RasterizedGlyph>>,
    pub buffer: &'a mut [u32],
    pub width: usize,
    pub height: usize,
}

impl OverlayPainter<'_> {
    pub(super) fn paint_terminal(
        &mut self,
        snap: &TermSnapshot,
        layout: &FrameLayout,
        preedit: Option<&PreeditState>,
    ) {
        self.paint(overlay::search_bar(snap, layout, self.width as f32), layout);
        if !snap.search_active
            && let Some(preedit) = preedit
        {
            self.paint(overlay::preedit(snap, preedit, layout), layout);
        }
    }

    pub(super) fn paint_popups(
        &mut self,
        overlays: &Overlays,
        layout: &FrameLayout,
        palette: &ColorPalette,
    ) {
        let style = CardStyle::new(palette, layout.cell_h);
        let size = (self.width as f32, self.height as f32);
        if let Some(popup) = &overlays.recording_popup {
            self.paint(
                overlay::recording_popup(popup, layout, &style, size),
                layout,
            );
        }
    }

    pub(super) fn paint_top(
        &mut self,
        overlays: &Overlays,
        layout: &FrameLayout,
        palette: &ColorPalette,
    ) {
        let style = CardStyle::new(palette, layout.cell_h);
        let size = (self.width as f32, self.height as f32);
        if let Some(toast) = &overlays.toast {
            self.paint(overlay::toast(toast, layout, &style, size), layout);
        }
        if let Some(palette) = &overlays.command_palette
            && overlays.history_confirmation.is_none()
        {
            self.paint(
                overlay::command_palette(palette, layout, &style, size),
                layout,
            );
        }
        if let Some(history) = &overlays.history_deletion
            && overlays.history_confirmation.is_none()
        {
            self.paint(
                overlay::history_deletion(history, layout, &style, size),
                layout,
            );
        }
        if let Some(modal) = &overlays.permission_modal {
            self.paint(
                overlay::permission_modal(modal, layout, &style, size),
                layout,
            );
        } else if let Some(modal) = &overlays.history_confirmation {
            self.paint(
                overlay::history_confirmation_modal(modal, layout, &style, size),
                layout,
            );
        }
    }

    pub(super) fn paint(
        &mut self,
        overlay: Overlay,
        layout: &FrameLayout,
    ) {
        paint_card_spans(self.buffer, self.width, self.height, overlay.rects);
        for label in overlay.labels {
            let attrs = vec![CellAttrs::default(); label.cells.len()];
            let glyphs = self.font_system.shape_row(&label.cells, &attrs);
            for glyph in glyphs {
                let raster = cached_glyph(
                    self.glyph_cache,
                    self.font_system,
                    glyph.font_index,
                    glyph.glyph_id,
                    glyph.cells_wide,
                    false,
                    None,
                    [label.color.red, label.color.green, label.color.blue],
                );
                let x = label.x
                    + glyph.col as f32 * layout.cell_w
                    + raster.bearing_x as f32
                    + glyph.x_offset;
                let y = label.y + layout.baseline - raster.bearing_y as f32 - glyph.y_offset;
                let y = if label.round_y_up {
                    y.ceil()
                } else {
                    y.floor()
                };
                blit_glyph(
                    self.buffer,
                    self.width,
                    self.height,
                    x.floor() as i32,
                    y as i32,
                    &raster,
                    label.color,
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn software_toast_paints_the_truncated_wide_path() {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let mut glyph_cache = HashMap::new();
    let (width, height) = (56, 120);
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 12.0,
        gutter_px: 0.0,
        tab_bar_h: 24.0,
        block_y_offset: 0.0,
    };
    let mut paint = |text| {
        let mut buffer = vec![0; width * height];
        OverlayPainter {
            font_system: &mut fonts,
            glyph_cache: &mut glyph_cache,
            buffer: &mut buffer,
            width,
            height,
        }
        .paint_top(
            &Overlays {
                toast: Some(renderer41::Toast { text }),
                ..Default::default()
            },
            &layout,
            &ColorPalette::default(),
        );
        buffer
    };
    let pixels = paint(format!("/{}.rec", "\u{754c}".repeat(24)));
    assert!(pixels.iter().any(|&pixel| pixel != 0));
    assert_eq!(pixels, paint("/\u{754c}\u{2026}".to_owned()));
}

#[cfg(test)]
mod tests {
    use renderer41::PermissionChoice;
    use renderer41::PermissionModal;
    use renderer41::permissions::permission_button_layout;

    use super::*;

    #[test]
    fn close_confirmation_hides_the_history_deletion_list() {
        let mut fonts = FontSystem::new(None, 18.0, 4);
        let (width, height) = (800, 600);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let palette = ColorPalette::default();
        let mut overlays = Overlays {
            history_confirmation: Some(renderer41::HistoryConfirmationModal {
                title: "Close 2 terminal sessions?".into(),
                message: "Enter closes this window and its sessions. Escape cancels.".into(),
            }),
            ..Overlays::default()
        };
        let mut paint = |overlays: &Overlays| {
            let mut buffer = vec![0; width * height];
            OverlayPainter {
                font_system: &mut fonts,
                glyph_cache: &mut HashMap::new(),
                buffer: &mut buffer,
                width,
                height,
            }
            .paint_top(overlays, &layout, &palette);
            buffer
        };
        let confirmation = paint(&overlays);
        assert!(confirmation.iter().any(|&pixel| pixel != 0));
        overlays.history_deletion = Some(renderer41::HistoryDeletionView {
            query: String::new(),
            rows: vec![Some(renderer41::HistoryDeletionRow {
                command: "echo a command".into(),
                cwd: "/tmp".into(),
            })],
            scroll: 0,
        });
        assert_eq!(paint(&overlays), confirmation);
    }

    #[test]
    fn permission_prompt_paints_buttons_in_their_hit_regions() {
        let mut font_system = FontSystem::new(None, 18.0, 4);
        let (width, height) = (800, 600);
        let layout = FrameLayout::new(&font_system, 0, true, height as u32);
        let mut buffer = vec![0; width * height];
        let palette = ColorPalette::default();
        let style = CardStyle::new(&palette, layout.cell_h);
        let modal = PermissionModal {
            feature: "the clipboard".to_owned(),
            hovered: Some(PermissionChoice::Allow),
        };
        let buttons = permission_button_layout(
            &modal.feature,
            layout.cell_w,
            layout.cell_h,
            width as f32,
            height as f32,
            layout.tab_bar_h,
        );
        let overlays = Overlays {
            permission_modal: Some(modal),
            ..Overlays::default()
        };
        OverlayPainter {
            font_system: &mut font_system,
            glyph_cache: &mut HashMap::new(),
            buffer: &mut buffer,
            width,
            height,
        }
        .paint_top(&overlays, &layout, &palette);

        let fill = |(x, y, w, h): (f32, f32, f32, f32)| {
            // Sample past the label, inside the control.
            let x = (x + w - layout.cell_w * 0.5).round() as usize;
            let y = (y + h * 0.5).round() as usize;
            buffer[y * width + x]
        };
        assert_eq!(fill(buttons.yes), super::super::pack_rgb(style.highlight));
        assert_eq!(fill(buttons.no), super::super::pack_rgb(style.control));
    }
}
