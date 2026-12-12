use config41::ColorPalette;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::Overlays;
use renderer41::PreeditState;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::overlay;
use renderer41::overlay::Overlay;
use terminal41::TermSnapshot;

use super::GlyphCache;
use super::blit_glyph;
use super::blit_glyph_region;
use super::cached_glyph;
use super::paint_card_spans;

pub(super) struct OverlayPainter<'a> {
    pub font_system: &'a mut FontSystem,
    pub glyph_cache: &'a mut GlyphCache,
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
    ) -> Option<overlay::ImeAnchor> {
        let overlay = overlay::terminal_overlay(snap, layout, self.width as f32, preedit);
        let anchor = overlay.ime_anchor;
        self.paint(overlay, layout);
        anchor
    }

    pub(super) fn paint_top(
        &mut self,
        overlays: &Overlays,
        layout: &FrameLayout,
        palette: &ColorPalette,
    ) -> Option<Option<overlay::ImeAnchor>> {
        let style = CardStyle::new(palette, layout.cell_h);
        let size = (self.width as f32, self.height as f32);
        if let Some(toast) = &overlays.toast {
            self.paint(overlay::toast(toast, layout, &style, size), layout);
        }
        let anchor = overlay::dialog_query_overlay(
            layout,
            &style,
            size,
            overlays.permission_modal.is_some()
                || overlays.history_confirmation.is_some()
                || overlays.recording_popup.is_some(),
            overlays.command_palette.as_ref(),
            overlays.history_deletion.as_ref(),
            overlays.preedit.as_ref(),
        )
        .map(|dialog| {
            let anchor = dialog.ime_anchor;
            self.paint(dialog, layout);
            anchor
        });
        if let Some(modal) = &overlays.permission_modal {
            self.paint(overlay::permission_modal(modal, layout, size), layout);
        } else if let Some(modal) = &overlays.recording_popup {
            self.paint(
                overlay::recording_popup(modal, layout, &style, size),
                layout,
            );
        } else if let Some(modal) = &overlays.history_confirmation {
            self.paint(
                overlay::history_confirmation_modal(modal, layout, size),
                layout,
            );
        }
        anchor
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
                let offset = layout.baseline - raster.bearing_y as f32 - glyph.y_offset;
                if let Some(band) = overlay.text_band {
                    let x = x.floor();
                    let glyph_w = raster.width as f32;
                    let Some(y) = renderer41::text::overlay_glyph_y(
                        offset,
                        0.0..raster.height as f32,
                        band,
                        self.font_system.cell_height as f32,
                    ) else {
                        continue;
                    };
                    blit_glyph_region(
                        self.buffer,
                        self.width,
                        self.height,
                        (x..x + glyph_w, 0.0..glyph_w),
                        y,
                        &raster,
                        label.color,
                        (0.0, 0.0),
                    );
                } else {
                    let y = label.y + offset;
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
}

#[cfg(test)]
#[test]
fn software_toast_paints_the_truncated_wide_path() {
    let mut fonts = FontSystem::new(None, 16.0, 1);
    let mut glyph_cache = GlyphCache::new();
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
    use renderer41::card::ConsentGeometry;

    use super::*;

    #[test]
    fn modal_ime_underline_is_painted_beside_the_candidate_anchor() {
        use renderer41::PreeditField;

        let mut fonts = FontSystem::new(None, 16.0, 1);
        let (width, height) = (320, 240);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let palette = ColorPalette::default();
        let mut glyph_cache = GlyphCache::new();
        for field in [PreeditField::CommandPalette, PreeditField::HistoryFilter] {
            let mut buffer = vec![0; width * height];
            let overlays = Overlays {
                command_palette: (field == PreeditField::CommandPalette).then(|| {
                    renderer41::CommandPaletteView {
                        query: "query".into(),
                        labels: vec!["Action".into()],
                        selected: 0,
                        show_cursor: true,
                    }
                }),
                history_deletion: (field == PreeditField::HistoryFilter).then(|| {
                    renderer41::HistoryDeletionView {
                        ready: true,
                        query: "query".into(),
                        rows: Default::default(),
                        scroll: 0,
                    }
                }),
                preedit: Some(PreeditState {
                    text: "界".into(),
                    cursor: Some((3, 3)),
                    field,
                }),
                ..Overlays::default()
            };
            let (x, y, _, h) = OverlayPainter {
                font_system: &mut fonts,
                glyph_cache: &mut glyph_cache,
                buffer: &mut buffer,
                width,
                height,
            }
            .paint_top(&overlays, &layout, &palette)
            .flatten()
            .unwrap();
            let pixel = buffer[((y + h) as usize - 1) * width + x as usize - 1];
            assert_eq!(
                pixel,
                super::super::pack_rgb(palette::Srgb::new(180, 180, 220))
            );
        }
    }

    #[test]
    fn close_confirmation_hides_the_history_deletion_list() {
        let mut fonts = FontSystem::new(None, 18.0, 4);
        let (width, height) = (800, 600);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let palette = ColorPalette::default();
        let mut overlays = Overlays {
            history_confirmation: Some(renderer41::HistoryConfirmationModal::new(
                "Close 2 terminal sessions?".into(),
                "Enter closes this window and its sessions. Escape cancels.".into(),
            )),
            ..Overlays::default()
        };
        let mut paint = |overlays: &Overlays| {
            let mut buffer = vec![0; width * height];
            OverlayPainter {
                font_system: &mut fonts,
                glyph_cache: &mut GlyphCache::new(),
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
            ready: true,
            query: String::new(),
            rows: [renderer41::HistoryDeletionRow {
                command: "echo a command".into(),
                cwd: "/tmp".into(),
            }]
            .into(),
            scroll: 0,
        });
        assert_eq!(paint(&overlays), confirmation);
    }

    #[test]
    fn long_permission_prompt_paints_the_final_detail_and_allow_control() {
        let mut fonts = FontSystem::new(None, 16.0, 1);
        let (width, height) = (640, 320);
        let layout = FrameLayout::new(&fonts, 0, true, height as u32);
        let geometry = ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface: (width as f32, height as f32),
            tab_bar_h: layout.tab_bar_h,
        };
        let feature = format!(
            "Open link in browser\nhttps://example.test/{}REVIEW",
            "x".repeat(4000)
        );
        let mut modal = PermissionModal::new(feature);
        let now = std::time::Instant::now();
        let mut cache = GlyphCache::new();
        let mut paint = |modal: &PermissionModal| {
            let mut buffer = vec![0; width * height];
            let overlays = Overlays {
                permission_modal: Some(modal.clone()),
                ..Overlays::default()
            };
            OverlayPainter {
                font_system: &mut fonts,
                glyph_cache: &mut cache,
                buffer: &mut buffer,
                width,
                height,
            }
            .paint_top(&overlays, &layout, &ColorPalette::default());
            buffer
        };
        let first = paint(&modal);
        let (_, total) = modal.layout(geometry).page.unwrap();
        assert!(total > 1);
        for _ in 1..total {
            modal.acknowledge_if_readable(geometry, now);
            assert!(modal.navigate(geometry, true, now));
        }
        let view = modal.layout(geometry);
        let last = paint(&modal);
        let style = CardStyle::consent(layout.cell_h);
        let button = view
            .buttons
            .iter()
            .find(|b| b.choice == PermissionChoice::Allow)
            .unwrap();
        let (x, y, w, h) = button.rect;
        let pixel =
            (y + h * 0.5).round() as usize * width + (x + w - layout.cell_w * 0.5).round() as usize;
        assert_eq!(first[pixel], super::super::pack_rgb(style.surface));
        assert_eq!(last[pixel], super::super::pack_rgb(style.control));
        let overlay = overlay::permission_modal(&modal, &layout, geometry.surface);
        let tail = overlay
            .labels
            .iter()
            .find(|label| label.cells.concat().ends_with("REVIEW"))
            .unwrap();
        let row = tail.y as usize;
        let col = tail.x as usize + (tail.cells.len() - "REVIEW".len()) * layout.cell_w as usize;
        assert!((row..row + layout.cell_h as usize).any(|y| {
            last[y * width + col..y * width + col + "REVIEW".len() * layout.cell_w as usize]
                .iter()
                .any(|&px| px != super::super::pack_rgb(style.surface))
        }));
    }

    #[test]
    fn permission_prompt_paints_buttons_in_their_hit_regions() {
        let mut font_system = FontSystem::new(None, 18.0, 4);
        let (width, height) = (800, 600);
        let layout = FrameLayout::new(&font_system, 0, true, height as u32);
        let mut buffer = vec![0; width * height];
        let palette = ColorPalette {
            fg: palette::Srgb::new(42, 42, 42),
            bg: palette::Srgb::new(42, 42, 42),
            ..ColorPalette::default()
        };
        let style = CardStyle::consent(layout.cell_h);
        let mut modal = PermissionModal::new("the clipboard".to_owned());
        modal.hovered = Some(PermissionChoice::Allow);
        let view = modal.layout(ConsentGeometry {
            cell: (layout.cell_w, layout.cell_h),
            surface: (width as f32, height as f32),
            tab_bar_h: layout.tab_bar_h,
        });
        let button = |choice| {
            view.buttons
                .iter()
                .find(|button| button.choice == choice)
                .unwrap()
                .rect
        };
        let overlays = Overlays {
            permission_modal: Some(modal),
            ..Overlays::default()
        };
        OverlayPainter {
            font_system: &mut font_system,
            glyph_cache: &mut GlyphCache::new(),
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
        assert_eq!(
            fill(button(PermissionChoice::Allow)),
            super::super::pack_rgb(style.highlight)
        );
        assert_eq!(
            fill(button(PermissionChoice::Deny)),
            super::super::pack_rgb(style.control)
        );
    }
}
