use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Weak;

use egui::{pos2, Color32, Mesh, PaintCallback, Painter, Pos2, Rect, Shape, TextureId};
use glow::HasContext as _;
use q0s_format::v2::{BlendMode, GradientKind, GradientStop};

#[cfg(not(target_arch = "wasm32"))]
mod group_effects;
#[cfg(not(target_arch = "wasm32"))]
mod layer_opacity;
mod lighting;
#[cfg(not(target_arch = "wasm32"))]
use layer_opacity::draw_framebuffer;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "wasm32"))]
pub use layer_opacity::{
    begin_group_effects, begin_group_effects_in_rect, begin_layer_masks, begin_layer_masks_in_rect,
    begin_layer_opacity,
};
pub const GPU_LAYER_OPACITY: bool = !cfg!(target_arch = "wasm32");

/// Whether `begin_group_effects` / `begin_group_effects_in_rect` can render
/// `fx` entirely on the GPU on the current target.
pub fn supports_gpu_group_fx(fx: q0s_format::v2::PlacementFx) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = fx;
        true
    }
    #[cfg(target_arch = "wasm32")]
    {
        let no_shadow = fx
            .shadow
            .is_none_or(|shadow| shadow.strength <= 1.0e-6 || shadow.color.a == 0);
        let no_outline = fx
            .outline
            .is_none_or(|outline| outline.width <= 0.0 || outline.color.a == 0);
        no_shadow && no_outline
    }
}

#[cfg(target_arch = "wasm32")]
pub use web_mask::{begin_group_effects, begin_group_effects_in_rect, begin_layer_opacity};
pub mod raster_tiles;
mod three;
pub use three::paint_frame3d;
mod stage3d;
pub use stage3d::{free_view, with_revision, FreeView, FreeViewGuard, Stage3d};
#[cfg(target_arch = "wasm32")]
mod web_mask;
#[cfg(target_arch = "wasm32")]
pub fn take_webgl_error() -> Option<String> {
    web_mask::take_error()
}
pub use lighting::{paint_lighting, LightingPaint};

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static GL_RESOURCES: RefCell<HashMap<usize, GlResources>> = RefCell::new(HashMap::new());
    /// Contexts whose resources could not be built. Retrying would recompile
    /// every shader in every paint callback of every frame.
    static UNAVAILABLE: RefCell<std::collections::HashSet<usize>> =
        RefCell::new(std::collections::HashSet::new());
}

#[cfg(not(target_arch = "wasm32"))]
fn gl_unavailable(context_key: usize) -> bool {
    UNAVAILABLE.with(|unavailable| unavailable.borrow().contains(&context_key))
}

#[cfg(not(target_arch = "wasm32"))]
fn mark_gl_unavailable(context_key: usize, error: &str) {
    UNAVAILABLE.with(|unavailable| unavailable.borrow_mut().insert(context_key));
    // Nothing the compositor draws will appear, so say why, once.
    eprintln!("q0glblend: GPU compositor unavailable: {error}");
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaintDiagnostics {
    pub callbacks: u64,
    pub layer_opacity_groups: u64,
    pub filtered_callbacks: u64,
    pub blur_passes: u64,
    pub glow_passes: u64,
    /// Sum of visible callback region area times the number of full-screen
    /// filter passes, in logical point-pixels. This is a workload estimate,
    /// not a GPU timer.
    pub filter_pixel_passes: u64,
    pub max_filter_region_pixels: u64,
}

/// Asynchronous timing results for filtered GPU paint callbacks.
/// GPU samples come from OpenGL timer queries and can arrive a frame later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuCallbackTiming {
    pub timer_queries_initialized: bool,
    pub timer_queries_supported: bool,
    pub gpu_samples: u64,
    pub gpu_total_ns: u64,
    pub gpu_max_ns: u64,
    pub gpu_dropped_samples: u64,
    pub cpu_samples: u64,
    pub cpu_total_ns: u64,
    pub cpu_max_ns: u64,
    pub cpu_max_region_width: i32,
    pub cpu_max_region_height: i32,
    pub cpu_max_blur_passes: u64,
    pub cpu_max_glow_passes: u64,
    pub cpu_max_primitive_count: u64,
    pub cpu_max_vertex_count: u64,
    pub cpu_max_index_count: u64,
    pub cpu_max_target_setup_ns: u64,
    pub cpu_max_raster_ns: u64,
    pub cpu_max_raster_clear_ns: u64,
    pub cpu_max_raster_upload_ns: u64,
    pub cpu_max_raster_draw_ns: u64,
    pub cpu_max_raster_resolve_ns: u64,
    pub cpu_max_raster_other_ns: u64,
    pub cpu_max_filter_ns: u64,
    pub cpu_max_composite_ns: u64,
    pub filtered_cache_hits: u64,
    pub filtered_cache_misses: u64,
}

/// Timer queries sample one of every sixteen filtered GPU callbacks.
pub const GPU_FILTER_SAMPLE_STRIDE: u64 = 16;

thread_local! {
    static PAINT_DIAGNOSTICS: RefCell<PaintDiagnostics> = RefCell::new(PaintDiagnostics::default());
    static GPU_CALLBACK_TIMING: RefCell<GpuCallbackTiming> = RefCell::new(GpuCallbackTiming::default());
    static GPU_TIMER_QUERY_SUPPORT: Cell<Option<bool>> = const { Cell::new(None) };
}

pub fn reset_paint_diagnostics() {
    PAINT_DIAGNOSTICS.with(|diagnostics| *diagnostics.borrow_mut() = PaintDiagnostics::default());
}

pub fn take_paint_diagnostics() -> PaintDiagnostics {
    PAINT_DIAGNOSTICS.with(|diagnostics| std::mem::take(&mut *diagnostics.borrow_mut()))
}

/// Take timer results produced by previously executed paint callbacks.
/// The query support flag remains known after the counters are drained.
pub fn take_gpu_callback_timing() -> GpuCallbackTiming {
    let mut timing =
        GPU_CALLBACK_TIMING.with(|diagnostics| std::mem::take(&mut *diagnostics.borrow_mut()));
    GPU_TIMER_QUERY_SUPPORT.with(|support| {
        if let Some(supported) = support.get() {
            timing.timer_queries_initialized = true;
            timing.timer_queries_supported = supported;
        }
    });
    timing
}

fn set_gpu_timer_query_support(supported: bool) {
    GPU_TIMER_QUERY_SUPPORT.with(|support| support.set(Some(supported)));
}

fn record_gpu_filter_sample(ns: u64) {
    GPU_CALLBACK_TIMING.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.gpu_samples = diagnostics.gpu_samples.saturating_add(1);
        diagnostics.gpu_total_ns = diagnostics.gpu_total_ns.saturating_add(ns);
        diagnostics.gpu_max_ns = diagnostics.gpu_max_ns.max(ns);
    });
}

fn record_gpu_filter_sample_drop() {
    GPU_CALLBACK_TIMING.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.gpu_dropped_samples = diagnostics.gpu_dropped_samples.saturating_add(1);
    });
}

#[allow(clippy::too_many_arguments)]
#[cfg(not(target_arch = "wasm32"))]
fn record_gpu_filter_callback_cpu(
    ns: u64,
    region: CallbackRegion,
    fx: VectorGroupFx,
    primitive_count: u64,
    vertex_count: u64,
    index_count: u64,
    target_setup_ns: u64,
    raster_ns: u64,
    raster_clear_ns: u64,
    raster_upload_ns: u64,
    raster_draw_ns: u64,
    raster_resolve_ns: u64,
    filter_ns: u64,
    composite_ns: u64,
) {
    GPU_CALLBACK_TIMING.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.cpu_samples = diagnostics.cpu_samples.saturating_add(1);
        diagnostics.cpu_total_ns = diagnostics.cpu_total_ns.saturating_add(ns);
        if ns > diagnostics.cpu_max_ns {
            diagnostics.cpu_max_ns = ns;
            diagnostics.cpu_max_region_width = region.width;
            diagnostics.cpu_max_region_height = region.height;
            diagnostics.cpu_max_blur_passes = if fx.has_blur() {
                u64::from(fx.blur_quality.clamp(1, 15)).saturating_mul(2)
            } else {
                0
            };
            diagnostics.cpu_max_glow_passes = if fx.has_glow() {
                u64::from(fx.glow_quality.clamp(1, 15)).saturating_mul(2)
            } else {
                0
            };
            diagnostics.cpu_max_primitive_count = primitive_count;
            diagnostics.cpu_max_vertex_count = vertex_count;
            diagnostics.cpu_max_index_count = index_count;
            diagnostics.cpu_max_target_setup_ns = target_setup_ns;
            diagnostics.cpu_max_raster_ns = raster_ns;
            diagnostics.cpu_max_raster_clear_ns = raster_clear_ns;
            diagnostics.cpu_max_raster_upload_ns = raster_upload_ns;
            diagnostics.cpu_max_raster_draw_ns = raster_draw_ns;
            diagnostics.cpu_max_raster_resolve_ns = raster_resolve_ns;
            diagnostics.cpu_max_raster_other_ns = raster_ns.saturating_sub(
                raster_clear_ns
                    .saturating_add(raster_upload_ns)
                    .saturating_add(raster_draw_ns)
                    .saturating_add(raster_resolve_ns),
            );
            diagnostics.cpu_max_filter_ns = filter_ns;
            diagnostics.cpu_max_composite_ns = composite_ns;
        }
    });
}

fn record_gpu_filter_cache_hit() {
    GPU_CALLBACK_TIMING.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.filtered_cache_hits = diagnostics.filtered_cache_hits.saturating_add(1);
    });
}

fn record_gpu_filter_cache_miss() {
    GPU_CALLBACK_TIMING.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.filtered_cache_misses = diagnostics.filtered_cache_misses.saturating_add(1);
    });
}

fn record_paint_callback(painter: &Painter, rect: Rect, fx: Option<VectorGroupFx>) {
    let Some(fx) = fx else {
        PAINT_DIAGNOSTICS.with(|diagnostics| {
            let mut diagnostics = diagnostics.borrow_mut();
            diagnostics.callbacks = diagnostics.callbacks.saturating_add(1);
        });
        return;
    };

    let blur_passes = if fx.has_blur() {
        u64::from(fx.blur_quality.clamp(1, 15)).saturating_mul(2)
    } else {
        0
    };
    let glow_passes = if fx.has_glow() {
        u64::from(fx.glow_quality.clamp(1, 15)).saturating_mul(2)
    } else {
        0
    };
    let filter_passes = blur_passes.saturating_add(glow_passes);
    record_filter_work(painter, rect, blur_passes, glow_passes, filter_passes);
}

