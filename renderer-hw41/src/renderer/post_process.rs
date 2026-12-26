pub(crate) mod compiler;

use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use config41::ColorPalette;
use config41::CursorShape;
use config41::ShaderSource;
use palette::Srgb;
use renderer41::layout::FrameLayout;
use terminal41::TermSnapshot;
use wgpu::util::DeviceExt;

use self::compiler::ShaderAnimation;
use self::compiler::ShaderUniforms;
use self::compiler::builtin_shader_source;
use self::compiler::compile_shadertoy_glsl;

const MAX_SHADER_FILE_BYTES: u64 = 1024 * 1024;
const FULLSCREEN_VS_WGSL: &str = include_str!("post_process/fullscreen_vs.wgsl");
const BLIT_WGSL: &str = include_str!("post_process/blit.wgsl");

pub(crate) struct PostProcessFrameInput<'a> {
    pub(crate) surface_width: u32,
    pub(crate) surface_height: u32,
    pub(crate) tab_bar_height: f32,
    pub(crate) opacity: f32,
    pub(crate) focused: bool,
    pub(crate) now: Instant,
    pub(crate) snap: &'a TermSnapshot,
    pub(crate) layout: &'a FrameLayout,
    pub(crate) cursor_shape: Option<CursorShape>,
}

struct CompiledPass {
    pipeline: wgpu::RenderPipeline,
    animation: ShaderAnimation,
}

struct ShaderTexture {
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
}

struct PostProcessTargets {
    surface_width: u32,
    surface_height: u32,
    term_top: u32,
    term_height: u32,
    scene: ShaderTexture,
    ping: [ShaderTexture; 2],
}

struct ShaderFrameState {
    app_started: Instant,
    last_frame: Option<Instant>,
    frame_index: u32,
    uniforms: ShaderUniforms,
    last_cursor: Option<([f32; 4], [f32; 4])>,
    focused: bool,
}

impl ShaderFrameState {
    fn new(app_started: Instant) -> Self {
        Self {
            app_started,
            last_frame: None,
            frame_index: 0,
            uniforms: ShaderUniforms::default(),
            last_cursor: None,
            focused: true,
        }
    }

    fn reset_timeline(&mut self) {
        self.last_frame = None;
        self.frame_index = 0;
        self.last_cursor = None;
    }

    fn update_time(
        &mut self,
        now: Instant,
    ) -> f32 {
        let elapsed = now
            .saturating_duration_since(self.app_started)
            .as_secs_f32();
        let delta = self.last_frame.map_or(0.0, |prev| {
            now.saturating_duration_since(prev).as_secs_f32()
        });
        let frame_rate = if delta > 1e-6 { 1.0 / delta } else { 60.0 };
        self.last_frame = Some(now);
        self.uniforms.time = [elapsed, delta, frame_rate, self.frame_index as f32];
        self.uniforms.channel_time[0][0] = elapsed;
        self.uniforms.date = current_shader_date();
        self.frame_index = self.frame_index.wrapping_add(1);
        elapsed
    }
}

pub(crate) struct PostProcess {
    format: wgpu::TextureFormat,
    texture_layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,
    shader_pipeline_layout: wgpu::PipelineLayout,
    fullscreen_vs: wgpu::ShaderModule,
    blit_pipeline: wgpu::RenderPipeline,
    entry_v_range_buffer: wgpu::Buffer,
    entry_v_range_bind_group: wgpu::BindGroup,
    exit_v_range_bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    passes: Vec<CompiledPass>,
    targets: Option<PostProcessTargets>,
    state: ShaderFrameState,
}

