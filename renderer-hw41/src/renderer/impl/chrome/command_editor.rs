use font41::FontSystem;
use renderer41::layout::FrameLayout;
use renderer41::overlay::CompletionPaint;

use super::super::geometry::PaintLayer;
use super::GlyphUploader;
use super::popup::push_card_paint;
use super::popup::render_overlay_label;

#[allow(clippy::too_many_arguments)]
pub(in crate::renderer::r#impl) fn render_command_editor(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    completion: Vec<CompletionPaint>,
    layout: &FrameLayout,
    layer: &mut PaintLayer,
) {
    for paint in completion {
        match paint {
            CompletionPaint::Rects(rects) => push_card_paint(rects, &mut layer.bg),
            CompletionPaint::Label { label, .. } => {
                render_overlay_label(uploader, font_system, &label, layout, &mut layer.fg);
            }
        }
    }
}