fn record_filter_work(
    painter: &Painter,
    rect: Rect,
    blur_passes: u64,
    glow_passes: u64,
    filter_passes: u64,
) {
    let clipped = rect.intersect(painter.clip_rect());
    let region_pixels = if clipped.is_positive() {
        (clipped.width().ceil().max(0.0) as u64)
            .saturating_mul(clipped.height().ceil().max(0.0) as u64)
    } else {
        0
    };
    PAINT_DIAGNOSTICS.with(|diagnostics| {
        let mut diagnostics = diagnostics.borrow_mut();
        diagnostics.callbacks = diagnostics.callbacks.saturating_add(1);
        if filter_passes > 0 {
            diagnostics.filtered_callbacks = diagnostics.filtered_callbacks.saturating_add(1);
            diagnostics.blur_passes = diagnostics.blur_passes.saturating_add(blur_passes);
            diagnostics.glow_passes = diagnostics.glow_passes.saturating_add(glow_passes);
            diagnostics.filter_pixel_passes = diagnostics
                .filter_pixel_passes
                .saturating_add(region_pixels.saturating_mul(filter_passes));
            diagnostics.max_filter_region_pixels =
                diagnostics.max_filter_region_pixels.max(region_pixels);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CallbackRegion {
    left: i32,
    bottom: i32,
    width: i32,
    height: i32,
    source_uv_min: [f32; 2],
    source_uv_max: [f32; 2],
}

pub(crate) fn callback_region(
    viewport: Rect,
    clip_rect: Rect,
    pixels_per_point: f32,
    screen_size_px: [u32; 2],
) -> Option<CallbackRegion> {
    let ppp = pixels_per_point.max(f32::EPSILON);
    let to_px = |value: f32| (value * ppp).round() as i32;
    let full_left = to_px(viewport.left());
    let full_top = to_px(viewport.top());
    let full_right = to_px(viewport.right());
    let full_bottom = to_px(viewport.bottom());
    let full_width = full_right - full_left;
    let full_height = full_bottom - full_top;
    if full_width <= 0 || full_height <= 0 {
        return None;
    }
    let screen_width = screen_size_px[0] as i32;
    let screen_height = screen_size_px[1] as i32;
    let left = full_left.max(to_px(clip_rect.left())).max(0);
    let top = full_top.max(to_px(clip_rect.top())).max(0);
    let right = full_right.min(to_px(clip_rect.right())).min(screen_width);
    let bottom_from_top = full_bottom
        .min(to_px(clip_rect.bottom()))
        .min(screen_height);
    let width = right - left;
    let height = bottom_from_top - top;
    if width <= 0 || height <= 0 {
        return None;
    }
    let inv_width = 1.0 / full_width as f32;
    let inv_height = 1.0 / full_height as f32;
    Some(CallbackRegion {
        left,
        bottom: screen_height - bottom_from_top,
        width,
        height,
        source_uv_min: [
            (left - full_left) as f32 * inv_width,
            (top - full_top) as f32 * inv_height,
        ],
        source_uv_max: [
            (right - full_left) as f32 * inv_width,
            (bottom_from_top - full_top) as f32 * inv_height,
        ],
    })
}
#[cfg(not(target_arch = "wasm32"))]
struct CachedSolidMeshBuffers {
    source: Weak<Mesh>,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    index_count: i32,
    /// GPU memory the two buffers take.
    bytes: usize,
    /// `cached_solid_clock` when last drawn, for least-recently-used eviction.
    last_used: u64,
}

/// GPU memory cached meshes may keep before the least recently drawn go.
/// A frame draws the scene's batches plus every selected object's stipple
/// and outline; all of them must fit, or each frame uploads them again.
#[cfg(not(target_arch = "wasm32"))]
const CACHED_SOLID_BUDGET_BYTES: usize = 384 * 1024 * 1024;

#[cfg(not(target_arch = "wasm32"))]
struct CachedFilteredGroup {
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    width: i32,
    height: i32,
    bytes: usize,
    last_used: u64,
}

#[cfg(not(target_arch = "wasm32"))]
const FILTERED_GROUP_CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;
/// Gradient meshes kept on the GPU at once. Imported Animate libraries put
/// thousands of gradient shapes on one stage.
#[cfg(not(target_arch = "wasm32"))]
const GRADIENT_BUFFER_CAPACITY: usize = 8192;

#[cfg(not(target_arch = "wasm32"))]
const FILTERED_GROUP_CACHE_MAX_ENTRIES: usize = 512;

#[cfg(not(target_arch = "wasm32"))]
const FILTERED_GROUP_CACHE_MAX_SIGNATURE_WORDS: usize = 32 * 1024;

#[cfg(not(target_arch = "wasm32"))]
const FILTERED_GROUP_CACHE_PENDING_BUDGET_WORDS: usize = 128 * 1024;

#[cfg(not(target_arch = "wasm32"))]
struct GpuFilterTimerSlot {
    query: glow::Query,
    pending: bool,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct GpuFilterTimer {
    slots: Vec<GpuFilterTimerSlot>,
    next_write: usize,
    next_poll: usize,
    filtered_callbacks: u64,
    polls: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl GpuFilterTimer {
    const QUERY_POOL_SIZE: usize = 32;

    unsafe fn new(gl: &glow::Context) -> Self {
        let version = gl.version();
        let core_support = !version.is_embedded
            && (version.major > 3 || (version.major == 3 && version.minor >= 3));
        let extension_support = gl.supported_extensions().contains("GL_ARB_timer_query")
            || gl.supported_extensions().contains("GL_EXT_timer_query");
        if !core_support && !extension_support {
            set_gpu_timer_query_support(false);
            return Self::default();
        }

        let mut slots = Vec::with_capacity(Self::QUERY_POOL_SIZE);
        for _ in 0..Self::QUERY_POOL_SIZE {
            match gl.create_query() {
                Ok(query) => slots.push(GpuFilterTimerSlot {
                    query,
                    pending: false,
                }),
                Err(_) => break,
            }
        }
        set_gpu_timer_query_support(!slots.is_empty());
        Self {
            slots,
            next_write: 0,
            next_poll: 0,
            polls: 0,
            filtered_callbacks: 0,
        }
    }

    unsafe fn poll_one(&mut self, gl: &glow::Context) {
        // Asking whether a query is done waits on the driver like any GL
        // query. Samples begin once per stride, so poll as often.
        self.polls = self.polls.wrapping_add(1);
        if self.slots.is_empty() || !self.polls.is_multiple_of(GPU_FILTER_SAMPLE_STRIDE) {
            return;
        }
        for _ in 0..self.slots.len() {
            let index = self.next_poll;
            self.next_poll = (self.next_poll + 1) % self.slots.len();
            let slot = &mut self.slots[index];
            if !slot.pending {
                continue;
            }
            if gl.get_query_parameter_u32(slot.query, glow::QUERY_RESULT_AVAILABLE) != 0 {
                let nanoseconds =
                    u64::from(gl.get_query_parameter_u32(slot.query, glow::QUERY_RESULT));
                slot.pending = false;
                record_gpu_filter_sample(nanoseconds);
            }
            return;
        }
    }

    unsafe fn begin_sample(&mut self, gl: &glow::Context, filtered: bool) -> Option<usize> {
        if !filtered {
            return None;
        }
        self.filtered_callbacks = self.filtered_callbacks.wrapping_add(1);
        if !self
            .filtered_callbacks
            .is_multiple_of(GPU_FILTER_SAMPLE_STRIDE)
            || self.slots.is_empty()
        {
            return None;
        }
        for offset in 0..self.slots.len() {
            let index = (self.next_write + offset) % self.slots.len();
            if self.slots[index].pending {
                continue;
            }
            gl.begin_query(glow::TIME_ELAPSED, self.slots[index].query);
            self.next_write = (index + 1) % self.slots.len();
            return Some(index);
        }
        record_gpu_filter_sample_drop();
        None
    }

    unsafe fn end_sample(&mut self, gl: &glow::Context, index: usize) {
        gl.end_query(glow::TIME_ELAPSED);
        self.slots[index].pending = true;
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct GlResources {
    program: glow::Program,
    vao: glow::VertexArray,
    backdrop_texture: glow::Texture,
    backdrop_fbo: glow::Framebuffer,
    backdrop_size: (i32, i32),
    source_uniform: Option<glow::UniformLocation>,
    backdrop_uniform: Option<glow::UniformLocation>,
    backdrop_uv_min_uniform: Option<glow::UniformLocation>,
    backdrop_uv_max_uniform: Option<glow::UniformLocation>,
    mode_uniform: Option<glow::UniformLocation>,
    passthrough_uniform: Option<glow::UniformLocation>,
    source_mask_uniform: Option<glow::UniformLocation>,
    source_mask_enabled_uniform: Option<glow::UniformLocation>,
    source_srgb_uniform: Option<glow::UniformLocation>,
    source_opacity_uniform: Option<glow::UniformLocation>,
    source_uv_min_uniform: Option<glow::UniformLocation>,
    source_uv_max_uniform: Option<glow::UniformLocation>,
    source_srgb: bool,
    group_program: glow::Program,
    group_vao: glow::VertexArray,
    group_vbo: glow::Buffer,
    group_ebo: glow::Buffer,
    group_vertex_data: Vec<f32>,
    group_texture: glow::Texture,
    group_fbo: glow::Framebuffer,
    group_msaa_fbo: glow::Framebuffer,
    group_msaa_color: glow::Renderbuffer,
    group_size: (i32, i32),
    group_ppp_uniform: Option<glow::UniformLocation>,
    group_origin_uniform: Option<glow::UniformLocation>,
    group_size_uniform: Option<glow::UniformLocation>,
    group_textured_program: glow::Program,
    group_textured_ppp_uniform: Option<glow::UniformLocation>,
    group_textured_origin_uniform: Option<glow::UniformLocation>,
    group_textured_size_uniform: Option<glow::UniformLocation>,
    group_textured_texture_uniform: Option<glow::UniformLocation>,
    group_textured_srgb_uniform: Option<glow::UniformLocation>,
    group_textured_color_scale_uniform: Option<glow::UniformLocation>,
    group_textured_color_offset_uniform: Option<glow::UniformLocation>,
    cached_solid_program: glow::Program,
    cached_solid_vao: glow::VertexArray,
    cached_solid_screen_size_uniform: Option<glow::UniformLocation>,
    cached_solid_source_origin_uniform: Option<glow::UniformLocation>,
    cached_solid_target_origin_uniform: Option<glow::UniformLocation>,
    cached_solid_linear_uniform: Option<glow::UniformLocation>,
    cached_solid_fixed_screen_offset_uniform: Option<glow::UniformLocation>,
    cached_solid_offscreen_uniform: Option<glow::UniformLocation>,
    cached_solid_screen_uv_tile_uniform: Option<glow::UniformLocation>,
    cached_solid_texture_uniform: Option<glow::UniformLocation>,
    cached_solid_srgb_texture_uniform: Option<glow::UniformLocation>,
    cached_solid_color_scale_uniform: Option<glow::UniformLocation>,
    cached_solid_color_offset_uniform: Option<glow::UniformLocation>,
    cached_solid_buffers: HashMap<usize, CachedSolidMeshBuffers>,
    cached_solid_bytes: usize,
    cached_solid_clock: u64,
    gradient_program: glow::Program,
    gradient_vao: glow::VertexArray,
    gradient_stop_texture: glow::Texture,
    gradient_screen_size_uniform: Option<glow::UniformLocation>,
    gradient_source_origin_uniform: Option<glow::UniformLocation>,
    gradient_target_origin_uniform: Option<glow::UniformLocation>,
    gradient_linear_uniform: Option<glow::UniformLocation>,
    gradient_inverse_linear_uniform: Option<glow::UniformLocation>,
    gradient_inverse_translation_uniform: Option<glow::UniformLocation>,
    gradient_kind_uniform: Option<glow::UniformLocation>,
    gradient_stop_count_uniform: Option<glow::UniformLocation>,
    gradient_stops_uniform: Option<glow::UniformLocation>,
    gradient_uniform_flag_uniform: Option<glow::UniformLocation>,
    gradient_uniform_color_uniform: Option<glow::UniformLocation>,
    gradient_tint_uniform: Option<glow::UniformLocation>,
    gradient_additive_uniform: Option<glow::UniformLocation>,
    gradient_color_scale_uniform: Option<glow::UniformLocation>,
    gradient_color_offset_uniform: Option<glow::UniformLocation>,
    gradient_screen_offset_uniform: Option<glow::UniformLocation>,
    gradient_offscreen_uniform: Option<glow::UniformLocation>,
    gradient_buffers: HashMap<usize, CachedSolidMeshBuffers>,
    gradient_stop_data: Vec<f32>,
    /// The stops the stop texture holds now. Shapes imported together often
    /// share a gradient, and re-sending the same stops for each one costs an
    /// upload into a texture the previous draw is still reading.
    gradient_stops_uploaded: Vec<GradientStop>,
    /// The framebuffer egui has bound for the running paint callback, where
    /// its output belongs. Asking GL for the binding instead stalls until the
    /// driver catches up (NVIDIA's threaded optimisation), and every filtered
    /// group asked twice: ~0.3 ms each, 15 ms a frame on a stage of glows.
    target_framebuffer: Option<glow::Framebuffer>,
    mask_apply_program: glow::Program,
    mask_apply_source_uniform: Option<glow::UniformLocation>,
    mask_apply_mask_uniform: Option<glow::UniformLocation>,
    filter_program: glow::Program,
    filter_source_uniform: Option<glow::UniformLocation>,
    filter_uv_max_uniform: Option<glow::UniformLocation>,
    filter_texel_uniform: Option<glow::UniformLocation>,
    filter_direction_uniform: Option<glow::UniformLocation>,
    filter_radius_uniform: Option<glow::UniformLocation>,
    combine_program: glow::Program,
    combine_body_uniform: Option<glow::UniformLocation>,
    combine_glow_uniform: Option<glow::UniformLocation>,
    combine_body_uv_max_uniform: Option<glow::UniformLocation>,
    combine_glow_uv_max_uniform: Option<glow::UniformLocation>,
    combine_glow_color_uniform: Option<glow::UniformLocation>,
    combine_glow_strength_uniform: Option<glow::UniformLocation>,
    filter_textures: [glow::Texture; 3],
    filter_fbos: [glow::Framebuffer; 3],
    filter_size: (i32, i32),
    gpu_filter_timer: GpuFilterTimer,
    filtered_group_cache: HashMap<Vec<u64>, CachedFilteredGroup>,
    filtered_group_cache_bytes: usize,
    filtered_group_cache_clock: u64,
    filtered_group_pending: HashMap<Vec<u64>, usize>,
    filtered_group_pending_words: usize,
}

/// Paint an egui texture with a q0s placement blend mode without rasterising
/// the rest of the stage. `Normal` stays on egui's ordinary textured-mesh path.
/// Other modes use a tiny OpenGL callback that resolves only this rectangle's
/// current framebuffer into a local texture, blends against it, and writes the
/// result back to the same rectangle.
pub fn paint_texture(painter: &Painter, rect: Rect, texture_id: TextureId, blend_mode: BlendMode) {
    paint_texture_impl(painter, rect, texture_id, blend_mode, false);
}

/// The editor stage and Library preview are painted over an opaque paper/background.
/// On an opaque backdrop, Multiply and Screen can use the fixed-function blend
/// unit exactly, avoiding the expensive framebuffer resolve/copy used by the
/// generic compositor.
pub fn paint_texture_on_opaque_backdrop(
    painter: &Painter,
    rect: Rect,
    texture_id: TextureId,
    blend_mode: BlendMode,
) {
    paint_texture_impl(painter, rect, texture_id, blend_mode, true);
}

/// Composite a group of already-tessellated solid egui meshes without first
/// asking q0s-format to CPU-rasterize the q0rg. The group is rasterized only by
/// the GPU into a small 4x-MSAA offscreen target, then blended once as a display
/// object so overlapping children keep group blend semantics.
pub fn paint_solid_mesh_group_on_opaque_backdrop(
    painter: &Painter,
    rect: Rect,
    meshes: Vec<Mesh>,
    blend_mode: BlendMode,
) {
    paint_solid_mesh_group_with_opacity_on_opaque_backdrop(painter, rect, meshes, blend_mode, 1.0);
}

/// GPU-compose one vector mesh group with display-object opacity. Children are
/// first composited at full opacity into the offscreen target, then group alpha
/// is applied once so overlaps do not darken each other.
pub fn paint_solid_mesh_group_with_opacity_on_opaque_backdrop(
    painter: &Painter,
    rect: Rect,
    meshes: Vec<Mesh>,
    blend_mode: BlendMode,
    opacity: f32,
) {
    if meshes.is_empty() || opacity <= 1.0e-6 {
        return;
    }
    if blend_mode == BlendMode::Normal && opacity >= 0.999_999 {
        for mesh in meshes {
            painter.add(Shape::Mesh(mesh));
        }
        return;
    }

    #[cfg(target_arch = "wasm32")]
    {
        web_mask::paint(
            painter,
            rect,
            Vec::new(),
            vec![VectorMaskedPlacement {
                primitives: meshes
                    .into_iter()
                    .map(VectorGroupPrimitive::Solid)
                    .collect(),
                blend_mode,
                opacity,
            }],
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let meshes = Arc::new(meshes);
        let mode = blend_mode_tag(blend_mode);
        let fixed_opaque =
            blend_mode == BlendMode::Normal || uses_opaque_fixed_path(blend_mode, true);
        let opacity = opacity.clamp(0.0, 1.0);
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.paint_solid_group(
                        gl,
                        meshes.as_slice(),
                        mode,
                        fixed_opaque,
                        opacity,
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                    );
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
fn apply_cached_mesh_linear(vector: egui::Vec2, linear: [f32; 4]) -> egui::Vec2 {
    egui::vec2(
        linear[0] * vector.x + linear[1] * vector.y,
        linear[2] * vector.x + linear[3] * vector.y,
    )
}

#[cfg(any(test, target_arch = "wasm32"))]
fn transform_fixed_screen_offset(offset: egui::Vec2, linear: [f32; 4]) -> egui::Vec2 {
    let length = offset.length();
    if length <= 1.0e-12 {
        return egui::Vec2::ZERO;
    }
    let det = linear[0] * linear[3] - linear[1] * linear[2];
    if det.abs() <= 1.0e-12 || !det.is_finite() {
        let fallback = apply_cached_mesh_linear(offset, linear);
        let fallback_length = fallback.length();
        return if fallback_length > 1.0e-12 {
            fallback * (length / fallback_length)
        } else {
            offset
        };
    }
    let normal = egui::vec2(
        (linear[3] * offset.x - linear[2] * offset.y) / det,
        (-linear[1] * offset.x + linear[0] * offset.y) / det,
    );
    let normal_length = normal.length();
    if normal_length > 1.0e-12 && normal_length.is_finite() {
        normal * (length / normal_length)
    } else {
        offset
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
fn reproject_cached_mesh_point_affine(
    point: Pos2,
    fixed_offset: egui::Vec2,
    source_origin: Pos2,
    target_origin: Pos2,
    linear: [f32; 4],
) -> Pos2 {
    let base = point - fixed_offset;
    target_origin
        + apply_cached_mesh_linear(base - source_origin, linear)
        + transform_fixed_screen_offset(fixed_offset, linear)
}

#[derive(Clone, Copy, Debug)]
pub struct CachedMeshTransform {
    pub source_origin: Pos2,
    pub target_origin: Pos2,
    pub linear: [f32; 4],
    pub fixed_screen_offset: bool,
}

/// Paint an already-tessellated egui mesh without feeding its full vertex/index
/// payload through egui again every frame. The first native draw uploads the
/// exact mesh to a persistent GL buffer; later draws only change the cheap camera
/// reprojection uniforms. This deliberately preserves the mesh triangles, colors,
/// UVs and draw order byte-for-byte.
///
/// This is intended for large stable editor overlays such as raw selection
/// outlines. It is not a geometry simplifier.
pub fn paint_cached_mesh(
    painter: &Painter,
    rect: Rect,
    mesh: Arc<Mesh>,
    source_origin: Pos2,
    target_origin: Pos2,
    scale: f32,
    screen_uv_tile: Option<f32>,
) {
    let scale = if scale.is_finite() { scale } else { 1.0 };
    paint_cached_mesh_affine(
        painter,
        rect,
        mesh,
        CachedMeshTransform {
            source_origin,
            target_origin,
            linear: [scale, 0.0, 0.0, scale],
            fixed_screen_offset: false,
        },
        screen_uv_tile,
    );
}

/// Affine variant used by selection overlays. `fixed_screen_offset` treats each
/// vertex UV as a screen-space stroke extrusion from its zero-width centerline.
/// The centerline follows the full affine transform while the extrusion keeps
/// its original pixel length and rotates by the inverse-transpose normal map.
/// That keeps 1 px / 2 px editor outlines exact through zoom, rotation, scale,
/// reflection and skew without rebuilding the mesh on the CPU.
pub fn paint_cached_mesh_affine(
    painter: &Painter,
    rect: Rect,
    mesh: Arc<Mesh>,
    transform: CachedMeshTransform,
    screen_uv_tile: Option<f32>,
) {
    paint_cached_mesh_affine_color(
        painter,
        rect,
        mesh,
        transform,
        screen_uv_tile,
        ColorTransform::default(),
    );
}

pub fn paint_cached_mesh_affine_color(
    painter: &Painter,
    rect: Rect,
    mesh: Arc<Mesh>,
    transform: CachedMeshTransform,
    screen_uv_tile: Option<f32>,
    color_transform: ColorTransform,
) {
    if mesh.vertices.is_empty() || mesh.indices.is_empty() || !rect.is_positive() {
        return;
    }
    let CachedMeshTransform {
        source_origin,
        target_origin,
        linear,
        fixed_screen_offset,
    } = transform;
    let linear = if linear.iter().all(|value| value.is_finite()) {
        linear
    } else {
        [1.0, 0.0, 0.0, 1.0]
    };

    #[cfg(target_arch = "wasm32")]
    {
        let mut fallback = (*mesh).clone();
        for vertex in &mut fallback.vertices {
            let fixed_offset = if fixed_screen_offset {
                egui::vec2(vertex.uv.x, vertex.uv.y)
            } else {
                egui::Vec2::ZERO
            };
            vertex.color = color_transform.apply(vertex.color);
            vertex.pos = reproject_cached_mesh_point_affine(
                vertex.pos,
                fixed_offset,
                source_origin,
                target_origin,
                linear,
            );
            if let Some(tile) = screen_uv_tile.filter(|tile| *tile > 0.0) {
                vertex.uv = pos2(vertex.pos.x / tile, vertex.pos.y / tile);
            } else if fixed_screen_offset {
                vertex.uv = Pos2::ZERO;
            }
        }
        painter.add(Shape::Mesh(fallback));
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let Some(texture) = glow_painter.texture(mesh.texture_id) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.paint_cached_mesh(
                        gl,
                        &mesh,
                        texture,
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                        source_origin,
                        target_origin,
                        linear,
                        screen_uv_tile.unwrap_or(0.0),
                        fixed_screen_offset,
                        false,
                        color_transform,
                    );
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

/// Analytic vector gradient paint. The shape stays a triangulated vector mesh;
/// the gradient field is evaluated per-fragment on the GPU. No spatial raster
/// texture is generated, so zoom cannot reveal pixels or force re-rasterization.
#[derive(Clone)]
pub struct GradientMeshPaint {
    pub transform: CachedMeshTransform,
    /// Bounds of the source mesh in the same local coordinates as its vertices.
    /// Group callbacks transform these four corners instead of scanning every
    /// vertex on every repaint.
    pub source_bounds: Rect,
    /// Inverse authored gradient field: local vector coordinate -> normalized
    /// gradient coordinate. Stored as [a11, a12, a21, a22, tx, ty].
    pub gradient_inverse: [f32; 6],
    pub kind: GradientKind,
    pub stops: Arc<Vec<GradientStop>>,
    pub tint: Color32,
    pub color_transform: ColorTransform,
    /// Adds its light to what is behind instead of covering it.
    pub additive: bool,
}

/// An affine RGB effect. Offsets are multiplied by coverage in premultiplied
/// shaders, so tint never changes alpha or fills transparent holes.
#[derive(Clone, Copy, Debug)]
pub struct ColorTransform {
    pub scale: [f32; 3],
    pub offset: [f32; 3],
}

impl Default for ColorTransform {
    fn default() -> Self {
        Self {
            scale: [1.0; 3],
            offset: [0.0; 3],
        }
    }
}

impl ColorTransform {
    pub fn is_identity(self) -> bool {
        self.scale == [1.0; 3] && self.offset == [0.0; 3]
    }

    pub fn tint(effect: q0s_format::v2::TintFx) -> Self {
        let amount = effect.amount.clamp(0.0, 1.0);
        Self {
            scale: [1.0 - amount; 3],
            offset: [effect.color.r, effect.color.g, effect.color.b]
                .map(|channel| amount * f32::from(channel) / 255.0),
        }
    }

    pub fn then(self, outer: Self) -> Self {
        Self {
            scale: std::array::from_fn(|i| self.scale[i] * outer.scale[i]),
            offset: std::array::from_fn(|i| self.offset[i] * outer.scale[i] + outer.offset[i]),
        }
    }

    pub fn apply(self, color: Color32) -> Color32 {
        if self.is_identity() || color.a() == 0 {
            return color;
        }
        let [r, g, b, a] = color.to_srgba_unmultiplied();
        let rgb = [r, g, b];
        let channel = |i: usize| {
            (f32::from(rgb[i]) * self.scale[i] + 255.0 * self.offset[i])
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Color32::from_rgba_unmultiplied(channel(0), channel(1), channel(2), a)
    }
}

#[derive(Clone)]
pub enum VectorGroupPrimitive {
    Solid(Mesh),
    Textured {
        mesh: Arc<Mesh>,
        color_transform: ColorTransform,
    },
    Gradient {
        mesh: Arc<Mesh>,
        paint: GradientMeshPaint,
    },
}

pub fn transform_primitive_colors(primitives: &mut [VectorGroupPrimitive], effect: ColorTransform) {
    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                for vertex in &mut mesh.vertices {
                    vertex.color = effect.apply(vertex.color);
                }
            }
            VectorGroupPrimitive::Textured {
                color_transform, ..
            } => {
                *color_transform = color_transform.then(effect);
            }
            VectorGroupPrimitive::Gradient { paint, .. } => {
                paint.color_transform = paint.color_transform.then(effect);
            }
        }
    }
}

/// Fades primitives by `opacity`. Painting them directly afterwards matches
/// a faded group only while they do not overlap one another.
pub fn fade_primitives(primitives: &mut [VectorGroupPrimitive], opacity: f32) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity >= 1.0 {
        return;
    }
    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                for vertex in &mut mesh.vertices {
                    vertex.color = vertex.color.gamma_multiply(opacity);
                }
            }
            VectorGroupPrimitive::Textured { mesh, .. } => {
                for vertex in &mut Arc::make_mut(mesh).vertices {
                    vertex.color = vertex.color.gamma_multiply(opacity);
                }
            }
            VectorGroupPrimitive::Gradient { paint, .. } => {
                let [r, g, b, a] = paint.tint.to_srgba_unmultiplied();
                paint.tint = Color32::from_rgba_unmultiplied(
                    r,
                    g,
                    b,
                    (f32::from(a) * opacity).round().clamp(0.0, 255.0) as u8,
                );
            }
        }
    }
}

/// Makes primitives add their light to what is behind them: premultiplied
/// colour with no alpha blends as a plain sum.
pub fn make_primitives_additive(primitives: &mut [VectorGroupPrimitive]) {
    let additive = |color: Color32| {
        let [r, g, b, _] = color.to_array();
        Color32::from_rgba_premultiplied(r, g, b, 0)
    };
    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                for vertex in &mut mesh.vertices {
                    vertex.color = additive(vertex.color);
                }
            }
            VectorGroupPrimitive::Textured { mesh, .. } => {
                for vertex in &mut Arc::make_mut(mesh).vertices {
                    vertex.color = additive(vertex.color);
                }
            }
            VectorGroupPrimitive::Gradient { paint, .. } => paint.additive = true,
        }
    }
}

/// Submit color-only artwork directly, without an intermediate group bitmap.
pub fn paint_vector_primitives(painter: &Painter, primitives: Vec<VectorGroupPrimitive>) {
    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                painter.add(Shape::Mesh(mesh));
            }
            VectorGroupPrimitive::Gradient { mesh, paint } => {
                paint_gradient_mesh(painter, painter.clip_rect(), mesh, paint);
            }
            VectorGroupPrimitive::Textured {
                mesh,
                color_transform,
            } => {
                paint_cached_mesh_affine_color(
                    painter,
                    painter.clip_rect(),
                    mesh,
                    CachedMeshTransform {
                        source_origin: Pos2::ZERO,
                        target_origin: Pos2::ZERO,
                        linear: [1.0, 0.0, 0.0, 1.0],
                        fixed_screen_offset: false,
                    },
                    None,
                    color_transform,
                );
            }
        }
    }
}

pub fn paint_mesh_color(painter: &Painter, mut mesh: Mesh, effect: ColorTransform) {
    if effect.is_identity() {
        painter.add(Shape::Mesh(mesh));
    } else if mesh.texture_id == TextureId::default() {
        for vertex in &mut mesh.vertices {
            vertex.color = effect.apply(vertex.color);
        }
        painter.add(Shape::Mesh(mesh));
    } else {
        paint_vector_primitives(
            painter,
            vec![VectorGroupPrimitive::Textured {
                mesh: Arc::new(mesh),
                color_transform: effect,
            }],
        );
    }
}

/// One independently blended placement inside a timeline layer that is clipped
/// by a vector mask. Each placement is masked before it is composited so layer
/// overlap and blend modes keep their normal ordering.
pub struct VectorMaskedPlacement {
    pub primitives: Vec<VectorGroupPrimitive>,
    pub blend_mode: BlendMode,
    pub opacity: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct VectorGroupFx {
    pub blur_radius_points: [f32; 2],
    pub blur_quality: u8,
    pub glow_radius_points: [f32; 2],
    pub glow_quality: u8,
    pub glow_color: Color32,
    pub glow_strength: f32,
}

impl Default for VectorGroupFx {
    fn default() -> Self {
        Self {
            blur_radius_points: [0.0, 0.0],
            blur_quality: 1,
            glow_radius_points: [0.0, 0.0],
            glow_quality: 1,
            glow_color: Color32::TRANSPARENT,
            glow_strength: 0.0,
        }
    }
}

impl VectorGroupFx {
    fn has_blur(self) -> bool {
        self.blur_radius_points[0] > 0.5 || self.blur_radius_points[1] > 0.5
    }

    fn has_glow(self) -> bool {
        self.glow_strength > 1.0e-6
            && self.glow_color.a() > 0
            && (self.glow_radius_points[0] > 0.5 || self.glow_radius_points[1] > 0.5)
    }
}

fn transformed_mesh_point(point: Pos2, transform: CachedMeshTransform) -> Pos2 {
    let delta = point - transform.source_origin;
    pos2(
        transform.target_origin.x + transform.linear[0] * delta.x + transform.linear[1] * delta.y,
        transform.target_origin.y + transform.linear[2] * delta.x + transform.linear[3] * delta.y,
    )
}

fn vector_group_rect(primitives: &[VectorGroupPrimitive]) -> Option<Rect> {
    let mut min = pos2(f32::INFINITY, f32::INFINITY);
    let mut max = pos2(f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut any = false;
    let mut include = |point: Pos2| {
        if point.x.is_finite() && point.y.is_finite() {
            min.x = min.x.min(point.x);
            min.y = min.y.min(point.y);
            max.x = max.x.max(point.x);
            max.y = max.y.max(point.y);
            any = true;
        }
    };
    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                for vertex in &mesh.vertices {
                    include(vertex.pos);
                }
            }
            VectorGroupPrimitive::Textured { mesh, .. } => {
                for vertex in &mesh.vertices {
                    include(vertex.pos);
                }
            }
            VectorGroupPrimitive::Gradient { paint, .. } => {
                for point in [
                    paint.source_bounds.left_top(),
                    paint.source_bounds.right_top(),
                    paint.source_bounds.right_bottom(),
                    paint.source_bounds.left_bottom(),
                ] {
                    include(transformed_mesh_point(point, paint.transform));
                }
            }
        }
    }
    (any && min.x < max.x && min.y < max.y).then(|| Rect::from_min_max(min, max).expand(1.0))
}

#[cfg(not(target_arch = "wasm32"))]
fn push_signature_f32(signature: &mut Vec<u64>, value: f32) {
    signature.push(u64::from(value.to_bits()));
}

#[cfg(not(target_arch = "wasm32"))]
fn push_mesh_signature(signature: &mut Vec<u64>, mesh: &Mesh) -> bool {
    signature.push(mesh.vertices.len() as u64);
    signature.push(mesh.indices.len() as u64);
    for vertex in &mesh.vertices {
        push_signature_f32(signature, vertex.pos.x);
        push_signature_f32(signature, vertex.pos.y);
        push_signature_f32(signature, vertex.uv.x);
        push_signature_f32(signature, vertex.uv.y);
        let [r, g, b, a] = vertex.color.to_array();
        signature.push(u64::from(u32::from_le_bytes([r, g, b, a])));
        if signature.len() > FILTERED_GROUP_CACHE_MAX_SIGNATURE_WORDS {
            return false;
        }
    }
    for index in &mesh.indices {
        signature.push(u64::from(*index));
        if signature.len() > FILTERED_GROUP_CACHE_MAX_SIGNATURE_WORDS {
            return false;
        }
    }
    true
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn filtered_group_signature(
    primitives: &[VectorGroupPrimitive],
    mode: i32,
    fixed_opaque: bool,
    opacity: f32,
    fx: VectorGroupFx,
    region: CallbackRegion,
    pixels_per_point: f32,
    screen_size_px: [u32; 2],
) -> Option<Vec<u64>> {
    if !fx.has_blur() && !fx.has_glow() {
        return None;
    }

    let mut signature = Vec::with_capacity(64);
    signature.extend([
        primitives.len() as u64,
        mode as u64,
        u64::from(fixed_opaque),
    ]);
    push_signature_f32(&mut signature, opacity);
    for value in fx.blur_radius_points {
        push_signature_f32(&mut signature, value);
    }
    signature.push(u64::from(fx.blur_quality));
    for value in fx.glow_radius_points {
        push_signature_f32(&mut signature, value);
    }
    signature.push(u64::from(fx.glow_quality));
    signature.extend(fx.glow_color.to_array().map(u64::from));
    push_signature_f32(&mut signature, fx.glow_strength);
    signature.extend([
        region.left as u64,
        region.bottom as u64,
        region.width as u64,
        region.height as u64,
        u64::from(screen_size_px[0]),
        u64::from(screen_size_px[1]),
    ]);
    push_signature_f32(&mut signature, pixels_per_point);
    for value in region.source_uv_min.into_iter().chain(region.source_uv_max) {
        push_signature_f32(&mut signature, value);
    }

    for primitive in primitives {
        match primitive {
            VectorGroupPrimitive::Solid(mesh) => {
                signature.push(0);
                if !push_mesh_signature(&mut signature, mesh) {
                    return None;
                }
            }
            // Bitmap content can change behind a stable TextureId. Keep this path
            // uncached until texture updates can participate in cache validation.
            VectorGroupPrimitive::Textured { .. } => return None,
            VectorGroupPrimitive::Gradient { mesh, paint } => {
                signature.push(2);
                if !push_mesh_signature(&mut signature, mesh) {
                    return None;
                }
                let transform = paint.transform;
                push_signature_f32(&mut signature, transform.source_origin.x);
                push_signature_f32(&mut signature, transform.source_origin.y);
                push_signature_f32(&mut signature, transform.target_origin.x);
                push_signature_f32(&mut signature, transform.target_origin.y);
                for value in transform.linear {
                    push_signature_f32(&mut signature, value);
                }
                signature.push(u64::from(transform.fixed_screen_offset));
                for value in [
                    paint.source_bounds.left(),
                    paint.source_bounds.top(),
                    paint.source_bounds.right(),
                    paint.source_bounds.bottom(),
                ] {
                    push_signature_f32(&mut signature, value);
                }
                for value in paint.gradient_inverse {
                    push_signature_f32(&mut signature, value);
                }
                signature.push(match paint.kind {
                    GradientKind::Linear => 0,
                    GradientKind::Radial => 1,
                });
                signature.extend(paint.tint.to_array().map(u64::from));
                for value in paint
                    .color_transform
                    .scale
                    .into_iter()
                    .chain(paint.color_transform.offset)
                {
                    push_signature_f32(&mut signature, value);
                }
                signature.push(paint.stops.len() as u64);
                for stop in paint.stops.iter() {
                    push_signature_f32(&mut signature, stop.position);
                    signature.extend([
                        u64::from(stop.color.r),
                        u64::from(stop.color.g),
                        u64::from(stop.color.b),
                        u64::from(stop.color.a),
                    ]);
                }
            }
        }
        if signature.len() > FILTERED_GROUP_CACHE_MAX_SIGNATURE_WORDS {
            return None;
        }
    }
    Some(signature)
}

#[cfg(not(target_arch = "wasm32"))]
fn vector_group_mesh_counts(primitives: &[VectorGroupPrimitive]) -> (u64, u64, u64) {
    let mut primitive_count = 0_u64;
    let mut vertex_count = 0_u64;
    let mut index_count = 0_u64;
    for primitive in primitives {
        let mesh = match primitive {
            VectorGroupPrimitive::Solid(mesh) => mesh,
            VectorGroupPrimitive::Textured { mesh, .. }
            | VectorGroupPrimitive::Gradient { mesh, .. } => mesh.as_ref(),
        };
        if mesh.vertices.is_empty() || mesh.indices.is_empty() {
            continue;
        }
        primitive_count = primitive_count.saturating_add(1);
        vertex_count = vertex_count.saturating_add(mesh.vertices.len() as u64);
        index_count = index_count.saturating_add(mesh.indices.len() as u64);
    }
    (primitive_count, vertex_count, index_count)
}

/// Composite an ordered vector display-object group on the GPU. Solid meshes and
/// analytic gradients stay vector; opacity is applied once after child overlap.
pub fn paint_vector_group_on_opaque_backdrop(
    painter: &Painter,
    primitives: Vec<VectorGroupPrimitive>,
    blend_mode: BlendMode,
    opacity: f32,
) {
    paint_vector_group_fx_on_opaque_backdrop(
        painter,
        primitives,
        blend_mode,
        opacity,
        VectorGroupFx::default(),
    );
}

/// GPU-compose a vector display-object group and apply Animate-style placement
/// blur/glow in the same transient framebuffer. The source remains vector/analytic
/// until the current-frame offscreen pass; no persistent bitmap sprite is created.
pub fn paint_vector_group_fx_on_opaque_backdrop(
    painter: &Painter,
    primitives: Vec<VectorGroupPrimitive>,
    blend_mode: BlendMode,
    opacity: f32,
    fx: VectorGroupFx,
) {
    paint_vector_group_fx_impl(painter, primitives, blend_mode, opacity, fx, false);
}

/// Reuse an exact filtered vector result while the stage is idle. The caller
/// disables this during playback and active transforms so changing frames do
/// not fill the cache with one-use entries.
pub fn paint_vector_group_fx_cached_on_opaque_backdrop(
    painter: &Painter,
    primitives: Vec<VectorGroupPrimitive>,
    blend_mode: BlendMode,
    opacity: f32,
    fx: VectorGroupFx,
) {
    paint_vector_group_fx_impl(painter, primitives, blend_mode, opacity, fx, true);
}

/// Render mask and placement geometry into transient GPU targets, apply the
/// mask alpha in a shader, then composite each placement in timeline order.
/// Neither the artwork nor the mask is read back to the CPU or stored as a
/// bitmap asset.
pub fn paint_vector_masked_placements_on_opaque_backdrop(
    painter: &Painter,
    masks: Vec<Vec<VectorGroupPrimitive>>,
    placements: Vec<VectorMaskedPlacement>,
) {
    if masks.is_empty() || masks.iter().any(Vec::is_empty) || placements.is_empty() {
        return;
    }
    let Some(mut rect) = placements
        .iter()
        .filter_map(|placement| vector_group_rect(&placement.primitives))
        .reduce(|a, b| a.union(b))
    else {
        return;
    };
    rect = rect.expand(1.0);

    #[cfg(target_arch = "wasm32")]
    {
        web_mask::paint(painter, rect, masks, placements);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let masks = Arc::new(masks);
        let placements = Arc::new(placements);
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.paint_vector_masked_placements(
                        glow_painter,
                        gl,
                        masks.as_slice(),
                        placements.as_slice(),
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                    );
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

fn paint_vector_group_fx_impl(
    painter: &Painter,
    primitives: Vec<VectorGroupPrimitive>,
    blend_mode: BlendMode,
    opacity: f32,
    fx: VectorGroupFx,
    cache_active: bool,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    if primitives.is_empty() || opacity <= 1.0e-6 {
        return;
    }
    let Some(mut rect) = vector_group_rect(&primitives) else {
        return;
    };
    if fx.has_blur() || fx.has_glow() {
        let pad_x = fx.blur_radius_points[0]
            .max(fx.glow_radius_points[0])
            .max(0.0)
            + 2.0;
        let pad_y = fx.blur_radius_points[1]
            .max(fx.glow_radius_points[1])
            .max(0.0)
            + 2.0;
        rect = Rect::from_min_max(
            pos2(rect.min.x - pad_x, rect.min.y - pad_y),
            pos2(rect.max.x + pad_x, rect.max.y + pad_y),
        );
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = cache_active;
        web_mask::paint_fx(painter, rect, primitives, blend_mode, opacity, fx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let primitives = Arc::new(primitives);
        let mode = blend_mode_tag(blend_mode);
        let fixed_opaque =
            blend_mode == BlendMode::Normal || uses_opaque_fixed_path(blend_mode, true);
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.paint_vector_group(
                        glow_painter,
                        gl,
                        primitives.as_slice(),
                        mode,
                        fixed_opaque,
                        opacity,
                        fx,
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                        cache_active,
                    );
                }
            });
        });
        record_paint_callback(painter, rect, Some(fx));
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}
pub fn paint_gradient_mesh(
    painter: &Painter,
    rect: Rect,
    mesh: Arc<Mesh>,
    paint: GradientMeshPaint,
) {
    if mesh.vertices.is_empty() || mesh.indices.is_empty() || !rect.is_positive() {
        return;
    }
    let stop_count = paint.stops.len().min(256);
    if stop_count == 0 {
        return;
    }

    #[cfg(target_arch = "wasm32")]
    {
        web_mask::gradient(painter, rect, mesh, paint);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.paint_gradient(
                        gl,
                        &mesh,
                        &paint,
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                    );
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

/// Draw a run of vector meshes, in order, in one paint callback. Solid fills
/// and strokes ride the gradient shader with a single colour, so once their
/// meshes are on the GPU a frame sends only transforms and colours. Drawing
/// a stage of imported Animate art this way replaces thousands of callbacks
/// and the per-frame upload of every vertex.
pub fn paint_gradient_mesh_run(painter: &Painter, items: Vec<(Arc<Mesh>, GradientMeshPaint)>) {
    if items.is_empty() {
        return;
    }
    let rect = painter.clip_rect();
    if !rect.is_positive() {
        return;
    }

    #[cfg(target_arch = "wasm32")]
    {
        web_mask::gradient_run(painter, rect, items);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let items = Arc::new(items);
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    resources.begin_screen_gradients(
                        gl,
                        region,
                        info.pixels_per_point,
                        info.screen_size_px,
                    );
                    let mut blend_additive = false;
                    for (mesh, paint) in items.iter() {
                        if paint.additive != blend_additive {
                            blend_additive = paint.additive;
                            gl.blend_func_separate(
                                glow::ONE,
                                if blend_additive {
                                    glow::ONE
                                } else {
                                    glow::ONE_MINUS_SRC_ALPHA
                                },
                                glow::ONE_MINUS_DST_ALPHA,
                                glow::ONE,
                            );
                        }
                        resources.draw_gradient_raw(gl, mesh, paint);
                    }
                    if blend_additive {
                        gl.blend_func_separate(
                            glow::ONE,
                            glow::ONE_MINUS_SRC_ALPHA,
                            glow::ONE_MINUS_DST_ALPHA,
                            glow::ONE,
                        );
                    }
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}

fn paint_texture_impl(
    painter: &Painter,
    rect: Rect,
    texture_id: TextureId,
    blend_mode: BlendMode,
    opaque_backdrop: bool,
) {
    if blend_mode == BlendMode::Normal {
        painter.image(
            texture_id,
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        return;
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = opaque_backdrop;
        let mut mesh = Mesh::with_texture(texture_id);
        mesh.add_rect_with_uv(
            rect,
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        web_mask::paint(
            painter,
            rect,
            Vec::new(),
            vec![VectorMaskedPlacement {
                primitives: vec![VectorGroupPrimitive::Textured {
                    mesh: Arc::new(mesh),
                    color_transform: ColorTransform::default(),
                }],
                blend_mode,
                opacity: 1.0,
            }],
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mode = blend_mode_tag(blend_mode);
        let fixed_opaque = uses_opaque_fixed_path(blend_mode, opaque_backdrop);
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let Some(source_texture) = glow_painter.texture(texture_id) else {
                return;
            };
            let gl = glow_painter.gl();
            let context_key = Arc::as_ptr(gl) as usize;
            let Some(region) = callback_region(
                info.viewport,
                info.clip_rect,
                info.pixels_per_point,
                info.screen_size_px,
            ) else {
                return;
            };

            GL_RESOURCES.with(|resources| {
                let mut resources = resources.borrow_mut();
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    resources.entry(context_key)
                {
                    if gl_unavailable(context_key) {
                        return;
                    }
                    let created = match unsafe { GlResources::new(gl) } {
                        Ok(created) => created,
                        Err(error) => {
                            mark_gl_unavailable(context_key, &error);
                            return;
                        }
                    };
                    entry.insert(created);
                }
                let Some(resources) = resources.get_mut(&context_key) else {
                    return;
                };
                resources.target_framebuffer = draw_framebuffer(glow_painter);
                unsafe {
                    if fixed_opaque {
                        resources.paint_opaque_fixed(
                            gl,
                            source_texture,
                            mode,
                            region,
                            resources.source_srgb,
                            1.0,
                            None,
                        );
                    } else {
                        resources.paint(
                            gl,
                            source_texture,
                            mode,
                            region,
                            resources.source_srgb,
                            1.0,
                            None,
                        );
                    }
                }
            });
        });
        record_paint_callback(painter, rect, None);
        painter.add(Shape::Callback(PaintCallback {
            rect,
            callback: Arc::new(callback),
        }));
    }
}
fn uses_opaque_fixed_path(mode: BlendMode, opaque_backdrop: bool) -> bool {
    opaque_backdrop && matches!(mode, BlendMode::Multiply | BlendMode::Screen)
}

fn blend_mode_tag(mode: BlendMode) -> i32 {
    match mode {
        BlendMode::Normal => 0,
        BlendMode::Multiply => 1,
        BlendMode::Screen => 2,
        BlendMode::Add => 3,
        BlendMode::Overlay => 4,
    }
}

/// The part of a reusable target a pass reads: its first `region` texels,
/// in that texture's own UV space.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SampleWindow {
    uv_max: [f32; 2],
    texel: [f32; 2],
}

impl SampleWindow {
    fn of(region: CallbackRegion, texture_size: (i32, i32)) -> Self {
        let width = texture_size.0.max(1) as f32;
        let height = texture_size.1.max(1) as f32;
        Self {
            uv_max: [region.width as f32 / width, region.height as f32 / height],
            texel: [1.0 / width, 1.0 / height],
        }
    }
}

fn grown_target_capacity(current: (i32, i32), needed: (i32, i32)) -> (i32, i32) {
    const BLOCK: i32 = 256;
    let grow = |have: i32, need: i32| {
        if have >= need {
            have
        } else {
            ((need.max(1) + BLOCK - 1) / BLOCK) * BLOCK
        }
    };
    (grow(current.0, needed.0), grow(current.1, needed.1))
}
/// Continuous (fractional) box-blur half-widths matching a Gaussian of
/// Continuous fractional radius for a discrete symmetric box kernel with `2r + 1`
/// unit taps and two symmetric edge taps weighted by `frac = radius - r` at `±(r + 1)`,
/// solved in closed form so its discrete variance equals `target_variance` exactly.
fn discrete_box_radius_for_variance(target_variance: f32) -> f32 {
    if !target_variance.is_finite() || target_variance <= 0.0 {
        return 0.0;
    }
    // At integer radius r (frac = 0), variance = r * (r + 1) / 3.
    let r = ((((12.0 * target_variance + 1.0).sqrt() - 1.0) * 0.5).floor() as i32).max(0);
    let rf = r as f32;
    let base_var = rf * (rf + 1.0) / 3.0;
    let next_edge_sq = (rf + 1.0) * (rf + 1.0);
    let denom = 2.0 * (next_edge_sq - target_variance);
    let frac = if denom > 1.0e-6 {
        ((2.0 * rf + 1.0) * (target_variance - base_var) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    rf + frac
}

/// `sigma = support_radius_px / 3.5` across `passes` passes.
///
/// Unlike integer-only box radii, solving exact discrete kernel variance per pass
/// keeps small glows accurate and smooth across zoom levels (no disappearing small
/// glows at 50–80% zoom and no discrete stair-steps) and is intentionally unclamped
/// so wide zoomed-in kernels can downsample proportionally instead of shrinking past
/// 128 px.
fn gaussian_box_radii_f32(support_radius_px: f32, passes: usize) -> ([f32; 15], usize) {
    let passes = passes.clamp(1, 15);
    let mut radii = [0.0_f32; 15];
    if !support_radius_px.is_finite() || support_radius_px <= 1.0e-4 {
        return (radii, passes);
    }
    let sigma = support_radius_px / 3.5;
    let variance_per_pass = (sigma * sigma) / (passes as f32);
    let radius = discrete_box_radius_for_variance(variance_per_pass);
    for slot in radii.iter_mut().take(passes) {
        *slot = radius;
    }
    (radii, passes)
}

#[cfg(not(target_arch = "wasm32"))]
impl GlResources {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let program = create_program(gl)?;
        let vao = gl
            .create_vertex_array()
            .map_err(|error| error.to_string())?;
        let backdrop_texture = gl.create_texture().map_err(|error| error.to_string())?;
        let backdrop_fbo = gl.create_framebuffer().map_err(|error| error.to_string())?;
        let source_uniform = gl.get_uniform_location(program, "u_source");
        let backdrop_uniform = gl.get_uniform_location(program, "u_backdrop");
        let backdrop_uv_min_uniform = gl.get_uniform_location(program, "u_backdrop_uv_min");
        let backdrop_uv_max_uniform = gl.get_uniform_location(program, "u_backdrop_uv_max");
        let mode_uniform = gl.get_uniform_location(program, "u_mode");
        let passthrough_uniform = gl.get_uniform_location(program, "u_passthrough");
        let source_mask_uniform = gl.get_uniform_location(program, "u_source_mask");
        let source_mask_enabled_uniform = gl.get_uniform_location(program, "u_source_mask_enabled");
        let source_srgb_uniform = gl.get_uniform_location(program, "u_source_srgb");
        let source_opacity_uniform = gl.get_uniform_location(program, "u_opacity");
        let source_uv_min_uniform = gl.get_uniform_location(program, "u_source_uv_min");
        let source_uv_max_uniform = gl.get_uniform_location(program, "u_source_uv_max");
        let source_srgb = gl
            .supported_extensions()
            .iter()
            .any(|extension| extension.contains("sRGB"));
        let group_program = create_group_program(gl)?;
        let group_vao = gl
            .create_vertex_array()
            .map_err(|error| error.to_string())?;
        let group_vbo = gl.create_buffer().map_err(|error| error.to_string())?;
        let group_ebo = gl.create_buffer().map_err(|error| error.to_string())?;
        let group_texture = gl.create_texture().map_err(|error| error.to_string())?;
        let group_fbo = gl.create_framebuffer().map_err(|error| error.to_string())?;
        let group_msaa_fbo = gl.create_framebuffer().map_err(|error| error.to_string())?;
        let group_msaa_color = gl
            .create_renderbuffer()
            .map_err(|error| error.to_string())?;
        let group_ppp_uniform = gl.get_uniform_location(group_program, "u_pixels_per_point");
        let group_origin_uniform = gl.get_uniform_location(group_program, "u_region_origin_px");
        let group_size_uniform = gl.get_uniform_location(group_program, "u_region_size_px");
        let group_textured_program = create_group_textured_program(gl)?;
        let group_textured_ppp_uniform =
            gl.get_uniform_location(group_textured_program, "u_pixels_per_point");
        let group_textured_origin_uniform =
            gl.get_uniform_location(group_textured_program, "u_region_origin_px");
        let group_textured_size_uniform =
            gl.get_uniform_location(group_textured_program, "u_region_size_px");
        let group_textured_texture_uniform =
            gl.get_uniform_location(group_textured_program, "u_texture");
        let group_textured_srgb_uniform =
            gl.get_uniform_location(group_textured_program, "u_srgb_texture");
        let group_textured_color_scale_uniform =
            gl.get_uniform_location(group_textured_program, "u_color_scale");
        let group_textured_color_offset_uniform =
            gl.get_uniform_location(group_textured_program, "u_color_offset");
        let cached_solid_program = create_cached_solid_program(gl)?;
        let cached_solid_vao = gl
            .create_vertex_array()
            .map_err(|error| error.to_string())?;
        let cached_solid_screen_size_uniform =
            gl.get_uniform_location(cached_solid_program, "u_screen_size");
        let cached_solid_source_origin_uniform =
            gl.get_uniform_location(cached_solid_program, "u_source_origin");
        let cached_solid_target_origin_uniform =
            gl.get_uniform_location(cached_solid_program, "u_target_origin");
        let cached_solid_linear_uniform = gl.get_uniform_location(cached_solid_program, "u_linear");
        let cached_solid_fixed_screen_offset_uniform =
            gl.get_uniform_location(cached_solid_program, "u_fixed_screen_offset");
        let cached_solid_offscreen_uniform =
            gl.get_uniform_location(cached_solid_program, "u_offscreen");
        let cached_solid_screen_uv_tile_uniform =
            gl.get_uniform_location(cached_solid_program, "u_screen_uv_tile");
        let cached_solid_texture_uniform =
            gl.get_uniform_location(cached_solid_program, "u_texture");
        let cached_solid_srgb_texture_uniform =
            gl.get_uniform_location(cached_solid_program, "u_srgb_texture");
        let cached_solid_color_scale_uniform =
            gl.get_uniform_location(cached_solid_program, "u_color_scale");
        let cached_solid_color_offset_uniform =
            gl.get_uniform_location(cached_solid_program, "u_color_offset");

        let gradient_program = create_gradient_program(gl)?;
        let gradient_vao = gl
            .create_vertex_array()
            .map_err(|error| error.to_string())?;
        let gradient_stop_texture = gl.create_texture().map_err(|error| error.to_string())?;
        gl.bind_texture(glow::TEXTURE_2D, Some(gradient_stop_texture));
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
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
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
        let gradient_screen_size_uniform =
            gl.get_uniform_location(gradient_program, "u_screen_size");
        let gradient_source_origin_uniform =
            gl.get_uniform_location(gradient_program, "u_source_origin");
        let gradient_target_origin_uniform =
            gl.get_uniform_location(gradient_program, "u_target_origin");
        let gradient_linear_uniform = gl.get_uniform_location(gradient_program, "u_linear");
        let gradient_inverse_linear_uniform =
            gl.get_uniform_location(gradient_program, "u_gradient_inverse_linear");
        let gradient_inverse_translation_uniform =
            gl.get_uniform_location(gradient_program, "u_gradient_inverse_translation");
        let gradient_kind_uniform = gl.get_uniform_location(gradient_program, "u_gradient_kind");
        let gradient_stop_count_uniform = gl.get_uniform_location(gradient_program, "u_stop_count");
        let gradient_stops_uniform = gl.get_uniform_location(gradient_program, "u_stops");
        let gradient_uniform_flag_uniform = gl.get_uniform_location(gradient_program, "u_uniform");
        let gradient_uniform_color_uniform =
            gl.get_uniform_location(gradient_program, "u_uniform_color");
        let gradient_tint_uniform = gl.get_uniform_location(gradient_program, "u_tint");
        let gradient_additive_uniform = gl.get_uniform_location(gradient_program, "u_additive");
        let gradient_color_scale_uniform =
            gl.get_uniform_location(gradient_program, "u_color_scale");
        let gradient_color_offset_uniform =
            gl.get_uniform_location(gradient_program, "u_color_offset");
        let gradient_screen_offset_uniform =
            gl.get_uniform_location(gradient_program, "u_screen_offset");
        let gradient_offscreen_uniform = gl.get_uniform_location(gradient_program, "u_offscreen");
        let mask_apply_program = create_mask_apply_program(gl)?;
        let mask_apply_source_uniform = gl.get_uniform_location(mask_apply_program, "u_source");
        let mask_apply_mask_uniform = gl.get_uniform_location(mask_apply_program, "u_mask");
        let filter_program = create_filter_program(gl)?;
        let filter_source_uniform = gl.get_uniform_location(filter_program, "u_source");
        let filter_uv_max_uniform = gl.get_uniform_location(filter_program, "u_uv_max");
        let filter_texel_uniform = gl.get_uniform_location(filter_program, "u_texel");
        let filter_direction_uniform = gl.get_uniform_location(filter_program, "u_direction");
        let filter_radius_uniform = gl.get_uniform_location(filter_program, "u_radius");
        let combine_program = create_filter_combine_program(gl)?;
        let combine_body_uniform = gl.get_uniform_location(combine_program, "u_body");
        let combine_glow_uniform = gl.get_uniform_location(combine_program, "u_glow");
        let combine_body_uv_max_uniform = gl.get_uniform_location(combine_program, "u_body_uv_max");
        let combine_glow_uv_max_uniform = gl.get_uniform_location(combine_program, "u_glow_uv_max");
        let combine_glow_color_uniform = gl.get_uniform_location(combine_program, "u_glow_color");
        let combine_glow_strength_uniform =
            gl.get_uniform_location(combine_program, "u_glow_strength");
        let filter_textures = [
            gl.create_texture().map_err(|error| error.to_string())?,
            gl.create_texture().map_err(|error| error.to_string())?,
            gl.create_texture().map_err(|error| error.to_string())?,
        ];
        let filter_fbos = [
            gl.create_framebuffer().map_err(|error| error.to_string())?,
            gl.create_framebuffer().map_err(|error| error.to_string())?,
            gl.create_framebuffer().map_err(|error| error.to_string())?,
        ];
        let gpu_filter_timer = GpuFilterTimer::new(gl);
        Ok(Self {
            program,
            vao,
            backdrop_texture,
            backdrop_fbo,
            backdrop_size: (0, 0),
            source_uniform,
            backdrop_uniform,
            backdrop_uv_min_uniform,
            backdrop_uv_max_uniform,
            mode_uniform,
            passthrough_uniform,
            source_mask_uniform,
            source_mask_enabled_uniform,
            source_srgb_uniform,
            source_opacity_uniform,
            source_uv_min_uniform,
            source_uv_max_uniform,
            source_srgb,
            group_program,
            group_vao,
            group_vbo,
            group_ebo,
            group_vertex_data: Vec::new(),
            group_texture,
            group_fbo,
            group_msaa_fbo,
            group_msaa_color,
            group_size: (0, 0),
            group_ppp_uniform,
            group_origin_uniform,
            group_size_uniform,
            group_textured_program,
            group_textured_ppp_uniform,
            group_textured_origin_uniform,
            group_textured_size_uniform,
            group_textured_texture_uniform,
            group_textured_srgb_uniform,
            group_textured_color_scale_uniform,
            group_textured_color_offset_uniform,
            cached_solid_program,
            cached_solid_vao,
            cached_solid_screen_size_uniform,
            cached_solid_source_origin_uniform,
            cached_solid_target_origin_uniform,
            cached_solid_linear_uniform,
            cached_solid_fixed_screen_offset_uniform,
            cached_solid_offscreen_uniform,
            cached_solid_screen_uv_tile_uniform,
            cached_solid_texture_uniform,
            cached_solid_srgb_texture_uniform,
            cached_solid_color_scale_uniform,
            cached_solid_color_offset_uniform,
            cached_solid_buffers: HashMap::new(),
            cached_solid_bytes: 0,
            cached_solid_clock: 0,
            gradient_program,
            gradient_vao,
            gradient_stop_texture,
            gradient_screen_size_uniform,
            gradient_source_origin_uniform,
            gradient_target_origin_uniform,
            gradient_linear_uniform,
            gradient_inverse_linear_uniform,
            gradient_inverse_translation_uniform,
            gradient_kind_uniform,
            gradient_stop_count_uniform,
            gradient_stops_uniform,
            gradient_uniform_flag_uniform,
            gradient_uniform_color_uniform,
            gradient_tint_uniform,
            gradient_additive_uniform,
            gradient_color_scale_uniform,
            gradient_color_offset_uniform,
            gradient_screen_offset_uniform,
            gradient_offscreen_uniform,
            gradient_buffers: HashMap::new(),
            gradient_stop_data: vec![0.0; 256 * 2 * 4],
            gradient_stops_uploaded: Vec::new(),
            target_framebuffer: None,
            mask_apply_program,
            mask_apply_source_uniform,
            mask_apply_mask_uniform,
            filter_program,
            filter_source_uniform,
            filter_uv_max_uniform,
            filter_texel_uniform,
            filter_direction_uniform,
            filter_radius_uniform,
            combine_program,
            combine_body_uniform,
            combine_glow_uniform,
            combine_body_uv_max_uniform,
            combine_glow_uv_max_uniform,
            combine_glow_color_uniform,
            combine_glow_strength_uniform,
            filter_textures,
            filter_fbos,
            filter_size: (0, 0),
            gpu_filter_timer,
            filtered_group_cache: HashMap::new(),
            filtered_group_cache_bytes: 0,
            filtered_group_cache_clock: 0,
            filtered_group_pending: HashMap::new(),
            filtered_group_pending_words: 0,
        })
    }

    unsafe fn ensure_group_targets(&mut self, gl: &glow::Context, width: i32, height: i32) {
        let capacity = grown_target_capacity(self.group_size, (width, height));
        if self.group_size == capacity {
            return;
        }
        let (capacity_width, capacity_height) = capacity;
        gl.bind_texture(glow::TEXTURE_2D, Some(self.group_texture));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            capacity_width,
            capacity_height,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.group_fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(self.group_texture),
            0,
        );

        gl.bind_renderbuffer(glow::RENDERBUFFER, Some(self.group_msaa_color));
        gl.renderbuffer_storage_multisample(
            glow::RENDERBUFFER,
            4,
            glow::RGBA8,
            capacity_width,
            capacity_height,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.group_msaa_fbo));
        gl.framebuffer_renderbuffer(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::RENDERBUFFER,
            Some(self.group_msaa_color),
        );
        self.group_size = capacity;
    }

    unsafe fn ensure_filter_targets(&mut self, gl: &glow::Context, width: i32, height: i32) {
        let capacity = grown_target_capacity(self.filter_size, (width, height));
        if self.filter_size == capacity {
            return;
        }
        for (texture, fbo) in self.filter_textures.iter().zip(self.filter_fbos.iter()) {
            gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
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
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(*fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(*texture),
                0,
            );
        }
        self.filter_size = capacity;
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_cached_mesh(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
        texture: glow::Texture,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
        source_origin: Pos2,
        target_origin: Pos2,
        linear: [f32; 4],
        screen_uv_tile: f32,
        fixed_screen_offset: bool,
        offscreen: bool,
        color_transform: ColorTransform,
    ) {
        let key = Arc::as_ptr(mesh) as usize;
        self.cached_solid_clock = self.cached_solid_clock.wrapping_add(1);
        let clock = self.cached_solid_clock;
        let reusable = self
            .cached_solid_buffers
            .get(&key)
            .and_then(|cached| cached.source.upgrade())
            .is_some_and(|cached| Arc::ptr_eq(&cached, mesh));
        if !reusable {
            if let Some(stale) = self.cached_solid_buffers.remove(&key) {
                self.cached_solid_bytes = self.cached_solid_bytes.saturating_sub(stale.bytes);
                gl.delete_buffer(stale.vbo);
                gl.delete_buffer(stale.ebo);
            }
            // Meshes nobody holds any more (an old pose, zoom or selection)
            // give their buffers back at once.
            let dead: Vec<usize> = self
                .cached_solid_buffers
                .iter()
                .filter_map(|(key, cached)| cached.source.upgrade().is_none().then_some(*key))
                .collect();
            for dead_key in dead {
                if let Some(stale) = self.cached_solid_buffers.remove(&dead_key) {
                    self.cached_solid_bytes = self.cached_solid_bytes.saturating_sub(stale.bytes);
                    gl.delete_buffer(stale.vbo);
                    gl.delete_buffer(stale.ebo);
                }
            }
            // Live ones are kept up to a memory budget, least recently drawn
            // first out. A count cap (it was 4) is far below what one frame
            // draws, so every frame emptied the cache and uploaded the scene
            // and the selection again.
            let incoming = mesh.vertices.len() * 8 * std::mem::size_of::<f32>()
                + mesh.indices.len() * std::mem::size_of::<u32>();
            while self.cached_solid_bytes + incoming > CACHED_SOLID_BUDGET_BYTES {
                let Some(oldest) = self
                    .cached_solid_buffers
                    .iter()
                    .min_by_key(|(_, cached)| cached.last_used)
                    .map(|(key, _)| *key)
                else {
                    break;
                };
                if let Some(stale) = self.cached_solid_buffers.remove(&oldest) {
                    self.cached_solid_bytes = self.cached_solid_bytes.saturating_sub(stale.bytes);
                    gl.delete_buffer(stale.vbo);
                    gl.delete_buffer(stale.ebo);
                }
            }

            let vbo = gl.create_buffer().expect("create cached solid mesh VBO");
            let ebo = gl.create_buffer().expect("create cached solid mesh EBO");
            let mut packed = Vec::with_capacity(mesh.vertices.len() * 8);
            for vertex in &mesh.vertices {
                let [r, g, b, a] = vertex.color.to_array();
                packed.extend_from_slice(&[
                    vertex.pos.x,
                    vertex.pos.y,
                    vertex.uv.x,
                    vertex.uv.y,
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    f32::from(a) / 255.0,
                ]);
            }
            let vertex_bytes = std::slice::from_raw_parts(
                packed.as_ptr().cast::<u8>(),
                packed.len() * std::mem::size_of::<f32>(),
            );
            let index_bytes = std::slice::from_raw_parts(
                mesh.indices.as_ptr().cast::<u8>(),
                mesh.indices.len() * std::mem::size_of::<u32>(),
            );
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertex_bytes, glow::STATIC_DRAW);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, index_bytes, glow::STATIC_DRAW);
            self.cached_solid_buffers.insert(
                key,
                CachedSolidMeshBuffers {
                    source: Arc::downgrade(mesh),
                    vbo,
                    ebo,
                    index_count: mesh.indices.len() as i32,
                    bytes: vertex_bytes.len() + index_bytes.len(),
                    last_used: clock,
                },
            );
            self.cached_solid_bytes += vertex_bytes.len() + index_bytes.len();
        }

        let cached = self
            .cached_solid_buffers
            .get_mut(&key)
            .expect("cached mesh inserted above");
        cached.last_used = clock;
        let vbo = cached.vbo;
        let ebo = cached.ebo;
        let index_count = cached.index_count;

        gl.viewport(0, 0, screen_size_px[0] as i32, screen_size_px[1] as i32);
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        gl.enable(glow::BLEND);
        gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
        // Match egui_glow exactly: egui vertices/textures are premultiplied.
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE_MINUS_DST_ALPHA,
            glow::ONE,
        );
        gl.use_program(Some(self.cached_solid_program));
        gl.bind_vertex_array(Some(self.cached_solid_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.enable_vertex_attrib_array(0);
        gl.enable_vertex_attrib_array(1);
        gl.enable_vertex_attrib_array(2);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 32, 0);
        gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 32, 8);
        gl.vertex_attrib_pointer_f32(2, 4, glow::FLOAT, false, 32, 16);
        let screen_size_points = [
            screen_size_px[0] as f32 / pixels_per_point,
            screen_size_px[1] as f32 / pixels_per_point,
        ];
        gl.uniform_2_f32(
            self.cached_solid_screen_size_uniform.as_ref(),
            screen_size_points[0],
            screen_size_points[1],
        );
        gl.uniform_2_f32(
            self.cached_solid_source_origin_uniform.as_ref(),
            source_origin.x,
            source_origin.y,
        );
        gl.uniform_2_f32(
            self.cached_solid_target_origin_uniform.as_ref(),
            target_origin.x,
            target_origin.y,
        );
        gl.uniform_4_f32(
            self.cached_solid_linear_uniform.as_ref(),
            linear[0],
            linear[1],
            linear[2],
            linear[3],
        );
        gl.uniform_1_i32(
            self.cached_solid_fixed_screen_offset_uniform.as_ref(),
            i32::from(fixed_screen_offset),
        );
        gl.uniform_1_i32(
            self.cached_solid_offscreen_uniform.as_ref(),
            i32::from(offscreen),
        );
        gl.uniform_1_f32(
            self.cached_solid_screen_uv_tile_uniform.as_ref(),
            screen_uv_tile,
        );
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.uniform_1_i32(self.cached_solid_texture_uniform.as_ref(), 0);
        gl.uniform_1_i32(
            self.cached_solid_srgb_texture_uniform.as_ref(),
            i32::from(self.source_srgb),
        );
        gl.uniform_3_f32(
            self.cached_solid_color_scale_uniform.as_ref(),
            color_transform.scale[0],
            color_transform.scale[1],
            color_transform.scale[2],
        );
        gl.uniform_3_f32(
            self.cached_solid_color_offset_uniform.as_ref(),
            color_transform.offset[0],
            color_transform.offset[1],
            color_transform.offset[2],
        );
        gl.draw_elements(glow::TRIANGLES, index_count, glow::UNSIGNED_INT, 0);
    }

    #[allow(clippy::too_many_arguments)]
    /// GPU buffers for a gradient mesh: uploaded once, kept while the mesh
    /// lives. A whole stage of gradient shapes stays resident; this used to
    /// hold 64 and empty itself when full, so a stage with a thousand
    /// gradients re-created and re-uploaded nearly every mesh each frame.
    unsafe fn gradient_mesh_buffers(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
    ) -> (glow::Buffer, glow::Buffer, i32) {
        let key = Arc::as_ptr(mesh) as usize;
        if let Some(cached) = self.gradient_buffers.get(&key) {
            if cached
                .source
                .upgrade()
                .is_some_and(|source| Arc::ptr_eq(&source, mesh))
            {
                return (cached.vbo, cached.ebo, cached.index_count);
            }
        }
        if let Some(stale) = self.gradient_buffers.remove(&key) {
            gl.delete_buffer(stale.vbo);
            gl.delete_buffer(stale.ebo);
        }
        if self.gradient_buffers.len() >= GRADIENT_BUFFER_CAPACITY {
            // Meshes that are gone first; everything only if all are alive.
            let mut gone: Vec<usize> = self
                .gradient_buffers
                .iter()
                .filter(|(_, cached)| cached.source.strong_count() == 0)
                .map(|(key, _)| *key)
                .collect();
            if gone.is_empty() {
                gone = self.gradient_buffers.keys().copied().collect();
            }
            for key in gone {
                if let Some(stale) = self.gradient_buffers.remove(&key) {
                    gl.delete_buffer(stale.vbo);
                    gl.delete_buffer(stale.ebo);
                }
            }
        }
        let vbo = gl.create_buffer().expect("create gradient mesh VBO");
        let ebo = gl.create_buffer().expect("create gradient mesh EBO");
        let mut positions = Vec::with_capacity(mesh.vertices.len() * 2);
        for vertex in &mesh.vertices {
            positions.extend_from_slice(&[vertex.pos.x, vertex.pos.y]);
        }
        let vertex_bytes = std::slice::from_raw_parts(
            positions.as_ptr().cast::<u8>(),
            positions.len() * std::mem::size_of::<f32>(),
        );
        let index_bytes = std::slice::from_raw_parts(
            mesh.indices.as_ptr().cast::<u8>(),
            mesh.indices.len() * std::mem::size_of::<u32>(),
        );
        // The element binding belongs to whichever vertex array is bound;
        // upload through the gradient one, which every draw rebinds anyway.
        gl.bind_vertex_array(Some(self.gradient_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertex_bytes, glow::STATIC_DRAW);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, index_bytes, glow::STATIC_DRAW);
        let index_count = mesh.indices.len() as i32;
        self.gradient_buffers.insert(
            key,
            CachedSolidMeshBuffers {
                source: Arc::downgrade(mesh),
                vbo,
                ebo,
                index_count,
                bytes: vertex_bytes.len() + index_bytes.len(),
                last_used: 0,
            },
        );
        (vbo, ebo, index_count)
    }

    /// Give the gradient program, already in use, the colours for `stops`.
    /// One colour throughout (every solid fill and stroke) is a uniform;
    /// real gradients go in the stop texture on unit 0, sent only when it
    /// does not already hold them, and only the stops in use.
    unsafe fn bind_gradient_stops(&mut self, gl: &glow::Context, stops: &[GradientStop]) {
        let stops = &stops[..stops.len().min(256)];
        let Some(first) = stops.first() else {
            gl.uniform_1_i32(self.gradient_stop_count_uniform.as_ref(), 0);
            gl.uniform_1_i32(self.gradient_uniform_flag_uniform.as_ref(), 0);
            return;
        };
        gl.uniform_1_i32(
            self.gradient_stop_count_uniform.as_ref(),
            stops.len() as i32,
        );
        if stops.iter().all(|stop| stop.color == first.color) {
            gl.uniform_1_i32(self.gradient_uniform_flag_uniform.as_ref(), 1);
            gl.uniform_4_f32(
                self.gradient_uniform_color_uniform.as_ref(),
                f32::from(first.color.r) / 255.0,
                f32::from(first.color.g) / 255.0,
                f32::from(first.color.b) / 255.0,
                f32::from(first.color.a) / 255.0,
            );
            return;
        }
        gl.uniform_1_i32(self.gradient_uniform_flag_uniform.as_ref(), 0);
        gl.uniform_1_i32(self.gradient_stops_uniform.as_ref(), 0);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.gradient_stop_texture));
        if self.gradient_stops_uploaded.as_slice() == stops {
            return;
        }
        let count = stops.len();
        let data = &mut self.gradient_stop_data;
        data.clear();
        for stop in stops {
            data.extend_from_slice(&[stop.position.clamp(0.0, 1.0), 0.0, 0.0, 0.0]);
        }
        for stop in stops {
            data.extend_from_slice(&[
                f32::from(stop.color.r) / 255.0,
                f32::from(stop.color.g) / 255.0,
                f32::from(stop.color.b) / 255.0,
                f32::from(stop.color.a) / 255.0,
            ]);
        }
        // Row 0 holds positions and row 1 colours, `count` texels each.
        let bytes = std::slice::from_raw_parts(
            data.as_ptr().cast::<u8>(),
            data.len() * std::mem::size_of::<f32>(),
        );
        gl.tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            count as i32,
            2,
            glow::RGBA,
            glow::FLOAT,
            glow::PixelUnpackData::Slice(bytes),
        );
        self.gradient_stops_uploaded.clear();
        self.gradient_stops_uploaded.extend_from_slice(stops);
    }

    unsafe fn paint_gradient(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
        paint: &GradientMeshPaint,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
    ) {
        self.begin_screen_gradients(gl, region, pixels_per_point, screen_size_px);
        self.draw_gradient(gl, mesh, paint);
    }

    /// State for gradient meshes drawn straight to the screen: set once per
    /// callback however many meshes follow.
    unsafe fn begin_screen_gradients(
        &mut self,
        gl: &glow::Context,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
    ) {
        gl.viewport(0, 0, screen_size_px[0] as i32, screen_size_px[1] as i32);
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        gl.enable(glow::BLEND);
        gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE_MINUS_DST_ALPHA,
            glow::ONE,
        );
        gl.use_program(Some(self.gradient_program));
        gl.bind_vertex_array(Some(self.gradient_vao));
        gl.uniform_2_f32(
            self.gradient_screen_size_uniform.as_ref(),
            screen_size_px[0] as f32 / pixels_per_point,
            screen_size_px[1] as f32 / pixels_per_point,
        );
        gl.uniform_2_f32(self.gradient_screen_offset_uniform.as_ref(), 0.0, 0.0);
        gl.uniform_1_i32(self.gradient_offscreen_uniform.as_ref(), 0);
    }

    /// One mesh through the gradient program, switching blend mode for additive
    /// paints and restoring standard premultiplied-alpha blending afterwards.
    unsafe fn draw_gradient(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
        paint: &GradientMeshPaint,
    ) {
        if paint.additive {
            gl.blend_func_separate(glow::ONE, glow::ONE, glow::ONE_MINUS_DST_ALPHA, glow::ONE);
        }
        self.draw_gradient_raw(gl, mesh, paint);
        if paint.additive {
            gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE_MINUS_DST_ALPHA,
                glow::ONE,
            );
        }
    }

    /// One mesh through the gradient program, which must be in use with its
    /// target uniforms and blend state already set. The mesh stays on the GPU
    /// between frames; only its transform and colours are sent.
    unsafe fn draw_gradient_raw(
        &mut self,
        gl: &glow::Context,
        mesh: &Arc<Mesh>,
        paint: &GradientMeshPaint,
    ) {
        if mesh.indices.is_empty() || mesh.vertices.is_empty() || paint.stops.is_empty() {
            return;
        }
        let (vbo, ebo, index_count) = self.gradient_mesh_buffers(gl, mesh);
        self.bind_gradient_stops(gl, &paint.stops);
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        gl.uniform_2_f32(
            self.gradient_source_origin_uniform.as_ref(),
            paint.transform.source_origin.x,
            paint.transform.source_origin.y,
        );
        gl.uniform_2_f32(
            self.gradient_target_origin_uniform.as_ref(),
            paint.transform.target_origin.x,
            paint.transform.target_origin.y,
        );
        gl.uniform_4_f32(
            self.gradient_linear_uniform.as_ref(),
            paint.transform.linear[0],
            paint.transform.linear[1],
            paint.transform.linear[2],
            paint.transform.linear[3],
        );
        let inv = paint.gradient_inverse;
        gl.uniform_4_f32(
            self.gradient_inverse_linear_uniform.as_ref(),
            inv[0],
            inv[1],
            inv[2],
            inv[3],
        );
        gl.uniform_2_f32(
            self.gradient_inverse_translation_uniform.as_ref(),
            inv[4],
            inv[5],
        );
        gl.uniform_1_i32(
            self.gradient_kind_uniform.as_ref(),
            match paint.kind {
                GradientKind::Linear => 0,
                GradientKind::Radial => 1,
            },
        );
        gl.uniform_1_i32(
            self.gradient_additive_uniform.as_ref(),
            i32::from(paint.additive),
        );
        let [tr, tg, tb, ta] = paint.tint.to_srgba_unmultiplied();
        gl.uniform_4_f32(
            self.gradient_tint_uniform.as_ref(),
            f32::from(tr) / 255.0,
            f32::from(tg) / 255.0,
            f32::from(tb) / 255.0,
            f32::from(ta) / 255.0,
        );
        gl.uniform_3_f32(
            self.gradient_color_scale_uniform.as_ref(),
            paint.color_transform.scale[0],
            paint.color_transform.scale[1],
            paint.color_transform.scale[2],
        );
        gl.uniform_3_f32(
            self.gradient_color_offset_uniform.as_ref(),
            paint.color_transform.offset[0],
            paint.color_transform.offset[1],
            paint.color_transform.offset[2],
        );
        gl.draw_elements(glow::TRIANGLES, index_count, glow::UNSIGNED_INT, 0);
    }

    /// Clear the 1-texel border immediately outside `(w, h)` inside a larger
    /// reusable framebuffer so linear downsampling / upsampling never bleeds
    /// stale pixels from an earlier, larger frame.
    pub(crate) unsafe fn clear_region_border(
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

    /// One blur pass. `source_size` is the size `source` was allocated at.
    /// The group and filter targets grow separately (a masked layer grows
    /// the filter ones to the whole screen), and reading one by the size of
    /// the other samples a shrunken corner of the drawing.
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_filter_pass(
        &mut self,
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
        gl.uniform_1_i32(self.filter_source_uniform.as_ref(), 0);
        let window = SampleWindow::of(region, source_size);
        gl.uniform_2_f32(
            self.filter_uv_max_uniform.as_ref(),
            window.uv_max[0],
            window.uv_max[1],
        );
        gl.uniform_2_f32(
            self.filter_texel_uniform.as_ref(),
            window.texel[0],
            window.texel[1],
        );
        gl.uniform_2_f32(
            self.filter_direction_uniform.as_ref(),
            direction[0],
            direction[1],
        );
        gl.uniform_1_f32(
            self.filter_radius_uniform.as_ref(),
            radius.clamp(0.0, 128.0),
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn blur_group_texture(
        &mut self,
        gl: &glow::Context,
        source_fbo: glow::Framebuffer,
        source: glow::Texture,
        source_size: (i32, i32),
        radius_points: [f32; 2],
        quality: u8,
        region: CallbackRegion,
        pixels_per_point: f32,
    ) -> (glow::Texture, CallbackRegion) {
        let passes = usize::from(quality.clamp(1, 15));
        let radius_px_x = radius_points[0].max(0.0) * pixels_per_point;
        let radius_px_y = radius_points[1].max(0.0) * pixels_per_point;
        let (mut radii_x, _) = gaussian_box_radii_f32(radius_px_x, passes);
        let (mut radii_y, _) = gaussian_box_radii_f32(radius_px_y, passes);
        let max_radius_x = radii_x[..passes].iter().copied().fold(0.0_f32, f32::max);
        let max_radius_y = radii_y[..passes].iter().copied().fold(0.0_f32, f32::max);

        // Downsample wide screen-space kernels per axis so zoomed-in glows stay
        // O(1) fast and never hit the 128-tap hardware clamp. Bounce only between
        // slots 0 and 1 so slot 2 (which may hold glow_mask when blur + glow are
        // both active) is never clobbered, and finish in slot 1 so the first
        // horizontal pass into slot 0 never aliases its own input.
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
            let destination = self.filter_fbos[slot];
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
            input_texture = self.filter_textures[slot];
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
        let texture = self.box_blur_group_texture(
            gl,
            input_texture,
            input_size,
            blur_region,
            &radii_x[..passes],
            &radii_y[..passes],
        );
        if (w, h) != (width, height) {
            Self::clear_region_border(gl, self.filter_fbos[1], w, h, self.filter_size);
        }
        (texture, blur_region)
    }

    unsafe fn box_blur_group_texture(
        &mut self,
        gl: &glow::Context,
        source: glow::Texture,
        source_size: (i32, i32),
        region: CallbackRegion,
        radii_x: &[f32],
        radii_y: &[f32],
    ) -> glow::Texture {
        let mut current = source;
        let mut current_size = source_size;
        for (&x, &y) in radii_x.iter().zip(radii_y) {
            self.run_filter_pass(
                gl,
                current,
                current_size,
                self.filter_fbos[0],
                region,
                [1.0, 0.0],
                x,
            );
            current = self.filter_textures[0];
            current_size = self.filter_size;
            self.run_filter_pass(
                gl,
                current,
                current_size,
                self.filter_fbos[1],
                region,
                [0.0, 1.0],
                y,
            );
            current = self.filter_textures[1];
        }
        current
    }

    unsafe fn copy_filter_result_to_slot(
        &mut self,
        gl: &glow::Context,
        source_slot: usize,
        destination_slot: usize,
        region: CallbackRegion,
    ) {
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.filter_fbos[source_slot]));
        gl.bind_framebuffer(
            glow::DRAW_FRAMEBUFFER,
            Some(self.filter_fbos[destination_slot]),
        );
        gl.disable(glow::SCISSOR_TEST);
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

    /// `glow_mask` is always a filter target; `body` is one too or the
    /// group target, so each is sampled by its own size and region (which may
    /// be downsampled for wide blur/glow kernels).
    #[allow(clippy::too_many_arguments)]
    unsafe fn combine_body_and_glow(
        &mut self,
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
        gl.uniform_1_i32(self.combine_body_uniform.as_ref(), 0);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(glow_mask));
        gl.uniform_1_i32(self.combine_glow_uniform.as_ref(), 1);
        let body_window = SampleWindow::of(body_region, body_size);
        gl.uniform_2_f32(
            self.combine_body_uv_max_uniform.as_ref(),
            body_window.uv_max[0],
            body_window.uv_max[1],
        );
        let glow_window = SampleWindow::of(glow_region, self.filter_size);
        gl.uniform_2_f32(
            self.combine_glow_uv_max_uniform.as_ref(),
            glow_window.uv_max[0],
            glow_window.uv_max[1],
        );
        let [r, g, b, a] = fx.glow_color.to_array();
        gl.uniform_4_f32(
            self.combine_glow_color_uniform.as_ref(),
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            f32::from(a) / 255.0,
        );
        gl.uniform_1_f32(
            self.combine_glow_strength_uniform.as_ref(),
            fx.glow_strength.max(0.0),
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn store_filtered_group(
        &mut self,
        gl: &glow::Context,
        signature: Vec<u64>,
        source_framebuffer: glow::Framebuffer,
        region: CallbackRegion,
        read_framebuffer: Option<glow::Framebuffer>,
        draw_framebuffer: Option<glow::Framebuffer>,
    ) {
        if region.width <= 0 || region.height <= 0 {
            return;
        }
        let Some(bytes) = (region.width as usize)
            .checked_mul(region.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        if bytes > FILTERED_GROUP_CACHE_BUDGET_BYTES {
            return;
        }

        if let Some(previous) = self.filtered_group_cache.remove(&signature) {
            self.filtered_group_cache_bytes = self
                .filtered_group_cache_bytes
                .saturating_sub(previous.bytes);
            gl.delete_framebuffer(previous.framebuffer);
            gl.delete_texture(previous.texture);
        }

        while self.filtered_group_cache.len() >= FILTERED_GROUP_CACHE_MAX_ENTRIES
            || self.filtered_group_cache_bytes.saturating_add(bytes)
                > FILTERED_GROUP_CACHE_BUDGET_BYTES
        {
            let Some(oldest_signature) = self
                .filtered_group_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(signature, _)| signature.clone())
            else {
                break;
            };
            if let Some(oldest) = self.filtered_group_cache.remove(&oldest_signature) {
                self.filtered_group_cache_bytes =
                    self.filtered_group_cache_bytes.saturating_sub(oldest.bytes);
                gl.delete_framebuffer(oldest.framebuffer);
                gl.delete_texture(oldest.texture);
            }
        }

        let Ok(texture) = gl.create_texture() else {
            return;
        };
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            region.width,
            region.height,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );

        let Ok(framebuffer) = gl.create_framebuffer() else {
            gl.delete_texture(texture);
            return;
        };
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(framebuffer));
        gl.framebuffer_texture_2d(
            glow::DRAW_FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        if gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);
            gl.delete_framebuffer(framebuffer);
            gl.delete_texture(texture);
            return;
        }
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(source_framebuffer));
        gl.disable(glow::SCISSOR_TEST);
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
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);

        self.filtered_group_cache_clock = self.filtered_group_cache_clock.wrapping_add(1);
        self.filtered_group_cache_bytes = self.filtered_group_cache_bytes.saturating_add(bytes);
        self.filtered_group_cache.insert(
            signature,
            CachedFilteredGroup {
                texture,
                framebuffer,
                width: region.width,
                height: region.height,
                bytes,
                last_used: self.filtered_group_cache_clock,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_vector_group(
        &mut self,
        glow_painter: &egui_glow::Painter,
        gl: &glow::Context,
        primitives: &[VectorGroupPrimitive],
        mode: i32,
        fixed_opaque: bool,
        opacity: f32,
        fx: VectorGroupFx,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
        cache_active: bool,
    ) {
        self.gpu_filter_timer.poll_one(gl);
        let filtered = fx.has_blur() || fx.has_glow();
        let callback_cpu_started = filtered.then(std::time::Instant::now);
        let cache_signature = cache_active
            .then(|| {
                filtered_group_signature(
                    primitives,
                    mode,
                    fixed_opaque,
                    opacity,
                    fx,
                    region,
                    pixels_per_point,
                    screen_size_px,
                )
            })
            .flatten();

        let mut cache_store_signature = None;
        if let Some(signature) = cache_signature.as_ref() {
            self.filtered_group_cache_clock = self.filtered_group_cache_clock.wrapping_add(1);
            let cached = self.filtered_group_cache.get_mut(signature).map(|entry| {
                entry.last_used = self.filtered_group_cache_clock;
                (entry.texture, entry.width, entry.height)
            });
            if let Some((texture, width, height)) = cached {
                record_gpu_filter_cache_hit();
                let (primitive_count, vertex_count, index_count) =
                    vector_group_mesh_counts(primitives);
                let composite_started = std::time::Instant::now();
                let cached_region = CallbackRegion {
                    source_uv_min: [0.0, 0.0],
                    source_uv_max: [
                        region.width as f32 / width as f32,
                        region.height as f32 / height as f32,
                    ],
                    ..region
                };
                if fixed_opaque {
                    self.paint_opaque_fixed(gl, texture, mode, cached_region, false, opacity, None);
                } else {
                    self.paint(gl, texture, mode, cached_region, false, opacity, None);
                }
                if let Some(started) = callback_cpu_started {
                    let nanoseconds = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
                    let composite_ns = composite_started
                        .elapsed()
                        .as_nanos()
                        .min(u128::from(u64::MAX)) as u64;
                    record_gpu_filter_callback_cpu(
                        nanoseconds,
                        region,
                        fx,
                        primitive_count,
                        vertex_count,
                        index_count,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        composite_ns,
                    );
                }
                return;
            }
            record_gpu_filter_cache_miss();
            if let Some(words) = self.filtered_group_pending.remove(signature) {
                self.filtered_group_pending_words =
                    self.filtered_group_pending_words.saturating_sub(words);
                cache_store_signature = Some(signature.clone());
            } else {
                while self.filtered_group_pending.len() >= FILTERED_GROUP_CACHE_MAX_ENTRIES
                    || self
                        .filtered_group_pending_words
                        .saturating_add(signature.len())
                        > FILTERED_GROUP_CACHE_PENDING_BUDGET_WORDS
                {
                    let Some(oldest) = self.filtered_group_pending.keys().next().cloned() else {
                        break;
                    };
                    if let Some(words) = self.filtered_group_pending.remove(&oldest) {
                        self.filtered_group_pending_words =
                            self.filtered_group_pending_words.saturating_sub(words);
                    }
                }
                if signature.len() <= FILTERED_GROUP_CACHE_PENDING_BUDGET_WORDS {
                    self.filtered_group_pending_words = self
                        .filtered_group_pending_words
                        .saturating_add(signature.len());
                    self.filtered_group_pending
                        .insert(signature.clone(), signature.len());
                }
            }
        }

        let gpu_timer_query = self.gpu_filter_timer.begin_sample(gl, filtered);

        let read_framebuffer = self.target_framebuffer;
        let draw_framebuffer = self.target_framebuffer;

        let target_setup_started = std::time::Instant::now();
        self.ensure_group_targets(gl, region.width, region.height);
        if fx.has_blur() || fx.has_glow() {
            self.ensure_filter_targets(gl, self.group_size.0, self.group_size.1);
        }
        let target_setup_ns = target_setup_started
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;

        let mut primitive_count = 0_u64;
        let mut vertex_count = 0_u64;
        let mut index_count = 0_u64;
        let mut raster_upload_ns = 0_u64;
        let mut raster_draw_ns = 0_u64;
        let raster_started = std::time::Instant::now();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.group_msaa_fbo));
        gl.viewport(0, 0, region.width, region.height);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        let clear_started = std::time::Instant::now();
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        let raster_clear_ns = clear_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        gl.enable(glow::BLEND);
        gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
        );

        let screen_height = screen_size_px[1] as f32;
        let top_px = screen_height - (region.bottom + region.height) as f32;
        let group_size_points = [
            region.width as f32 / pixels_per_point,
            region.height as f32 / pixels_per_point,
        ];
        let group_offset_points = [
            region.left as f32 / pixels_per_point,
            top_px / pixels_per_point,
        ];

        for primitive in primitives {
            match primitive {
                VectorGroupPrimitive::Solid(mesh) => {
                    if mesh.indices.is_empty() || mesh.vertices.is_empty() {
                        continue;
                    }
                    primitive_count = primitive_count.saturating_add(1);
                    vertex_count = vertex_count.saturating_add(mesh.vertices.len() as u64);
                    index_count = index_count.saturating_add(mesh.indices.len() as u64);
                    gl.use_program(Some(self.group_program));
                    gl.bind_vertex_array(Some(self.group_vao));
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.group_vbo));
                    gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.group_ebo));
                    gl.enable_vertex_attrib_array(0);
                    gl.enable_vertex_attrib_array(1);
                    gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 24, 0);
                    gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, 24, 8);
                    gl.uniform_1_f32(self.group_ppp_uniform.as_ref(), pixels_per_point);
                    gl.uniform_2_f32(
                        self.group_origin_uniform.as_ref(),
                        region.left as f32,
                        top_px,
                    );
                    gl.uniform_2_f32(
                        self.group_size_uniform.as_ref(),
                        region.width as f32,
                        region.height as f32,
                    );
                    self.group_vertex_data.clear();
                    self.group_vertex_data
                        .reserve(mesh.vertices.len().saturating_mul(6));
                    for vertex in &mesh.vertices {
                        let [r, g, b, a] = vertex.color.to_array();
                        self.group_vertex_data.extend_from_slice(&[
                            vertex.pos.x,
                            vertex.pos.y,
                            f32::from(r) / 255.0,
                            f32::from(g) / 255.0,
                            f32::from(b) / 255.0,
                            f32::from(a) / 255.0,
                        ]);
                    }
                    let vertex_bytes = std::slice::from_raw_parts(
                        self.group_vertex_data.as_ptr().cast::<u8>(),
                        self.group_vertex_data.len() * std::mem::size_of::<f32>(),
                    );
                    let index_bytes = std::slice::from_raw_parts(
                        mesh.indices.as_ptr().cast::<u8>(),
                        mesh.indices.len() * std::mem::size_of::<u32>(),
                    );
                    let upload_started = std::time::Instant::now();
                    gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertex_bytes, glow::STREAM_DRAW);
                    gl.buffer_data_u8_slice(
                        glow::ELEMENT_ARRAY_BUFFER,
                        index_bytes,
                        glow::STREAM_DRAW,
                    );
                    raster_upload_ns = raster_upload_ns.saturating_add(
                        upload_started
                            .elapsed()
                            .as_nanos()
                            .min(u128::from(u64::MAX)) as u64,
                    );
                    let draw_started = std::time::Instant::now();
                    gl.draw_elements(
                        glow::TRIANGLES,
                        mesh.indices.len() as i32,
                        glow::UNSIGNED_INT,
                        0,
                    );
                    raster_draw_ns = raster_draw_ns.saturating_add(
                        draw_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
                    );
                }
                VectorGroupPrimitive::Textured {
                    mesh,
                    color_transform,
                } => {
                    if mesh.indices.is_empty() || mesh.vertices.is_empty() {
                        continue;
                    }
                    let Some(texture) = glow_painter.texture(mesh.texture_id) else {
                        continue;
                    };
                    primitive_count = primitive_count.saturating_add(1);
                    vertex_count = vertex_count.saturating_add(mesh.vertices.len() as u64);
                    index_count = index_count.saturating_add(mesh.indices.len() as u64);
                    gl.use_program(Some(self.group_textured_program));
                    gl.bind_vertex_array(Some(self.group_vao));
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.group_vbo));
                    gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.group_ebo));
                    gl.enable_vertex_attrib_array(0);
                    gl.enable_vertex_attrib_array(1);
                    gl.enable_vertex_attrib_array(2);
                    gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 32, 0);
                    gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 32, 8);
                    gl.vertex_attrib_pointer_f32(2, 4, glow::FLOAT, false, 32, 16);
                    gl.uniform_1_f32(self.group_textured_ppp_uniform.as_ref(), pixels_per_point);
                    gl.uniform_2_f32(
                        self.group_textured_origin_uniform.as_ref(),
                        region.left as f32,
                        top_px,
                    );
                    gl.uniform_2_f32(
                        self.group_textured_size_uniform.as_ref(),
                        region.width as f32,
                        region.height as f32,
                    );
                    self.group_vertex_data.clear();
                    self.group_vertex_data
                        .reserve(mesh.vertices.len().saturating_mul(8));
                    for vertex in &mesh.vertices {
                        let [r, g, b, a] = vertex.color.to_array();
                        self.group_vertex_data.extend_from_slice(&[
                            vertex.pos.x,
                            vertex.pos.y,
                            vertex.uv.x,
                            vertex.uv.y,
                            f32::from(r) / 255.0,
                            f32::from(g) / 255.0,
                            f32::from(b) / 255.0,
                            f32::from(a) / 255.0,
                        ]);
                    }
                    let vertex_bytes = std::slice::from_raw_parts(
                        self.group_vertex_data.as_ptr().cast::<u8>(),
                        self.group_vertex_data.len() * std::mem::size_of::<f32>(),
                    );
                    let index_bytes = std::slice::from_raw_parts(
                        mesh.indices.as_ptr().cast::<u8>(),
                        mesh.indices.len() * std::mem::size_of::<u32>(),
                    );
                    let upload_started = std::time::Instant::now();
                    gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertex_bytes, glow::STREAM_DRAW);
                    gl.buffer_data_u8_slice(
                        glow::ELEMENT_ARRAY_BUFFER,
                        index_bytes,
                        glow::STREAM_DRAW,
                    );
                    raster_upload_ns = raster_upload_ns.saturating_add(
                        upload_started
                            .elapsed()
                            .as_nanos()
                            .min(u128::from(u64::MAX)) as u64,
                    );
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    gl.uniform_1_i32(self.group_textured_texture_uniform.as_ref(), 0);
                    gl.uniform_1_i32(
                        self.group_textured_srgb_uniform.as_ref(),
                        i32::from(self.source_srgb),
                    );
                    gl.uniform_3_f32(
                        self.group_textured_color_scale_uniform.as_ref(),
                        color_transform.scale[0],
                        color_transform.scale[1],
                        color_transform.scale[2],
                    );
                    gl.uniform_3_f32(
                        self.group_textured_color_offset_uniform.as_ref(),
                        color_transform.offset[0],
                        color_transform.offset[1],
                        color_transform.offset[2],
                    );
                    let draw_started = std::time::Instant::now();
                    gl.draw_elements(
                        glow::TRIANGLES,
                        mesh.indices.len() as i32,
                        glow::UNSIGNED_INT,
                        0,
                    );
                    raster_draw_ns = raster_draw_ns.saturating_add(
                        draw_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
                    );
                }
                VectorGroupPrimitive::Gradient { mesh, paint } => {
                    if mesh.indices.is_empty() || mesh.vertices.is_empty() || paint.stops.is_empty()
                    {
                        continue;
                    }
                    primitive_count = primitive_count.saturating_add(1);
                    vertex_count = vertex_count.saturating_add(mesh.vertices.len() as u64);
                    index_count = index_count.saturating_add(mesh.indices.len() as u64);
                    gl.use_program(Some(self.gradient_program));
                    gl.bind_vertex_array(Some(self.gradient_vao));
                    gl.uniform_2_f32(
                        self.gradient_screen_size_uniform.as_ref(),
                        group_size_points[0],
                        group_size_points[1],
                    );
                    gl.uniform_2_f32(
                        self.gradient_screen_offset_uniform.as_ref(),
                        group_offset_points[0],
                        group_offset_points[1],
                    );
                    gl.uniform_1_i32(self.gradient_offscreen_uniform.as_ref(), 1);
                    let draw_started = std::time::Instant::now();
                    self.draw_gradient(gl, mesh, paint);
                    raster_draw_ns = raster_draw_ns.saturating_add(
                        draw_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
                    );
                }
            }
        }

        let resolve_started = std::time::Instant::now();
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.group_msaa_fbo));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.group_fbo));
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
        let raster_resolve_ns = resolve_started
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let raster_ns = raster_started
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;

        let mut source_texture = self.group_texture;
        let mut source_size = self.group_size;
        let mut source_framebuffer = self.group_fbo;
        let mut source_region = region;
        let has_glow = fx.has_glow();
        let has_blur = fx.has_blur();

        let filter_started = std::time::Instant::now();
        let mut glow_region = region;
        if has_glow {
            let (glow_result, blurred_region) = self.blur_group_texture(
                gl,
                self.group_fbo,
                self.group_texture,
                self.group_size,
                fx.glow_radius_points,
                fx.glow_quality,
                region,
                pixels_per_point,
            );
            debug_assert_eq!(glow_result, self.filter_textures[1]);
            glow_region = blurred_region;
            if has_blur {
                self.copy_filter_result_to_slot(gl, 1, 2, glow_region);
                if (glow_region.width, glow_region.height) != (region.width, region.height) {
                    Self::clear_region_border(
                        gl,
                        self.filter_fbos[2],
                        glow_region.width,
                        glow_region.height,
                        self.filter_size,
                    );
                }
            }
        }

        if has_blur {
            let (blurred_texture, blurred_region) = self.blur_group_texture(
                gl,
                self.group_fbo,
                self.group_texture,
                self.group_size,
                fx.blur_radius_points,
                fx.blur_quality,
                region,
                pixels_per_point,
            );
            source_texture = blurred_texture;
            source_size = self.filter_size;
            source_framebuffer = self.filter_fbos[1];
            source_region = blurred_region;
        }

        if has_glow {
            let glow_mask = if has_blur {
                self.filter_textures[2]
            } else {
                self.filter_textures[1]
            };
            if has_blur {
                self.combine_body_and_glow(
                    gl,
                    source_texture,
                    source_size,
                    source_region,
                    glow_mask,
                    glow_region,
                    self.group_fbo,
                    fx,
                    region,
                );
                source_texture = self.group_texture;
                source_size = self.group_size;
                source_framebuffer = self.group_fbo;
                source_region = region;
            } else {
                self.combine_body_and_glow(
                    gl,
                    self.group_texture,
                    self.group_size,
                    region,
                    glow_mask,
                    glow_region,
                    self.filter_fbos[0],
                    fx,
                    region,
                );
                source_texture = self.filter_textures[0];
                source_size = self.filter_size;
                source_framebuffer = self.filter_fbos[0];
                source_region = region;
            }
        }
        let filter_ns = filter_started
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;

        let composite_started = std::time::Instant::now();
        if let Some(signature) = cache_store_signature {
            if (source_region.width, source_region.height) == (region.width, region.height) {
                self.store_filtered_group(
                    gl,
                    signature,
                    source_framebuffer,
                    region,
                    read_framebuffer,
                    draw_framebuffer,
                );
            }
        }
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);

        let group_region = CallbackRegion {
            source_uv_min: [0.0, 0.0],
            source_uv_max: [
                source_region.width as f32 / source_size.0 as f32,
                source_region.height as f32 / source_size.1 as f32,
            ],
            ..region
        };
        if fixed_opaque {
            self.paint_opaque_fixed(gl, source_texture, mode, group_region, false, opacity, None);
        } else {
            self.paint(gl, source_texture, mode, group_region, false, opacity, None);
        }
        if let Some(index) = gpu_timer_query {
            self.gpu_filter_timer.end_sample(gl, index);
        }
        if let Some(started) = callback_cpu_started {
            let nanoseconds = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
            let composite_ns = composite_started
                .elapsed()
                .as_nanos()
                .min(u128::from(u64::MAX)) as u64;
            record_gpu_filter_callback_cpu(
                nanoseconds,
                region,
                fx,
                primitive_count,
                vertex_count,
                index_count,
                target_setup_ns,
                raster_ns,
                raster_clear_ns,
                raster_upload_ns,
                raster_draw_ns,
                raster_resolve_ns,
                filter_ns,
                composite_ns,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_primitives_into_filter_slot(
        &mut self,
        glow_painter: &egui_glow::Painter,
        gl: &glow::Context,
        primitives: &[VectorGroupPrimitive],
        slot: usize,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
    ) {
        let framebuffer = self.filter_fbos[slot];
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(region.left, region.bottom, region.width, region.height);
        gl.color_mask(true, true, true, true);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.disable(glow::SCISSOR_TEST);
        // The group's MSAA pass restores its configured destination before
        // compositing. Masks need that destination to be this scratch slot.
        let previous_target = self.target_framebuffer.replace(framebuffer);
        self.paint_vector_group(
            glow_painter,
            gl,
            primitives,
            blend_mode_tag(BlendMode::Normal),
            true,
            1.0,
            VectorGroupFx::default(),
            region,
            pixels_per_point,
            screen_size_px,
            false,
        );
        self.target_framebuffer = previous_target;
    }

    unsafe fn multiply_mask_textures(
        &self,
        gl: &glow::Context,
        source: glow::Texture,
        mask: glow::Texture,
        destination_slot: usize,
        region: CallbackRegion,
    ) {
        gl.bind_framebuffer(
            glow::DRAW_FRAMEBUFFER,
            Some(self.filter_fbos[destination_slot]),
        );
        gl.viewport(region.left, region.bottom, region.width, region.height);
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::BLEND);
        gl.use_program(Some(self.mask_apply_program));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source));
        gl.uniform_1_i32(self.mask_apply_source_uniform.as_ref(), 0);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(mask));
        gl.uniform_1_i32(self.mask_apply_mask_uniform.as_ref(), 1);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.disable(glow::SCISSOR_TEST);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_vector_masked_placements(
        &mut self,
        glow_painter: &egui_glow::Painter,
        gl: &glow::Context,
        masks: &[Vec<VectorGroupPrimitive>],
        placements: &[VectorMaskedPlacement],
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
    ) {
        let read_framebuffer = self.target_framebuffer;
        let draw_framebuffer = self.target_framebuffer;
        self.ensure_group_targets(gl, region.width, region.height);
        self.ensure_filter_targets(
            gl,
            screen_size_px[0].max(1) as i32,
            screen_size_px[1].max(1) as i32,
        );

        self.paint_primitives_into_filter_slot(
            glow_painter,
            gl,
            &masks[0],
            0,
            region,
            pixels_per_point,
            screen_size_px,
        );
        let mut combined_mask_slot = 0;
        for mask_primitives in masks.iter().skip(1) {
            self.paint_primitives_into_filter_slot(
                glow_painter,
                gl,
                mask_primitives,
                1,
                region,
                pixels_per_point,
                screen_size_px,
            );
            let destination_slot = if combined_mask_slot == 0 { 2 } else { 0 };
            self.multiply_mask_textures(
                gl,
                self.filter_textures[combined_mask_slot],
                self.filter_textures[1],
                destination_slot,
                region,
            );
            combined_mask_slot = destination_slot;
        }

        let output_slot = if combined_mask_slot == 0 { 2 } else { 0 };
        for placement in placements {
            if placement.primitives.is_empty() || placement.opacity <= 1.0e-6 {
                continue;
            }
            self.paint_primitives_into_filter_slot(
                glow_painter,
                gl,
                &placement.primitives,
                1,
                region,
                pixels_per_point,
                screen_size_px,
            );
            self.multiply_mask_textures(
                gl,
                self.filter_textures[1],
                self.filter_textures[combined_mask_slot],
                output_slot,
                region,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);
            let filtered_region = CallbackRegion {
                source_uv_min: [
                    region.left as f32 / self.filter_size.0 as f32,
                    (region.bottom + region.height) as f32 / self.filter_size.1 as f32,
                ],
                source_uv_max: [
                    (region.left + region.width) as f32 / self.filter_size.0 as f32,
                    region.bottom as f32 / self.filter_size.1 as f32,
                ],
                ..region
            };
            let mode = blend_mode_tag(placement.blend_mode);
            if placement.blend_mode == BlendMode::Normal
                || uses_opaque_fixed_path(placement.blend_mode, true)
            {
                self.paint_opaque_fixed(
                    gl,
                    self.filter_textures[output_slot],
                    mode,
                    filtered_region,
                    false,
                    placement.opacity,
                    None,
                );
            } else {
                self.paint(
                    gl,
                    self.filter_textures[output_slot],
                    mode,
                    filtered_region,
                    false,
                    placement.opacity,
                    None,
                );
            }
        }
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_solid_group(
        &mut self,
        gl: &glow::Context,
        meshes: &[Mesh],
        mode: i32,
        fixed_opaque: bool,
        opacity: f32,
        region: CallbackRegion,
        pixels_per_point: f32,
        screen_size_px: [u32; 2],
    ) {
        let read_framebuffer = self.target_framebuffer;
        let draw_framebuffer = self.target_framebuffer;

        self.ensure_group_targets(gl, region.width, region.height);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.group_msaa_fbo));
        gl.viewport(0, 0, region.width, region.height);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.enable(glow::BLEND);
        gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
        );
        gl.use_program(Some(self.group_program));
        gl.bind_vertex_array(Some(self.group_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.group_vbo));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.group_ebo));
        gl.enable_vertex_attrib_array(0);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 24, 0);
        gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, 24, 8);
        let screen_height = screen_size_px[1] as f32;
        let top_px = screen_height - (region.bottom + region.height) as f32;
        gl.uniform_1_f32(self.group_ppp_uniform.as_ref(), pixels_per_point);
        gl.uniform_2_f32(
            self.group_origin_uniform.as_ref(),
            region.left as f32,
            top_px,
        );
        gl.uniform_2_f32(
            self.group_size_uniform.as_ref(),
            region.width as f32,
            region.height as f32,
        );

        for mesh in meshes {
            if mesh.indices.is_empty() || mesh.vertices.is_empty() {
                continue;
            }
            self.group_vertex_data.clear();
            self.group_vertex_data
                .reserve(mesh.vertices.len().saturating_mul(6));
            for vertex in &mesh.vertices {
                let [r, g, b, a] = vertex.color.to_array();
                self.group_vertex_data.extend_from_slice(&[
                    vertex.pos.x,
                    vertex.pos.y,
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    f32::from(a) / 255.0,
                ]);
            }
            let vertex_bytes = std::slice::from_raw_parts(
                self.group_vertex_data.as_ptr().cast::<u8>(),
                self.group_vertex_data.len() * std::mem::size_of::<f32>(),
            );
            let index_bytes = std::slice::from_raw_parts(
                mesh.indices.as_ptr().cast::<u8>(),
                mesh.indices.len() * std::mem::size_of::<u32>(),
            );
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertex_bytes, glow::STREAM_DRAW);
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, index_bytes, glow::STREAM_DRAW);
            gl.draw_elements(
                glow::TRIANGLES,
                mesh.indices.len() as i32,
                glow::UNSIGNED_INT,
                0,
            );
        }

        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.group_msaa_fbo));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.group_fbo));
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
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);

        let group_region = CallbackRegion {
            source_uv_min: [0.0, 0.0],
            source_uv_max: [
                region.width as f32 / self.group_size.0 as f32,
                region.height as f32 / self.group_size.1 as f32,
            ],
            ..region
        };
        if fixed_opaque {
            self.paint_opaque_fixed(
                gl,
                self.group_texture,
                mode,
                group_region,
                false,
                opacity,
                None,
            );
        } else {
            self.paint(
                gl,
                self.group_texture,
                mode,
                group_region,
                false,
                opacity,
                None,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_opaque_fixed(
        &mut self,
        gl: &glow::Context,
        source_texture: glow::Texture,
        mode: i32,
        region: CallbackRegion,
        source_srgb: bool,
        opacity: f32,
        mask: Option<glow::Texture>,
    ) {
        debug_assert!(
            mode == blend_mode_tag(BlendMode::Normal)
                || mode == blend_mode_tag(BlendMode::Multiply)
                || mode == blend_mode_tag(BlendMode::Screen)
        );
        gl.viewport(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);
        gl.enable(glow::BLEND);
        gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
        match mode {
            0 => gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            ),
            1 => gl.blend_func_separate(
                glow::DST_COLOR,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            ),
            2 => gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_COLOR,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            ),
            _ => return,
        }
        gl.use_program(Some(self.program));
        gl.bind_vertex_array(Some(self.vao));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source_texture));
        gl.uniform_1_i32(self.source_uniform.as_ref(), 0);
        gl.uniform_1_i32(self.passthrough_uniform.as_ref(), 1);
        gl.uniform_1_i32(self.source_srgb_uniform.as_ref(), i32::from(source_srgb));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, mask);
        gl.uniform_1_i32(self.source_mask_uniform.as_ref(), 2);
        gl.uniform_1_i32(
            self.source_mask_enabled_uniform.as_ref(),
            i32::from(mask.is_some()),
        );
        gl.uniform_1_f32(
            self.source_opacity_uniform.as_ref(),
            opacity.clamp(0.0, 1.0),
        );
        gl.uniform_2_f32(
            self.source_uv_min_uniform.as_ref(),
            region.source_uv_min[0],
            region.source_uv_min[1],
        );
        gl.uniform_2_f32(
            self.source_uv_max_uniform.as_ref(),
            region.source_uv_max[0],
            region.source_uv_max[1],
        );
        gl.uniform_2_f32(self.backdrop_uv_min_uniform.as_ref(), 0.0, 0.0);
        gl.uniform_2_f32(self.backdrop_uv_max_uniform.as_ref(), 1.0, 1.0);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.active_texture(glow::TEXTURE0);
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn paint(
        &mut self,
        gl: &glow::Context,
        source_texture: glow::Texture,
        mode: i32,
        region: CallbackRegion,
        source_srgb: bool,
        opacity: f32,
        mask: Option<glow::Texture>,
    ) {
        let read_framebuffer = self.target_framebuffer;
        let draw_framebuffer = self.target_framebuffer;

        // OpenGL ES 3 requires matching source and destination coordinates when
        // resolving a multisampled framebuffer, so keep the backdrop in screen
        // coordinates on ES and compact at (0, 0) on desktop GL.
        let preserve_coords = gl.version().is_embedded;
        let (dst_left, dst_bottom, needed_size) = if preserve_coords {
            (
                region.left,
                region.bottom,
                (region.left + region.width, region.bottom + region.height),
            )
        } else {
            (0, 0, (region.width, region.height))
        };

        let backdrop_capacity = grown_target_capacity(self.backdrop_size, needed_size);
        if self.backdrop_size != backdrop_capacity {
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.backdrop_texture));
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
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                backdrop_capacity.0,
                backdrop_capacity.1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.backdrop_fbo));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.backdrop_texture),
                0,
            );
            self.backdrop_size = backdrop_capacity;
        }

        // Disable scissor before blitting into backdrop_fbo: egui_glow leaves
        // SCISSOR_TEST enabled at the stage clip rect, which would clip writes
        // to (0, 0, width, height) in backdrop_fbo on cache hits and paint
        // stale backdrop pixels from other placements!
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.color_mask(true, true, true, true);

        // Resolve/copy only the placement rectangle. This is the key difference
        // from the old whole-stage fallback and also works with MSAA framebuffers.
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.backdrop_fbo));
        gl.blit_framebuffer(
            region.left,
            region.bottom,
            region.left + region.width,
            region.bottom + region.height,
            dst_left,
            dst_bottom,
            dst_left + region.width,
            dst_bottom + region.height,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, read_framebuffer);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_framebuffer);

        gl.viewport(region.left, region.bottom, region.width, region.height);
        gl.disable(glow::BLEND);
        gl.use_program(Some(self.program));
        gl.bind_vertex_array(Some(self.vao));

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source_texture));
        gl.uniform_1_i32(self.source_uniform.as_ref(), 0);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.backdrop_texture));
        gl.uniform_1_i32(self.backdrop_uniform.as_ref(), 1);
        gl.uniform_1_i32(self.mode_uniform.as_ref(), mode);
        gl.uniform_2_f32(
            self.backdrop_uv_min_uniform.as_ref(),
            dst_left as f32 / self.backdrop_size.0 as f32,
            dst_bottom as f32 / self.backdrop_size.1 as f32,
        );
        gl.uniform_2_f32(
            self.backdrop_uv_max_uniform.as_ref(),
            region.width as f32 / self.backdrop_size.0 as f32,
            region.height as f32 / self.backdrop_size.1 as f32,
        );
        gl.uniform_1_i32(self.passthrough_uniform.as_ref(), 0);
        gl.uniform_1_i32(self.source_srgb_uniform.as_ref(), i32::from(source_srgb));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, mask);
        gl.uniform_1_i32(self.source_mask_uniform.as_ref(), 2);
        gl.uniform_1_i32(
            self.source_mask_enabled_uniform.as_ref(),
            i32::from(mask.is_some()),
        );
        gl.uniform_1_f32(
            self.source_opacity_uniform.as_ref(),
            opacity.clamp(0.0, 1.0),
        );
        gl.uniform_2_f32(
            self.source_uv_min_uniform.as_ref(),
            region.source_uv_min[0],
            region.source_uv_min[1],
        );
        gl.uniform_2_f32(
            self.source_uv_max_uniform.as_ref(),
            region.source_uv_max[0],
            region.source_uv_max[1],
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.active_texture(glow::TEXTURE0);
    }
}

