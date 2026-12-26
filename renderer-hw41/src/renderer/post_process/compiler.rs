use std::collections::HashSet;

use config41::BuiltinShader;
use naga::Block;
use naga::Expression;
use naga::Handle;
use naga::ResourceBinding;
use naga::ShaderStage;
use naga::Statement;
use naga::front::glsl::Frontend;
use naga::front::glsl::Options;
use naga::valid::Capabilities;
use naga::valid::ValidationFlags;
use naga::valid::Validator;

pub(crate) const BUILTIN_CRT_GLSL: &str = include_str!("crt.glsl");

// Member indices inside `_Term41Uniforms` (must stay in sync with
// `ShaderUniforms` and `SHADERTOY_PREAMBLE`).
const UNIFORM_FIELD_TIME: u32 = 1;
const UNIFORM_FIELD_DATE: u32 = 3;
const UNIFORM_FIELD_CHANNEL_TIME: u32 = 11;

/// Standard Shadertoy and Ghostty-compatible terminal uniforms laid out to
/// match GLSL `std140` byte-for-byte. Every field uses 16-byte slots so array
/// element strides match `std140` without implicit padding.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ShaderUniforms {
    /// `.xyz` = `iResolution` `(width, height, 1.0)`, `.w` = `iOpacity`.
    pub(crate) resolution: [f32; 4],
    /// `.x` = `iTime`, `.y` = `iTimeDelta`, `.z` = `iFrameRate`, `.w` =
    /// `float(iFrame)`.
    pub(crate) time: [f32; 4],
    /// `iMouse` `(x, y, click_x, click_y)`.
    pub(crate) mouse: [f32; 4],
    /// `iDate` `(year, month_0_based, day_1_based, seconds_since_midnight)`.
    pub(crate) date: [f32; 4],
    /// `iCurrentCursor` `(left, top_from_bottom, width, height)` in terminal
    /// pixels.
    pub(crate) current_cursor: [f32; 4],
    /// `iPreviousCursor` `(left, top_from_bottom, width, height)` in terminal
    /// pixels.
    pub(crate) previous_cursor: [f32; 4],
    /// `iCurrentCursorColor` RGBA in `[0.0, 1.0]`.
    pub(crate) current_cursor_color: [f32; 4],
    /// `iPreviousCursorColor` RGBA in `[0.0, 1.0]`.
    pub(crate) previous_cursor_color: [f32; 4],
    /// `.x` = `iTimeCursorChange`, `.y` = `float(iFocus)`, `.z` = `iTimeFocus`,
    /// `.w` = `iSampleRate` (`44100.0`).
    pub(crate) state: [f32; 4],
    /// `.rgb` = `iBackgroundColor`, `.a` = `iOpacity`.
    pub(crate) background_color: [f32; 4],
    /// `.rgb` = `iForegroundColor`, `.a` = `1.0`.
    pub(crate) foreground_color: [f32; 4],
    /// `iChannelTime[4]`: each `std140` float array element has stride 16
    /// bytes.
    pub(crate) channel_time: [[f32; 4]; 4],
    /// `iChannelResolution[4]`: each `std140` vec3 array element has stride 16
    /// bytes.
    pub(crate) channel_resolution: [[f32; 4]; 4],
    /// `iPalette[16]`: ANSI 16 palette colors in `[0.0, 1.0]`.
    pub(crate) palette: [[f32; 4]; 16],
}

impl Default for ShaderUniforms {
    fn default() -> Self {
        Self {
            resolution: [1.0, 1.0, 1.0, 1.0],
            time: [0.0, 0.0, 60.0, 0.0],
            mouse: [0.0; 4],
            date: [0.0; 4],
            current_cursor: [0.0; 4],
            previous_cursor: [0.0; 4],
            current_cursor_color: [1.0; 4],
            previous_cursor_color: [1.0; 4],
            state: [0.0, 1.0, 0.0, 44_100.0],
            background_color: [0.0, 0.0, 0.0, 1.0],
            foreground_color: [1.0; 4],
            channel_time: [[0.0; 4]; 4],
            channel_resolution: [[0.0; 4]; 4],
            palette: [[0.0; 4]; 16],
        }
    }
}

/// Whether a shader needs continuous frame redraws while the terminal is idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShaderAnimation {
    Static,
    Continuous,
}

pub(crate) struct CompiledShaderSource {
    pub(crate) module: naga::Module,
    pub(crate) animation: ShaderAnimation,
}

