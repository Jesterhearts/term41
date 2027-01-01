@group(0) @binding(0) var<uniform> screen_size: vec4<f32>;

@group(1) @binding(0) var atlas_tex: texture_2d<f32>;
@group(1) @binding(1) var atlas_sampler: sampler;
@group(1) @binding(2) var<uniform> atlas_size: vec2<f32>;

struct VsInput {
    @builtin(vertex_index) vertex_index: u32,
    @location(0) top_x: vec2<f32>,
    @location(1) bottom_x: vec2<f32>,
    @location(2) y: vec2<f32>,
    @location(3) uv: vec4<f32>,
    @location(4) uv_bounds: vec4<f32>,
    @location(5) clip_x: vec2<f32>,
    @location(6) color: u32,
    @location(7) flags: u32,
}

struct VsOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) uv_bounds: vec4<f32>,
    @location(2) @interpolate(flat) clip_x: vec2<f32>,
    @location(3) screen_x: f32,
    @location(4) @interpolate(flat) color: u32,
    @location(5) @interpolate(flat) flags: u32,
}

fn unpack_color(c: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(c >> 24u) / 255.0,
        f32((c >> 16u) & 0xFFu) / 255.0,
        f32((c >> 8u) & 0xFFu) / 255.0,
        f32(c & 0xFFu) / 255.0,
    );
}

@vertex
fn vs_main(in: VsInput) -> VsOutput {
    // Expand each glyph instance into two triangles: (0, 1, 2) and (2, 1, 3).
    let corners = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let corner = corners[in.vertex_index];
    let right = (corner & 1u) != 0u;
    let bottom = (corner & 2u) != 0u;
    let x_span = select(in.top_x, in.bottom_x, bottom);
    let pos = vec2<f32>(
        select(x_span.x, x_span.y, right),
        select(in.y.x, in.y.y, bottom),
    );
    let uv_px = vec2<f32>(
        select(in.uv.x, in.uv.z, right),
        select(in.uv.y, in.uv.w, bottom),
    );

    var out: VsOutput;
    let ndc = (2.0 * pos / screen_size.xy - 1.0) * vec2<f32>(1.0, -1.0);
    out.position = vec4<f32>(ndc, 0.0, 1.0);
    // Convert atlas pixel coordinates to normalized UVs.
    out.uv = uv_px / atlas_size;
    out.uv_bounds = in.uv_bounds / vec4<f32>(atlas_size, atlas_size);
    out.clip_x = in.clip_x;
    out.screen_x = pos.x;
    out.color = in.color;
    out.flags = in.flags;
    return out;
}

@fragment
fn fs_main(in: VsOutput) -> @location(0) vec4<f32> {
    if (in.screen_x < in.clip_x.x || in.screen_x >= in.clip_x.y) {
        discard;
    }
    let tex_size = vec2<f32>(textureDimensions(atlas_tex));
    let half_texel = vec2<f32>(0.5) / tex_size;
    let lo = min(in.uv_bounds.xy + half_texel, 0.5 * (in.uv_bounds.xy + in.uv_bounds.zw));
    let hi = max(in.uv_bounds.zw - half_texel, lo);
    let linear = (in.flags & 2u) != 0u;
    let snapped = (floor(in.uv * tex_size) + vec2<f32>(0.5)) / tex_size;
    let uv = clamp(select(snapped, in.uv, linear), lo, hi);
    let sampled = textureSampleLevel(atlas_tex, atlas_sampler, uv, 0.0);
    let fg = unpack_color(in.color);
    let is_color = (in.flags & 1u) != 0u;

    // Color path: sample atlas RGBA directly, keep fg.a as a tint alpha.
    // Alpha path: atlas alpha is a coverage mask; tint fg.rgb by it.
    let color_rgb = sampled.rgb * fg.a;
    let color_a = sampled.a * fg.a;
    let alpha_a = sampled.a * fg.a;
    let alpha_rgb = fg.rgb * alpha_a;

    let rgb = select(alpha_rgb, color_rgb, is_color);
    let a = select(alpha_a, color_a, is_color);
    return vec4<f32>(rgb, a);
}
