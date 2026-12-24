use font41::FontSystem;
use renderer41::GutterPopup;
use renderer41::GutterPopupLayout;
use renderer41::card::CardStyle;
use renderer41::layout::FrameLayout;

use super::super::geometry::PaintLayer;
use super::GlyphUploader;
use super::popup::render_overlay;

pub(in crate::renderer::r#impl) fn render_gutter_popup(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    popup: &GutterPopup,
    layout: &FrameLayout,
    surface: (f32, f32),
    style: &CardStyle,
    layer: &mut PaintLayer,
) {
    let menu = GutterPopupLayout::new(
        popup,
        (layout.cell_w, layout.cell_h),
        layout.tab_bar_h,
        layout.gutter_px,
        surface,
    );
    let overlay = menu.to_overlay(style, font_system);
    render_overlay(
        uploader,
        font_system,
        overlay,
        layout,
        &mut layer.bg.vertices,
        &mut layer.bg.indices,
        &mut layer.fg,
    );
}
