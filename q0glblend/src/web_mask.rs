//! WebGL2 offscreen compositing. Uses the desktop shaders and keeps mask,
//! group-opacity, blend, blur and glow operations on the GPU at canvas resolution.
use super::*;
use std::cell::RefCell;

thread_local! {
    static RESOURCES: RefCell<HashMap<usize, Option<Resources>>> = RefCell::new(HashMap::new());
    static ERROR: RefCell<Option<String>> = RefCell::new(None);
}

pub(super) fn take_error() -> Option<String> {
    ERROR.with(|error| error.borrow_mut().take())
}

pub(super) fn record_error(error: String) {
    ERROR.with(|slot| *slot.borrow_mut() = Some(error));
}

/// The canvas-sized target keeps egui and nested callbacks in the same pixel
/// coordinates while an ordered group of shapes is painted.
#[must_use]
pub struct LayerOpacity<'a> {
    painter: &'a Painter,
    rect: Rect,
    fx: q0s_format::v2::PlacementFx,
    scale: f32,
}

pub fn begin_layer_opacity(painter: &Painter, opacity: f32) -> Option<LayerOpacity<'_>> {
    begin_group_effects(
        painter,
        q0s_format::v2::PlacementFx {
            opacity,
            ..q0s_format::v2::PlacementFx::default()
        },
        1.0,
    )
}

pub fn begin_group_effects(
    painter: &Painter,
    fx: q0s_format::v2::PlacementFx,
    scale: f32,
) -> Option<LayerOpacity<'_>> {
    begin_group_effects_in_rect(painter, painter.clip_rect(), fx, scale)
}

pub fn begin_group_effects_in_rect(
    painter: &Painter,
    rect: Rect,
    fx: q0s_format::v2::PlacementFx,
    scale: f32,
) -> Option<LayerOpacity<'_>> {
    if fx.is_identity() || !supports_gpu_group_fx(fx) {
        return None;
    }
    let rect = rect.intersect(painter.clip_rect());
    if !rect.is_finite() || !rect.is_positive() {
        return None;
    }
    let callback = egui_glow::CallbackFn::new(move |info, painter| {
        let region = callback_region(
            info.viewport,
            info.clip_rect,
            info.pixels_per_point,
            info.screen_size_px,
        );
        with_resources(painter.gl(), |resources| unsafe {
            resources.begin_opacity(painter.gl(), info.screen_size_px, region);
        });
    });
    painter.add(Shape::Callback(PaintCallback {
        rect,
        callback: Arc::new(callback),
    }));
    Some(LayerOpacity {
        painter,
        rect,
        fx,
        scale,
    })
}

impl Drop for LayerOpacity<'_> {
    fn drop(&mut self) {
        let fx = self.fx;
        let scale = self.scale;
        let rect = self.rect;
        let callback = egui_glow::CallbackFn::new(move |info, painter| {
            with_resources(painter.gl(), |resources| unsafe {
                resources.finish_group_effects(
                    painter.gl(),
                    fx,
                    scale,
                    info.pixels_per_point,
                    info.screen_size_px,
                );
            });
        });
        self.painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

pub(super) fn paint(
    painter: &Painter,
    rect: Rect,
    masks: Vec<Vec<VectorGroupPrimitive>>,
    placements: Vec<VectorMaskedPlacement>,
) {
    let masks = Arc::new(masks);
    let placements = Arc::new(placements);
    let callback = egui_glow::CallbackFn::new(move |info, painter| {
        let Some(region) = callback_region(
            info.viewport,
            info.clip_rect,
            info.pixels_per_point,
            info.screen_size_px,
        ) else {
            return;
        };
        with_resources(painter.gl(), |resources| unsafe {
            resources.paint(
                painter,
                &masks,
                &placements,
                region,
                info.pixels_per_point,
                info.screen_size_px,
            );
        });
    });
    painter.add(Shape::Callback(PaintCallback {
        rect,
        callback: Arc::new(callback),
    }));
}

pub(super) fn paint_fx(
    painter: &Painter,
    rect: Rect,
    primitives: Vec<VectorGroupPrimitive>,
    blend_mode: BlendMode,
    opacity: f32,
    fx: VectorGroupFx,
) {
    if !fx.has_blur() && !fx.has_glow() {
        paint(
            painter,
            rect,
            Vec::new(),
            vec![VectorMaskedPlacement {
                primitives,
                blend_mode,
                opacity,
            }],
        );
        return;
    }
    let primitives = Arc::new(primitives);
    let callback = egui_glow::CallbackFn::new(move |info, painter| {
        let Some(region) = callback_region(
            info.viewport,
            info.clip_rect,
            info.pixels_per_point,
            info.screen_size_px,
        ) else {
            return;
        };
        with_resources(painter.gl(), |resources| unsafe {
            resources.paint_vector_group_fx(
                painter,
                &primitives,
                blend_mode,
                opacity,
                fx,
                region,
                info.pixels_per_point,
                info.screen_size_px,
            );
        });
    });
    painter.add(Shape::Callback(PaintCallback {
        rect,
        callback: Arc::new(callback),
    }));
}

pub(super) fn gradient(painter: &Painter, rect: Rect, mesh: Arc<Mesh>, paint: GradientMeshPaint) {
    gradient_run(painter, rect, vec![(mesh, paint)]);
}

pub(super) fn gradient_run(
    painter: &Painter,
    rect: Rect,
    items: Vec<(Arc<Mesh>, GradientMeshPaint)>,
) {
    if items.is_empty() {
        return;
    }
    let items = Arc::new(items);
    let callback = egui_glow::CallbackFn::new(move |info, painter| {
        let Some(region) = callback_region(
            info.viewport,
            info.clip_rect,
            info.pixels_per_point,
            info.screen_size_px,
        ) else {
            return;
        };
        let gl = painter.gl();
        with_resources(gl, |resources| unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, resources.output_framebuffer());
            gl.viewport(
                0,
                0,
                info.screen_size_px[0] as i32,
                info.screen_size_px[1] as i32,
            );
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(region.left, region.bottom, region.width, region.height);
            resources.blending(gl);
            let screen_size = [
                info.screen_size_px[0] as f32 / info.pixels_per_point,
                info.screen_size_px[1] as f32 / info.pixels_per_point,
            ];
            resources.begin_gradients(gl, screen_size, [0.0; 2], false);
            for (mesh, paint) in items.iter() {
                resources.draw_gradient_bound(gl, mesh, paint);
            }
            gl.bind_vertex_array(None);
        });
    });
    painter.add(Shape::Callback(PaintCallback {
        rect,
        callback: Arc::new(callback),
    }));
}

fn with_resources(gl: &Arc<glow::Context>, draw: impl FnOnce(&mut Resources)) {
    RESOURCES.with(|all| {
        let mut all = all.borrow_mut();
        let entry = all
            .entry(Arc::as_ptr(gl) as usize)
            .or_insert_with(|| unsafe {
                Resources::new(gl)
                    .map_err(|error| record_error(format!("webgl compositor: {error}")))
                    .ok()
            });
        if let Some(resources) = entry {
            draw(resources);
        }
    });
}

struct Target {
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
}
struct OpacityTarget {
    resolved: Target,
    msaa: glow::Framebuffer,
    color: glow::Renderbuffer,
    size: [u32; 2],
}

