@group(0) @binding(0) var<uniform> v_range: vec4<f32>;

@group(1) @binding(0) var src_tex: texture_2d<f32>;
@group(1) @binding(1) var src_sampler: sampler;

struct VsOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOutput {
    let u = f32((index << 1u) & 2u);
    let t = f32(index & 2u);
    let x = u * 2.0 - 1.0;
    let y = 1.0 - t * 2.0;
    var out: VsOutput;
    out.position = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(u, mix(v_range.x, v_range.y, t));
    return out;
}

@fragment
fn fs_main(in: VsOutput) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv);
}
