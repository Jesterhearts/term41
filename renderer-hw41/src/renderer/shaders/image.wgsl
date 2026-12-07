@group(0) @binding(0) var<uniform> screen_size: vec4<f32>;

@group(1) @binding(0) var image_tex: texture_2d<f32>;
@group(1) @binding(1) var image_sampler: sampler;

struct VsInput {
    @location(0) pos: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) z: f32,
    @location(3) uv_bounds: vec4<f32>,
}

struct VsOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) uv_bounds: vec4<f32>,
}

@vertex
fn vs_main(in: VsInput) -> VsOutput {
    var out: VsOutput;
    let ndc = (2.0 * in.pos / screen_size.xy - 1.0) * vec2<f32>(1.0, -1.0);
    out.position = vec4<f32>(ndc, in.z, 1.0);
    out.uv = in.uv;
    out.uv_bounds = in.uv_bounds;
    return out;
}

@fragment
fn fs_main(in: VsOutput) -> @location(0) vec4<f32> {
    let half_texel = vec2<f32>(0.5) / vec2<f32>(textureDimensions(image_tex));
    let lo = min(in.uv_bounds.xy + half_texel, 0.5 * (in.uv_bounds.xy + in.uv_bounds.zw));
    let hi = max(in.uv_bounds.zw - half_texel, lo);
    let color = textureSample(image_tex, image_sampler, clamp(in.uv, lo, hi));
    if color.a == 0.0 {
        discard;
    }
    // Pre-multiply RGB by alpha for compositor transparency.
    return vec4<f32>(color.rgb * color.a, color.a);
}