unsafe fn create_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
uniform vec2 u_source_uv_min;
uniform vec2 u_source_uv_max;
uniform vec2 u_backdrop_uv_min;
uniform vec2 u_backdrop_uv_max;
out vec2 v_source_uv;
out vec2 v_backdrop_uv;
void main() {
    vec2 p;
    if (gl_VertexID == 0) p = vec2(-1.0, -1.0);
    else if (gl_VertexID == 1) p = vec2(1.0, -1.0);
    else if (gl_VertexID == 2) p = vec2(-1.0, 1.0);
    else p = vec2(1.0, 1.0);
    gl_Position = vec4(p, 0.0, 1.0);
    vec2 source_t = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    v_source_uv = mix(u_source_uv_min, u_source_uv_max, source_t);
    v_backdrop_uv = u_backdrop_uv_min + vec2((p.x + 1.0) * 0.5, (p.y + 1.0) * 0.5) * u_backdrop_uv_max;
}
"#;
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_source;
uniform sampler2D u_backdrop;
uniform int u_mode;
uniform int u_passthrough;
uniform sampler2D u_source_mask;
uniform int u_source_mask_enabled;
uniform int u_source_srgb;
uniform float u_opacity;
in vec2 v_source_uv;
in vec2 v_backdrop_uv;
out vec4 out_color;