impl OpacityTarget {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        Ok(Self {
            resolved: Target {
                texture: gl.create_texture()?,
                framebuffer: gl.create_framebuffer()?,
            },
            msaa: gl.create_framebuffer()?,
            color: gl.create_renderbuffer()?,
            size: [0; 2],
        })
    }

    unsafe fn resize(
        &mut self,
        gl: &glow::Context,
        size: [u32; 2],
        samples: i32,
    ) -> Result<(), String> {
        if self.size == size {
            return Ok(());
        }
        let [w, h] = size.map(|n| n as i32);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.resolved.texture));
        for parameter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::NEAREST as i32);
        }
        for parameter in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::CLAMP_TO_EDGE as i32);
        }
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            w,
            h,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.resolved.framebuffer));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(self.resolved.texture),
            0,
        );
        if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
            return Err("could not allocate a WebGL opacity texture".into());
        }
        gl.bind_renderbuffer(glow::RENDERBUFFER, Some(self.color));
        gl.renderbuffer_storage_multisample(glow::RENDERBUFFER, samples, glow::RGBA8, w, h);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.msaa));
        gl.framebuffer_renderbuffer(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::RENDERBUFFER,
            Some(self.color),
        );
        if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
            return Err("could not allocate a multisample WebGL opacity target".into());
        }
        self.size = size;
        Ok(())
    }
}

const OPACITY_VERTEX: &str = r#"#version 140
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    gl_Position = vec4(2.0 * corner - 1.0, 0.0, 1.0);
}
"#;

const OPACITY_FRAGMENT: &str = r#"#version 140
uniform sampler2D u_source;
uniform float u_opacity;
out vec4 out_color;
void main() {
    out_color = texelFetch(u_source, ivec2(gl_FragCoord.xy), 0) * u_opacity;
}
"#;

const TINT_VERTEX: &str = r#"#version 140
out vec2 v_uv;
void main() {
    vec2 p;
    if (gl_VertexID == 0) p = vec2(-1.0, -1.0);
    else if (gl_VertexID == 1) p = vec2(1.0, -1.0);
    else if (gl_VertexID == 2) p = vec2(-1.0, 1.0);
    else p = vec2(1.0, 1.0);
    gl_Position = vec4(p, 0.0, 1.0);
    v_uv = vec2((p.x + 1.0) * 0.5, (p.y + 1.0) * 0.5);
}
"#;

const TINT_FRAGMENT: &str = r#"#version 140
uniform sampler2D u_source;
uniform vec2 u_uv_max;
uniform vec3 u_tint_color;
uniform float u_tint_amount;
in vec2 v_uv;
out vec4 out_color;
void main() {
    vec4 src = texture(u_source, v_uv * u_uv_max);
    out_color = vec4(mix(src.rgb, u_tint_color * src.a, u_tint_amount), src.a);
}
"#;

struct GradientBuffers {
    source: std::sync::Weak<Mesh>,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    bytes: usize,
    last_used: u64,
}
const VECTOR_BUFFER_BUDGET: usize = 32 * 1024 * 1024;

struct SolidUniforms {
    ppp: Option<glow::UniformLocation>,
    origin: Option<glow::UniformLocation>,
    size: Option<glow::UniformLocation>,
}

struct TexturedUniforms {
    ppp: Option<glow::UniformLocation>,
    origin: Option<glow::UniformLocation>,
    size: Option<glow::UniformLocation>,
    texture: Option<glow::UniformLocation>,
    srgb: Option<glow::UniformLocation>,
    color_scale: Option<glow::UniformLocation>,
    color_offset: Option<glow::UniformLocation>,
}

struct MultiplyUniforms {
    source: Option<glow::UniformLocation>,
    mask: Option<glow::UniformLocation>,
}

struct CompositeUniforms {
    source: Option<glow::UniformLocation>,
    backdrop: Option<glow::UniformLocation>,
    mode: Option<glow::UniformLocation>,
    passthrough: Option<glow::UniformLocation>,
    source_mask_enabled: Option<glow::UniformLocation>,
    source_srgb: Option<glow::UniformLocation>,
    source_uv_min: Option<glow::UniformLocation>,
    source_uv_max: Option<glow::UniformLocation>,
    backdrop_uv_min: Option<glow::UniformLocation>,
    backdrop_uv_max: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
}

struct GradientUniforms {
    screen_size: Option<glow::UniformLocation>,
    screen_offset: Option<glow::UniformLocation>,
    offscreen: Option<glow::UniformLocation>,
    source_origin: Option<glow::UniformLocation>,
    target_origin: Option<glow::UniformLocation>,
    linear: Option<glow::UniformLocation>,
    inverse_linear: Option<glow::UniformLocation>,
    inverse_translation: Option<glow::UniformLocation>,
    kind: Option<glow::UniformLocation>,
    stop_count: Option<glow::UniformLocation>,
    stops: Option<glow::UniformLocation>,
    uniform_flag: Option<glow::UniformLocation>,
    uniform_color: Option<glow::UniformLocation>,
    tint: Option<glow::UniformLocation>,
    additive: Option<glow::UniformLocation>,
    color_scale: Option<glow::UniformLocation>,
    color_offset: Option<glow::UniformLocation>,
}

struct OpacityUniforms {
    source: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
}

struct FilterUniforms {
    source: Option<glow::UniformLocation>,
    uv_max: Option<glow::UniformLocation>,
    texel: Option<glow::UniformLocation>,
    direction: Option<glow::UniformLocation>,
    radius: Option<glow::UniformLocation>,
}

struct CombineUniforms {
    body: Option<glow::UniformLocation>,
    glow: Option<glow::UniformLocation>,
    body_uv_max: Option<glow::UniformLocation>,
    glow_uv_max: Option<glow::UniformLocation>,
    glow_color: Option<glow::UniformLocation>,
    glow_strength: Option<glow::UniformLocation>,
}

struct TintUniforms {
    source: Option<glow::UniformLocation>,
    uv_max: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
    amount: Option<glow::UniformLocation>,
}

struct Resources {
    solid: glow::Program,
    solid_u: SolidUniforms,
    textured: glow::Program,
    textured_u: TexturedUniforms,
    multiply: glow::Program,
    multiply_u: MultiplyUniforms,
    composite: glow::Program,
    composite_u: CompositeUniforms,
    gradient: glow::Program,
    gradient_u: GradientUniforms,
    opacity_program: glow::Program,
    opacity_u: OpacityUniforms,
    filter_program: glow::Program,
    filter_u: FilterUniforms,
    combine_program: glow::Program,
    combine_u: CombineUniforms,
    tint_program: glow::Program,
    tint_u: TintUniforms,
    opacity_targets: Vec<OpacityTarget>,
    opacity_regions: Vec<Option<CallbackRegion>>,
    stops: glow::Texture,
    stop_data: Vec<f32>,
    uploaded_stops: Vec<GradientStop>,
    gradients: HashMap<usize, GradientBuffers>,
    gradient_bytes: usize,
    gradient_clock: u64,
    vertex_scratch: Vec<f32>,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    /// Slots 0..=2 are scratch/mask targets, slot 3 is the backdrop copy.
    targets: Vec<Target>,
    /// Dedicated 3-slot filter targets for separable blur + glow combine.
    filter_targets: Vec<Target>,
    filter_size: (i32, i32),
    msaa: glow::Framebuffer,
    color: glow::Renderbuffer,
    size: (i32, i32),
    backdrop_size: (i32, i32),
    samples: i32,
}