impl PostProcess {
    pub(crate) fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        texture_layout: wgpu::BindGroupLayout,
        nearest_sampler: wgpu::Sampler,
        linear_sampler: wgpu::Sampler,
        app_started: Instant,
    ) -> Self {
        let uniform_size = std::mem::size_of::<ShaderUniforms>() as u64;
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("post_process_uniform_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(uniform_size),
                },
                count: None,
            }],
        });
        let shader_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("post_process_shader_layout"),
                bind_group_layouts: &[Some(&uniform_layout), Some(&texture_layout)],
                immediate_size: 0,
            });
        let fullscreen_vs = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("post_process_fullscreen_vs"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(FULLSCREEN_VS_WGSL)),
        });

        let blit_uniform_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("post_process_blit_uniform_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(16),
                    },
                    count: None,
                }],
            });
        let blit_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("post_process_blit_layout"),
            bind_group_layouts: &[Some(&blit_uniform_layout), Some(&texture_layout)],
            immediate_size: 0,
        });
        let blit_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("post_process_blit_shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(BLIT_WGSL)),
        });
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("post_process_blit_pipeline"),
            layout: Some(&blit_layout),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let entry_v_range_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("post_process_entry_v_range"),
            contents: bytemuck::cast_slice(&[1.0_f32, 0.0, 0.0, 0.0]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let entry_v_range_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post_process_entry_v_range_bg"),
            layout: &blit_uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: entry_v_range_buffer.as_entire_binding(),
            }],
        });

        let exit_v_range_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("post_process_exit_v_range"),
            contents: bytemuck::cast_slice(&[1.0_f32, 0.0, 0.0, 0.0]),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let exit_v_range_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post_process_exit_v_range_bg"),
            layout: &blit_uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: exit_v_range_buffer.as_entire_binding(),
            }],
        });

        let initial_uniforms = ShaderUniforms::default();
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("post_process_uniforms"),
            contents: bytemuck::bytes_of(&initial_uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post_process_uniforms_bg"),
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Self {
            format,
            texture_layout,
            nearest_sampler,
            linear_sampler,
            shader_pipeline_layout,
            fullscreen_vs,
            blit_pipeline,
            entry_v_range_buffer,
            entry_v_range_bind_group,
            exit_v_range_bind_group,
            uniform_buffer,
            uniform_bind_group,
            passes: Vec::new(),
            targets: None,
            state: ShaderFrameState::new(app_started),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        !self.passes.is_empty()
    }

    pub(crate) fn has_animated_shaders(&self) -> bool {
        self.passes
            .iter()
            .any(|pass| pass.animation == ShaderAnimation::Continuous)
    }

    pub(crate) fn invalidate_targets(&mut self) {
        self.targets = None;
    }

    /// Replace the active shader chain. Individual shaders that fail to read or
    /// compile are skipped and reported in the returned diagnostics so valid
    /// passes and GPU rendering keep working.
    pub(crate) fn set_shaders(
        &mut self,
        device: &wgpu::Device,
        sources: &[ShaderSource],
    ) -> Vec<String> {
        let mut passes = Vec::with_capacity(sources.len());
        let mut warnings = Vec::new();
        for source in sources {
            let (label, glsl) = match source {
                ShaderSource::Builtin(builtin) => (
                    format!("builtin:{builtin:?}"),
                    Cow::Borrowed(builtin_shader_source(*builtin)),
                ),
                ShaderSource::Path(path) => match read_shader_file(path) {
                    Ok(contents) => (path.display().to_string(), Cow::Owned(contents)),
                    Err(error) => {
                        let message = format!("shader {}: {error}", path.display());
                        warn!("{message}");
                        warnings.push(message);
                        continue;
                    }
                },
            };
            match self.compile_pass(device, &label, &glsl) {
                Ok(pass) => passes.push(pass),
                Err(error) => {
                    let message = format!("shader {label}: {error}");
                    warn!("{message}");
                    warnings.push(message);
                }
            }
        }
        self.passes = passes;
        if self.passes.is_empty() {
            self.targets = None;
        }
        self.state.reset_timeline();
        warnings
    }

    fn compile_pass(
        &self,
        device: &wgpu::Device,
        label: &str,
        glsl: &str,
    ) -> Result<CompiledPass, String> {
        let compiled = compile_shadertoy_glsl(glsl)?;
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let fragment_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Naga(Cow::Owned(compiled.module)),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&self.shader_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.fullscreen_vs,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_module,
                entry_point: Some("main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(format!("GPU pipeline creation failed: {error}"));
        }
        Ok(CompiledPass {
            pipeline,
            animation: compiled.animation,
        })
    }

    /// Update offscreen targets and Shadertoy uniforms for the next frame.
    /// Call before `submit_scene`.
    pub(crate) fn prepare_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        input: PostProcessFrameInput<'_>,
    ) {
        if self.passes.is_empty() {
            return;
        }
        let surface_w = input.surface_width.max(1);
        let surface_h = input.surface_height.max(1);
        let term_top = (input.tab_bar_height.round().max(0.0) as u32).min(surface_h);
        let term_h = surface_h.saturating_sub(term_top);
        if term_h == 0 {
            self.targets = None;
            return;
        }

        let needs_targets = !self.targets.as_ref().is_some_and(|targets| {
            targets.surface_width == surface_w
                && targets.surface_height == surface_h
                && targets.term_top == term_top
                && targets.term_height == term_h
        });
        if needs_targets {
            self.targets =
                Some(self.create_targets(device, surface_w, surface_h, term_top, term_h));
            let v_top_of_term = term_top as f32 / surface_h as f32;
            queue.write_buffer(
                &self.entry_v_range_buffer,
                0,
                bytemuck::cast_slice(&[1.0_f32, v_top_of_term, 0.0, 0.0]),
            );
        }

        let elapsed = self.state.update_time(input.now);
        let uniforms = &mut self.state.uniforms;
        let res = [surface_w as f32, term_h as f32, 1.0, input.opacity];
        uniforms.resolution = res;
        uniforms.channel_resolution[0] = [res[0], res[1], 1.0, 0.0];
        if self.state.focused != input.focused {
            self.state.focused = input.focused;
            uniforms.state[2] = elapsed;
        }
        uniforms.state[1] = if input.focused { 1.0 } else { 0.0 };

        update_palette_uniforms(uniforms, &input.snap.palette, input.opacity);
        update_cursor_uniforms(
            &mut self.state,
            input.snap,
            input.layout,
            input.cursor_shape,
            term_top,
            term_h,
            elapsed,
        );
        queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&self.state.uniforms),
        );
    }

    /// Advance time-based uniforms for an animated replay frame where terminal
    /// contents did not change.
    pub(crate) fn advance_time(
        &mut self,
        queue: &wgpu::Queue,
        now: Instant,
    ) {
        if self.passes.is_empty() || self.targets.is_none() {
            return;
        }
        self.state.update_time(now);
        queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&self.state.uniforms),
        );
    }

    /// Offscreen scene texture that `encode_terminal_scene` should draw into
    /// when post-processing is active for this frame.
    pub(crate) fn scene_view(&self) -> Option<&wgpu::TextureView> {
        (!self.passes.is_empty())
            .then_some(self.targets.as_ref())
            .flatten()
            .map(|targets| &targets.scene.view)
    }

    /// Run the crop/Y-flip entry pass, all compiled Shadertoy passes, and the
    /// exit Y-flip composite onto `dst_view`.
    pub(crate) fn encode(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        dst_view: &wgpu::TextureView,
        clear_color: wgpu::Color,
    ) {
        let Some(targets) = self.targets.as_ref() else {
            return;
        };
        if self.passes.is_empty() {
            return;
        }

        // Entry pass: crop [0..surface_w, term_top..surface_h] and flip Y into
        // Shadertoy bottom-left coordinates.
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("post_process_entry"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets.ping[0].view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.blit_pipeline);
            pass.set_bind_group(0, &self.entry_v_range_bind_group, &[]);
            pass.set_bind_group(1, &targets.scene.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        // Shadertoy passes: ping-pong in bottom-left orientation.
        let mut src_idx = 0usize;
        for compiled in &self.passes {
            let dst_idx = 1 - src_idx;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("post_process_shader"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets.ping[dst_idx].view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&compiled.pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.set_bind_group(1, &targets.ping[src_idx].bind_group, &[]);
            pass.draw(0..3, 0..1);
            src_idx = dst_idx;
        }

        // Exit pass: clear the target and flip the shaded terminal region back
        // right-side-up into [0..surface_w, term_top..surface_h].
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("post_process_exit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: dst_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_viewport(
                0.0,
                targets.term_top as f32,
                targets.surface_width as f32,
                targets.term_height as f32,
                0.0,
                1.0,
            );
            pass.set_pipeline(&self.blit_pipeline);
            pass.set_bind_group(0, &self.exit_v_range_bind_group, &[]);
            pass.set_bind_group(1, &targets.ping[src_idx].bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    fn create_targets(
        &self,
        device: &wgpu::Device,
        surface_width: u32,
        surface_height: u32,
        term_top: u32,
        term_height: u32,
    ) -> PostProcessTargets {
        let make = |width: u32, height: u32, sampler: &wgpu::Sampler, label| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: width.max(1),
                    height: height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &self.texture_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            ShaderTexture { view, bind_group }
        };

        let scene = make(
            surface_width,
            surface_height,
            &self.nearest_sampler,
            "post_process_scene",
        );
        // Ping-pong textures use the linear sampler so Shadertoy shaders get
        // smooth bilinear sampling on iChannel0; at exact texel centers during
        // exit blit, linear filtering preserves pixels 1:1.
        let ping = [
            make(
                surface_width,
                term_height,
                &self.linear_sampler,
                "post_process_ping_0",
            ),
            make(
                surface_width,
                term_height,
                &self.linear_sampler,
                "post_process_ping_1",
            ),
        ];

        PostProcessTargets {
            surface_width,
            surface_height,
            term_top,
            term_height,
            scene,
            ping,
        }
    }
}

fn read_shader_file(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|error| format!("cannot open file: {error}"))?;
    let mut limited = file.take(MAX_SHADER_FILE_BYTES + 1);
    let mut contents = String::new();
    limited
        .read_to_string(&mut contents)
        .map_err(|error| format!("cannot read file as UTF-8: {error}"))?;
    if contents.len() as u64 > MAX_SHADER_FILE_BYTES {
        return Err(format!(
            "file exceeds maximum shader size of {MAX_SHADER_FILE_BYTES} bytes"
        ));
    }
    Ok(contents)
}

fn srgb_to_vec4(
    color: Srgb<u8>,
    alpha: f32,
) -> [f32; 4] {
    [
        f32::from(color.red) / 255.0,
        f32::from(color.green) / 255.0,
        f32::from(color.blue) / 255.0,
        alpha,
    ]
}

fn update_palette_uniforms(
    uniforms: &mut ShaderUniforms,
    palette: &ColorPalette,
    opacity: f32,
) {
    uniforms.background_color = srgb_to_vec4(palette.bg, opacity);
    uniforms.foreground_color = srgb_to_vec4(palette.fg, 1.0);
    for (index, slot) in uniforms.palette.iter_mut().enumerate() {
        *slot = srgb_to_vec4(palette.ansi[index], 0.0);
    }
}

fn update_cursor_uniforms(
    state: &mut ShaderFrameState,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    shape: Option<CursorShape>,
    term_top: u32,
    term_height: u32,
    elapsed: f32,
) {
    let Some(cursor) = snap.cursor else {
        return;
    };
    let shape = shape.unwrap_or(snap.cursor_style.shape);
    let Some(([cx, cy_top_surface, cw, ch], color)) =
        renderer41::paint::cursor_rect_and_color(snap, cursor, shape, layout)
    else {
        return;
    };
    // Ghostty / Shadertoy convention: .x = left, .y = top edge measured upward
    // from the bottom of the terminal viewport, .z = width, .w = height.
    let y_in_term = cy_top_surface - term_top as f32;
    let current = [cx, term_height as f32 - y_in_term, cw, ch];
    let current_color = [
        f32::from(color.color.red) / 255.0,
        f32::from(color.color.green) / 255.0,
        f32::from(color.color.blue) / 255.0,
        f32::from(color.alpha) / 255.0,
    ];

    match state.last_cursor {
        Some((prev_rect, prev_color)) if prev_rect != current => {
            state.uniforms.previous_cursor = prev_rect;
            state.uniforms.previous_cursor_color = prev_color;
            state.uniforms.state[0] = elapsed;
            state.last_cursor = Some((current, current_color));
        }
        Some(_) => {
            state.last_cursor = Some((current, current_color));
        }
        None => {
            state.uniforms.previous_cursor = current;
            state.uniforms.previous_cursor_color = current_color;
            state.uniforms.state[0] = elapsed;
            state.last_cursor = Some((current, current_color));
        }
    }
    state.uniforms.current_cursor = current;
    state.uniforms.current_cursor_color = current_color;
}

/// Shadertoy `iDate`: `(year, month_0_based, day_1_based,
/// seconds_since_midnight)` in UTC.
fn current_shader_date() -> [f32; 4] {
    let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return [1970.0, 0.0, 1.0, 0.0];
    };
    let total_secs = duration.as_secs();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = (total_secs % 86_400) as f32 + duration.subsec_nanos() as f32 * 1e-9;
    let (year, month_1_based, day) = civil_from_days(days);
    [
        year as f32,
        (month_1_based - 1) as f32,
        day as f32,
        secs_of_day,
    ]
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use config41::BuiltinShader;
    use wgpu::TextureFormat;

    use super::*;

    fn test_post_process(device: &wgpu::Device) -> PostProcess {
        let texture_layout = crate::renderer::filterable_texture_layout(device, "test_pp_tex");
        let nearest = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        PostProcess::new(
            device,
            TextureFormat::Rgba8Unorm,
            texture_layout,
            nearest,
            linear,
            Instant::now(),
        )
    }

    fn readback_rgba(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        width: u32,
        height: u32,
    ) -> Vec<[u8; 4]> {
        let bytes_per_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(bytes_per_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((width * height) as usize);
        for row in 0..height as usize {
            let row_start = row * bytes_per_row as usize;
            for col in 0..width as usize {
                let offset = row_start + col * 4;
                out.push([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]);
            }
        }
        drop(data);
        buffer.unmap();
        out
    }

    fn upload_rgba_rows(
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        width: u32,
        height: u32,
        pixels: &[[u8; 4]],
    ) {
        let bytes: &[u8] = bytemuck::cast_slice(pixels);
        queue.write_texture(
            texture.as_image_copy(),
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    fn write_test_scene(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        pixels: &[[u8; 4]],
    ) {
        let staging = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("staging_scene"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        upload_rgba_rows(queue, &staging, width, height, pixels);
        let blitter = wgpu::util::TextureBlitter::new(device, TextureFormat::Rgba8Unorm);
        let staging_view = staging.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        blitter.copy(device, &mut encoder, &staging_view, scene_view);
        queue.submit([encoder.finish()]);
    }

    fn dummy_snapshot() -> TermSnapshot {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        output.read().as_ref().clone()
    }

    fn dummy_layout(tab_bar_h: f32) -> FrameLayout {
        FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        }
    }

    #[test]
    fn civil_date_matches_known_epoch_and_leap_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
    }

    #[test]
    fn cursor_uniforms_use_bottom_left_yup_coordinates_and_track_movement() {
        let started = Instant::now();
        let mut state = ShaderFrameState::new(started);
        let mut snap = dummy_snapshot();
        let layout = dummy_layout(24.0);
        // Terminal viewport: height = 100 - 24 = 76 px, term_top = 24.
        snap.cursor = Some((0, 2));
        update_cursor_uniforms(&mut state, &snap, &layout, None, 24, 76, 1.5);
        // Row 0 is at the top of the terminal viewport: y_top_yup = 76.0.
        assert_eq!(state.uniforms.current_cursor, [16.0, 76.0, 8.0, 16.0]);
        assert_eq!(state.uniforms.previous_cursor, [16.0, 76.0, 8.0, 16.0]);
        assert_eq!(state.uniforms.state[0], 1.5);

        // Moving to row 2 shifts top edge down by 32 px -> y_top_yup = 44.0.
        snap.cursor = Some((2, 5));
        update_cursor_uniforms(&mut state, &snap, &layout, None, 24, 76, 2.25);
        assert_eq!(state.uniforms.current_cursor, [40.0, 44.0, 8.0, 16.0]);
        assert_eq!(state.uniforms.previous_cursor, [16.0, 76.0, 8.0, 16.0]);
        assert_eq!(state.uniforms.state[0], 2.25);
    }

    #[test]
    fn cursor_uniforms_match_rendered_bar_width_wide_glyph_span_and_cell_color() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        // Reverse-video red-on-blue wide glyph at row 0, col 0.
        term.process("\x1b[7;38;2;255;0;0;48;2;0;0;255m中".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        std::sync::Arc::make_mut(&mut snap.palette).cursor = None;
        snap.cursor = Some((0, 0));

        let mut state = ShaderFrameState::new(Instant::now());
        let layout = dummy_layout(0.0);

        // Block cursor covers both columns of the wide glyph and uses the
        // reverse-video cell foreground (blue).
        update_cursor_uniforms(
            &mut state,
            &snap,
            &layout,
            Some(CursorShape::Block),
            0,
            64,
            1.0,
        );
        assert_eq!(state.uniforms.current_cursor, [0.0, 64.0, 16.0, 16.0]);
        assert_eq!(state.uniforms.current_cursor_color, [0.0, 0.0, 1.0, 1.0]);

        // Beam cursor in an 8px cell matches bar_cursor_rect's 2px minimum.
        update_cursor_uniforms(
            &mut state,
            &snap,
            &layout,
            Some(CursorShape::Beam),
            0,
            64,
            2.0,
        );
        assert_eq!(state.uniforms.current_cursor, [0.0, 64.0, 2.0, 16.0]);
        assert_eq!(state.uniforms.previous_cursor, [0.0, 64.0, 16.0, 16.0]);
        assert_eq!(state.uniforms.previous_cursor_color, [0.0, 0.0, 1.0, 1.0]);

        // Underline cursor spans the wide glyph with bar_cursor_rect's 2px
        // height.
        update_cursor_uniforms(
            &mut state,
            &snap,
            &layout,
            Some(CursorShape::Underline),
            0,
            64,
            3.0,
        );
        assert_eq!(state.uniforms.current_cursor, [0.0, 50.0, 16.0, 2.0]);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn passthrough_shader_preserves_terminal_orientation_and_isolates_tab_bar() {
        let (device, queue) = crate::graphics_device();
        let mut pp = test_post_process(&device);
        let dir = tempfile::tempdir().unwrap();
        let shader_path = dir.path().join("passthrough.glsl");
        // Verify Shadertoy bottom-left orientation: lower half of terminal gets
        // fragCoord.y < iResolution.y * 0.5, upper half gets >= 0.5.
        std::fs::write(
            &shader_path,
            r#"
            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                vec2 uv = fragCoord / iResolution.xy;
                fragColor = texture(iChannel0, uv);
            }
            "#,
        )
        .unwrap();

        let warnings = pp.set_shaders(&device, &[ShaderSource::Path(shader_path)]);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(pp.is_active());
        assert!(!pp.has_animated_shaders());

        let (width, height, tab_bar_h) = (16u32, 24u32, 8u32);
        let snap = dummy_snapshot();
        let layout = dummy_layout(tab_bar_h as f32);
        pp.prepare_frame(
            &device,
            &queue,
            PostProcessFrameInput {
                surface_width: width,
                surface_height: height,
                tab_bar_height: tab_bar_h as f32,
                opacity: 1.0,
                focused: true,
                now: Instant::now(),
                snap: &snap,
                layout: &layout,
                cursor_shape: None,
            },
        );

        // Paint distinct bands into the raw scene texture:
        // rows 0..8   (tab bar strip): green (should be ignored by shader)
        // rows 8..16  (top half of terminal): red
        // rows 16..24 (bottom half of terminal): blue
        let mut pixels = vec![[0u8; 4]; (width * height) as usize];
        for y in 0..height {
            let color = if y < tab_bar_h {
                [0, 255, 0, 255]
            } else if y < 16 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            for x in 0..width {
                pixels[(y * width + x) as usize] = color;
            }
        }
        write_test_scene(
            &device,
            &queue,
            pp.scene_view().expect("scene view"),
            width,
            height,
            &pixels,
        );

        let dst = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dst"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dst_view = dst.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        pp.encode(&mut encoder, &dst_view, wgpu::Color::BLACK);
        queue.submit([encoder.finish()]);

        let out = readback_rgba(&device, &queue, &dst, width, height);
        // Tab bar strip stays at the clear color (black) ready for chrome draw.
        assert_eq!(out[(2 * width + 4) as usize], [0, 0, 0, 255]);
        // Top half of terminal stays red (not flipped!).
        assert_eq!(out[(10 * width + 4) as usize], [255, 0, 0, 255]);
        // Bottom half of terminal stays blue (not flipped!).
        assert_eq!(out[(20 * width + 4) as usize], [0, 0, 255, 255]);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn shadertoy_fragcoord_and_cursor_use_bottom_left_origin_on_gpu() {
        let (device, queue) = crate::graphics_device();
        let mut pp = test_post_process(&device);
        let dir = tempfile::tempdir().unwrap();
        let shader_path = dir.path().join("coords.glsl");
        // Paint top half (fragCoord.y >= H/2) red, bottom half blue, and pixels
        // inside iCurrentCursor green.
        std::fs::write(
            &shader_path,
            r#"
            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                bool inCursor = fragCoord.x >= iCurrentCursor.x
                    && fragCoord.x < iCurrentCursor.x + iCurrentCursor.z
                    && fragCoord.y <= iCurrentCursor.y
                    && fragCoord.y > iCurrentCursor.y - iCurrentCursor.w;
                if (inCursor) {
                    fragColor = vec4(0.0, 1.0, 0.0, 1.0);
                } else if (fragCoord.y >= iResolution.y * 0.5) {
                    fragColor = vec4(1.0, 0.0, 0.0, 1.0);
                } else {
                    fragColor = vec4(0.0, 0.0, 1.0, 1.0);
                }
            }
            "#,
        )
        .unwrap();

        let warnings = pp.set_shaders(&device, &[ShaderSource::Path(shader_path)]);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        let (width, height, tab_bar_h) = (32u32, 40u32, 8u32);
        let mut snap = dummy_snapshot();
        // Cursor at row 0, col 1 -> x in [8, 16), y_surface in [8, 24).
        snap.cursor = Some((0, 1));
        let layout = dummy_layout(tab_bar_h as f32);
        pp.prepare_frame(
            &device,
            &queue,
            PostProcessFrameInput {
                surface_width: width,
                surface_height: height,
                tab_bar_height: tab_bar_h as f32,
                opacity: 1.0,
                focused: true,
                now: Instant::now(),
                snap: &snap,
                layout: &layout,
                cursor_shape: None,
            },
        );

        let dst = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dst_coords"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dst_view = dst.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        pp.encode(&mut encoder, &dst_view, wgpu::Color::BLACK);
        queue.submit([encoder.finish()]);

        let out = readback_rgba(&device, &queue, &dst, width, height);
        // Inside cursor cell (row 0, col 1 -> surface y=12, x=12): green.
        assert_eq!(out[(12 * width + 12) as usize], [0, 255, 0, 255]);
        // Top half of terminal outside cursor (surface y=12, x=24): red.
        assert_eq!(out[(12 * width + 24) as usize], [255, 0, 0, 255]);
        // Bottom half of terminal (surface y=32, x=24): blue.
        assert_eq!(out[(32 * width + 24) as usize], [0, 0, 255, 255]);
    }

    #[test]
    #[ignore = "requires a graphics adapter"]
    fn shader_chain_and_builtin_crt_execute_on_gpu() {
        let (device, queue) = crate::graphics_device();
        let mut pp = test_post_process(&device);
        let dir = tempfile::tempdir().unwrap();
        let invert = dir.path().join("invert.glsl");
        std::fs::write(
            &invert,
            r#"
            void mainImage(out vec4 fragColor, in vec2 fragCoord) {
                vec2 uv = fragCoord / iResolution.xy;
                vec4 c = texture(iChannel0, uv);
                fragColor = vec4(1.0 - c.rgb, c.a);
            }
            "#,
        )
        .unwrap();
        let broken = dir.path().join("broken.glsl");
        std::fs::write(&broken, "not valid glsl").unwrap();

        let warnings = pp.set_shaders(
            &device,
            &[
                ShaderSource::Path(invert),
                ShaderSource::Path(broken),
                ShaderSource::Builtin(BuiltinShader::Crt),
            ],
        );
        // Broken pass is skipped with one warning while the two valid passes
        // run.
        assert_eq!(warnings.len(), 1);
        assert_eq!(pp.passes.len(), 2);

        let (width, height, tab_bar_h) = (64u32, 64u32, 16u32);
        let snap = dummy_snapshot();
        let layout = dummy_layout(tab_bar_h as f32);
        pp.prepare_frame(
            &device,
            &queue,
            PostProcessFrameInput {
                surface_width: width,
                surface_height: height,
                tab_bar_height: tab_bar_h as f32,
                opacity: 1.0,
                focused: true,
                now: Instant::now(),
                snap: &snap,
                layout: &layout,
                cursor_shape: None,
            },
        );

        let pixels = vec![[200, 200, 200, 255]; (width * height) as usize];
        write_test_scene(
            &device,
            &queue,
            pp.scene_view().expect("scene view"),
            width,
            height,
            &pixels,
        );

        let dst = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dst_crt"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dst_view = dst.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        pp.encode(&mut encoder, &dst_view, wgpu::Color::TRANSPARENT);
        queue.submit([encoder.finish()]);

        let out = readback_rgba(&device, &queue, &dst, width, height);
        // Tab bar strip untouched (clear transparent).
        assert_eq!(out[(4 * width + 32) as usize], [0, 0, 0, 0]);
        // Center of terminal received inverted + CRT-shaded opaque output.
        let center = out[(40 * width + 32) as usize];
        assert_eq!(center[3], 255);
        assert_ne!(center, [200, 200, 200, 255]);
    }
}