vec3 srgb_gamma_from_linear(vec3 rgb) {
    bvec3 cutoff = lessThan(rgb, vec3(0.0031308));
    vec3 lower = rgb * vec3(12.92);
    vec3 higher = vec3(1.055) * pow(max(rgb, vec3(0.0)), vec3(1.0 / 2.4)) - vec3(0.055);
    return mix(higher, lower, vec3(cutoff));
}

vec3 srgb_linear_from_gamma(vec3 rgb) {
    bvec3 cutoff = lessThanEqual(rgb, vec3(0.04045));
    vec3 lower = rgb / vec3(12.92);
    vec3 higher = pow((rgb + vec3(0.055)) / vec3(1.055), vec3(2.4));
    return mix(higher, lower, vec3(cutoff));
}

vec4 source_straight_gamma() {
    vec4 sampled = texture(u_source, v_source_uv);
    float sa = clamp(sampled.a, 0.0, 1.0);
    if (sa <= 0.00001) return vec4(0.0);
    if (u_source_srgb == 0) {
        // Group targets hold gamma-space premultiplied colour, blended the
        // way the software renderer blends, so antialiased edges keep
        // their colour instead of darkening.
        return vec4(clamp(sampled.rgb / sa, 0.0, 1.0), sa);
    }
    vec3 straight_linear = clamp(sampled.rgb / sa, 0.0, 1.0);
    return vec4(srgb_gamma_from_linear(straight_linear), sa);
}

