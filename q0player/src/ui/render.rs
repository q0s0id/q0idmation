//! GPU-side vector rendering for `.q0s` v2 movies.
//!
//! q0player's earlier path rasterised every frame to RGBA on the CPU and
//! shipped it as a texture. That's why the result looked pixelated and
//! ate a frame's worth of CPU per repaint: egui then *upscaled* the
//! bitmap to fill the canvas. The right answer for a "Flash-style"
//! player is the same one the editor uses on stage — emit
//! `egui::Shape::Path` and `Shape::Mesh` directly into the canvas
//! painter, letting egui's GPU tesselator hit native pixels at any zoom.
//!
//! We deliberately mirror q0editor's render module rather than depend on
//! it, so the player stays free of the editor crate. The shared bits
//! (path flattening, transform interpolation) live in `q0s_format::geom`
//! and `q0s_format::raster::active_placement_states_at`.

use std::collections::HashMap;

use egui::epaint::Vertex;
use egui::{
    pos2, Color32, ColorImage, Context, Mesh, Painter, Pos2, Rect, Shape, TextureHandle,
    TextureOptions,
};
use lyon_path::math::point as lyon_point;
use lyon_tessellation::geometry_builder::{BuffersBuilder, Positions, VertexBuffers};
use lyon_tessellation::{
    FillOptions, FillRule as LyonFillRule, FillTessellator, LineCap, LineJoin, StrokeOptions,
    StrokeTessellator,
};
use q0glblend::VectorGroupPrimitive;
use q0s_format::geom::{flatten_path, flatten_path_within};
use q0s_format::raster::{active_placement_states_with, ActivePlacementState, LayerTimeline};
use q0s_format::runtime_scene::RuntimeSceneState;
use q0s_format::transform::Affine;
use q0s_format::v2::{
    Asset, BlendMode, GradientFill, InstanceKey, Placement, PlacementFx, ProjectV2, Rgba, Target,
    Vec2, VectorAppearance,
};

const Q0RG_RECURSION_LIMIT: u8 = 8;
const BEZIER_SAMPLES: usize = 16;
/// How far, in the artwork's own units, a cached curve may stray from the
/// true one. Cached meshes are drawn at any size, so it is kept fine.
const CURVE_TOLERANCE: f32 = 0.025;

/// Bitmap texture cache keyed by `asset_id`. Lives on `PlayerApp` so we
/// only upload each bitmap to the GPU once per session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FxPlacementKey {
    masked: bool,
    host_q0rg_id: u16,
    layer_id: u16,
    placement_idx: usize,
    local_frame: u16,
    width: u32,
    height: u32,
    affine_bits: [u32; 6],
}

struct FxPlacementTexture {
    texture: TextureHandle,
    crop: [u32; 4],
    blend_mode: BlendMode,
    scene_snapshot: Option<RuntimeSceneState>,
}

struct ActiveVideoTexture {
    frame_index: usize,
    texture: TextureHandle,
    bytes: usize,
    last_used: u64,
}

/// Convert sRGB-premultiplied RGBA bytes into an `egui::ColorImage` with zero
/// floating-point math.
pub(crate) fn premul_rgba_to_color_image(width: usize, height: usize, premul: &[u8]) -> ColorImage {
    let pixels: Vec<Color32> = premul
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, a]| Color32::from_rgba_premultiplied(r, g, b, a))
        .collect();
    ColorImage {
        size: [width, height],
        pixels,
    }
}

#[cfg(not(target_arch = "wasm32"))]
const Q0V_PREFETCH_MAX_FRAMES: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
const Q0V_PREFETCH_MAX_BYTES: usize = 160 * 1024 * 1024;

#[cfg(not(target_arch = "wasm32"))]
struct Q0vDecodeJob {
    media: std::sync::Arc<q0video::q0v::Q0vFile>,
    frame: usize,
    active: std::sync::Weak<std::sync::atomic::AtomicBool>,
    result: std::sync::mpsc::SyncSender<Option<ColorImage>>,
}

#[cfg(not(target_arch = "wasm32"))]
fn run_q0v_decode_job(job: Q0vDecodeJob) {
    if !job
        .active
        .upgrade()
        .is_some_and(|active| active.load(std::sync::atomic::Ordering::Relaxed))
    {
        return;
    }
    let image = job
        .media
        .decode_frame_premul_rgba(job.frame)
        .ok()
        .map(|premul| {
            premul_rgba_to_color_image(
                job.media.spec.width as usize,
                job.media.spec.height as usize,
                &premul,
            )
        });
    let _ = job.result.try_send(image);
}

#[cfg(not(target_arch = "wasm32"))]
fn q0v_png_decode_sender() -> Option<&'static std::sync::mpsc::SyncSender<Q0vDecodeJob>> {
    static SENDER: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<Q0vDecodeJob>>> =
        std::sync::OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (sender, receiver) =
                std::sync::mpsc::sync_channel::<Q0vDecodeJob>(Q0V_PREFETCH_MAX_FRAMES * 2);
            let receiver = std::sync::Arc::new(std::sync::Mutex::new(receiver));
            let workers = std::thread::available_parallelism()
                .map_or(1, |count| count.get().saturating_sub(1).clamp(1, 4));
            let mut started = 0;
            for worker in 0..workers {
                let receiver = std::sync::Arc::clone(&receiver);
                if std::thread::Builder::new()
                    .name(format!("q0player-q0v-png-{worker}"))
                    .spawn(move || loop {
                        let job = match receiver.lock() {
                            Ok(receiver) => match receiver.recv() {
                                Ok(job) => job,
                                Err(_) => break,
                            },
                            Err(_) => break,
                        };
                        run_q0v_decode_job(job);
                    })
                    .is_ok()
                {
                    started += 1;
                }
            }
            (started > 0).then_some(sender)
        })
        .as_ref()
}

#[cfg(not(target_arch = "wasm32"))]
fn q0v_gop_decode_senders() -> &'static [std::sync::mpsc::SyncSender<Q0vDecodeJob>] {
    static SENDERS: std::sync::OnceLock<Vec<std::sync::mpsc::SyncSender<Q0vDecodeJob>>> =
        std::sync::OnceLock::new();
    SENDERS
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
            let slots = q0video::h264::H264_DECODER_SLOTS;
            let desired = if cores >= 6 && slots >= 4 {
                4
            } else if cores >= 3 && slots >= 2 {
                2
            } else {
                1
            };
            let mut senders = Vec::with_capacity(desired);
            for worker in 0..desired {
                let (sender, receiver) = std::sync::mpsc::sync_channel::<Q0vDecodeJob>(32);
                if std::thread::Builder::new()
                    .name(format!("q0player-q0v-h264-{worker}"))
                    .spawn(move || {
                        while let Ok(job) = receiver.recv() {
                            run_q0v_decode_job(job);
                        }
                    })
                    .is_ok()
                {
                    senders.push(sender);
                }
            }
            senders
        })
        .as_slice()
}

