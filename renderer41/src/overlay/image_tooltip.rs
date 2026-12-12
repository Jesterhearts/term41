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

pub fn image_tooltip_pointer(
    pointer: Option<(f32, f32)>,
    menu_open: bool,
    terminal_suspended: bool,
    search_active: bool,
    command_editor: Option<&commands41::CommandLineView>,
) -> Option<(f32, f32)> {
    pointer.filter(|_| {
        !menu_open
            && !terminal_suspended
            && !search_active
            && command_editor
                .is_none_or(|editor| editor.completion.is_none() && editor.candidates.is_empty())
    })
}

pub fn image_tooltip(
    images: &[VisibleImage],
    pointer: (f32, f32),
    layout: &FrameLayout,
    style: &CardStyle,
    (surface_w, surface_h): (f32, f32),
    content: ClipRect,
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
            x >= left.max(clip.left)
                && x < (left + width).min(clip.right)
                && y >= top.max(clip.top)
                && y < (top + height).min(clip.bottom)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_overlays_suppress_the_image_tooltip() {
        let pointer = Some((32.0, 74.0));
        let mut editor = commands41::CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: commands41::CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };
        assert_eq!(
            image_tooltip_pointer(pointer, false, false, false, None),
            pointer
        );
        assert_eq!(
            image_tooltip_pointer(pointer, true, false, false, None),
            None
        );
        assert_eq!(
            image_tooltip_pointer(pointer, false, true, false, None),
            None
        );
        assert_eq!(
            image_tooltip_pointer(pointer, false, false, true, None),
            None
        );
        let for_editor = |editor: &commands41::CommandLineView| {
            image_tooltip_pointer(pointer, false, false, false, Some(editor))
        };
        assert_eq!(for_editor(&editor), pointer);
        editor.completion = Some("preview".into());
        assert_eq!(for_editor(&editor), None);
        editor.completion = None;
        editor.candidates.push("candidate".into());
        assert_eq!(for_editor(&editor), None);
    }
}