vec3 blend_rgb(vec3 back, vec3 src) {
    if (u_mode == 1) return back * src;
    if (u_mode == 2) return 1.0 - (1.0 - back) * (1.0 - src);
    if (u_mode == 3) return min(vec3(1.0), back + src);
    if (u_mode == 4) {
        vec3 low = 2.0 * back * src;
        vec3 high = 1.0 - 2.0 * (1.0 - back) * (1.0 - src);
        return mix(low, high, step(vec3(0.5), back));
    }
    return src;
}

void main() {
    vec4 source = source_straight_gamma();
    float mask_alpha = u_source_mask_enabled == 0 ? 1.0
        : texelFetch(u_source_mask, ivec2(gl_FragCoord.xy), 0).a;
    float sa = source.a * clamp(u_opacity, 0.0, 1.0) * mask_alpha;
    if (sa <= 0.00001) discard;
    vec3 src = source.rgb;
    vec4 src_premul = vec4(src * sa, sa);
    if (u_passthrough != 0) {
        out_color = src_premul;
        return;
    }

    vec4 back_premul = texture(u_backdrop, v_backdrop_uv);
    float da = clamp(back_premul.a, 0.0, 1.0);
    vec3 back = da > 0.00001 ? back_premul.rgb / da : vec3(0.0);
    vec3 mixed = blend_rgb(clamp(back, 0.0, 1.0), src);
    float out_a = sa + da - sa * da;
    vec3 out_premul = (1.0 - sa) * back_premul.rgb
        + (1.0 - da) * sa * src
        + sa * da * mixed;
    out_color = vec4(out_premul, out_a);
}
"#;

    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, VERTEX));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, FRAGMENT));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}

