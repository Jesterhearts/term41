use terminal41::VisibleImage;
use unicode_segmentation::UnicodeSegmentation;

use super::Label;
use super::Overlay;
use crate::card::CardStyle;
use crate::layout::ClipRect;
use crate::layout::FrameLayout;
use crate::layout::image_render_order;
use crate::text::chrome_cells;
use crate::text::chrome_grapheme_width;

pub fn image_tooltip(
    images: &[VisibleImage],
    pointer: (f32, f32),
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
) -> Option<Overlay> {
    if !images.iter().any(|image| image.name.is_some()) {
        return None;
    }
    let content = ClipRect {
        left: layout.gutter_px,
        top: layout.tab_bar_h,
        right: surface_w,
        bottom: surface_h,
    };
    let (x, y) = pointer;
    let image = images
        .iter()
        .filter(|image| {
            let clip = content.for_image(image, layout);
            let (left, top) = layout.image_origin(image);
            x >= left.max(clip.left)
                && x < (left + image.display_width as f32).min(clip.right)
                && y >= top.max(clip.top)
                && y < (top + image.display_height as f32).min(clip.bottom)
        })
        .max_by(|left, right| image_render_order(left, right, layout))?;
    let name = image.name.as_deref()?.trim();
    let name = name.replace(char::is_control, " ");
    let padding = layout.cell_w * 0.5;
    let max_cells = ((surface_w - 2.0 * padding) / layout.cell_w) as usize;
    let height = layout.cell_h * 1.5;
    if max_cells == 0 || name.is_empty() || surface_h - layout.tab_bar_h < height {
        return None;
    }
    let truncated = name
        .graphemes(true)
        .map(chrome_grapheme_width)
        .sum::<usize>()
        > max_cells;
    let mut cells = chrome_cells(&name, max_cells - usize::from(truncated));
    if truncated {
        cells.push("\u{2026}".into());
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
    let mut overlay = Overlay::default();
    overlay.card((left, top, width, height), style);
    overlay.labels.push(Label {
        cells,
        x: left + padding,
        y: top + layout.cell_h * 0.25,
        color: style.text,
        round_y_up: false,
    });
    Some(overlay)
}
