use super::ClipRect;
use super::ImageVertex;
use super::geometry::PageGeometry;

pub(super) type ImageGeometry = PageGeometry<ImageVertex>;

#[derive(Clone, Copy)]
pub(super) struct ImageQuad {
    pub(super) left: f32,
    pub(super) top: f32,
    pub(super) right: f32,
    pub(super) bottom: f32,
    pub(super) u0: f32,
    pub(super) v0: f32,
    pub(super) u1: f32,
    pub(super) v1: f32,
}

pub(super) fn clip_image_quad(
    quad: ImageQuad,
    clip: ClipRect,
) -> Option<[ImageVertex; 4]> {
    let left = quad.left.max(clip.left);
    let top = quad.top.max(clip.top);
    let right = quad.right.min(clip.right);
    let bottom = quad.bottom.min(clip.bottom);
    if left >= right || top >= bottom || quad.left >= quad.right || quad.top >= quad.bottom {
        return None;
    }

    let u_per_px = (quad.u1 - quad.u0) / (quad.right - quad.left);
    let v_per_px = (quad.v1 - quad.v0) / (quad.bottom - quad.top);
    let u0 = quad.u0 + (left - quad.left) * u_per_px;
    let u1 = quad.u1 - (quad.right - right) * u_per_px;
    let v0 = quad.v0 + (top - quad.top) * v_per_px;
    let v1 = quad.v1 - (quad.bottom - bottom) * v_per_px;
    let uv_bounds = [quad.u0, quad.v0, quad.u1, quad.v1];

    Some([
        ImageVertex {
            pos: [left, top],
            uv: [u0, v0],
            uv_bounds,
        },
        ImageVertex {
            pos: [right, top],
            uv: [u1, v0],
            uv_bounds,
        },
        ImageVertex {
            pos: [left, bottom],
            uv: [u0, v1],
            uv_bounds,
        },
        ImageVertex {
            pos: [right, bottom],
            uv: [u1, v1],
            uv_bounds,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_quad_clip_trims_position_and_uvs_to_terminal_content() {
        let vertices = clip_image_quad(
            ImageQuad {
                left: 10.0,
                top: -20.0,
                right: 110.0,
                bottom: 80.0,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
            },
            ClipRect {
                left: 20.0,
                top: 10.0,
                right: 90.0,
                bottom: 70.0,
            },
        )
        .expect("quad overlaps clip rect");

        assert_eq!(vertices[0].pos, [20.0, 10.0]);
        assert_eq!(vertices[1].pos, [90.0, 10.0]);
        assert_eq!(vertices[2].pos, [20.0, 70.0]);
        assert_eq!(vertices[3].pos, [90.0, 70.0]);
        assert_close(vertices[0].uv, [0.1, 0.3]);
        assert_close(vertices[3].uv, [0.8, 0.9]);
    }

    #[test]
    fn image_quad_clip_drops_chrome_only_quad() {
        let vertices = clip_image_quad(
            ImageQuad {
                left: 10.0,
                top: 0.0,
                right: 110.0,
                bottom: 9.0,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
            },
            ClipRect {
                left: 0.0,
                top: 10.0,
                right: 120.0,
                bottom: 100.0,
            },
        );

        assert!(vertices.is_none());
    }

    fn assert_close(
        actual: [f32; 2],
        expected: [f32; 2],
    ) {
        assert!((actual[0] - expected[0]).abs() < f32::EPSILON * 8.0);
        assert!((actual[1] - expected[1]).abs() < f32::EPSILON * 8.0);
    }

    #[test]
    fn downscaled_kitty_rect_maps_screen_pixel_centers_to_exact_texel_centers() {
        use renderer41::image::AxisPlan;
        use terminal41::ImageCellFit;

        use crate::renderer::image_atlas::IMAGE_ATLAS_SIZE;

        let fit = ImageCellFit::Kitty {
            columns: 11,
            rows: 10,
            x_offset: 0,
            y_offset: 0,
            trimmed_rows: 0,
            crop: 0.0,
            column_scale: 1,
        };
        let (x, y, w, h) = fit.kitty_rect((1200, 801), (9.0, 18.0)).unwrap();
        assert!(y.fract() != 0.0 || h.fract() != 0.0);

        let x_plan = AxisPlan::new(1200, x, w).unwrap();
        let y_plan = AxisPlan::new(801, y, h).unwrap();
        assert!(x_plan.sampling.is_downscaled());
        assert!(y_plan.sampling.is_downscaled());

        let (alloc_x, alloc_y) = (37u32, 53u32);
        let tex_w = x_plan.sampling.texels();
        let tex_h = y_plan.sampling.texels();
        let atlas = IMAGE_ATLAS_SIZE as f32;
        let (clip_l, clip_r) = x_plan.clip_span(x, x + w);
        let (clip_t, clip_b) = y_plan.clip_span(y, y + h);
        let vertices = clip_image_quad(
            ImageQuad {
                left: x_plan.target(0),
                top: y_plan.target(0),
                right: x_plan.target(tex_w),
                bottom: y_plan.target(tex_h),
                u0: alloc_x as f32 / atlas,
                v0: alloc_y as f32 / atlas,
                u1: (alloc_x + tex_w) as f32 / atlas,
                v1: (alloc_y + tex_h) as f32 / atlas,
            },
            ClipRect {
                left: clip_l,
                top: clip_t,
                right: clip_r,
                bottom: clip_b,
            },
        )
        .unwrap();

        // Vertex positions land on exact integer pixel edges and each screen
        // pixel spans exactly one atlas texel, so GPU linear sampling reads
        // texel centers without a second filter pass.
        assert_eq!(vertices[0].pos[0].fract(), 0.0);
        assert_eq!(vertices[0].pos[1].fract(), 0.0);
        assert_eq!(vertices[3].pos[0] - vertices[0].pos[0], tex_w as f32);
        assert_eq!(vertices[3].pos[1] - vertices[0].pos[1], tex_h as f32);
        assert_eq!(
            (vertices[3].uv[0] - vertices[0].uv[0]) * atlas,
            tex_w as f32
        );
        assert_eq!(
            (vertices[3].uv[1] - vertices[0].uv[1]) * atlas,
            tex_h as f32
        );
    }
}