pub(crate) fn builtin_shader_source(shader: BuiltinShader) -> &'static str {
    match shader {
        BuiltinShader::Crt => BUILTIN_CRT_GLSL,
    }
}

const SHADERTOY_PREAMBLE: &str = r#"#version 450

layout(set = 0, binding = 0, std140) uniform _Term41Uniforms {
    vec4 resolution;
    vec4 time;
    vec4 mouse;
    vec4 date;
    vec4 current_cursor;
    vec4 previous_cursor;
    vec4 current_cursor_color;
    vec4 previous_cursor_color;
    vec4 state;
    vec4 background_color;
    vec4 foreground_color;
    float channel_time[4];
    vec3 channel_resolution[4];
    vec3 palette[16];
} _term41_u;

layout(set = 1, binding = 0) uniform texture2D _term41_channel0_tex;
layout(set = 1, binding = 1) uniform sampler _term41_channel0_samp;

layout(location = 0) out vec4 _term41_frag_color;

#define iResolution (_term41_u.resolution.xyz)
#define iTime (_term41_u.time.x)
#define iTimeDelta (_term41_u.time.y)
#define iFrameRate (_term41_u.time.z)
#define iFrame (int(_term41_u.time.w))
#define iMouse (_term41_u.mouse)
#define iDate (_term41_u.date)
#define iSampleRate (_term41_u.state.w)
#define iChannelTime (_term41_u.channel_time)
#define iChannelResolution (_term41_u.channel_resolution)
#define iPalette (_term41_u.palette)
#define iCurrentCursor (_term41_u.current_cursor)
#define iPreviousCursor (_term41_u.previous_cursor)
#define iCurrentCursorColor (_term41_u.current_cursor_color)
#define iPreviousCursorColor (_term41_u.previous_cursor_color)
#define iTimeCursorChange (_term41_u.state.x)
#define iFocus (int(_term41_u.state.y))
#define iTimeFocus (_term41_u.state.z)
#define iBackgroundColor (_term41_u.background_color.rgb)
#define iForegroundColor (_term41_u.foreground_color.rgb)
#define iOpacity (_term41_u.resolution.w)
#define iChannel0 sampler2D(_term41_channel0_tex, _term41_channel0_samp)
#define texture2D texture

#line 1
"#;

const SHADERTOY_POSTAMBLE: &str = r#"

void main() {
    vec4 _term41_color = vec4(0.0);
    mainImage(_term41_color, gl_FragCoord.xy);
    _term41_frag_color = _term41_color;
}
"#;

/// Parse and validate a Shadertoy-compatible GLSL fragment shader into Naga IR,
/// and detect whether it reads time-varying uniforms.
pub(crate) fn compile_shadertoy_glsl(source: &str) -> Result<CompiledShaderSource, String> {
    let wrapped = wrap_shadertoy_source(source);
    let mut frontend = Frontend::default();
    let options = Options::from(ShaderStage::Fragment);
    let module = frontend
        .parse(&options, &wrapped)
        .map_err(|errors| format_parse_errors(&errors))?;

    let mut validator = Validator::new(ValidationFlags::all(), Capabilities::empty());
    validator.validate(&module).map_err(|error| {
        format!(
            "shader validation failed: {}",
            error.emit_to_string(&wrapped)
        )
    })?;

    let animation = detect_animation(&module);
    Ok(CompiledShaderSource { module, animation })
}