unsafe fn bytes<T>(data: &[T]) -> &[u8] {
    std::slice::from_raw_parts(data.as_ptr().cast(), std::mem::size_of_val(data))
}

impl Resources {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let mut targets = Vec::new();
        for i in 0..4 {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            let filter = if i < 3 { glow::LINEAR } else { glow::NEAREST } as i32;
            for parameter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, filter);
            }
            for parameter in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::CLAMP_TO_EDGE as i32);
            }
            targets.push(Target {
                texture,
                framebuffer: gl.create_framebuffer()?,
            });
        }
        let mut filter_targets = Vec::new();
        for _ in 0..3 {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for parameter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::LINEAR as i32);
            }
            for parameter in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::CLAMP_TO_EDGE as i32);
            }
            filter_targets.push(Target {
                texture,
                framebuffer: gl.create_framebuffer()?,
            });
        }
        let stops = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(stops));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA32F as i32,
            256,
            2,
            0,
            glow::RGBA,
            glow::FLOAT,
            None,
        );

        let solid = create_group_program(gl)?;
        let solid_u = SolidUniforms {
            ppp: gl.get_uniform_location(solid, "u_pixels_per_point"),
            origin: gl.get_uniform_location(solid, "u_region_origin_px"),
            size: gl.get_uniform_location(solid, "u_region_size_px"),
        };

        let textured = create_group_textured_program(gl)?;
        let textured_u = TexturedUniforms {
            ppp: gl.get_uniform_location(textured, "u_pixels_per_point"),
            origin: gl.get_uniform_location(textured, "u_region_origin_px"),
            size: gl.get_uniform_location(textured, "u_region_size_px"),
            texture: gl.get_uniform_location(textured, "u_texture"),
            srgb: gl.get_uniform_location(textured, "u_srgb_texture"),
            color_scale: gl.get_uniform_location(textured, "u_color_scale"),
            color_offset: gl.get_uniform_location(textured, "u_color_offset"),
        };

        let multiply = create_mask_apply_program(gl)?;
        let multiply_u = MultiplyUniforms {
            source: gl.get_uniform_location(multiply, "u_source"),
            mask: gl.get_uniform_location(multiply, "u_mask"),
        };

        let composite = create_program(gl)?;
        let composite_u = CompositeUniforms {
            source: gl.get_uniform_location(composite, "u_source"),
            backdrop: gl.get_uniform_location(composite, "u_backdrop"),
            mode: gl.get_uniform_location(composite, "u_mode"),
            passthrough: gl.get_uniform_location(composite, "u_passthrough"),
            source_mask_enabled: gl.get_uniform_location(composite, "u_source_mask_enabled"),
            source_srgb: gl.get_uniform_location(composite, "u_source_srgb"),
            source_uv_min: gl.get_uniform_location(composite, "u_source_uv_min"),
            source_uv_max: gl.get_uniform_location(composite, "u_source_uv_max"),
            backdrop_uv_min: gl.get_uniform_location(composite, "u_backdrop_uv_min"),
            backdrop_uv_max: gl.get_uniform_location(composite, "u_backdrop_uv_max"),
            opacity: gl.get_uniform_location(composite, "u_opacity"),
        };

        let gradient = create_gradient_program(gl)?;
        let gradient_u = GradientUniforms {
            screen_size: gl.get_uniform_location(gradient, "u_screen_size"),
            screen_offset: gl.get_uniform_location(gradient, "u_screen_offset"),
            offscreen: gl.get_uniform_location(gradient, "u_offscreen"),
            source_origin: gl.get_uniform_location(gradient, "u_source_origin"),
            target_origin: gl.get_uniform_location(gradient, "u_target_origin"),
            linear: gl.get_uniform_location(gradient, "u_linear"),
            inverse_linear: gl.get_uniform_location(gradient, "u_gradient_inverse_linear"),
            inverse_translation: gl
                .get_uniform_location(gradient, "u_gradient_inverse_translation"),
            kind: gl.get_uniform_location(gradient, "u_gradient_kind"),
            stop_count: gl.get_uniform_location(gradient, "u_stop_count"),
            stops: gl.get_uniform_location(gradient, "u_stops"),
            uniform_flag: gl.get_uniform_location(gradient, "u_uniform"),
            uniform_color: gl.get_uniform_location(gradient, "u_uniform_color"),
            tint: gl.get_uniform_location(gradient, "u_tint"),
            additive: gl.get_uniform_location(gradient, "u_additive"),
            color_scale: gl.get_uniform_location(gradient, "u_color_scale"),
            color_offset: gl.get_uniform_location(gradient, "u_color_offset"),
        };

        let opacity_program = create_fullscreen_program(gl, OPACITY_VERTEX, OPACITY_FRAGMENT)?;
        let opacity_u = OpacityUniforms {
            source: gl.get_uniform_location(opacity_program, "u_source"),
            opacity: gl.get_uniform_location(opacity_program, "u_opacity"),
        };

        let filter_program = create_filter_program(gl)?;
        let filter_u = FilterUniforms {
            source: gl.get_uniform_location(filter_program, "u_source"),
            uv_max: gl.get_uniform_location(filter_program, "u_uv_max"),
            texel: gl.get_uniform_location(filter_program, "u_texel"),
            direction: gl.get_uniform_location(filter_program, "u_direction"),
            radius: gl.get_uniform_location(filter_program, "u_radius"),
        };

        let combine_program = create_filter_combine_program(gl)?;
        let combine_u = CombineUniforms {
            body: gl.get_uniform_location(combine_program, "u_body"),
            glow: gl.get_uniform_location(combine_program, "u_glow"),
            body_uv_max: gl.get_uniform_location(combine_program, "u_body_uv_max"),
            glow_uv_max: gl.get_uniform_location(combine_program, "u_glow_uv_max"),
            glow_color: gl.get_uniform_location(combine_program, "u_glow_color"),
            glow_strength: gl.get_uniform_location(combine_program, "u_glow_strength"),
        };

        let tint_program = create_fullscreen_program(gl, TINT_VERTEX, TINT_FRAGMENT)?;
        let tint_u = TintUniforms {
            source: gl.get_uniform_location(tint_program, "u_source"),
            uv_max: gl.get_uniform_location(tint_program, "u_uv_max"),
            color: gl.get_uniform_location(tint_program, "u_tint_color"),
            amount: gl.get_uniform_location(tint_program, "u_tint_amount"),
        };

        Ok(Self {
            solid,
            solid_u,
            textured,
            textured_u,
            multiply,
            multiply_u,
            composite,
            composite_u,
            gradient,
            gradient_u,
            opacity_program,
            opacity_u,
            filter_program,
            filter_u,
            combine_program,
            combine_u,
            tint_program,
            tint_u,
            opacity_targets: Vec::new(),
            opacity_regions: Vec::new(),
            stops,
            stop_data: vec![0.0; 256 * 8],
            uploaded_stops: Vec::new(),
            gradients: HashMap::new(),
            gradient_bytes: 0,
            gradient_clock: 0,
            vertex_scratch: Vec::new(),
            vao: gl.create_vertex_array()?,
            vbo: gl.create_buffer()?,
            ebo: gl.create_buffer()?,
            targets,
            filter_targets,
            filter_size: (0, 0),
            msaa: gl.create_framebuffer()?,
            color: gl.create_renderbuffer()?,
            size: (0, 0),
            backdrop_size: (0, 0),
            samples: gl.get_parameter_i32(glow::MAX_SAMPLES).clamp(1, 4),
        })
    }

    fn output_framebuffer(&self) -> Option<glow::Framebuffer> {
        self.opacity_regions
            .iter()
            .rposition(Option::is_some)
            .map(|slot| self.opacity_targets[slot].msaa)
    }

    unsafe fn begin_opacity(
        &mut self,
        gl: &glow::Context,
        size: [u32; 2],
        region: Option<CallbackRegion>,
    ) {
        let slot = self.opacity_regions.len();
        let parent = self.output_framebuffer();
        let region = region.filter(|region| {
            let allocate = (|| {
                while self.opacity_targets.len() <= slot {
                    self.opacity_targets.push(OpacityTarget::new(gl)?);
                }
                self.opacity_targets[slot].resize(gl, size, self.samples)
            })();
            if let Err(error) = allocate {
                record_error(error);
                gl.bind_framebuffer(glow::FRAMEBUFFER, parent);
                return false;
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.opacity_targets[slot].msaa));
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(region.left, region.bottom, region.width, region.height);
            gl.color_mask(true, true, true, true);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            true
        });
        self.opacity_regions.push(region);
    }

    unsafe fn finish_group_effects(
        &mut self,
        gl: &glow::Context,
        fx: q0s_format::v2::PlacementFx,
        scale: f32,
        ppp: f32,
        screen: [u32; 2],
    ) {
        let Some(Some(region)) = self.opacity_regions.pop() else {
            return;
        };
        let slot = self.opacity_regions.len();
        let (target_msaa, target_resolved_fbo, target_resolved_tex) = {
            let target = &self.opacity_targets[slot];
            (
                target.msaa,
                target.resolved.framebuffer,
                target.resolved.texture,
            )
        };
        let right = region.left + region.width;
        let top = region.bottom + region.height;
        gl.disable(glow::SCISSOR_TEST);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(target_msaa));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target_resolved_fbo));
        gl.blit_framebuffer(
            region.left,
            region.bottom,
            right,
            top,
            region.left,
            region.bottom,
            right,
            top,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );

        let mut body_only = fx;
        body_only.opacity = 1.0;
        body_only.blend_mode = BlendMode::Normal;
        if body_only.is_identity() && fx.blend_mode == BlendMode::Normal {
            gl.bind_framebuffer(glow::FRAMEBUFFER, self.output_framebuffer());
            gl.viewport(region.left, region.bottom, region.width, region.height);
            self.blending(gl);
            gl.use_program(Some(self.opacity_program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(target_resolved_tex));
            gl.uniform_1_i32(self.opacity_u.source.as_ref(), 0);
            gl.uniform_1_f32(self.opacity_u.opacity.as_ref(), fx.opacity.clamp(0.0, 1.0));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
            return;
        }

        // Copy the tight region out of the single-sampled resolved opacity
        // texture into targets[0] at (0, 0) so filters and blend compositing
        // touch only the group's pixels.
        self.ensure_size(gl, region.width, region.height);
        self.ensure_backdrop(gl, screen);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(target_resolved_fbo));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.targets[0].framebuffer));
        gl.blit_framebuffer(
            region.left,
            region.bottom,
            right,
            top,
            0,
            0,
            region.width,
            region.height,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );

        let group_fx = VectorGroupFx {
            blur_radius_points: fx
                .blur
                .map(|b| [b.radius_x * scale, b.radius_y * scale])
                .unwrap_or([0.0, 0.0]),
            blur_quality: fx.blur.map_or(1, |b| b.quality),
            glow_radius_points: fx
                .glow
                .filter(|g| g.strength > 1.0e-6 && g.color.a > 0)
                .map(|g| [g.radius_x * scale, g.radius_y * scale])
                .unwrap_or([0.0, 0.0]),
            glow_quality: fx.glow.map_or(1, |g| g.quality),
            glow_color: fx
                .glow
                .map(|g| {
                    Color32::from_rgba_unmultiplied(g.color.r, g.color.g, g.color.b, g.color.a)
                })
                .unwrap_or(Color32::TRANSPARENT),
            glow_strength: fx.glow.map_or(0.0, |g| g.strength),
        };
        let (mut source_texture, mut source_size, mut source_region) =
            self.apply_vector_group_fx(gl, 0, group_fx, region, ppp);

        if let Some(tint) = fx.tint.filter(|t| t.amount > 1.0e-6) {
            self.ensure_filter_targets(gl, region.width, region.height);
            let dst_fbo = self.filter_targets[0].framebuffer;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst_fbo));
            gl.viewport(0, 0, region.width, region.height);
            gl.disable(glow::BLEND);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);
            gl.use_program(Some(self.tint_program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(source_texture));
            gl.uniform_1_i32(self.tint_u.source.as_ref(), 0);
            gl.uniform_2_f32(
                self.tint_u.uv_max.as_ref(),
                source_region.width as f32 / source_size.0 as f32,
                source_region.height as f32 / source_size.1 as f32,
            );
            gl.uniform_3_f32(
                self.tint_u.color.as_ref(),
                f32::from(tint.color.r) / 255.0,
                f32::from(tint.color.g) / 255.0,
                f32::from(tint.color.b) / 255.0,
            );
            gl.uniform_1_f32(self.tint_u.amount.as_ref(), tint.amount.clamp(0.0, 1.0));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            source_texture = self.filter_targets[0].texture;
            source_size = self.filter_size;
            source_region = region;
        }

        // OpacityTarget captured OpenGL Y-up coordinates, whereas the composite
        // shader maps top-of-viewport to source_uv_min.y and bottom to source_uv_max.y.
        let uv_min = [0.0, source_region.height as f32 / source_size.1 as f32];
        let uv_max = [source_region.width as f32 / source_size.0 as f32, 0.0];
        self.composite_texture(
            gl,
            source_texture,
            uv_min,
            uv_max,
            fx.blend_mode,
            fx.opacity,
            region,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, self.output_framebuffer());
        gl.active_texture(glow::TEXTURE0);
        gl.bind_vertex_array(None);
    }

    unsafe fn ensure_size(&mut self, gl: &glow::Context, width: i32, height: i32) {
        if self.size.0 >= width && self.size.1 >= height {
            return;
        }
        self.size = grown_target_capacity(self.size, (width, height));
        gl.active_texture(glow::TEXTURE0);
        for target in self.targets.iter().take(3) {
            gl.bind_texture(glow::TEXTURE_2D, Some(target.texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                self.size.0,
                self.size.1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target.texture),
                0,
            );
        }
        gl.bind_renderbuffer(glow::RENDERBUFFER, Some(self.color));
        gl.renderbuffer_storage_multisample(
            glow::RENDERBUFFER,
            self.samples,
            glow::RGBA8,
            self.size.0,
            self.size.1,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.msaa));
        gl.framebuffer_renderbuffer(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::RENDERBUFFER,
            Some(self.color),
        );
    }

    unsafe fn ensure_filter_targets(&mut self, gl: &glow::Context, width: i32, height: i32) {
        let capacity = grown_target_capacity(self.filter_size, (width, height));
        if self.filter_size == capacity {
            return;
        }
        gl.active_texture(glow::TEXTURE0);
        for target in &self.filter_targets {
            gl.bind_texture(glow::TEXTURE_2D, Some(target.texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                capacity.0,
                capacity.1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target.texture),
                0,
            );
        }
        self.filter_size = capacity;
    }

    unsafe fn ensure_backdrop(&mut self, gl: &glow::Context, screen: [u32; 2]) {
        let size = (screen[0] as i32, screen[1] as i32);
        if self.backdrop_size == size {
            return;
        }
        self.backdrop_size = size;
        let target = &self.targets[3];
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(target.texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            size.0,
            size.1,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(target.texture),
            0,
        );
    }

    unsafe fn blending(&self, gl: &glow::Context) {
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        gl.enable(glow::BLEND);
        gl.blend_equation(glow::FUNC_ADD);
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
        );
    }

    unsafe fn clear_region_border(
        gl: &glow::Context,
        fbo: glow::Framebuffer,
        w: i32,
        h: i32,
        capacity: (i32, i32),
    ) {
        if w >= capacity.0 && h >= capacity.1 {
            return;
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.enable(glow::SCISSOR_TEST);
        gl.color_mask(true, true, true, true);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        if w < capacity.0 {
            let strip_h = (h + 1).min(capacity.1);
            gl.scissor(w, 0, 1, strip_h);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        if h < capacity.1 {
            let strip_w = (w + 1).min(capacity.0);
            gl.scissor(0, h, strip_w, 1);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        gl.disable(glow::SCISSOR_TEST);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run_filter_pass(
        &self,
        gl: &glow::Context,
        source: glow::Texture,
        source_size: (i32, i32),
        destination_fbo: glow::Framebuffer,
        region: CallbackRegion,
        direction: [f32; 2],
        radius: f32,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(destination_fbo));
        gl.viewport(0, 0, region.width, region.height);
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.use_program(Some(self.filter_program));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source));
        gl.uniform_1_i32(self.filter_u.source.as_ref(), 0);
        let window = SampleWindow::of(region, source_size);
        gl.uniform_2_f32(
            self.filter_u.uv_max.as_ref(),
            window.uv_max[0],
            window.uv_max[1],
        );
        gl.uniform_2_f32(
            self.filter_u.texel.as_ref(),
            window.texel[0],
            window.texel[1],
        );
        gl.uniform_2_f32(self.filter_u.direction.as_ref(), direction[0], direction[1]);
        gl.uniform_1_f32(self.filter_u.radius.as_ref(), radius.clamp(0.0, 128.0));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn blur_texture(
        &mut self,
        gl: &glow::Context,
        source_fbo: glow::Framebuffer,
        source: glow::Texture,
        source_size: (i32, i32),
        radius_points: [f32; 2],
        quality: u8,
        region: CallbackRegion,
        ppp: f32,
    ) -> (glow::Texture, CallbackRegion) {
        let passes = usize::from(quality.clamp(1, 15));
        let radius_px_x = radius_points[0].max(0.0) * ppp;
        let radius_px_y = radius_points[1].max(0.0) * ppp;
        let (mut radii_x, _) = gaussian_box_radii_f32(radius_px_x, passes);
        let (mut radii_y, _) = gaussian_box_radii_f32(radius_px_y, passes);
        let max_radius_x = radii_x[..passes].iter().copied().fold(0.0_f32, f32::max);
        let max_radius_y = radii_y[..passes].iter().copied().fold(0.0_f32, f32::max);

        const MAX_TAPS_RADIUS: f32 = 16.0;
        let (width, height) = (region.width, region.height);
        let mut steps = 0_usize;
        let (mut sim_w, mut sim_h) = (width, height);
        loop {
            let next_w =
                if sim_w > 1 && max_radius_x * (sim_w as f32) > MAX_TAPS_RADIUS * (width as f32) {
                    (sim_w + 1) / 2
                } else {
                    sim_w
                };
            let next_h =
                if sim_h > 1 && max_radius_y * (sim_h as f32) > MAX_TAPS_RADIUS * (height as f32) {
                    (sim_h + 1) / 2
                } else {
                    sim_h
                };
            if (next_w, next_h) == (sim_w, sim_h) {
                break;
            }
            (sim_w, sim_h) = (next_w, next_h);
            steps += 1;
        }
        let (mut w, mut h) = (width, height);
        let mut input_fbo = source_fbo;
        let mut input_texture = source;
        let mut input_size = source_size;
        let mut slot = if steps % 2 == 1 { 0_usize } else { 1_usize };
        for _ in 0..steps {
            let next_w = if w > 1 && max_radius_x * (w as f32) > MAX_TAPS_RADIUS * (width as f32) {
                (w + 1) / 2
            } else {
                w
            };
            let next_h = if h > 1 && max_radius_y * (h as f32) > MAX_TAPS_RADIUS * (height as f32) {
                (h + 1) / 2
            } else {
                h
            };
            Self::clear_region_border(gl, input_fbo, w, h, input_size);
            slot = 1 - slot;
            let destination = self.filter_targets[slot].framebuffer;
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(input_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(destination));
            gl.disable(glow::SCISSOR_TEST);
            gl.blit_framebuffer(
                0,
                0,
                w,
                h,
                0,
                0,
                next_w,
                next_h,
                glow::COLOR_BUFFER_BIT,
                glow::LINEAR,
            );
            (w, h) = (next_w, next_h);
            input_fbo = destination;
            input_texture = self.filter_targets[slot].texture;
            input_size = self.filter_size;
        }
        if (w, h) != (width, height) {
            let factor_x = w as f32 / width as f32;
            let factor_y = h as f32 / height as f32;
            (radii_x, _) = gaussian_box_radii_f32(radius_px_x * factor_x, passes);
            (radii_y, _) = gaussian_box_radii_f32(radius_px_y * factor_y, passes);
        }
        let blur_region = CallbackRegion {
            width: w,
            height: h,
            ..region
        };
        let mut current = input_texture;
        let mut current_size = input_size;
        for (&rx, &ry) in radii_x[..passes].iter().zip(&radii_y[..passes]) {
            self.run_filter_pass(
                gl,
                current,
                current_size,
                self.filter_targets[0].framebuffer,
                blur_region,
                [1.0, 0.0],
                rx,
            );
            current = self.filter_targets[0].texture;
            current_size = self.filter_size;
            self.run_filter_pass(
                gl,
                current,
                current_size,
                self.filter_targets[1].framebuffer,
                blur_region,
                [0.0, 1.0],
                ry,
            );
            current = self.filter_targets[1].texture;
        }
        if (w, h) != (width, height) {
            Self::clear_region_border(
                gl,
                self.filter_targets[1].framebuffer,
                w,
                h,
                self.filter_size,
            );
        }
        (current, blur_region)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn combine_body_and_glow(
        &self,
        gl: &glow::Context,
        body: glow::Texture,
        body_size: (i32, i32),
        body_region: CallbackRegion,
        glow_mask: glow::Texture,
        glow_region: CallbackRegion,
        destination_fbo: glow::Framebuffer,
        fx: VectorGroupFx,
        region: CallbackRegion,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(destination_fbo));
        gl.viewport(0, 0, region.width, region.height);
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.use_program(Some(self.combine_program));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(body));
        gl.uniform_1_i32(self.combine_u.body.as_ref(), 0);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(glow_mask));
        gl.uniform_1_i32(self.combine_u.glow.as_ref(), 1);
        let body_window = SampleWindow::of(body_region, body_size);
        gl.uniform_2_f32(
            self.combine_u.body_uv_max.as_ref(),
            body_window.uv_max[0],
            body_window.uv_max[1],
        );
        let glow_window = SampleWindow::of(glow_region, self.filter_size);
        gl.uniform_2_f32(
            self.combine_u.glow_uv_max.as_ref(),
            glow_window.uv_max[0],
            glow_window.uv_max[1],
        );
        let [r, g, b, a] = fx.glow_color.to_array();
        gl.uniform_4_f32(
            self.combine_u.glow_color.as_ref(),
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            f32::from(a) / 255.0,
        );
        gl.uniform_1_f32(
            self.combine_u.glow_strength.as_ref(),
            fx.glow_strength.max(0.0),
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn apply_vector_group_fx(
        &mut self,
        gl: &glow::Context,
        source_slot: usize,
        fx: VectorGroupFx,
        region: CallbackRegion,
        ppp: f32,
    ) -> (glow::Texture, (i32, i32), CallbackRegion) {
        let base_fbo = self.targets[source_slot].framebuffer;
        let base_tex = self.targets[source_slot].texture;
        let base_size = self.size;
        let has_glow = fx.has_glow();
        let has_blur = fx.has_blur();
        if !has_glow && !has_blur {
            return (base_tex, base_size, region);
        }
        self.ensure_filter_targets(gl, self.size.0, self.size.1);

        let mut source_texture = base_tex;
        let mut source_size = base_size;
        let mut source_region = region;
        let mut glow_region = region;

        if has_glow {
            let (_, blurred_region) = self.blur_texture(
                gl,
                base_fbo,
                base_tex,
                base_size,
                fx.glow_radius_points,
                fx.glow_quality,
                region,
                ppp,
            );
            glow_region = blurred_region;
            if has_blur {
                gl.bind_framebuffer(
                    glow::READ_FRAMEBUFFER,
                    Some(self.filter_targets[1].framebuffer),
                );
                gl.bind_framebuffer(
                    glow::DRAW_FRAMEBUFFER,
                    Some(self.filter_targets[2].framebuffer),
                );
                gl.disable(glow::SCISSOR_TEST);
                gl.blit_framebuffer(
                    0,
                    0,
                    glow_region.width,
                    glow_region.height,
                    0,
                    0,
                    glow_region.width,
                    glow_region.height,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
                if (glow_region.width, glow_region.height) != (region.width, region.height) {
                    Self::clear_region_border(
                        gl,
                        self.filter_targets[2].framebuffer,
                        glow_region.width,
                        glow_region.height,
                        self.filter_size,
                    );
                }
            }
        }

        if has_blur {
            let (blurred_texture, blurred_region) = self.blur_texture(
                gl,
                base_fbo,
                base_tex,
                base_size,
                fx.blur_radius_points,
                fx.blur_quality,
                region,
                ppp,
            );
            source_texture = blurred_texture;
            source_size = self.filter_size;
            source_region = blurred_region;
        }

        if has_glow {
            let glow_mask = if has_blur {
                self.filter_targets[2].texture
            } else {
                self.filter_targets[1].texture
            };
            if has_blur {
                self.combine_body_and_glow(
                    gl,
                    source_texture,
                    source_size,
                    source_region,
                    glow_mask,
                    glow_region,
                    base_fbo,
                    fx,
                    region,
                );
                source_texture = base_tex;
                source_size = base_size;
                source_region = region;
            } else {
                self.combine_body_and_glow(
                    gl,
                    base_tex,
                    base_size,
                    region,
                    glow_mask,
                    glow_region,
                    self.filter_targets[0].framebuffer,
                    fx,
                    region,
                );
                source_texture = self.filter_targets[0].texture;
                source_size = self.filter_size;
                source_region = region;
            }
        }

        (source_texture, source_size, source_region)
    }

    unsafe fn group(
        &mut self,
        painter: &egui_glow::Painter,
        primitives: &[VectorGroupPrimitive],
        slot: usize,
        region: CallbackRegion,
        ppp: f32,
        screen: [u32; 2],
    ) {
        let gl = painter.gl();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.msaa));
        gl.viewport(0, 0, region.width, region.height);
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(0, 0, region.width, region.height);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        self.blending(gl);
        let origin = [
            region.left as f32,
            screen[1] as f32 - (region.bottom + region.height) as f32,
        ];
        let mut grad_bound = false;
        for primitive in primitives {
            if let VectorGroupPrimitive::Gradient { mesh, paint } = primitive {
                if !grad_bound {
                    self.begin_gradients(
                        gl,
                        [region.width as f32 / ppp, region.height as f32 / ppp],
                        [origin[0] / ppp, origin[1] / ppp],
                        true,
                    );
                    grad_bound = true;
                }
                self.draw_gradient_bound(gl, mesh, paint);
                continue;
            }
            grad_bound = false;
            let (mesh, effect, textured) = match primitive {
                VectorGroupPrimitive::Solid(mesh) => (mesh, ColorTransform::default(), false),
                VectorGroupPrimitive::Textured {
                    mesh,
                    color_transform,
                } => (mesh.as_ref(), *color_transform, true),
                VectorGroupPrimitive::Gradient { .. } => unreachable!(),
            };
            if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                continue;
            }
            let program = if textured { self.textured } else { self.solid };
            gl.use_program(Some(program));
            gl.bind_vertex_array(Some(self.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.ebo));
            self.vertex_scratch.clear();
            self.vertex_scratch
                .reserve(mesh.vertices.len() * if textured { 8 } else { 6 });
            for vertex in &mesh.vertices {
                self.vertex_scratch
                    .extend_from_slice(&[vertex.pos.x, vertex.pos.y]);
                if textured {
                    self.vertex_scratch
                        .extend_from_slice(&[vertex.uv.x, vertex.uv.y]);
                }
                self.vertex_scratch
                    .extend(vertex.color.to_array().map(|c| f32::from(c) / 255.0));
            }
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytes(&self.vertex_scratch),
                glow::STREAM_DRAW,
            );
            gl.buffer_data_u8_slice(
                glow::ELEMENT_ARRAY_BUFFER,
                bytes(&mesh.indices),
                glow::STREAM_DRAW,
            );
            let stride = if textured { 32 } else { 24 };
            gl.enable_vertex_attrib_array(0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            gl.vertex_attrib_pointer_f32(
                1,
                if textured { 2 } else { 4 },
                glow::FLOAT,
                false,
                stride,
                8,
            );
            if textured {
                gl.enable_vertex_attrib_array(2);
                gl.vertex_attrib_pointer_f32(2, 4, glow::FLOAT, false, stride, 16);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, painter.texture(mesh.texture_id));
                gl.uniform_1_i32(self.textured_u.texture.as_ref(), 0);
                gl.uniform_1_i32(self.textured_u.srgb.as_ref(), 1);
                gl.uniform_3_f32_slice(self.textured_u.color_scale.as_ref(), &effect.scale);
                gl.uniform_3_f32_slice(self.textured_u.color_offset.as_ref(), &effect.offset);
                gl.uniform_1_f32(self.textured_u.ppp.as_ref(), ppp);
                gl.uniform_2_f32(self.textured_u.origin.as_ref(), origin[0], origin[1]);
                gl.uniform_2_f32(
                    self.textured_u.size.as_ref(),
                    region.width as f32,
                    region.height as f32,
                );
            } else {
                gl.disable_vertex_attrib_array(2);
                gl.uniform_1_f32(self.solid_u.ppp.as_ref(), ppp);
                gl.uniform_2_f32(self.solid_u.origin.as_ref(), origin[0], origin[1]);
                gl.uniform_2_f32(
                    self.solid_u.size.as_ref(),
                    region.width as f32,
                    region.height as f32,
                );
            }
            gl.draw_elements(
                glow::TRIANGLES,
                mesh.indices.len() as i32,
                glow::UNSIGNED_INT,
                0,
            );
        }
        gl.disable(glow::SCISSOR_TEST);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.msaa));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.targets[slot].framebuffer));
        gl.blit_framebuffer(
            0,
            0,
            region.width,
            region.height,
            0,
            0,
            region.width,
            region.height,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );
    }

    unsafe fn multiply(
        &self,
        gl: &glow::Context,
        source: usize,
        mask: usize,
        output: usize,
        region: CallbackRegion,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.targets[output].framebuffer));
        gl.viewport(0, 0, region.width, region.height);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
        gl.use_program(Some(self.multiply));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.targets[source].texture));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.targets[mask].texture));
        gl.uniform_1_i32(self.multiply_u.source.as_ref(), 0);
        gl.uniform_1_i32(self.multiply_u.mask.as_ref(), 1);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn composite_texture(
        &self,
        gl: &glow::Context,
        source_texture: glow::Texture,
        source_uv_min: [f32; 2],
        source_uv_max: [f32; 2],
        blend_mode: BlendMode,
        opacity: f32,
        region: CallbackRegion,
    ) {
        let output = self.output_framebuffer();
        gl.bind_framebuffer(glow::FRAMEBUFFER, output);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.targets[3].texture));
        let fixed = blend_mode == BlendMode::Normal
            || (output.is_none() && matches!(blend_mode, BlendMode::Multiply | BlendMode::Screen));
        if !fixed {
            // ES3 requires identical source/destination coordinates when resolving
            // MSAA. Keep the backdrop in screen coordinates; copy only this region.
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, output);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.targets[3].framebuffer));
            gl.blit_framebuffer(
                region.left,
                region.bottom,
                region.left + region.width,
                region.bottom + region.height,
                region.left,
                region.bottom,
                region.left + region.width,
                region.bottom + region.height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, output);
        }
        gl.viewport(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);
        if fixed {
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            let (source, destination) = match blend_mode {
                BlendMode::Multiply => (glow::DST_COLOR, glow::ONE_MINUS_SRC_ALPHA),
                BlendMode::Screen => (glow::ONE, glow::ONE_MINUS_SRC_COLOR),
                _ => (glow::ONE, glow::ONE_MINUS_SRC_ALPHA),
            };
            gl.blend_func_separate(source, destination, glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        }
        gl.use_program(Some(self.composite));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source_texture));
        gl.uniform_1_i32(self.composite_u.source.as_ref(), 0);
        gl.uniform_1_i32(self.composite_u.backdrop.as_ref(), 1);
        gl.uniform_1_i32(self.composite_u.mode.as_ref(), blend_mode_tag(blend_mode));
        gl.uniform_1_i32(self.composite_u.passthrough.as_ref(), i32::from(fixed));
        gl.uniform_1_i32(self.composite_u.source_mask_enabled.as_ref(), 0);
        gl.uniform_1_i32(self.composite_u.source_srgb.as_ref(), 0);
        gl.uniform_2_f32(
            self.composite_u.source_uv_min.as_ref(),
            source_uv_min[0],
            source_uv_min[1],
        );
        gl.uniform_2_f32(
            self.composite_u.source_uv_max.as_ref(),
            source_uv_max[0],
            source_uv_max[1],
        );
        gl.uniform_2_f32(
            self.composite_u.backdrop_uv_max.as_ref(),
            region.width as f32 / self.backdrop_size.0 as f32,
            region.height as f32 / self.backdrop_size.1 as f32,
        );
        gl.uniform_2_f32(
            self.composite_u.backdrop_uv_min.as_ref(),
            region.left as f32 / self.backdrop_size.0 as f32,
            region.bottom as f32 / self.backdrop_size.1 as f32,
        );
        gl.uniform_1_f32(self.composite_u.opacity.as_ref(), opacity.clamp(0.0, 1.0));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn composite(
        &self,
        gl: &glow::Context,
        slot: usize,
        placement: &VectorMaskedPlacement,
        region: CallbackRegion,
    ) {
        let uv_max = [
            region.width as f32 / self.size.0 as f32,
            region.height as f32 / self.size.1 as f32,
        ];
        self.composite_texture(
            gl,
            self.targets[slot].texture,
            [0.0, 0.0],
            uv_max,
            placement.blend_mode,
            placement.opacity,
            region,
        );
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_vector_group_fx(
        &mut self,
        painter: &egui_glow::Painter,
        primitives: &[VectorGroupPrimitive],
        blend_mode: BlendMode,
        opacity: f32,
        fx: VectorGroupFx,
        region: CallbackRegion,
        ppp: f32,
        screen: [u32; 2],
    ) {
        let gl = painter.gl();
        self.ensure_size(gl, region.width, region.height);
        self.ensure_backdrop(gl, screen);
        self.group(painter, primitives, 0, region, ppp, screen);
        let (source_texture, source_size, source_region) =
            self.apply_vector_group_fx(gl, 0, fx, region, ppp);
        let uv_max = [
            source_region.width as f32 / source_size.0 as f32,
            source_region.height as f32 / source_size.1 as f32,
        ];
        self.composite_texture(
            gl,
            source_texture,
            [0.0, 0.0],
            uv_max,
            blend_mode,
            opacity,
            region,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, self.output_framebuffer());
        gl.active_texture(glow::TEXTURE0);
        gl.bind_vertex_array(None);
    }

    unsafe fn paint(
        &mut self,
        painter: &egui_glow::Painter,
        masks: &[Vec<VectorGroupPrimitive>],
        placements: &[VectorMaskedPlacement],
        region: CallbackRegion,
        ppp: f32,
        screen: [u32; 2],
    ) {
        let gl = painter.gl();
        self.ensure_size(gl, region.width, region.height);
        self.ensure_backdrop(gl, screen);
        let mut combined = 0;
        if let Some(first) = masks.first() {
            self.group(painter, first, 0, region, ppp, screen);
            for mask in masks.iter().skip(1) {
                self.group(painter, mask, 1, region, ppp, screen);
                let output = if combined == 0 { 2 } else { 0 };
                self.multiply(gl, combined, 1, output, region);
                combined = output;
            }
        }
        for placement in placements {
            self.group(painter, &placement.primitives, 1, region, ppp, screen);
            let output = if masks.is_empty() {
                1
            } else {
                let output = if combined == 0 { 2 } else { 0 };
                self.multiply(gl, 1, combined, output, region);
                output
            };
            self.composite(gl, output, placement, region);
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, self.output_framebuffer());
        gl.active_texture(glow::TEXTURE0);
        gl.bind_vertex_array(None);
    }

    unsafe fn begin_gradients(
        &self,
        gl: &glow::Context,
        size: [f32; 2],
        offset: [f32; 2],
        offscreen: bool,
    ) {
        gl.use_program(Some(self.gradient));
        gl.bind_vertex_array(Some(self.vao));
        gl.enable_vertex_attrib_array(0);
        gl.disable_vertex_attrib_array(1);
        gl.disable_vertex_attrib_array(2);
        gl.uniform_2_f32(self.gradient_u.screen_size.as_ref(), size[0], size[1]);
        gl.uniform_2_f32(self.gradient_u.screen_offset.as_ref(), offset[0], offset[1]);
        gl.uniform_1_i32(self.gradient_u.offscreen.as_ref(), i32::from(offscreen));
        gl.uniform_1_i32(self.gradient_u.stops.as_ref(), 0);
    }

    unsafe fn draw_gradient_bound(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
        paint: &GradientMeshPaint,
    ) {
        if mesh.indices.is_empty() || mesh.vertices.is_empty() || paint.stops.is_empty() {
            return;
        }
        let key = Arc::as_ptr(mesh) as usize;
        let reusable = self
            .gradients
            .get(&key)
            .and_then(|b| b.source.upgrade())
            .is_some_and(|source| Arc::ptr_eq(&source, mesh));
        if !reusable {
            self.remove_gradient_buffers(gl, key);
            let buffer_bytes = (mesh.vertices.len() * 2 + mesh.indices.len()) * 4;
            while self.gradient_bytes + buffer_bytes > VECTOR_BUFFER_BUDGET {
                let Some((&oldest, _)) = self.gradients.iter().min_by_key(|(_, b)| b.last_used)
                else {
                    break;
                };
                self.remove_gradient_buffers(gl, oldest);
            }
            let b = GradientBuffers {
                source: Arc::downgrade(mesh),
                vbo: gl.create_buffer().expect("gradient vertices"),
                ebo: gl.create_buffer().expect("gradient indices"),
                bytes: buffer_bytes,
                last_used: self.gradient_clock,
            };
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(b.vbo));
            self.vertex_scratch.clear();
            self.vertex_scratch.reserve(mesh.vertices.len() * 2);
            for v in &mesh.vertices {
                self.vertex_scratch.extend_from_slice(&[v.pos.x, v.pos.y]);
            }
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytes(&self.vertex_scratch),
                glow::STATIC_DRAW,
            );
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(b.ebo));
            gl.buffer_data_u8_slice(
                glow::ELEMENT_ARRAY_BUFFER,
                bytes(&mesh.indices),
                glow::STATIC_DRAW,
            );
            self.gradients.insert(key, b);
            self.gradient_bytes += buffer_bytes;
        }
        self.gradient_clock += 1;
        let is_uniform = self.set_gradient_stops(gl, &paint.stops);
        let b = self.gradients.get_mut(&key).expect("cached vector mesh");
        b.last_used = self.gradient_clock;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(b.vbo));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(b.ebo));
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        gl.uniform_2_f32(
            self.gradient_u.source_origin.as_ref(),
            paint.transform.source_origin.x,
            paint.transform.source_origin.y,
        );
        gl.uniform_2_f32(
            self.gradient_u.target_origin.as_ref(),
            paint.transform.target_origin.x,
            paint.transform.target_origin.y,
        );
        if !is_uniform {
            gl.uniform_2_f32(
                self.gradient_u.inverse_translation.as_ref(),
                paint.gradient_inverse[4],
                paint.gradient_inverse[5],
            );
            gl.uniform_1_i32(
                self.gradient_u.kind.as_ref(),
                i32::from(paint.kind == GradientKind::Radial),
            );
            gl.uniform_1_i32(
                self.gradient_u.stop_count.as_ref(),
                paint.stops.len().min(256) as i32,
            );
            gl.uniform_4_f32_slice(
                self.gradient_u.inverse_linear.as_ref(),
                &paint.gradient_inverse[..4],
            );
        }
        gl.uniform_1_i32(self.gradient_u.additive.as_ref(), i32::from(paint.additive));
        gl.uniform_4_f32_slice(self.gradient_u.linear.as_ref(), &paint.transform.linear);
        gl.uniform_4_f32_slice(
            self.gradient_u.tint.as_ref(),
            &paint
                .tint
                .to_srgba_unmultiplied()
                .map(|c| f32::from(c) / 255.0),
        );
        gl.uniform_3_f32_slice(
            self.gradient_u.color_scale.as_ref(),
            &paint.color_transform.scale,
        );
        gl.uniform_3_f32_slice(
            self.gradient_u.color_offset.as_ref(),
            &paint.color_transform.offset,
        );
        if paint.additive {
            gl.blend_func_separate(glow::ONE, glow::ONE, glow::ONE_MINUS_DST_ALPHA, glow::ONE);
        }
        gl.draw_elements(
            glow::TRIANGLES,
            mesh.indices.len() as i32,
            glow::UNSIGNED_INT,
            0,
        );
        if paint.additive {
            gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE_MINUS_DST_ALPHA,
                glow::ONE,
            );
        }
    }

    unsafe fn remove_gradient_buffers(&mut self, gl: &glow::Context, key: usize) {
        if let Some(buffers) = self.gradients.remove(&key) {
            self.gradient_bytes -= buffers.bytes;
            gl.delete_buffer(buffers.vbo);
            gl.delete_buffer(buffers.ebo);
        }
    }

    unsafe fn set_gradient_stops(&mut self, gl: &glow::Context, stops: &[GradientStop]) -> bool {
        let stops = &stops[..stops.len().min(256)];
        let uniform = stops
            .first()
            .filter(|first| stops.iter().all(|s| s.color == first.color));
        gl.uniform_1_i32(
            self.gradient_u.uniform_flag.as_ref(),
            i32::from(uniform.is_some()),
        );
        if let Some(stop) = uniform {
            gl.uniform_4_f32_slice(
                self.gradient_u.uniform_color.as_ref(),
                &[stop.color.r, stop.color.g, stop.color.b, stop.color.a]
                    .map(|v| f32::from(v) / 255.0),
            );
            return true;
        }
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.stops));
        if self.uploaded_stops != stops {
            let row = stops.len() * 4;
            for (i, stop) in stops.iter().enumerate() {
                self.stop_data[i * 4] = stop.position.clamp(0.0, 1.0);
                self.stop_data[row + i * 4..row + i * 4 + 4].copy_from_slice(
                    &[stop.color.r, stop.color.g, stop.color.b, stop.color.a]
                        .map(|v| f32::from(v) / 255.0),
                );
            }
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                stops.len() as i32,
                2,
                glow::RGBA,
                glow::FLOAT,
                glow::PixelUnpackData::Slice(bytes(&self.stop_data[..row * 2])),
            );
            self.uploaded_stops.clear();
            self.uploaded_stops.extend_from_slice(stops);
        }
        false
    }
}
