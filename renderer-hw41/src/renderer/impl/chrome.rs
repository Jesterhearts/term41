mod command_editor;
mod gutter_popup;
mod label;
mod popup;
mod status_line;
mod tab_bar;

pub(in crate::renderer::r#impl) use command_editor::render_command_editor;
pub(in crate::renderer::r#impl) use gutter_popup::render_gutter_popup;
pub(in crate::renderer::r#impl) use label::shape_and_render_label;
pub(in crate::renderer::r#impl) use popup::render_overlay;
pub(in crate::renderer::r#impl) use status_line::render_status_line_chrome;
pub(in crate::renderer::r#impl) use tab_bar::render_tab_bar;
pub(in crate::renderer::r#impl) use tab_bar::render_tab_context_menu;

pub(super) struct GlyphUploader<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub atlas: &'a mut crate::renderer::glyph_atlas::GlyphAtlas,
}
pub(in crate::renderer::r#impl) use tab_bar::render_tab_tooltip;