#[cfg(not(target_arch = "wasm32"))]
struct Q0vPendingFrame {
    result: std::sync::mpsc::Receiver<Option<ColorImage>>,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    bytes: usize,
    cancel_on_drop: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Q0vPendingFrame {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.active
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct Q0vReadyFrame {
    image: Option<ColorImage>,
    last_used: u64,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct Q0vPrefetcher {
    pending: HashMap<(usize, usize), Q0vPendingFrame>,
    ready: HashMap<(usize, usize), Q0vReadyFrame>,
    serial: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Q0vPrefetcher {
    fn spawn() -> Self {
        Self::default()
    }

    fn look_ahead(media: &q0video::q0v::Q0vFile) -> usize {
        let Some(bytes) = u64::from(media.spec.width)
            .checked_mul(u64::from(media.spec.height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return 0;
        };
        let memory_frames = (Q0V_PREFETCH_MAX_BYTES as u64)
            .checked_div(bytes)
            .unwrap_or(0);
        let max_horizon = match media.video_codec() {
            q0video::q0v::VideoCodec::Png => 6,
            q0video::q0v::VideoCodec::H264 | q0video::q0v::VideoCodec::H264Alpha => 12,
        };
        memory_frames
            .min(max_horizon)
            .min(Q0V_PREFETCH_MAX_FRAMES as u64) as usize
    }

    fn poll(&mut self) {
        let mut complete = Vec::new();
        self.pending
            .retain(|key, pending| match pending.result.try_recv() {
                Ok(image) => {
                    complete.push((*key, image));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
            });
        for (key, image) in complete {
            self.serial = self.serial.wrapping_add(1);
            self.ready.insert(
                key,
                Q0vReadyFrame {
                    image,
                    last_used: self.serial,
                },
            );
        }
    }

    fn prune_outside_window(&mut self, source: usize, current_frame: usize, ahead: usize) {
        let max_frame = current_frame.saturating_add(ahead.saturating_add(2));
        self.pending
            .retain(|&(a, f), _| a != source || (f >= current_frame && f <= max_frame));
        self.ready
            .retain(|&(a, f), _| a != source || (f >= current_frame && f <= max_frame));
    }

    fn take_or_wait(&mut self, source: usize, frame_index: usize) -> Option<Option<ColorImage>> {
        if let Some(ready) = self.ready.remove(&(source, frame_index)) {
            return Some(ready.image);
        }
        if let Some(mut pending) = self.pending.remove(&(source, frame_index)) {
            pending.cancel_on_drop = false;
            return pending.result.recv().ok();
        }
        None
    }

    fn reserved_bytes(&self) -> usize {
        self.pending
            .values()
            .map(|frame| frame.bytes)
            .sum::<usize>()
            + self
                .ready
                .values()
                .filter_map(|frame| frame.image.as_ref())
                .map(|image| image.pixels.len() * std::mem::size_of::<Color32>())
                .sum::<usize>()
    }

    fn enqueue(
        &mut self,
        source: usize,
        frame_index: usize,
        media: &std::sync::Arc<q0video::q0v::Q0vFile>,
    ) {
        if frame_index >= media.frames.len() {
            return;
        }
        let key = (source, frame_index);
        if self.pending.contains_key(&key) || self.ready.contains_key(&key) {
            return;
        }
        let Some(bytes) = u64::from(media.spec.width)
            .checked_mul(u64::from(media.spec.height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        let Ok(bytes) = usize::try_from(bytes) else {
            return;
        };
        if bytes > Q0V_PREFETCH_MAX_BYTES {
            return;
        }
        while self.pending.len() + self.ready.len() >= Q0V_PREFETCH_MAX_FRAMES
            || self.reserved_bytes().saturating_add(bytes) > Q0V_PREFETCH_MAX_BYTES
        {
            let Some(oldest) = self
                .ready
                .iter()
                .min_by_key(|(_, frame)| frame.last_used)
                .map(|(key, _)| *key)
            else {
                return;
            };
            self.ready.remove(&oldest);
        }
        let sender = match media.video_codec() {
            q0video::q0v::VideoCodec::Png => q0v_png_decode_sender(),
            q0video::q0v::VideoCodec::H264 | q0video::q0v::VideoCodec::H264Alpha => {
                let senders = q0v_gop_decode_senders();
                if senders.is_empty() {
                    None
                } else {
                    Some(&senders[media.gop_index(frame_index) % senders.len()])
                }
            }
        };
        let Some(sender) = sender else {
            return;
        };
        let (result, receiver) = std::sync::mpsc::sync_channel(1);
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let job = Q0vDecodeJob {
            media: std::sync::Arc::clone(media),
            frame: frame_index,
            active: std::sync::Arc::downgrade(&active),
            result,
        };
        if sender.try_send(job).is_ok() {
            self.pending.insert(
                key,
                Q0vPendingFrame {
                    result: receiver,
                    active,
                    bytes,
                    cancel_on_drop: true,
                },
            );
        }
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.ready.clear();
    }
}

struct CachedAppearanceTexture {
    texture: TextureHandle,
    local_min: Vec2,
    local_size: Vec2,
}

#[derive(Default)]
pub struct TextureCache {
    by_asset_id: HashMap<u16, TextureHandle>,
    /// Raster drawings, chunk by chunk.
    raster: q0glblend::raster_tiles::RasterTextures,
    /// Immutable meshes in artwork coordinates, shared across frames.
    solid_vectors: HashMap<u16, CachedSolidVector>,
    gradient_vectors: HashMap<u16, Option<CachedGradient>>,
    /// Cached vector appearances with erase/clip masks or non-GPU halo materials.
    /// Keyed by `(asset_id, quantized_ppu, is_halo)`.
    appearance_textures: HashMap<(u16, u16, bool), CachedAppearanceTexture>,
    /// One reusable GPU texture per active q0v clip (`glTexSubImage2D`).
    by_q0v_clip: HashMap<usize, ActiveVideoTexture>,
    masked_q0rg_frames: HashMap<(u16, u16, u32, u32), TextureHandle>,
    q0v_media: HashMap<usize, std::sync::Arc<q0video::q0v::Q0vFile>>,
    #[cfg(not(target_arch = "wasm32"))]
    q0v_prefetch: Option<Q0vPrefetcher>,
    fx_placement_textures: HashMap<FxPlacementKey, FxPlacementTexture>,
    fx_serial: u64,
    index: Option<ProjectIndex>,
}

/// Where each asset, symbol and rig sits in the project, so drawing a frame
/// does not search them over and over. The player never edits a project,
/// and opening a file or scene clears this with the rest of the cache.
struct ProjectIndex {
    /// The project this was built for, by address and size.
    source: (usize, usize, usize),
    assets: HashMap<u16, usize>,
    q0rgs: HashMap<u16, usize>,
    rigs: HashMap<u16, usize>,
    contains_mask: HashMap<u16, bool>,
    q0rgs_with_layer_fx: std::collections::HashSet<u16>,
    software_layer_fx: HashMap<u16, bool>,
    uses_3d: bool,
    timelines: HashMap<(u16, u16), LayerTimeline>,
    /// Lazy local bounds per asset for tight GPU effect rects.
    asset_bounds: HashMap<u16, Option<Rect>>,
    /// Asset sizes for placing lights on instances, measured when first lit.
    bounds: Option<q0s_format::raster::RuntimeBoundsCache>,
}

struct CachedSolidVector {
    fills: Vec<CachedGradient>,
    strokes: Vec<CachedGradient>,
    stroke_paths: Vec<(Vec<Vec2>, bool)>,
}

struct CachedGradient {
    mesh: std::sync::Arc<Mesh>,
    bounds: Rect,
    inverse: Affine,
    kind: q0s_format::v2::GradientKind,
    stops: std::sync::Arc<Vec<q0s_format::v2::GradientStop>>,
}

impl CachedGradient {
    fn solid(mesh: std::sync::Arc<Mesh>) -> Self {
        let [r, g, b, a] = mesh.vertices[0].color.to_srgba_unmultiplied();
        Self {
            bounds: mesh.calc_bounds(),
            mesh,
            inverse: Affine::IDENTITY,
            kind: q0s_format::v2::GradientKind::Linear,
            stops: std::sync::Arc::new(vec![q0s_format::v2::GradientStop {
                position: 0.0,
                color: q0s_format::v2::Rgba { r, g, b, a },
            }]),
        }
    }

    fn new(vector: &q0s_format::v2::VectorAsset, appearance: &VectorAppearance) -> Option<Self> {
        let gradient = appearance.fill_gradient.as_ref()?;
        let inverse = Affine::compose(appearance.field_transform, gradient.transform).inverse()?;
        let contours: Vec<Vec<_>> = vector
            .paths
            .iter()
            .filter(|path| path.closed)
            .map(|path| {
                flatten_path_within(path, CURVE_TOLERANCE, BEZIER_SAMPLES)
                    .into_iter()
                    .map(|p| pos2(p.x, p.y))
                    .collect()
            })
            .collect();
        let fill = tessellate_complex_fill(&contours)?;
        let bounds = Rect::from_points(
            &fill
                .vertices
                .iter()
                .map(|p| pos2(p.x, p.y))
                .collect::<Vec<_>>(),
        );
        let mesh = Mesh {
            indices: fill.indices,
            vertices: fill
                .vertices
                .into_iter()
                .map(|p| Vertex {
                    pos: pos2(p.x, p.y),
                    uv: Pos2::ZERO,
                    color: Color32::WHITE,
                })
                .collect(),
            ..Default::default()
        };
        Some(Self {
            mesh: std::sync::Arc::new(mesh),
            bounds,
            inverse,
            kind: gradient.kind,
            stops: std::sync::Arc::new(gradient.stops.clone()),
        })
    }

    fn primitive(
        &self,
        affine: Affine,
        view: &StageView,
        color: q0glblend::ColorTransform,
    ) -> VectorGroupPrimitive {
        let scale = view.scale;
        VectorGroupPrimitive::Gradient {
            mesh: self.mesh.clone(),
            paint: q0glblend::GradientMeshPaint {
                transform: q0glblend::CachedMeshTransform {
                    source_origin: Pos2::ZERO,
                    target_origin: stage_to_screen(Vec2::new(affine.tx, affine.ty), view),
                    linear: [
                        affine.a11 * scale,
                        affine.a12 * scale,
                        affine.a21 * scale,
                        affine.a22 * scale,
                    ],
                    fixed_screen_offset: false,
                },
                source_bounds: self.bounds,
                gradient_inverse: [
                    self.inverse.a11,
                    self.inverse.a12,
                    self.inverse.a21,
                    self.inverse.a22,
                    self.inverse.tx,
                    self.inverse.ty,
                ],
                kind: self.kind,
                stops: self.stops.clone(),
                tint: Color32::WHITE,
                color_transform: color,
                additive: false,
            },
        }
    }
}

impl ProjectIndex {
    fn source(project: &ProjectV2) -> (usize, usize, usize) {
        (
            project.assets.as_ptr() as usize,
            project.assets.len(),
            project.q0rgs.len(),
        )
    }

    fn build(project: &ProjectV2) -> Self {
        let mut rigs = HashMap::new();
        for (i, asset) in project.assets.iter().enumerate() {
            if let Asset::Rig(rig) = asset {
                rigs.entry(rig.owner_q0rg_id).or_insert(i);
            }
        }
        let mut q0rgs_with_layer_fx = std::collections::HashSet::new();
        if project
            .layer_metadata
            .values()
            .any(|metadata| !metadata.fx.is_identity())
        {
            let mut parents: HashMap<u16, Vec<u16>> = HashMap::new();
            let mut stack = Vec::new();
            for q0rg in &project.q0rgs {
                let mut direct = false;
                for layer in &q0rg.layers {
                    if !project.layer_is_visible(q0rg.q0rg_id, layer.layer_id) {
                        continue;
                    }
                    if !project
                        .layer_metadata(q0rg.q0rg_id, layer.layer_id)
                        .fx
                        .is_identity()
                    {
                        direct = true;
                    }
                    for placement in &layer.placements {
                        if let Target::Q0rg(child_id) = placement.target {
                            parents.entry(child_id).or_default().push(q0rg.q0rg_id);
                        }
                    }
                }
                if direct && q0rgs_with_layer_fx.insert(q0rg.q0rg_id) {
                    stack.push(q0rg.q0rg_id);
                }
            }
            while let Some(id) = stack.pop() {
                if let Some(parent_ids) = parents.get(&id) {
                    for &parent_id in parent_ids {
                        if q0rgs_with_layer_fx.insert(parent_id) {
                            stack.push(parent_id);
                        }
                    }
                }
            }
        }
        Self {
            source: Self::source(project),
            assets: project
                .assets
                .iter()
                .enumerate()
                .map(|(i, asset)| (asset.id(), i))
                .rev()
                .collect(),
            q0rgs: project
                .q0rgs
                .iter()
                .enumerate()
                .map(|(i, q0rg)| (q0rg.q0rg_id, i))
                .rev()
                .collect(),
            rigs,
            contains_mask: HashMap::new(),
            q0rgs_with_layer_fx,
            software_layer_fx: HashMap::new(),
            uses_3d: q0s_format::three::frame::project_uses_3d(project),
            timelines: HashMap::new(),
            asset_bounds: HashMap::new(),
            bounds: None,
        }
    }
}

impl TextureCache {
    #[cfg(test)]
    pub(crate) fn debug_fx_and_mask_counts(&self) -> (usize, usize) {
        (
            self.fx_placement_textures.len(),
            self.masked_q0rg_frames.len(),
        )
    }

    fn index(&mut self, project: &ProjectV2) -> &mut ProjectIndex {
        let source = ProjectIndex::source(project);
        if self
            .index
            .as_ref()
            .is_none_or(|index| index.source != source)
        {
            self.index = Some(ProjectIndex::build(project));
        }
        self.index.as_mut().expect("index was just built")
    }
}

fn find_asset<'p>(project: &'p ProjectV2, cache: &mut TextureCache, id: u16) -> Option<&'p Asset> {
    let i = *cache.index(project).assets.get(&id)?;
    project.assets.get(i).filter(|asset| asset.id() == id)
}

fn find_q0rg<'p>(
    project: &'p ProjectV2,
    cache: &mut TextureCache,
    id: u16,
) -> Option<&'p q0s_format::v2::Q0rg> {
    let i = *cache.index(project).q0rgs.get(&id)?;
    project.q0rgs.get(i).filter(|q0rg| q0rg.q0rg_id == id)
}

fn resolve_child_frame(
    project: &ProjectV2,
    cache: &mut TextureCache,
    child_id: u16,
    parent_frame: u16,
    placement_frame: u16,
    playback: q0s_format::v2::Q0rgPlayback,
) -> u16 {
    let frame_count = find_q0rg(project, cache, child_id)
        .map(|q| q.frame_count)
        .unwrap_or(1);
    playback.resolve(parent_frame, placement_frame, frame_count)
}

/// What `layer` of `q0rg_id` shows at `frame`.
fn active_states(
    project: &ProjectV2,
    cache: &mut TextureCache,
    q0rg_id: u16,
    layer: &q0s_format::v2::Layer,
    frame: u16,
) -> Vec<ActivePlacementState> {
    let timeline = cache
        .index(project)
        .timelines
        .entry((q0rg_id, layer.layer_id))
        .or_insert_with(|| LayerTimeline::new(layer));
    active_placement_states_with(layer, frame, timeline)
}

fn frame_lighting(
    project: &ProjectV2,
    cache: &mut TextureCache,
    q0rg_id: u16,
    frame: u16,
    scene_state: &RuntimeSceneState,
) -> Option<q0s_format::lighting::FrameLighting> {
    scene_state
        .lighting
        .as_ref()
        .unwrap_or(&project.runtime.lighting)
        .setup(q0rg_id)?;
    let bounds = cache
        .index(project)
        .bounds
        .get_or_insert_with(|| q0s_format::raster::RuntimeBoundsCache::new(project));
    q0s_format::raster::frame_lighting_with(project, q0rg_id, frame, scene_state, Some(bounds))
}

fn find_rig<'p>(
    project: &'p ProjectV2,
    cache: &mut TextureCache,
    q0rg_id: u16,
) -> Option<&'p q0s_format::v2::RigAsset> {
    let i = *cache.index(project).rigs.get(&q0rg_id)?;
    match project.assets.get(i) {
        Some(Asset::Rig(rig)) if rig.owner_q0rg_id == q0rg_id => Some(rig),
        _ => None,
    }
}

impl TextureCache {
    /// What the cache holds, for the performance log.
    pub fn summary(&self) -> String {
        let meshes: usize = self
            .solid_vectors
            .values()
            .map(|entry| entry.fills.len() + entry.strokes.len())
            .sum();
        let vertices: usize = self
            .solid_vectors
            .values()
            .flat_map(|entry| entry.fills.iter().chain(entry.strokes.iter()))
            .map(|paint| paint.mesh.vertices.len())
            .sum();
        let video_bytes: usize = self.by_q0v_clip.values().map(|frame| frame.bytes).sum();
        format!(
            "bitmaps={} vectors={} vector_meshes={} vector_vertices={} video_frames={} video_mb={:.1} cpu_masked_frames={} fx_textures={} indexed={}",
            self.by_asset_id.len(),
            self.solid_vectors.len(),
            meshes,
            vertices,
            self.by_q0v_clip.len(),
            video_bytes as f64 / (1024.0 * 1024.0),
            self.masked_q0rg_frames.len(),
            self.fx_placement_textures.len(),
            self.index.is_some(),
        )
    }

    pub fn invalidate(&mut self) {
        self.by_asset_id.clear();
        self.solid_vectors.clear();
        self.gradient_vectors.clear();
        self.appearance_textures.clear();
        self.by_q0v_clip.clear();
        self.masked_q0rg_frames.clear();
        self.q0v_media.clear();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(prefetch) = self.q0v_prefetch.as_mut() {
            prefetch.clear();
        }
        self.fx_placement_textures.clear();
        self.index = None;
    }
}

struct StageView {
    /// Top-left of the stage rectangle in screen pixels.
    origin: Pos2,
    /// pixels-per-stage-unit (square pixels).
    scale: f32,
}

/// Paint one frame of a v2 movie into `target_rect`. The stage is
/// content-aspect-fit inside the rect (letterboxed / pillarboxed), so
/// shapes never warp when the host window does.
///
/// `white_stage_bg` paints a solid white rect under the stage before any
/// movie shapes go down — useful on dark themes where transparent /
/// unfilled regions otherwise blend into the panel and disappear.
#[allow(clippy::too_many_arguments)]
pub fn paint_v2_frame(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    target_rect: Rect,
    cache: &mut TextureCache,
    white_stage_bg: bool,
) {
    paint_v2_frame_with_rig_overrides(
        painter,
        ctx,
        project,
        q0rg_id,
        frame,
        target_rect,
        cache,
        white_stage_bg,
        &q0s_format::rig::RigRuntimeOverrides::new(),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn paint_v2_frame_with_rig_overrides(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    target_rect: Rect,
    cache: &mut TextureCache,
    white_stage_bg: bool,
    rig_overrides: &q0s_format::rig::RigRuntimeOverrides,
) {
    paint_v2_frame_with_runtime_overrides(
        painter,
        ctx,
        project,
        q0rg_id,
        frame,
        target_rect,
        cache,
        white_stage_bg,
        rig_overrides,
        &RuntimeSceneState::new(),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn paint_v2_frame_with_runtime_overrides(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    target_rect: Rect,
    cache: &mut TextureCache,
    white_stage_bg: bool,
    rig_overrides: &q0s_format::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) {
    let stage_w = project.meta.stage_width.max(1) as f32;
    let stage_h = project.meta.stage_height.max(1) as f32;
    let scale = (target_rect.width() / stage_w)
        .min(target_rect.height() / stage_h)
        .max(0.001);
    let drawn = egui::vec2(stage_w * scale, stage_h * scale);
    let origin = pos2(
        target_rect.center().x - drawn.x * 0.5,
        target_rect.center().y - drawn.y * 0.5,
    );
    // A player shows the stage only, as Flash does: artwork parked beside it
    // stays out of view.
    let clipped = painter.with_clip_rect(
        painter
            .clip_rect()
            .intersect(Rect::from_min_size(origin, drawn)),
    );
    let painter = &clipped;
    if white_stage_bg {
        let stage_rect = Rect::from_min_size(origin, drawn);
        let bg = project.meta.background_color;
        painter.rect_filled(
            stage_rect,
            0.0,
            Color32::from_rgba_unmultiplied(bg.r, bg.g, bg.b, 255),
        );
    }
    let view = StageView { origin, scale };
    // Masks and layer effects run on the GPU like the editor does. Rasterizing
    // the whole frame on the CPU is only a fallback for effects the active GPU
    // backend cannot render (e.g. mask-layer filters, or shadows/outlines on WebGL).
    let software_layer_fx = {
        let index = cache.index(project);
        *index.software_layer_fx.entry(q0rg_id).or_insert_with(|| {
            if q0s_format::raster::q0rg_needs_software_layer_fx(project, q0rg_id) {
                return true;
            }
            if q0glblend::GPU_LAYER_OPACITY {
                return false;
            }
            q0rg_has_unsupported_gpu_layer_fx(project, q0rg_id)
        })
    };
    let cpu_masks = software_layer_fx
        || !cache.index(project).rigs.is_empty()
            && q0rg_contains_mask(project, q0rg_id, cache)
            && !gpu_masks_supported(
                project,
                q0rg_id,
                frame,
                authored_root_affine(project, q0rg_id, frame),
                0,
                cache,
                scene_state,
            );
    if cpu_masks {
        let stage_rect = Rect::from_min_size(origin, drawn);
        let (width, height) = fx_raster_size(stage_rect, ctx);
        let key = (q0rg_id, frame, width, height);
        let can_reuse = rig_overrides.is_empty() && scene_state.is_empty();
        if !can_reuse || !cache.masked_q0rg_frames.contains_key(&key) {
            if !can_reuse {
                cache.masked_q0rg_frames.clear();
            } else if cache.masked_q0rg_frames.len() >= 3 {
                if let Some(oldest) = cache
                    .masked_q0rg_frames
                    .keys()
                    .copied()
                    .max_by_key(|cached| cached.1.abs_diff(frame))
                {
                    cache.masked_q0rg_frames.remove(&oldest);
                }
            }
            let rgba = q0s_format::raster::rasterize_q0rg_frame_with_runtime_state(
                project,
                q0rg_id,
                frame,
                width,
                height,
                1,
                [0, 0, 0, 0],
                rig_overrides,
                scene_state,
            );
            let image =
                ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
            let texture = ctx.load_texture(
                format!("masked-player-q0rg-{q0rg_id}-frame-{frame}"),
                image,
                TextureOptions::LINEAR,
            );
            cache.masked_q0rg_frames.insert(key, texture);
        }
        if let Some(texture) = cache.masked_q0rg_frames.get(&key) {
            painter.image(
                texture.id(),
                stage_rect,
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    } else {
        let root = authored_root_affine(project, q0rg_id, frame);
        let mut three = if cache.index(project).uses_3d || q0glblend::free_view().is_some() {
            q0glblend::Stage3d::new(
                project,
                q0rg_id,
                frame,
                root,
                Affine {
                    a11: view.scale,
                    a12: 0.0,
                    a21: 0.0,
                    a22: view.scale,
                    tx: view.origin.x,
                    ty: view.origin.y,
                },
                scene_state,
            )
        } else {
            q0glblend::Stage3d::OFF
        };
        let mut batch = GradientBatch::default();
        paint_q0rg(
            painter,
            ctx,
            project,
            q0rg_id,
            frame,
            root,
            &view,
            0,
            cache,
            rig_overrides,
            scene_state,
            q0glblend::ColorTransform::default(),
            &mut three,
            &mut batch,
        );
        batch.flush(painter);
        three.flush(painter);
    }
}

fn q0rg_has_unsupported_gpu_layer_fx(project: &ProjectV2, q0rg_id: u16) -> bool {
    let mut visited = std::collections::HashSet::new();
    let mut pending = vec![q0rg_id];
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(q0rg) = project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == id) {
            for layer in &q0rg.layers {
                if !project.layer_is_visible(id, layer.layer_id) {
                    continue;
                }
                let meta = project.layer_metadata(id, layer.layer_id);
                if !meta.fx.is_identity() && !q0glblend::supports_gpu_group_fx(meta.fx.visual()) {
                    return true;
                }
                for placement in &layer.placements {
                    if let Target::Q0rg(child) = placement.target {
                        pending.push(child);
                    }
                }
            }
        }
    }
    false
}

fn q0rg_contains_mask(project: &ProjectV2, q0rg_id: u16, cache: &mut TextureCache) -> bool {
    if let Some(known) = cache.index(project).contains_mask.get(&q0rg_id) {
        return *known;
    }
    let found = q0rg_contains_mask_inner(
        project,
        q0rg_id,
        &mut std::collections::HashSet::new(),
        0,
        cache,
    );
    cache.index(project).contains_mask.insert(q0rg_id, found);
    found
}

fn q0rg_contains_mask_inner(
    project: &ProjectV2,
    q0rg_id: u16,
    visited: &mut std::collections::HashSet<u16>,
    depth: u8,
    cache: &mut TextureCache,
) -> bool {
    if depth > Q0RG_RECURSION_LIMIT || !visited.insert(q0rg_id) {
        return false;
    }
    let Some(q0rg) = find_q0rg(project, cache, q0rg_id) else {
        return false;
    };
    q0rg.layers.iter().any(|layer| {
        project.layer_metadata(q0rg_id, layer.layer_id).kind == q0s_format::v2::LayerKind::Mask
            || layer
                .placements
                .iter()
                .any(|placement| match placement.target {
                    Target::Q0rg(child_id) => {
                        q0rg_contains_mask_inner(project, child_id, visited, depth + 1, cache)
                    }
                    Target::Asset(_) => false,
                })
    })
}

fn authored_root_affine(project: &ProjectV2, q0rg_id: u16, frame: u16) -> Affine {
    if project.camera_on(q0rg_id) {
        project.camera_affine_in(q0rg_id, frame)
    } else {
        Affine::IDENTITY
    }
}

fn fx_raster_size(stage_rect: Rect, ctx: &Context) -> (u32, u32) {
    let pixels_per_point = ctx.pixels_per_point().clamp(1.0, 2.0);
    let mut width = (stage_rect.width().max(1.0) * pixels_per_point).ceil();
    let mut height = (stage_rect.height().max(1.0) * pixels_per_point).ceil();
    let dimension_scale = (3072.0 / width.max(height)).min(1.0);
    width *= dimension_scale;
    height *= dimension_scale;
    let pixels = width * height;
    if pixels > 6_000_000.0 {
        let scale = (6_000_000.0 / pixels).sqrt();
        width *= scale;
        height *= scale;
    }
    (
        width.max(1.0).round() as u32,
        height.max(1.0).round() as u32,
    )
}

fn affine_bits(affine: Affine) -> [u32; 6] {
    [
        affine.a11.to_bits(),
        affine.a12.to_bits(),
        affine.a21.to_bits(),
        affine.a22.to_bits(),
        affine.tx.to_bits(),
        affine.ty.to_bits(),
    ]
}

/// Whether a vector can be drawn from its cached meshes: plain colour or
/// gradient fills, without materials or erasing.
/// Note: `material_source` is only consulted by non-`Solid` materials (such as
/// `SoftHalo`); a `Solid` vector with a frozen `material_source` (e.g. after
/// symbol conversion) still renders purely through its own paths and gradient.
fn solid_appearance(appearance: Option<&VectorAppearance>) -> bool {
    appearance.is_none_or(|appearance| {
        matches!(appearance.material, q0s_format::v2::VectorMaterial::Solid)
            && appearance.erase_mask.is_empty()
            && appearance.clip_mask.is_empty()
    })
}

fn similarity(affine: Affine) -> bool {
    let x = affine.a11 * affine.a11 + affine.a21 * affine.a21;
    let y = affine.a12 * affine.a12 + affine.a22 * affine.a22;
    let dot = affine.a11 * affine.a12 + affine.a21 * affine.a22;
    let tolerance = x.max(y).max(1e-12) * 1e-5;
    (x - y).abs() <= tolerance && dot.abs() <= tolerance
}

fn local_solid_meshes(
    vector: &q0s_format::v2::VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> Vec<std::sync::Arc<Mesh>> {
    let paths: Vec<_> = vector
        .paths
        .iter()
        .map(|path| {
            let mut points: Vec<_> = flatten_path_within(path, CURVE_TOLERANCE, BEZIER_SAMPLES)
                .into_iter()
                .map(|point| pos2(point.x, point.y))
                .collect();
            if path.closed {
                drop_duplicate_closing_point_pos2(&mut points);
            }
            (points, path.closed)
        })
        .collect();
    let mut meshes = Vec::new();
    if let Some(color) = vector
        .fill
        .filter(|_| appearance.is_none_or(|a| a.fill_gradient.is_none()))
    {
        let contours = paths
            .iter()
            .filter(|(_, closed)| *closed)
            .map(|(points, _)| points.clone())
            .collect::<Vec<_>>();
        if let Some(buffers) = tessellate_complex_fill(&contours) {
            let mesh = Mesh {
                indices: buffers.indices,
                vertices: buffers
                    .vertices
                    .into_iter()
                    .map(|point| Vertex {
                        pos: pos2(point.x, point.y),
                        uv: Pos2::ZERO,
                        color: rgba_to_color32(color),
                    })
                    .collect(),
                ..Default::default()
            };
            meshes.push(std::sync::Arc::new(mesh));
        }
    }
    if let Some(stroke) = vector.stroke {
        for (points, closed) in &paths {
            if let Some(mesh) = styled_stroke_mesh(
                points,
                stroke.width,
                *closed,
                rgba_to_color32(stroke.color),
                stroke.cap,
                stroke.join,
            ) {
                meshes.push(std::sync::Arc::new(mesh));
            }
            if !closed
                && points.len() >= 2
                && matches!(stroke.cap, q0s_format::geom::CapShape::Round)
            {
                for center in [points[0], *points.last().unwrap()] {
                    let points = (0..32)
                        .map(|i| {
                            let angle = i as f32 * std::f32::consts::TAU / 32.;
                            pos2(
                                center.x + angle.cos() * stroke.width * 0.5,
                                center.y + angle.sin() * stroke.width * 0.5,
                            )
                        })
                        .collect::<Vec<_>>();
                    if let Some(buffers) = tessellate_complex_fill(&[points]) {
                        let mesh = Mesh {
                            indices: buffers.indices,
                            vertices: buffers
                                .vertices
                                .into_iter()
                                .map(|point| Vertex {
                                    pos: pos2(point.x, point.y),
                                    uv: Pos2::ZERO,
                                    color: rgba_to_color32(stroke.color),
                                })
                                .collect(),
                            ..Default::default()
                        };
                        meshes.push(std::sync::Arc::new(mesh));
                    }
                }
            }
        }
    }
    meshes
}

fn append_round_caps(mesh: &mut Mesh, points: &[Pos2], width: f32, color: Color32) {
    if points.len() < 2 || width <= 0.0 {
        return;
    }
    let r = width * 0.5;
    const SEGMENTS: u32 = 24;
    for center in [points[0], *points.last().unwrap()] {
        let center_idx = mesh.vertices.len() as u32;
        mesh.vertices.push(Vertex {
            pos: center,
            uv: Pos2::ZERO,
            color,
        });
        for i in 0..SEGMENTS {
            let angle = i as f32 * std::f32::consts::TAU / SEGMENTS as f32;
            mesh.vertices.push(Vertex {
                pos: pos2(center.x + angle.cos() * r, center.y + angle.sin() * r),
                uv: Pos2::ZERO,
                color,
            });
        }
        for i in 0..SEGMENTS {
            let next = (i + 1) % SEGMENTS;
            mesh.indices.push(center_idx);
            mesh.indices.push(center_idx + 1 + i);
            mesh.indices.push(center_idx + 1 + next);
        }
    }
}

fn build_cached_solid_vector(
    vector: &q0s_format::v2::VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> CachedSolidVector {
    let paths: Vec<_> = vector
        .paths
        .iter()
        .map(|path| {
            let mut points: Vec<_> = flatten_path_within(path, CURVE_TOLERANCE, BEZIER_SAMPLES)
                .into_iter()
                .map(|point| pos2(point.x, point.y))
                .collect();
            if path.closed {
                drop_duplicate_closing_point_pos2(&mut points);
            }
            (points, path.closed)
        })
        .collect();
    let mut fills = Vec::new();
    if let Some(color) = vector
        .fill
        .filter(|_| appearance.is_none_or(|a| a.fill_gradient.is_none()))
    {
        let contours = paths
            .iter()
            .filter(|(_, closed)| *closed)
            .map(|(points, _)| points.clone())
            .collect::<Vec<_>>();
        if let Some(buffers) = tessellate_complex_fill(&contours) {
            let mesh = Mesh {
                indices: buffers.indices,
                vertices: buffers
                    .vertices
                    .into_iter()
                    .map(|point| Vertex {
                        pos: pos2(point.x, point.y),
                        uv: Pos2::ZERO,
                        color: rgba_to_color32(color),
                    })
                    .collect(),
                ..Default::default()
            };
            if !mesh.vertices.is_empty() {
                fills.push(CachedGradient::solid(std::sync::Arc::new(mesh)));
            }
        }
    }
    let mut strokes = Vec::new();
    let mut stroke_paths = Vec::new();
    if let Some(stroke) = vector.stroke {
        let stroke_color = rgba_to_color32(stroke.color);
        let mut combined_stroke = Mesh::default();
        for (points, closed) in &paths {
            if points.len() >= 2 {
                stroke_paths.push((
                    points.iter().map(|p| Vec2::new(p.x, p.y)).collect(),
                    *closed,
                ));
            }
            if let Some(mesh) = styled_stroke_mesh(
                points,
                stroke.width,
                *closed,
                stroke_color,
                stroke.cap,
                stroke.join,
            ) {
                let base = combined_stroke.vertices.len() as u32;
                combined_stroke.vertices.extend_from_slice(&mesh.vertices);
                combined_stroke
                    .indices
                    .extend(mesh.indices.iter().map(|&idx| idx + base));
            }
            if !closed
                && points.len() >= 2
                && matches!(stroke.cap, q0s_format::geom::CapShape::Round)
            {
                append_round_caps(&mut combined_stroke, points, stroke.width, stroke_color);
            }
        }
        if !combined_stroke.vertices.is_empty() && !combined_stroke.indices.is_empty() {
            strokes.push(CachedGradient::solid(std::sync::Arc::new(combined_stroke)));
        }
    }
    CachedSolidVector {
        fills,
        strokes,
        stroke_paths,
    }
}

/// Emit cached solid meshes through the unified GPU batch (`GradientBatch`),
/// mirroring `q0editor`'s `VectorMeshBatch`: triangles stay resident in GPU
/// VBOs across frames, with zero per-frame CPU vertex cloning/transforms and
/// no batch-breaking transitions between small and large vector shapes.
fn transform_cached_solid(
    source: &CachedGradient,
    transform: Affine,
    view: &StageView,
    color: q0glblend::ColorTransform,
) -> VectorGroupPrimitive {
    source.primitive(transform, view, color)
}

fn vector_primitives(
    vector: &q0s_format::v2::VectorAsset,
    appearance: Option<&VectorAppearance>,
    transform: Affine,
    view: &StageView,
    cache: &mut TextureCache,
    color: q0glblend::ColorTransform,
) -> Vec<VectorGroupPrimitive> {
    let gradient = gradient_primitive(vector, appearance, transform, view, cache, color);
    let cached = cache
        .solid_vectors
        .entry(vector.asset_id)
        .or_insert_with(|| build_cached_solid_vector(vector, appearance));
    let mut out = Vec::with_capacity(
        usize::from(gradient.is_some()) + cached.fills.len() + cached.strokes.len(),
    );
    if let Some(gradient) = gradient {
        out.push(gradient);
    }
    for source in &cached.fills {
        out.push(transform_cached_solid(source, transform, view, color));
    }
    if vector.stroke.is_none() || similarity(transform) {
        for source in &cached.strokes {
            out.push(transform_cached_solid(source, transform, view, color));
        }
    } else if let Some(stroke) = vector.stroke {
        let width = stroke.width * transform.uniform_scale() * view.scale;
        if width > 0.0 {
            let stroke_color = color.apply(rgba_to_color32(stroke.color));
            for (polyline_local, closed) in &cached.stroke_paths {
                let polyline_screen: Vec<Pos2> = polyline_local
                    .iter()
                    .map(|p| stage_to_screen(transform.apply(*p), view))
                    .collect();
                if let Some(mut mesh) = styled_stroke_mesh(
                    &polyline_screen,
                    width,
                    *closed,
                    stroke_color,
                    stroke.cap,
                    stroke.join,
                ) {
                    if !*closed && matches!(stroke.cap, q0s_format::geom::CapShape::Round) {
                        append_round_caps(&mut mesh, &polyline_screen, width, stroke_color);
                    }
                    out.push(VectorGroupPrimitive::Solid(mesh));
                }
            }
        }
    }
    out
}

fn gradient_primitive(
    vector: &q0s_format::v2::VectorAsset,
    appearance: Option<&VectorAppearance>,
    transform: Affine,
    view: &StageView,
    cache: &mut TextureCache,
    color: q0glblend::ColorTransform,
) -> Option<VectorGroupPrimitive> {
    appearance
        .filter(|a| a.fill_gradient.is_some())
        .and_then(|appearance| {
            cache
                .gradient_vectors
                .entry(vector.asset_id)
                .or_insert_with(|| CachedGradient::new(vector, appearance))
                .as_ref()
                .map(|gradient| gradient.primitive(transform, view, color))
        })
}

#[cfg(test)]
thread_local! {
    static FLUSHED_RUN_BOUNDS: std::cell::RefCell<Vec<Rect>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct GradientBatch {
    items: Vec<(std::sync::Arc<Mesh>, q0glblend::GradientMeshPaint)>,
}

impl GradientBatch {
    fn push(&mut self, mesh: std::sync::Arc<Mesh>, paint: q0glblend::GradientMeshPaint) {
        self.items.push((mesh, paint));
    }

    fn flush(&mut self, painter: &Painter) {
        if !self.items.is_empty() {
            #[cfg(test)]
            FLUSHED_RUN_BOUNDS.with(|bounds| {
                bounds
                    .borrow_mut()
                    .extend(self.items.iter().map(|(mesh, paint)| {
                        let t = paint.transform;
                        let mut rect = Rect::NOTHING;
                        for vertex in &mesh.vertices {
                            let d = vertex.pos - t.source_origin;
                            rect.extend_with(pos2(
                                t.target_origin.x + t.linear[0] * d.x + t.linear[1] * d.y,
                                t.target_origin.y + t.linear[2] * d.x + t.linear[3] * d.y,
                            ));
                        }
                        rect
                    }));
            });
            q0glblend::paint_gradient_mesh_run(painter, std::mem::take(&mut self.items));
        }
    }
}

fn paint_primitive(painter: &Painter, batch: &mut GradientBatch, primitive: VectorGroupPrimitive) {
    match primitive {
        VectorGroupPrimitive::Solid(mesh) => {
            batch.flush(painter);
            painter.add(Shape::Mesh(mesh));
        }
        VectorGroupPrimitive::Gradient { mesh, paint } => {
            batch.push(mesh, paint);
        }
        VectorGroupPrimitive::Textured {
            mesh,
            color_transform,
        } => {
            batch.flush(painter);
            q0glblend::paint_mesh_color(painter, mesh.as_ref().clone(), color_transform);
        }
    }
}

fn asset_local_bounds(
    project: &ProjectV2,
    cache: &mut TextureCache,
    asset_id: u16,
) -> Option<Rect> {
    if let Some(&cached) = cache.index(project).asset_bounds.get(&asset_id) {
        return cached;
    }
    let bounds = find_asset(project, cache, asset_id).and_then(|asset| match asset {
        Asset::Vector(vector) => {
            if project
                .asset_appearances
                .get(&asset_id)
                .is_some_and(|app| !solid_appearance(Some(app)))
            {
                return None;
            }
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            let mut include = |p: Vec2| {
                if p.x.is_finite() && p.y.is_finite() {
                    min_x = min_x.min(p.x);
                    min_y = min_y.min(p.y);
                    max_x = max_x.max(p.x);
                    max_y = max_y.max(p.y);
                }
            };
            for path in &vector.paths {
                for anchor in &path.anchors {
                    include(anchor.point);
                    if let Some(h) = anchor.in_handle {
                        include(h);
                    }
                    if let Some(h) = anchor.out_handle {
                        include(h);
                    }
                }
            }
            if min_x <= max_x && min_y <= max_y {
                let pad = vector
                    .stroke
                    .map_or(0.0, |stroke| stroke.width.max(0.0) * 1.5 + 1.0);
                Some(Rect::from_min_max(
                    pos2(min_x - pad, min_y - pad),
                    pos2(max_x + pad, max_y + pad),
                ))
            } else {
                None
            }
        }
        Asset::Bitmap(bitmap) => Some(Rect::from_min_max(
            Pos2::ZERO,
            pos2(f32::from(bitmap.width), f32::from(bitmap.height)),
        )),
        Asset::Raster(raster) => raster.tile_bounds().map(|rect| {
            Rect::from_min_max(
                pos2(rect.x0 as f32, rect.y0 as f32),
                pos2(rect.x1 as f32, rect.y1 as f32),
            )
        }),
        Asset::Q0v(video) => {
            let source = std::sync::Arc::as_ptr(&video.bytes) as usize;
            if let std::collections::hash_map::Entry::Vacant(entry) = cache.q0v_media.entry(source)
            {
                let media =
                    q0video::q0v::Q0vFile::parse_shared(std::sync::Arc::clone(&video.bytes))
                        .ok()?;
                entry.insert(std::sync::Arc::new(media));
            }
            let media = cache.q0v_media.get(&source)?;
            Some(Rect::from_min_max(
                Pos2::ZERO,
                pos2(media.spec.width as f32, media.spec.height as f32),
            ))
        }
        Asset::Rig(_) | Asset::Model(_) => None,
    });
    cache.index(project).asset_bounds.insert(asset_id, bounds);
    bounds
}

fn transform_rect_to_screen(local: Rect, transform: Affine, view: &StageView) -> Option<Rect> {
    let corners = [
        Vec2::new(local.left(), local.top()),
        Vec2::new(local.right(), local.top()),
        Vec2::new(local.right(), local.bottom()),
        Vec2::new(local.left(), local.bottom()),
    ]
    .map(|point| stage_to_screen(transform.apply(point), view));
    if corners.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
        return None;
    }
    Some(Rect::from_points(&corners).expand(2.0))
}

fn expand_rect_for_fx(rect: Rect, fx: PlacementFx, scale: f32) -> Rect {
    let scale = scale.abs();
    let mut pad_left = 2.0_f32;
    let mut pad_right = 2.0_f32;
    let mut pad_top = 2.0_f32;
    let mut pad_bottom = 2.0_f32;
    if let Some(blur) = fx.blur {
        let bx = blur.radius_x.max(0.0) * scale + 2.0;
        let by = blur.radius_y.max(0.0) * scale + 2.0;
        pad_left = pad_left.max(bx);
        pad_right = pad_right.max(bx);
        pad_top = pad_top.max(by);
        pad_bottom = pad_bottom.max(by);
    }
    if let Some(glow) = fx.glow.filter(|g| g.strength > 1.0e-6 && g.color.a > 0) {
        let gx = glow.radius_x.max(0.0) * scale + 2.0;
        let gy = glow.radius_y.max(0.0) * scale + 2.0;
        pad_left = pad_left.max(gx);
        pad_right = pad_right.max(gx);
        pad_top = pad_top.max(gy);
        pad_bottom = pad_bottom.max(gy);
    }
    if let Some(shadow) = fx.shadow.filter(|s| s.strength > 1.0e-6 && s.color.a > 0) {
        let r = shadow.blur_radius.max(0.0) * scale + 2.0;
        let ox = shadow.offset_x * scale;
        let oy = shadow.offset_y * scale;
        pad_left = pad_left.max(r + (-ox).max(0.0));
        pad_right = pad_right.max(r + ox.max(0.0));
        pad_top = pad_top.max(r + (-oy).max(0.0));
        pad_bottom = pad_bottom.max(r + oy.max(0.0));
    }
    if let Some(outline) = fx.outline.filter(|o| o.width > 0.0 && o.color.a > 0) {
        let o = outline.width.max(0.0) + 2.0;
        pad_left = pad_left.max(o);
        pad_right = pad_right.max(o);
        pad_top = pad_top.max(o);
        pad_bottom = pad_bottom.max(o);
    }
    Rect::from_min_max(
        pos2(rect.min.x - pad_left, rect.min.y - pad_top),
        pos2(rect.max.x + pad_right, rect.max.y + pad_bottom),
    )
}

fn parenting_pose(
    project: &ProjectV2,
    q0rg_id: u16,
    local_frame: u16,
    rig_pose: Option<q0s_format::rig::RigPose>,
) -> Option<q0s_format::rig::RigPose> {
    if project.runtime.layer_parents.is_empty() {
        return rig_pose;
    }
    q0s_format::parenting::merge_into(project, q0rg_id, local_frame, rig_pose)
}

#[allow(clippy::too_many_arguments)]
fn target_screen_bounds_with_fx(
    project: &ProjectV2,
    cache: &mut TextureCache,
    target: Target,
    child_frame: Option<u16>,
    transform: Affine,
    fx: PlacementFx,
    view: &StageView,
    scene: &RuntimeSceneState,
    depth: u8,
) -> Option<Rect> {
    if depth > Q0RG_RECURSION_LIMIT || fx.three.is_some() {
        return None;
    }
    let raw = match target {
        Target::Asset(asset_id) => {
            let local = asset_local_bounds(project, cache, asset_id)?;
            transform_rect_to_screen(local, transform, view)?
        }
        Target::Q0rg(q0rg_id) => {
            if find_rig(project, cache, q0rg_id).is_some() {
                return None;
            }
            let q = find_q0rg(project, cache, q0rg_id)?;
            let local_frame = child_frame.unwrap_or(0) % q.frame_count.max(1);
            let pose = parenting_pose(project, q0rg_id, local_frame, None);
            let mut combined: Option<Rect> = None;
            for layer in &q.layers {
                let look = scene.layer_look(project, q0rg_id, layer.layer_id);
                if !look.visible
                    || look.alpha <= 0.0
                    || is_mask_layer(project, q0rg_id, layer.layer_id)
                {
                    continue;
                }
                let layer_parent = look.shift(transform);
                let active = active_states(project, cache, q0rg_id, layer, local_frame);
                if active
                    .iter()
                    .any(|st| layer.placements[st.index].tween.is_shape())
                {
                    return None;
                }
                for st in active {
                    if st.fx.opacity <= 1.0e-6 {
                        continue;
                    }
                    let placement = &layer.placements[st.index];
                    let authored = pose
                        .as_ref()
                        .and_then(|pose| pose.binding_transform(placement.instance_id))
                        .unwrap_or_else(|| Affine::from_transform(st.transform));
                    let key = InstanceKey::new(q0rg_id, placement.instance_id);
                    let child_affine =
                        Affine::compose(layer_parent, scene.effective_affine(key, authored));
                    let (next_frame, next_scene) = match placement.target {
                        Target::Q0rg(cid) if cid != q0rg_id => {
                            let fb = resolve_child_frame(
                                project,
                                cache,
                                cid,
                                local_frame,
                                st.playback_start_frame,
                                st.fx.q0rg_playback,
                            );
                            let (cf, cs) = scene.child_context(key, fb);
                            (Some(cf), cs)
                        }
                        Target::Asset(_) => (None, scene),
                        Target::Q0rg(_) => continue,
                    };
                    let rect = target_screen_bounds_with_fx(
                        project,
                        cache,
                        placement.target,
                        next_frame,
                        child_affine,
                        st.fx,
                        view,
                        next_scene,
                        depth + 1,
                    )?;
                    combined = Some(match combined {
                        Some(existing) => existing.union(rect),
                        None => rect,
                    });
                }
            }
            combined?
        }
    };
    let scale = transform.uniform_scale().abs() * view.scale.abs();
    Some(expand_rect_for_fx(raw, fx, scale))
}

#[allow(clippy::too_many_arguments)]
fn layer_screen_bounds_with_fx(
    project: &ProjectV2,
    cache: &mut TextureCache,
    q0rg_id: u16,
    layer: &q0s_format::v2::Layer,
    active: &[ActivePlacementState],
    local_frame: u16,
    pose: Option<&q0s_format::rig::RigPose>,
    parent: Affine,
    layer_fx: PlacementFx,
    view: &StageView,
    scene: &RuntimeSceneState,
    depth: u8,
) -> Option<Rect> {
    if active.is_empty()
        || active
            .iter()
            .any(|st| layer.placements[st.index].tween.is_shape())
    {
        return None;
    }
    let mut combined: Option<Rect> = None;
    for st in active {
        if st.fx.opacity <= 1.0e-6 {
            continue;
        }
        let placement = &layer.placements[st.index];
        let authored = pose
            .as_ref()
            .and_then(|pose| pose.binding_transform(placement.instance_id))
            .unwrap_or_else(|| Affine::from_transform(st.transform));
        let key = InstanceKey::new(q0rg_id, placement.instance_id);
        let composed = Affine::compose(parent, scene.effective_affine(key, authored));
        let (child_frame, child_scene) = match placement.target {
            Target::Q0rg(cid) if cid != q0rg_id => {
                let fb = resolve_child_frame(
                    project,
                    cache,
                    cid,
                    local_frame,
                    st.playback_start_frame,
                    st.fx.q0rg_playback,
                );
                let (cf, cs) = scene.child_context(key, fb);
                (Some(cf), cs)
            }
            Target::Asset(_) => (None, scene),
            Target::Q0rg(_) => continue,
        };
        let rect = target_screen_bounds_with_fx(
            project,
            cache,
            placement.target,
            child_frame,
            composed,
            st.fx,
            view,
            child_scene,
            depth + 1,
        )?;
        combined = Some(match combined {
            Some(existing) => existing.union(rect),
            None => rect,
        });
    }
    let scale = parent.uniform_scale().abs() * view.scale.abs();
    combined.map(|rect| expand_rect_for_fx(rect, layer_fx, scale))
}

fn active_morph(
    project: &ProjectV2,
    layer: &q0s_format::v2::Layer,
    frame: u16,
    active: &[ActivePlacementState],
) -> Option<q0s_format::shape_tween::LayerMorph> {
    active
        .iter()
        .any(|state| layer.placements[state.index].tween.is_shape())
        .then(|| q0s_format::shape_tween::project_layer_morph(project, layer, frame))
        .flatten()
}

/// Meshes for the in-between shapes of a shape tween. They change every
/// frame, so unlike authored vectors they are never cached by asset id.
fn morphed_meshes(
    shapes: &[q0s_format::v2::VectorAsset],
    transform: Affine,
    view: &StageView,
    color: q0glblend::ColorTransform,
    opacity: f32,
) -> Vec<Mesh> {
    shapes
        .iter()
        .flat_map(|shape| local_solid_meshes(shape, None))
        .map(|source| {
            let mut mesh = source.as_ref().clone();
            for vertex in &mut mesh.vertices {
                vertex.pos =
                    stage_to_screen(transform.apply(Vec2::new(vertex.pos.x, vertex.pos.y)), view);
                vertex.color = color.apply(vertex.color).gamma_multiply(opacity);
            }
            mesh
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn collect_solid_q0rg(
    project: &ProjectV2,
    owner: u16,
    frame: u16,
    parent: Affine,
    view: &StageView,
    depth: u8,
    cache: &mut TextureCache,
    scene: &RuntimeSceneState,
    color: q0glblend::ColorTransform,
    meshes: &mut Vec<VectorGroupPrimitive>,
) -> bool {
    if depth > Q0RG_RECURSION_LIMIT {
        return false;
    }
    let Some(q) = find_q0rg(project, cache, owner) else {
        return false;
    };
    // Nested masks, rig deformation and nested group effects keep their
    // existing renderer; this collector accepts only plain vector artwork.
    if find_rig(project, cache, owner).is_some() {
        return false;
    }
    let frame = frame % q.frame_count.max(1);
    let pose = parenting_pose(project, owner, frame, None);
    for layer in &q.layers {
        let look = scene.layer_look(project, owner, layer.layer_id);
        if !look.visible || look.alpha <= 0.0 {
            continue;
        }
        if look.alpha < 1.0
            || !project
                .layer_metadata(owner, layer.layer_id)
                .fx
                .is_identity()
        {
            return false;
        }
        let parent = look.shift(parent);
        if project
            .layer_metadata
            .get(&q0s_format::v2::LayerKey {
                q0rg_id: owner,
                layer_id: layer.layer_id,
            })
            .is_some_and(|metadata| metadata.kind == q0s_format::v2::LayerKind::Mask)
        {
            return false;
        }
        let active = active_states(project, cache, owner, layer, frame);
        let shape_morph = active_morph(project, layer, frame, &active);
        for active in active {
            let placement = &layer.placements[active.index];
            let mut visual = active.fx;
            visual.opacity *= scene.instance_alpha(InstanceKey::new(owner, placement.instance_id));
            if visual.opacity <= 1.0e-6 {
                continue;
            }
            visual.tint = None;
            if !visual.is_identity() {
                return false;
            }
            let key = InstanceKey::new(owner, placement.instance_id);
            let authored = pose
                .as_ref()
                .and_then(|pose| pose.binding_transform(placement.instance_id))
                .unwrap_or_else(|| Affine::from_transform(active.transform));
            let transform = Affine::compose(parent, scene.effective_affine(key, authored));
            let color = active
                .fx
                .tint
                .map(q0glblend::ColorTransform::tint)
                .unwrap_or_default()
                .then(color);
            if let Some(shapes) = shape_morph
                .as_ref()
                .and_then(|morph| morph.for_placement(active.index))
            {
                meshes.extend(
                    morphed_meshes(shapes, transform, view, color, 1.0)
                        .into_iter()
                        .map(VectorGroupPrimitive::Solid),
                );
                continue;
            }
            match placement.target {
                Target::Asset(id) => {
                    let Some(Asset::Vector(vector)) = find_asset(project, cache, id) else {
                        return false;
                    };
                    let appearance = project.asset_appearances.get(&id);
                    if !solid_appearance(appearance)
                        || (vector.stroke.is_some() && !similarity(transform))
                    {
                        return false;
                    }
                    meshes.extend(vector_primitives(
                        vector, appearance, transform, view, cache, color,
                    ));
                }
                Target::Q0rg(id) => {
                    let fallback = q0s_format::v2::resolve_q0rg_playback_frame(
                        project,
                        id,
                        frame,
                        active.playback_start_frame,
                        active.fx.q0rg_playback,
                    );
                    let (child_frame, child_scene) = scene.child_context(key, fallback);
                    if !collect_solid_q0rg(
                        project,
                        id,
                        child_frame,
                        transform,
                        view,
                        depth + 1,
                        cache,
                        child_scene,
                        color,
                        meshes,
                    ) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn paint_fx_placement(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    host_q0rg_id: u16,
    layer_id: u16,
    placement_idx: usize,
    placement: &Placement,
    local_frame: u16,
    composed: Affine,
    fx: PlacementFx,
    view: &StageView,
    cache: &mut TextureCache,
    inherited_color: q0glblend::ColorTransform,
) {
    let stage_w = project.meta.stage_width.max(1) as f32;
    let stage_h = project.meta.stage_height.max(1) as f32;
    let stage_rect = Rect::from_min_size(
        view.origin,
        egui::vec2(stage_w * view.scale, stage_h * view.scale),
    );
    let (width, height) = fx_raster_size(stage_rect, ctx);
    let key = FxPlacementKey {
        masked: false,
        host_q0rg_id,
        layer_id,
        placement_idx,
        local_frame,
        width,
        height,
        affine_bits: affine_bits(composed),
    };
    if !cache.fx_placement_textures.contains_key(&key) {
        if cache.fx_placement_textures.len() >= 64 {
            cache.fx_placement_textures.clear();
        }
        let Some(crop) = q0s_format::raster::rasterize_placement_fx_scaled_cropped(
            project,
            host_q0rg_id,
            placement,
            local_frame,
            composed,
            fx,
            width,
            height,
        ) else {
            return;
        };
        let image = ColorImage::from_rgba_unmultiplied(
            [crop.width as usize, crop.height as usize],
            &crop.rgba,
        );
        cache.fx_serial = cache.fx_serial.wrapping_add(1);
        let texture = ctx.load_texture(
            format!("q0player_fx_placement_{}", cache.fx_serial),
            image,
            TextureOptions::LINEAR,
        );
        cache.fx_placement_textures.insert(
            key,
            FxPlacementTexture {
                texture,
                crop: [crop.x, crop.y, crop.width, crop.height],
                blend_mode: fx.blend_mode,
                scene_snapshot: None,
            },
        );
    }
    let Some(cached) = cache.fx_placement_textures.get(&key) else {
        return;
    };
    let [x, y, crop_width, crop_height] = cached.crop;
    let x0 = stage_rect.left() + x as f32 / width as f32 * stage_rect.width();
    let y0 = stage_rect.top() + y as f32 / height as f32 * stage_rect.height();
    let x1 = stage_rect.left() + (x + crop_width) as f32 / width as f32 * stage_rect.width();
    let y1 = stage_rect.top() + (y + crop_height) as f32 / height as f32 * stage_rect.height();
    if !inherited_color.is_identity() {
        let mut mesh = Mesh::with_texture(cached.texture.id());
        mesh.add_rect_with_uv(
            Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)),
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        q0glblend::paint_vector_group_on_opaque_backdrop(
            painter,
            vec![q0glblend::VectorGroupPrimitive::Textured {
                mesh: std::sync::Arc::new(mesh),
                color_transform: inherited_color,
            }],
            cached.blend_mode,
            1.0,
        );
        return;
    }
    q0glblend::paint_texture(
        painter,
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)),
        cached.texture.id(),
        cached.blend_mode,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_q0rg(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    parent: Affine,
    view: &StageView,
    depth: u8,
    cache: &mut TextureCache,
    rig_overrides: &q0s_format::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    inherited_color: q0glblend::ColorTransform,
    three: &mut q0glblend::Stage3d,
    batch: &mut GradientBatch,
) {
    if depth > Q0RG_RECURSION_LIMIT {
        return;
    }
    let Some(q) = find_q0rg(project, cache, q0rg_id) else {
        return;
    };
    let local_frame = if q.frame_count > 0 {
        frame % q.frame_count
    } else {
        0
    };
    let rig_pose = find_rig(project, cache, q0rg_id).map(|rig| {
        let overrides = rig_overrides
            .get(&q0rg_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        q0s_format::rig::evaluate_rig(rig, f32::from(local_frame), overrides)
    });
    // Parent links alone still leave the GPU masks usable; a rig does not.
    let rigged = rig_pose.is_some();
    let rig_pose = parenting_pose(project, q0rg_id, local_frame, rig_pose);
    // Lights shine on the root timeline, after its light layer.
    let stage_rect = Rect::from_min_size(
        view.origin,
        egui::vec2(
            f32::from(project.meta.stage_width.max(1)) * view.scale,
            f32::from(project.meta.stage_height.max(1)) * view.scale,
        ),
    );
    let lighting = (depth == 0)
        .then(|| frame_lighting(project, cache, q0rg_id, local_frame, scene_state))
        .flatten()
        .and_then(|lighting| {
            let to_screen = Affine::compose(
                Affine {
                    a11: view.scale,
                    a12: 0.0,
                    a21: 0.0,
                    a22: view.scale,
                    tx: view.origin.x,
                    ty: view.origin.y,
                },
                parent,
            );
            let back = to_screen.inverse()?;
            Some(q0glblend::LightingPaint {
                screen_to_world: [[back.a11, back.a12, back.tx], [back.a21, back.a22, back.ty]],
                lighting,
            })
        });
    let mut lit = lighting.is_none();
    let mut previous_layer = None;
    for layer in &q.layers {
        if let Some(paint) = lighting.as_ref().filter(|_| !lit) {
            if previous_layer.is_some() && previous_layer == paint.lighting.layer_id {
                batch.flush(painter);
                three.flush(painter);
                q0glblend::paint_lighting(painter, stage_rect, paint.clone());
                lit = true;
            }
        }
        previous_layer = Some(layer.layer_id);
        // Flat art the 3D lights reach.
        let layer_lit_flat = if depth == 0 {
            three.next_layer(layer.layer_id)
        } else {
            three.inside_lit
        };
        let look = scene_state.layer_look(project, q0rg_id, layer.layer_id);
        if !look.visible || look.alpha <= 0.0 {
            continue;
        }
        // A mask draws nothing itself; it cuts the layers it masks.
        if is_mask_layer(project, q0rg_id, layer.layer_id) {
            continue;
        }
        // Authored and scripted opacity both apply after the layer is composed.
        let mut layer_fx = project.layer_metadata(q0rg_id, layer.layer_id).fx.visual();
        let opacity = (look.alpha * layer_fx.opacity).clamp(0.0, 1.0);
        layer_fx.opacity = opacity;
        if opacity <= 1.0e-6 {
            continue;
        }
        let parent = look.shift(parent);
        let active = active_states(project, cache, q0rg_id, layer, local_frame);
        if active.is_empty() {
            continue;
        }
        let opacity_group = if !layer_fx.is_identity() && q0glblend::supports_gpu_group_fx(layer_fx)
        {
            let layer_rect = if !rigged {
                layer_screen_bounds_with_fx(
                    project,
                    cache,
                    q0rg_id,
                    layer,
                    &active,
                    local_frame,
                    rig_pose.as_ref(),
                    parent,
                    layer_fx,
                    view,
                    scene_state,
                    depth,
                )
                .unwrap_or_else(|| painter.clip_rect())
            } else {
                painter.clip_rect()
            };
            let visible_layer = layer_rect.intersect(painter.clip_rect());
            if !visible_layer.is_finite() || !visible_layer.is_positive() {
                continue;
            }
            batch.flush(painter);
            three.flush(painter);
            q0glblend::begin_group_effects_in_rect(
                painter,
                visible_layer,
                layer_fx,
                view.scale * parent.uniform_scale(),
            )
        } else if opacity < 1.0 {
            batch.flush(painter);
            three.flush(painter);
            q0glblend::begin_layer_opacity(painter, opacity)
        } else {
            None
        };
        if !rigged
            && !active_clipping_masks(project, q, layer.layer_id, local_frame, cache).is_empty()
        {
            batch.flush(painter);
            three.flush(painter);
            if let Some((masks, placements)) = collect_masked_layer(
                project,
                Some(ctx),
                q,
                layer,
                local_frame,
                rig_pose.as_ref(),
                parent,
                view,
                depth,
                cache,
                scene_state,
                rig_overrides,
                inherited_color,
            ) {
                q0glblend::paint_vector_masked_placements_on_opaque_backdrop(
                    painter, masks, placements,
                );
            }
            continue;
        }
        let shape_morph = active_morph(project, layer, local_frame, &active);
        for mut active in active {
            let Some(placement) = layer.placements.get(active.index) else {
                continue;
            };
            active.fx.opacity *=
                scene_state.instance_alpha(InstanceKey::new(q0rg_id, placement.instance_id));
            if active.fx.opacity <= 1.0e-6 {
                continue;
            }
            let authored_affine = rig_pose
                .as_ref()
                .and_then(|pose| pose.binding_transform(placement.instance_id))
                .unwrap_or_else(|| Affine::from_transform(active.transform));
            let key = InstanceKey::new(q0rg_id, placement.instance_id);
            let local_affine = scene_state.effective_affine(key, authored_affine);
            // Runtime scene state participates in the same affine composition
            // as authored/rig transforms, so the crisp GUI renderer and the
            // shared raster renderer cannot disagree about where an instance is.
            let composed = Affine::compose(parent, local_affine);
            if q0glblend::supports_gpu_group_fx(active.fx)
                && active.fx.three.is_none()
                && !active.fx.is_identity()
            {
                if let Target::Q0rg(child_id) = placement.target {
                    if child_id != q0rg_id
                        && (active.fx.outline.is_some()
                            || cache.index(project).q0rgs_with_layer_fx.contains(&child_id))
                    {
                        let child_frame = resolve_child_frame(
                            project,
                            cache,
                            child_id,
                            local_frame,
                            active.playback_start_frame,
                            active.fx.q0rg_playback,
                        );
                        let (child_frame, child_scene) =
                            scene_state.child_context(key, child_frame);
                        let group_rect = target_screen_bounds_with_fx(
                            project,
                            cache,
                            placement.target,
                            Some(child_frame),
                            composed,
                            active.fx,
                            view,
                            child_scene,
                            depth,
                        )
                        .unwrap_or_else(|| painter.clip_rect());
                        let visible_group = group_rect.intersect(painter.clip_rect());
                        if !visible_group.is_finite() || !visible_group.is_positive() {
                            continue;
                        }
                        batch.flush(painter);
                        three.flush(painter);
                        let _effects = q0glblend::begin_group_effects_in_rect(
                            painter,
                            visible_group,
                            active.fx,
                            view.scale * composed.uniform_scale(),
                        );
                        let child_rig = if child_scene.rig_overrides.is_empty() {
                            rig_overrides
                        } else {
                            &child_scene.rig_overrides
                        };
                        let last_lit = std::mem::replace(&mut three.inside_lit, layer_lit_flat);
                        paint_q0rg(
                            painter,
                            ctx,
                            project,
                            child_id,
                            child_frame,
                            composed,
                            view,
                            depth + 1,
                            cache,
                            child_rig,
                            child_scene,
                            inherited_color,
                            three,
                            batch,
                        );
                        batch.flush(painter);
                        three.flush(painter);
                        three.inside_lit = last_lit;
                        continue;
                    }
                }
                if let Target::Asset(id) = placement.target {
                    if active.fx.outline.is_some() {
                        if let Some(asset) = find_asset(project, cache, id) {
                            if !matches!(asset, Asset::Model(_) | Asset::Rig(_)) {
                                let group_rect = if shape_morph
                                    .as_ref()
                                    .and_then(|morph| morph.for_placement(active.index))
                                    .is_none()
                                {
                                    target_screen_bounds_with_fx(
                                        project,
                                        cache,
                                        placement.target,
                                        None,
                                        composed,
                                        active.fx,
                                        view,
                                        scene_state,
                                        depth,
                                    )
                                    .unwrap_or_else(|| painter.clip_rect())
                                } else {
                                    painter.clip_rect()
                                };
                                let visible_group = group_rect.intersect(painter.clip_rect());
                                if !visible_group.is_finite() || !visible_group.is_positive() {
                                    continue;
                                }
                                batch.flush(painter);
                                three.flush(painter);
                                let _effects = q0glblend::begin_group_effects_in_rect(
                                    painter,
                                    visible_group,
                                    active.fx,
                                    view.scale * composed.uniform_scale(),
                                );
                                if let Some(shapes) = shape_morph
                                    .as_ref()
                                    .and_then(|morph| morph.for_placement(active.index))
                                {
                                    for mesh in
                                        morphed_meshes(shapes, composed, view, inherited_color, 1.0)
                                    {
                                        painter.add(Shape::Mesh(mesh));
                                    }
                                } else {
                                    paint_asset(
                                        painter,
                                        ctx,
                                        asset,
                                        project.asset_appearances.get(&id),
                                        composed,
                                        view,
                                        cache,
                                        local_frame.saturating_sub(active.playback_start_frame),
                                        project.meta.fps,
                                        inherited_color,
                                        batch,
                                    );
                                }
                                batch.flush(painter);
                                continue;
                            }
                        }
                    }
                }
            }
            if three.active() {
                let target_asset = match placement.target {
                    Target::Asset(id) => find_asset(project, cache, id),
                    Target::Q0rg(_) => None,
                };
                if three.takes(target_asset, &active.fx, layer_lit_flat) {
                    batch.flush(painter);
                    three.push(
                        project,
                        q0rg_id,
                        placement,
                        target_asset,
                        parent,
                        local_affine,
                        active.fx,
                        local_frame,
                        active.playback_start_frame,
                        layer_lit_flat,
                        active.fx.opacity.clamp(0.0, 1.0),
                    );
                    continue;
                }
                let mut plain = active.fx;
                plain.tint = None;
                let walks_into = matches!(placement.target, Target::Q0rg(_)) && plain.is_identity();
                if !walks_into {
                    batch.flush(painter);
                    three.flush(painter);
                }
            }
            let mut visual_fx = active.fx;
            visual_fx.tint = None;
            let color_transform = active
                .fx
                .tint
                .map(q0glblend::ColorTransform::tint)
                .unwrap_or_default()
                .then(inherited_color);
            if let Some(shapes) = shape_morph
                .as_ref()
                .and_then(|morph| morph.for_placement(active.index))
            {
                batch.flush(painter);
                // In-between shapes carry tint and opacity; other placement
                // effects apply to the two authored keyframes only.
                for mesh in
                    morphed_meshes(shapes, composed, view, color_transform, active.fx.opacity)
                {
                    painter.add(Shape::Mesh(mesh));
                }
                continue;
            }
            if !visual_fx.is_identity() {
                let has_shadow = visual_fx
                    .shadow
                    .is_some_and(|s| s.strength > 1.0e-6 && s.color.a > 0);
                let has_outline = visual_fx
                    .outline
                    .is_some_and(|o| o.width > 0.0 && o.color.a > 0);
                let zero_radius_glow = visual_fx.glow.is_some_and(|g| {
                    g.strength > 1.0e-6
                        && g.color.a > 0
                        && g.radius_x <= 1.0e-6
                        && g.radius_y <= 1.0e-6
                });
                let blur = visual_fx
                    .blur
                    .filter(|b| b.radius_x > 1.0e-6 || b.radius_y > 1.0e-6);
                let glow = visual_fx.glow.filter(|g| {
                    g.strength > 1.0e-6
                        && g.color.a > 0
                        && (g.radius_x > 1.0e-6 || g.radius_y > 1.0e-6)
                });
                let vector_group_eligible = !has_shadow && !has_outline && !zero_radius_glow;
                if vector_group_eligible {
                    let mut meshes = Vec::new();
                    let collected = match placement.target {
                        Target::Q0rg(id) => {
                            let fallback = resolve_child_frame(
                                project,
                                cache,
                                id,
                                local_frame,
                                active.playback_start_frame,
                                active.fx.q0rg_playback,
                            );
                            let (child_frame, child_scene) =
                                scene_state.child_context(key, fallback);
                            collect_solid_q0rg(
                                project,
                                id,
                                child_frame,
                                composed,
                                view,
                                depth + 1,
                                cache,
                                child_scene,
                                color_transform,
                                &mut meshes,
                            )
                        }
                        Target::Asset(id) => {
                            if let Some(Asset::Vector(vector)) = find_asset(project, cache, id) {
                                let appearance = project.asset_appearances.get(&id);
                                if solid_appearance(appearance)
                                    && (vector.stroke.is_none() || similarity(composed))
                                {
                                    meshes = vector_primitives(
                                        vector,
                                        appearance,
                                        composed,
                                        view,
                                        cache,
                                        color_transform,
                                    );
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        }
                    };
                    if collected {
                        if blur.is_none() && glow.is_none() {
                            // A single non-overlapping primitive with Normal or Add
                            // blends identically without an offscreen FBO or backdrop
                            // blit (hundreds of particles/sparks per frame).
                            if meshes.len() == 1
                                && matches!(
                                    visual_fx.blend_mode,
                                    BlendMode::Normal | BlendMode::Add
                                )
                            {
                                q0glblend::fade_primitives(&mut meshes, visual_fx.opacity);
                                if visual_fx.blend_mode == BlendMode::Add {
                                    q0glblend::make_primitives_additive(&mut meshes);
                                }
                                paint_primitive(
                                    painter,
                                    batch,
                                    meshes.pop().expect("one primitive"),
                                );
                            } else {
                                batch.flush(painter);
                                q0glblend::paint_vector_group_on_opaque_backdrop(
                                    painter,
                                    meshes,
                                    visual_fx.blend_mode,
                                    visual_fx.opacity,
                                );
                            }
                        } else {
                            let filter_scale = composed.uniform_scale().abs() * view.scale.abs();
                            let gpu_fx = q0glblend::VectorGroupFx {
                                blur_radius_points: blur
                                    .map(|b| [b.radius_x * filter_scale, b.radius_y * filter_scale])
                                    .unwrap_or([0.0, 0.0]),
                                blur_quality: blur.map_or(1, |b| b.quality),
                                glow_radius_points: glow
                                    .map(|g| [g.radius_x * filter_scale, g.radius_y * filter_scale])
                                    .unwrap_or([0.0, 0.0]),
                                glow_quality: glow.map_or(1, |g| g.quality),
                                glow_color: glow
                                    .map(|g| inherited_color.apply(rgba_to_color32(g.color)))
                                    .unwrap_or(Color32::TRANSPARENT),
                                glow_strength: glow.map_or(0.0, |g| g.strength),
                            };
                            batch.flush(painter);
                            q0glblend::paint_vector_group_fx_cached_on_opaque_backdrop(
                                painter,
                                meshes,
                                visual_fx.blend_mode,
                                visual_fx.opacity,
                                gpu_fx,
                            );
                        }
                        continue;
                    }
                    if blur.is_none()
                        && glow.is_none()
                        && visual_fx.blend_mode == BlendMode::Normal
                        && !three.active()
                    {
                        if let Target::Q0rg(child_id) = placement.target {
                            if child_id != q0rg_id {
                                let child_frame = resolve_child_frame(
                                    project,
                                    cache,
                                    child_id,
                                    local_frame,
                                    active.playback_start_frame,
                                    active.fx.q0rg_playback,
                                );
                                let (child_frame, child_scene) =
                                    scene_state.child_context(key, child_frame);
                                let supports_masks = cache.index(project).rigs.is_empty()
                                    || gpu_masks_supported(
                                        project,
                                        child_id,
                                        child_frame,
                                        composed,
                                        depth + 1,
                                        cache,
                                        child_scene,
                                    );
                                let group_rect = target_screen_bounds_with_fx(
                                    project,
                                    cache,
                                    placement.target,
                                    Some(child_frame),
                                    composed,
                                    visual_fx,
                                    view,
                                    child_scene,
                                    depth,
                                )
                                .unwrap_or_else(|| painter.clip_rect());
                                let visible_group = group_rect.intersect(painter.clip_rect());
                                if !visible_group.is_finite() || !visible_group.is_positive() {
                                    continue;
                                }
                                if supports_masks {
                                    batch.flush(painter);
                                    if let Some(_group) = q0glblend::begin_group_effects_in_rect(
                                        painter,
                                        visible_group,
                                        PlacementFx {
                                            opacity: visual_fx.opacity,
                                            ..PlacementFx::default()
                                        },
                                        1.0,
                                    ) {
                                        let child_rig = if child_scene.rig_overrides.is_empty() {
                                            rig_overrides
                                        } else {
                                            &child_scene.rig_overrides
                                        };
                                        paint_q0rg(
                                            painter,
                                            ctx,
                                            project,
                                            child_id,
                                            child_frame,
                                            composed,
                                            view,
                                            depth + 1,
                                            cache,
                                            child_rig,
                                            child_scene,
                                            color_transform,
                                            three,
                                            batch,
                                        );
                                        batch.flush(painter);
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                if q0glblend::supports_gpu_group_fx(active.fx) && active.fx.three.is_none() {
                    match placement.target {
                        Target::Q0rg(child_id) if child_id != q0rg_id => {
                            let child_frame = resolve_child_frame(
                                project,
                                cache,
                                child_id,
                                local_frame,
                                active.playback_start_frame,
                                active.fx.q0rg_playback,
                            );
                            let (child_frame, child_scene) =
                                scene_state.child_context(key, child_frame);
                            let supports_masks = cache.index(project).rigs.is_empty()
                                || gpu_masks_supported(
                                    project,
                                    child_id,
                                    child_frame,
                                    composed,
                                    depth + 1,
                                    cache,
                                    child_scene,
                                );
                            if supports_masks {
                                let group_rect = target_screen_bounds_with_fx(
                                    project,
                                    cache,
                                    placement.target,
                                    Some(child_frame),
                                    composed,
                                    active.fx,
                                    view,
                                    child_scene,
                                    depth,
                                )
                                .unwrap_or_else(|| painter.clip_rect());
                                let visible_group = group_rect.intersect(painter.clip_rect());
                                if !visible_group.is_finite() || !visible_group.is_positive() {
                                    continue;
                                }
                                batch.flush(painter);
                                three.flush(painter);
                                let _effects = q0glblend::begin_group_effects_in_rect(
                                    painter,
                                    visible_group,
                                    active.fx,
                                    view.scale * composed.uniform_scale(),
                                );
                                let child_rig = if child_scene.rig_overrides.is_empty() {
                                    rig_overrides
                                } else {
                                    &child_scene.rig_overrides
                                };
                                let last_lit =
                                    std::mem::replace(&mut three.inside_lit, layer_lit_flat);
                                paint_q0rg(
                                    painter,
                                    ctx,
                                    project,
                                    child_id,
                                    child_frame,
                                    composed,
                                    view,
                                    depth + 1,
                                    cache,
                                    child_rig,
                                    child_scene,
                                    inherited_color,
                                    three,
                                    batch,
                                );
                                batch.flush(painter);
                                three.flush(painter);
                                three.inside_lit = last_lit;
                                continue;
                            }
                        }
                        Target::Asset(id) => {
                            if let Some(asset) = find_asset(project, cache, id) {
                                if !matches!(asset, Asset::Model(_) | Asset::Rig(_)) {
                                    let group_rect = target_screen_bounds_with_fx(
                                        project,
                                        cache,
                                        placement.target,
                                        None,
                                        composed,
                                        active.fx,
                                        view,
                                        scene_state,
                                        depth,
                                    )
                                    .unwrap_or_else(|| painter.clip_rect());
                                    let visible_group = group_rect.intersect(painter.clip_rect());
                                    if !visible_group.is_finite() || !visible_group.is_positive() {
                                        continue;
                                    }
                                    batch.flush(painter);
                                    three.flush(painter);
                                    let _effects = q0glblend::begin_group_effects_in_rect(
                                        painter,
                                        visible_group,
                                        active.fx,
                                        view.scale * composed.uniform_scale(),
                                    );
                                    paint_asset(
                                        painter,
                                        ctx,
                                        asset,
                                        project.asset_appearances.get(&id),
                                        composed,
                                        view,
                                        cache,
                                        local_frame.saturating_sub(active.playback_start_frame),
                                        project.meta.fps,
                                        inherited_color,
                                        batch,
                                    );
                                    batch.flush(painter);
                                    continue;
                                }
                            }
                        }
                        Target::Q0rg(_) => {}
                    }
                }
                batch.flush(painter);
                paint_fx_placement(
                    painter,
                    ctx,
                    project,
                    q0rg_id,
                    layer.layer_id,
                    active.index,
                    placement,
                    local_frame,
                    composed,
                    active.fx,
                    view,
                    cache,
                    inherited_color,
                );
                continue;
            }
            match placement.target {
                Target::Asset(asset_id) => {
                    if let Some(local) = asset_local_bounds(project, cache, asset_id) {
                        if let Some(screen_bounds) = transform_rect_to_screen(local, composed, view)
                        {
                            if !screen_bounds.intersects(painter.clip_rect()) {
                                continue;
                            }
                        }
                    }
                    if let Some(asset) = find_asset(project, cache, asset_id) {
                        paint_asset(
                            painter,
                            ctx,
                            asset,
                            project.asset_appearances.get(&asset_id),
                            composed,
                            view,
                            cache,
                            local_frame.saturating_sub(active.playback_start_frame),
                            project.meta.fps,
                            color_transform,
                            batch,
                        );
                    }
                }
                Target::Q0rg(child_id) if child_id != q0rg_id => {
                    let child_frame = resolve_child_frame(
                        project,
                        cache,
                        child_id,
                        local_frame,
                        active.playback_start_frame,
                        active.fx.q0rg_playback,
                    );
                    let (child_frame, child_scene) = scene_state.child_context(key, child_frame);
                    let child_rig = if child_scene.rig_overrides.is_empty() {
                        rig_overrides
                    } else {
                        &child_scene.rig_overrides
                    };
                    let was_lit = std::mem::replace(&mut three.inside_lit, layer_lit_flat);
                    paint_q0rg(
                        painter,
                        ctx,
                        project,
                        child_id,
                        child_frame,
                        composed,
                        view,
                        depth + 1,
                        cache,
                        child_rig,
                        child_scene,
                        color_transform,
                        three,
                        batch,
                    );
                    three.inside_lit = was_lit;
                }
                _ => {}
            }
        }
        if opacity_group.is_some() {
            batch.flush(painter);
            three.flush(painter);
        }
    }
    if let Some(paint) = lighting.filter(|_| !lit) {
        batch.flush(painter);
        three.flush(painter);
        q0glblend::paint_lighting(painter, stage_rect, paint);
    }
}

/// A bitmap's texture. Bitmaps never change during playback, so each is
/// uploaded once.
fn bitmap_texture(
    cache: &mut TextureCache,
    ctx: &Context,
    b: &q0s_format::v2::BitmapAsset,
) -> TextureHandle {
    cache
        .by_asset_id
        .entry(b.asset_id)
        .or_insert_with(|| {
            let image = ColorImage::from_rgba_unmultiplied(
                [usize::from(b.width), usize::from(b.height)],
                &b.rgba,
            );
            // Bitmaps keep their pixels, as on the editor stage and in
            // exports: linear filtering blurred every sprite that sat between
            // whole pixels, so a moving sprite went soft and snapped back.
            ctx.load_texture(
                format!("q0player_asset_{}", b.asset_id),
                image,
                TextureOptions::NEAREST,
            )
        })
        .clone()
}

/// The texture of the video frame `elapsed_host_frames` into the clip, with
/// the clip's size. Reuses one GPU texture per clip (`glTexSubImage2D`) and
/// prefetches upcoming frames across GOP-sharded background workers so video
/// decoding never stalls playback.
fn video_frame_texture(
    cache: &mut TextureCache,
    ctx: &Context,
    v: &q0s_format::v2::Q0vAsset,
    elapsed_host_frames: u16,
    host_fps: u16,
) -> Option<(TextureHandle, f32, f32)> {
    let source = std::sync::Arc::as_ptr(&v.bytes) as usize;
    if let std::collections::hash_map::Entry::Vacant(entry) = cache.q0v_media.entry(source) {
        let media = q0video::q0v::Q0vFile::parse_shared(std::sync::Arc::clone(&v.bytes)).ok()?;
        entry.insert(std::sync::Arc::new(media));
    }
    let media = std::sync::Arc::clone(cache.q0v_media.get(&source)?);
    let frame_index = media
        .spec
        .video_frame_for_host_frame(u32::from(elapsed_host_frames), u32::from(host_fps.max(1)))?;
    let size = (media.spec.width as f32, media.spec.height as f32);
    let frame_nr = ctx.frame_nr();

    #[cfg(not(target_arch = "wasm32"))]
    let ahead = {
        let ahead = Q0vPrefetcher::look_ahead(&media);
        let prefetch = cache.q0v_prefetch.get_or_insert_with(Q0vPrefetcher::spawn);
        prefetch.poll();
        prefetch.prune_outside_window(source, frame_index, ahead);
        ahead
    };

    // Reuse one texture handle per clip across sequential frames; only split
    // into a separate slot if two placements show different frames of the same
    // clip during the exact same paint pass.
    let slot_key = match cache.by_q0v_clip.get(&source) {
        Some(existing) if existing.last_used == frame_nr && existing.frame_index != frame_index => {
            source ^ frame_index.wrapping_mul(0x9e37_79b9)
        }
        _ => source,
    };

    let fetch_frame_image = |cache: &mut TextureCache| -> Option<ColorImage> {
        #[cfg(not(target_arch = "wasm32"))]
        let prefetched = cache
            .q0v_prefetch
            .as_mut()
            .and_then(|prefetch| prefetch.take_or_wait(source, frame_index));
        #[cfg(target_arch = "wasm32")]
        let prefetched: Option<Option<ColorImage>> = None;

        match prefetched {
            Some(image) => image,
            None => {
                let premul = media.decode_frame_premul_rgba(frame_index).ok()?;
                Some(premul_rgba_to_color_image(
                    media.spec.width as usize,
                    media.spec.height as usize,
                    &premul,
                ))
            }
        }
    };

    let texture = if let Some(cached) = cache.by_q0v_clip.get_mut(&slot_key) {
        cached.last_used = frame_nr;
        if cached.frame_index == frame_index {
            cached.texture.clone()
        } else {
            let image = fetch_frame_image(cache)?;
            let bytes = image.pixels.len() * std::mem::size_of::<Color32>();
            let cached = cache.by_q0v_clip.get_mut(&slot_key)?;
            cached.texture.set(image, TextureOptions::LINEAR);
            cached.frame_index = frame_index;
            cached.bytes = bytes;
            cached.last_used = frame_nr;
            cached.texture.clone()
        }
    } else {
        let image = fetch_frame_image(cache)?;
        let bytes = image.pixels.len() * std::mem::size_of::<Color32>();
        let texture = ctx.load_texture(
            format!("q0player_q0v_clip_{slot_key}"),
            image,
            TextureOptions::LINEAR,
        );
        cache.by_q0v_clip.insert(
            slot_key,
            ActiveVideoTexture {
                frame_index,
                texture: texture.clone(),
                bytes,
                last_used: frame_nr,
            },
        );
        let mut total_bytes: usize = cache.by_q0v_clip.values().map(|frame| frame.bytes).sum();
        while total_bytes > 128 * 1024 * 1024 || cache.by_q0v_clip.len() > 32 {
            let oldest = cache
                .by_q0v_clip
                .iter()
                .filter(|(_, frame)| frame.last_used != frame_nr)
                .min_by_key(|(_, frame)| frame.last_used)
                .map(|(key, _)| *key);
            let Some(oldest) = oldest else { break };
            if let Some(frame) = cache.by_q0v_clip.remove(&oldest) {
                total_bytes = total_bytes.saturating_sub(frame.bytes);
            }
        }
        texture
    };

    #[cfg(not(target_arch = "wasm32"))]
    if let Some(prefetch) = cache.q0v_prefetch.as_mut() {
        for offset in 1..=ahead {
            let next = frame_index.saturating_add(offset);
            if next < media.frames.len() {
                prefetch.enqueue(source, next, &media);
            }
        }
    }

    Some((texture, size.0, size.1))
}

/// A `w` x `h` image placed on the stage by `transform`, as a screen mesh.
fn image_quad(
    texture: egui::TextureId,
    w: f32,
    h: f32,
    transform: Affine,
    view: &StageView,
) -> Mesh {
    let mut mesh = Mesh::with_texture(texture);
    for (corner, uv) in [
        (Vec2::new(0.0, 0.0), pos2(0.0, 0.0)),
        (Vec2::new(w, 0.0), pos2(1.0, 0.0)),
        (Vec2::new(w, h), pos2(1.0, 1.0)),
        (Vec2::new(0.0, h), pos2(0.0, 1.0)),
    ] {
        mesh.vertices.push(Vertex {
            pos: stage_to_screen(transform.apply(corner), view),
            uv,
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    mesh
}

fn is_mask_layer(project: &ProjectV2, q0rg_id: u16, layer_id: u16) -> bool {
    project.layer_metadata(q0rg_id, layer_id).kind == q0s_format::v2::LayerKind::Mask
}

/// A blank mask keyframe disables clipping, including its held cells and
/// frames beyond the mask's duration. An active but transparent mask still
/// clips everything, matching the shared raster renderer.
fn active_clipping_masks(
    project: &ProjectV2,
    q: &q0s_format::v2::Q0rg,
    layer_id: u16,
    frame: u16,
    cache: &mut TextureCache,
) -> Vec<u16> {
    project
        .layer_clipping_masks(q.q0rg_id, layer_id)
        .into_iter()
        .filter(|mask_id| {
            q.layers
                .iter()
                .find(|layer| layer.layer_id == *mask_id)
                .is_some_and(|layer| {
                    !active_states(project, cache, q.q0rg_id, layer, frame).is_empty()
                })
        })
        .collect()
}

/// Solid meshes of one placement: plain vector artwork, a shape tween's
/// in-between, or a symbol holding only those. False when it holds anything
/// else.
#[allow(clippy::too_many_arguments)]
fn collect_solid_placement(
    project: &ProjectV2,
    q0rg_id: u16,
    placement: &Placement,
    active: &ActivePlacementState,
    morph: Option<&q0s_format::shape_tween::LayerMorph>,
    local_frame: u16,
    transform: Affine,
    view: &StageView,
    depth: u8,
    cache: &mut TextureCache,
    scene_state: &RuntimeSceneState,
    color: q0glblend::ColorTransform,
    meshes: &mut Vec<VectorGroupPrimitive>,
) -> bool {
    if let Some(shapes) = morph.and_then(|morph| morph.for_placement(active.index)) {
        meshes.extend(
            morphed_meshes(shapes, transform, view, color, 1.0)
                .into_iter()
                .map(VectorGroupPrimitive::Solid),
        );
        return true;
    }
    match placement.target {
        Target::Asset(id) => {
            let Some(Asset::Vector(vector)) = find_asset(project, cache, id) else {
                return false;
            };
            let appearance = project.asset_appearances.get(&id);
            if !solid_appearance(appearance) || (vector.stroke.is_some() && !similarity(transform))
            {
                return false;
            }
            meshes.extend(vector_primitives(
                vector, appearance, transform, view, cache, color,
            ));
            true
        }
        Target::Q0rg(id) => {
            let fallback = resolve_child_frame(
                project,
                cache,
                id,
                local_frame,
                active.playback_start_frame,
                active.fx.q0rg_playback,
            );
            let key = InstanceKey::new(q0rg_id, placement.instance_id);
            let (child_frame, child_scene) = scene_state.child_context(key, fallback);
            collect_solid_q0rg(
                project,
                id,
                child_frame,
                transform,
                view,
                depth + 1,
                cache,
                child_scene,
                color,
                meshes,
            )
        }
    }
}

type MaskedLayer = (
    Vec<Vec<q0glblend::VectorGroupPrimitive>>,
    Vec<q0glblend::VectorMaskedPlacement>,
);

/// Keep a complex symbol local: flattening it must not flatten the whole scene.
#[allow(clippy::too_many_arguments)]
fn raster_mask_placement(
    project: &ProjectV2,
    ctx: Option<&Context>,
    owner: u16,
    layer: u16,
    index: usize,
    placement: &Placement,
    frame: u16,
    transform: Affine,
    fx: PlacementFx,
    view: &StageView,
    cache: &mut TextureCache,
    scene: &RuntimeSceneState,
    rigs: &q0s_format::rig::RigRuntimeOverrides,
    color: q0glblend::ColorTransform,
) -> Option<q0glblend::VectorGroupPrimitive> {
    let ctx = ctx?;
    let stage = Rect::from_min_size(
        view.origin,
        egui::vec2(
            f32::from(project.meta.stage_width.max(1)) * view.scale,
            f32::from(project.meta.stage_height.max(1)) * view.scale,
        ),
    );
    let (width, height) = fx_raster_size(stage, ctx);
    let key = FxPlacementKey {
        masked: true,
        host_q0rg_id: owner,
        layer_id: layer,
        placement_idx: index,
        local_frame: frame,
        width,
        height,
        affine_bits: affine_bits(transform),
    };
    if !scene.is_empty() || !rigs.is_empty() {
        let unchanged_scene = rigs.is_empty()
            && cache
                .fx_placement_textures
                .get(&key)
                .is_some_and(|cached| cached.scene_snapshot.as_ref() == Some(scene));
        if !unchanged_scene {
            cache.fx_placement_textures.remove(&key);
        }
    }
    if !cache.fx_placement_textures.contains_key(&key) {
        if cache.fx_placement_textures.len() >= 64 {
            cache.fx_placement_textures.clear();
        }
        let crop = q0s_format::raster::rasterize_placement_fx_scaled_cropped_with_runtime_state(
            project, owner, placement, frame, transform, fx, width, height, rigs, scene,
        )?;
        let image = ColorImage::from_rgba_unmultiplied(
            [crop.width as usize, crop.height as usize],
            &crop.rgba,
        );
        cache.fx_serial = cache.fx_serial.wrapping_add(1);
        let texture = ctx.load_texture(
            format!("masked-placement-{}", cache.fx_serial),
            image,
            TextureOptions::LINEAR,
        );
        cache.fx_placement_textures.insert(
            key,
            FxPlacementTexture {
                texture,
                crop: [crop.x, crop.y, crop.width, crop.height],
                blend_mode: BlendMode::Normal,
                scene_snapshot: (!scene.is_empty() && rigs.is_empty()).then(|| scene.clone()),
            },
        );
    }
    let cached = cache.fx_placement_textures.get(&key)?;
    let [x, y, w, h] = cached.crop;
    let rect = Rect::from_min_max(
        stage.min
            + egui::vec2(
                x as f32 / width as f32 * stage.width(),
                y as f32 / height as f32 * stage.height(),
            ),
        stage.min
            + egui::vec2(
                (x + w) as f32 / width as f32 * stage.width(),
                (y + h) as f32 / height as f32 * stage.height(),
            ),
    );
    let mut mesh = Mesh::with_texture(cached.texture.id());
    mesh.add_rect_with_uv(
        rect,
        Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    Some(q0glblend::VectorGroupPrimitive::Textured {
        mesh: std::sync::Arc::new(mesh),
        color_transform: color,
    })
}

/// `layer` and the masks over it, ready for the GPU to cut, or `None` when
/// something in them needs the CPU renderer. Without a `ctx` nothing is
/// decoded or uploaded: the call only checks that the layer can be drawn so.
#[allow(clippy::too_many_arguments)]
fn collect_masked_layer(
    project: &ProjectV2,
    ctx: Option<&Context>,
    q: &q0s_format::v2::Q0rg,
    layer: &q0s_format::v2::Layer,
    local_frame: u16,
    pose: Option<&q0s_format::rig::RigPose>,
    parent: Affine,
    view: &StageView,
    depth: u8,
    cache: &mut TextureCache,
    scene_state: &RuntimeSceneState,
    rig_overrides: &q0s_format::rig::RigRuntimeOverrides,
    inherited_color: q0glblend::ColorTransform,
) -> Option<MaskedLayer> {
    let q0rg_id = q.q0rg_id;
    // Objects on parented layers sit where their parent binding puts them.
    let placed = |placement: &Placement, active: &q0s_format::raster::ActivePlacementState| {
        let key = InstanceKey::new(q0rg_id, placement.instance_id);
        let authored = pose
            .and_then(|pose| pose.binding_transform(placement.instance_id))
            .unwrap_or_else(|| Affine::from_transform(active.transform));
        Affine::compose(parent, scene_state.effective_affine(key, authored))
    };

    let mut masks = Vec::new();
    let mut mask_opacity = 1.0;
    for mask_id in active_clipping_masks(project, q, layer.layer_id, local_frame, cache) {
        let mask_layer = q.layers.iter().find(|layer| layer.layer_id == mask_id)?;
        if !project.layer_is_visible(q0rg_id, mask_id) || !is_mask_layer(project, q0rg_id, mask_id)
        {
            return None;
        }
        mask_opacity *= project
            .layer_metadata(q0rg_id, mask_id)
            .fx
            .filters
            .opacity
            .clamp(0.0, 1.0);
        let active = active_states(project, cache, q0rg_id, mask_layer, local_frame);
        let morph = active_morph(project, mask_layer, local_frame, &active);
        let mut primitives = Vec::new();
        for active in active {
            let mut meshes = Vec::new();
            let placement = mask_layer.placements.get(active.index)?;
            let mut visual = active.fx;
            visual.tint = None;
            if !visual.is_identity()
                || !collect_solid_placement(
                    project,
                    q0rg_id,
                    placement,
                    &active,
                    morph.as_ref(),
                    local_frame,
                    placed(placement, &active),
                    view,
                    depth,
                    cache,
                    scene_state,
                    q0glblend::ColorTransform::default(),
                    &mut meshes,
                )
            {
                if let Some(primitive) = raster_mask_placement(
                    project,
                    ctx,
                    q0rg_id,
                    mask_id,
                    active.index,
                    placement,
                    local_frame,
                    placed(placement, &active),
                    active.fx,
                    view,
                    cache,
                    scene_state,
                    rig_overrides,
                    q0glblend::ColorTransform::default(),
                ) {
                    primitives.push(primitive);
                }
            } else {
                primitives.extend(meshes);
            }
        }
        masks.push(primitives);
    }

    let active = active_states(project, cache, q0rg_id, layer, local_frame);
    let morph = active_morph(project, layer, local_frame, &active);
    let mut placements = Vec::new();
    for mut active in active {
        let placement = layer.placements.get(active.index)?;
        active.fx.opacity *=
            scene_state.instance_alpha(InstanceKey::new(q0rg_id, placement.instance_id));
        if active.fx.opacity <= 1.0e-6 {
            continue;
        }
        // Opacity/blending stay on the GPU; only unsupported symbol contents
        // are rasterized, in their own bounded tile.
        let mut plain = active.fx;
        plain.tint = None;
        plain.opacity = 1.0;
        plain.blend_mode = BlendMode::Normal;
        let transform = placed(placement, &active);
        let color = active
            .fx
            .tint
            .map(q0glblend::ColorTransform::tint)
            .unwrap_or_default()
            .then(inherited_color);
        let mut primitives = Vec::new();
        let image = match placement.target {
            _ if !plain.is_identity() => None,
            Target::Asset(id) => match find_asset(project, cache, id) {
                Some(Asset::Bitmap(b)) => Some(ctx.map(|ctx| {
                    let texture = bitmap_texture(cache, ctx, b);
                    Some((texture, f32::from(b.width), f32::from(b.height)))
                })),
                Some(Asset::Q0v(v)) => Some(ctx.map(|ctx| {
                    video_frame_texture(
                        cache,
                        ctx,
                        v,
                        local_frame.saturating_sub(active.playback_start_frame),
                        project.meta.fps,
                    )
                })),
                _ => None,
            },
            Target::Q0rg(_) => None,
        };
        match image {
            Some(texture) => {
                if let Some((texture, w, h)) = texture.flatten() {
                    primitives.push(q0glblend::VectorGroupPrimitive::Textured {
                        mesh: std::sync::Arc::new(image_quad(texture.id(), w, h, transform, view)),
                        color_transform: color,
                    });
                }
            }
            None => {
                let mut meshes = Vec::new();
                if plain.is_identity()
                    && collect_solid_placement(
                        project,
                        q0rg_id,
                        placement,
                        &active,
                        morph.as_ref(),
                        local_frame,
                        transform,
                        view,
                        depth,
                        cache,
                        scene_state,
                        color,
                        &mut meshes,
                    )
                {
                    primitives.extend(meshes);
                } else if let Some(primitive) = raster_mask_placement(
                    project,
                    ctx,
                    q0rg_id,
                    layer.layer_id,
                    active.index,
                    placement,
                    local_frame,
                    transform,
                    PlacementFx {
                        opacity: 1.0,
                        blend_mode: BlendMode::Normal,
                        ..active.fx
                    },
                    view,
                    cache,
                    scene_state,
                    rig_overrides,
                    inherited_color,
                ) {
                    primitives.push(primitive);
                }
            }
        }
        placements.push(q0glblend::VectorMaskedPlacement {
            primitives,
            blend_mode: active.fx.blend_mode,
            opacity: active.fx.opacity.clamp(0.0, 1.0) * mask_opacity,
        });
    }
    Some((masks, placements))
}

/// Whether every masked layer this frame shows can be cut on the GPU.
fn gpu_masks_supported(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    parent: Affine,
    depth: u8,
    cache: &mut TextureCache,
    scene_state: &RuntimeSceneState,
) -> bool {
    if depth > Q0RG_RECURSION_LIMIT {
        return true;
    }
    let Some(q) = find_q0rg(project, cache, q0rg_id) else {
        return true;
    };
    let local_frame = if q.frame_count > 0 {
        frame % q.frame_count
    } else {
        0
    };
    let rigged = find_rig(project, cache, q0rg_id).is_some();
    for layer in &q.layers {
        if !project.layer_is_visible(q0rg_id, layer.layer_id)
            || is_mask_layer(project, q0rg_id, layer.layer_id)
        {
            continue;
        }
        if !active_clipping_masks(project, q, layer.layer_id, local_frame, cache).is_empty() {
            // Complex contents have their own cropped fallback now. Do not
            // build every mask/placement mesh once here and again when drawing.
            if rigged {
                return false;
            }
            continue;
        }
        for active in active_states(project, cache, q0rg_id, layer, local_frame) {
            let Some(placement) = layer.placements.get(active.index) else {
                continue;
            };
            let Target::Q0rg(child_id) = placement.target else {
                continue;
            };
            let mut visual = active.fx;
            visual.tint = None;
            // Filtered symbols are drawn whole by their own renderer.
            if child_id == q0rg_id || !visual.is_identity() {
                continue;
            }
            let key = InstanceKey::new(q0rg_id, placement.instance_id);
            let fallback = q0s_format::v2::resolve_q0rg_playback_frame(
                project,
                child_id,
                local_frame,
                active.playback_start_frame,
                active.fx.q0rg_playback,
            );
            let (child_frame, child_scene) = scene_state.child_context(key, fallback);
            let transform = Affine::compose(
                parent,
                scene_state.effective_affine(key, Affine::from_transform(active.transform)),
            );
            if !gpu_masks_supported(
                project,
                child_id,
                child_frame,
                transform,
                depth + 1,
                cache,
                child_scene,
            ) {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn paint_asset(
    painter: &Painter,
    ctx: &Context,
    asset: &Asset,
    appearance: Option<&VectorAppearance>,
    transform: Affine,
    view: &StageView,
    cache: &mut TextureCache,
    elapsed_host_frames: u16,
    host_fps: u16,
    color_transform: q0glblend::ColorTransform,
    batch: &mut GradientBatch,
) {
    match asset {
        Asset::Bitmap(b) => {
            batch.flush(painter);
            let texture = bitmap_texture(cache, ctx, b);
            let (w, h) = (f32::from(b.width), f32::from(b.height));
            let mesh = image_quad(texture.id(), w, h, transform, view);
            q0glblend::paint_mesh_color(painter, mesh, color_transform);
        }
        Asset::Q0v(v) => {
            batch.flush(painter);
            let Some((texture, w, h)) =
                video_frame_texture(cache, ctx, v, elapsed_host_frames, host_fps)
            else {
                return;
            };
            let mesh = image_quad(texture.id(), w, h, transform, view);
            q0glblend::paint_mesh_color(painter, mesh, color_transform);
        }
        Asset::Raster(raster) => {
            batch.flush(painter);
            let screen_scale = transform.uniform_scale() * view.scale;
            let meshes = cache.raster.meshes(
                ctx,
                raster,
                |p| stage_to_screen(transform.apply(p), view),
                screen_scale,
                Color32::WHITE,
                Some(ctx.screen_rect()),
            );
            for mesh in meshes {
                q0glblend::paint_mesh_color(painter, mesh, color_transform);
            }
        }
        // Models are drawn by the 3D pass.
        Asset::Rig(_) | Asset::Model(_) => {}
        Asset::Vector(v) => {
            if solid_appearance(appearance) {
                for primitive in
                    vector_primitives(v, appearance, transform, view, cache, color_transform)
                {
                    paint_primitive(painter, batch, primitive);
                }
                return;
            }
            let mut body_drawn = false;
            if let Some(appearance) = appearance {
                if let q0s_format::v2::VectorMaterial::SoftHalo { radius, opacity } =
                    appearance.material
                {
                    if appearance.erase_mask.is_empty()
                        && appearance.clip_mask.is_empty()
                        && appearance.material_source.is_empty()
                        && v.stroke.is_none()
                    {
                        if let Some(fill) = v.fill {
                            let primitives = vector_primitives(
                                v,
                                Some(appearance),
                                transform,
                                view,
                                cache,
                                color_transform,
                            );
                            if !primitives.is_empty() {
                                let fill_color = color_transform.apply(rgba_to_color32(fill));
                                let [r, g, b, a] = fill_color.to_srgba_unmultiplied();
                                let glow_radius = (radius.max(0.0)
                                    * transform.uniform_scale().abs()
                                    * view.scale.abs())
                                .max(0.0);
                                let gpu_fx = q0glblend::VectorGroupFx {
                                    blur_radius_points: [0.0, 0.0],
                                    blur_quality: 1,
                                    glow_radius_points: [glow_radius, glow_radius],
                                    glow_quality: 3,
                                    glow_color: Color32::from_rgb(r, g, b),
                                    glow_strength: (f32::from(a) / 255.0) * opacity.clamp(0.0, 1.0),
                                };
                                batch.flush(painter);
                                q0glblend::paint_vector_group_fx_cached_on_opaque_backdrop(
                                    painter,
                                    primitives,
                                    BlendMode::Normal,
                                    1.0,
                                    gpu_fx,
                                );
                                return;
                            }
                        }
                    }
                    // Fallback halo tile lives in field space (matching raster.rs).
                    if v.fill.is_some() {
                        let field_transform =
                            Affine::compose(transform, appearance.field_transform);
                        let desired_ppu = (field_transform.uniform_scale().abs()
                            * view.scale.abs()
                            * ctx.pixels_per_point())
                        .clamp(0.5, 8.0);
                        let quantized = (desired_ppu * 2.0).ceil().clamp(1.0, 16.0) as u16;
                        let key = (v.asset_id, quantized, true);
                        if !cache.appearance_textures.contains_key(&key) {
                            if cache.appearance_textures.len() >= 128 {
                                cache.appearance_textures.clear();
                            }
                            if let Some(tile) = q0s_format::raster::rasterize_vector_halo_local(
                                v,
                                appearance,
                                f32::from(quantized) * 0.5,
                            ) {
                                let image = ColorImage::from_rgba_unmultiplied(
                                    [tile.width as usize, tile.height as usize],
                                    &tile.rgba,
                                );
                                let texture = ctx.load_texture(
                                    format!("q0player_halo_{}_{}", v.asset_id, quantized),
                                    image,
                                    TextureOptions::LINEAR,
                                );
                                cache.appearance_textures.insert(
                                    key,
                                    CachedAppearanceTexture {
                                        texture,
                                        local_min: tile.local_min,
                                        local_size: Vec2::new(
                                            tile.width as f32 / tile.pixels_per_unit,
                                            tile.height as f32 / tile.pixels_per_unit,
                                        ),
                                    },
                                );
                            }
                        }
                        if let Some(cached) = cache.appearance_textures.get(&key) {
                            batch.flush(painter);
                            let local_min = cached.local_min;
                            let local_max = Vec2::new(
                                local_min.x + cached.local_size.x,
                                local_min.y + cached.local_size.y,
                            );
                            let mut mesh = Mesh::with_texture(cached.texture.id());
                            for (corner, uv) in [
                                (local_min, pos2(0.0, 0.0)),
                                (Vec2::new(local_max.x, local_min.y), pos2(1.0, 0.0)),
                                (local_max, pos2(1.0, 1.0)),
                                (Vec2::new(local_min.x, local_max.y), pos2(0.0, 1.0)),
                            ] {
                                mesh.vertices.push(Vertex {
                                    pos: stage_to_screen(field_transform.apply(corner), view),
                                    uv,
                                    color: Color32::WHITE,
                                });
                            }
                            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                            q0glblend::paint_mesh_color(painter, mesh, color_transform);
                        }
                    }
                }
                if v.fill.is_some()
                    && (!appearance.erase_mask.is_empty() || !appearance.clip_mask.is_empty())
                {
                    // Masked/clipped body lives in vector local space (`transform`),
                    // while `rasterize_vector_body_local` maps clip/erase/gradient
                    // from field space via `appearance.field_transform`.
                    let desired_ppu = (transform.uniform_scale().abs()
                        * view.scale.abs()
                        * ctx.pixels_per_point())
                    .clamp(0.5, 8.0);
                    let quantized = (desired_ppu * 2.0).ceil().clamp(1.0, 16.0) as u16;
                    let key = (v.asset_id, quantized, false);
                    if !cache.appearance_textures.contains_key(&key) {
                        if cache.appearance_textures.len() >= 128 {
                            cache.appearance_textures.clear();
                        }
                        if let Some(tile) = q0s_format::raster::rasterize_vector_body_local(
                            v,
                            appearance,
                            f32::from(quantized) * 0.5,
                        ) {
                            let image = ColorImage::from_rgba_unmultiplied(
                                [tile.width as usize, tile.height as usize],
                                &tile.rgba,
                            );
                            let texture = ctx.load_texture(
                                format!("q0player_body_{}_{}", v.asset_id, quantized),
                                image,
                                TextureOptions::LINEAR,
                            );
                            cache.appearance_textures.insert(
                                key,
                                CachedAppearanceTexture {
                                    texture,
                                    local_min: tile.local_min,
                                    local_size: Vec2::new(
                                        tile.width as f32 / tile.pixels_per_unit,
                                        tile.height as f32 / tile.pixels_per_unit,
                                    ),
                                },
                            );
                        }
                    }
                    if let Some(cached) = cache.appearance_textures.get(&key) {
                        batch.flush(painter);
                        let local_min = cached.local_min;
                        let local_max = Vec2::new(
                            local_min.x + cached.local_size.x,
                            local_min.y + cached.local_size.y,
                        );
                        let mut mesh = Mesh::with_texture(cached.texture.id());
                        for (corner, uv) in [
                            (local_min, pos2(0.0, 0.0)),
                            (Vec2::new(local_max.x, local_min.y), pos2(1.0, 0.0)),
                            (local_max, pos2(1.0, 1.0)),
                            (Vec2::new(local_min.x, local_max.y), pos2(0.0, 1.0)),
                        ] {
                            mesh.vertices.push(Vertex {
                                pos: stage_to_screen(transform.apply(corner), view),
                                uv,
                                color: Color32::WHITE,
                            });
                        }
                        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                        q0glblend::paint_mesh_color(painter, mesh, color_transform);
                        body_drawn = true;
                    }
                }
            }
            // Fill every closed contour in one tessellation pass. A vector asset
            // can contain an exterior plus oppositely-wound hole contours; filling
            // each PathShape independently destroys those holes. egui 0.27 also
            // assumes PathShape fills are convex, which produces the old giant
            // diagonal "lasso" fans for concave brush graphics.
            if !body_drawn {
                if let Some(primitive) =
                    gradient_primitive(v, appearance, transform, view, cache, color_transform)
                {
                    paint_primitive(painter, batch, primitive);
                    batch.flush(painter);
                } else {
                    batch.flush(painter);
                    let contours = |map_point: &dyn Fn(Vec2) -> Pos2| -> Vec<Vec<Pos2>> {
                        v.paths
                            .iter()
                            .filter(|path| path.closed)
                            .map(|path| {
                                flatten_path(path, BEZIER_SAMPLES)
                                    .into_iter()
                                    .map(map_point)
                                    .collect()
                            })
                            .collect()
                    };
                    if let Some(appearance) =
                        appearance.filter(|appearance| appearance.fill_gradient.is_some())
                    {
                        paint_complex_gradient_color(
                            painter,
                            &contours(&|point| pos2(point.x, point.y)),
                            appearance.fill_gradient.as_ref().unwrap(),
                            appearance.field_transform,
                            transform,
                            view,
                            color_transform,
                        );
                    } else if let Some(fill) = v.fill {
                        let color = color_transform.apply(rgba_to_color32(fill));
                        if color != Color32::TRANSPARENT {
                            paint_complex_fill(
                                painter,
                                &contours(&|point| stage_to_screen(transform.apply(point), view)),
                                color,
                            );
                        }
                    }
                }
            }

            // Stroke width is logical (stage units). Multiply by the
            // composed transform's area scale so a 2× scaled placement
            // shows 2×-thick outlines, then by view.scale for the
            // stage→screen mapping.
            let Some(stroke) = v.stroke else { return };
            let width = stroke.width * transform.uniform_scale() * view.scale;
            if width <= 0.0 {
                return;
            }
            for path in &v.paths {
                let mut polyline_local = flatten_path(path, BEZIER_SAMPLES);
                if path.closed {
                    drop_duplicate_closing_point_vec2(&mut polyline_local);
                }
                if polyline_local.len() < 2 {
                    continue;
                }
                let polyline_screen: Vec<Pos2> = polyline_local
                    .iter()
                    .map(|p| stage_to_screen(transform.apply(*p), view))
                    .collect();
                if let Some(mut mesh) = styled_stroke_mesh(
                    &polyline_screen,
                    width,
                    path.closed,
                    rgba_to_color32(stroke.color),
                    stroke.cap,
                    stroke.join,
                ) {
                    if !path.closed && matches!(stroke.cap, q0s_format::geom::CapShape::Round) {
                        append_round_caps(
                            &mut mesh,
                            &polyline_screen,
                            width,
                            rgba_to_color32(stroke.color),
                        );
                    }
                    q0glblend::paint_mesh_color(painter, mesh, color_transform);
                }
            }
        }
    }
}

fn paint_complex_gradient_color(
    painter: &Painter,
    contours: &[Vec<Pos2>],
    gradient: &GradientFill,
    field_transform: Affine,
    transform: Affine,
    view: &StageView,
    color_transform: q0glblend::ColorTransform,
) {
    let mut effective = gradient.clone();
    effective.transform = Affine::compose(field_transform, gradient.transform);
    let gradient = &effective;
    let Some(buffers) = tessellate_complex_fill(contours) else {
        return;
    };
    let mut mesh = Mesh::default();
    for triangle in buffers.indices.as_chunks::<3>().0.iter() {
        let local = [
            Vec2::new(
                buffers.vertices[triangle[0] as usize].x,
                buffers.vertices[triangle[0] as usize].y,
            ),
            Vec2::new(
                buffers.vertices[triangle[1] as usize].x,
                buffers.vertices[triangle[1] as usize].y,
            ),
            Vec2::new(
                buffers.vertices[triangle[2] as usize].x,
                buffers.vertices[triangle[2] as usize].y,
            ),
        ];
        emit_gradient_triangle(&mut mesh, local, gradient, transform, view, 0);
    }
    if !mesh.indices.is_empty() {
        q0glblend::paint_mesh_color(painter, mesh, color_transform);
    }
}

fn gradient_color_error(actual: Rgba, expected: Rgba) -> u8 {
    [
        actual.r.abs_diff(expected.r),
        actual.g.abs_diff(expected.g),
        actual.b.abs_diff(expected.b),
        actual.a.abs_diff(expected.a),
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
}

fn average_gradient_color(a: Rgba, b: Rgba) -> Rgba {
    let avg = |left: u8, right: u8| ((u16::from(left) + u16::from(right)) / 2) as u8;
    Rgba {
        r: avg(a.r, b.r),
        g: avg(a.g, b.g),
        b: avg(a.b, b.b),
        a: avg(a.a, b.a),
    }
}

fn emit_gradient_triangle(
    mesh: &mut Mesh,
    triangle: [Vec2; 3],
    gradient: &GradientFill,
    transform: Affine,
    view: &StageView,
    depth: u8,
) {
    let colors = triangle.map(|point| gradient.sample(point));
    let ab = Vec2::new(
        (triangle[0].x + triangle[1].x) * 0.5,
        (triangle[0].y + triangle[1].y) * 0.5,
    );
    let bc = Vec2::new(
        (triangle[1].x + triangle[2].x) * 0.5,
        (triangle[1].y + triangle[2].y) * 0.5,
    );
    let ca = Vec2::new(
        (triangle[2].x + triangle[0].x) * 0.5,
        (triangle[2].y + triangle[0].y) * 0.5,
    );
    let error = [
        gradient_color_error(
            gradient.sample(ab),
            average_gradient_color(colors[0], colors[1]),
        ),
        gradient_color_error(
            gradient.sample(bc),
            average_gradient_color(colors[1], colors[2]),
        ),
        gradient_color_error(
            gradient.sample(ca),
            average_gradient_color(colors[2], colors[0]),
        ),
    ]
    .into_iter()
    .max()
    .unwrap_or(0);
    if error > 3 && depth < 5 {
        emit_gradient_triangle(
            mesh,
            [triangle[0], ab, ca],
            gradient,
            transform,
            view,
            depth + 1,
        );
        emit_gradient_triangle(
            mesh,
            [ab, triangle[1], bc],
            gradient,
            transform,
            view,
            depth + 1,
        );
        emit_gradient_triangle(
            mesh,
            [ca, bc, triangle[2]],
            gradient,
            transform,
            view,
            depth + 1,
        );
        emit_gradient_triangle(mesh, [ab, bc, ca], gradient, transform, view, depth + 1);
        return;
    }
    let Ok(base) = u32::try_from(mesh.vertices.len()) else {
        return;
    };
    for (point, color) in triangle.into_iter().zip(colors) {
        mesh.vertices.push(Vertex {
            pos: stage_to_screen(transform.apply(point), view),
            uv: Pos2::ZERO,
            color: rgba_to_color32(color),
        });
    }
    mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
}

/// Draws what live physics and particles add over the movie: liquid
/// surfaces and particles, in the same stage space the frame was painted in.
#[allow(clippy::too_many_arguments)]
pub fn paint_live_draws(
    painter: &Painter,
    ctx: &Context,
    project: &ProjectV2,
    target_rect: Rect,
    cache: &mut TextureCache,
    live: &crate::LiveDraws,
    rig_overrides: &q0s_format::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) {
    use q0s_format::particles::ParticleLook;

    let stage_w = project.meta.stage_width.max(1) as f32;
    let stage_h = project.meta.stage_height.max(1) as f32;
    let scale = (target_rect.width() / stage_w)
        .min(target_rect.height() / stage_h)
        .max(0.001);
    let drawn = egui::vec2(stage_w * scale, stage_h * scale);
    let origin = pos2(
        target_rect.center().x - drawn.x * 0.5,
        target_rect.center().y - drawn.y * 0.5,
    );
    let clipped = painter.with_clip_rect(
        painter
            .clip_rect()
            .intersect(Rect::from_min_size(origin, drawn)),
    );
    let painter = &clipped;
    let view = StageView { origin, scale };
    let to_screen = |x: f32, y: f32| pos2(origin.x + x * scale, origin.y + y * scale);
    let color_of = |rgba: Rgba| Color32::from_rgba_unmultiplied(rgba.r, rgba.g, rgba.b, rgba.a);

    for (outlines, color) in &live.liquids {
        let contours = outlines
            .iter()
            .map(|outline| outline.iter().map(|p| to_screen(p[0], p[1])).collect())
            .collect::<Vec<Vec<Pos2>>>();
        paint_complex_fill(painter, &contours, color_of(*color));
    }

    for (strokes, color) in &live.links {
        for stroke in strokes {
            let points = stroke
                .points
                .iter()
                .map(|p| to_screen(p[0], p[1]))
                .collect::<Vec<_>>();
            if let Some(mesh) = styled_stroke_mesh(
                &points,
                stroke.width * scale,
                stroke.closed,
                color_of(*color),
                q0s_format::geom::CapShape::Round,
                q0s_format::geom::JoinShape::Round,
            ) {
                painter.add(Shape::mesh(mesh));
            }
            // The mesh leaves ends flat; round them like the baked drawings.
            if let (false, Some(first), Some(last)) = (stroke.closed, points.first(), points.last())
            {
                for end in [*first, *last] {
                    painter.circle_filled(end, stroke.width * scale * 0.5, color_of(*color));
                }
            }
        }
    }

    for particle in &live.particles {
        let style = particle.style;
        let [x, y] = particle.position;
        match particle.look {
            // Library items keep their own colours; at runtime they are
            // drawn at full opacity.
            ParticleLook::Item(target) => {
                let affine = Affine::from_transform(q0s_format::v2::Transform2D {
                    tx: x,
                    ty: y,
                    sx: (style.size * style.stretch).max(0.001),
                    sy: style.size.max(0.001),
                    rotation: style.rotation,
                    ..q0s_format::v2::Transform2D::IDENTITY
                });
                let mut batch = GradientBatch::default();
                match target {
                    Target::Asset(id) => {
                        if let Some(asset) = find_asset(project, cache, id) {
                            paint_asset(
                                painter,
                                ctx,
                                asset,
                                project.asset_appearances.get(&id),
                                affine,
                                &view,
                                cache,
                                0,
                                project.meta.fps.max(1),
                                q0glblend::ColorTransform::default(),
                                &mut batch,
                            );
                        }
                    }
                    Target::Q0rg(id) => paint_q0rg(
                        painter,
                        ctx,
                        project,
                        id,
                        0,
                        affine,
                        &view,
                        0,
                        cache,
                        rig_overrides,
                        scene_state,
                        q0glblend::ColorTransform::default(),
                        &mut q0glblend::Stage3d::off(),
                        &mut batch,
                    ),
                }
                batch.flush(painter);
            }
            look => {
                painter.add(Shape::Mesh(particle_mesh(
                    look,
                    to_screen(x, y),
                    style,
                    scale,
                )));
            }
        }
    }
}

/// One built-in particle as a screen-space mesh. Additive particles carry
/// no alpha: under premultiplied blending that adds their light to what is
/// behind instead of covering it.
fn particle_mesh(
    look: q0s_format::particles::ParticleLook,
    centre: Pos2,
    style: q0physics::particles::ParticleStyle,
    scale: f32,
) -> Mesh {
    use q0s_format::particles::ParticleLook;

    let Rgba { r, g, b, a } = style.color;
    let paint = |strength: f32| -> Color32 {
        let alpha = (f32::from(a) * strength).round().clamp(0.0, 255.0) as u8;
        let color = Color32::from_rgba_unmultiplied(r, g, b, alpha);
        if style.additive {
            let [pr, pg, pb, _] = color.to_array();
            Color32::from_rgba_premultiplied(pr, pg, pb, 0)
        } else {
            color
        }
    };
    let half = style.size * 0.5 * scale;
    let stretch = style.stretch.max(0.01);
    let (sin, cos) = style.rotation.sin_cos();
    // Local units of half the particle's size, stretched along its x.
    let at = |x: f32, y: f32| {
        let (x, y) = (x * half * stretch, y * half);
        pos2(centre.x + cos * x - sin * y, centre.y + sin * x + cos * y)
    };
    let segments = ((half * stretch * 0.8) as usize).clamp(12, 48);
    let circle = |radius: f32| -> Vec<Pos2> {
        (0..segments)
            .map(|index| {
                let angle = index as f32 * std::f32::consts::TAU / segments as f32;
                at(angle.cos() * radius, angle.sin() * radius)
            })
            .collect()
    };
    let mut mesh = Mesh::default();
    match look {
        ParticleLook::Glow => {
            // The same soft falloff the editor bakes as a radial gradient.
            let rings = [(0.2, 0.9), (0.45, 0.55), (0.7, 0.2), (1.0, 0.0)];
            mesh.colored_vertex(centre, paint(1.0));
            let mut previous: Option<u32> = None;
            for (radius, strength) in rings {
                let first = mesh.vertices.len() as u32;
                for point in circle(radius) {
                    mesh.colored_vertex(point, paint(strength));
                }
                let n = segments as u32;
                for i in 0..n {
                    let j = (i + 1) % n;
                    match previous {
                        None => mesh.add_triangle(0, first + i, first + j),
                        Some(inner) => {
                            mesh.add_triangle(inner + i, first + i, first + j);
                            mesh.add_triangle(inner + i, first + j, inner + j);
                        }
                    }
                }
                previous = Some(first);
            }
        }
        ParticleLook::Ring => {
            let feather = 1.0 / half.max(1.0);
            let rings = [
                (0.72 - feather, 0.0),
                (0.72, 1.0),
                (1.0, 1.0),
                (1.0 + feather, 0.0),
            ];
            let n = segments as u32;
            for (index, (radius, strength)) in rings.into_iter().enumerate() {
                for point in circle(radius) {
                    mesh.colored_vertex(point, paint(strength));
                }
                if index > 0 {
                    let inner = (index as u32 - 1) * n;
                    let outer = index as u32 * n;
                    for i in 0..n {
                        let j = (i + 1) % n;
                        mesh.add_triangle(inner + i, outer + i, outer + j);
                        mesh.add_triangle(inner + i, outer + j, inner + j);
                    }
                }
            }
        }
        _ => {
            let outline = match look {
                ParticleLook::Square => {
                    vec![at(-1.0, -1.0), at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0)]
                }
                ParticleLook::Star => (0..10)
                    .map(|index| {
                        let radius = if index % 2 == 0 { 1.0 } else { 0.4 };
                        let angle = -std::f32::consts::FRAC_PI_2
                            + index as f32 * std::f32::consts::PI / 5.0;
                        at(angle.cos() * radius, angle.sin() * radius)
                    })
                    .collect(),
                ParticleLook::Spark => {
                    vec![at(1.0, 0.0), at(0.0, 0.3), at(-1.0, 0.0), at(0.0, -0.3)]
                }
                _ => circle(1.0),
            };
            fan_with_feather(&mut mesh, centre, &outline, paint(1.0));
        }
    }
    mesh
}

/// Fills `outline`, which every ray from `centre` crosses once, with a
/// one-pixel fade around its edge for antialiasing.
fn fan_with_feather(mesh: &mut Mesh, centre: Pos2, outline: &[Pos2], color: Color32) {
    let n = outline.len() as u32;
    if n < 3 {
        return;
    }
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(centre, color);
    for point in outline {
        mesh.colored_vertex(*point, color);
    }
    for point in outline {
        let away = *point - centre;
        let length = away.length().max(1.0e-3);
        mesh.colored_vertex(*point + away / length, Color32::TRANSPARENT);
    }
    for i in 0..n {
        let j = (i + 1) % n;
        let (edge_i, edge_j) = (base + 1 + i, base + 1 + j);
        let (soft_i, soft_j) = (base + 1 + n + i, base + 1 + n + j);
        mesh.add_triangle(base, edge_i, edge_j);
        mesh.add_triangle(edge_i, edge_j, soft_j);
        mesh.add_triangle(edge_i, soft_j, soft_i);
    }
}

fn paint_complex_fill(painter: &Painter, contours: &[Vec<Pos2>], color: Color32) {
    let Some(buffers) = tessellate_complex_fill(contours) else {
        return;
    };
    let mut mesh = Mesh::default();
    for point in buffers.vertices {
        mesh.vertices.push(Vertex {
            pos: Pos2::new(point.x, point.y),
            uv: Pos2::ZERO,
            color,
        });
    }
    mesh.indices = buffers.indices;
    painter.add(Shape::Mesh(mesh));
}

/// An artwork stroke: its corners as the stroke says, its ends flat or
/// square. Round caps share the body mesh and its alpha coverage.
fn styled_stroke_mesh(
    points: &[Pos2],
    width: f32,
    closed: bool,
    color: Color32,
    cap: q0s_format::geom::CapShape,
    join: q0s_format::geom::JoinShape,
) -> Option<Mesh> {
    if points.len() < 2 || !width.is_finite() || width <= 0.0 {
        return None;
    }
    let mut path_builder = lyon_path::Path::builder();
    path_builder.begin(lyon_point(points[0].x, points[0].y));
    for point in &points[1..] {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        path_builder.line_to(lyon_point(point.x, point.y));
    }
    path_builder.end(closed);
    let path = path_builder.build();
    let line_join = match join {
        q0s_format::geom::JoinShape::Miter => LineJoin::Miter,
        q0s_format::geom::JoinShape::Round => LineJoin::Round,
        q0s_format::geom::JoinShape::Bevel => LineJoin::Bevel,
    };
    let line_cap = match cap {
        q0s_format::geom::CapShape::Square => LineCap::Square,
        q0s_format::geom::CapShape::Round => LineCap::Round,
        q0s_format::geom::CapShape::Butt => LineCap::Butt,
    };
    let options = StrokeOptions::default()
        .with_line_width(width)
        .with_line_join(line_join)
        .with_miter_limit(q0s_format::geom::MITER_LIMIT)
        .with_line_cap(line_cap)
        .with_tolerance(0.05);
    let mut buffers: VertexBuffers<lyon_path::math::Point, u32> = VertexBuffers::new();
    StrokeTessellator::new()
        .tessellate_path(
            &path,
            &options,
            &mut BuffersBuilder::new(&mut buffers, Positions),
        )
        .ok()?;
    let mut mesh = Mesh::default();
    for point in buffers.vertices {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(point.x, point.y),
            uv: Pos2::ZERO,
            color,
        });
    }
    mesh.indices = buffers.indices;
    Some(mesh)
}

fn tessellate_complex_fill(
    contours: &[Vec<Pos2>],
) -> Option<VertexBuffers<lyon_path::math::Point, u32>> {
    if contours.is_empty() {
        return None;
    }
    let mut path_builder = lyon_path::Path::builder();
    let mut has_geometry = false;
    for points in contours {
        let mut points = points.clone();
        drop_duplicate_closing_point_pos2(&mut points);
        if points.len() < 3 {
            continue;
        }
        has_geometry = true;
        path_builder.begin(lyon_point(points[0].x, points[0].y));
        for point in &points[1..] {
            path_builder.line_to(lyon_point(point.x, point.y));
        }
        path_builder.end(true);
    }
    if !has_geometry {
        return None;
    }

    let path = path_builder.build();
    let mut buffers: VertexBuffers<lyon_path::math::Point, u32> = VertexBuffers::new();
    let mut tessellator = FillTessellator::new();
    let options = FillOptions::default().with_fill_rule(LyonFillRule::NonZero);
    tessellator
        .tessellate_path(
            &path,
            &options,
            &mut BuffersBuilder::new(&mut buffers, Positions),
        )
        .ok()?;
    Some(buffers)
}

fn drop_duplicate_closing_point_pos2(points: &mut Vec<Pos2>) {
    if points.len() > 1 && points[0].distance_sq(points[points.len() - 1]) <= 1.0e-8 {
        points.pop();
    }
}

fn drop_duplicate_closing_point_vec2(points: &mut Vec<Vec2>) {
    if points.len() > 1 {
        let first = points[0];
        let last = points[points.len() - 1];
        let dx = first.x - last.x;
        let dy = first.y - last.y;
        if dx * dx + dy * dy <= 1.0e-8 {
            points.pop();
        }
    }
}

fn stage_to_screen(p: Vec2, view: &StageView) -> Pos2 {
    pos2(
        view.origin.x + p.x * view.scale,
        view.origin.y + p.y * view.scale,
    )
}

fn rgba_to_color32(c: Rgba) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh_covers_point(
        buffers: &VertexBuffers<lyon_path::math::Point, u32>,
        point: Pos2,
    ) -> bool {
        buffers.indices.as_chunks::<3>().0.iter().any(|triangle| {
            let a = buffers.vertices[triangle[0] as usize];
            let b = buffers.vertices[triangle[1] as usize];
            let c = buffers.vertices[triangle[2] as usize];
            point_in_triangle(point, pos2(a.x, a.y), pos2(b.x, b.y), pos2(c.x, c.y))
        })
    }

    fn point_in_triangle(point: Pos2, a: Pos2, b: Pos2, c: Pos2) -> bool {
        fn cross(a: Pos2, b: Pos2, c: Pos2) -> f32 {
            (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
        }
        const EPSILON: f32 = 1.0e-4;
        let ab = cross(a, b, point);
        let bc = cross(b, c, point);
        let ca = cross(c, a, point);
        let has_negative = ab < -EPSILON || bc < -EPSILON || ca < -EPSILON;
        let has_positive = ab > EPSILON || bc > EPSILON || ca > EPSILON;
        !(has_negative && has_positive)
    }

    #[test]
    fn regression_player_stroke_caps_match_the_editor() {
        use q0s_format::geom::{CapShape, JoinShape};
        let points = [pos2(0.0, 0.0), pos2(320.0, 0.0)];
        let round = styled_stroke_mesh(
            &points,
            64.0,
            false,
            Color32::BLACK,
            CapShape::Round,
            JoinShape::Round,
        )
        .unwrap();
        assert!(round.vertices.len() > 32);
        assert!(round.vertices.iter().any(|v| v.pos.x < -31.9));
        let flat = styled_stroke_mesh(
            &points,
            64.0,
            false,
            Color32::BLACK,
            CapShape::Butt,
            JoinShape::Round,
        )
        .unwrap();
        assert!(flat
            .vertices
            .iter()
            .all(|v| v.pos.x >= -0.001 && v.pos.x <= 320.001));
    }

    #[test]
    fn bounded_open_stroke_does_not_emit_unbounded_hairpin_vertices() {
        let points = vec![
            pos2(2.85, 16.10),
            pos2(2.85, 16.00),
            pos2(2.80, 15.95),
            pos2(2.80, 15.90),
            pos2(2.70, 15.55),
            pos2(4.55, 16.10),
        ];
        for join in [
            q0s_format::geom::JoinShape::Miter,
            q0s_format::geom::JoinShape::Round,
            q0s_format::geom::JoinShape::Bevel,
        ] {
            let mesh = styled_stroke_mesh(
                &points,
                1.0,
                false,
                Color32::WHITE,
                q0s_format::geom::CapShape::Butt,
                join,
            )
            .expect("bounded stroke");
            // A miter may reach its limit past a corner, then turns flat.
            let reach = if join == q0s_format::geom::JoinShape::Miter {
                q0s_format::geom::MITER_LIMIT * 0.5
            } else {
                0.7
            };
            assert!(
                mesh.vertices.iter().all(|v| v.pos.x > 2.7 - reach
                    && v.pos.x < 4.55 + reach
                    && v.pos.y > 15.55 - reach
                    && v.pos.y < 16.10 + reach),
                "{join:?} joins stay near the line"
            );
        }
    }

    #[test]
    fn radial_gradient_reuses_plain_fill_geometry_when_moved_and_scaled() {
        use q0s_format::v2::{
            Anchor, GradientKind, GradientStop, Path, VectorAsset, VectorMaterial,
        };
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![Path {
                anchors: [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
                    .into_iter()
                    .map(|(x, y)| Anchor {
                        point: Vec2::new(x, y),
                        in_handle: None,
                        out_handle: None,
                    })
                    .collect(),
                closed: true,
            }],
            fill: None,
            stroke: None,
        };
        let appearance = VectorAppearance {
            material: VectorMaterial::Solid,
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine {
                tx: 0.5,
                ..Affine::IDENTITY
            },
            fill_gradient: Some(GradientFill {
                kind: GradientKind::Radial,
                stops: vec![
                    GradientStop {
                        position: 0.0,
                        color: Rgba::default(),
                    },
                    GradientStop {
                        position: 1.0,
                        color: Rgba {
                            a: 255,
                            ..Rgba::default()
                        },
                    },
                ],
                transform: Affine::IDENTITY,
            }),
        };
        let view = StageView {
            origin: Pos2::ZERO,
            scale: 3.0,
        };
        let mut cache = TextureCache::default();
        let first = gradient_primitive(
            &vector,
            Some(&appearance),
            Affine::IDENTITY,
            &view,
            &mut cache,
            Default::default(),
        )
        .unwrap();
        let moved = Affine {
            tx: 2.0,
            ..Affine::IDENTITY
        };
        let second = gradient_primitive(
            &vector,
            Some(&appearance),
            moved,
            &view,
            &mut cache,
            Default::default(),
        )
        .unwrap();
        let (
            VectorGroupPrimitive::Gradient { mesh: first, .. },
            VectorGroupPrimitive::Gradient {
                mesh: second,
                paint,
            },
        ) = (first, second)
        else {
            panic!("radial gradients use a shader");
        };
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(second.indices.len(), 6);
        assert_eq!(paint.transform.target_origin, pos2(6.0, 0.0));
        assert_eq!(paint.gradient_inverse, [1.0, 0.0, 0.0, 1.0, -0.5, 0.0]);
    }

    #[test]
    fn radial_gradient_mesh_subdivides_and_samples_transparent_interior() {
        let gradient = GradientFill {
            kind: q0s_format::v2::GradientKind::Radial,
            stops: vec![
                q0s_format::v2::GradientStop {
                    position: 0.0,
                    color: Rgba {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 0,
                    },
                },
                q0s_format::v2::GradientStop {
                    position: 1.0,
                    color: Rgba {
                        r: 0,
                        g: 0,
                        b: 255,
                        a: 255,
                    },
                },
            ],
            transform: Affine::IDENTITY,
        };
        let view = StageView {
            origin: pos2(0.0, 0.0),
            scale: 1.0,
        };
        let mut mesh = Mesh::default();
        emit_gradient_triangle(
            &mut mesh,
            [
                Vec2::new(-1.0, -1.0),
                Vec2::new(1.0, -1.0),
                Vec2::new(0.0, 1.0),
            ],
            &gradient,
            Affine::IDENTITY,
            &view,
            0,
        );
        assert!(
            mesh.vertices.len() > 3,
            "player radial gradient must subdivide curved colour space instead of interpolating only triangle corners"
        );
        assert!(
            mesh.vertices.iter().any(|vertex| vertex.color.a() < 240),
            "player mesh must sample transparent interior gradient stops"
        );
        assert_eq!(mesh.indices.len() % 3, 0);
    }

    #[test]
    fn complex_fill_preserves_oppositely_wound_hole_contour() {
        let exterior = vec![
            pos2(0.0, 0.0),
            pos2(100.0, 0.0),
            pos2(100.0, 100.0),
            pos2(0.0, 100.0),
        ];
        let hole = vec![
            pos2(25.0, 25.0),
            pos2(25.0, 75.0),
            pos2(75.0, 75.0),
            pos2(75.0, 25.0),
        ];
        let buffers = tessellate_complex_fill(&[exterior, hole]).expect("hole tessellation");

        assert!(mesh_covers_point(&buffers, pos2(10.0, 10.0)));
        assert!(!mesh_covers_point(&buffers, pos2(50.0, 50.0)));
    }

    #[test]
    fn concave_fill_does_not_draw_lasso_triangle_across_cutout() {
        let u_shape = vec![
            pos2(0.0, 0.0),
            pos2(100.0, 0.0),
            pos2(100.0, 100.0),
            pos2(60.0, 100.0),
            pos2(60.0, 40.0),
            pos2(40.0, 40.0),
            pos2(40.0, 100.0),
            pos2(0.0, 100.0),
        ];
        let buffers = tessellate_complex_fill(&[u_shape]).expect("concave tessellation");

        assert!(mesh_covers_point(&buffers, pos2(20.0, 80.0)));
        assert!(!mesh_covers_point(&buffers, pos2(50.0, 80.0)));
    }

    #[test]
    fn closed_stroke_drops_duplicate_seam_point() {
        let mut points = vec![
            Vec2::new(0.0, 0.0),
            Vec2::new(10.0, 0.0),
            Vec2::new(10.0, 10.0),
            Vec2::new(0.0, 0.0),
        ];
        drop_duplicate_closing_point_vec2(&mut points);
        assert_eq!(points.len(), 3);
        assert_ne!(points.first(), points.last());
    }
    #[test]
    fn interactive_player_renderer_applies_runtime_scene_overlay_to_nested_q0rg() {
        use q0s_format::runtime_scene::RuntimeSceneState;
        use q0s_format::v2::{
            BitmapAsset, InstanceKey, Layer, Placement, ProjectMeta, Q0rg, Transform2D, Tween,
        };

        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "runtime-gui-overlay".into(),
                fps: 24,
                stage_width: 16,
                stage_height: 16,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Bitmap(BitmapAsset {
                asset_id: 1,
                width: 2,
                height: 2,
                rgba: [255, 0, 0, 255].repeat(4).into(),
            })],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![
                Q0rg {
                    q0rg_id: 1,
                    name: "Stage".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 1,
                        timeline_frame_count: None,
                        name: "player".into(),
                        explicit_keyframes: vec![0],
                        placements: vec![Placement {
                            pivot: None,
                            instance_id: 7,
                            frame: 0,
                            target: Target::Q0rg(2),
                            transform: Transform2D {
                                tx: 2.0,
                                ty: 3.0,
                                ..Transform2D::IDENTITY
                            },
                            tween: Tween::None,
                            fx: Default::default(),
                        }],
                    }],
                },
                Q0rg {
                    q0rg_id: 2,
                    name: "PlayerSymbol".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 2,
                        timeline_frame_count: None,
                        name: "body".into(),
                        explicit_keyframes: vec![0],
                        placements: vec![Placement {
                            pivot: None,
                            instance_id: 8,
                            frame: 0,
                            target: Target::Asset(1),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: Default::default(),
                        }],
                    }],
                },
            ],
        };

        let render_min_mesh_x = |scene: &RuntimeSceneState| {
            let context = Context::default();
            let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(64.0, 64.0));
            let mut cache = TextureCache::default();
            FLUSHED_RUN_BOUNDS.with(|bounds| bounds.borrow_mut().clear());
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(target),
                    ..Default::default()
                },
                |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Middle,
                        egui::Id::new("runtime-overlay-render-test"),
                    ));
                    paint_v2_frame_with_runtime_overrides(
                        &painter,
                        ctx,
                        &project,
                        1,
                        0,
                        target,
                        &mut cache,
                        false,
                        &q0s_format::rig::RigRuntimeOverrides::new(),
                        scene,
                    );
                },
            );
            let mesh_min = output
                .shapes
                .iter()
                .flat_map(|clipped| match &clipped.shape {
                    Shape::Mesh(mesh) => mesh.vertices.iter().map(|vertex| vertex.pos.x).collect(),
                    _ => Vec::new(),
                })
                .fold(f32::INFINITY, f32::min);
            FLUSHED_RUN_BOUNDS.with(|bounds| {
                bounds
                    .borrow()
                    .iter()
                    .map(|rect| rect.min.x)
                    .fold(mesh_min, f32::min)
            })
        };

        let authored = RuntimeSceneState::new();
        let authored_x = render_min_mesh_x(&authored);
        assert!(authored_x.is_finite());

        let mut moved = RuntimeSceneState::new();
        moved.set_position(InstanceKey::new(1, 7), 8.0, 3.0);
        let moved_x = render_min_mesh_x(&moved);

        // 16 stage units fit into 64 screen points, so the +6 stage-unit
        // runtime move must become exactly +24 screen points in the GUI mesh.
        assert!(
            ((moved_x - authored_x) - 24.0).abs() < 0.01,
            "authored_x={authored_x}, moved_x={moved_x}"
        );
    }

    #[test]
    fn interactive_player_renderer_omits_hidden_layers() {
        use q0s_format::v2::{
            BitmapAsset, Layer, LayerKey, LayerMetadata, Placement, ProjectMeta, Q0rg, Transform2D,
            Tween,
        };

        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "hidden-player-layer".into(),
                fps: 24,
                stage_width: 16,
                stage_height: 16,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Bitmap(BitmapAsset {
                asset_id: 1,
                width: 2,
                height: 2,
                rgba: [255, 0, 0, 255].repeat(4).into(),
            })],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: std::collections::HashMap::new(),
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![Placement {
                        pivot: None,
                        instance_id: 0,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D::IDENTITY,
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };

        let painted_shape_count = |project: &ProjectV2| {
            let context = Context::default();
            let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(64.0, 64.0));
            let mut cache = TextureCache::default();
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(target),
                    ..Default::default()
                },
                |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Middle,
                        egui::Id::new("hidden-layer-render-test"),
                    ));
                    paint_v2_frame(&painter, ctx, project, 1, 0, target, &mut cache, false);
                },
            );
            output.shapes.len()
        };

        assert!(
            painted_shape_count(&project) > 0,
            "visible layer must paint"
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                hidden: true,
                ..Default::default()
            },
        );
        assert_eq!(
            painted_shape_count(&project),
            0,
            "hidden layer must emit no interactive player shapes"
        );
    }

    #[test]
    fn blank_mask_frames_keep_the_artwork_visible() {
        use q0s_format::v2::{
            BitmapAsset, Layer, LayerKey, LayerKind, LayerMetadata, Placement, ProjectMeta, Q0rg,
            Transform2D, Tween,
        };

        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "blank-mask-player".into(),
                fps: 24,
                stage_width: 16,
                stage_height: 16,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Bitmap(BitmapAsset {
                asset_id: 1,
                width: 2,
                height: 2,
                rgba: [255, 0, 0, 255].repeat(4).into(),
            })],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: std::collections::HashMap::new(),
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 8,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![Placement {
                        pivot: None,
                        instance_id: 0,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D::IDENTITY,
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };
        let mut mask = project.q0rgs[0].layers[0].clone();
        mask.layer_id = 2;
        mask.name = "mask".into();
        mask.explicit_keyframes = vec![0, 1, 3];
        mask.timeline_frame_count = Some(5);
        let mut transparent = mask.placements[0].clone();
        transparent.frame = 3;
        transparent.target = Target::Asset(2);
        mask.placements.push(transparent);
        project.assets.push(Asset::Bitmap(BitmapAsset {
            asset_id: 2,
            width: 2,
            height: 2,
            rgba: vec![0; 16].into(),
        }));
        project.q0rgs[0].layers.push(mask);
        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                mask_layer_id: Some(2),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            LayerKey::new(1, 2),
            LayerMetadata {
                kind: LayerKind::Mask,
                ..Default::default()
            },
        );
        let context = Context::default();
        let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(16.0, 16.0));
        let mut cache = TextureCache::default();
        // Exercise the blank keyframe, its hold, a transparent active mask,
        // the end of its duration, and seeking back with a warm cache.
        for (frame, visible, clipped) in [
            (0, true, true),
            (1, true, false),
            (2, true, false),
            (3, false, true),
            (4, false, true),
            (5, true, false),
            (7, true, false),
            (0, true, true),
            (2, true, false),
        ] {
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(target),
                    ..Default::default()
                },
                |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Middle,
                        egui::Id::new("blank-mask-test"),
                    ));
                    paint_v2_frame(&painter, ctx, &project, 1, frame, target, &mut cache, false);
                },
            );
            let painted = output
                .shapes
                .iter()
                .any(|shape| matches!(shape.shape, Shape::Mesh(_) | Shape::Callback(_)));
            assert_eq!(painted, visible, "frame {frame}: GPU artwork visibility");
            let callback = output
                .shapes
                .iter()
                .any(|shape| matches!(shape.shape, Shape::Callback(_)));
            assert_eq!(callback, visible && clipped, "frame {frame}: GPU clipping");
            let reference =
                q0s_format::raster::rasterize_q0rg_frame(&project, 1, frame, 16, 16, 1, [0; 4]);
            assert_eq!(
                reference.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
                visible,
                "frame {frame}: reference visibility"
            );
        }

        // Fading the whole masked symbol must preserve the mask without
        // producing a new software texture for each opacity.
        let mut placement = project.q0rgs[0].layers[0].placements[0].clone();
        placement.target = Target::Q0rg(1);
        placement.fx.opacity = 0.5;
        project.q0rgs.push(Q0rg {
            q0rg_id: 3,
            name: "fade".into(),
            frame_count: 8,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 3,
                timeline_frame_count: None,
                name: "art".into(),
                explicit_keyframes: Vec::new(),
                placements: vec![placement],
            }],
        });
        let mut cache = TextureCache::default();
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(target),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                paint_v2_frame(&painter, ctx, &project, 3, 0, target, &mut cache, false);
            },
        );
        assert!(cache
            .fx_placement_textures
            .keys()
            .all(|key| key.host_q0rg_id != 3));
        assert_eq!(
            output
                .shapes
                .iter()
                .filter(|shape| matches!(shape.shape, Shape::Callback(_)))
                .count(),
            3,
            "opacity begin, masked content, opacity composite"
        );
    }

