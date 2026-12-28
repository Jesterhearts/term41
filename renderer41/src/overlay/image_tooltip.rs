use config41::ColorPalette;
use terminal41::VisibleImage;

use super::Label;
use super::Overlay;
use crate::card::CardStyle;
use crate::layout::ClipRect;
use crate::layout::FrameLayout;
use crate::layout::image_render_order;

pub fn image_tooltip(
    images: &[VisibleImage],
    pointer: (f32, f32),
    layout: &FrameLayout,
    palette: &ColorPalette,
    (surface_w, surface_h): (f32, f32),
    content: ClipRect,
    fonts: &mut font41::FontSystem,
) -> Option<Overlay> {
    if !images.iter().any(|image| image.name.is_some()) {
        return None;
    }
    let (x, y) = pointer;
    let image = images
        .iter()
        .filter(|image| {
            let clip = content.for_image(image, layout);
            let (left, top, width, height) = layout.image_rect(image);
            let right = (left + width).min(clip.right);
            let bottom = (top + height).min(clip.bottom);
            let left = left.max(clip.left);
            let top = top.max(clip.top);
            crate::layout::point_in_rect(x, y, (left, top, right - left, bottom - top))
        })
        .max_by(|left, right| image_render_order(left, right, layout))?;
    let name = image.name.as_deref()?.trim();
    let name = terminal41::single_line_display_text(name, Some(' '));
    let padding = layout.cell_w * 0.5;
    let max_cells = ((surface_w - 2.0 * padding) / layout.cell_w) as usize;
    let height = layout.cell_h * 1.5;
    if max_cells == 0 || name.is_empty() || surface_h - layout.tab_bar_h < height {
        return None;
    }
    let cells = super::truncated_cells(fonts, &name, max_cells);
    if cells.is_empty() {
        return None;
    }
    let width = cells.len() as f32 * layout.cell_w + 2.0 * padding;
    let left = (x + padding).min(surface_w - width).max(0.0);
    let below = y + layout.cell_h;
    let above = y - height - padding;
    let top = if below + height <= surface_h {
        below
    } else {
        above.max(layout.tab_bar_h)
    };
    // Match the corners to the same fitted row height used for the tooltip
    // bounds.
    let style = CardStyle::new(palette, layout.cell_h);
    let mut overlay = Overlay::default();
    overlay.card((left, top, width, height), &style);
    overlay.labels.push(Label {
        cells,
        x: left + padding,
        y: top + layout.cell_h * 0.25,
        color: style.text,
        round_y_up: false,
        text_band: None,
    });
    Some(overlay)
}

#[cfg(test)]
mod tests {
    use utils41::Instant;

    use super::*;

    #[test]
    fn iterm_image_name_tooltip_follows_the_clipped_image() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(
            concat!(
                "\x1b]1337;File=inline=1;name=cGljdHVyZS5wbmc=;width=2;height=2:",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
                "iZk9HQAAAABJRU5ErkJggg==\x07",
            )
            .as_bytes(),
        );
        let mut images: Vec<_> = terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect();
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 12.0,
            tab_bar_h: 24.0,
            block_y_offset: 16.0,
            sticky_prompt_at_top: false,
        };
        let tooltip = |images: &[VisibleImage], pointer| {
            image_tooltip(
                images,
                pointer,
                &layout,
                term.palette(),
                (120.0, 96.0),
                ClipRect {
                    left: 12.0,
                    top: 24.0,
                    right: 120.0,
                    bottom: 96.0,
                },
                &mut font41::FontSystem::embedded(16.0, 1),
            )
        };
        assert!(tooltip(&images, (13.0, 39.0)).is_none());
        assert!(tooltip(&images, (13.0, 47.0)).is_none());
        assert!(tooltip(&images, (11.0, 49.0)).is_none());
        let overlay = tooltip(&images, (13.0, 49.0)).unwrap();
        assert_eq!(overlay.labels[0].cells.concat(), "picture.png");

        images[0].name = Some("a\u{2028}b\u{2029}c\u{202e}d".into());
        let overlay = tooltip(&images, (13.0, 49.0)).unwrap();
        assert_eq!(overlay.labels[0].cells.concat(), "a b c d");

        let mut covering = images[0].clone();
        covering.name = None;
        covering.z_index += 1;
        covering.clip_cell = Some((0, 0));
        images.push(covering);
        assert!(tooltip(&images, (13.0, 49.0)).is_none());
        assert!(tooltip(&images, (21.0, 49.0)).is_some());
    }
}
