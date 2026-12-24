use std::sync::Arc;

use font41::FontSystem;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;
use renderer41::overlay::CompletionPaint;
use renderer41::overlay::command_completion;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::super::geometry::FgGeometry;
use super::super::vertices::BgVertex;
use super::GlyphUploader;
use super::popup::push_card_paint;
use super::popup::render_overlay_label;

#[allow(clippy::too_many_arguments)]
pub(in crate::renderer::r#impl) fn render_command_editor(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    editor: &command_data41::CommandLineView,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
    ghost_fg: &mut FgGeometry,
) {
    let style = CardStyle::new(&snap.palette, font_system.cell_height() as f32);
    for paint in command_completion(snap, rows, editor, layout, &style, font_system) {
        match paint {
            CompletionPaint::Rects(rects) => push_card_paint(rects, bg_vertices, bg_indices),
            CompletionPaint::Label { label, ghost, .. } => {
                let target = if ghost { &mut *ghost_fg } else { &mut *fg };
                render_overlay_label(uploader, font_system, &label, layout, target);
            }
        }
    }
}