/// Strip any `#version` directive from user GLSL while preserving line numbers
/// so errors still point to the original file lines.
fn strip_version_directives(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        if line.trim_start().starts_with("#version") {
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

fn wrap_shadertoy_source(source: &str) -> String {
    let sanitized = strip_version_directives(source);
    let mut wrapped = String::with_capacity(
        SHADERTOY_PREAMBLE.len() + sanitized.len() + SHADERTOY_POSTAMBLE.len(),
    );
    wrapped.push_str(SHADERTOY_PREAMBLE);
    wrapped.push_str(&sanitized);
    wrapped.push_str(SHADERTOY_POSTAMBLE);
    wrapped
}

fn format_parse_errors(errors: &naga::front::glsl::ParseErrors) -> String {
    errors
        .errors
        .iter()
        .map(|error| error.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

fn detect_animation(module: &naga::Module) -> ShaderAnimation {
    let Some((uniform_handle, _)) = module.global_variables.iter().find(|(_, var)| {
        var.binding
            == Some(ResourceBinding {
                group: 0,
                binding: 0,
            })
    }) else {
        return ShaderAnimation::Static;
    };

    let mut visited_functions = HashSet::new();
    let mut pending_functions = Vec::new();
    for entry in &module.entry_points {
        if function_reads_time_uniform(&entry.function, uniform_handle, &mut pending_functions) {
            return ShaderAnimation::Continuous;
        }
    }
    while let Some(func_handle) = pending_functions.pop() {
        if !visited_functions.insert(func_handle) {
            continue;
        }
        if function_reads_time_uniform(
            &module.functions[func_handle],
            uniform_handle,
            &mut pending_functions,
        ) {
            return ShaderAnimation::Continuous;
        }
    }
    ShaderAnimation::Static
}

fn function_reads_time_uniform(
    function: &naga::Function,
    uniform_handle: Handle<naga::GlobalVariable>,
    callees: &mut Vec<Handle<naga::Function>>,
) -> bool {
    let mut stack = Vec::new();
    collect_block_roots(&function.body, &mut stack, callees);

    let is_uniform_global = |handle: Handle<Expression>| {
        matches!(
            function.expressions[handle],
            Expression::GlobalVariable(global) if global == uniform_handle
        )
    };
    let is_uniform_block = |handle: Handle<Expression>| {
        is_uniform_global(handle)
            || matches!(
                function.expressions[handle],
                Expression::Load { pointer } if is_uniform_global(pointer)
            )
    };

    let mut visited = HashSet::new();
    while let Some(handle) = stack.pop() {
        if !visited.insert(handle) {
            continue;
        }
        match function.expressions[handle] {
            Expression::AccessIndex { base, index } if is_uniform_block(base) => {
                if matches!(
                    index,
                    UNIFORM_FIELD_TIME | UNIFORM_FIELD_DATE | UNIFORM_FIELD_CHANNEL_TIME
                ) {
                    return true;
                }
            }
            Expression::Access { base, .. } if is_uniform_block(base) => return true,
            _ => {}
        }
        push_expression_children(&function.expressions[handle], &mut stack);
    }
    false
}

fn collect_block_roots(
    block: &Block,
    roots: &mut Vec<Handle<Expression>>,
    callees: &mut Vec<Handle<naga::Function>>,
) {
    for statement in block.iter() {
        match statement {
            Statement::Block(inner) => collect_block_roots(inner, roots, callees),
            Statement::If {
                condition,
                accept,
                reject,
            } => {
                roots.push(*condition);
                collect_block_roots(accept, roots, callees);
                collect_block_roots(reject, roots, callees);
            }
            Statement::Switch { selector, cases } => {
                roots.push(*selector);
                for case in cases {
                    collect_block_roots(&case.body, roots, callees);
                }
            }
            Statement::Loop {
                body,
                continuing,
                break_if,
            } => {
                if let Some(expr) = break_if {
                    roots.push(*expr);
                }
                collect_block_roots(body, roots, callees);
                collect_block_roots(continuing, roots, callees);
            }
            Statement::Return { value: Some(expr) } => roots.push(*expr),
            Statement::Store { pointer, value } => {
                roots.push(*pointer);
                roots.push(*value);
            }
            Statement::ImageStore {
                image,
                coordinate,
                array_index,
                value,
            } => {
                roots.push(*image);
                roots.push(*coordinate);
                if let Some(index) = array_index {
                    roots.push(*index);
                }
                roots.push(*value);
            }
            Statement::Atomic {
                pointer,
                value,
                result,
                ..
            } => {
                roots.push(*pointer);
                roots.push(*value);
                if let Some(result) = result {
                    roots.push(*result);
                }
            }
            Statement::Call {
                function,
                arguments,
                ..
            } => {
                callees.push(*function);
                roots.extend(arguments.iter().copied());
            }
            Statement::Emit(_)
            | Statement::Break
            | Statement::Continue
            | Statement::Return { value: None }
            | Statement::Kill
            | Statement::ControlBarrier(_)
            | Statement::MemoryBarrier(_)
            | Statement::ImageAtomic { .. }
            | Statement::WorkGroupUniformLoad { .. }
            | Statement::RayQuery { .. }
            | Statement::SubgroupBallot { .. }
            | Statement::SubgroupGather { .. }
            | Statement::SubgroupCollectiveOperation { .. }
            | Statement::CooperativeStore { .. }
            | Statement::RayPipelineFunction(_)
            | Statement::HitObject { .. }
            | Statement::SubgroupBallotFindBit { .. }
            | Statement::DebugPrintf { .. } => {}
        }
    }
}

fn push_expression_children(
    expr: &Expression,
    out: &mut Vec<Handle<Expression>>,
) {
    match expr {
        Expression::Access { base, index } => {
            out.push(*base);
            out.push(*index);
        }
        Expression::AccessIndex { base, .. }
        | Expression::Splat { value: base, .. }
        | Expression::Swizzle { vector: base, .. }
        | Expression::Load { pointer: base }
        | Expression::Unary { expr: base, .. }
        | Expression::As { expr: base, .. }
        | Expression::Bitcast { expr: base, .. }
        | Expression::Derivative { expr: base, .. }
        | Expression::ArrayLength(base) => out.push(*base),
        Expression::Compose { components, .. } => out.extend(components.iter().copied()),
        Expression::Binary { left, right, .. } => {
            out.push(*left);
            out.push(*right);
        }
        Expression::Select {
            condition,
            accept,
            reject,
        } => {
            out.push(*condition);
            out.push(*accept);
            out.push(*reject);
        }
        Expression::Relational { argument, .. } => out.push(*argument),
        Expression::Math {
            arg,
            arg1,
            arg2,
            arg3,
            ..
        } => {
            out.push(*arg);
            if let Some(expr) = arg1 {
                out.push(*expr);
            }
            if let Some(expr) = arg2 {
                out.push(*expr);
            }
            if let Some(expr) = arg3 {
                out.push(*expr);
            }
        }
        Expression::ImageSample {
            image,
            sampler,
            coordinate,
            array_index,
            offset,
            level,
            depth_ref,
            ..
        } => {
            out.push(*image);
            out.push(*sampler);
            out.push(*coordinate);
            if let Some(expr) = array_index {
                out.push(*expr);
            }
            if let Some(expr) = offset {
                out.push(*expr);
            }
            if let Some(expr) = depth_ref {
                out.push(*expr);
            }
            match level {
                naga::SampleLevel::Exact(expr) | naga::SampleLevel::Bias(expr) => out.push(*expr),
                naga::SampleLevel::Gradient { x, y } => {
                    out.push(*x);
                    out.push(*y);
                }
                naga::SampleLevel::Auto | naga::SampleLevel::Zero => {}
            }
        }
        Expression::ImageLoad {
            image,
            coordinate,
            array_index,
            sample,
            level,
        } => {
            out.push(*image);
            out.push(*coordinate);
            if let Some(expr) = array_index {
                out.push(*expr);
            }
            if let Some(expr) = sample {
                out.push(*expr);
            }
            if let Some(expr) = level {
                out.push(*expr);
            }
        }
        Expression::ImageQuery { image, query } => {
            out.push(*image);
            if let naga::ImageQuery::Size { level: Some(expr) } = query {
                out.push(*expr);
            }
        }
        Expression::Literal(_)
        | Expression::Constant(_)
        | Expression::Override(_)
        | Expression::ZeroValue(_)
        | Expression::FunctionArgument(_)
        | Expression::GlobalVariable(_)
        | Expression::LocalVariable(_)
        | Expression::CallResult(_)
        | Expression::AtomicResult { .. }
        | Expression::WorkGroupUniformLoadResult { .. }
        | Expression::SubgroupBallotResult
        | Expression::SubgroupOperationResult { .. }
        | Expression::RayQueryProceedResult
        | Expression::RayQueryGetIntersection { .. }
        | Expression::RayQueryVertexPositions { .. }
        | Expression::CooperativeLoad { .. }
        | Expression::CooperativeMultiplyAdd { .. }
        | Expression::HitObjectQuery { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

    #[test]
    fn uniform_struct_matches_glsl_std140_layout() {
        let compiled = compile_shadertoy_glsl(
            r#"
            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                vec2 uv = fragCoord / iResolution.xy;
                vec4 c = texture(iChannel0, uv);
                c.rgb += iPalette[15] * 0.0 + iChannelResolution[3] * 0.0;
                c.r += iTime + iTimeDelta + iFrameRate + float(iFrame) + iChannelTime[3];
                c.g += iMouse.x + iDate.w + iSampleRate + iTimeCursorChange + float(iFocus) + iTimeFocus;
                c.rgb += iCurrentCursor.xyz + iPreviousCursor.xyz + iCurrentCursorColor.rgb + iPreviousCursorColor.rgb;
                c.rgb += iBackgroundColor + iForegroundColor + vec3(iOpacity);
                fragColor = c;
            }
            "#,
        )
        .expect("shader with all uniforms should compile");

        let mut layouter = naga::proc::Layouter::default();
        layouter
            .update(compiled.module.to_ctx())
            .expect("compute naga layout");

        let (_, uniform_var) = compiled
            .module
            .global_variables
            .iter()
            .find(|(_, var)| {
                var.binding
                    == Some(ResourceBinding {
                        group: 0,
                        binding: 0,
                    })
            })
            .expect("uniform global variable");
        let naga::TypeInner::Struct { members, span } =
            &compiled.module.types[uniform_var.ty].inner
        else {
            panic!("expected struct uniform type");
        };

        assert_eq!(*span as usize, std::mem::size_of::<ShaderUniforms>());
        let expected_offsets = [
            offset_of!(ShaderUniforms, resolution),
            offset_of!(ShaderUniforms, time),
            offset_of!(ShaderUniforms, mouse),
            offset_of!(ShaderUniforms, date),
            offset_of!(ShaderUniforms, current_cursor),
            offset_of!(ShaderUniforms, previous_cursor),
            offset_of!(ShaderUniforms, current_cursor_color),
            offset_of!(ShaderUniforms, previous_cursor_color),
            offset_of!(ShaderUniforms, state),
            offset_of!(ShaderUniforms, background_color),
            offset_of!(ShaderUniforms, foreground_color),
            offset_of!(ShaderUniforms, channel_time),
            offset_of!(ShaderUniforms, channel_resolution),
            offset_of!(ShaderUniforms, palette),
        ];
        assert_eq!(members.len(), expected_offsets.len());
        for (member, expected) in members.iter().zip(expected_offsets) {
            assert_eq!(
                member.offset as usize, expected,
                "offset mismatch for uniform member {:?}",
                member.name
            );
        }
    }

    #[test]
    fn builtin_crt_shader_compiles_and_is_static() {
        let compiled = compile_shadertoy_glsl(builtin_shader_source(BuiltinShader::Crt))
            .expect("built-in CRT shader must compile");
        assert_eq!(compiled.animation, ShaderAnimation::Static);
    }

    #[test]
    fn animation_detection_distinguishes_static_and_time_varying_shaders() {
        let static_shader = compile_shadertoy_glsl(
            r#"
            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                vec2 uv = fragCoord / iResolution.xy;
                fragColor = texture2D(iChannel0, uv);
            }
            "#,
        )
        .unwrap();
        assert_eq!(static_shader.animation, ShaderAnimation::Static);

        for snippet in [
            "fragColor = vec4(sin(iTime), 0.0, 0.0, 1.0);",
            "fragColor = vec4(iTimeDelta, 0.0, 0.0, 1.0);",
            "fragColor = vec4(float(iFrame), 0.0, 0.0, 1.0);",
            "fragColor = vec4(iDate.w, 0.0, 0.0, 1.0);",
            "fragColor = vec4(iChannelTime[0], 0.0, 0.0, 1.0);",
        ] {
            let source =
                format!("void mainImage(out vec4 fragColor, in vec2 fragCoord) {{ {snippet} }}");
            let compiled = compile_shadertoy_glsl(&source).unwrap();
            assert_eq!(
                compiled.animation,
                ShaderAnimation::Continuous,
                "expected continuous animation for: {snippet}"
            );
        }
    }

    #[test]
    fn strips_version_directives_and_supports_helper_functions() {
        let source = r#"
            #version 330 core
            precision highp float;

            vec4 sampleShifted(vec2 uv, vec2 delta) {
                return texture(iChannel0, uv + delta);
            }

            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                vec2 uv = fragCoord / iResolution.xy;
                fragColor = sampleShifted(uv, vec2(0.0));
            }
        "#;
        let compiled =
            compile_shadertoy_glsl(source).expect("helper function shader should compile");
        assert_eq!(compiled.animation, ShaderAnimation::Static);
    }

    #[test]
    fn invalid_glsl_returns_diagnostic_error() {
        let err = compile_shadertoy_glsl(
            "void mainImage(out vec4 fragColor, in vec2 fragCoord) { broken(); }",
        )
        .err()
        .expect("invalid shader should fail");
        assert!(!err.is_empty());
    }
}
