use palette::Srgb;

use crate::renderer::glyph_atlas::GlyphSlot;

/// Packed vertex for background quads: position + color.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct BgVertex {
    pub(super) pos: [f32; 2],
    pub(super) color: u32,
}

/// Packed vertex for foreground (glyph) quads: position + UV + color + flags.
/// `flags & 1` selects the color-glyph shader path (sample atlas RGBA as-is
/// instead of tinting it by `color`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct FgVertex {
    pub(super) pos: [f32; 2],
    pub(super) uv: [f32; 2],
    pub(super) color: u32,
    pub(super) flags: u32,
}

#[derive(Clone, Copy)]
pub(super) struct LabelGlyph {
    pub(super) slot: GlyphSlot,
    pub(super) col: u16,
    pub(super) x_offset: f32,
    pub(super) y_offset: f32,
}

/// Packed vertex for image quads: position + UV.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ImageVertex {
    pub(super) pos: [f32; 2],
    pub(super) uv: [f32; 2],
    pub(super) z: f32,
    pub(super) uv_bounds: [f32; 4],
}

pub(super) fn pack_color(
    c: &Srgb<u8>,
    alpha: u8,
) -> u32 {
    u32::from_be_bytes([c.red, c.green, c.blue, alpha])
}

pub(super) fn label_ink_bounds(
    glyphs: &[LabelGlyph],
    cell_w: f32,
) -> Option<(f32, f32)> {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;

    for glyph in glyphs {
        let glyph_left = glyph.col as f32 * cell_w + glyph.slot.bearing_x as f32 + glyph.x_offset;
        let glyph_right = glyph_left + glyph.slot.width() as f32;
        left = left.min(glyph_left);
        right = right.max(glyph_right);
    }

    left.is_finite().then_some((left, right))
}

pub(super) fn label_ink_y_bounds(
    glyphs: &[LabelGlyph],
    baseline: f32,
) -> Option<(f32, f32)> {
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;

    for glyph in glyphs {
        let glyph_top = baseline - glyph.slot.bearing_y as f32 - glyph.y_offset;
        let glyph_bottom = glyph_top + glyph.slot.height() as f32;
        top = top.min(glyph_top);
        bottom = bottom.max(glyph_bottom);
    }

    top.is_finite().then_some((top, bottom))
}

/// Push a single axis-aligned rectangle into the background vertex/index
/// buffers.
pub(super) fn push_rect(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: u32,
    verts: &mut Vec<BgVertex>,
    idxs: &mut Vec<u32>,
) {
    let bi = verts.len() as u32;
    verts.extend_from_slice(&[
        BgVertex { pos: [x, y], color },
        BgVertex {
            pos: [x + w, y],
            color,
        },
        BgVertex {
            pos: [x, y + h],
            color,
        },
        BgVertex {
            pos: [x + w, y + h],
            color,
        },
    ]);
    idxs.extend_from_slice(&[bi, bi + 1, bi + 2, bi + 2, bi + 1, bi + 3]);
}