/// The shaders are written in desktop GLSL 1.40. OpenGL ES 3 runs the same
/// code once the version line names its dialect and the default precisions
/// that ES leaves unset are declared.
pub(crate) fn glsl_for(gl: &glow::Context, source: &str) -> String {
    if !gl.version().is_embedded {
        return source.to_owned();
    }
    let body = source.strip_prefix("#version 140").unwrap_or(source);
    format!(
        "#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;{body}"
    )
}

unsafe fn create_group_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
in vec2 a_pos;
in vec4 a_color;
uniform float u_pixels_per_point;
uniform vec2 u_region_origin_px;
uniform vec2 u_region_size_px;
out vec4 v_color;
vec3 srgb_linear_from_gamma(vec3 rgb) {
    bvec3 cutoff = lessThanEqual(rgb, vec3(0.04045));
    vec3 lower = rgb / vec3(12.92);
    vec3 higher = pow((rgb + vec3(0.055)) / vec3(1.055), vec3(2.4));
    return mix(higher, lower, vec3(cutoff));
}
vec3 srgb_gamma_from_linear(vec3 rgb) {
    bvec3 cutoff = lessThan(rgb, vec3(0.0031308));
    vec3 lower = rgb * vec3(12.92);
    vec3 higher = vec3(1.055) * pow(max(rgb, vec3(0.0)), vec3(1.0 / 2.4)) - vec3(0.055);
    return mix(higher, lower, vec3(cutoff));
}
void main() {
    vec2 pixel = a_pos * u_pixels_per_point;
    vec2 local = (pixel - u_region_origin_px) / u_region_size_px;
    // Store screen-top at texture v=0 so the existing texture compositor and
    // CPU-uploaded egui textures share one orientation.
    gl_Position = vec4(local.x * 2.0 - 1.0, local.y * 2.0 - 1.0, 0.0, 1.0);
    // egui premultiplies in linear light; the group works in gamma-space
    // premultiplied colour, so coverage blends without darkening edges.
    float a = a_color.a;
    vec3 straight = a > 0.00001
        ? srgb_gamma_from_linear(clamp(srgb_linear_from_gamma(a_color.rgb) / a, 0.0, 1.0))
        : vec3(0.0);
    v_color = vec4(straight * a, a);
}
"#;
    const FRAGMENT: &str = r#"#version 140
