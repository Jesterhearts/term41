use renderer41::card::CardStyle;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::command_completion;

use super::super::*;
use super::popup::push_card_paint;
use super::popup::render_overlay_label;

#[allow(clippy::too_many_arguments)]
pub(in crate::renderer::r#impl) fn render_command_editor(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    editor: &commands41::CommandLineView,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
    ghost_fg: &mut FgGeometry,
) {
    let style = CardStyle::new(&snap.palette, font_system.cell_height as f32);
    for paint in command_completion(snap, editor, layout, &style) {
        match paint {
            CompletionPaint::Rects(rects) => push_card_paint(rects, bg_vertices, bg_indices),
            CompletionPaint::Label { label, ghost, .. } => {
                // The ghost precedes the card, even where the card covers the
                // cursor row.
                let target = if ghost { &mut *ghost_fg } else { &mut *fg };
                render_overlay_label(renderer, font_system, &label, layout, target);
            }
        }
    }
}