    #[test]
    fn interactive_player_uses_authored_camera_only_for_entry_q0rg() {
        use q0s_format::v2::{CameraKey, CameraState, ProjectMeta, Tween};

        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "camera-player".into(),
                fps: 24,
                stage_width: 100,
                stage_height: 80,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: Vec::new(),
        };
        project.runtime.camera.enabled = true;
        project.runtime.camera.keys.push(CameraKey {
            frame: 0,
            state: CameraState {
                center_x: 60.0,
                center_y: 40.0,
                zoom: 2.0,
                rotation: 0.25,
            },
            tween: Tween::None,
        });

        let expected = project.camera_affine_at(0);
        assert_eq!(authored_root_affine(&project, 1, 0), expected);
        assert_eq!(
            authored_root_affine(&project, 2, 0),
            Affine::IDENTITY,
            "nested/local q0rg previews must not receive the project camera twice"
        );
    }

    #[test]
    fn offscreen_vector_asset_is_culled_before_gpu_batch() {
        use q0s_format::v2::{
            Anchor, Layer, Path as VPath, Placement, ProjectMeta, Q0rg, Transform2D, Tween,
            VectorAsset,
        };

        let corner = |x: f32, y: f32| Anchor {
            point: Vec2::new(x, y),
            in_handle: None,
            out_handle: None,
        };
        let square = VPath {
            closed: true,
            anchors: vec![
                corner(0.0, 0.0),
                corner(10.0, 0.0),
                corner(10.0, 10.0),
                corner(0.0, 10.0),
            ],
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "cull-test".into(),
                fps: 24,
                stage_width: 100,
                stage_height: 100,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Vector(VectorAsset {
                asset_id: 1,
                paths: vec![square],
                fill: Some(Rgba {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                stroke: None,
            })],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "root".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![Placement {
                        instance_id: 1,
                        pivot: None,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D {
                            tx: 500.0,
                            ty: 500.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: PlacementFx::default(),
                    }],
                }],
            }],
        };
        let context = Context::default();
        let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 100.0));
        let mut cache = TextureCache::default();
        FLUSHED_RUN_BOUNDS.with(|bounds| bounds.borrow_mut().clear());
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(target),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                paint_v2_frame(&painter, ctx, &project, 1, 0, target, &mut cache, false);
            },
        );
        assert!(FLUSHED_RUN_BOUNDS.with(|bounds| bounds.borrow().is_empty()));
        assert!(output.shapes.is_empty());
    }

    #[test]
    fn soft_halo_and_erase_mask_match_editor_render_paths() {
        use q0s_format::v2::{
            Anchor, Layer, Path as VPath, Placement, ProjectMeta, Q0rg, Transform2D, Tween,
            VectorAsset, VectorMaterial,
        };

        let corner = |x: f32, y: f32| Anchor {
            point: Vec2::new(x, y),
            in_handle: None,
            out_handle: None,
        };
        let rect_path = |x0: f32, y0: f32, x1: f32, y1: f32| VPath {
            closed: true,
            anchors: vec![
                corner(x0, y0),
                corner(x1, y0),
                corner(x1, y1),
                corner(x0, y1),
            ],
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "appearance-test".into(),
                fps: 24,
                stage_width: 100,
                stage_height: 100,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                Asset::Vector(VectorAsset {
                    asset_id: 1,
                    paths: vec![rect_path(10.0, 10.0, 40.0, 40.0)],
                    fill: Some(Rgba {
                        r: 255,
                        g: 100,
                        b: 0,
                        a: 255,
                    }),
                    stroke: None,
                }),
                Asset::Vector(VectorAsset {
                    asset_id: 2,
                    paths: vec![rect_path(50.0, 10.0, 80.0, 40.0)],
                    fill: Some(Rgba {
                        r: 0,
                        g: 120,
                        b: 255,
                        a: 255,
                    }),
                    stroke: None,
                }),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "root".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![
                        Placement {
                            instance_id: 1,
                            pivot: None,
                            frame: 0,
                            target: Target::Asset(1),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: PlacementFx::default(),
                        },
                        Placement {
                            instance_id: 2,
                            pivot: None,
                            frame: 0,
                            target: Target::Asset(2),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: PlacementFx::default(),
                        },
                    ],
                }],
            }],
        };
        project.asset_appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::SoftHalo {
                    radius: 8.0,
                    opacity: 0.7,
                },
                fill_gradient: None,
                field_transform: Affine::IDENTITY,
                erase_mask: Vec::new(),
                clip_mask: Vec::new(),
                material_source: Vec::new(),
            },
        );
        project.asset_appearances.insert(
            2,
            VectorAppearance {
                material: VectorMaterial::Solid,
                fill_gradient: None,
                field_transform: Affine::IDENTITY,
                erase_mask: vec![rect_path(55.0, 15.0, 75.0, 35.0)],
                clip_mask: Vec::new(),
                material_source: Vec::new(),
            },
        );

        let context = Context::default();
        let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 100.0));
        let mut cache = TextureCache::default();
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(target),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                paint_v2_frame(&painter, ctx, &project, 1, 0, target, &mut cache, false);
            },
        );
        // Asset 1 (SoftHalo) stays on GPU callback, never entering CPU appearance cache.
        assert!(cache.appearance_textures.keys().all(|(id, _, _)| *id != 1));
        assert!(output
            .shapes
            .iter()
            .any(|shape| matches!(shape.shape, Shape::Callback(_))));
        // Asset 2 (erase_mask) caches and renders its masked appearance texture.
        assert!(cache
            .appearance_textures
            .keys()
            .any(|(id, _, halo)| *id == 2 && !halo));
        assert!(output
            .shapes
            .iter()
            .any(|shape| matches!(shape.shape, Shape::Mesh(_))));
    }

    #[test]
    fn solid_gradient_with_material_source_and_clipped_field_transform_both_render() {
        use q0s_format::v2::{
            Anchor, Asset, GradientFill, GradientKind, GradientStop, Layer, Path as VPath,
            Placement, ProjectMeta, ProjectV2, Q0rg, Rgba, Target, Transform2D, Tween,
            VectorAppearance, VectorAsset, VectorMaterial,
        };
        let corner = |x: f32, y: f32| Anchor {
            point: Vec2::new(x, y),
            in_handle: None,
            out_handle: None,
        };
        let rect_path = |x0: f32, y0: f32, x1: f32, y1: f32| VPath {
            anchors: vec![
                corner(x0, y0),
                corner(x1, y0),
                corner(x1, y1),
                corner(x0, y1),
            ],
            closed: true,
        };
        let field = Affine {
            a11: 0.5,
            a12: 0.0,
            a21: 0.0,
            a22: 0.5,
            tx: -100.0,
            ty: -150.0,
        };
        // Field-space box [200..260, 300..360] maps via `field` to local [0..30, 0..30].
        let field_box = rect_path(200.0, 300.0, 260.0, 360.0);
        let local_box = rect_path(0.0, 0.0, 30.0, 30.0);
        let grad_app = VectorAppearance {
            material: VectorMaterial::Solid,
            fill_gradient: Some(GradientFill {
                kind: GradientKind::Radial,
                stops: vec![
                    GradientStop {
                        position: 0.0,
                        color: Rgba {
                            r: 72,
                            g: 255,
                            b: 0,
                            a: 255,
                        },
                    },
                    GradientStop {
                        position: 1.0,
                        color: Rgba {
                            r: 13,
                            g: 125,
                            b: 0,
                            a: 255,
                        },
                    },
                ],
                transform: Affine {
                    a11: 30.0,
                    a12: 0.0,
                    a21: 0.0,
                    a22: 30.0,
                    tx: 230.0,
                    ty: 330.0,
                },
            }),
            field_transform: field,
            erase_mask: Vec::new(),
            clip_mask: Vec::new(),
            material_source: vec![field_box.clone()],
        };
        assert!(
            solid_appearance(Some(&grad_app)),
            "Solid gradient with frozen material_source must stay on the GPU gradient path"
        );

        let clip_app = VectorAppearance {
            material: VectorMaterial::Solid,
            fill_gradient: None,
            field_transform: field,
            erase_mask: Vec::new(),
            clip_mask: vec![field_box.clone()],
            material_source: vec![field_box],
        };
        let clipped_vec = VectorAsset {
            asset_id: 2,
            paths: vec![local_box.clone()],
            fill: Some(Rgba {
                r: 72,
                g: 255,
                b: 0,
                a: 255,
            }),
            stroke: None,
        };
        let body = q0s_format::raster::rasterize_vector_body_local(&clipped_vec, &clip_app, 2.0)
            .expect("clipped body tile");
        assert!(
            body.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 200),
            "clipped body with field_transform must not rasterize empty"
        );
        assert!(
            body.local_min.x < 10.0 && body.local_min.y < 10.0,
            "body tile must stay in local vector coordinates, got {:?}",
            body.local_min
        );

        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "grad-clip-test".into(),
                stage_width: 100,
                stage_height: 100,
                fps: 24,
                background_color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                Asset::Vector(VectorAsset {
                    asset_id: 1,
                    paths: vec![local_box],
                    fill: Some(Rgba {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 255,
                    }),
                    stroke: None,
                }),
                Asset::Vector(clipped_vec),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Scene 1".to_string(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "L".to_string(),
                    explicit_keyframes: vec![0],
                    placements: vec![
                        Placement {
                            instance_id: 1,
                            pivot: None,
                            frame: 0,
                            target: Target::Asset(1),
                            transform: Transform2D {
                                tx: 10.0,
                                ty: 10.0,
                                ..Transform2D::IDENTITY
                            },
                            tween: Tween::None,
                            fx: PlacementFx::default(),
                        },
                        Placement {
                            instance_id: 2,
                            pivot: None,
                            frame: 0,
                            target: Target::Asset(2),
                            transform: Transform2D {
                                tx: 50.0,
                                ty: 10.0,
                                ..Transform2D::IDENTITY
                            },
                            tween: Tween::None,
                            fx: PlacementFx::default(),
                        },
                    ],
                }],
            }],
        };
        project.asset_appearances.insert(1, grad_app);
        project.asset_appearances.insert(2, clip_app);

        let context = Context::default();
        let target = Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 100.0));
        let mut cache = TextureCache::default();
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(target),
                ..Default::default()
            },
            |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                paint_v2_frame(&painter, ctx, &project, 1, 0, target, &mut cache, false);
            },
        );
        // Asset 1 stays on GPU gradient cache (never CPU-rasterized).
        assert!(cache.appearance_textures.keys().all(|(id, _, _)| *id != 1));
        assert!(cache.gradient_vectors.contains_key(&1));
        // Asset 2 uses local-space body texture at placement (50, 10), not shifted by field_transform.
        let body_mesh = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => Some(mesh),
                _ => None,
            })
            .expect("clipped body mesh");
        let bounds = body_mesh.calc_bounds();
        assert!(
            bounds.min.x >= 40.0 && bounds.max.x <= 90.0 && bounds.min.y >= 0.0,
            "clipped body quad should land at placement (50,10), got {:?}",
            bounds
        );
    }
}