in vec4 v_color;
out vec4 out_color;
void main() {
    if (v_color.a <= 0.00001) discard;
    out_color = v_color;
}
"#;

    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, VERTEX));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, FRAGMENT));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.bind_attrib_location(program, 0, "a_pos");
    gl.bind_attrib_location(program, 1, "a_color");
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}

unsafe fn create_group_textured_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
in vec2 a_pos;
in vec2 a_uv;
in vec4 a_color;
uniform float u_pixels_per_point;
uniform vec2 u_region_origin_px;
uniform vec2 u_region_size_px;
out vec2 v_uv;
out vec4 v_color;
void main() {
    vec2 pixel = a_pos * u_pixels_per_point;
    vec2 local = (pixel - u_region_origin_px) / u_region_size_px;
    gl_Position = vec4(local.x * 2.0 - 1.0, local.y * 2.0 - 1.0, 0.0, 1.0);
    v_uv = a_uv;
    v_color = a_color;
}
"#;
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_texture;
uniform int u_srgb_texture;
in vec2 v_uv;
in vec4 v_color;
uniform vec3 u_color_scale;
uniform vec3 u_color_offset;
out vec4 out_color;
vec3 srgb_gamma_from_linear(vec3 rgb) {
    bvec3 cutoff = lessThan(rgb, vec3(0.0031308));
    vec3 lower = rgb * vec3(12.92);
    vec3 higher = vec3(1.055) * pow(rgb, vec3(1.0 / 2.4)) - vec3(0.055);
    return mix(higher, lower, vec3(cutoff));
}
vec3 srgb_linear_from_gamma(vec3 rgb) {
    bvec3 cutoff = lessThanEqual(rgb, vec3(0.04045));
    vec3 lower = rgb / vec3(12.92);
    vec3 higher = pow((rgb + vec3(0.055)) / vec3(1.055), vec3(2.4));
    return mix(higher, lower, vec3(cutoff));
}
vec4 apply_color_effect(vec4 color) {
    if (color.a <= 0.00001 ||
        (all(equal(u_color_scale, vec3(1.0))) && all(equal(u_color_offset, vec3(0.0))))) return color;
    // egui textures encode RGB after premultiplication in linear space.
    vec3 straight = srgb_gamma_from_linear(srgb_linear_from_gamma(color.rgb) / color.a);
    vec3 tinted = clamp(straight * u_color_scale + u_color_offset, 0.0, 1.0);
    return vec4(srgb_gamma_from_linear(srgb_linear_from_gamma(tinted) * color.a), color.a);
}
void main() {
    vec4 sampled = texture(u_texture, v_uv);
    if (u_srgb_texture != 0) {
        sampled = vec4(srgb_gamma_from_linear(sampled.rgb), sampled.a);
    }
    vec4 color = v_color * sampled;
    if (color.a <= 0.00001 && dot(color.rgb, color.rgb) <= 0.0000001) discard;
    vec4 effected = apply_color_effect(color);
    // The group works in gamma-space premultiplied colour.
    if (effected.a <= 0.00001) {
        out_color = vec4(effected.rgb, 0.0);
        return;
    }
    vec3 straight = srgb_gamma_from_linear(
        clamp(srgb_linear_from_gamma(effected.rgb) / effected.a, 0.0, 1.0)
    );
    out_color = vec4(straight * effected.a, effected.a);
}
"#;
    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, VERTEX));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, FRAGMENT));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.bind_attrib_location(program, 0, "a_pos");
    gl.bind_attrib_location(program, 1, "a_uv");
    gl.bind_attrib_location(program, 2, "a_color");
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}

unsafe fn create_gradient_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
in vec2 a_pos;
uniform vec2 u_screen_size;
uniform vec2 u_screen_offset;
uniform int u_offscreen;
uniform vec2 u_source_origin;
uniform vec2 u_target_origin;
uniform vec4 u_linear;
out vec2 v_local;
vec2 apply_linear(vec2 value) {
    return vec2(
        u_linear.x * value.x + u_linear.y * value.y,
        u_linear.z * value.x + u_linear.w * value.y
    );
}
void main() {
    vec2 screen = u_target_origin + apply_linear(a_pos - u_source_origin) - u_screen_offset;
    float ndc_y = u_offscreen != 0
        ? 2.0 * screen.y / u_screen_size.y - 1.0
        : 1.0 - 2.0 * screen.y / u_screen_size.y;
    gl_Position = vec4(
        2.0 * screen.x / u_screen_size.x - 1.0,
        ndc_y,
        0.0,
        1.0
    );
    v_local = a_pos;
}
"#;
    const FRAGMENT: &str = r#"#version 140
uniform vec4 u_gradient_inverse_linear;
uniform vec2 u_gradient_inverse_translation;
uniform int u_gradient_kind;
uniform int u_stop_count;
uniform sampler2D u_stops;
uniform int u_uniform;
uniform vec4 u_uniform_color;
uniform vec4 u_tint;
uniform int u_additive;
in vec2 v_local;
uniform vec3 u_color_scale;
uniform vec3 u_color_offset;
out vec4 out_color;
vec4 stop_color(int index) {
    return texelFetch(u_stops, ivec2(index, 1), 0);
}
float stop_position(int index) {
    return texelFetch(u_stops, ivec2(index, 0), 0).r;
}
vec4 sample_gradient(float t) {
    t = clamp(t, 0.0, 1.0);
    if (u_stop_count <= 0) return vec4(0.0);
    float p0 = stop_position(0);
    vec4 c0 = stop_color(0);
    if (t <= p0 || u_stop_count == 1) return c0;
    for (int i = 1; i < 256; ++i) {
        if (i >= u_stop_count) break;
        float p1 = stop_position(i);
        vec4 c1 = stop_color(i);
        if (t <= p1) {
            float span = p1 - p0;
            float f = abs(span) <= 0.000001 ? 1.0 : clamp((t - p0) / span, 0.0, 1.0);
            return mix(c0, c1, f);
        }
        p0 = p1;
        c0 = c1;
    }
    return c0;
}
void main() {
    vec2 g = vec2(
        u_gradient_inverse_linear.x * v_local.x
            + u_gradient_inverse_linear.y * v_local.y
            + u_gradient_inverse_translation.x,
        u_gradient_inverse_linear.z * v_local.x
            + u_gradient_inverse_linear.w * v_local.y
            + u_gradient_inverse_translation.y
    );
    float t = u_gradient_kind == 0 ? (g.x + 1.0) * 0.5 : length(g);
    vec4 color = u_uniform != 0 ? u_uniform_color : sample_gradient(t);
    color *= u_tint;
    color.rgb = color.rgb * u_color_scale + u_color_offset;
    // q0/egui compositing is premultiplied-alpha; additive light switches the
    // RGB blend factor to (ONE, ONE) while keeping Porter-Duff alpha coverage
    // (ONE_MINUS_DST_ALPHA, ONE) so transparent offscreen effect groups (glow,
    // blur, opacity) still receive the particle's real alpha.
    out_color = vec4(color.rgb * color.a, color.a);
}
"#;
    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, VERTEX));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, FRAGMENT));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.bind_attrib_location(program, 0, "a_pos");
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}

unsafe fn create_filter_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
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
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_source;
uniform vec2 u_uv_max;
uniform vec2 u_texel;
uniform vec2 u_direction;
uniform float u_radius;
in vec2 v_uv;
out vec4 out_color;
void main() {
    vec2 center = v_uv * u_uv_max;
    int r = int(floor(u_radius));
    float frac = u_radius - float(r);
    vec4 sum = vec4(0.0);
    for (int i = -r; i <= r; i += 2) {
        vec2 first_uv = center + u_direction * float(i) * u_texel;
        bool first_valid = first_uv.x >= 0.0 && first_uv.y >= 0.0
            && first_uv.x <= u_uv_max.x && first_uv.y <= u_uv_max.y;
        int second_offset = i + 1;
        if (second_offset <= r) {
            vec2 second_uv = center + u_direction * float(second_offset) * u_texel;
            bool second_valid = second_uv.x >= 0.0 && second_uv.y >= 0.0
                && second_uv.x <= u_uv_max.x && second_uv.y <= u_uv_max.y;
            if (first_valid && second_valid) {
                // linear filtering at the midpoint combines two adjacent texels.
                // doubling it avoids a second texture read for the same pair.
                vec2 pair_uv = center + u_direction * (float(i) + 0.5) * u_texel;
                sum += texture(u_source, pair_uv) * 2.0;
            } else {
                if (first_valid) sum += texture(u_source, first_uv);
                if (second_valid) sum += texture(u_source, second_uv);
            }
        } else if (first_valid) {
            sum += texture(u_source, first_uv);
        }
    }
    if (frac > 0.0001) {
        float edge = float(r + 1);
        vec2 neg_uv = center - u_direction * edge * u_texel;
        vec2 pos_uv = center + u_direction * edge * u_texel;
        if (neg_uv.x >= 0.0 && neg_uv.y >= 0.0 && neg_uv.x <= u_uv_max.x && neg_uv.y <= u_uv_max.y) {
            sum += texture(u_source, neg_uv) * frac;
        }
        if (pos_uv.x >= 0.0 && pos_uv.y >= 0.0 && pos_uv.x <= u_uv_max.x && pos_uv.y <= u_uv_max.y) {
            sum += texture(u_source, pos_uv) * frac;
        }
    }
    float count = u_radius * 2.0 + 1.0;
    out_color = sum / count;
}
"#;
    create_fullscreen_program(gl, VERTEX, FRAGMENT)
}

