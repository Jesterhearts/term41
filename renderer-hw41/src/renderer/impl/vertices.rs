use palette::Srgb;

/// Packed vertex for background quads: position + color.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct BgVertex {
    pub(super) pos: [f32; 2],
    pub(super) color: u32,
}

/// Packed per-glyph instance for foreground quads: sheared top/bottom X spans,
/// top/bottom Y edges, atlas UV rect, texel clamp bounds, screen-space
/// horizontal clip bounds, color, and flags.
/// Storing one 72-byte instance per glyph avoids four-vertex duplication and
/// index buffers while keeping dense terminal repaints within GPU buffer
/// limits.
/// - `flags & 1`: selects the color-glyph shader path (sample atlas RGBA as-is
///   instead of tinting it by `color`).
/// - `flags & 2`: selects clamped linear filtering instead of nearest sampling.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct FgQuad {
    pub(super) top_x: [f32; 2],
    pub(super) bottom_x: [f32; 2],
    pub(super) y: [f32; 2],
    pub(super) uv: [f32; 4],
    pub(super) uv_bounds: [f32; 4],
    pub(super) clip_x: [f32; 2],
    pub(super) color: u32,
    pub(super) flags: u32,
}

/// Packed vertex for image quads: position + UV.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ImageVertex {
    pub(super) pos: [f32; 2],
    pub(super) uv: [f32; 2],
    pub(super) uv_bounds: [f32; 4],
}

pub(super) fn pack_color(
    c: &Srgb<u8>,
    alpha: u8,
) -> u32 {
    u32::from_be_bytes([c.red, c.green, c.blue, alpha])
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