unsafe fn create_mask_apply_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
void main() {
    vec2 p;
    if (gl_VertexID == 0) p = vec2(-1.0, -1.0);
    else if (gl_VertexID == 1) p = vec2(1.0, -1.0);
    else if (gl_VertexID == 2) p = vec2(-1.0, 1.0);
    else p = vec2(1.0, 1.0);
    gl_Position = vec4(p, 0.0, 1.0);
}
"#;
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_source;
uniform sampler2D u_mask;
out vec4 out_color;
void main() {
    ivec2 pixel = ivec2(gl_FragCoord.xy);
    vec4 content = texelFetch(u_source, pixel, 0);
    float mask_alpha = texelFetch(u_mask, pixel, 0).a;
    out_color = content * mask_alpha;
}
"#;
    create_fullscreen_program(gl, VERTEX, FRAGMENT)
}

unsafe fn create_filter_combine_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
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
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_body;
uniform sampler2D u_glow;
uniform vec2 u_body_uv_max;
uniform vec2 u_glow_uv_max;
uniform vec4 u_glow_color;
uniform float u_glow_strength;
in vec2 v_uv;
out vec4 out_color;
void main() {
    vec4 body = texture(u_body, v_uv * u_body_uv_max);
    float glow_alpha = clamp(texture(u_glow, v_uv * u_glow_uv_max).a * u_glow_color.a * u_glow_strength, 0.0, 1.0);
    vec4 glow = vec4(u_glow_color.rgb * glow_alpha, glow_alpha);
    out_color = body + glow * (1.0 - body.a);
}
"#;
    create_fullscreen_program(gl, VERTEX, FRAGMENT)
}

unsafe fn create_fullscreen_program(
    gl: &glow::Context,
    vertex_source: &str,
    fragment_source: &str,
) -> Result<glow::Program, String> {
    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, vertex_source));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, fragment_source));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}
#[cfg(not(target_arch = "wasm32"))]
unsafe fn create_cached_solid_program(gl: &glow::Context) -> Result<glow::Program, String> {
    const VERTEX: &str = r#"#version 140
in vec2 a_pos;
in vec2 a_uv;
in vec4 a_color;
uniform vec2 u_screen_size;
uniform vec2 u_source_origin;
uniform vec2 u_target_origin;
uniform vec4 u_linear;
uniform int u_fixed_screen_offset;
uniform int u_offscreen;
uniform float u_screen_uv_tile;
out vec2 v_uv;
out vec4 v_color;
vec2 apply_linear(vec2 value) {
    return vec2(
        u_linear.x * value.x + u_linear.y * value.y,
        u_linear.z * value.x + u_linear.w * value.y
    );
}
vec2 transform_fixed_offset(vec2 offset) {
    float offset_len = length(offset);
    if (offset_len <= 0.000001) return vec2(0.0);
    float det = u_linear.x * u_linear.w - u_linear.y * u_linear.z;
    vec2 mapped;
    if (abs(det) > 0.00000001) {
        mapped = vec2(
            (u_linear.w * offset.x - u_linear.z * offset.y) / det,
            (-u_linear.y * offset.x + u_linear.x * offset.y) / det
        );
    } else {
        mapped = apply_linear(offset);
    }
    float mapped_len = length(mapped);
    return mapped_len > 0.000001 ? mapped * (offset_len / mapped_len) : offset;
}
void main() {
    vec2 fixed_offset = u_fixed_screen_offset != 0 ? a_uv : vec2(0.0);
    vec2 base = a_pos - fixed_offset;
    vec2 screen = u_target_origin
        + apply_linear(base - u_source_origin)
        + transform_fixed_offset(fixed_offset);
    float ndc_y = u_offscreen != 0
        ? 2.0 * screen.y / u_screen_size.y - 1.0
        : 1.0 - 2.0 * screen.y / u_screen_size.y;
    gl_Position = vec4(
        2.0 * screen.x / u_screen_size.x - 1.0,
        ndc_y,
        0.0,
        1.0
    );
    v_uv = u_screen_uv_tile > 0.0
        ? screen / u_screen_uv_tile
        : (u_fixed_screen_offset != 0 ? vec2(0.0) : a_uv);
    v_color = a_color;
}
"#;
    const FRAGMENT: &str = r#"#version 140
uniform sampler2D u_texture;
uniform int u_srgb_texture;
in vec2 v_uv;
in vec4 v_color;
uniform vec3 u_color_scale;
uniform vec3 u_color_offset;
out vec4 out_color;
vec3 srgb_gamma_from_linear(vec3 rgb) {
    bvec3 cutoff = lessThan(rgb, vec3(0.0031308));
    vec3 lower = rgb * vec3(12.92);
    vec3 higher = vec3(1.055) * pow(rgb, vec3(1.0 / 2.4)) - vec3(0.055);
    return mix(higher, lower, vec3(cutoff));
}
vec3 srgb_linear_from_gamma(vec3 rgb) {
    bvec3 cutoff = lessThanEqual(rgb, vec3(0.04045));
    vec3 lower = rgb / vec3(12.92);
    vec3 higher = pow((rgb + vec3(0.055)) / vec3(1.055), vec3(2.4));
    return mix(higher, lower, vec3(cutoff));
}
vec4 apply_color_effect(vec4 color) {
    if (color.a <= 0.00001 ||
        (all(equal(u_color_scale, vec3(1.0))) && all(equal(u_color_offset, vec3(0.0))))) return color;
    // egui textures encode RGB after premultiplication in linear space.
    vec3 straight = srgb_gamma_from_linear(srgb_linear_from_gamma(color.rgb) / color.a);
    vec3 tinted = clamp(straight * u_color_scale + u_color_offset, 0.0, 1.0);
    return vec4(srgb_gamma_from_linear(srgb_linear_from_gamma(tinted) * color.a), color.a);
}
void main() {
    vec4 sampled = texture(u_texture, v_uv);
    if (u_srgb_texture != 0) {
        sampled = vec4(srgb_gamma_from_linear(sampled.rgb), sampled.a);
    }
    vec4 color = v_color * sampled;
    out_color = apply_color_effect(color);
}
"#;

    let vertex = gl
        .create_shader(glow::VERTEX_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(vertex, &glsl_for(gl, VERTEX));
    gl.compile_shader(vertex);
    if !gl.get_shader_compile_status(vertex) {
        let log = gl.get_shader_info_log(vertex);
        gl.delete_shader(vertex);
        return Err(log);
    }
    let fragment = gl
        .create_shader(glow::FRAGMENT_SHADER)
        .map_err(|error| error.to_string())?;
    gl.shader_source(fragment, &glsl_for(gl, FRAGMENT));
    gl.compile_shader(fragment);
    if !gl.get_shader_compile_status(fragment) {
        let log = gl.get_shader_info_log(fragment);
        gl.delete_shader(vertex);
        gl.delete_shader(fragment);
        return Err(log);
    }
    let program = gl.create_program().map_err(|error| error.to_string())?;
    gl.attach_shader(program, vertex);
    gl.attach_shader(program, fragment);
    gl.bind_attrib_location(program, 0, "a_pos");
    gl.bind_attrib_location(program, 1, "a_uv");
    gl.bind_attrib_location(program, 2, "a_color");
    gl.link_program(program);
    gl.delete_shader(vertex);
    gl.delete_shader(fragment);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(log);
    }
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A masked layer grows the filter targets to the screen while the group
    /// target stays small. Each pass has to read its source by that source's
    /// own size: reading the 256-wide group texture as if it were 1536 wide
    /// saw a sixth of the drawing, which made glows into offset, cut-off blobs.
    #[test]
    fn a_pass_reads_its_source_by_its_own_size() {
        let region = CallbackRegion {
            left: 300,
            bottom: 200,
            width: 240,
            height: 80,
            source_uv_min: [0.0, 0.0],
            source_uv_max: [1.0, 1.0],
        };
        let group = SampleWindow::of(region, (256, 256));
        assert_eq!(group.uv_max, [240.0 / 256.0, 80.0 / 256.0]);
        assert_eq!(group.texel, [1.0 / 256.0, 1.0 / 256.0]);
        let filter = SampleWindow::of(region, (1536, 1024));
        assert_eq!(filter.uv_max, [240.0 / 1536.0, 80.0 / 1024.0]);
        assert_ne!(group, filter);
        // The same texels are covered either way.
        assert_eq!(group.uv_max[0] / group.texel[0], 240.0);
        assert_eq!(filter.uv_max[1] / filter.texel[1], 80.0);
    }

    #[test]
    fn paint_diagnostics_count_filter_passes_and_visible_work() {
        reset_paint_diagnostics();
        let ctx = egui::Context::default();
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 50.0));
        let mut expected_region_pixels = 0;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Middle,
                    egui::Id::new("paint-diagnostics"),
                ));
                let clip = painter.clip_rect();
                expected_region_pixels =
                    (clip.width().ceil() as u64).saturating_mul(clip.height().ceil() as u64);
                record_paint_callback(
                    &painter,
                    clip,
                    Some(VectorGroupFx {
                        blur_radius_points: [8.0, 0.0],
                        blur_quality: 2,
                        glow_radius_points: [0.0, 6.0],
                        glow_quality: 3,
                        glow_color: Color32::WHITE,
                        glow_strength: 1.0,
                    }),
                );
            },
        );

        let diagnostics = take_paint_diagnostics();
        assert_eq!(diagnostics.callbacks, 1);
        assert_eq!(diagnostics.filtered_callbacks, 1);
        assert_eq!(diagnostics.blur_passes, 4);
        assert_eq!(diagnostics.glow_passes, 6);
        assert_eq!(
            diagnostics.filter_pixel_passes,
            expected_region_pixels.saturating_mul(10)
        );
        assert_eq!(diagnostics.max_filter_region_pixels, expected_region_pixels);
    }

    #[test]
    fn cached_mesh_reprojection_matches_cpu_selection_transform() {
        let source = pos2(120.0, 80.0);
        let target = pos2(42.0, -15.0);
        let point = pos2(150.0, 100.0);
        let actual = reproject_cached_mesh_point_affine(
            point,
            egui::Vec2::ZERO,
            source,
            target,
            [1.75, 0.0, 0.0, 1.75],
        );
        assert!((actual.x - 94.5).abs() < 1.0e-6);
        assert!((actual.y - 20.0).abs() < 1.0e-6);
    }

    #[test]
    fn gradient_group_bounds_transform_cached_source_corners() {
        let paint = GradientMeshPaint {
            transform: CachedMeshTransform {
                source_origin: Pos2::ZERO,
                target_origin: pos2(100.0, 50.0),
                linear: [2.0, 0.5, -0.25, 3.0],
                fixed_screen_offset: false,
            },
            source_bounds: Rect::from_min_max(pos2(-20.0, -10.0), pos2(40.0, 30.0)),
            gradient_inverse: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            kind: GradientKind::Linear,
            stops: Arc::new(vec![GradientStop {
                position: 0.0,
                color: q0s_format::v2::Rgba {
                    r: 240,
                    g: 120,
                    b: 30,
                    a: 255,
                },
            }]),
            tint: Color32::WHITE,
            color_transform: ColorTransform::default(),
            additive: false,
        };
        let primitive = VectorGroupPrimitive::Gradient {
            mesh: Arc::new(Mesh::default()),
            paint,
        };

        let bounds = vector_group_rect(&[primitive]).expect("transformed vector bounds");
        assert!((bounds.min.x - 54.0).abs() < 1.0e-5);
        assert!((bounds.min.y - 9.0).abs() < 1.0e-5);
        assert!((bounds.max.x - 196.0).abs() < 1.0e-5);
        assert!((bounds.max.y - 146.0).abs() < 1.0e-5);
    }

    #[test]
    fn fixed_screen_stroke_offset_stays_pixel_sized_under_affine_scale_and_skew() {
        let tangent = egui::vec2(3.0, 1.0);
        let offset = egui::vec2(-1.0, 3.0).normalized() * 2.0;
        let linear = [2.5, 0.8, -0.3, 0.6];
        let mapped_tangent = apply_cached_mesh_linear(tangent, linear);
        let mapped_offset = transform_fixed_screen_offset(offset, linear);
        assert!((mapped_offset.length() - 2.0).abs() < 1.0e-5);
        assert!(mapped_tangent.dot(mapped_offset).abs() < 1.0e-4);
    }

    #[test]
    fn gpu_group_targets_grow_in_blocks_and_never_thrash_between_smaller_objects() {
        assert_eq!(grown_target_capacity((0, 0), (101, 257)), (256, 512));
        assert_eq!(grown_target_capacity((256, 512), (200, 300)), (256, 512));
        assert_eq!(grown_target_capacity((256, 512), (300, 280)), (512, 512));
        assert_eq!(grown_target_capacity((512, 512), (260, 900)), (512, 1024));
    }

    #[test]
    fn zoomed_callback_keeps_sampling_the_visible_source_subrect() {
        let screen = [1000, 800];
        let clip = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 800.0));
        let region = callback_region(
            Rect::from_min_max(pos2(-500.0, -250.0), pos2(1500.0, 1250.0)),
            clip,
            1.0,
            screen,
        )
        .expect("the oversized blend rectangle still intersects the window");
        assert_eq!(
            (region.left, region.bottom, region.width, region.height),
            (0, 0, 1000, 800)
        );
        assert!((region.source_uv_min[0] - 0.25).abs() < 1.0e-6);
        assert!((region.source_uv_max[0] - 0.75).abs() < 1.0e-6);
        assert!((region.source_uv_min[1] - (250.0 / 1500.0)).abs() < 1.0e-6);
        assert!((region.source_uv_max[1] - (1050.0 / 1500.0)).abs() < 1.0e-6);
    }

    #[test]
    fn increasing_zoom_narrows_uv_window_instead_of_freezing_q0rg_size() {
        let screen = [1000, 800];
        let clip = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 800.0));
        let near = callback_region(
            Rect::from_center_size(pos2(500.0, 400.0), egui::vec2(2000.0, 1600.0)),
            clip,
            1.0,
            screen,
        )
        .unwrap();
        let far = callback_region(
            Rect::from_center_size(pos2(500.0, 400.0), egui::vec2(4000.0, 3200.0)),
            clip,
            1.0,
            screen,
        )
        .unwrap();
        let near_u_span = near.source_uv_max[0] - near.source_uv_min[0];
        let far_u_span = far.source_uv_max[0] - far.source_uv_min[0];
        let near_v_span = near.source_uv_max[1] - near.source_uv_min[1];
        let far_v_span = far.source_uv_max[1] - far.source_uv_min[1];
        assert!(far_u_span < near_u_span);
        assert!(far_v_span < near_v_span);
        assert!((near_u_span - 0.5).abs() < 1.0e-6);
        assert!((far_u_span - 0.25).abs() < 1.0e-6);
    }
    fn generic_opaque_reference(back: [f32; 3], src: [f32; 4], mode: BlendMode) -> [f32; 3] {
        let sa = src[3];
        let blend = |back: f32, src: f32| match mode {
            BlendMode::Multiply => back * src,
            BlendMode::Screen => 1.0 - (1.0 - back) * (1.0 - src),
            _ => unreachable!(),
        };
        [
            (1.0 - sa) * back[0] + sa * blend(back[0], src[0]),
            (1.0 - sa) * back[1] + sa * blend(back[1], src[1]),
            (1.0 - sa) * back[2] + sa * blend(back[2], src[2]),
        ]
    }

    fn fixed_opaque_reference(back: [f32; 3], src: [f32; 4], mode: BlendMode) -> [f32; 3] {
        let sp = [src[0] * src[3], src[1] * src[3], src[2] * src[3]];
        match mode {
            BlendMode::Multiply => [
                sp[0] * back[0] + back[0] * (1.0 - src[3]),
                sp[1] * back[1] + back[1] * (1.0 - src[3]),
                sp[2] * back[2] + back[2] * (1.0 - src[3]),
            ],
            BlendMode::Screen => [
                sp[0] + back[0] * (1.0 - sp[0]),
                sp[1] + back[1] * (1.0 - sp[1]),
                sp[2] + back[2] * (1.0 - sp[2]),
            ],
            _ => unreachable!(),
        }
    }

    #[test]
    fn opaque_fast_paths_match_group_blend_math_for_partial_alpha() {
        let back = [0.23, 0.61, 0.82];
        let src = [0.91, 0.37, 0.12, 0.43];
        for mode in [BlendMode::Multiply, BlendMode::Screen] {
            let generic = generic_opaque_reference(back, src, mode);
            let fixed = fixed_opaque_reference(back, src, mode);
            for channel in 0..3 {
                assert!((generic[channel] - fixed[channel]).abs() < 1.0e-6);
            }
        }
    }

    #[test]
    fn only_multiply_and_screen_skip_the_backdrop_copy_on_opaque_editor_paper() {
        assert!(uses_opaque_fixed_path(BlendMode::Multiply, true));
        assert!(uses_opaque_fixed_path(BlendMode::Screen, true));
        assert!(!uses_opaque_fixed_path(BlendMode::Add, true));
        assert!(!uses_opaque_fixed_path(BlendMode::Overlay, true));
        assert!(!uses_opaque_fixed_path(BlendMode::Multiply, false));
    }
    #[test]
    fn every_persisted_blend_mode_has_a_stable_shader_tag() {
        assert_eq!(blend_mode_tag(BlendMode::Normal), 0);
        assert_eq!(blend_mode_tag(BlendMode::Multiply), 1);
        assert_eq!(blend_mode_tag(BlendMode::Screen), 2);
        assert_eq!(blend_mode_tag(BlendMode::Add), 3);
        assert_eq!(blend_mode_tag(BlendMode::Overlay), 4);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn discrete_fractional_box_radius_matches_exact_variance_and_is_smooth() {
        fn kernel_variance(radius: f32) -> f32 {
            let r = radius.floor() as i32;
            let frac = radius - r as f32;
            let mut weight_sum = 0.0_f32;
            let mut second_moment = 0.0_f32;
            for i in -r..=r {
                weight_sum += 1.0;
                second_moment += (i * i) as f32;
            }
            if frac > 0.0 {
                let edge = (r + 1) as f32;
                weight_sum += 2.0 * frac;
                second_moment += 2.0 * frac * edge * edge;
            }
            second_moment / weight_sum
        }

        let mut prev_radius = -1.0_f32;
        for &variance in &[
            0.01_f32,
            0.05,
            0.17,
            0.5,
            2.0 / 3.0 - 1e-4,
            2.0 / 3.0 + 1e-4,
            1.5,
            2.0,
            5.0,
            25.0,
            200.0,
        ] {
            let radius = discrete_box_radius_for_variance(variance);
            assert!(
                radius > prev_radius,
                "radius must be strictly monotonic with variance: v={variance}, r={radius}, prev={prev_radius}"
            );
            prev_radius = radius;
            let actual = kernel_variance(radius);
            assert!(
                (actual - variance).abs() < 1.0e-3 * variance.max(1.0),
                "variance mismatch for v={variance}: radius={radius}, actual={actual}"
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn gaussian_box_radii_f32_stays_smooth_at_small_and_large_zoom() {
        let mut prev = 0.0_f32;
        for &support_px in &[0.25_f32, 0.5, 1.0, 1.75, 2.5, 5.0, 12.5, 40.0, 600.0] {
            let (radii, passes) = gaussian_box_radii_f32(support_px, 3);
            assert_eq!(passes, 3);
            assert!(
                radii[0] > prev,
                "radii must not vanish or plateau at support_px={support_px}: got {}, prev={prev}",
                radii[0]
            );
            prev = radii[0];
        }
        // Large zoomed-in kernels must remain unclamped so downsampling preserves their width.
        let (huge, _) = gaussian_box_radii_f32(1000.0, 1);
        assert!(
            huge[0] > 128.0,
            "expected unclamped radius > 128, got {}",
            huge[0]
        );
    }
}
