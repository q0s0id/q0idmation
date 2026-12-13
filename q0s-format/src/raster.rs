//! Software rasteriser for `ProjectV2` — turns a single frame of a q0rg
//! into a flat RGBA buffer. Shared between:
//!   * q0editor's `.q0s` export path (rasterise + ship if you want a v1
//!     bitmap-only `.q0s`, or skip rasterisation entirely for v2 vector
//!     `.q0s`),
//!   * q0player's playback loop (when fed a v2 vector `.q0s`, rasterise
//!     each frame on demand instead of blitting pre-baked bitmaps).
//!
//! Dependency-free (`std` only) so the player doesn't pick up GUI deps.
//!
//! Two fill rules:
//!   * `EvenOdd` for closed filled paths (Flash convention).
//!   * `NonZero` for stroke outlines (`brush_outline` self-intersects on
//!     sharp turns; even-odd would punch holes).
//!
//! `rasterize_q0rg_frame` does optional supersampling: pass `ss > 1` and
//! the function rasterises at `ss × ss` and box-filters down. Caller
//! controls quality/cost trade-off — players default to `1` (live), the
//! exporter could use `2`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::geom::flatten_path;
use crate::runtime_scene::RuntimeSceneState;
use crate::transform::Affine;
use crate::v2::{
    Asset, BitmapAsset, BlendMode, InstanceKey, Placement, PlacementFx, ProjectV2, Rgba, Target,
    Transform2D, Vec2, VectorAppearance, VectorAsset, VectorMaterial, MAX_Q0RG_NESTING_DEPTH,
};

pub(crate) mod three_pass;
mod video;

/// Render one frame of `q0rg_id` (resolved against `project`) into an
/// RGBA8 buffer of size `w × h`. `ss` controls supersample factor:
///   * `ss = 1`: no AA, fast — fine for live playback.
///   * `ss = 2`: ~4× slower, smooth diagonals — sane default for export.
///   * `ss >= 3`: diminishing returns, lots of memory.
///
/// `bg_rgba` is the canvas clear colour. Use `[255, 255, 255, 255]` to
/// match the editor's stage-paper white.
pub fn rasterize_q0rg_frame(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
) -> Vec<u8> {
    rasterize_q0rg_frame_with_rig_overrides(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        &crate::rig::RigRuntimeOverrides::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_q0rg_frame_with_rig_overrides(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    rig_overrides: &crate::rig::RigRuntimeOverrides,
) -> Vec<u8> {
    rasterize_q0rg_frame_with_runtime_overrides(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        rig_overrides,
        &RuntimeSceneState::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_q0rg_frame_with_runtime_overrides(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) -> Vec<u8> {
    rasterize_q0rg_frame_with_root_transform(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        Affine::IDENTITY,
        rig_overrides,
        scene_state,
    )
}

/// Render a project frame while mapping logical stage coordinates into an
/// arbitrary output size. This is the canonical offscreen export path: the
/// q0editor viewport is not involved, and q0player keeps using the identity
/// wrapper above for native-size playback.
#[derive(Debug, Clone, Copy)]
struct StageBounds {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl StageBounds {
    fn from_points(points: impl IntoIterator<Item = Vec2>) -> Option<Self> {
        let mut bounds = Self {
            min_x: f32::INFINITY,
            min_y: f32::INFINITY,
            max_x: f32::NEG_INFINITY,
            max_y: f32::NEG_INFINITY,
        };
        for point in points {
            bounds.min_x = bounds.min_x.min(point.x);
            bounds.min_y = bounds.min_y.min(point.y);
            bounds.max_x = bounds.max_x.max(point.x);
            bounds.max_y = bounds.max_y.max(point.y);
        }
        bounds.min_x.is_finite().then_some(bounds)
    }

    fn union(self, other: Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    fn expand(self, amount: f32) -> Self {
        let amount = amount.max(0.0);
        Self {
            min_x: self.min_x - amount,
            min_y: self.min_y - amount,
            max_x: self.max_x + amount,
            max_y: self.max_y + amount,
        }
    }

    fn translate(self, x: f32, y: f32) -> Self {
        Self {
            min_x: self.min_x + x,
            min_y: self.min_y + y,
            max_x: self.max_x + x,
            max_y: self.max_y + y,
        }
    }

    fn transform(self, affine: Affine) -> Self {
        let corners = [
            Vec2::new(self.min_x, self.min_y),
            Vec2::new(self.max_x, self.min_y),
            Vec2::new(self.max_x, self.max_y),
            Vec2::new(self.min_x, self.max_y),
        ];
        Self::from_points(corners.into_iter().map(|point| affine.apply(point)))
            .expect("finite affine bounds")
    }
}

fn path_bounds(paths: &[crate::v2::Path]) -> Option<StageBounds> {
    StageBounds::from_points(
        paths
            .iter()
            .flat_map(|path| flatten_path(path, FLATTEN_SAMPLES)),
    )
}

fn vector_local_visual_bounds(project: &ProjectV2, vector: &VectorAsset) -> Option<StageBounds> {
    let mut bounds = path_bounds(&vector.paths)?;
    if let Some(stroke) = vector.stroke {
        bounds = bounds.expand(stroke.width * 0.5);
    }
    let Some(appearance) = project.asset_appearances.get(&vector.asset_id) else {
        return Some(bounds);
    };
    let VectorMaterial::SoftHalo { radius, opacity } = appearance.material else {
        return Some(bounds);
    };
    if vector.fill.is_none() || opacity <= 0.0 {
        return Some(bounds);
    }
    let material_paths = if appearance.material_source.is_empty() {
        &vector.paths
    } else {
        &appearance.material_source
    };
    let work_paths = if appearance.clip_mask.is_empty() {
        material_paths
    } else {
        &appearance.clip_mask
    };
    if let Some(halo) = path_bounds(work_paths) {
        // `rasterize_vector_appearance_local_impl` keeps four local units of
        // transparent/filter guard at the lowest supported PPU. Mirror that
        // support conservatively here so the local placement tile never clips it.
        let halo = halo
            .expand(radius.max(0.0) + 4.0)
            .transform(appearance.field_transform);
        bounds = bounds.union(halo);
    }
    Some(bounds)
}

fn asset_stage_bounds(
    project: &ProjectV2,
    asset: &Asset,
    transform: Affine,
) -> Option<StageBounds> {
    let local = match asset {
        Asset::Bitmap(bitmap) => StageBounds {
            min_x: 0.0,
            min_y: 0.0,
            max_x: f32::from(bitmap.width),
            max_y: f32::from(bitmap.height),
        },
        Asset::Vector(vector) => vector_local_visual_bounds(project, vector)?,
        Asset::Q0v(video) => {
            let media = q0video::q0v::probe_header(&video.bytes).ok()?;
            if !media.spec.video {
                return None;
            }
            StageBounds {
                min_x: 0.0,
                min_y: 0.0,
                max_x: media.spec.width as f32,
                max_y: media.spec.height as f32,
            }
        }
        Asset::Model(model) => {
            let (min, max) = model.flat_bounds()?;
            StageBounds {
                min_x: min.x,
                min_y: min.y,
                max_x: max.x,
                max_y: max.y,
            }
        }
        Asset::Raster(raster) => {
            let rect = raster.exact_bounds()?;
            StageBounds {
                min_x: rect.x0 as f32,
                min_y: rect.y0 as f32,
                max_x: rect.x1 as f32,
                max_y: rect.y1 as f32,
            }
        }
        Asset::Rig(_) => return None,
    };
    Some(local.transform(transform))
}

/// A vector's own visual bounds, strokes and halos included.
pub(crate) fn vector_local_bounds(
    project: &ProjectV2,
    vector: &VectorAsset,
) -> Option<(Vec2, Vec2)> {
    let bounds = vector_local_visual_bounds(project, vector)?;
    Some((
        Vec2::new(bounds.min_x, bounds.min_y),
        Vec2::new(bounds.max_x, bounds.max_y),
    ))
}

/// What a symbol shows on `frame`, in its own coordinates.
pub(crate) fn q0rg_local_bounds(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    scene_state: &RuntimeSceneState,
) -> Option<(Vec2, Vec2)> {
    let bounds = q0rg_stage_bounds(
        project,
        q0rg_id,
        frame,
        Affine::IDENTITY,
        0,
        scene_state,
        None,
    )?;
    Some((
        Vec2::new(bounds.min_x, bounds.min_y),
        Vec2::new(bounds.max_x, bounds.max_y),
    ))
}

/// The video frame shown `elapsed_frames` into a placement.
pub(crate) fn video_frame(
    video: &crate::v2::Q0vAsset,
    elapsed_frames: u16,
    fps: u16,
) -> Option<std::sync::Arc<BitmapAsset>> {
    video::frame(video, elapsed_frames, fps)
}

/// One asset drawn alone into a fresh straight-alpha `w` by `h` buffer.
pub(crate) fn rasterize_asset_alone(
    project: &ProjectV2,
    asset: &Asset,
    transform: Affine,
    w: u32,
    h: u32,
    elapsed_frames: u16,
) -> Vec<u8> {
    let mut buffer = vec![0u8; w as usize * h as usize * 4];
    let mut context = AssetRasterContext {
        transform,
        buffer: &mut buffer,
        width: w,
        height: h,
        elapsed_host_frames: elapsed_frames,
        host_fps: project.meta.fps,
        cache: None,
    };
    rasterize_asset(
        asset,
        project.asset_appearances.get(&asset.id()),
        &mut context,
    );
    buffer
}

/// Where a placed object's own coordinates sit in 3D on `frame`, for 3D
/// lights that follow it.
pub fn runtime_instance_matrix(
    project: &ProjectV2,
    owner: u16,
    frame: u16,
    instance: u32,
    scene: &RuntimeSceneState,
) -> Option<crate::three::Mat4> {
    let found = find_runtime_instance(project, owner, frame, instance, scene, None)?;
    Some(crate::three::frame::placement_space_matrix(
        &crate::three::Mat4::IDENTITY,
        found.affine,
        &found.active.fx,
        found.placement.pivot,
    ))
}

fn bounds_with_placement_fx(
    bounds: StageBounds,
    fx: PlacementFx,
    transform_scale: f32,
) -> StageBounds {
    let scale = transform_scale.abs().max(1.0e-4);
    let mut result = bounds;
    if let Some(blur) = fx.blur {
        result = result.union(bounds.expand(blur.radius_x.max(blur.radius_y) * scale));
    }
    if let Some(glow) = fx.glow {
        if glow.strength > 0.0 && glow.color.a > 0 {
            result = result.union(bounds.expand(glow.radius_x.max(glow.radius_y) * scale));
        }
    }
    if let Some(shadow) = fx.shadow {
        if shadow.strength > 0.0 && shadow.color.a > 0 {
            let shadow_bounds = bounds
                .expand(placement_blur_support(
                    shadow.blur_radius * scale,
                    shadow.quality,
                ))
                .translate(shadow.offset_x * scale, shadow.offset_y * scale);
            result = result.union(shadow_bounds);
        }
    }
    if let Some(outline) = fx.outline {
        result = result
            .union(bounds.expand(outline.width * OUTLINE_SAMPLE_SCALE.with(|scale| scale.get())));
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn placement_target_stage_bounds(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    playback_start_frame: u16,
    resolved_fx: PlacementFx,
    local_frame: u16,
    composed: Affine,
    depth: u8,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> Option<StageBounds> {
    if depth > MAX_Q0RG_NESTING_DEPTH {
        return None;
    }
    let rig = match cache {
        Some(cache) => cache.rig(project, host_q0rg_id),
        None => crate::rig::rig_for_q0rg(project, host_q0rg_id),
    };
    let rig_pose = rig.map(|rig| {
        crate::rig::evaluate_rig(
            rig,
            f32::from(local_frame),
            scene_state
                .rig_overrides
                .get(&host_q0rg_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
    });
    let rig_pose = crate::parenting::merge_into(project, host_q0rg_id, local_frame, rig_pose);
    let target = match (rig, rig_pose.as_ref()) {
        (Some(rig), Some(pose)) => {
            crate::rig::resolved_variant_target(rig, pose, placement.instance_id, placement.target)
        }
        _ => placement.target,
    };
    match target {
        Target::Asset(asset_id) => {
            let asset = match cache {
                Some(cache) => cache.asset(project, asset_id)?,
                None => project.assets.iter().find(|asset| asset.id() == asset_id)?,
            };
            let deformed = match (asset, rig, rig_pose.as_ref()) {
                (Asset::Vector(vector), Some(rig), Some(pose)) => {
                    crate::rig::deform_vector_for_instance(rig, pose, placement.instance_id, vector)
                        .map(Asset::Vector)
                }
                _ => None,
            };
            if deformed.is_none() {
                if let Some(cache) = cache {
                    return cache
                        .assets
                        .get(&asset_id)
                        .copied()
                        .flatten()
                        .map(|bounds| bounds.transform(composed));
                }
            }
            asset_stage_bounds(project, deformed.as_ref().unwrap_or(asset), composed)
        }

        Target::Q0rg(child_id) if child_id != host_q0rg_id => {
            let child_frame = crate::v2::resolve_q0rg_playback_frame(
                project,
                child_id,
                local_frame,
                playback_start_frame,
                resolved_fx.q0rg_playback,
            );
            let key = InstanceKey::new(host_q0rg_id, placement.instance_id);
            let (child_frame, child_scene) = scene_state.child_context(key, child_frame);
            q0rg_stage_bounds(
                project,
                child_id,
                child_frame,
                composed,
                depth + 1,
                child_scene,
                cache,
            )
        }
        Target::Q0rg(_) => None,
    }
}

fn q0rg_stage_bounds(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    parent: Affine,
    depth: u8,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> Option<StageBounds> {
    if depth > MAX_Q0RG_NESTING_DEPTH {
        return None;
    }
    let q0rg = match cache {
        Some(cache) => cache.q0rg(project, q0rg_id)?,
        None => project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id)?,
    };
    let local_frame = if q0rg.frame_count > 0 {
        frame % q0rg.frame_count
    } else {
        0
    };
    let mut bounds: Option<StageBounds> = None;
    let rig = match cache {
        Some(cache) => cache.rig(project, q0rg_id),
        None => crate::rig::rig_for_q0rg(project, q0rg_id),
    };
    let rig_pose = rig.map(|rig| {
        crate::rig::evaluate_rig(
            rig,
            f32::from(local_frame),
            scene_state
                .rig_overrides
                .get(&q0rg_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
    });
    let rig_pose = crate::parenting::merge_into(project, q0rg_id, local_frame, rig_pose);
    for layer in &q0rg.layers {
        if !project.layer_is_visible(q0rg_id, layer.layer_id) {
            continue;
        }
        let states = match cache.and_then(|c| c.timelines.get(&(q0rg_id, layer.layer_id))) {
            Some(timeline) => active_placement_states_with(layer, local_frame, timeline),
            None => active_placement_states_at(layer, local_frame),
        };
        for active in states {
            let Some(placement) = layer.placements.get(active.index) else {
                continue;
            };
            let authored_affine = rig_pose
                .as_ref()
                .and_then(|pose| pose.binding_transform(placement.instance_id))
                .unwrap_or_else(|| Affine::from_transform(active.transform));
            let key = InstanceKey::new(q0rg_id, placement.instance_id);
            let local_affine = scene_state.effective_affine(key, authored_affine);
            let composed = Affine::compose(parent, local_affine);
            let Some(target_bounds) = placement_target_stage_bounds(
                project,
                q0rg_id,
                placement,
                active.playback_start_frame,
                active.fx,
                local_frame,
                composed,
                depth,
                scene_state,
                cache,
            ) else {
                continue;
            };
            let target_bounds =
                bounds_with_placement_fx(target_bounds, active.fx, composed.uniform_scale());
            bounds = Some(match bounds {
                Some(existing) => existing.union(target_bounds),
                None => target_bounds,
            });
        }
    }
    bounds
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuntimeInstanceMetrics {
    pub x: f32,
    pub y: f32,
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

impl RuntimeInstanceMetrics {
    pub fn width(self) -> f32 {
        self.right - self.left
    }

    pub fn height(self) -> f32 {
        self.bottom - self.top
    }
}

/// Precomputed bounds and lookup tables of immutable authored assets. Rebuild
/// when replacing the project; transforms, nested playback and rig deformation
/// stay dynamic.
#[derive(Debug)]
pub struct RuntimeBoundsCache {
    assets: HashMap<u16, Option<StageBounds>>,
    assets_idx: HashMap<u16, usize>,
    q0rgs: HashMap<u16, usize>,
    rigs: HashMap<u16, usize>,
    indexed_instances: HashSet<(u16, u32)>,
    instance_layers: HashMap<(u16, u32), Vec<usize>>,
    timelines: HashMap<(u16, u16), LayerTimeline>,
}

impl RuntimeBoundsCache {
    pub fn new(project: &ProjectV2) -> Self {
        let mut assets = HashMap::with_capacity(project.assets.len());
        let mut assets_idx = HashMap::with_capacity(project.assets.len());
        let mut rigs = HashMap::new();
        for (i, asset) in project.assets.iter().enumerate() {
            let id = asset.id();
            assets.insert(id, asset_stage_bounds(project, asset, Affine::IDENTITY));
            assets_idx.entry(id).or_insert(i);
            if let Asset::Rig(rig) = asset {
                rigs.entry(rig.owner_q0rg_id).or_insert(i);
            }
        }
        let mut q0rgs = HashMap::with_capacity(project.q0rgs.len());
        for (i, q0rg) in project.q0rgs.iter().enumerate() {
            q0rgs.entry(q0rg.q0rg_id).or_insert(i);
        }
        let mut indexed_instances: HashSet<(u16, u32)> = project
            .runtime
            .instance_names
            .keys()
            .map(|key| (key.q0rg_id, key.instance_id))
            .collect();
        for setup in &project.runtime.lighting.setups {
            for light in &setup.lights {
                if let Some(instance_id) = light.follow {
                    indexed_instances.insert((setup.q0rg_id, instance_id));
                }
            }
        }
        for emitter in &project.runtime.particles.emitters {
            if let Some(instance_id) = emitter.follow {
                indexed_instances.insert((emitter.q0rg_id, instance_id));
            }
        }
        let mut instance_layers: HashMap<(u16, u32), Vec<usize>> = HashMap::new();
        let mut timelines: HashMap<(u16, u16), LayerTimeline> = HashMap::new();
        if !indexed_instances.is_empty() {
            let owners: HashSet<u16> = indexed_instances.iter().map(|&(owner, _)| owner).collect();
            for owner in owners {
                let Some(&q0rg_idx) = q0rgs.get(&owner) else {
                    continue;
                };
                let q0rg = &project.q0rgs[q0rg_idx];
                for (layer_idx, layer) in q0rg.layers.iter().enumerate() {
                    let mut matched_any = false;
                    for placement in &layer.placements {
                        if placement.instance_id != 0
                            && indexed_instances.contains(&(owner, placement.instance_id))
                        {
                            let list = instance_layers
                                .entry((owner, placement.instance_id))
                                .or_default();
                            if list.last().copied() != Some(layer_idx) {
                                list.push(layer_idx);
                            }
                            matched_any = true;
                        }
                    }
                    if matched_any {
                        timelines
                            .entry((owner, layer.layer_id))
                            .or_insert_with(|| LayerTimeline::new(layer));
                    }
                }
            }
        }
        Self {
            assets,
            assets_idx,
            q0rgs,
            rigs,
            indexed_instances,
            instance_layers,
            timelines,
        }
    }

    fn q0rg<'p>(&self, project: &'p ProjectV2, id: u16) -> Option<&'p crate::v2::Q0rg> {
        let idx = *self.q0rgs.get(&id)?;
        project.q0rgs.get(idx).filter(|q0rg| q0rg.q0rg_id == id)
    }

    fn asset<'p>(&self, project: &'p ProjectV2, id: u16) -> Option<&'p Asset> {
        let idx = *self.assets_idx.get(&id)?;
        project.assets.get(idx).filter(|asset| asset.id() == id)
    }

    fn rig<'p>(&self, project: &'p ProjectV2, owner: u16) -> Option<&'p crate::v2::RigAsset> {
        let idx = *self.rigs.get(&owner)?;
        match project.assets.get(idx) {
            Some(Asset::Rig(rig)) if rig.owner_q0rg_id == owner => Some(rig),
            _ => None,
        }
    }
}

/// Resolve one stable display-object instance at a host q0rg frame using the
/// same visual bounds path as the shared renderer. Runtime position overrides
/// are ephemeral and do not mutate `ProjectV2`.
pub fn runtime_instance_metrics(
    project: &ProjectV2,
    owner: u16,
    frame: u16,
    instance: u32,
    scene: &RuntimeSceneState,
) -> Option<RuntimeInstanceMetrics> {
    runtime_instance_metrics_impl(project, owner, frame, instance, scene, None)
}

pub fn runtime_instance_metrics_with_cache(
    project: &ProjectV2,
    owner: u16,
    frame: u16,
    instance: u32,
    scene: &RuntimeSceneState,
    cache: &RuntimeBoundsCache,
) -> Option<RuntimeInstanceMetrics> {
    runtime_instance_metrics_impl(project, owner, frame, instance, scene, Some(cache))
}

/// Metrics for an already-located active placement on `owner` at `local_frame`,
/// avoiding a redundant scan of `owner`'s layers.
#[allow(clippy::too_many_arguments)]
pub fn placement_instance_metrics_with_cache(
    project: &ProjectV2,
    owner: u16,
    placement: &Placement,
    playback_start_frame: u16,
    fx: PlacementFx,
    local_frame: u16,
    affine: Affine,
    scene: &RuntimeSceneState,
    cache: &RuntimeBoundsCache,
) -> Option<RuntimeInstanceMetrics> {
    let target = placement_target_stage_bounds(
        project,
        owner,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        affine,
        0,
        scene,
        Some(cache),
    )?;
    let visible = bounds_with_placement_fx(target, fx, affine.uniform_scale());
    Some(RuntimeInstanceMetrics {
        x: affine.tx,
        y: affine.ty,
        left: visible.min_x,
        right: visible.max_x,
        top: visible.min_y,
        bottom: visible.max_y,
    })
}

/// Interactive pointer hit-test for an active placement in `owner` coordinates.
///
/// Mirrors `placement_instance_metrics_with_cache` (same rig poses, variants,
/// and runtime scene overrides), except that `Asset::Bitmap` (and `Asset::Raster`)
/// only hit pixels with non-zero alpha (`alpha > 0`). Placement / `q0rg` opacity
/// is intentionally ignored so invisible `q0rg` hitboxes (`opacity = 0`) remain
/// interactive.
#[allow(clippy::too_many_arguments)]
pub fn placement_contains_point_with_cache(
    project: &ProjectV2,
    owner: u16,
    placement: &Placement,
    playback_start_frame: u16,
    fx: PlacementFx,
    local_frame: u16,
    affine: Affine,
    point_in_owner: Vec2,
    scene: &RuntimeSceneState,
    cache: &RuntimeBoundsCache,
) -> bool {
    placement_target_contains_point(
        project,
        owner,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        affine,
        point_in_owner,
        0,
        scene,
        Some(cache),
    )
}

#[allow(clippy::too_many_arguments)]
fn placement_target_contains_point(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    playback_start_frame: u16,
    resolved_fx: PlacementFx,
    local_frame: u16,
    composed: Affine,
    point: Vec2,
    depth: u8,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> bool {
    if depth > MAX_Q0RG_NESTING_DEPTH {
        return false;
    }
    let rig = match cache {
        Some(cache) => cache.rig(project, host_q0rg_id),
        None => crate::rig::rig_for_q0rg(project, host_q0rg_id),
    };
    let rig_pose = rig.map(|rig| {
        crate::rig::evaluate_rig(
            rig,
            f32::from(local_frame),
            scene_state
                .rig_overrides
                .get(&host_q0rg_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
    });
    let rig_pose = crate::parenting::merge_into(project, host_q0rg_id, local_frame, rig_pose);
    let target = match (rig, rig_pose.as_ref()) {
        (Some(rig), Some(pose)) => {
            crate::rig::resolved_variant_target(rig, pose, placement.instance_id, placement.target)
        }
        _ => placement.target,
    };
    match target {
        Target::Asset(asset_id) => {
            let Some(asset) = (match cache {
                Some(cache) => cache.asset(project, asset_id),
                None => project.assets.iter().find(|asset| asset.id() == asset_id),
            }) else {
                return false;
            };
            match asset {
                Asset::Bitmap(bitmap) => composed
                    .inverse()
                    .is_some_and(|inv| bitmap.hits_local_point(inv.apply(point))),
                Asset::Raster(raster) => composed.inverse().is_some_and(|inv| {
                    let local = inv.apply(point);
                    local.x.is_finite()
                        && local.y.is_finite()
                        && raster.pixel(local.x.floor() as i32, local.y.floor() as i32)[3] > 0
                }),
                Asset::Rig(_) => false,
                Asset::Vector(_) | Asset::Q0v(_) | Asset::Model(_) => {
                    let deformed = match (asset, rig, rig_pose.as_ref()) {
                        (Asset::Vector(vector), Some(rig), Some(pose)) => {
                            crate::rig::deform_vector_for_instance(
                                rig,
                                pose,
                                placement.instance_id,
                                vector,
                            )
                            .map(Asset::Vector)
                        }
                        _ => None,
                    };
                    let local_bounds = if deformed.is_none() {
                        cache
                            .and_then(|c| c.assets.get(&asset_id).copied().flatten())
                            .or_else(|| asset_stage_bounds(project, asset, Affine::IDENTITY))
                    } else {
                        asset_stage_bounds(
                            project,
                            deformed.as_ref().unwrap_or(asset),
                            Affine::IDENTITY,
                        )
                    };
                    let Some(local_bounds) = local_bounds else {
                        return false;
                    };
                    if let Some(inv) = composed.inverse() {
                        let local = inv.apply(point);
                        let expanded = bounds_with_placement_fx(local_bounds, resolved_fx, 1.0);
                        local.x >= expanded.min_x
                            && local.x <= expanded.max_x
                            && local.y >= expanded.min_y
                            && local.y <= expanded.max_y
                    } else {
                        let world = bounds_with_placement_fx(
                            local_bounds.transform(composed),
                            resolved_fx,
                            composed.uniform_scale(),
                        );
                        point.x >= world.min_x
                            && point.x <= world.max_x
                            && point.y >= world.min_y
                            && point.y <= world.max_y
                    }
                }
            }
        }
        Target::Q0rg(child_id) if child_id != host_q0rg_id => {
            let child_frame = crate::v2::resolve_q0rg_playback_frame(
                project,
                child_id,
                local_frame,
                playback_start_frame,
                resolved_fx.q0rg_playback,
            );
            let key = InstanceKey::new(host_q0rg_id, placement.instance_id);
            let (child_frame, child_scene) = scene_state.child_context(key, child_frame);
            q0rg_contains_point(
                project,
                child_id,
                child_frame,
                composed,
                point,
                depth + 1,
                child_scene,
                cache,
            )
        }
        Target::Q0rg(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn q0rg_contains_point(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    parent: Affine,
    point: Vec2,
    depth: u8,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> bool {
    if depth > MAX_Q0RG_NESTING_DEPTH {
        return false;
    }
    let Some(q0rg) = (match cache {
        Some(cache) => cache.q0rg(project, q0rg_id),
        None => project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id),
    }) else {
        return false;
    };
    let local_frame = if q0rg.frame_count > 0 {
        frame % q0rg.frame_count
    } else {
        0
    };
    let rig = match cache {
        Some(cache) => cache.rig(project, q0rg_id),
        None => crate::rig::rig_for_q0rg(project, q0rg_id),
    };
    let rig_pose = rig.map(|rig| {
        crate::rig::evaluate_rig(
            rig,
            f32::from(local_frame),
            scene_state
                .rig_overrides
                .get(&q0rg_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
    });
    let rig_pose = crate::parenting::merge_into(project, q0rg_id, local_frame, rig_pose);
    for layer in &q0rg.layers {
        if !project.layer_is_visible(q0rg_id, layer.layer_id)
            || project.layer_metadata(q0rg_id, layer.layer_id).kind == crate::v2::LayerKind::Mask
        {
            continue;
        }
        let states = match cache.and_then(|c| c.timelines.get(&(q0rg_id, layer.layer_id))) {
            Some(timeline) => active_placement_states_with(layer, local_frame, timeline),
            None => active_placement_states_at(layer, local_frame),
        };
        for active in states {
            let Some(placement) = layer.placements.get(active.index) else {
                continue;
            };
            let authored_affine = rig_pose
                .as_ref()
                .and_then(|pose| pose.binding_transform(placement.instance_id))
                .unwrap_or_else(|| Affine::from_transform(active.transform));
            let key = InstanceKey::new(q0rg_id, placement.instance_id);
            let local_affine = scene_state.effective_affine(key, authored_affine);
            let composed = Affine::compose(parent, local_affine);
            if placement_target_contains_point(
                project,
                q0rg_id,
                placement,
                active.playback_start_frame,
                active.fx,
                local_frame,
                composed,
                point,
                depth,
                scene_state,
                cache,
            ) {
                return true;
            }
        }
    }
    false
}

fn runtime_instance_metrics_impl(
    project: &ProjectV2,
    host_q0rg_id: u16,
    frame: u16,
    instance_id: u32,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> Option<RuntimeInstanceMetrics> {
    let found = find_runtime_instance(
        project,
        host_q0rg_id,
        frame,
        instance_id,
        scene_state,
        cache,
    )?;
    let target = placement_target_stage_bounds(
        project,
        host_q0rg_id,
        found.placement,
        found.active.playback_start_frame,
        found.active.fx,
        found.local_frame,
        found.affine,
        0,
        scene_state,
        cache,
    )?;
    let visible = bounds_with_placement_fx(target, found.active.fx, found.affine.uniform_scale());
    Some(RuntimeInstanceMetrics {
        x: found.affine.tx,
        y: found.affine.ty,
        left: visible.min_x,
        right: visible.max_x,
        top: visible.min_y,
        bottom: visible.max_y,
    })
}

/// How instance `instance` sits on `frame`, for lights and particle
/// emitters that ride along with it: the middle of what it draws, and the
/// turn, stretch and flip of its placement.
pub fn runtime_instance_follow(
    project: &ProjectV2,
    owner: u16,
    frame: u16,
    instance: u32,
    scene: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> Option<crate::transform::Follow> {
    let found = find_runtime_instance(project, owner, frame, instance, scene, cache)?;
    // Its own bounds, unplaced: their middle stays put on the object
    // however it turns, where the middle of turned bounds would wander.
    let own = placement_target_stage_bounds(
        project,
        owner,
        found.placement,
        found.active.playback_start_frame,
        found.active.fx,
        found.local_frame,
        Affine::IDENTITY,
        0,
        scene,
        cache,
    )?;
    Some(crate::transform::Follow::from_placement(
        found.affine,
        Vec2::new((own.min_x + own.max_x) * 0.5, (own.min_y + own.max_y) * 0.5),
    ))
}

struct FoundInstance<'p> {
    placement: &'p Placement,
    active: ActivePlacementState,
    local_frame: u16,
    /// Where it is placed, after rigs and scripts.
    affine: Affine,
}

fn find_runtime_instance<'p>(
    project: &'p ProjectV2,
    host_q0rg_id: u16,
    frame: u16,
    instance_id: u32,
    scene_state: &RuntimeSceneState,
    cache: Option<&RuntimeBoundsCache>,
) -> Option<FoundInstance<'p>> {
    if instance_id == 0 {
        return None;
    }
    let q0rg = match cache {
        Some(cache) => cache.q0rg(project, host_q0rg_id)?,
        None => project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == host_q0rg_id)?,
    };
    let local_frame = if q0rg.frame_count > 0 {
        frame % q0rg.frame_count
    } else {
        0
    };
    let rig = match cache {
        Some(cache) => cache.rig(project, host_q0rg_id),
        None => crate::rig::rig_for_q0rg(project, host_q0rg_id),
    };
    let rig_pose = rig.map(|rig| {
        crate::rig::evaluate_rig(
            rig,
            f32::from(local_frame),
            scene_state
                .rig_overrides
                .get(&host_q0rg_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
    });
    let rig_pose = crate::parenting::merge_into(project, host_q0rg_id, local_frame, rig_pose);
    if let Some(cache) = cache {
        if cache
            .indexed_instances
            .contains(&(host_q0rg_id, instance_id))
        {
            let layer_indices = cache.instance_layers.get(&(host_q0rg_id, instance_id))?;
            for &layer_idx in layer_indices {
                let Some(layer) = q0rg.layers.get(layer_idx) else {
                    continue;
                };
                if !scene_state
                    .layer_look(project, host_q0rg_id, layer.layer_id)
                    .visible
                {
                    continue;
                }
                let states = match cache.timelines.get(&(host_q0rg_id, layer.layer_id)) {
                    Some(timeline) => active_placement_states_with(layer, local_frame, timeline),
                    None => active_placement_states_at(layer, local_frame),
                };
                for active in states {
                    let placement = layer.placements.get(active.index)?;
                    if placement.instance_id != instance_id {
                        continue;
                    }
                    let authored_affine = rig_pose
                        .as_ref()
                        .and_then(|pose| pose.binding_transform(instance_id))
                        .unwrap_or_else(|| Affine::from_transform(active.transform));
                    let key = InstanceKey::new(host_q0rg_id, instance_id);
                    return Some(FoundInstance {
                        placement,
                        active,
                        local_frame,
                        affine: scene_state.effective_affine(key, authored_affine),
                    });
                }
            }
            return None;
        }
    }
    for layer in &q0rg.layers {
        // Working out what a layer shows costs far more than asking whether
        // the instance is ever on it.
        if !layer
            .placements
            .iter()
            .any(|placement| placement.instance_id == instance_id)
            || !scene_state
                .layer_look(project, host_q0rg_id, layer.layer_id)
                .visible
        {
            continue;
        }
        for active in active_placement_states_at(layer, local_frame) {
            let placement = layer.placements.get(active.index)?;
            if placement.instance_id != instance_id {
                continue;
            }
            let authored_affine = rig_pose
                .as_ref()
                .and_then(|pose| pose.binding_transform(instance_id))
                .unwrap_or_else(|| Affine::from_transform(active.transform));
            let key = InstanceKey::new(host_q0rg_id, instance_id);
            return Some(FoundInstance {
                placement,
                active,
                local_frame,
                affine: scene_state.effective_affine(key, authored_affine),
            });
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CroppedRgba {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Rasterise exactly one active placement into a tightly bounded stage-scaled
/// offscreen surface, apply its group FX, then crop any remaining transparent
/// guard. The rest of the scene is never rasterised or allocated here.
#[allow(clippy::too_many_arguments)]
pub fn rasterize_placement_fx_scaled_cropped(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed_stage_transform: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
) -> Option<CroppedRgba> {
    rasterize_placement_fx_scaled_cropped_with_runtime_state(
        project,
        host_q0rg_id,
        placement,
        local_frame,
        composed_stage_transform,
        fx,
        w,
        h,
        &crate::rig::RigRuntimeOverrides::new(),
        &RuntimeSceneState::new(),
    )
}

/// The bounded placement renderer with the same runtime state as the scene.
#[allow(clippy::too_many_arguments)]
pub fn rasterize_placement_fx_scaled_cropped_with_runtime_state(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed_stage_transform: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) -> Option<CroppedRgba> {
    rasterize_placement_fx_tile_with_runtime_state(
        project,
        host_q0rg_id,
        placement,
        local_frame,
        composed_stage_transform,
        fx,
        w,
        h,
        rig_overrides,
        scene_state,
        true,
    )
    .map(PlacementFxTile::canvas_crop)
}

/// A soft-effect tile may extend beyond the document paper, including into
/// negative symbol coordinates. Its signed origin remains in stage-scaled pixels.
#[derive(Debug, Clone)]
pub struct PlacementFxTile {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
impl PlacementFxTile {
    fn canvas_crop(self) -> CroppedRgba {
        CroppedRgba {
            x: self.x as u32,
            y: self.y as u32,
            width: self.width,
            height: self.height,
            rgba: self.rgba,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_placement_fx_tile(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
    outer_only: bool,
) -> Option<PlacementFxTile> {
    if outer_only {
        rasterize_placement_outer_fx_tile(
            project,
            host_q0rg_id,
            placement,
            local_frame,
            composed,
            fx,
            w,
            h,
            false,
        )
    } else {
        rasterize_placement_fx_tile_with_runtime_state(
            project,
            host_q0rg_id,
            placement,
            local_frame,
            composed,
            fx,
            w,
            h,
            &crate::rig::RigRuntimeOverrides::new(),
            &RuntimeSceneState::new(),
            false,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_placement_outer_fx_scaled_cropped(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
) -> Option<CroppedRgba> {
    rasterize_placement_outer_fx_tile(
        project,
        host_q0rg_id,
        placement,
        local_frame,
        composed,
        fx,
        w,
        h,
        true,
    )
    .map(PlacementFxTile::canvas_crop)
}

#[allow(clippy::too_many_arguments)]
fn rasterize_placement_fx_tile_with_runtime_state(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed_stage_transform: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    clip_to_stage: bool,
) -> Option<PlacementFxTile> {
    if w == 0 || h == 0 {
        return None;
    }
    let playback_start_frame =
        crate::v2::placement_playback_start_frame(project, host_q0rg_id, placement);
    let stage_w = f32::from(project.meta.stage_width.max(1));
    let stage_h = f32::from(project.meta.stage_height.max(1));
    let target_bounds = placement_target_stage_bounds(
        project,
        host_q0rg_id,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        composed_stage_transform,
        0,
        scene_state,
        None,
    )?;
    let fx_bounds =
        bounds_with_placement_fx(target_bounds, fx, composed_stage_transform.uniform_scale());
    let scale_x = w as f32 / stage_w;
    let scale_y = h as f32 / stage_h;
    // Two device pixels on every side cover scanline rounding and linear
    // sampling at the tile edge without growing the surface to stage size.
    let x0 = (fx_bounds.min_x * scale_x).floor() as i64 - 2;
    let y0 = (fx_bounds.min_y * scale_y).floor() as i64 - 2;
    let x1 = (fx_bounds.max_x * scale_x).ceil() as i64 + 2;
    let y1 = (fx_bounds.max_y * scale_y).ceil() as i64 + 2;
    let (x0, y0, x1, y1) = if clip_to_stage {
        (
            x0.clamp(0, i64::from(w)),
            y0.clamp(0, i64::from(h)),
            x1.clamp(0, i64::from(w)),
            y1.clamp(0, i64::from(h)),
        )
    } else {
        (x0, y0, x1, y1)
    };
    let (x0, y0, x1, y1) = (
        i32::try_from(x0).ok()?,
        i32::try_from(y0).ok()?,
        i32::try_from(x1).ok()?,
        i32::try_from(y1).ok()?,
    );
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let local_width = u32::try_from(i64::from(x1) - i64::from(x0)).ok()?;
    let local_height = u32::try_from(i64::from(y1) - i64::from(y0)).ok()?;
    if u64::from(local_width) * u64::from(local_height) > 32_000_000 {
        return None;
    }
    let root = Affine {
        a11: scale_x,
        a12: 0.0,
        a21: 0.0,
        a22: scale_y,
        tx: -(x0 as f32),
        ty: -(y0 as f32),
    };
    let composed_pixels = Affine::compose(root, composed_stage_transform);
    let len = (local_width as usize)
        .saturating_mul(local_height as usize)
        .saturating_mul(4);
    let mut source = vec![0u8; len];
    let rig = crate::rig::rig_for_q0rg(project, host_q0rg_id);
    let rig_pose = rig.map(|rig| {
        let overrides = rig_overrides
            .get(&host_q0rg_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        crate::rig::evaluate_rig(rig, f32::from(local_frame), overrides)
    });
    let rig_pose = crate::parenting::merge_into(project, host_q0rg_id, local_frame, rig_pose);
    render_placement_target(
        project,
        host_q0rg_id,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        composed_pixels,
        &mut source,
        local_width,
        local_height,
        0,
        rig_overrides,
        scene_state,
        rig,
        rig_pose.as_ref(),
        None,
        None,
    );
    let mut filtered = vec![0u8; len];
    let local_fx = PlacementFx {
        blend_mode: BlendMode::Normal,
        ..fx
    };
    apply_placement_fx(
        &mut filtered,
        &source,
        local_width,
        local_height,
        local_fx,
        composed_pixels.uniform_scale(),
    );
    let crop = crop_rgba_alpha(&filtered, local_width, local_height)?;
    Some(PlacementFxTile {
        x: x0 + crop.x as i32,
        y: y0 + crop.y as i32,
        width: crop.width,
        height: crop.height,
        rgba: crop.rgba,
    })
}

/// Rasterize only the outer placement effects (drop shadow and glow), leaving
/// the placement body out of the returned tile. q0editor uses this as a soft
/// underlay and then renders the actual q0rg/vector body through its normal
/// resolution-independent path.
#[allow(clippy::too_many_arguments)]
fn rasterize_placement_outer_fx_tile(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    local_frame: u16,
    composed_stage_transform: Affine,
    fx: PlacementFx,
    w: u32,
    h: u32,
    clip_to_stage: bool,
) -> Option<PlacementFxTile> {
    if w == 0 || h == 0 {
        return None;
    }
    let glow_active = fx
        .glow
        .is_some_and(|glow| glow.strength > 1.0e-6 && glow.color.a > 0);
    let shadow_active = fx
        .shadow
        .is_some_and(|shadow| shadow.strength > 1.0e-6 && shadow.color.a > 0);
    if !glow_active && !shadow_active {
        return None;
    }

    let playback_start_frame =
        crate::v2::placement_playback_start_frame(project, host_q0rg_id, placement);
    let stage_w = f32::from(project.meta.stage_width.max(1));
    let stage_h = f32::from(project.meta.stage_height.max(1));
    let target_bounds = placement_target_stage_bounds(
        project,
        host_q0rg_id,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        composed_stage_transform,
        0,
        &RuntimeSceneState::new(),
        None,
    )?;
    let outer_fx = PlacementFx {
        opacity: fx.opacity,
        blend_mode: BlendMode::Normal,
        blur: None,
        glow: fx.glow,
        shadow: fx.shadow,
        outline: None,
        audio_gain: fx.audio_gain,
        audio_muted: fx.audio_muted,
        q0rg_playback: fx.q0rg_playback,
        tint: fx.tint,
        three: fx.three,
    };
    let fx_bounds = bounds_with_placement_fx(
        target_bounds,
        outer_fx,
        composed_stage_transform.uniform_scale(),
    );
    let scale_x = w as f32 / stage_w;
    let scale_y = h as f32 / stage_h;
    let x0 = (fx_bounds.min_x * scale_x).floor() as i64 - 2;
    let y0 = (fx_bounds.min_y * scale_y).floor() as i64 - 2;
    let x1 = (fx_bounds.max_x * scale_x).ceil() as i64 + 2;
    let y1 = (fx_bounds.max_y * scale_y).ceil() as i64 + 2;
    let (x0, y0, x1, y1) = if clip_to_stage {
        (
            x0.clamp(0, i64::from(w)),
            y0.clamp(0, i64::from(h)),
            x1.clamp(0, i64::from(w)),
            y1.clamp(0, i64::from(h)),
        )
    } else {
        (x0, y0, x1, y1)
    };
    let (x0, y0, x1, y1) = (
        i32::try_from(x0).ok()?,
        i32::try_from(y0).ok()?,
        i32::try_from(x1).ok()?,
        i32::try_from(y1).ok()?,
    );
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    let local_width = u32::try_from(i64::from(x1) - i64::from(x0)).ok()?;
    let local_height = u32::try_from(i64::from(y1) - i64::from(y0)).ok()?;
    if u64::from(local_width) * u64::from(local_height) > 32_000_000 {
        return None;
    }
    let root = Affine {
        a11: scale_x,
        a12: 0.0,
        a21: 0.0,
        a22: scale_y,
        tx: -(x0 as f32),
        ty: -(y0 as f32),
    };
    let composed_pixels = Affine::compose(root, composed_stage_transform);
    let len = (local_width as usize)
        .saturating_mul(local_height as usize)
        .saturating_mul(4);
    let mut source = vec![0u8; len];
    let rig = crate::rig::rig_for_q0rg(project, host_q0rg_id);
    let rig_pose = rig.map(|rig| crate::rig::evaluate_rig(rig, f32::from(local_frame), &[]));
    let rig_pose = crate::parenting::merge_into(project, host_q0rg_id, local_frame, rig_pose);
    render_placement_target(
        project,
        host_q0rg_id,
        placement,
        playback_start_frame,
        fx,
        local_frame,
        composed_pixels,
        &mut source,
        local_width,
        local_height,
        0,
        &crate::rig::RigRuntimeOverrides::new(),
        &RuntimeSceneState::new(),
        rig,
        rig_pose.as_ref(),
        None,
        None,
    );
    let source_alpha = alpha_channel(&source);
    if source_alpha.iter().all(|alpha| *alpha == 0) {
        return None;
    }

    let local_fx = placement_fx_in_pixels(outer_fx, composed_pixels.uniform_scale());
    let mut group = vec![0u8; len];
    if let Some(shadow) = local_fx.shadow {
        let mask = gaussian_blur_alpha_xy(
            &source_alpha,
            local_width,
            local_height,
            shadow.blur_radius,
            shadow.blur_radius,
            shadow.quality,
        );
        composite_mask_color(
            &mut group,
            &mask,
            local_width,
            local_height,
            shadow.color,
            shadow.strength,
            (
                shadow.offset_x.round() as i32,
                shadow.offset_y.round() as i32,
            ),
        );
    }
    if let Some(glow) = local_fx.glow {
        let mask = gaussian_blur_alpha_xy(
            &source_alpha,
            local_width,
            local_height,
            glow.radius_x,
            glow.radius_y,
            glow.quality,
        );
        composite_mask_color(
            &mut group,
            &mask,
            local_width,
            local_height,
            glow.color,
            glow.strength,
            (0, 0),
        );
    }
    if outer_fx.opacity < 0.999_999 {
        let opacity = outer_fx.opacity.clamp(0.0, 1.0);
        for pixel in group.as_chunks_mut::<4>().0.iter_mut() {
            pixel[3] = (f32::from(pixel[3]) * opacity).round().clamp(0.0, 255.0) as u8;
        }
    }
    let crop = crop_rgba_alpha(&group, local_width, local_height)?;
    Some(PlacementFxTile {
        x: x0 + crop.x as i32,
        y: y0 + crop.y as i32,
        width: crop.width,
        height: crop.height,
        rgba: crop.rgba,
    })
}
fn crop_rgba_alpha(source: &[u8], width: u32, height: u32) -> Option<CroppedRgba> {
    let (min_x, min_y, max_x, max_y) = rgba_alpha_bounds(source, width, height)?;
    Some(CroppedRgba {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
        rgba: copy_rgba_rect(source, width, min_x, min_y, max_x, max_y),
    })
}

/// Renders a sequence from one immutable project. Workers share only data
/// derived from authored artwork; per-frame poses and compositing stay local.
pub struct FrameRasterizer<'a> {
    project: &'a ProjectV2,
    cache: FrameRasterCache,
}

impl<'a> FrameRasterizer<'a> {
    pub fn new(project: &'a ProjectV2) -> Self {
        let mut timelines = HashMap::new();
        let mut dynamic_q0rgs = HashSet::new();
        for q0rg in &project.q0rgs {
            for layer in &q0rg.layers {
                if layer.placements.len() > 16 {
                    timelines.insert((q0rg.q0rg_id, layer.layer_id), LayerTimeline::new(layer));
                }
            }
        }
        // Mark any q0rg whose subtree contains a Q0v video, 3D model, or rig
        // so the static FX tile cache only caches deterministic static artwork.
        let q0v_or_3d_assets: HashSet<u16> = project
            .assets
            .iter()
            .filter_map(|asset| match asset {
                Asset::Q0v(v) => Some(v.asset_id),
                Asset::Model(m) => Some(m.asset_id),
                Asset::Rig(r) => Some(r.asset_id),
                _ => None,
            })
            .collect();
        for q0rg in &project.q0rgs {
            let has_direct = q0rg.layers.iter().any(|layer| {
                layer.placements.iter().any(|pl| {
                    pl.fx.three.is_some()
                        || matches!(pl.target, Target::Asset(id) if q0v_or_3d_assets.contains(&id))
                })
            });
            if has_direct {
                dynamic_q0rgs.insert(q0rg.q0rg_id);
            }
        }
        // Propagate transitively up to parent q0rgs.
        loop {
            let mut changed = false;
            for q0rg in &project.q0rgs {
                if dynamic_q0rgs.contains(&q0rg.q0rg_id) {
                    continue;
                }
                let references_dynamic = q0rg.layers.iter().any(|layer| {
                    layer.placements.iter().any(|pl| {
                        matches!(pl.target, Target::Q0rg(child) if dynamic_q0rgs.contains(&child))
                    })
                });
                if references_dynamic {
                    dynamic_q0rgs.insert(q0rg.q0rg_id);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        Self {
            project,
            cache: FrameRasterCache {
                bounds: RuntimeBoundsCache::new(project),
                appearances: Mutex::new(AppearanceTiles::default()),
                fx_tiles: Mutex::new(CachedFxTiles::default()),
                timelines,
                dynamic_q0rgs,
            },
        }
    }

    pub fn render_scaled(
        &self,
        q0rg_id: u16,
        frame: u16,
        w: u32,
        h: u32,
        ss: u32,
        bg_rgba: [u8; 4],
    ) -> Vec<u8> {
        let root = raster_stage_scale(self.project, w, h);
        rasterize_root_transform(
            self.project,
            q0rg_id,
            frame,
            w,
            h,
            ss,
            bg_rgba,
            root,
            &crate::rig::RigRuntimeOverrides::new(),
            &RuntimeSceneState::new(),
            Some(&self.cache),
        )
    }
}

struct FrameRasterCache {
    bounds: RuntimeBoundsCache,
    appearances: Mutex<AppearanceTiles>,
    fx_tiles: Mutex<CachedFxTiles>,
    timelines: HashMap<(u16, u16), LayerTimeline>,
    dynamic_q0rgs: HashSet<u16>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CachedFxTileKey {
    q0rg_id: u16,
    layer_id: u16,
    placement_index: usize,
    target_frame: u16,
    composed_bits: [u32; 6],
    fx_hash: u64,
    tile_rect: (u32, u32, u32, u32),
}

struct CachedFxTileValue {
    /// Tightly cropped offset relative to `tile_rect`'s `(min_x, min_y)`.
    offset_x: u32,
    offset_y: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct CachedFxTiles {
    entries: VecDeque<(CachedFxTileKey, Arc<CachedFxTileValue>)>,
    bytes: usize,
}

impl CachedFxTiles {
    fn get(&mut self, key: CachedFxTileKey) -> Option<Arc<CachedFxTileValue>> {
        let index = self.entries.iter().position(|(cached, _)| *cached == key)?;
        let entry = self.entries.remove(index)?;
        let tile = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(tile)
    }

    fn insert(&mut self, key: CachedFxTileKey, tile: Arc<CachedFxTileValue>) {
        const MAX_BYTES: usize = 96 * 1024 * 1024;
        const MAX_TILES: usize = 32;
        let bytes = tile.rgba.capacity();
        if bytes > MAX_BYTES {
            return;
        }
        while self.bytes + bytes > MAX_BYTES || self.entries.len() >= MAX_TILES {
            let Some((_, old)) = self.entries.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(old.rgba.capacity());
        }
        self.entries.push_back((key, tile));
        self.bytes += bytes;
    }
}

fn hash_visual_fx(fx: PlacementFx) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(blur) = fx.blur {
        1u8.hash(&mut hasher);
        blur.radius_x.to_bits().hash(&mut hasher);
        blur.radius_y.to_bits().hash(&mut hasher);
        blur.quality.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    if let Some(glow) = fx.glow {
        1u8.hash(&mut hasher);
        [glow.color.r, glow.color.g, glow.color.b, glow.color.a].hash(&mut hasher);
        glow.radius_x.to_bits().hash(&mut hasher);
        glow.radius_y.to_bits().hash(&mut hasher);
        glow.strength.to_bits().hash(&mut hasher);
        glow.quality.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    if let Some(shadow) = fx.shadow {
        1u8.hash(&mut hasher);
        [
            shadow.color.r,
            shadow.color.g,
            shadow.color.b,
            shadow.color.a,
        ]
        .hash(&mut hasher);
        shadow.blur_radius.to_bits().hash(&mut hasher);
        shadow.offset_x.to_bits().hash(&mut hasher);
        shadow.offset_y.to_bits().hash(&mut hasher);
        shadow.strength.to_bits().hash(&mut hasher);
        shadow.quality.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    if let Some(outline) = fx.outline {
        1u8.hash(&mut hasher);
        [
            outline.color.r,
            outline.color.g,
            outline.color.b,
            outline.color.a,
        ]
        .hash(&mut hasher);
        outline.width.to_bits().hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    if let Some(tint) = fx.tint {
        1u8.hash(&mut hasher);
        [tint.color.r, tint.color.g, tint.color.b, tint.color.a].hash(&mut hasher);
        tint.amount.to_bits().hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    hasher.finish()
}

impl FrameRasterCache {
    fn active_placements(
        &self,
        q0rg_id: u16,
        layer: &crate::v2::Layer,
        frame: u16,
    ) -> Vec<ActivePlacementState> {
        if let Some(timeline) = self.timelines.get(&(q0rg_id, layer.layer_id)) {
            active_placement_states_with(layer, frame, timeline)
        } else {
            active_placement_states_at(layer, frame)
        }
    }

    fn fx_tile(
        &self,
        key: CachedFxTileKey,
        build: impl FnOnce() -> Option<CachedFxTileValue>,
    ) -> Option<Arc<CachedFxTileValue>> {
        if let Some(tile) = self.fx_tiles.lock().unwrap().get(key) {
            return Some(tile);
        }
        let tile = Arc::new(build()?);
        let mut cache = self.fx_tiles.lock().unwrap();
        Some(cache.get(key).unwrap_or_else(|| {
            cache.insert(key, Arc::clone(&tile));
            tile
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AppearanceTileKey {
    asset_id: u16,
    scale_bits: u32,
    halo: bool,
}

#[derive(Default)]
struct AppearanceTiles {
    entries: VecDeque<(AppearanceTileKey, Arc<RasterizedVectorAppearance>)>,
    bytes: usize,
}

impl FrameRasterCache {
    fn appearance(
        &self,
        key: AppearanceTileKey,
        build: impl FnOnce() -> Option<RasterizedVectorAppearance>,
    ) -> Option<Arc<RasterizedVectorAppearance>> {
        if let Some(tile) = self.appearances.lock().unwrap().get(key) {
            return Some(tile);
        }
        let tile = Arc::new(build()?);
        let mut cache = self.appearances.lock().unwrap();
        // Another render worker may have built the same tile in the meantime.
        Some(cache.get(key).unwrap_or_else(|| {
            cache.insert(key, Arc::clone(&tile));
            tile
        }))
    }
}

impl AppearanceTiles {
    fn get(&mut self, key: AppearanceTileKey) -> Option<Arc<RasterizedVectorAppearance>> {
        let index = self.entries.iter().position(|(cached, _)| *cached == key)?;
        let entry = self.entries.remove(index)?;
        let tile = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(tile)
    }

    fn insert(&mut self, key: AppearanceTileKey, tile: Arc<RasterizedVectorAppearance>) {
        const MAX_BYTES: usize = 64 * 1024 * 1024;
        const MAX_TILES: usize = 64;
        let bytes = tile.rgba.capacity();
        if bytes > MAX_BYTES {
            return;
        }
        while self.bytes + bytes > MAX_BYTES || self.entries.len() >= MAX_TILES {
            let Some((_, old)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= old.rgba.capacity();
        }
        self.entries.push_back((key, tile));
        self.bytes += bytes;
    }
}

pub fn rasterize_q0rg_frame_scaled(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
) -> Vec<u8> {
    rasterize_q0rg_frame_scaled_with_rig_overrides(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        &crate::rig::RigRuntimeOverrides::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_q0rg_frame_scaled_with_rig_overrides(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    rig_overrides: &crate::rig::RigRuntimeOverrides,
) -> Vec<u8> {
    rasterize_q0rg_frame_with_runtime_state(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        rig_overrides,
        &RuntimeSceneState::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_q0rg_frame_with_runtime_state(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) -> Vec<u8> {
    let root = raster_stage_scale(project, w, h);
    rasterize_q0rg_frame_with_root_transform(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        root,
        rig_overrides,
        scene_state,
    )
}

fn raster_stage_scale(project: &ProjectV2, w: u32, h: u32) -> Affine {
    let stage_w = f32::from(project.meta.stage_width.max(1));
    let stage_h = f32::from(project.meta.stage_height.max(1));
    Affine::from_scale(w as f32 / stage_w, h as f32 / stage_h)
}

#[allow(clippy::too_many_arguments)]
/// Rasterize a q0rg frame into a caller-defined pixel-space transform.
///
/// The root transform maps q0rg stage coordinates to output pixels. This is
/// useful for rendering a viewport crop without first rasterizing the entire
/// stage at a capped resolution.
pub fn rasterize_q0rg_frame_with_root_transform(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    root: Affine,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
) -> Vec<u8> {
    rasterize_root_transform(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        root,
        rig_overrides,
        scene_state,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn rasterize_root_transform(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    root: Affine,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    cache: Option<&FrameRasterCache>,
) -> Vec<u8> {
    let root = if project.camera_on(q0rg_id) {
        Affine::compose(root, project.camera_affine_in(q0rg_id, frame))
    } else {
        root
    };
    rasterize_frame_impl(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        root,
        rig_overrides,
        scene_state,
        None,
        true,
        cache,
    )
}

/// Editor-only authoring view. Visible mask artwork leaves its children
/// unclipped; hiding the source artwork previews the actual clipping result.
/// This is transient and never changes the serialized project or export path.
#[derive(Clone, Copy)]
pub struct MaskEditingPreview<'a> {
    pub q0rg_id: u16,
    /// Raster pixels per editor point, including a reduced-resolution preview.
    pub outline_scale: f32,
    /// None uses playback mask visibility; Some enables mask artwork editing.
    pub hidden_artwork: Option<&'a HashSet<(u16, u16)>>,
    /// Filter root artwork only. Mask sources still contribute clipping alpha.
    pub excluded_layers: Option<&'a HashSet<u16>>,
    /// Paper and camera polygons in output pixels, before supersampling. When
    /// present, clear only their union to bg_rgba, keeping the editor backdrop
    /// transparent. This lets the software light pass shade the camera's
    /// background as well as its artwork, including beyond the document paper.
    pub background_regions: Option<&'a [[Vec2; 4]]>,
}

impl MaskEditingPreview<'_> {
    fn clips(self, mask_id: u16) -> bool {
        self.hidden_artwork
            .is_none_or(|hidden| hidden.contains(&(self.q0rg_id, mask_id)))
    }
}

/// Rasterize the editor's authoring view with exactly the supplied local-to-pixel
/// transform. `timeline_camera_applied` means `root` already includes the
/// timeline camera's affine, so the 3D pass can replace it with perspective.
#[allow(clippy::too_many_arguments)]
pub fn rasterize_q0rg_frame_with_mask_preview(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    root: Affine,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    mask_preview: Option<MaskEditingPreview<'_>>,
    timeline_camera_applied: bool,
) -> Vec<u8> {
    rasterize_frame_impl(
        project,
        q0rg_id,
        frame,
        w,
        h,
        ss,
        bg_rgba,
        root,
        rig_overrides,
        scene_state,
        mask_preview,
        timeline_camera_applied,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn rasterize_frame_impl(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    w: u32,
    h: u32,
    ss: u32,
    bg_rgba: [u8; 4],
    root: Affine,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    mask_preview: Option<MaskEditingPreview<'_>>,
    timeline_camera_applied: bool,
    cache: Option<&FrameRasterCache>,
) -> Vec<u8> {
    let ss = ss.max(1);
    let sw = w.saturating_mul(ss);
    let sh = h.saturating_mul(ss);
    let mask_preview = mask_preview.filter(|preview| preview.q0rg_id == q0rg_id);
    let background_regions = mask_preview.and_then(|preview| preview.background_regions);
    let mut hi = vec![0u8; (sw as usize).saturating_mul(sh as usize).saturating_mul(4)];
    if let Some(regions) = background_regions {
        let polygons = regions
            .iter()
            .map(|quad| {
                let mut points = quad
                    .iter()
                    .map(|point| Vec2::new(point.x * ss as f32, point.y * ss as f32))
                    .collect::<Vec<_>>();
                let winding = (0..4)
                    .map(|i| {
                        let a = points[i];
                        let b = points[(i + 1) % 4];
                        a.x * b.y - b.x * a.y
                    })
                    .sum::<f32>();
                if winding < 0.0 {
                    points.reverse();
                }
                points
            })
            .collect::<Vec<_>>();
        let [r, g, b, a] = bg_rgba;
        scanline_fill_multi(&polygons, Rgba { r, g, b, a }, &mut hi, sw, sh);
    } else {
        for px in hi.as_chunks_mut::<4>().0.iter_mut() {
            px.copy_from_slice(&bg_rgba);
        }
    }
    let outline_scale = mask_preview.map_or(1.0, |preview| preview.outline_scale);
    let previous_sample_scale =
        OUTLINE_SAMPLE_SCALE.with(|scale| scale.replace(ss as f32 * outline_scale));
    render_to_buffer(
        project,
        q0rg_id,
        frame,
        Affine::compose(Affine::from_uniform_scale(ss as f32), root),
        &mut hi,
        sw,
        sh,
        0,
        rig_overrides,
        scene_state,
        mask_preview,
        timeline_camera_applied,
        cache,
    );
    OUTLINE_SAMPLE_SCALE.with(|scale| scale.set(previous_sample_scale));
    if ss == 1 {
        return hi;
    }
    // Source-over compositing preserves an opaque stage. In that case the
    // premultiplied box filter reduces exactly to an integer RGB average.
    // Specializing export's two AA factors avoids three u64 divisions per
    // output pixel (and redundant alpha multiplication for every sample).
    if bg_rgba[3] == 255 && background_regions.is_none() {
        match ss {
            2 => return downscale_box_opaque_2x(&hi, w, h),
            4 => return downscale_box_opaque::<4>(&hi, w, h),
            _ => {}
        }
    }
    downscale_box(&hi, sw, w, h, ss)
}

fn downscale_box_opaque_2x(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    let stride = w as usize * 8;
    let mut out = vec![0; w as usize * h as usize * 4];
    if out.is_empty() {
        return out;
    }
    for (rows, output) in src
        .chunks_exact(stride * 2)
        .zip(out.chunks_exact_mut(w as usize * 4))
    {
        let (top, bottom) = rows.split_at(stride);
        for ((top, bottom), pixel) in top
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bottom.as_chunks::<8>().0.iter())
            .zip(output.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = u32::from_le_bytes(top[..4].try_into().unwrap());
            let b = u32::from_le_bytes(top[4..].try_into().unwrap());
            let c = u32::from_le_bytes(bottom[..4].try_into().unwrap());
            let d = u32::from_le_bytes(bottom[4..].try_into().unwrap());
            // Sum R/B in separate 16-bit lanes; four bytes cannot carry into
            // the adjacent lane. This is the same rounded four-sample box.
            let rb = (a & 0x00ff00ff) + (b & 0x00ff00ff) + (c & 0x00ff00ff) + (d & 0x00ff00ff);
            let g = ((a >> 8) & 255) + ((b >> 8) & 255) + ((c >> 8) & 255) + ((d >> 8) & 255);
            let rgba = (((rb + 0x00020002) >> 2) & 0x00ff00ff) | (((g + 2) >> 2) << 8) | 0xff000000;
            pixel.copy_from_slice(&rgba.to_le_bytes());
        }
    }
    out
}

fn downscale_box_opaque<const S: usize>(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    let stride = w as usize * S * 4;
    let mut out = vec![0; w as usize * h as usize * 4];
    if out.is_empty() {
        return out;
    }
    for (rows, output) in src
        .chunks_exact(stride * S)
        .zip(out.chunks_exact_mut(w as usize * 4))
    {
        for (x, pixel) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let mut sum = [0u32; 3];
            for dy in 0..S {
                let start = dy * stride + x * S * 4;
                for sample in rows[start..start + S * 4].as_chunks::<4>().0.iter() {
                    for channel in 0..3 {
                        sum[channel] += u32::from(sample[channel]);
                    }
                }
            }
            for channel in 0..3 {
                pixel[channel] = ((sum[channel] + (S * S / 2) as u32) / (S * S) as u32) as u8;
            }
            pixel[3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod export_filter_tests {
    use super::*;

    #[test]
    fn opaque_export_filter_is_byte_identical_to_premultiplied_filter() {
        fn check<const S: usize>(w: u32, h: u32) {
            let mut seed = 1234567u32;
            let mut pixels = vec![0; w as usize * h as usize * S * S * 4];
            for pixel in pixels.as_chunks_mut::<4>().0.iter_mut() {
                for value in &mut pixel[..3] {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *value = (seed >> 24) as u8;
                }
                pixel[3] = 255;
            }
            assert_eq!(
                downscale_box_opaque::<S>(&pixels, w, h),
                downscale_box(&pixels, w * S as u32, w, h, S as u32)
            );
            if S == 2 {
                assert_eq!(
                    downscale_box_opaque_2x(&pixels, w, h),
                    downscale_box(&pixels, w * 2, w, h, 2)
                );
            }
        }
        for (w, h) in [(0, 0), (0, 1), (1, 0), (1, 1), (7, 9), (320, 180)] {
            check::<2>(w, h);
            check::<4>(w, h);
        }
    }
}

fn downscale_box(src: &[u8], sw: u32, dw: u32, dh: u32, ss: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dw as usize).saturating_mul(dh as usize).saturating_mul(4)];
    let s = ss as usize;
    let n = (s * s) as u64;
    for y in 0..dh as usize {
        for x in 0..dw as usize {
            let mut premul_r = 0u64;
            let mut premul_g = 0u64;
            let mut premul_b = 0u64;
            let mut alpha = 0u64;
            for dy in 0..s {
                for dx in 0..s {
                    let sx = x * s + dx;
                    let sy = y * s + dy;
                    let idx = (sy * sw as usize + sx) * 4;
                    let a = u64::from(src[idx + 3]);
                    premul_r += u64::from(src[idx]) * a;
                    premul_g += u64::from(src[idx + 1]) * a;
                    premul_b += u64::from(src[idx + 2]) * a;
                    alpha += a;
                }
            }
            let oi = (y * dw as usize + x) * 4;
            match std::num::NonZeroU64::new(alpha) {
                None => out[oi..oi + 4].copy_from_slice(&[0, 0, 0, 0]),
                Some(nonzero_alpha) => {
                    let alpha = nonzero_alpha.get();
                    out[oi] = ((premul_r + alpha / 2) / alpha) as u8;
                    out[oi + 1] = ((premul_g + alpha / 2) / alpha) as u8;
                    out[oi + 2] = ((premul_b + alpha / 2) / alpha) as u8;
                    out[oi + 3] = ((alpha + n / 2) / n) as u8;
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_to_buffer(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    parent: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    depth: u8,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    mask_preview: Option<MaskEditingPreview<'_>>,
    timeline_camera_applied: bool,
    cache: Option<&FrameRasterCache>,
) {
    if depth > MAX_Q0RG_NESTING_DEPTH {
        return;
    }
    let Some(q) = project.q0rgs.iter().find(|q| q.q0rg_id == q0rg_id) else {
        return;
    };
    let local_frame = if q.frame_count > 0 {
        frame % q.frame_count
    } else {
        0
    };
    // Models and anything placed in 3D are drawn by the 3D pass.
    let three = depth == 0
        && three_pass::begin_root(
            project,
            q0rg_id,
            local_frame,
            parent,
            buffer,
            w,
            h,
            scene_state,
            timeline_camera_applied.then_some(frame),
        );
    let rig_pose = crate::rig::rig_for_q0rg(project, q0rg_id).map(|rig| {
        let overrides = rig_overrides
            .get(&q0rg_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        crate::rig::evaluate_rig(rig, f32::from(local_frame), overrides)
    });
    let rig_pose = crate::parenting::merge_into(project, q0rg_id, local_frame, rig_pose);
    // only rasterize mask layers that are referenced by a visible layer and
    // have active artwork on this frame. blank mask frames disable clipping,
    // including holds of a blank keyframe and cells beyond the mask's duration.
    let referenced_mask_ids = q
        .layers
        .iter()
        .filter(|layer| project.layer_is_visible(q0rg_id, layer.layer_id))
        .flat_map(|layer| project.layer_clipping_masks(q0rg_id, layer.layer_id))
        .filter(|mask_id| mask_preview.is_none_or(|preview| preview.clips(*mask_id)))
        .collect::<HashSet<_>>();
    let blank_mask_ids = q
        .layers
        .iter()
        .filter(|layer| referenced_mask_ids.contains(&layer.layer_id))
        .filter(|layer| active_placement_states_at(layer, local_frame).is_empty())
        .map(|layer| layer.layer_id)
        .collect::<HashSet<_>>();
    let mask_buffers = q
        .layers
        .iter()
        .filter(|layer| referenced_mask_ids.contains(&layer.layer_id))
        .filter(|layer| {
            project.layer_metadata(q0rg_id, layer.layer_id).kind == crate::v2::LayerKind::Mask
        })
        .filter(|layer| project.layer_is_visible(q0rg_id, layer.layer_id))
        .filter(|layer| !blank_mask_ids.contains(&layer.layer_id))
        .map(|layer| {
            let mut mask = vec![0u8; buffer.len()];
            let scoped = three_pass::begin_scope(&mask, w, h, 0.0, 0.0);
            render_layer_contents(
                project,
                q0rg_id,
                layer,
                local_frame,
                parent,
                &mut mask,
                w,
                h,
                depth,
                rig_overrides,
                scene_state,
                rig_pose.as_ref(),
                cache,
            );
            if scoped {
                three_pass::end(project, &mut mask);
            }
            let fx = project.layer_metadata(q0rg_id, layer.layer_id).fx.visual();
            if !fx.is_identity() {
                let mut filtered = vec![0u8; mask.len()];
                apply_placement_fx(&mut filtered, &mask, w, h, fx, parent.uniform_scale());
                mask = filtered;
            }
            (layer.layer_id, mask)
        })
        .collect::<HashMap<_, _>>();

    // Lights shine on the root timeline only, after its light layer.
    let lighting = (depth == 0)
        .then(|| frame_lighting(project, q0rg_id, local_frame, scene_state))
        .flatten();
    let mut lit = lighting.is_none();
    let mut previous_layer = None;
    for layer in &q.layers {
        if let Some(lighting) = lighting.as_ref().filter(|_| !lit) {
            if previous_layer.is_some() && previous_layer == lighting.layer_id {
                three_pass::flush(project, buffer);
                apply_lighting(buffer, w, h, parent, lighting);
                lit = true;
            }
        }
        previous_layer = Some(layer.layer_id);
        let excluded = mask_preview.is_some_and(|preview| {
            preview
                .excluded_layers
                .is_some_and(|excluded| excluded.contains(&layer.layer_id))
        });
        let look = scene_state.layer_look(project, q0rg_id, layer.layer_id);
        let visible = !excluded && look.visible && look.alpha > 0.0;
        if three {
            three_pass::next_layer(layer.layer_id, visible);
        }
        if !visible {
            continue;
        }
        let metadata = project.layer_metadata(q0rg_id, layer.layer_id);
        if metadata.kind == crate::v2::LayerKind::Mask
            && mask_preview.is_none_or(|preview| preview.clips(layer.layer_id))
        {
            continue;
        }
        // Filters and opacity apply to the composed layer, including overlap.
        let parent = look.shift(parent);
        let mask_sources = project
            .layer_clipping_masks(q0rg_id, layer.layer_id)
            .into_iter()
            .filter(|mask_id| mask_preview.is_none_or(|preview| preview.clips(*mask_id)))
            .filter(|mask_id| !blank_mask_ids.contains(mask_id))
            .collect::<Vec<_>>();
        let Some(masks) = mask_sources
            .iter()
            .map(|mask_layer_id| mask_buffers.get(mask_layer_id).map(Vec::as_slice))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let fx = metadata.fx;
        let mut layer_buffer =
            (look.alpha < 1.0 || !fx.is_identity()).then(|| vec![0u8; buffer.len()]);
        let layer_scope = layer_buffer
            .as_ref()
            .is_some_and(|pixels| three_pass::begin_scope(pixels, w, h, 0.0, 0.0));
        let target = layer_buffer.as_deref_mut().unwrap_or(&mut *buffer);
        if !masks.is_empty() {
            render_masked_layer_contents(
                project,
                q0rg_id,
                layer,
                local_frame,
                parent,
                target,
                w,
                h,
                depth,
                rig_overrides,
                scene_state,
                rig_pose.as_ref(),
                &masks,
                cache,
            );
        } else {
            render_layer_contents(
                project,
                q0rg_id,
                layer,
                local_frame,
                parent,
                target,
                w,
                h,
                depth,
                rig_overrides,
                scene_state,
                rig_pose.as_ref(),
                cache,
            );
        }
        if let Some(mut source) = layer_buffer {
            if layer_scope {
                three_pass::end(project, &mut source);
            }
            three_pass::flush(project, buffer);
            if fx.is_identity() {
                composite_rgba_with_blend(buffer, &source, BlendMode::Normal, look.alpha);
            } else {
                let mut filters = fx.visual();
                filters.opacity *= look.alpha;
                apply_placement_fx(buffer, &source, w, h, filters, parent.uniform_scale());
            }
        }
    }
    if let Some(lighting) = lighting.as_ref().filter(|_| !lit) {
        three_pass::flush(project, buffer);
        apply_lighting(buffer, w, h, parent, lighting);
    }
    if three {
        three_pass::end(project, buffer);
    }
}

/// How `q0rg_id` is lit on `frame`, if it has lights and they are on. A
/// hidden light layer turns the lights off.
pub fn frame_lighting(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    scene_state: &RuntimeSceneState,
) -> Option<crate::lighting::FrameLighting> {
    frame_lighting_with(project, q0rg_id, frame, scene_state, None)
}

/// `frame_lighting`, measuring lit instances with `bounds` when given.
pub fn frame_lighting_with(
    project: &ProjectV2,
    q0rg_id: u16,
    frame: u16,
    scene_state: &RuntimeSceneState,
    bounds: Option<&RuntimeBoundsCache>,
) -> Option<crate::lighting::FrameLighting> {
    let setup = scene_state
        .lighting
        .as_ref()
        .unwrap_or(&project.runtime.lighting)
        .setup(q0rg_id)?;
    if setup.lights.is_empty() && setup.darkness <= 0.0 {
        return None;
    }
    if let Some(layer_id) = setup.layer_id {
        let exists = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id));
        if exists && !project.layer_is_visible(q0rg_id, layer_id) {
            return None;
        }
    }
    let mut lighting = setup.frame(frame, project.meta.fps, |instance_id| {
        runtime_instance_follow(project, q0rg_id, frame, instance_id, scene_state, bounds)
    })?;
    // A light layer that is gone lights everything.
    if lighting.layer_id.is_some_and(|layer_id| {
        !project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .is_some_and(|q0rg| q0rg.layers.iter().any(|layer| layer.layer_id == layer_id))
    }) {
        lighting.layer_id = None;
    }
    Some(lighting)
}

/// Light is worked out every this many buffer pixels and blended in
/// between: it changes smoothly, and every pixel would cost far more.
const LIGHT_GRID: u32 = 4;

/// Lights what is in `buffer` so far: every pixel is multiplied by the
/// light reaching it, and glows are added on top. `parent` maps the lit
/// timeline's space to buffer pixels.
fn apply_lighting(
    buffer: &mut [u8],
    w: u32,
    h: u32,
    parent: Affine,
    lighting: &crate::lighting::FrameLighting,
) {
    let Some(inverse) = parent.inverse() else {
        return;
    };
    // Where each light can reach, in buffer pixels, to skip the rest.
    let reaches = lighting
        .lights
        .iter()
        .map(|light| {
            let [x, y] = light.position;
            let r = light.radius;
            StageBounds {
                min_x: x - r,
                min_y: y - r,
                max_x: x + r,
                max_y: y + r,
            }
            .transform(parent)
            .expand(LIGHT_GRID as f32)
        })
        .collect::<Vec<_>>();
    let columns = w.div_ceil(LIGHT_GRID) + 1;
    // Gain and added light, six numbers per grid point.
    let grid_row = |gy: u32, out: &mut Vec<f32>| {
        out.clear();
        let y = (gy * LIGHT_GRID) as f32 + 0.5;
        let near = reaches
            .iter()
            .enumerate()
            .filter(|(_, reach)| y >= reach.min_y && y <= reach.max_y)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        for gx in 0..columns {
            let x = (gx * LIGHT_GRID) as f32 + 0.5;
            let mut gain = lighting.shade;
            let mut added = [0.0f32; 3];
            let mut point = None;
            for &index in &near {
                let reach = reaches[index];
                if x < reach.min_x || x > reach.max_x {
                    continue;
                }
                let at = *point.get_or_insert_with(|| {
                    let stage = inverse.apply(Vec2::new(x, y));
                    [stage.x, stage.y]
                });
                let light = &lighting.lights[index];
                let strength = light.reach(at);
                let halo = light.halo(at);
                for channel in 0..3 {
                    gain[channel] += light.color[channel] * strength;
                    added[channel] += light.color[channel] * halo;
                }
            }
            out.extend(gain.map(|channel| channel.clamp(0.0, crate::lighting::MAX_GAIN)));
            out.extend(added.map(|channel| channel.clamp(0.0, 1.0)));
        }
    };
    let mut top = Vec::with_capacity(columns as usize * 6);
    let mut bottom = Vec::with_capacity(columns as usize * 6);
    let mut across = vec![0.0f32; columns as usize * 6];
    let step = 1.0 / LIGHT_GRID as f32;
    grid_row(0, &mut bottom);
    for gy in 0..h.div_ceil(LIGHT_GRID) {
        std::mem::swap(&mut top, &mut bottom);
        grid_row(gy + 1, &mut bottom);
        for y in (gy * LIGHT_GRID)..((gy + 1) * LIGHT_GRID).min(h) {
            let fy = (y - gy * LIGHT_GRID) as f32 * step;
            for ((value, upper), lower) in across.iter_mut().zip(&top).zip(&bottom) {
                *value = upper + (lower - upper) * fy;
            }
            let row_start = y as usize * w as usize * 4;
            let row = &mut buffer[row_start..row_start + w as usize * 4];
            for (gx, cell) in across.windows(12).step_by(6).enumerate() {
                let (left, right) = cell.split_at(6);
                let x0 = gx * LIGHT_GRID as usize;
                let x1 = (x0 + LIGHT_GRID as usize).min(w as usize);
                for x in x0..x1 {
                    let fx = (x - x0) as f32 * step;
                    let mut value = [0.0f32; 6];
                    for k in 0..6 {
                        value[k] = left[k] + (right[k] - left[k]) * fx;
                    }
                    let pixel = &mut row[x * 4..x * 4 + 4];
                    light_pixel(pixel, &value);
                }
            }
        }
    }
}

/// Lights one straight-alpha pixel: multiplied by the gain in `value[..3]`,
/// with the light in `value[3..]` added on top.
#[inline]
fn light_pixel(pixel: &mut [u8], value: &[f32; 6]) {
    let cover = value[3].max(value[4]).max(value[5]);
    if pixel[3] == 255 {
        // Opaque, the usual case: no alpha to weigh.
        for channel in 0..3 {
            let lit = f32::from(pixel[channel]) * value[channel] + value[channel + 3] * 255.0;
            pixel[channel] = (lit + 0.5).min(255.0) as u8;
        }
        return;
    }
    let alpha = f32::from(pixel[3]) / 255.0;
    let lit_alpha = (alpha + (1.0 - alpha) * cover).min(1.0);
    if lit_alpha <= 0.0 {
        return;
    }
    for channel in 0..3 {
        let premultiplied = f32::from(pixel[channel]) * alpha;
        let lit = premultiplied * value[channel] + value[channel + 3] * 255.0;
        pixel[channel] = (lit / lit_alpha).round().clamp(0.0, 255.0) as u8;
    }
    pixel[3] = (lit_alpha * 255.0).round() as u8;
}

fn normalize_visual_fx(mut fx: PlacementFx) -> PlacementFx {
    if fx
        .blur
        .is_some_and(|blur| blur.radius_x <= 0.5 && blur.radius_y <= 0.5)
    {
        fx.blur = None;
    }
    if fx
        .glow
        .is_some_and(|glow| glow.strength <= 1.0e-6 || glow.color.a == 0)
    {
        fx.glow = None;
    }
    if fx
        .shadow
        .is_some_and(|shadow| shadow.strength <= 1.0e-6 || shadow.color.a == 0)
    {
        fx.shadow = None;
    }
    if fx
        .outline
        .is_some_and(|outline| outline.width <= 0.0 || outline.color.a == 0)
    {
        fx.outline = None;
    }
    if fx.tint.is_some_and(|tint| tint.amount <= 1.0e-6) {
        fx.tint = None;
    }
    fx
}

#[allow(clippy::too_many_arguments)]
fn render_layer_contents(
    project: &ProjectV2,
    q0rg_id: u16,
    layer: &crate::v2::Layer,
    local_frame: u16,
    parent: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    depth: u8,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    rig_pose: Option<&crate::rig::RigPose>,
    cache: Option<&FrameRasterCache>,
) {
    let shape_morph = crate::shape_tween::project_layer_morph(project, layer, local_frame);
    let active_states = match cache {
        Some(cache) => cache.active_placements(q0rg_id, layer, local_frame),
        None => active_placement_states_at(layer, local_frame),
    };
    for mut active in active_states {
        let Some(placement) = layer.placements.get(active.index) else {
            continue;
        };
        active.fx.opacity *=
            scene_state.instance_alpha(InstanceKey::new(q0rg_id, placement.instance_id));
        if active.fx.opacity <= 0.0 {
            continue;
        }
        let morphed = shape_morph
            .as_ref()
            .and_then(|morph| morph.for_placement(active.index));
        let authored_affine = rig_pose
            .and_then(|pose| pose.binding_transform(placement.instance_id))
            .unwrap_or_else(|| Affine::from_transform(active.transform));
        let key = InstanceKey::new(q0rg_id, placement.instance_id);
        let local_affine = scene_state.effective_affine(key, authored_affine);
        let visual_fx = normalize_visual_fx(active.fx);
        if three_pass::take(
            project,
            q0rg_id,
            placement,
            &visual_fx,
            parent,
            local_affine,
            local_frame,
            active.playback_start_frame,
            buffer,
        ) {
            continue;
        }
        let composed = Affine::compose(parent, local_affine);
        if visual_fx.is_identity() {
            render_placement_target(
                project,
                q0rg_id,
                placement,
                active.playback_start_frame,
                visual_fx,
                local_frame,
                composed,
                buffer,
                w,
                h,
                depth,
                rig_overrides,
                scene_state,
                crate::rig::rig_for_q0rg(project, q0rg_id),
                rig_pose,
                morphed,
                cache,
            );
        } else {
            let has_spatial_fx = visual_fx.blur.is_some()
                || visual_fx.glow.is_some()
                || visual_fx.shadow.is_some()
                || visual_fx.outline.is_some();

            // Zero-allocation direct path for single non-overlapping assets that
            // only apply opacity, tint, and/or blend mode (e.g. hundreds of
            // tinted Add-blended particle sparks or a fading video layer).
            if !has_spatial_fx
                && morphed.is_none()
                && rig_pose.is_none()
                && matches!(placement.target, Target::Asset(_))
            {
                if let Target::Asset(id) = placement.target {
                    if let Some(asset) = project.assets.iter().find(|asset| asset.id() == id) {
                        match asset {
                            Asset::Vector(v)
                                if v.stroke.is_none()
                                    && !project.asset_appearances.contains_key(&id) =>
                            {
                                if let Some(mut fill) = v.fill {
                                    if let Some(tint) =
                                        visual_fx.tint.filter(|tint| tint.amount > 1.0e-6)
                                    {
                                        let amount = tint.amount.clamp(0.0, 1.0);
                                        let inv = 1.0 - amount;
                                        fill.r = (f32::from(fill.r) * inv
                                            + f32::from(tint.color.r) * amount)
                                            .round()
                                            .clamp(0.0, 255.0)
                                            as u8;
                                        fill.g = (f32::from(fill.g) * inv
                                            + f32::from(tint.color.g) * amount)
                                            .round()
                                            .clamp(0.0, 255.0)
                                            as u8;
                                        fill.b = (f32::from(fill.b) * inv
                                            + f32::from(tint.color.b) * amount)
                                            .round()
                                            .clamp(0.0, 255.0)
                                            as u8;
                                    }
                                    let alpha = (f32::from(fill.a) * visual_fx.opacity)
                                        .round()
                                        .clamp(0.0, 255.0)
                                        as u8;
                                    if alpha > 0 {
                                        three_pass::flush(project, buffer);
                                        let contours: Vec<Vec<Vec2>> = v
                                            .paths
                                            .iter()
                                            .filter(|path| path.closed)
                                            .map(|path| {
                                                flatten_path(path, FLATTEN_SAMPLES)
                                                    .iter()
                                                    .map(|point| composed.apply(*point))
                                                    .collect()
                                            })
                                            .collect();
                                        scanline_fill_multi_blended(
                                            &contours,
                                            Rgba { a: alpha, ..fill },
                                            visual_fx.blend_mode,
                                            buffer,
                                            w,
                                            h,
                                        );
                                    }
                                    continue;
                                }
                            }
                            Asset::Bitmap(b) if visual_fx.tint.is_none() => {
                                three_pass::flush(project, buffer);
                                rasterize_bitmap_blended(
                                    b,
                                    composed,
                                    visual_fx.blend_mode,
                                    visual_fx.opacity,
                                    buffer,
                                    w,
                                    h,
                                );
                                continue;
                            }
                            Asset::Q0v(v) if visual_fx.tint.is_none() => {
                                three_pass::flush(project, buffer);
                                let elapsed =
                                    local_frame.saturating_sub(active.playback_start_frame);
                                if let Some(bitmap) = video::frame(v, elapsed, project.meta.fps) {
                                    rasterize_bitmap_blended(
                                        &bitmap,
                                        composed,
                                        visual_fx.blend_mode,
                                        visual_fx.opacity,
                                        buffer,
                                        w,
                                        h,
                                    );
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
            }

            let active_normalized = ActivePlacementState {
                fx: visual_fx,
                ..active
            };
            let tile = fx_tile(
                project,
                q0rg_id,
                placement,
                &active_normalized,
                local_frame,
                composed,
                depth,
                rig_overrides,
                scene_state,
                morphed,
                w,
                h,
                cache.map(|cache| &cache.bounds),
            );
            let (min_x, min_y, max_x, max_y) = match tile {
                FxTile::Offscreen => continue,
                FxTile::Region(region) => region,
                FxTile::Unknown => (0, 0, w, h),
            };
            let (tile_w, tile_h) = (max_x - min_x, max_y - min_y);

            // Cache static isolated/filtered placements (glow/blur/shadow/outline,
            // or isolated Q0rg groups such as translucent static background glows)
            // across frames in `FrameRasterCache`.
            let cacheable_fx_key = if (has_spatial_fx
                || visual_fx.tint.is_some()
                || matches!(placement.target, Target::Q0rg(_)))
                && morphed.is_none()
                && rig_pose.is_none()
                && rig_overrides.is_empty()
                && scene_state.is_empty()
                && visual_fx.three.is_none()
            {
                cache.and_then(|c| {
                    let target_frame = match placement.target {
                        Target::Asset(id) => {
                            let is_static = project
                                .assets
                                .iter()
                                .find(|a| a.id() == id)
                                .is_some_and(|a| {
                                    !matches!(a, Asset::Q0v(_) | Asset::Model(_) | Asset::Rig(_))
                                });
                            is_static.then_some(0u16)?
                        }
                        Target::Q0rg(child_id)
                            if child_id != q0rg_id && !c.dynamic_q0rgs.contains(&child_id) =>
                        {
                            crate::v2::resolve_q0rg_playback_frame(
                                project,
                                child_id,
                                local_frame,
                                active.playback_start_frame,
                                visual_fx.q0rg_playback,
                            )
                        }
                        _ => return None,
                    };
                    let pixel_fx = normalize_visual_fx(placement_fx_in_pixels(
                        visual_fx,
                        composed.uniform_scale(),
                    ));
                    Some((
                        CachedFxTileKey {
                            q0rg_id,
                            layer_id: layer.layer_id,
                            placement_index: active.index,
                            target_frame,
                            composed_bits: [
                                composed.a11.to_bits(),
                                composed.a12.to_bits(),
                                composed.a21.to_bits(),
                                composed.a22.to_bits(),
                                composed.tx.to_bits(),
                                composed.ty.to_bits(),
                            ],
                            fx_hash: hash_visual_fx(pixel_fx),
                            tile_rect: (min_x, min_y, tile_w, tile_h),
                        },
                        pixel_fx,
                    ))
                })
            } else {
                None
            };

            if let (Some(c), Some((fx_key, pixel_fx))) = (cache, cacheable_fx_key) {
                three_pass::flush(project, buffer);
                if let Some(cached_tile) = c.fx_tile(fx_key, || {
                    let mut source = vec![0u8; tile_w as usize * tile_h as usize * 4];
                    render_placement_target(
                        project,
                        q0rg_id,
                        placement,
                        active.playback_start_frame,
                        visual_fx,
                        local_frame,
                        tile_shift(min_x, min_y, composed),
                        &mut source,
                        tile_w,
                        tile_h,
                        depth,
                        rig_overrides,
                        scene_state,
                        crate::rig::rig_for_q0rg(project, q0rg_id),
                        rig_pose,
                        morphed,
                        cache,
                    );
                    let (body_min_x, body_min_y, body_max_x, body_max_y) =
                        rgba_alpha_bounds(&source, tile_w, tile_h)?;
                    let outline_padding = pixel_fx
                        .outline
                        .filter(|outline| outline.width > 0.0 && outline.color.a > 0)
                        .map_or(0, |outline| {
                            (outline.width * OUTLINE_SAMPLE_SCALE.with(|scale| scale.get())).ceil()
                                as u32
                                + 2
                        });
                    let padding = placement_fx_padding(pixel_fx).max(outline_padding);
                    let sub_x0 = body_min_x.saturating_sub(padding);
                    let sub_y0 = body_min_y.saturating_sub(padding);
                    let sub_x1 = body_max_x.saturating_add(padding).min(tile_w);
                    let sub_y1 = body_max_y.saturating_add(padding).min(tile_h);
                    let sub_w = sub_x1.saturating_sub(sub_x0);
                    let sub_h = sub_y1.saturating_sub(sub_y0);
                    if sub_w == 0 || sub_h == 0 {
                        return None;
                    }
                    let group = if sub_x0 == 0 && sub_y0 == 0 && sub_w == tile_w && sub_h == tile_h
                    {
                        build_visual_fx_group(&source, tile_w, tile_h, pixel_fx, pixel_fx.outline)
                    } else {
                        let src_sub =
                            copy_rgba_rect(&source, tile_w, sub_x0, sub_y0, sub_x1, sub_y1);
                        build_visual_fx_group(&src_sub, sub_w, sub_h, pixel_fx, pixel_fx.outline)
                    };
                    let crop = crop_rgba_alpha(&group, sub_w, sub_h)?;
                    Some(CachedFxTileValue {
                        offset_x: sub_x0 + crop.x,
                        offset_y: sub_y0 + crop.y,
                        width: crop.width,
                        height: crop.height,
                        rgba: crop.rgba,
                    })
                }) {
                    composite_rgba_rect_with_blend(
                        buffer,
                        w,
                        min_x + cached_tile.offset_x,
                        min_y + cached_tile.offset_y,
                        &cached_tile.rgba,
                        cached_tile.width,
                        cached_tile.height,
                        visual_fx.blend_mode,
                        visual_fx.opacity,
                    );
                }
                continue;
            }

            let mut source = vec![0u8; tile_w as usize * tile_h as usize * 4];
            let scoped =
                three_pass::begin_scope(&source, tile_w, tile_h, min_x as f32, min_y as f32);
            render_placement_target(
                project,
                q0rg_id,
                placement,
                active.playback_start_frame,
                visual_fx,
                local_frame,
                tile_shift(min_x, min_y, composed),
                &mut source,
                tile_w,
                tile_h,
                depth,
                rig_overrides,
                scene_state,
                crate::rig::rig_for_q0rg(project, q0rg_id),
                rig_pose,
                morphed,
                cache,
            );
            if scoped {
                three_pass::end(project, &mut source);
            }
            three_pass::flush(project, buffer);
            apply_placement_fx_into_rect(
                buffer,
                w,
                min_x,
                min_y,
                &source,
                tile_w,
                tile_h,
                visual_fx,
                composed.uniform_scale(),
            );
        }
    }
}

/// Where an effected placement can draw in a `w` by `h` buffer. Its
/// isolated group renders into just that tile: hundreds of tinted, fading
/// particles would otherwise each take a whole frame-sized scratch buffer.
enum FxTile {
    /// Nothing of it lands in the buffer.
    Offscreen,
    /// Min x, min y, max x, max y in buffer pixels, max exclusive.
    Region((u32, u32, u32, u32)),
    /// Its extent cannot be measured up front; render the whole buffer.
    Unknown,
}

#[allow(clippy::too_many_arguments)]
fn fx_tile(
    project: &ProjectV2,
    q0rg_id: u16,
    placement: &Placement,
    active: &ActivePlacementState,
    local_frame: u16,
    composed: Affine,
    depth: u8,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    morphed: Option<&[crate::v2::VectorAsset]>,
    w: u32,
    h: u32,
    cache: Option<&RuntimeBoundsCache>,
) -> FxTile {
    // Bounds pose rigs from the scene state; when the caller overrides rigs
    // separately they could disagree with what gets drawn.
    if *rig_overrides != scene_state.rig_overrides {
        return FxTile::Unknown;
    }
    let bounds = match morphed {
        Some(shapes) => shapes
            .iter()
            .filter_map(|shape| vector_local_visual_bounds(project, shape))
            .map(|bounds| bounds.transform(composed))
            .reduce(StageBounds::union),
        None => placement_target_stage_bounds(
            project,
            q0rg_id,
            placement,
            active.playback_start_frame,
            active.fx,
            local_frame,
            composed,
            depth,
            scene_state,
            cache,
        ),
    };
    let Some(bounds) = bounds else {
        return FxTile::Unknown;
    };
    let padding = placement_fx_padding(placement_fx_in_pixels(active.fx, composed.uniform_scale()));
    // Two more pixels cover antialiased edges.
    let bounds = bounds.expand(padding as f32 + 2.0);
    let min_x = bounds.min_x.floor().max(0.0);
    let min_y = bounds.min_y.floor().max(0.0);
    let max_x = bounds.max_x.ceil().min(w as f32);
    let max_y = bounds.max_y.ceil().min(h as f32);
    if min_x < max_x && min_y < max_y {
        FxTile::Region((min_x as u32, min_y as u32, max_x as u32, max_y as u32))
    } else if [min_x, min_y, max_x, max_y]
        .iter()
        .all(|value| value.is_finite())
    {
        FxTile::Offscreen
    } else {
        FxTile::Unknown
    }
}

/// `composed`, drawing into a tile whose top left is at `x`, `y`.
fn tile_shift(x: u32, y: u32, composed: Affine) -> Affine {
    if x == 0 && y == 0 {
        return composed;
    }
    Affine {
        tx: composed.tx - x as f32,
        ty: composed.ty - y as f32,
        ..composed
    }
}

fn mask_alpha_bounds(masks: &[&[u8]], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let (mut left, mut top, mut right, mut bottom) = (0, 0, w, h);
    for mask in masks {
        let (x0, y0, x1, y1) = rgba_alpha_bounds(mask, w, h)?;
        left = left.max(x0);
        top = top.max(y0);
        right = right.min(x1);
        bottom = bottom.min(y1);
    }
    (left < right && top < bottom).then_some((left, top, right, bottom))
}

#[allow(clippy::too_many_arguments)]
fn render_masked_layer_contents(
    project: &ProjectV2,
    q0rg_id: u16,
    layer: &crate::v2::Layer,
    local_frame: u16,
    parent: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    depth: u8,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    rig_pose: Option<&crate::rig::RigPose>,
    masks: &[&[u8]],
    cache: Option<&FrameRasterCache>,
) {
    let shape_morph = crate::shape_tween::project_layer_morph(project, layer, local_frame);
    let mut projected_mask_bounds = None;
    let active_states = match cache {
        Some(cache) => cache.active_placements(q0rg_id, layer, local_frame),
        None => active_placement_states_at(layer, local_frame),
    };
    for mut active in active_states {
        let Some(placement) = layer.placements.get(active.index) else {
            continue;
        };
        active.fx.opacity *=
            scene_state.instance_alpha(InstanceKey::new(q0rg_id, placement.instance_id));
        if active.fx.opacity <= 0.0 {
            continue;
        }
        let visual_fx = normalize_visual_fx(active.fx);
        let active = ActivePlacementState {
            fx: visual_fx,
            ..active
        };
        let morphed = shape_morph
            .as_ref()
            .and_then(|morph| morph.for_placement(active.index));
        let authored_affine = rig_pose
            .and_then(|pose| pose.binding_transform(placement.instance_id))
            .unwrap_or_else(|| Affine::from_transform(active.transform));
        let key = InstanceKey::new(q0rg_id, placement.instance_id);
        let local_affine = scene_state.effective_affine(key, authored_affine);
        let composed = Affine::compose(parent, local_affine);
        let (min_x, min_y, max_x, max_y) =
            if three_pass::needs_projected_bounds(project, placement, &active.fx, buffer) {
                // Crop to where the screen-space stencil can show this placement.
                // Its unprojected bounds may be somewhere else entirely.
                let Some((x0, y0, x1, y1)) =
                    *projected_mask_bounds.get_or_insert_with(|| mask_alpha_bounds(masks, w, h))
                else {
                    continue;
                };
                let padding = placement_fx_padding(placement_fx_in_pixels(
                    active.fx,
                    composed.uniform_scale(),
                ))
                .saturating_add(2);
                (
                    x0.saturating_sub(padding),
                    y0.saturating_sub(padding),
                    x1.saturating_add(padding).min(w),
                    y1.saturating_add(padding).min(h),
                )
            } else {
                match fx_tile(
                    project,
                    q0rg_id,
                    placement,
                    &active,
                    local_frame,
                    composed,
                    depth,
                    rig_overrides,
                    scene_state,
                    morphed,
                    w,
                    h,
                    cache.map(|cache| &cache.bounds),
                ) {
                    FxTile::Offscreen => continue,
                    FxTile::Region(region) => region,
                    FxTile::Unknown => (0, 0, w, h),
                }
            };
        let (tile_w, tile_h) = (max_x - min_x, max_y - min_y);
        if tile_w == 0 || tile_h == 0 {
            continue;
        }
        let mut source = vec![0u8; tile_w as usize * tile_h as usize * 4];
        // A masked tile has a 3D pass of its own.
        let scoped = three_pass::begin_scope(&source, tile_w, tile_h, min_x as f32, min_y as f32);
        let tile_parent = tile_shift(min_x, min_y, parent);
        let taken = scoped
            && three_pass::take(
                project,
                q0rg_id,
                placement,
                &PlacementFx {
                    opacity: 1.0,
                    ..active.fx
                },
                tile_parent,
                local_affine,
                local_frame,
                active.playback_start_frame,
                &source,
            );
        if !taken {
            render_placement_target(
                project,
                q0rg_id,
                placement,
                active.playback_start_frame,
                active.fx,
                local_frame,
                tile_shift(min_x, min_y, composed),
                &mut source,
                tile_w,
                tile_h,
                depth,
                rig_overrides,
                scene_state,
                crate::rig::rig_for_q0rg(project, q0rg_id),
                rig_pose,
                morphed,
                cache,
            );
        }
        if scoped {
            three_pass::end(project, &mut source);
        }
        three_pass::flush(project, buffer);
        let mut tile = if active.fx.is_identity() {
            source
        } else {
            let mut effected = vec![0u8; source.len()];
            let mut isolated_fx = active.fx;
            isolated_fx.blend_mode = BlendMode::Normal;
            apply_placement_fx(
                &mut effected,
                &source,
                tile_w,
                tile_h,
                isolated_fx,
                composed.uniform_scale(),
            );
            effected
        };
        let tile_stride = tile_w as usize * 4;
        for (row, source) in tile.chunks_exact_mut(tile_stride).enumerate() {
            let offset = ((min_y as usize + row) * w as usize + min_x as usize) * 4;
            for (column, pixel) in source.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if pixel[3] == 0 {
                    continue;
                }
                let alpha_index = offset + column * 4 + 3;
                let mask_alpha = masks.iter().fold(255u16, |alpha, mask| {
                    (alpha * u16::from(mask[alpha_index]) + 127) / 255
                });
                pixel[3] = ((u16::from(pixel[3]) * mask_alpha + 127) / 255) as u8;
            }
            composite_rgba_with_blend(
                &mut buffer[offset..offset + tile_stride],
                source,
                active.fx.blend_mode,
                1.0,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_placement_target(
    project: &ProjectV2,
    host_q0rg_id: u16,
    placement: &Placement,
    playback_start_frame: u16,
    resolved_fx: PlacementFx,
    local_frame: u16,
    composed: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    depth: u8,
    rig_overrides: &crate::rig::RigRuntimeOverrides,
    scene_state: &RuntimeSceneState,
    rig: Option<&crate::v2::RigAsset>,
    rig_pose: Option<&crate::rig::RigPose>,
    morphed: Option<&[crate::v2::VectorAsset]>,
    cache: Option<&FrameRasterCache>,
) {
    if let Some(shapes) = morphed {
        three_pass::flush(project, buffer);
        // Inside a shape tween the stored asset is replaced by its in-between.
        for shape in shapes {
            rasterize_vector(shape, None, composed, buffer, w, h, None);
        }
        return;
    }
    let target = match (rig, rig_pose) {
        (Some(rig), Some(pose)) => {
            crate::rig::resolved_variant_target(rig, pose, placement.instance_id, placement.target)
        }
        _ => placement.target,
    };
    match target {
        Target::Asset(id) => {
            if let Some(asset) = project.assets.iter().find(|asset| asset.id() == id) {
                let deformed = match (asset, rig, rig_pose) {
                    (Asset::Vector(vector), Some(rig), Some(pose)) => {
                        crate::rig::deform_vector_for_instance(
                            rig,
                            pose,
                            placement.instance_id,
                            vector,
                        )
                        .map(Asset::Vector)
                    }
                    _ => None,
                };
                let asset = deformed.as_ref().unwrap_or(asset);
                three_pass::flush(project, buffer);
                let mut context = AssetRasterContext {
                    transform: composed,
                    buffer,
                    width: w,
                    height: h,
                    elapsed_host_frames: local_frame.saturating_sub(playback_start_frame),
                    host_fps: project.meta.fps,
                    cache: cache.filter(|_| deformed.is_none()),
                };
                rasterize_asset(asset, project.asset_appearances.get(&id), &mut context);
            }
        }
        Target::Q0rg(child_id) if child_id != host_q0rg_id => {
            let fallback_frame = crate::v2::resolve_q0rg_playback_frame(
                project,
                child_id,
                local_frame,
                playback_start_frame,
                resolved_fx.q0rg_playback,
            );
            let key = InstanceKey::new(host_q0rg_id, placement.instance_id);
            let (child_frame, child_scene) = scene_state.child_context(key, fallback_frame);
            let child_rig = if child_scene.rig_overrides.is_empty() {
                rig_overrides
            } else {
                &child_scene.rig_overrides
            };
            render_to_buffer(
                project,
                child_id,
                child_frame,
                composed,
                buffer,
                w,
                h,
                depth + 1,
                child_rig,
                child_scene,
                None,
                false,
                cache,
            );
        }
        _ => {}
    }
}

fn alpha_channel(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| pixel[3])
        .collect()
}

fn gaussian_blur_rgba_xy(
    source: &[u8],
    width: u32,
    height: u32,
    support_radius_x: f32,
    support_radius_y: f32,
    quality: u8,
) -> Vec<u8> {
    if source.is_empty() || (support_radius_x <= 0.5 && support_radius_y <= 0.5) {
        return source.to_vec();
    }
    let alpha = alpha_channel(source);
    let blurred_alpha = gaussian_blur_alpha_xy(
        &alpha,
        width,
        height,
        support_radius_x,
        support_radius_y,
        quality,
    );
    let mut premul_channels = [Vec::new(), Vec::new(), Vec::new()];
    for channel in &mut premul_channels {
        channel.reserve(alpha.len());
    }
    for pixel in source.as_chunks::<4>().0.iter() {
        let a = u16::from(pixel[3]);
        for channel in 0..3 {
            premul_channels[channel].push(((u16::from(pixel[channel]) * a + 127) / 255) as u8);
        }
    }
    let blurred_channels = premul_channels.map(|channel| {
        gaussian_blur_alpha_xy(
            &channel,
            width,
            height,
            support_radius_x,
            support_radius_y,
            quality,
        )
    });
    let mut out = vec![0u8; source.len()];
    for (index, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let a = blurred_alpha[index];
        pixel[3] = a;
        if a == 0 {
            continue;
        }
        for channel in 0..3 {
            pixel[channel] = ((u32::from(blurred_channels[channel][index]) * 255
                + u32::from(a) / 2)
                / u32::from(a))
            .min(255) as u8;
        }
    }
    out
}

fn composite_mask_color(
    target: &mut [u8],
    mask: &[u8],
    width: u32,
    height: u32,
    color: Rgba,
    strength: f32,
    offset: (i32, i32),
) {
    let (offset_x, offset_y) = offset;
    let width_i = width as i32;
    let height_i = height as i32;
    let strength = strength.max(0.0);
    if color.a == 0 || strength <= 0.0 || width_i == 0 || height_i == 0 {
        return;
    }
    let scale = (f32::from(color.a) / 255.0) * strength;
    let alpha_lut: [u8; 256] = std::array::from_fn(|m| {
        if m == 0 {
            0
        } else {
            (m as f32 * scale).round().clamp(0.0, 255.0) as u8
        }
    });
    let sy_start = (-offset_y).max(0);
    let sy_end = (height_i - offset_y).min(height_i);
    let sx_start = (-offset_x).max(0);
    let sx_end = (width_i - offset_x).min(width_i);
    if sy_start >= sy_end || sx_start >= sx_end {
        return;
    }
    let w_usize = width as usize;
    for sy in sy_start..sy_end {
        let dy = (sy + offset_y) as usize;
        let src_row = sy as usize * w_usize;
        let dst_row = dy * w_usize;
        for sx in sx_start..sx_end {
            let m = mask[src_row + sx as usize];
            if m == 0 {
                continue;
            }
            let alpha = alpha_lut[usize::from(m)];
            if alpha == 0 {
                continue;
            }
            let destination = (dst_row + (sx + offset_x) as usize) * 4;
            blend_pixel(
                target,
                destination,
                Rgba {
                    r: color.r,
                    g: color.g,
                    b: color.b,
                    a: alpha,
                },
            );
        }
    }
}

fn blend_channel(mode: BlendMode, backdrop: u8, source: u8) -> u8 {
    let b = u32::from(backdrop);
    let s = u32::from(source);
    match mode {
        BlendMode::Normal => source,
        BlendMode::Multiply => ((b * s + 127) / 255) as u8,
        BlendMode::Screen => (255 - ((255 - b) * (255 - s) + 127) / 255) as u8,
        BlendMode::Add => (b + s).min(255) as u8,
        BlendMode::Overlay => {
            if b < 128 {
                ((2 * b * s + 127) / 255).min(255) as u8
            } else {
                (255 - ((2 * (255 - b) * (255 - s) + 127) / 255).min(255)) as u8
            }
        }
    }
}

fn composite_rgba_with_blend(destination: &mut [u8], source: &[u8], mode: BlendMode, opacity: f32) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let full_opacity = opacity >= 1.0 - 1.0e-6;
    let opacity_lut: [u8; 256] = if full_opacity {
        std::array::from_fn(|i| i as u8)
    } else {
        std::array::from_fn(|i| (i as f32 * opacity).round().clamp(0.0, 255.0) as u8)
    };

    if mode == BlendMode::Normal {
        for (dst, src) in destination
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(source.as_chunks::<4>().0.iter())
        {
            let sa_u8 = opacity_lut[usize::from(src[3])];
            if sa_u8 == 0 {
                continue;
            }
            if sa_u8 == 255 {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
                continue;
            }
            let da_u8 = dst[3];
            if da_u8 == 0 {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = sa_u8;
                continue;
            }
            let sa = u32::from(sa_u8);
            let inv_sa = 255 - sa;
            if da_u8 == 255 {
                dst[0] = ((u32::from(src[0]) * sa + u32::from(dst[0]) * inv_sa + 127) / 255) as u8;
                dst[1] = ((u32::from(src[1]) * sa + u32::from(dst[1]) * inv_sa + 127) / 255) as u8;
                dst[2] = ((u32::from(src[2]) * sa + u32::from(dst[2]) * inv_sa + 127) / 255) as u8;
                continue;
            }
            let da = u32::from(da_u8);
            let out_a_num = sa * 255 + da * inv_sa;
            let half = out_a_num / 2;
            dst[0] = ((u32::from(src[0]) * sa * 255 + u32::from(dst[0]) * da * inv_sa + half)
                / out_a_num) as u8;
            dst[1] = ((u32::from(src[1]) * sa * 255 + u32::from(dst[1]) * da * inv_sa + half)
                / out_a_num) as u8;
            dst[2] = ((u32::from(src[2]) * sa * 255 + u32::from(dst[2]) * da * inv_sa + half)
                / out_a_num) as u8;
            dst[3] = ((out_a_num + 127) / 255) as u8;
        }
        return;
    }

    for (dst, src) in destination
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(source.as_chunks::<4>().0.iter())
    {
        if src[3] == 0 {
            continue;
        }
        let sa = (f32::from(src[3]) * opacity / 255.0).clamp(0.0, 1.0);
        if sa <= 0.0 {
            continue;
        }
        let da_u8 = dst[3];
        if da_u8 == 0 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
            dst[3] = (sa * 255.0).round().clamp(0.0, 255.0) as u8;
            continue;
        }
        if da_u8 == 255 {
            let inv_sa = 1.0 - sa;
            for channel in 0..3 {
                let mixed = blend_channel(mode, dst[channel], src[channel]);
                dst[channel] = (f32::from(mixed) * sa + f32::from(dst[channel]) * inv_sa)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
            continue;
        }
        let da = f32::from(da_u8) / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0 {
            dst.copy_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let inv_out_a = 1.0 / out_a;
        for channel in 0..3 {
            let mixed = blend_channel(mode, dst[channel], src[channel]);
            let blended = (f32::from(src[channel]) * (1.0 - da) + f32::from(mixed) * da)
                .round()
                .clamp(0.0, 255.0) as u8;
            let source_premul = f32::from(blended) * sa;
            let destination_premul = f32::from(dst[channel]) * da * (1.0 - sa);
            dst[channel] = ((source_premul + destination_premul) * inv_out_a)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
        dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_rgba_rect_with_blend(
    destination: &mut [u8],
    destination_width: u32,
    min_x: u32,
    min_y: u32,
    source: &[u8],
    tile_width: u32,
    tile_height: u32,
    mode: BlendMode,
    opacity: f32,
) {
    let row_bytes = tile_width as usize * 4;
    if row_bytes == 0 || tile_height == 0 || opacity <= 0.0 {
        return;
    }
    for row in 0..tile_height as usize {
        let dst_start = ((min_y as usize + row) * destination_width as usize + min_x as usize) * 4;
        let src_start = row * row_bytes;
        composite_rgba_with_blend(
            &mut destination[dst_start..dst_start + row_bytes],
            &source[src_start..src_start + row_bytes],
            mode,
            opacity,
        );
    }
}

fn rgba_alpha_bounds(source: &[u8], width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut any = false;
    for y in 0..height {
        for x in 0..width {
            let alpha = source[((y * width + x) * 4 + 3) as usize];
            if alpha == 0 {
                continue;
            }
            any = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + 1);
            max_y = max_y.max(y + 1);
        }
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

fn copy_rgba_rect(
    source: &[u8],
    source_width: u32,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
) -> Vec<u8> {
    let width = (max_x - min_x) as usize;
    let height = (max_y - min_y) as usize;
    let mut out = vec![0u8; width * height * 4];
    for row in 0..height {
        let source_start = ((min_y as usize + row) * source_width as usize + min_x as usize) * 4;
        let source_end = source_start + width * 4;
        let destination_start = row * width * 4;
        out[destination_start..destination_start + width * 4]
            .copy_from_slice(&source[source_start..source_end]);
    }
    out
}

#[cfg(test)]
fn write_rgba_rect(
    destination: &mut [u8],
    destination_width: u32,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
    source: &[u8],
) {
    let width = (max_x - min_x) as usize;
    let height = (max_y - min_y) as usize;
    for row in 0..height {
        let destination_start =
            ((min_y as usize + row) * destination_width as usize + min_x as usize) * 4;
        let source_start = row * width * 4;
        destination[destination_start..destination_start + width * 4]
            .copy_from_slice(&source[source_start..source_start + width * 4]);
    }
}

fn placement_fx_in_pixels(fx: PlacementFx, scale: f32) -> PlacementFx {
    let scale = scale.abs().max(1.0e-4);
    PlacementFx {
        opacity: fx.opacity,
        blend_mode: fx.blend_mode,
        blur: fx.blur.map(|blur| crate::v2::BlurFx {
            radius_x: blur.radius_x * scale,
            radius_y: blur.radius_y * scale,
            quality: blur.quality,
        }),
        glow: fx.glow.map(|glow| crate::v2::GlowFx {
            radius_x: glow.radius_x * scale,
            radius_y: glow.radius_y * scale,
            ..glow
        }),
        shadow: fx.shadow.map(|shadow| crate::v2::DropShadowFx {
            blur_radius: shadow.blur_radius * scale,
            offset_x: shadow.offset_x * scale,
            offset_y: shadow.offset_y * scale,
            ..shadow
        }),
        outline: fx.outline,
        audio_gain: fx.audio_gain,
        audio_muted: fx.audio_muted,
        q0rg_playback: fx.q0rg_playback,
        tint: fx.tint,
        three: fx.three,
    }
}

fn placement_fx_padding(fx: PlacementFx) -> u32 {
    let mut extent = fx
        .outline
        .filter(|outline| outline.width > 0.0 && outline.color.a > 0)
        .map_or(0.0, |outline| {
            outline.width * OUTLINE_SAMPLE_SCALE.with(|scale| scale.get())
        });
    if let Some(blur) = fx
        .blur
        .filter(|blur| blur.radius_x > 0.5 || blur.radius_y > 0.5)
    {
        extent = extent.max(blur.radius_x.max(blur.radius_y));
    }
    if let Some(glow) = fx
        .glow
        .filter(|glow| glow.strength > 1.0e-6 && glow.color.a > 0)
    {
        extent = extent.max(glow.radius_x.max(glow.radius_y));
    }
    if let Some(shadow) = fx
        .shadow
        .filter(|shadow| shadow.strength > 1.0e-6 && shadow.color.a > 0)
    {
        extent = extent.max(
            placement_blur_support(shadow.blur_radius, shadow.quality)
                + shadow.offset_x.abs().max(shadow.offset_y.abs()),
        );
    }
    if extent <= 0.0 {
        return 0;
    }
    extent.ceil().clamp(0.0, (u32::MAX - 2) as f32) as u32 + 2
}

thread_local! {
    static OUTLINE_SAMPLE_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

fn build_visual_fx_group(
    source: &[u8],
    width: u32,
    height: u32,
    fx: PlacementFx,
    outline: Option<crate::v2::Outline2d>,
) -> Vec<u8> {
    // Tint changes RGB only. Keep source coverage and holes exactly intact.
    let tinted_source;
    let source = if let Some(tint) = fx.tint.filter(|tint| tint.amount > 1.0e-6) {
        let amount = tint.amount.clamp(0.0, 1.0);
        let mut tinted = source.to_vec();
        for pixel in tinted.as_chunks_mut::<4>().0.iter_mut() {
            if pixel[3] == 0 {
                continue;
            }
            for (channel, color) in
                pixel[..3]
                    .iter_mut()
                    .zip([tint.color.r, tint.color.g, tint.color.b])
            {
                *channel = (f32::from(*channel) * (1.0 - amount) + f32::from(color) * amount)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
        tinted_source = tinted;
        tinted_source.as_slice()
    } else {
        source
    };

    let active_shadow = fx
        .shadow
        .filter(|shadow| shadow.strength > 1.0e-6 && shadow.color.a > 0);
    let active_glow = fx
        .glow
        .filter(|glow| glow.strength > 1.0e-6 && glow.color.a > 0);
    let active_outline = outline.filter(|outline| outline.width > 0.0 && outline.color.a > 0);
    let active_blur = fx
        .blur
        .filter(|blur| blur.radius_x > 0.5 || blur.radius_y > 0.5);

    // If only tint or blur is active (no shadow/glow/outline), skip alpha mask
    // and intermediate `group` completely.
    if active_shadow.is_none() && active_glow.is_none() && active_outline.is_none() {
        return if let Some(blur) = active_blur {
            gaussian_blur_rgba_xy(
                source,
                width,
                height,
                blur.radius_x,
                blur.radius_y,
                blur.quality,
            )
        } else {
            source.to_vec()
        };
    }

    let source_alpha = alpha_channel(source);
    let mut group = vec![0u8; source.len()];

    if let Some(shadow) = active_shadow {
        let shadow_mask = gaussian_blur_alpha_xy(
            &source_alpha,
            width,
            height,
            shadow.blur_radius,
            shadow.blur_radius,
            shadow.quality,
        );
        composite_mask_color(
            &mut group,
            &shadow_mask,
            width,
            height,
            shadow.color,
            shadow.strength,
            (
                shadow.offset_x.round() as i32,
                shadow.offset_y.round() as i32,
            ),
        );
    }

    if let Some(glow) = active_glow {
        let glow_mask = gaussian_blur_alpha_xy(
            &source_alpha,
            width,
            height,
            glow.radius_x,
            glow.radius_y,
            glow.quality,
        );
        composite_mask_color(
            &mut group,
            &glow_mask,
            width,
            height,
            glow.color,
            glow.strength,
            (0, 0),
        );
    }

    if let Some(outline) = active_outline {
        let radius =
            outline.width.clamp(0.0, 64.0) * OUTLINE_SAMPLE_SCALE.with(|scale| scale.get());
        let mask = outline_alpha(&source_alpha, width as usize, height as usize, radius);
        composite_mask_color(&mut group, &mask, width, height, outline.color, 1.0, (0, 0));
    }

    if let Some(blur) = active_blur {
        let body = gaussian_blur_rgba_xy(
            source,
            width,
            height,
            blur.radius_x,
            blur.radius_y,
            blur.quality,
        );
        composite_rgba_with_blend(&mut group, &body, BlendMode::Normal, 1.0);
    } else {
        composite_rgba_with_blend(&mut group, source, BlendMode::Normal, 1.0);
    }
    group
}

#[cfg(test)]
fn apply_visual_fx(
    destination: &mut [u8],
    source: &[u8],
    width: u32,
    height: u32,
    fx: PlacementFx,
    outline: Option<crate::v2::Outline2d>,
) {
    let group = build_visual_fx_group(source, width, height, fx, outline);
    composite_rgba_with_blend(destination, &group, fx.blend_mode, fx.opacity);
}

/// Two directional passes measure the distance to the layer's alpha silhouette.
/// Three units are one axis-aligned pixel, and four approximate the diagonal.
fn outline_alpha(alpha: &[u8], width: usize, height: usize, radius: f32) -> Vec<u8> {
    let limit = ((radius + 1.0) * 3.0).ceil() as u16;
    let mut distance: Vec<_> = alpha
        .iter()
        .map(|&a| if a != 0 { 0 } else { limit })
        .collect();
    for y in 0..height {
        for x in 0..width {
            let index = y * width + x;
            if x > 0 {
                distance[index] = distance[index].min(distance[index - 1] + 3);
            }
            if y > 0 {
                let row = index - width;
                distance[index] = distance[index].min(distance[row] + 3);
                if x > 0 {
                    distance[index] = distance[index].min(distance[row - 1] + 4);
                }
                if x + 1 < width {
                    distance[index] = distance[index].min(distance[row + 1] + 4);
                }
            }
        }
    }
    for y in (0..height).rev() {
        for x in (0..width).rev() {
            let index = y * width + x;
            if x + 1 < width {
                distance[index] = distance[index].min(distance[index + 1] + 3);
            }
            if y + 1 < height {
                let row = index + width;
                distance[index] = distance[index].min(distance[row] + 3);
                if x > 0 {
                    distance[index] = distance[index].min(distance[row - 1] + 4);
                }
                if x + 1 < width {
                    distance[index] = distance[index].min(distance[row + 1] + 4);
                }
            }
        }
    }
    distance
        .into_iter()
        .enumerate()
        .map(|(index, distance)| {
            let coverage = if distance == 0 {
                outline_under_edge(alpha, width, height, index, radius)
            } else {
                (radius + 1.0 - f32::from(distance) / 3.0).clamp(0.0, 1.0)
            };
            (coverage * 255.0).round() as u8
        })
        .collect()
}

fn outline_under_edge(alpha: &[u8], width: usize, height: usize, index: usize, radius: f32) -> f32 {
    let body = alpha[index];
    if body == 255 {
        return 0.0;
    }

    // Fill behind partial coverage only at the silhouette, as in the GPU pass.
    let (x, y) = (index % width, index / width);
    let mut adjacent_to_transparency = x == 0 || y == 0 || x + 1 == width || y + 1 == height;
    let mut max_alpha = body;
    let left = x.saturating_sub(1);
    let right = (x + 1).min(width - 1);
    for row in y.saturating_sub(1)..=(y + 1).min(height - 1) {
        let row_start = row * width;
        for &neighbor in &alpha[row_start + left..=row_start + right] {
            adjacent_to_transparency |= neighbor == 0;
            max_alpha = max_alpha.max(neighbor);
        }
    }
    if !adjacent_to_transparency {
        return 0.0;
    }
    f32::from(max_alpha - body).min(radius * 255.0) / f32::from(255 - body)
}

fn apply_placement_fx(
    destination: &mut [u8],
    source: &[u8],
    width: u32,
    height: u32,
    fx: PlacementFx,
    transform_scale: f32,
) {
    apply_placement_fx_into_rect(
        destination,
        width,
        0,
        0,
        source,
        width,
        height,
        fx,
        transform_scale,
    );
}

#[allow(clippy::too_many_arguments)]
fn apply_placement_fx_into_rect(
    destination: &mut [u8],
    destination_width: u32,
    dst_x: u32,
    dst_y: u32,
    source: &[u8],
    width: u32,
    height: u32,
    fx: PlacementFx,
    transform_scale: f32,
) {
    let fx = normalize_visual_fx(placement_fx_in_pixels(fx, transform_scale));
    composite_fx_tile_into_rect(
        destination,
        destination_width,
        dst_x,
        dst_y,
        source,
        width,
        height,
        fx,
        fx.outline,
    );
}

#[allow(clippy::too_many_arguments)]
fn composite_fx_tile_into_rect(
    destination: &mut [u8],
    destination_width: u32,
    dst_x: u32,
    dst_y: u32,
    source: &[u8],
    width: u32,
    height: u32,
    fx: PlacementFx,
    outline: Option<crate::v2::Outline2d>,
) {
    if fx.opacity <= 0.0 || width == 0 || height == 0 {
        return;
    }
    if outline.is_none()
        && fx.blur.is_none()
        && fx.glow.is_none()
        && fx.shadow.is_none()
        && fx.tint.is_none()
    {
        composite_rgba_rect_with_blend(
            destination,
            destination_width,
            dst_x,
            dst_y,
            source,
            width,
            height,
            fx.blend_mode,
            fx.opacity,
        );
        return;
    }
    let Some((body_min_x, body_min_y, body_max_x, body_max_y)) =
        rgba_alpha_bounds(source, width, height)
    else {
        return;
    };
    let outline_padding = outline
        .filter(|outline| outline.width > 0.0 && outline.color.a > 0)
        .map_or(0, |outline| {
            (outline.width * OUTLINE_SAMPLE_SCALE.with(|scale| scale.get())).ceil() as u32 + 2
        });
    let padding = placement_fx_padding(fx).max(outline_padding);
    let min_x = body_min_x.saturating_sub(padding);
    let min_y = body_min_y.saturating_sub(padding);
    let max_x = body_max_x.saturating_add(padding).min(width);
    let max_y = body_max_y.saturating_add(padding).min(height);
    let tile_width = max_x - min_x;
    let tile_height = max_y - min_y;
    if tile_width == 0 || tile_height == 0 {
        return;
    }
    let group = if min_x == 0 && min_y == 0 && tile_width == width && tile_height == height {
        build_visual_fx_group(source, width, height, fx, outline)
    } else {
        let source_tile = copy_rgba_rect(source, width, min_x, min_y, max_x, max_y);
        build_visual_fx_group(&source_tile, tile_width, tile_height, fx, outline)
    };
    composite_rgba_rect_with_blend(
        destination,
        destination_width,
        dst_x + min_x,
        dst_y + min_y,
        &group,
        tile_width,
        tile_height,
        fx.blend_mode,
        fx.opacity,
    );
}

/// Return every placement from the latest complete layer keyframe at or
/// before `frame`, with tween transforms baked for the requested playhead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActivePlacementState {
    pub index: usize,
    /// Origin of this continuous symbol/video track, independent of F6 keys.
    pub playback_start_frame: u16,
    pub transform: Transform2D,
    pub fx: PlacementFx,
}

/// What `active_placement_states_at` works out from a whole layer before it
/// can answer for one frame. Something that asks every frame, like a player,
/// keeps one per layer and builds a new one when the layer changes.
#[derive(Debug, Clone)]
pub struct LayerTimeline {
    starts: Vec<u16>,
    /// Sorted unique union of `explicit_keyframes` and placement frames, for O(log K) held-key lookup.
    keyframes: Vec<u16>,
    /// `(frame, placement_index)` sorted by `(frame, placement_index)`, for O(log P) placement lookup.
    placements_by_frame: Vec<(u16, usize)>,
    destinations: HashMap<(u16, u8, u16), Vec<usize>>,
}

impl LayerTimeline {
    pub fn new(layer: &crate::v2::Layer) -> Self {
        let mut keyframes =
            Vec::with_capacity(layer.explicit_keyframes.len() + layer.placements.len());
        keyframes.extend_from_slice(&layer.explicit_keyframes);
        let mut placements_by_frame = Vec::with_capacity(layer.placements.len());
        let mut has_any_tween = false;
        for (index, placement) in layer.placements.iter().enumerate() {
            keyframes.push(placement.frame);
            placements_by_frame.push((placement.frame, index));
            if placement.tween.to_frame().is_some() {
                has_any_tween = true;
            }
        }
        keyframes.sort_unstable();
        keyframes.dedup();
        placements_by_frame.sort_unstable();
        Self {
            starts: crate::v2::placement_playback_start_frames(layer),
            keyframes,
            placements_by_frame,
            destinations: if has_any_tween {
                tween_destinations(layer)
            } else {
                HashMap::new()
            },
        }
    }
}

fn target_key(target: Target) -> (u8, u16) {
    match target {
        Target::Asset(id) => (0, id),
        Target::Q0rg(id) => (1, id),
    }
}

/// Every placement by keyframe and target, in placement order: where tweens
/// go to.
fn tween_destinations(layer: &crate::v2::Layer) -> HashMap<(u16, u8, u16), Vec<usize>> {
    let mut destinations: HashMap<(u16, u8, u16), Vec<usize>> = HashMap::new();
    for (index, placement) in layer.placements.iter().enumerate() {
        let (kind, id) = target_key(placement.target);
        destinations
            .entry((placement.frame, kind, id))
            .or_default()
            .push(index);
    }
    destinations
}

pub fn active_placement_states_at(
    layer: &crate::v2::Layer,
    frame: u16,
) -> Vec<ActivePlacementState> {
    active_placement_states_in(layer, frame, None, true)
}

/// `active_placement_states_at` for callers that want only where things
/// are and how they look: each state's `playback_start_frame` is left as
/// its own key's frame. Working out where symbol playback starts walks
/// every key of the layer, which on a long timeline is most of the cost.
pub fn active_placement_motion_at(
    layer: &crate::v2::Layer,
    frame: u16,
) -> Vec<ActivePlacementState> {
    active_placement_states_in(layer, frame, None, false)
}

/// `active_placement_states_at`, reusing what `timeline` already knows about
/// `layer`.
pub fn active_placement_states_with(
    layer: &crate::v2::Layer,
    frame: u16,
    timeline: &LayerTimeline,
) -> Vec<ActivePlacementState> {
    active_placement_states_in(layer, frame, Some(timeline), true)
}

fn active_placement_states_in(
    layer: &crate::v2::Layer,
    frame: u16,
    timeline: Option<&LayerTimeline>,
    with_playback_starts: bool,
) -> Vec<ActivePlacementState> {
    if layer
        .timeline_frame_count
        .is_some_and(|frame_count| frame >= frame_count)
    {
        return Vec::new();
    }
    let keyframe = if let Some(timeline) = timeline {
        let pos = timeline
            .keyframes
            .partition_point(|&candidate| candidate <= frame);
        if pos == 0 {
            return Vec::new();
        }
        timeline.keyframes[pos - 1]
    } else {
        // Hot path: rendering, hover and selection all ask this question repeatedly.
        // Finding the held keyframe does not require allocating/sorting the complete
        // union returned by Layer::keyframe_frames(). A single max scan is exactly
        // equivalent for the requested frame.
        let Some(keyframe) = layer
            .explicit_keyframes
            .iter()
            .copied()
            .chain(layer.placements.iter().map(|placement| placement.frame))
            .filter(|candidate| *candidate <= frame)
            .max()
        else {
            return Vec::new();
        };
        keyframe
    };

    let source_indices: Vec<usize> = if let Some(timeline) = timeline {
        let start = timeline
            .placements_by_frame
            .partition_point(|&(candidate, _)| candidate < keyframe);
        timeline.placements_by_frame[start..]
            .iter()
            .take_while(|&&(candidate, _)| candidate == keyframe)
            .map(|&(_, index)| index)
            .collect()
    } else {
        layer
            .placements
            .iter()
            .enumerate()
            .filter_map(|(index, placement)| (placement.frame == keyframe).then_some(index))
            .collect()
    };
    if source_indices.is_empty() {
        return Vec::new();
    }
    // A first-key hold has no earlier segment to look up, even if the layer
    // contains thousands of future keys. The editor indexes other keys once.
    let built_starts;
    let playback_starts: Option<&[u16]> = if keyframe == 0 || !with_playback_starts {
        None
    } else if let Some(timeline) = timeline {
        Some(&timeline.starts)
    } else {
        built_starts = crate::v2::placement_playback_start_frames(layer);
        Some(&built_starts)
    };

    // Most held frames have no tween at all: avoid building any destination
    // index in that overwhelmingly common case.
    let has_forward_tween = source_indices.iter().any(|index| {
        layer.placements[*index]
            .tween
            .to_frame()
            .is_some_and(|to_frame| to_frame > keyframe)
    });
    if !has_forward_tween {
        return source_indices
            .into_iter()
            .map(|index| {
                let placement = &layer.placements[index];
                ActivePlacementState {
                    index,
                    playback_start_frame: playback_starts
                        .map_or(placement.frame, |starts| starts[index]),
                    transform: placement.transform,
                    fx: placement.fx,
                }
            })
            .collect();
    }

    // Old code re-scanned the full placement vector for every tween source and
    // re-counted prior same-target occurrences, which is quadratic on dense
    // tween keyframes. Index destinations once while preserving placement order.
    let built_destinations;
    let destinations = match timeline {
        Some(timeline) => &timeline.destinations,
        None => {
            built_destinations = tween_destinations(layer);
            &built_destinations
        }
    };
    let mut occurrences: std::collections::HashMap<(u8, u16), usize> =
        std::collections::HashMap::new();

    source_indices
        .into_iter()
        .map(|index| {
            let placement = &layer.placements[index];
            let key = target_key(placement.target);
            let occurrence = occurrences.entry(key).or_insert(0);
            let source_occurrence = *occurrence;
            *occurrence += 1;
            let (transform, fx) = match placement.tween.to_frame() {
                // A shape tween morphs geometry (see `crate::shape_tween`);
                // the placement itself is held.
                Some(_) if placement.tween.is_shape() => (placement.transform, placement.fx),
                Some(to_frame) if to_frame > keyframe && frame >= keyframe => {
                    let target = destinations
                        .get(&(to_frame, key.0, key.1))
                        .and_then(|indices| indices.get(source_occurrence))
                        .and_then(|target_index| layer.placements.get(*target_index));
                    let denominator = f32::from(to_frame - keyframe);
                    let raw_t = (f32::from(frame - keyframe) / denominator).clamp(0.0, 1.0);
                    let t = placement.tween.easing().sample(raw_t);
                    let target_fx = target.map(|candidate| candidate.fx).unwrap_or(placement.fx);
                    (
                        crate::motion_tween::interpolate(placement, target.unwrap_or(placement), t),
                        placement.fx.lerp_to(target_fx, t),
                    )
                }
                Some(_) | None => (placement.transform, placement.fx),
            };
            ActivePlacementState {
                index,
                playback_start_frame: playback_starts
                    .map_or(placement.frame, |starts| starts[index]),
                transform,
                fx,
            }
        })
        .collect()
}

pub fn active_placements_at(layer: &crate::v2::Layer, frame: u16) -> Vec<(usize, Transform2D)> {
    active_placement_motion_at(layer, frame)
        .into_iter()
        .map(|active| (active.index, active.transform))
        .collect()
}

pub fn q0rg_has_layer_fx(project: &ProjectV2, q0rg_id: u16) -> bool {
    q0rg_has_matching_layer_fx(project, q0rg_id, |metadata| !metadata.fx.is_identity())
}

/// Effects that the interactive renderers still need the software path for.
pub fn q0rg_needs_software_layer_fx(project: &ProjectV2, q0rg_id: u16) -> bool {
    q0rg_has_matching_layer_fx(project, q0rg_id, |metadata| {
        metadata.kind == crate::v2::LayerKind::Mask && metadata.fx.has_effects_beyond_opacity()
    })
}

fn q0rg_has_matching_layer_fx(
    project: &ProjectV2,
    q0rg_id: u16,
    matches: impl Fn(crate::v2::LayerMetadata) -> bool,
) -> bool {
    if !project.layer_metadata.values().copied().any(&matches) {
        return false;
    }
    let mut visited = HashSet::new();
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
                if matches(project.layer_metadata(id, layer.layer_id)) {
                    return true;
                }
                pending.extend(layer.placements.iter().filter_map(
                    |placement| match placement.target {
                        Target::Q0rg(child) => Some(child),
                        Target::Asset(_) => None,
                    },
                ));
            }
        }
    }
    false
}

pub fn q0rg_frame_has_placement_fx(project: &ProjectV2, q0rg_id: u16, frame: u16) -> bool {
    fn recurse(project: &ProjectV2, q0rg_id: u16, frame: u16, depth: u8) -> bool {
        if depth > MAX_Q0RG_NESTING_DEPTH {
            return false;
        }
        let Some(q0rg) = project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id) else {
            return false;
        };
        let local_frame = if q0rg.frame_count > 0 {
            frame % q0rg.frame_count
        } else {
            0
        };
        for layer in &q0rg.layers {
            if !project.layer_is_visible(q0rg_id, layer.layer_id) {
                continue;
            }
            for active in active_placement_states_at(layer, local_frame) {
                if !active.fx.is_identity() {
                    return true;
                }
                let Some(placement) = layer.placements.get(active.index) else {
                    continue;
                };
                if let Target::Q0rg(child_id) = placement.target {
                    if child_id != q0rg_id && recurse(project, child_id, local_frame, depth + 1) {
                        return true;
                    }
                }
            }
        }
        false
    }
    recurse(project, q0rg_id, frame, 0)
}

const FLATTEN_SAMPLES: usize = 16;

struct AssetRasterContext<'a> {
    transform: Affine,
    buffer: &'a mut [u8],
    width: u32,
    height: u32,
    elapsed_host_frames: u16,
    host_fps: u16,
    cache: Option<&'a FrameRasterCache>,
}

fn rasterize_asset(
    asset: &Asset,
    appearance: Option<&VectorAppearance>,
    context: &mut AssetRasterContext<'_>,
) {
    match asset {
        Asset::Bitmap(b) => rasterize_bitmap(
            b,
            context.transform,
            context.buffer,
            context.width,
            context.height,
        ),
        Asset::Vector(v) => rasterize_vector(
            v,
            appearance,
            context.transform,
            context.buffer,
            context.width,
            context.height,
            context.cache,
        ),
        Asset::Q0v(v) => {
            let Some(bitmap) = video::frame(v, context.elapsed_host_frames, context.host_fps)
            else {
                return;
            };
            rasterize_bitmap(
                &bitmap,
                context.transform,
                context.buffer,
                context.width,
                context.height,
            );
        }
        Asset::Raster(raster) => raster.draw_straight(
            context.transform,
            context.buffer,
            context.width,
            context.height,
        ),
        // Models are drawn by the 3D renderer.
        Asset::Rig(_) | Asset::Model(_) => {}
    }
}

#[derive(Debug, Clone)]
pub struct RasterizedVectorAppearance {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub local_min: Vec2,
    pub pixels_per_unit: f32,
}

/// Rasterize one vector material in asset-local space. The material is resolved
/// first and the erase mask is multiplied afterwards, so erasing never changes
/// source geometry and a regenerated blur cannot grow back into an erased area.
pub fn rasterize_vector_appearance_local(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
    pixels_per_unit: f32,
) -> Option<RasterizedVectorAppearance> {
    rasterize_vector_appearance_local_impl(vector, appearance, pixels_per_unit, true)
}

/// Rasterize only the soft material outside the vector body. q0editor draws
/// this layer underneath a real tessellated vector fill, so zooming never
/// turns the actual artwork into a bitmap.
pub fn rasterize_vector_halo_local(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
    pixels_per_unit: f32,
) -> Option<RasterizedVectorAppearance> {
    rasterize_vector_appearance_local_impl(vector, appearance, pixels_per_unit, false)
}

fn rasterize_vector_appearance_local_impl(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
    pixels_per_unit: f32,
    include_base: bool,
) -> Option<RasterizedVectorAppearance> {
    let fill = vector.fill?;
    let pixels_per_unit = pixels_per_unit.clamp(0.5, 32.0);
    let material_paths: &[crate::v2::Path] = if appearance.material_source.is_empty() {
        &vector.paths
    } else {
        &appearance.material_source
    };
    let path_bounds = |paths: &[crate::v2::Path]| -> Option<(f32, f32, f32, f32)> {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for path in paths.iter().filter(|path| path.closed) {
            for point in flatten_path(path, FLATTEN_SAMPLES) {
                min_x = min_x.min(point.x);
                min_y = min_y.min(point.y);
                max_x = max_x.max(point.x);
                max_y = max_y.max(point.y);
            }
        }
        (min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite())
            .then_some((min_x, min_y, max_x, max_y))
    };
    let source_bounds = path_bounds(material_paths)?;
    let material_margin = match appearance.material {
        VectorMaterial::Solid => 0.0,
        VectorMaterial::SoftHalo { radius, .. } => radius.max(0.0),
    };
    // Keep a transparent texel guard outside the finite filter support. Linear
    // sampling must never touch the texture edge while the halo still has alpha,
    // otherwise the vector/halo seam exposes square holes at high zoom.
    let filter_guard = 4.0 / pixels_per_unit;
    let (work_bounds, work_margin) = if appearance.clip_mask.is_empty() {
        (source_bounds, material_margin + filter_guard)
    } else {
        // A post-material fragment only needs source samples within one finite
        // filter radius of its clip. Rasterising the complete frozen source for
        // every tiny split fragment was the dominant selection/drag stall.
        (
            path_bounds(&appearance.clip_mask)?,
            material_margin + filter_guard,
        )
    };
    let local_min = Vec2::new(work_bounds.0 - work_margin, work_bounds.1 - work_margin);
    let local_max = Vec2::new(work_bounds.2 + work_margin, work_bounds.3 + work_margin);
    let width = (((local_max.x - local_min.x) * pixels_per_unit).ceil() as u32).max(1);
    let height = (((local_max.y - local_min.y) * pixels_per_unit).ceil() as u32).max(1);
    const MAX_SIDE: u32 = 8192;
    if width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }

    let local_to_pixel = Affine {
        a11: pixels_per_unit,
        a12: 0.0,
        a21: 0.0,
        a22: pixels_per_unit,
        tx: -local_min.x * pixels_per_unit,
        ty: -local_min.y * pixels_per_unit,
    };
    let to_contours = |paths: &[crate::v2::Path]| -> Vec<Vec<Vec2>> {
        paths
            .iter()
            .filter(|path| path.closed)
            .map(|path| {
                flatten_path(path, FLATTEN_SAMPLES)
                    .into_iter()
                    .map(|point| local_to_pixel.apply(point))
                    .collect()
            })
            .collect()
    };
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let raster_alpha = |contours: &[Vec<Vec2>]| -> Vec<u8> {
        let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
        scanline_fill_multi(
            contours,
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            &mut rgba,
            width,
            height,
        );
        rgba.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect()
    };
    let material_source_alpha = raster_alpha(&to_contours(material_paths));

    let material_alpha = match appearance.material {
        VectorMaterial::Solid => {
            if include_base {
                raster_alpha(&to_contours(&vector.paths))
            } else {
                vec![0; pixel_count]
            }
        }
        VectorMaterial::SoftHalo { radius, opacity } => {
            let blurred = gaussian_blur_alpha(
                &material_source_alpha,
                width,
                height,
                radius * pixels_per_unit,
            );
            if include_base {
                let body_alpha = raster_alpha(&to_contours(&vector.paths));
                body_alpha
                    .into_iter()
                    .zip(blurred)
                    .map(|(body, blur)| {
                        let base = f32::from(body);
                        let halo = f32::from(blur) * opacity;
                        base.max(halo).clamp(0.0, 255.0).round() as u8
                    })
                    .collect::<Vec<_>>()
            } else {
                // Keep the halo continuous underneath the real vector. Cutting
                // a bitmap-shaped hole here can never line up exactly with
                // egui/lyon vector AA and exposes square background gaps.
                blurred
                    .into_iter()
                    .map(|blur| (f32::from(blur) * opacity).clamp(0.0, 255.0).round() as u8)
                    .collect::<Vec<_>>()
            }
        }
    };

    let erase_alpha = if appearance.erase_mask.is_empty() {
        vec![0u8; pixel_count]
    } else {
        raster_alpha(&to_contours(&appearance.erase_mask))
    };
    let clip_alpha = if appearance.clip_mask.is_empty() {
        vec![255u8; pixel_count]
    } else {
        raster_alpha(&to_contours(&appearance.clip_mask))
    };

    let effective_gradient = appearance
        .fill_gradient
        .as_ref()
        .cloned()
        .map(|mut gradient| {
            gradient.transform = Affine::compose(appearance.field_transform, gradient.transform);
            gradient
        });
    let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
    for (index, out) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index % width as usize) as f32;
        let y = (index / width as usize) as f32;
        let local = Vec2::new(
            local_min.x + (x + 0.5) / pixels_per_unit,
            local_min.y + (y + 0.5) / pixels_per_unit,
        );
        let paint = effective_gradient
            .as_ref()
            .map(|gradient| gradient.sample(local))
            .unwrap_or(fill);
        let visible =
            (u32::from(255 - erase_alpha[index]) * u32::from(clip_alpha[index]) + 127) / 255;
        let alpha =
            (u32::from(material_alpha[index]) * visible * u32::from(paint.a) + 32_512) / 65_025;
        out.copy_from_slice(&[paint.r, paint.g, paint.b, alpha.min(255) as u8]);
    }
    Some(RasterizedVectorAppearance {
        rgba,
        width,
        height,
        local_min,
        pixels_per_unit,
    })
}

pub fn rasterize_vector_body_local(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
    pixels_per_unit: f32,
) -> Option<RasterizedVectorAppearance> {
    let fill = vector.fill?;
    let pixels_per_unit = pixels_per_unit.clamp(0.5, 32.0);
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for path in vector.paths.iter().filter(|path| path.closed) {
        for point in flatten_path(path, FLATTEN_SAMPLES) {
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let guard = 2.0 / pixels_per_unit;
    let local_min = Vec2::new(min_x - guard, min_y - guard);
    let local_max = Vec2::new(max_x + guard, max_y + guard);
    let width = (((local_max.x - local_min.x) * pixels_per_unit).ceil() as u32).max(1);
    let height = (((local_max.y - local_min.y) * pixels_per_unit).ceil() as u32).max(1);
    const MAX_SIDE: u32 = 8192;
    if width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let local_to_pixel = Affine {
        a11: pixels_per_unit,
        a12: 0.0,
        a21: 0.0,
        a22: pixels_per_unit,
        tx: -local_min.x * pixels_per_unit,
        ty: -local_min.y * pixels_per_unit,
    };
    let contours = |paths: &[crate::v2::Path], transform: Affine| -> Vec<Vec<Vec2>> {
        let composed = Affine::compose(local_to_pixel, transform);
        paths
            .iter()
            .filter(|path| path.closed)
            .map(|path| {
                flatten_path(path, FLATTEN_SAMPLES)
                    .into_iter()
                    .map(|point| composed.apply(point))
                    .collect()
            })
            .collect()
    };
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let raster_alpha = |polygons: &[Vec<Vec2>]| -> Vec<u8> {
        let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
        scanline_fill_multi(
            polygons,
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            &mut rgba,
            width,
            height,
        );
        rgba.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect()
    };
    let body_alpha = raster_alpha(&contours(&vector.paths, Affine::IDENTITY));
    let clip_alpha = if appearance.clip_mask.is_empty() {
        vec![255u8; pixel_count]
    } else {
        raster_alpha(&contours(&appearance.clip_mask, appearance.field_transform))
    };
    let erase_alpha = if appearance.erase_mask.is_empty() {
        vec![0u8; pixel_count]
    } else {
        raster_alpha(&contours(
            &appearance.erase_mask,
            appearance.field_transform,
        ))
    };
    let effective_gradient = appearance
        .fill_gradient
        .as_ref()
        .cloned()
        .map(|mut gradient| {
            gradient.transform = Affine::compose(appearance.field_transform, gradient.transform);
            gradient
        });
    let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
    for (index, out) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index % width as usize) as f32;
        let y = (index / width as usize) as f32;
        let local = Vec2::new(
            local_min.x + (x + 0.5) / pixels_per_unit,
            local_min.y + (y + 0.5) / pixels_per_unit,
        );
        let paint = effective_gradient
            .as_ref()
            .map(|gradient| gradient.sample(local))
            .unwrap_or(fill);
        let visible =
            (u32::from(clip_alpha[index]) * u32::from(255 - erase_alpha[index]) + 127) / 255;
        let alpha = (u32::from(body_alpha[index]) * visible * u32::from(paint.a) + 32_512) / 65_025;
        out.copy_from_slice(&[paint.r, paint.g, paint.b, alpha.min(255) as u8]);
    }
    Some(RasterizedVectorAppearance {
        rgba,
        width,
        height,
        local_min,
        pixels_per_unit,
    })
}

/// Conservative finite support of the same box filters used by placement FX.
pub fn placement_blur_support(radius: f32, quality: u8) -> f32 {
    if radius <= 0.5 {
        return radius.max(0.0);
    }
    let support: usize =
        gaussian_box_radii((radius / 3.5).max(0.45), usize::from(quality.clamp(1, 15)))
            .iter()
            .sum();
    radius.max(support as f32)
}

fn gaussian_blur_alpha(source: &[u8], width: u32, height: u32, support_radius: f32) -> Vec<u8> {
    gaussian_blur_alpha_xy(source, width, height, support_radius, support_radius, 3)
}

fn gaussian_blur_alpha_xy(
    source: &[u8],
    width: u32,
    height: u32,
    support_radius_x: f32,
    support_radius_y: f32,
    quality: u8,
) -> Vec<u8> {
    if source.is_empty() || (support_radius_x <= 0.5 && support_radius_y <= 0.5) {
        return source.to_vec();
    }
    // For large smooth blurs (e.g. glow radius 54..256 at 2x-4x export scale),
    // the Gaussian kernel has virtually zero energy above the downsampled
    // Nyquist frequency. Running the 3-pass box blur at 1/2 or 1/4 resolution
    // and bilinearly upsampling is visually indistinguishable (< 1/255 diff)
    // and 10x-16x faster.
    let min_radius = support_radius_x.min(support_radius_y);
    let downsample = if min_radius >= 48.0 && width >= 128 && height >= 128 {
        4_u32
    } else if min_radius >= 16.0 && width >= 64 && height >= 64 {
        2_u32
    } else {
        1_u32
    };
    if downsample > 1 {
        let sw = width.div_ceil(downsample);
        let sh = height.div_ceil(downsample);
        let down = downsample_alpha_box(source, width, height, sw, sh, downsample);
        let blurred_down = gaussian_blur_alpha_xy_direct(
            &down,
            sw,
            sh,
            support_radius_x / downsample as f32,
            support_radius_y / downsample as f32,
            quality,
        );
        return upsample_alpha_bilinear(&blurred_down, sw, sh, width, height, downsample);
    }
    gaussian_blur_alpha_xy_direct(
        source,
        width,
        height,
        support_radius_x,
        support_radius_y,
        quality,
    )
}

fn downsample_alpha_box(source: &[u8], w: u32, h: u32, sw: u32, sh: u32, factor: u32) -> Vec<u8> {
    let w_usize = w as usize;
    let h_usize = h as usize;
    let sw_usize = sw as usize;
    let sh_usize = sh as usize;
    let f = factor as usize;
    let mut out = vec![0u8; sw_usize * sh_usize];
    for dy in 0..sh_usize {
        let y0 = dy * f;
        let y1 = (y0 + f).min(h_usize);
        let rows = (y1 - y0) as u32;
        for dx in 0..sw_usize {
            let x0 = dx * f;
            let x1 = (x0 + f).min(w_usize);
            let cols = (x1 - x0) as u32;
            let mut sum = 0u32;
            for y in y0..y1 {
                let row = y * w_usize;
                for x in x0..x1 {
                    sum += u32::from(source[row + x]);
                }
            }
            let count = rows * cols;
            out[dy * sw_usize + dx] = ((sum + count / 2) / count) as u8;
        }
    }
    out
}

fn upsample_alpha_bilinear(
    source: &[u8],
    sw: u32,
    sh: u32,
    w: u32,
    h: u32,
    factor: u32,
) -> Vec<u8> {
    let w_usize = w as usize;
    let h_usize = h as usize;
    let sw_usize = sw as usize;
    let sh_usize = sh as usize;
    let inv_f = 1.0 / factor as f32;
    let max_sx = (sw_usize - 1) as f32;
    let max_sy = (sh_usize - 1) as f32;

    // Precompute horizontal interpolation indices & weights once.
    let mut x_lut: Vec<(usize, usize, f32)> = Vec::with_capacity(w_usize);
    for x in 0..w_usize {
        let sx = ((x as f32 + 0.5) * inv_f - 0.5).clamp(0.0, max_sx);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(sw_usize - 1);
        x_lut.push((x0, x1, sx - x0 as f32));
    }

    let mut out = vec![0u8; w_usize * h_usize];
    for y in 0..h_usize {
        let sy = ((y as f32 + 0.5) * inv_f - 0.5).clamp(0.0, max_sy);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh_usize - 1);
        let fy = sy - y0 as f32;
        let inv_fy = 1.0 - fy;
        let row0 = &source[y0 * sw_usize..(y0 + 1) * sw_usize];
        let row1 = &source[y1 * sw_usize..(y1 + 1) * sw_usize];
        let dst = &mut out[y * w_usize..(y + 1) * w_usize];
        for (x, &(x0, x1, fx)) in x_lut.iter().enumerate() {
            let top = f32::from(row0[x0]) + (f32::from(row0[x1]) - f32::from(row0[x0])) * fx;
            let bot = f32::from(row1[x0]) + (f32::from(row1[x1]) - f32::from(row1[x0])) * fx;
            dst[x] = (top * inv_fy + bot * fy + 0.5) as u8;
        }
    }
    out
}

fn gaussian_blur_alpha_xy_direct(
    source: &[u8],
    width: u32,
    height: u32,
    support_radius_x: f32,
    support_radius_y: f32,
    quality: u8,
) -> Vec<u8> {
    let passes = usize::from(quality.clamp(1, 15));
    let radii_x = if support_radius_x <= 0.5 {
        vec![0; passes]
    } else {
        gaussian_box_radii((support_radius_x / 3.5).max(0.45), passes)
    };
    let radii_y = if support_radius_y <= 0.5 {
        vec![0; passes]
    } else {
        gaussian_box_radii((support_radius_y / 3.5).max(0.45), passes)
    };
    let mut current: Vec<f32> = source.iter().map(|value| f32::from(*value)).collect();
    let mut scratch = vec![0.0f32; current.len()];
    for (radius_x, radius_y) in radii_x.into_iter().zip(radii_y) {
        box_blur_horizontal_zero(&current, &mut scratch, width, height, radius_x);
        box_blur_vertical_zero(&scratch, &mut current, width, height, radius_y);
    }
    current
        .into_iter()
        .map(|value| value.clamp(0.0, 255.0).round() as u8)
        .collect()
}

/// Three box filters approximate a Gaussian very closely while keeping blur
/// cost O(pixel_count), independent of the visual radius. The old convolution
/// was O(pixel_count * radius), which is why crossing a zoom bucket could stall
/// q0editor for half a second on a large glowing raw fill.
fn gaussian_box_radii(sigma: f32, passes: usize) -> Vec<usize> {
    let passes_f = passes as f32;
    let ideal = ((12.0 * sigma * sigma / passes_f) + 1.0).sqrt();
    let mut lower = ideal.floor() as i32;
    if lower % 2 == 0 {
        lower -= 1;
    }
    lower = lower.max(1);
    let upper = lower + 2;
    let numerator = 12.0 * sigma * sigma
        - passes_f * (lower * lower) as f32
        - 4.0 * passes_f * lower as f32
        - 3.0 * passes_f;
    let denominator = (-4 * lower - 4) as f32;
    let lower_count = (numerator / denominator).round().clamp(0.0, passes_f) as usize;
    (0..passes)
        .map(|index| {
            let width = if index < lower_count { lower } else { upper };
            ((width - 1) / 2).max(0) as usize
        })
        .collect()
}

fn box_blur_horizontal_zero(
    source: &[f32],
    output: &mut [f32],
    width: u32,
    height: u32,
    radius: usize,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    if radius == 0 {
        output.copy_from_slice(source);
        return;
    }
    let inv_denom = 1.0 / (radius * 2 + 1) as f32;
    let mut prefix = vec![0.0f32; w + 1];
    for y in 0..h {
        let row = y * w;
        let src_row = &source[row..row + w];
        let dst_row = &mut output[row..row + w];
        let mut acc = 0.0f32;
        prefix[0] = 0.0;
        for (x, &value) in src_row.iter().enumerate() {
            acc += value;
            prefix[x + 1] = acc;
        }
        for (x, slot) in dst_row.iter_mut().enumerate() {
            let left = x.saturating_sub(radius);
            let right = (x + radius + 1).min(w);
            *slot = (prefix[right] - prefix[left]) * inv_denom;
        }
    }
}

/// Row-major sliding-window vertical box blur (zero boundary outside `[0, h)`).
/// Sequential stride-1 access across `x` avoids column-major cache thrashing on
/// multi-megapixel surfaces (~20x faster than column-major prefix sums).
fn box_blur_vertical_zero(
    source: &[f32],
    output: &mut [f32],
    width: u32,
    height: u32,
    radius: usize,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    if radius == 0 {
        output.copy_from_slice(source);
        return;
    }
    let inv_denom = 1.0 / (radius * 2 + 1) as f32;
    let mut running = vec![0.0f32; w];
    let init_end = (radius + 1).min(h);
    for y in 0..init_end {
        let src_row = &source[y * w..(y + 1) * w];
        for (acc, &v) in running.iter_mut().zip(src_row.iter()) {
            *acc += v;
        }
    }
    for y in 0..h {
        let dst_row = &mut output[y * w..(y + 1) * w];
        for (dst, &acc) in dst_row.iter_mut().zip(running.iter()) {
            *dst = acc * inv_denom;
        }
        let add_y = y + radius + 1;
        if add_y < h {
            let add_row = &source[add_y * w..(add_y + 1) * w];
            for (acc, &v) in running.iter_mut().zip(add_row.iter()) {
                *acc += v;
            }
        }
        if y >= radius {
            let sub_y = y - radius;
            let sub_row = &source[sub_y * w..(sub_y + 1) * w];
            for (acc, &v) in running.iter_mut().zip(sub_row.iter()) {
                *acc -= v;
            }
        }
    }
}

fn rasterize_vector(
    v: &VectorAsset,
    appearance: Option<&VectorAppearance>,
    t: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    cache: Option<&FrameRasterCache>,
) {
    if let Some(appearance) = appearance {
        // Fast, exact vector-resolution path for plain Solid fills (including
        // linear/radial gradients) without masks or soft halos: avoids clamping
        // to a low-resolution intermediate tile (`body_ppu <= 4.0`) that turned
        // upscaled vector symbols (e.g. 6x-8x scaled gradient letters) into
        // blocky jagged bitmaps during export.
        let needs_tile = !matches!(appearance.material, VectorMaterial::Solid)
            || !appearance.erase_mask.is_empty()
            || !appearance.clip_mask.is_empty();
        if !needs_tile {
            if v.fill.is_some() {
                let contours: Vec<Vec<Vec2>> = v
                    .paths
                    .iter()
                    .filter(|path| path.closed)
                    .map(|path| {
                        flatten_path(path, FLATTEN_SAMPLES)
                            .iter()
                            .map(|point| t.apply(*point))
                            .collect()
                    })
                    .collect();
                if let Some(gradient) = &appearance.fill_gradient {
                    let effective_transform =
                        Affine::compose(appearance.field_transform, gradient.transform);
                    scanline_fill_multi_gradient(
                        &contours,
                        gradient,
                        effective_transform,
                        t,
                        buffer,
                        w,
                        h,
                    );
                } else if let Some(fill) = v.fill {
                    scanline_fill_multi(&contours, fill, buffer, w, h);
                }
            }
            if let Some(stroke) = &v.stroke {
                for path in &v.paths {
                    fill_stroke(path, stroke, t, buffer, w, h);
                }
            }
            return;
        }
        let appearance_tile = |ppu: f32, halo: bool| {
            let build = || {
                if halo {
                    rasterize_vector_halo_local(v, appearance, ppu)
                } else {
                    rasterize_vector_body_local(v, appearance, ppu)
                }
            };
            match cache {
                Some(cache) => cache.appearance(
                    AppearanceTileKey {
                        asset_id: v.asset_id,
                        scale_bits: ppu.to_bits(),
                        halo,
                    },
                    build,
                ),
                None => build().map(Arc::new),
            }
        };
        if matches!(appearance.material, VectorMaterial::SoftHalo { .. }) {
            let field_transform = Affine::compose(t, appearance.field_transform);
            let pixels_per_unit = field_transform.uniform_scale().clamp(1.0, 4.0);
            if let Some(tile) = appearance_tile(pixels_per_unit, true) {
                composite_appearance_tile(&tile, field_transform, buffer, w, h);
            }
        }
        let body_ppu = t.uniform_scale().clamp(1.0, 32.0);
        if let Some(body) = appearance_tile(body_ppu, false) {
            composite_appearance_tile(&body, t, buffer, w, h);
        }
        if let Some(stroke) = &v.stroke {
            for path in &v.paths {
                fill_stroke(path, stroke, t, buffer, w, h);
            }
        }
        return;
    }
    if let Some(fill) = v.fill {
        let contours: Vec<Vec<Vec2>> = v
            .paths
            .iter()
            .filter(|path| path.closed)
            .map(|path| {
                flatten_path(path, FLATTEN_SAMPLES)
                    .iter()
                    .map(|point| t.apply(*point))
                    .collect()
            })
            .collect();
        scanline_fill_multi(&contours, fill, buffer, w, h);
    }
    if let Some(stroke) = &v.stroke {
        for path in &v.paths {
            fill_stroke(path, stroke, t, buffer, w, h);
        }
    }
}

/// Strokes `path` placed by `t`, with its ends and corners.
fn fill_stroke(
    path: &crate::v2::Path,
    stroke: &crate::v2::Stroke,
    t: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    let local = flatten_path(path, FLATTEN_SAMPLES);
    if local.len() < 2 {
        return;
    }
    let world: Vec<Vec2> = local.iter().map(|point| t.apply(*point)).collect();
    let half = stroke.width * 0.5 * t.uniform_scale();
    let polygons = crate::geom::stroke_polygons(&world, path.closed, half, stroke.cap, stroke.join);
    if !polygons.is_empty() {
        scanline_fill_multi(&polygons, stroke.color, buffer, w, h);
    }
}

fn composite_appearance_tile(
    tile: &RasterizedVectorAppearance,
    t: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    let local_max = Vec2::new(
        tile.local_min.x + tile.width as f32 / tile.pixels_per_unit,
        tile.local_min.y + tile.height as f32 / tile.pixels_per_unit,
    );
    let corners = [
        tile.local_min,
        Vec2::new(local_max.x, tile.local_min.y),
        local_max,
        Vec2::new(tile.local_min.x, local_max.y),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for corner in corners {
        let point = t.apply(corner);
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    let Some(inv) = t.inverse() else {
        return;
    };
    let x0 = (min_x.floor() as i32).max(0);
    let y0 = (min_y.floor() as i32).max(0);
    let x1 = (max_x.ceil() as i32).min(w as i32 - 1);
    let y1 = (max_y.ceil() as i32).min(h as i32 - 1);
    if x0 > x1 || y0 > y1 {
        return;
    }
    for y in y0..=y1 {
        for x in x0..=x1 {
            let local = inv.apply(Vec2::new(x as f32 + 0.5, y as f32 + 0.5));
            let tx = (local.x - tile.local_min.x) * tile.pixels_per_unit - 0.5;
            let ty = (local.y - tile.local_min.y) * tile.pixels_per_unit - 0.5;
            let Some(color) = sample_tile_bilinear(tile, tx, ty) else {
                continue;
            };
            if color.a == 0 {
                continue;
            }
            let dst = ((y as u32 * w + x as u32) * 4) as usize;
            blend_pixel(buffer, dst, color);
        }
    }
}

fn sample_tile_bilinear(tile: &RasterizedVectorAppearance, x: f32, y: f32) -> Option<Rgba> {
    if x < -0.5 || y < -0.5 || x > tile.width as f32 - 0.5 || y > tile.height as f32 - 0.5 {
        return None;
    }
    let floor_x = x.floor();
    let floor_y = y.floor();
    let x0 = floor_x.clamp(0.0, tile.width.saturating_sub(1) as f32) as usize;
    let y0 = floor_y.clamp(0.0, tile.height.saturating_sub(1) as f32) as usize;
    let x1 = (x0 + 1).min(tile.width as usize - 1);
    let y1 = (y0 + 1).min(tile.height as usize - 1);
    let fx = (x - floor_x).clamp(0.0, 1.0);
    let fy = (y - floor_y).clamp(0.0, 1.0);
    let pixels = tile.rgba.as_chunks::<4>().0;
    let row0 = y0 * tile.width as usize;
    let row1 = y1 * tile.width as usize;
    let [a, b, c, d] = [
        pixels[row0 + x0],
        pixels[row0 + x1],
        pixels[row1 + x0],
        pixels[row1 + x1],
    ];
    let lerp = |p: u8, q: u8| -> f32 { f32::from(p) + (f32::from(q) - f32::from(p)) * fx };
    let channel = |index: usize| {
        let top = lerp(a[index], b[index]);
        let bottom = lerp(c[index], d[index]);
        let value = top + (bottom - top) * fy;
        // Interpolated channels are nonnegative. Subtracting the truncated
        // byte preserves exact half-up rounding without a floating round call.
        let lower = value as u8;
        lower.saturating_add(u8::from(value - f32::from(lower) >= 0.5))
    };
    let alpha = channel(3);
    if alpha == 0 {
        return None;
    }
    Some(Rgba {
        r: channel(0),
        g: channel(1),
        b: channel(2),
        a: alpha,
    })
}

fn rasterize_bitmap(b: &BitmapAsset, t: Affine, buffer: &mut [u8], w: u32, h: u32) {
    rasterize_bitmap_blended(b, t, BlendMode::Normal, 1.0, buffer, w, h);
}

fn rasterize_bitmap_blended(
    b: &BitmapAsset,
    t: Affine,
    mode: BlendMode,
    opacity: f32,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    if b.width == 0 || b.height == 0 || opacity <= 0.0 {
        return;
    }
    let bw = b.width as f32;
    let bh = b.height as f32;
    let corners = [
        Vec2::new(0.0, 0.0),
        Vec2::new(bw, 0.0),
        Vec2::new(bw, bh),
        Vec2::new(0.0, bh),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for c in &corners {
        let p = t.apply(*c);
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    let Some(inv) = t.inverse() else {
        return;
    };
    let x_start = (min_x.floor() as i32).max(0);
    let x_end = (max_x.ceil() as i32).min(w as i32 - 1);
    let y_start = (min_y.floor() as i32).max(0);
    let y_end = (max_y.ceil() as i32).min(h as i32 - 1);
    if x_start > x_end || y_start > y_end {
        return;
    }
    let full_opacity = opacity >= 1.0 - 1.0e-6;
    let alpha_lut: [u8; 256] = if full_opacity {
        std::array::from_fn(|i| i as u8)
    } else {
        std::array::from_fn(|i| (i as f32 * opacity).round().clamp(0.0, 255.0) as u8)
    };
    let bw_usize = b.width as usize;
    let w_usize = w as usize;
    let src_rgba = b.rgba.as_slice();
    let x0_f = x_start as f32 + 0.5;
    if mode == BlendMode::Normal {
        for yi in y_start..=y_end {
            let y_f = yi as f32 + 0.5;
            let mut u = inv.a11 * x0_f + inv.a12 * y_f + inv.tx;
            let mut v = inv.a21 * x0_f + inv.a22 * y_f + inv.ty;
            let dst_row = yi as usize * w_usize;
            for xi in x_start..=x_end {
                if u >= 0.0 && v >= 0.0 && u < bw && v < bh {
                    let lx = u as usize;
                    let ly = v as usize;
                    let src = (ly * bw_usize + lx) * 4;
                    let a = alpha_lut[usize::from(src_rgba[src + 3])];
                    if a != 0 {
                        let dst = (dst_row + xi as usize) * 4;
                        blend_pixel(
                            buffer,
                            dst,
                            Rgba {
                                r: src_rgba[src],
                                g: src_rgba[src + 1],
                                b: src_rgba[src + 2],
                                a,
                            },
                        );
                    }
                }
                u += inv.a11;
                v += inv.a21;
            }
        }
    } else {
        for yi in y_start..=y_end {
            let y_f = yi as f32 + 0.5;
            let mut u = inv.a11 * x0_f + inv.a12 * y_f + inv.tx;
            let mut v = inv.a21 * x0_f + inv.a22 * y_f + inv.ty;
            let dst_row = yi as usize * w_usize;
            for xi in x_start..=x_end {
                if u >= 0.0 && v >= 0.0 && u < bw && v < bh {
                    let lx = u as usize;
                    let ly = v as usize;
                    let src = (ly * bw_usize + lx) * 4;
                    let a = alpha_lut[usize::from(src_rgba[src + 3])];
                    if a != 0 {
                        let dst = (dst_row + xi as usize) * 4;
                        blend_pixel_with_mode(
                            buffer,
                            dst,
                            Rgba {
                                r: src_rgba[src],
                                g: src_rgba[src + 1],
                                b: src_rgba[src + 2],
                                a,
                            },
                            mode,
                        );
                    }
                }
                u += inv.a11;
                v += inv.a21;
            }
        }
    }
}

fn scanline_fill_multi_blended(
    polygons: &[Vec<Vec2>],
    color: Rgba,
    mode: BlendMode,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    if mode == BlendMode::Normal {
        scanline_fill_multi(polygons, color, buffer, w, h);
        return;
    }
    if polygons.is_empty() || color.a == 0 || h == 0 || w == 0 {
        return;
    }
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for polygon in polygons {
        for point in polygon {
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
    }
    if !min_y.is_finite() {
        return;
    }
    let y_start = (min_y.floor() as i32).max(0);
    let y_end = (max_y.ceil() as i32).min(h as i32 - 1);
    if y_start > y_end {
        return;
    }
    let row_count = (y_end - y_start + 1) as usize;
    let mut crossings_by_row: Vec<Vec<(f32, i32)>> = vec![Vec::new(); row_count];
    for polygon in polygons {
        if polygon.len() < 3 {
            continue;
        }
        for index in 0..polygon.len() {
            let a = polygon[index];
            let b = polygon[(index + 1) % polygon.len()];
            let denom = b.y - a.y;
            if denom.abs() < 1e-6 {
                continue;
            }
            let low_y = a.y.min(b.y);
            let high_y = a.y.max(b.y);
            let edge_start = ((low_y - 0.5).ceil() as i32).max(y_start);
            let edge_end = (((high_y - 0.5).ceil() as i32) - 1).min(y_end);
            if edge_start > edge_end {
                continue;
            }
            let sign = if b.y > a.y { 1 } else { -1 };
            for yi in edge_start..=edge_end {
                let y = yi as f32 + 0.5;
                let t = (y - a.y) / denom;
                let x = a.x + t * (b.x - a.x);
                crossings_by_row[(yi - y_start) as usize].push((x, sign));
            }
        }
    }
    let max_xi = w as i32 - 1;
    let w_usize = w as usize;
    for (row_index, crossings) in crossings_by_row.iter_mut().enumerate() {
        if crossings.is_empty() {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let yi = y_start + row_index as i32;
        let row_off = yi as usize * w_usize;
        let mut winding = 0i32;
        let mut last_x: Option<f32> = None;
        for &(x, sign) in crossings.iter() {
            if winding != 0 {
                if let Some(left_x) = last_x {
                    let xi0 = left_x.max(0.0).round() as i32;
                    let xi1 = x.min(max_xi as f32).round() as i32;
                    for xi in xi0..=xi1 {
                        let dst = (row_off + xi as usize) * 4;
                        blend_pixel_with_mode(buffer, dst, color, mode);
                    }
                }
            }
            winding += sign;
            last_x = Some(x);
        }
    }
}

#[inline]
fn blend_pixel_with_mode(buffer: &mut [u8], idx: usize, c: Rgba, mode: BlendMode) {
    if mode == BlendMode::Normal {
        blend_pixel(buffer, idx, c);
        return;
    }
    if c.a == 0 {
        return;
    }
    let da_u8 = buffer[idx + 3];
    if da_u8 == 0 {
        buffer[idx] = c.r;
        buffer[idx + 1] = c.g;
        buffer[idx + 2] = c.b;
        buffer[idx + 3] = c.a;
        return;
    }
    let sa = u32::from(c.a);
    let inv_sa = 255 - sa;
    if da_u8 == 255 {
        let mr = u32::from(blend_channel(mode, buffer[idx], c.r));
        let mg = u32::from(blend_channel(mode, buffer[idx + 1], c.g));
        let mb = u32::from(blend_channel(mode, buffer[idx + 2], c.b));
        buffer[idx] = ((mr * sa + u32::from(buffer[idx]) * inv_sa + 127) / 255) as u8;
        buffer[idx + 1] = ((mg * sa + u32::from(buffer[idx + 1]) * inv_sa + 127) / 255) as u8;
        buffer[idx + 2] = ((mb * sa + u32::from(buffer[idx + 2]) * inv_sa + 127) / 255) as u8;
        return;
    }
    let da = f32::from(da_u8) / 255.0;
    let sa_f = f32::from(c.a) / 255.0;
    let out_a = sa_f + da * (1.0 - sa_f);
    if out_a <= 0.0 {
        buffer[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let inv_out_a = 1.0 / out_a;
    let src_rgb = [c.r, c.g, c.b];
    for channel in 0..3 {
        let mixed = blend_channel(mode, buffer[idx + channel], src_rgb[channel]);
        let blended = (f32::from(src_rgb[channel]) * (1.0 - da) + f32::from(mixed) * da)
            .round()
            .clamp(0.0, 255.0) as u8;
        let source_premul = f32::from(blended) * sa_f;
        let destination_premul = f32::from(buffer[idx + channel]) * da * (1.0 - sa_f);
        buffer[idx + channel] = ((source_premul + destination_premul) * inv_out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
    }
    buffer[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Direct scanline rasterization of a vector shape filled with a `GradientFill`
/// at exact output/supersampled resolution (no intermediate low-res tile).
#[allow(clippy::too_many_arguments)]
fn scanline_fill_multi_gradient(
    polygons: &[Vec<Vec2>],
    gradient: &crate::v2::GradientFill,
    effective_gradient_transform: Affine,
    shape_to_screen: Affine,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    if polygons.is_empty() || h == 0 || w == 0 {
        return;
    }
    let world_grad = Affine::compose(shape_to_screen, effective_gradient_transform);
    let Some(inv) = world_grad.inverse() else {
        let fallback = gradient
            .stops
            .last()
            .map(|stop| stop.color)
            .unwrap_or(Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            });
        scanline_fill_multi(polygons, fallback, buffer, w, h);
        return;
    };

    // Pre-bake a 256-entry color ramp LUT once per shape so each covered pixel
    // is a single array lookup instead of scanning stops + float lerp.
    let ramp: [Rgba; 256] = std::array::from_fn(|i| gradient.sample_position(i as f32 / 255.0));

    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for polygon in polygons {
        for point in polygon {
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
    }
    if !min_y.is_finite() {
        return;
    }
    let y_start = (min_y.floor() as i32).max(0);
    let y_end = (max_y.ceil() as i32).min(h as i32 - 1);
    if y_start > y_end {
        return;
    }

    let row_count = (y_end - y_start + 1) as usize;
    let mut crossings_by_row: Vec<Vec<(f32, i32)>> = vec![Vec::new(); row_count];
    for polygon in polygons {
        if polygon.len() < 3 {
            continue;
        }
        for index in 0..polygon.len() {
            let a = polygon[index];
            let b = polygon[(index + 1) % polygon.len()];
            let denom = b.y - a.y;
            if denom.abs() < 1e-6 {
                continue;
            }
            let low_y = a.y.min(b.y);
            let high_y = a.y.max(b.y);
            let edge_start = ((low_y - 0.5).ceil() as i32).max(y_start);
            let edge_end = (((high_y - 0.5).ceil() as i32) - 1).min(y_end);
            if edge_start > edge_end {
                continue;
            }
            let sign = if b.y > a.y { 1 } else { -1 };
            for yi in edge_start..=edge_end {
                let y = yi as f32 + 0.5;
                let t = (y - a.y) / denom;
                let x = a.x + t * (b.x - a.x);
                crossings_by_row[(yi - y_start) as usize].push((x, sign));
            }
        }
    }

    let is_linear = gradient.kind == crate::v2::GradientKind::Linear;
    let max_xi = w as i32 - 1;
    let w_usize = w as usize;
    for (row_index, crossings) in crossings_by_row.iter_mut().enumerate() {
        if crossings.is_empty() {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let yi = y_start + row_index as i32;
        let y_f = yi as f32 + 0.5;
        let row_off = yi as usize * w_usize;
        let mut winding = 0i32;
        let mut last_x: Option<f32> = None;
        for &(x, sign) in crossings.iter() {
            if winding != 0 {
                if let Some(left_x) = last_x {
                    let xi0 = left_x.max(0.0).round() as i32;
                    let xi1 = x.min(max_xi as f32).round() as i32;
                    if xi0 <= xi1 {
                        let x0_f = xi0 as f32 + 0.5;
                        let mut gx = inv.a11 * x0_f + inv.a12 * y_f + inv.tx;
                        let mut gy = inv.a21 * x0_f + inv.a22 * y_f + inv.ty;
                        for xi in xi0..=xi1 {
                            let pos = if is_linear {
                                (gx + 1.0) * 0.5
                            } else {
                                (gx * gx + gy * gy).sqrt()
                            };
                            let idx = (pos.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                            let color = ramp[idx.min(255)];
                            let dst = (row_off + xi as usize) * 4;
                            blend_pixel(buffer, dst, color);
                            gx += inv.a11;
                            gy += inv.a21;
                        }
                    }
                }
            }
            winding += sign;
            last_x = Some(x);
        }
    }
}

fn scanline_fill_multi(polygons: &[Vec<Vec2>], color: Rgba, buffer: &mut [u8], w: u32, h: u32) {
    if polygons.is_empty() || color.a == 0 || h == 0 {
        return;
    }
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for polygon in polygons {
        for point in polygon {
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
    }
    if !min_y.is_finite() {
        return;
    }
    let y_start = (min_y.floor() as i32).max(0);
    let y_end = (max_y.ceil() as i32).min(h as i32 - 1);
    if y_start > y_end {
        return;
    }

    // The previous rasterizer scanned every polygon edge for every output row.
    // Bucket the exact same half-open winding crossings by scanline once so a
    // dense brush contour pays for edges only on rows those edges can cross.
    let row_count = (y_end - y_start + 1) as usize;
    let mut crossings_by_row: Vec<Vec<(f32, i32)>> = vec![Vec::new(); row_count];
    for polygon in polygons {
        if polygon.len() < 3 {
            continue;
        }
        for index in 0..polygon.len() {
            let a = polygon[index];
            let b = polygon[(index + 1) % polygon.len()];
            let denom = b.y - a.y;
            if denom.abs() < 1e-6 {
                continue;
            }
            let low_y = a.y.min(b.y);
            let high_y = a.y.max(b.y);
            let edge_start = ((low_y - 0.5).ceil() as i32).max(y_start);
            let edge_end = (((high_y - 0.5).ceil() as i32) - 1).min(y_end);
            if edge_start > edge_end {
                continue;
            }
            let sign = if b.y > a.y { 1 } else { -1 };
            for yi in edge_start..=edge_end {
                let y = yi as f32 + 0.5;
                let t = (y - a.y) / denom;
                let x = a.x + t * (b.x - a.x);
                crossings_by_row[(yi - y_start) as usize].push((x, sign));
            }
        }
    }

    for (row_index, crossings) in crossings_by_row.iter_mut().enumerate() {
        if crossings.is_empty() {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let yi = y_start + row_index as i32;
        let mut winding = 0i32;
        let mut last_x: Option<f32> = None;
        for (x, sign) in crossings.iter() {
            if winding != 0 {
                if let Some(left_x) = last_x {
                    paint_span(buffer, w, yi, left_x, *x, color);
                }
            }
            winding += sign;
            last_x = Some(*x);
        }
    }
}

#[cfg(test)]
fn scanline_fill_multi_reference(
    polygons: &[Vec<Vec2>],
    color: Rgba,
    buffer: &mut [u8],
    w: u32,
    h: u32,
) {
    if polygons.is_empty() || color.a == 0 {
        return;
    }
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for polygon in polygons {
        for point in polygon {
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
    }
    if !min_y.is_finite() {
        return;
    }
    let y_start = (min_y.floor() as i32).max(0);
    let y_end = (max_y.ceil() as i32).min(h as i32 - 1);
    if y_start > y_end {
        return;
    }
    let mut crossings: Vec<(f32, i32)> = Vec::with_capacity(8);
    for yi in y_start..=y_end {
        let y = yi as f32 + 0.5;
        crossings.clear();
        for polygon in polygons {
            if polygon.len() < 3 {
                continue;
            }
            for index in 0..polygon.len() {
                let a = polygon[index];
                let b = polygon[(index + 1) % polygon.len()];
                let cross = (a.y <= y && b.y > y) || (b.y <= y && a.y > y);
                if !cross {
                    continue;
                }
                let denom = b.y - a.y;
                if denom.abs() < 1e-6 {
                    continue;
                }
                let t = (y - a.y) / denom;
                let x = a.x + t * (b.x - a.x);
                let sign = if b.y > a.y { 1 } else { -1 };
                crossings.push((x, sign));
            }
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut winding = 0i32;
        let mut last_x: Option<f32> = None;
        for (x, sign) in &crossings {
            if winding != 0 {
                if let Some(left_x) = last_x {
                    paint_span(buffer, w, yi, left_x, *x, color);
                }
            }
            winding += sign;
            last_x = Some(*x);
        }
    }
}
fn paint_span(buffer: &mut [u8], w: u32, yi: i32, x0: f32, x1: f32, color: Rgba) {
    if yi < 0 {
        return;
    }
    let xi0 = x0.max(0.0).round() as i32;
    let xi1 = x1.min((w as i32 - 1) as f32).round() as i32;
    if xi0 > xi1 {
        return;
    }
    if color.a == 255 {
        let row = yi as usize * w as usize;
        let start = (row + xi0 as usize) * 4;
        let end = (row + xi1 as usize + 1) * 4;
        for pixel in buffer[start..end].as_chunks_mut::<4>().0 {
            *pixel = [color.r, color.g, color.b, 255];
        }
        return;
    }
    for xi in xi0..=xi1 {
        if xi < 0 || xi >= w as i32 {
            continue;
        }
        let dst = ((yi as u32 * w + xi as u32) * 4) as usize;
        blend_pixel(buffer, dst, color);
    }
}

#[inline]
fn blend_pixel(buffer: &mut [u8], idx: usize, c: Rgba) {
    if c.a == 0 {
        return;
    }
    if c.a == 255 {
        buffer[idx] = c.r;
        buffer[idx + 1] = c.g;
        buffer[idx + 2] = c.b;
        buffer[idx + 3] = 255;
        return;
    }

    let da_u8 = buffer[idx + 3];
    if da_u8 == 0 {
        buffer[idx] = c.r;
        buffer[idx + 1] = c.g;
        buffer[idx + 2] = c.b;
        buffer[idx + 3] = c.a;
        return;
    }

    let sa = u32::from(c.a);
    let inv_sa = 255 - sa;
    if da_u8 == 255 {
        buffer[idx] = ((u32::from(c.r) * sa + u32::from(buffer[idx]) * inv_sa + 127) / 255) as u8;
        buffer[idx + 1] =
            ((u32::from(c.g) * sa + u32::from(buffer[idx + 1]) * inv_sa + 127) / 255) as u8;
        buffer[idx + 2] =
            ((u32::from(c.b) * sa + u32::from(buffer[idx + 2]) * inv_sa + 127) / 255) as u8;
        return;
    }

    // Straight-alpha source-over on semi-transparent destination.
    let da = u32::from(da_u8);
    let out_a_numerator = sa * 255 + da * inv_sa;
    let half = out_a_numerator / 2;
    buffer[idx] = ((u32::from(c.r) * sa * 255 + u32::from(buffer[idx]) * da * inv_sa + half)
        / out_a_numerator) as u8;
    buffer[idx + 1] =
        ((u32::from(c.g) * sa * 255 + u32::from(buffer[idx + 1]) * da * inv_sa + half)
            / out_a_numerator) as u8;
    buffer[idx + 2] =
        ((u32::from(c.b) * sa * 255 + u32::from(buffer[idx + 2]) * da * inv_sa + half)
            / out_a_numerator) as u8;
    buffer[idx + 3] = ((out_a_numerator + 127) / 255) as u8;
}

// (Affine moved to crate::transform — shared with the editor / player
// renderers so q0rg parent transforms compose identically across all
// three rasterise/draw paths.)

#[cfg(test)]
mod resolver_tests {
    use super::*;
    use crate::v2::{
        Anchor, GradientFill, GradientKind, GradientStop, Layer, Path as VPath, Placement,
        ProjectMeta, Q0rg, Tween, VectorAppearance, VectorMaterial,
    };

    #[test]
    fn tween_interpolates_alpha_and_filters_with_the_same_progress() {
        let layer = crate::v2::Layer {
            layer_id: 1,
            timeline_frame_count: None,
            name: "fx tween".to_string(),
            explicit_keyframes: Vec::new(),
            placements: vec![
                Placement {
                    pivot: None,
                    instance_id: 0,
                    frame: 0,
                    target: Target::Asset(1),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::Linear { to_frame: 10 },
                    fx: PlacementFx::default(),
                },
                Placement {
                    pivot: None,
                    instance_id: 0,
                    frame: 10,
                    target: Target::Asset(1),
                    transform: Transform2D {
                        tx: 100.0,
                        ..Transform2D::IDENTITY
                    },
                    tween: Tween::None,
                    fx: PlacementFx {
                        opacity: 0.0,
                        blur: Some(crate::v2::BlurFx {
                            radius_x: 20.0,
                            radius_y: 20.0,
                            quality: 3,
                        }),
                        glow: Some(crate::v2::GlowFx {
                            color: Rgba {
                                r: 255,
                                g: 0,
                                b: 0,
                                a: 255,
                            },
                            radius_x: 12.0,
                            radius_y: 12.0,
                            strength: 2.0,
                            quality: 3,
                        }),
                        ..Default::default()
                    },
                },
            ],
        };

        let start = active_placement_states_at(&layer, 0);
        assert_eq!(start.len(), 1);
        assert!(start[0].fx.is_identity());

        let middle = active_placement_states_at(&layer, 5);
        assert_eq!(middle.len(), 1);
        assert!((middle[0].transform.tx - 50.0).abs() < 1.0e-5);
        assert!((middle[0].fx.opacity - 0.5).abs() < 1.0e-5);
        let middle_blur = middle[0].fx.blur.expect("blur fades in");
        assert!((middle_blur.radius_x - 10.0).abs() < 1.0e-5);
        assert!((middle_blur.radius_y - 10.0).abs() < 1.0e-5);
        assert!((middle[0].fx.glow.expect("glow fades in").strength - 1.0).abs() < 1.0e-5);

        let end = active_placement_states_at(&layer, 10);
        assert_eq!(end.len(), 1);
        assert_eq!(end[0].fx, layer.placements[1].fx);
    }

    #[test]
    fn fx_frame_detection_follows_tweened_filter_state() {
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "fx detection".to_string(),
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
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count: 11,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Art".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![
                        Placement {
                            pivot: None,
                            instance_id: 0,
                            frame: 0,
                            target: Target::Asset(1),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::Linear { to_frame: 10 },
                            fx: PlacementFx::default(),
                        },
                        Placement {
                            pivot: None,
                            instance_id: 0,
                            frame: 10,
                            target: Target::Asset(1),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: PlacementFx {
                                blur: Some(crate::v2::BlurFx {
                                    radius_x: 8.0,
                                    radius_y: 8.0,
                                    quality: 3,
                                }),
                                ..Default::default()
                            },
                        },
                    ],
                }],
            }],
        };

        assert!(!q0rg_frame_has_placement_fx(&project, 1, 0));
        assert!(q0rg_frame_has_placement_fx(&project, 1, 5));
        assert!(q0rg_frame_has_placement_fx(&project, 1, 10));
    }

    #[test]
    fn local_fx_raster_crops_to_the_placement_and_matches_full_frame_pixels() {
        let placement = Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: 120.0,
                ty: 90.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: PlacementFx {
                blur: Some(crate::v2::BlurFx {
                    radius_x: 6.0,
                    radius_y: 6.0,
                    quality: 3,
                }),
                glow: Some(crate::v2::GlowFx {
                    color: Rgba {
                        r: 255,
                        g: 20,
                        b: 10,
                        a: 255,
                    },
                    radius_x: 8.0,
                    radius_y: 8.0,
                    strength: 1.0,
                    quality: 3,
                }),
                ..Default::default()
            },
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "local fx crop".to_string(),
                fps: 24,
                stage_width: 400,
                stage_height: 300,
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
                paths: vec![VPath {
                    anchors: vec![
                        Anchor {
                            point: Vec2::new(0.0, 0.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(30.0, 0.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(30.0, 20.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(0.0, 20.0),
                            in_handle: None,
                            out_handle: None,
                        },
                    ],
                    closed: true,
                }],
                fill: Some(Rgba {
                    r: 40,
                    g: 120,
                    b: 220,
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
                name: "Stage".to_string(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Art".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![placement.clone()],
                }],
            }],
        };

        let crop = rasterize_placement_fx_scaled_cropped(
            &project,
            1,
            &placement,
            0,
            Affine::from_transform(placement.transform),
            placement.fx,
            400,
            300,
        )
        .expect("visible local fx crop");
        assert!(crop.width < 100 && crop.height < 100);
        assert!(crop.width < project.meta.stage_width.into());
        assert!(crop.height < project.meta.stage_height.into());

        let mut reconstructed = vec![0u8; 400 * 300 * 4];
        write_rgba_rect(
            &mut reconstructed,
            400,
            crop.x,
            crop.y,
            crop.x + crop.width,
            crop.y + crop.height,
            &crop.rgba,
        );
        let full = rasterize_q0rg_frame(&project, 1, 0, 400, 300, 1, [0, 0, 0, 0]);
        assert_eq!(reconstructed, full);
    }

    #[test]
    fn outer_fx_raster_contains_shadow_but_not_the_vector_body() {
        let placement = Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: 80.0,
                ty: 70.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: PlacementFx {
                shadow: Some(crate::v2::DropShadowFx {
                    quality: 3,
                    color: Rgba {
                        r: 240,
                        g: 20,
                        b: 10,
                        a: 255,
                    },
                    blur_radius: 0.0,
                    offset_x: 20.0,
                    offset_y: 0.0,
                    strength: 1.0,
                }),
                ..Default::default()
            },
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "outer fx only".to_string(),
                fps: 24,
                stage_width: 200,
                stage_height: 150,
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
                paths: vec![rectangle_path(0.0, 0.0, 20.0, 20.0)],
                fill: Some(Rgba {
                    r: 10,
                    g: 220,
                    b: 40,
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
                name: "Stage".to_string(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Art".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![placement.clone()],
                }],
            }],
        };

        let crop = rasterize_placement_outer_fx_scaled_cropped(
            &project,
            1,
            &placement,
            0,
            Affine::from_transform(placement.transform),
            placement.fx,
            200,
            150,
        )
        .expect("shadow-only crop");
        let mut reconstructed = vec![0u8; 200 * 150 * 4];
        write_rgba_rect(
            &mut reconstructed,
            200,
            crop.x,
            crop.y,
            crop.x + crop.width,
            crop.y + crop.height,
            &crop.rgba,
        );
        let pixel = |x: usize, y: usize| -> &[u8] {
            let start = (y * 200 + x) * 4;
            &reconstructed[start..start + 4]
        };
        assert_eq!(
            pixel(90, 80)[3],
            0,
            "outer-fx tile must not contain the original vector/q0rg body",
        );
        assert!(pixel(110, 80)[3] > 200, "offset shadow is missing");
        assert!(
            pixel(110, 80)[0] > pixel(110, 80)[1],
            "shadow colour was not preserved",
        );
    }
    #[test]
    fn placement_opacity_is_group_alpha_not_geometry_mutation() {
        let mut destination = vec![0u8; 4];
        let source = vec![240, 80, 20, 255];
        apply_placement_fx(
            &mut destination,
            &source,
            1,
            1,
            PlacementFx {
                opacity: 0.5,
                ..Default::default()
            },
            1.0,
        );
        assert_eq!(&destination[..3], &[240, 80, 20]);
        assert!(destination[3].abs_diff(128) <= 1);
    }

    #[test]
    fn placement_blur_spreads_alpha_without_black_fringes() {
        let width = 9u32;
        let height = width;
        let mut source = vec![0u8; width as usize * height as usize * 4];
        let center = ((4 * width + 4) * 4) as usize;
        source[center..center + 4].copy_from_slice(&[255, 40, 20, 255]);
        let mut destination = vec![0u8; source.len()];
        apply_placement_fx(
            &mut destination,
            &source,
            width,
            height,
            PlacementFx {
                blur: Some(crate::v2::BlurFx {
                    radius_x: 4.0,
                    radius_y: 4.0,
                    quality: 3,
                }),
                ..Default::default()
            },
            1.0,
        );
        let neighbor = ((4 * width + 2) * 4) as usize;
        assert!(
            destination[neighbor + 3] > 0,
            "blur must spread alpha outside the source pixel"
        );
        assert!(
            destination[neighbor] > 180,
            "alpha-aware blur must retain the red source colour instead of making a dark fringe"
        );
        assert!(
            destination[center + 3] < 255,
            "blur must soften the original center alpha"
        );
    }

    #[test]
    fn glow_and_shadow_are_generated_from_the_whole_placement_alpha() {
        let width = 11u32;
        let height = 11u32;
        let mut source = vec![0u8; width as usize * height as usize * 4];
        let center = ((5 * width + 5) * 4) as usize;
        source[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);
        let mut destination = vec![0u8; source.len()];
        apply_placement_fx(
            &mut destination,
            &source,
            width,
            height,
            PlacementFx {
                glow: Some(crate::v2::GlowFx {
                    color: Rgba {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                    radius_x: 7.0,
                    radius_y: 7.0,
                    strength: 1.0,
                    quality: 3,
                }),
                shadow: Some(crate::v2::DropShadowFx {
                    quality: 3,
                    color: Rgba {
                        r: 0,
                        g: 0,
                        b: 255,
                        a: 255,
                    },
                    blur_radius: 0.0,
                    offset_x: 3.0,
                    offset_y: 0.0,
                    strength: 1.0,
                }),
                ..Default::default()
            },
            1.0,
        );
        let glow_pixel = ((5 * width + 3) * 4) as usize;
        assert!(destination[glow_pixel + 3] > 0);
        assert!(destination[glow_pixel] > destination[glow_pixel + 2]);
        let shadow_pixel = ((5 * width + 8) * 4) as usize;
        assert!(
            destination[shadow_pixel + 2] > 0,
            "offset shadow must appear away from the source body"
        );
        assert_eq!(
            destination[center + 3],
            255,
            "effects must not punch holes in the body"
        );
    }

    #[test]
    fn placement_blend_modes_match_reference_channel_math() {
        assert_eq!(blend_channel(BlendMode::Normal, 200, 100), 100);
        assert_eq!(blend_channel(BlendMode::Multiply, 200, 100), 78);
        assert_eq!(blend_channel(BlendMode::Screen, 200, 100), 222);
        assert_eq!(blend_channel(BlendMode::Add, 200, 100), 255);
        assert_eq!(blend_channel(BlendMode::Overlay, 200, 100), 188);
        assert_eq!(blend_channel(BlendMode::Overlay, 60, 180), 85);
    }

    #[test]
    fn multiply_blend_uses_the_existing_backdrop() {
        let mut destination = vec![200, 100, 50, 255];
        let source = vec![128, 128, 128, 255];
        apply_placement_fx(
            &mut destination,
            &source,
            1,
            1,
            PlacementFx {
                blend_mode: BlendMode::Multiply,
                ..Default::default()
            },
            1.0,
        );
        assert!(destination[0].abs_diff(100) <= 1);
        assert!(destination[1].abs_diff(50) <= 1);
        assert!(destination[2].abs_diff(25) <= 1);
        assert_eq!(destination[3], 255);
    }

    fn placement(frame: u16, asset: u16, tx: f32, tween: Tween) -> Placement {
        Placement {
            pivot: None,
            instance_id: 0,
            frame,
            target: Target::Asset(asset),
            transform: Transform2D {
                tx,
                ..Transform2D::IDENTITY
            },
            tween,
            fx: Default::default(),
        }
    }

    #[test]
    fn raster_resolver_uses_complete_layer_keyframes() {
        let layer = Layer {
            layer_id: 1,
            timeline_frame_count: None,
            name: "layer".into(),
            explicit_keyframes: Vec::new(),
            placements: vec![
                placement(0, 1, 0.0, Tween::None),
                placement(0, 2, 0.0, Tween::None),
                placement(4, 3, 0.0, Tween::None),
            ],
        };
        assert_eq!(
            active_placements_at(&layer, 3)
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(
            active_placements_at(&layer, 4)
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn raster_resolver_stops_at_blank_keyframe() {
        let layer = Layer {
            layer_id: 1,
            timeline_frame_count: None,
            name: "layer".into(),
            explicit_keyframes: vec![2],
            placements: vec![
                placement(0, 1, 0.0, Tween::None),
                placement(5, 2, 0.0, Tween::None),
            ],
        };

        assert_eq!(active_placements_at(&layer, 1).len(), 1);
        assert!(active_placements_at(&layer, 2).is_empty());
        assert!(active_placements_at(&layer, 4).is_empty());
        assert_eq!(active_placements_at(&layer, 5).len(), 1);
    }

    #[test]
    fn raster_resolver_keeps_duplicate_instances_and_tweens_by_order() {
        let layer = Layer {
            layer_id: 1,
            timeline_frame_count: None,
            name: "layer".into(),
            explicit_keyframes: Vec::new(),
            placements: vec![
                placement(0, 1, 0.0, Tween::Linear { to_frame: 10 }),
                placement(0, 1, 100.0, Tween::Linear { to_frame: 10 }),
                placement(10, 1, 10.0, Tween::None),
                placement(10, 1, 200.0, Tween::None),
            ],
        };
        let active = active_placements_at(&layer, 5);
        assert_eq!(active.len(), 2);
        assert!((active[0].1.tx - 5.0).abs() < 1.0e-5);
        assert!((active[1].1.tx - 150.0).abs() < 1.0e-5);
    }

    fn active_placement_states_reference(layer: &Layer, frame: u16) -> Vec<ActivePlacementState> {
        let Some(keyframe) = layer
            .keyframe_frames()
            .into_iter()
            .filter(|candidate| *candidate <= frame)
            .max()
        else {
            return Vec::new();
        };
        let source_indices: Vec<usize> = layer
            .placements
            .iter()
            .enumerate()
            .filter_map(|(index, placement)| (placement.frame == keyframe).then_some(index))
            .collect();
        source_indices
            .iter()
            .enumerate()
            .map(|(source_order, index)| {
                let placement = &layer.placements[*index];
                let (transform, fx) = match placement.tween.to_frame() {
                    Some(to_frame)
                        if to_frame > keyframe
                            && frame >= keyframe
                            && !placement.tween.is_shape() =>
                    {
                        let occurrence = source_indices[..source_order]
                            .iter()
                            .filter(|candidate| {
                                layer.placements[**candidate].target == placement.target
                            })
                            .count();
                        let target = layer
                            .placements
                            .iter()
                            .filter(|candidate| {
                                candidate.frame == to_frame && candidate.target == placement.target
                            })
                            .nth(occurrence);
                        let denominator = f32::from(to_frame - keyframe);
                        let raw_t = (f32::from(frame - keyframe) / denominator).clamp(0.0, 1.0);
                        let t = placement.tween.easing().sample(raw_t);
                        let target_fx =
                            target.map(|candidate| candidate.fx).unwrap_or(placement.fx);
                        (
                            crate::motion_tween::interpolate(
                                placement,
                                target.unwrap_or(placement),
                                t,
                            ),
                            placement.fx.lerp_to(target_fx, t),
                        )
                    }
                    Some(_) | None => (placement.transform, placement.fx),
                };
                ActivePlacementState {
                    index: *index,
                    playback_start_frame: crate::v2::placement_playback_start_frames(layer)[*index],
                    transform,
                    fx,
                }
            })
            .collect()
    }

    #[test]
    fn optimized_active_resolver_matches_previous_semantics() {
        let make = |frame, target, tx, tween| Placement {
            pivot: None,
            instance_id: 0,
            frame,
            target,
            transform: Transform2D {
                tx,
                ..Transform2D::IDENTITY
            },
            tween,
            fx: PlacementFx {
                opacity: (1.0 - tx.abs() * 0.001).clamp(0.1, 1.0),
                ..PlacementFx::default()
            },
        };
        let layer = Layer {
            layer_id: 9,
            timeline_frame_count: None,
            name: "resolver".into(),
            explicit_keyframes: vec![0, 7, 13],
            placements: vec![
                make(0, Target::Asset(1), 0.0, Tween::Linear { to_frame: 6 }),
                make(0, Target::Asset(1), 100.0, Tween::Linear { to_frame: 6 }),
                make(0, Target::Q0rg(2), 30.0, Tween::Linear { to_frame: 6 }),
                make(6, Target::Asset(1), 60.0, Tween::None),
                make(6, Target::Asset(1), 160.0, Tween::None),
                make(6, Target::Q0rg(2), 90.0, Tween::None),
                make(10, Target::Asset(3), 12.0, Tween::Linear { to_frame: 12 }),
                make(12, Target::Asset(3), 44.0, Tween::None),
                // Backward/degenerate tween destinations must keep source state.
                make(13, Target::Asset(4), 77.0, Tween::Linear { to_frame: 12 }),
            ],
        };
        for frame in 0..=16 {
            assert_eq!(
                active_placement_states_at(&layer, frame),
                active_placement_states_reference(&layer, frame),
                "resolver semantics changed at frame {frame}",
            );
        }
    }

    #[test]
    fn transparent_source_over_keeps_straight_rgb() {
        let mut pixel = vec![0, 0, 0, 0];
        blend_pixel(
            &mut pixel,
            0,
            Rgba {
                r: 255,
                g: 40,
                b: 10,
                a: 128,
            },
        );
        assert_eq!(pixel, vec![255, 40, 10, 128]);
    }

    #[test]
    fn transparent_supersampling_does_not_create_dark_fringes() {
        let src = vec![255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let downscaled = downscale_box(&src, 2, 1, 1, 2);
        assert_eq!(&downscaled[..3], &[255, 0, 0]);
        assert_eq!(downscaled[3], 64);
    }

    fn rectangle_path(min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> VPath {
        VPath {
            anchors: [
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ]
            .into_iter()
            .map(|(x, y)| Anchor {
                point: Vec2::new(x, y),
                in_handle: None,
                out_handle: None,
            })
            .collect(),
            closed: true,
        }
    }

    #[test]
    fn gradient_raster_preserves_color_and_per_stop_alpha() {
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![rectangle_path(0.0, 0.0, 10.0, 10.0)],
            fill: Some(Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            }),
            stroke: None,
        };
        let mut appearance = VectorAppearance {
            material: VectorMaterial::Solid,
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: Some(GradientFill {
                kind: GradientKind::Linear,
                stops: vec![
                    GradientStop {
                        position: 0.0,
                        color: Rgba {
                            r: 255,
                            g: 0,
                            b: 0,
                            a: 0,
                        },
                    },
                    GradientStop {
                        position: 1.0,
                        color: Rgba {
                            r: 0,
                            g: 0,
                            b: 255,
                            a: 255,
                        },
                    },
                ],
                transform: Affine {
                    a11: 5.0,
                    a12: 0.0,
                    a21: 0.0,
                    a22: 5.0,
                    tx: 5.0,
                    ty: 5.0,
                },
            }),
        };
        let linear = rasterize_vector_body_local(&vector, &appearance, 4.0).unwrap();
        let left = appearance_pixel(&linear, Vec2::new(1.0, 5.0));
        let middle = appearance_pixel(&linear, Vec2::new(5.0, 5.0));
        let right = appearance_pixel(&linear, Vec2::new(9.0, 5.0));
        assert!(left[0] > left[2] && left[3] < middle[3]);
        assert!((100..=155).contains(&middle[3]), "middle alpha={middle:?}");
        assert!(right[2] > right[0] && right[3] > middle[3]);

        appearance.fill_gradient.as_mut().unwrap().kind = GradientKind::Radial;
        let radial = rasterize_vector_body_local(&vector, &appearance, 4.0).unwrap();
        let center = appearance_pixel(&radial, Vec2::new(5.0, 5.0));
        let edge = appearance_pixel(&radial, Vec2::new(9.5, 5.0));
        assert!(
            center[3] < 20,
            "radial center should use transparent first stop: {center:?}"
        );
        assert!(
            edge[3] > 200,
            "radial edge should approach opaque last stop: {edge:?}"
        );
    }

    #[test]
    fn bucketed_scanline_fill_matches_reference_pixels() {
        let outer = vec![
            Vec2::new(-4.2, 2.0),
            Vec2::new(25.7, 1.5),
            Vec2::new(29.2, 13.2),
            Vec2::new(17.1, 27.9),
            Vec2::new(3.2, 22.4),
        ];
        let mut hole = vec![
            Vec2::new(8.0, 7.0),
            Vec2::new(18.0, 8.0),
            Vec2::new(17.0, 17.0),
            Vec2::new(7.0, 16.0),
        ];
        hole.reverse();
        let island = vec![
            Vec2::new(10.0, 10.0),
            Vec2::new(14.0, 10.0),
            Vec2::new(14.0, 14.0),
            Vec2::new(10.0, 14.0),
        ];
        let polygons = vec![outer, hole, island];
        let color = Rgba {
            r: 17,
            g: 91,
            b: 203,
            a: 173,
        };
        let mut expected = vec![0u8; 32 * 32 * 4];
        let mut actual = expected.clone();
        scanline_fill_multi_reference(&polygons, color, &mut expected, 32, 32);
        scanline_fill_multi(&polygons, color, &mut actual, 32, 32);
        assert_eq!(actual, expected);
    }
    fn appearance_pixel(tile: &RasterizedVectorAppearance, local: Vec2) -> [u8; 4] {
        let x = ((local.x - tile.local_min.x) * tile.pixels_per_unit)
            .floor()
            .clamp(0.0, tile.width.saturating_sub(1) as f32) as u32;
        let y = ((local.y - tile.local_min.y) * tile.pixels_per_unit)
            .floor()
            .clamp(0.0, tile.height.saturating_sub(1) as f32) as u32;
        let index = ((y * tile.width + x) * 4) as usize;
        [
            tile.rgba[index],
            tile.rgba[index + 1],
            tile.rgba[index + 2],
            tile.rgba[index + 3],
        ]
    }

    #[test]
    fn soft_halo_is_a_continuous_alpha_gradient_not_polygon_bands() {
        let fill = Rgba {
            r: 210,
            g: 70,
            b: 25,
            a: 255,
        };
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![rectangle_path(0.0, 0.0, 20.0, 20.0)],
            fill: Some(fill),
            stroke: None,
        };
        let appearance = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 12.0,
                opacity: 0.7,
            },
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let tile =
            rasterize_vector_appearance_local(&vector, &appearance, 4.0).expect("appearance tile");

        let mut outside_levels = std::collections::BTreeSet::new();
        for step in 1..=44 {
            let x = -(step as f32) * 0.25;
            let alpha = appearance_pixel(&tile, Vec2::new(x, 10.0))[3];
            if alpha > 0 && alpha < 255 {
                outside_levels.insert(alpha);
            }
        }
        assert!(
            outside_levels.len() > 16,
            "gaussian halo must expose many alpha levels, got {outside_levels:?}"
        );
        let edge = appearance_pixel(&tile, Vec2::new(-1.0, 10.0));
        assert!(edge[3] > 0 && edge[3] < 255);
        for pixel in tile
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 0)
        {
            assert_eq!(&pixel[..3], &[fill.r, fill.g, fill.b]);
        }
    }

    #[test]
    fn halo_only_raster_is_continuous_under_the_vector_body() {
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![rectangle_path(0.0, 0.0, 20.0, 20.0)],
            fill: Some(Rgba {
                r: 240,
                g: 80,
                b: 30,
                a: 255,
            }),
            stroke: None,
        };
        let appearance = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 10.0,
                opacity: 0.7,
            },
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let tile = rasterize_vector_halo_local(&vector, &appearance, 4.0).expect("halo tile");
        assert!(
            appearance_pixel(&tile, Vec2::new(10.0, 10.0))[3] > 0,
            "halo underlay must stay continuous beneath the vector body so AA cannot expose square gaps"
        );
        assert!(
            appearance_pixel(&tile, Vec2::new(-2.0, 10.0))[3] > 0,
            "soft material must remain visible outside the source fill"
        );
        let border_is_clear = (0..tile.width).all(|x| {
            let top = ((x) * 4 + 3) as usize;
            let bottom = (((tile.height - 1) * tile.width + x) * 4 + 3) as usize;
            tile.rgba[top] == 0 && tile.rgba[bottom] == 0
        }) && (0..tile.height).all(|y| {
            let left = ((y * tile.width) * 4 + 3) as usize;
            let right = ((y * tile.width + tile.width - 1) * 4 + 3) as usize;
            tile.rgba[left] == 0 && tile.rgba[right] == 0
        });
        assert!(
            border_is_clear,
            "halo texture needs transparent overscan around its finite support"
        );
    }

    #[test]
    fn appearance_field_affine_transforms_resolved_halo_instead_of_reblurring_skewed_source() {
        fn map_path(path: &VPath, transform: Affine) -> VPath {
            let mut mapped = path.clone();
            for anchor in &mut mapped.anchors {
                anchor.point = transform.apply(anchor.point);
                anchor.in_handle = anchor.in_handle.map(|point| transform.apply(point));
                anchor.out_handle = anchor.out_handle.map(|point| transform.apply(point));
            }
            mapped
        }

        let source_path = rectangle_path(0.0, 0.0, 8.0, 28.0);
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![source_path.clone()],
            fill: Some(Rgba {
                r: 220,
                g: 40,
                b: 30,
                a: 255,
            }),
            stroke: None,
        };
        let base = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 7.0,
                opacity: 0.7,
            },
            erase_mask: Vec::new(),
            material_source: vec![source_path.clone()],
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: None,
        };
        let shear = Affine {
            a11: 1.0,
            a12: 0.75,
            a21: 0.0,
            a22: 1.0,
            tx: 32.0,
            ty: 18.0,
        };
        let mut transformed_field = base.clone();
        transformed_field.field_transform = shear;

        let base_tile = rasterize_vector_halo_local(&vector, &base, 4.0).unwrap();
        let transformed_tile =
            rasterize_vector_halo_local(&vector, &transformed_field, 4.0).unwrap();
        assert_eq!(base_tile.width, transformed_tile.width);
        assert_eq!(base_tile.height, transformed_tile.height);
        assert_eq!(base_tile.local_min, transformed_tile.local_min);
        assert_eq!(
            base_tile.rgba, transformed_tile.rgba,
            "field affine must not be baked by regenerating a differently shaped gaussian"
        );

        let wrong_reblur = VectorAppearance {
            field_transform: Affine::IDENTITY,
            material_source: vec![map_path(&source_path, shear)],
            fill_gradient: None,
            ..base.clone()
        };
        let wrong_tile = rasterize_vector_halo_local(&vector, &wrong_reblur, 4.0).unwrap();
        assert!(
            wrong_tile.width != base_tile.width
                || wrong_tile.height != base_tile.height
                || wrong_tile.rgba != base_tile.rgba,
            "skewing the source then re-running gaussian must remain distinguishable from transforming the resolved field"
        );

        let mut rendered = vec![0u8; 128 * 96 * 4];
        composite_appearance_tile(&base_tile, shear, &mut rendered, 128, 96);
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut min_y = u32::MAX;
        let mut max_y = 0u32;
        for y in 0..96u32 {
            for x in 0..128u32 {
                if rendered[((y * 128 + x) * 4 + 3) as usize] > 0 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(min_x < max_x && min_y < max_y, "affine halo must render");
        assert!(
            max_x - min_x > max_y - min_y,
            "horizontal shear must visibly skew the already-resolved tall halo: x={min_x}..{max_x}, y={min_y}..{max_y}"
        );
    }

    #[test]
    fn post_material_fragment_split_partitions_one_resolved_glow_field() {
        let fill = Rgba {
            r: 210,
            g: 40,
            b: 30,
            a: 255,
        };
        let original_path = rectangle_path(0.0, 0.0, 20.0, 20.0);
        let original = VectorAsset {
            asset_id: 1,
            paths: vec![original_path.clone()],
            fill: Some(fill),
            stroke: None,
        };
        let left = VectorAsset {
            asset_id: 2,
            paths: vec![rectangle_path(0.0, 0.0, 10.0, 20.0)],
            fill: Some(fill),
            stroke: None,
        };
        let right = VectorAsset {
            asset_id: 3,
            paths: vec![rectangle_path(10.0, 0.0, 20.0, 20.0)],
            fill: Some(fill),
            stroke: None,
        };
        let material = VectorMaterial::SoftHalo {
            radius: 8.0,
            opacity: 0.65,
        };
        let whole = VectorAppearance {
            material,
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let left_appearance = VectorAppearance {
            material,
            erase_mask: Vec::new(),
            material_source: vec![original_path.clone()],
            clip_mask: vec![rectangle_path(-20.0, -20.0, 10.0, 40.0)],
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let right_appearance = VectorAppearance {
            material,
            erase_mask: Vec::new(),
            material_source: vec![original_path],
            clip_mask: vec![rectangle_path(10.0, -20.0, 40.0, 40.0)],
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };

        let whole_tile = rasterize_vector_appearance_local(&original, &whole, 4.0).unwrap();
        let left_tile = rasterize_vector_appearance_local(&left, &left_appearance, 4.0).unwrap();
        let right_tile = rasterize_vector_appearance_local(&right, &right_appearance, 4.0).unwrap();
        let sample_or_clear = |tile: &RasterizedVectorAppearance, local: Vec2| -> u8 {
            let px = (local.x - tile.local_min.x) * tile.pixels_per_unit;
            let py = (local.y - tile.local_min.y) * tile.pixels_per_unit;
            if px < 0.0 || py < 0.0 || px >= tile.width as f32 || py >= tile.height as f32 {
                0
            } else {
                appearance_pixel(tile, local)[3]
            }
        };
        for y in 0..whole_tile.height {
            for x in 0..whole_tile.width {
                let local = Vec2::new(
                    whole_tile.local_min.x + (x as f32 + 0.5) / whole_tile.pixels_per_unit,
                    whole_tile.local_min.y + (y as f32 + 0.5) / whole_tile.pixels_per_unit,
                );
                let whole_alpha = appearance_pixel(&whole_tile, local)[3];
                let split_alpha =
                    sample_or_clear(&left_tile, local).max(sample_or_clear(&right_tile, local));
                assert!(
                    whole_alpha.abs_diff(split_alpha) <= 1,
                    "post-material split changed resolved alpha at ({x},{y}): whole={whole_alpha}, split={split_alpha}"
                );
            }
        }

        let right_halo = rasterize_vector_halo_local(&right, &right_appearance, 4.0).unwrap();
        assert_eq!(
            appearance_pixel(&right_halo, Vec2::new(9.0, 10.0))[3],
            0,
            "split edge must be a post-filter clip, not a fresh glow source"
        );
        assert!(
            appearance_pixel(&right_halo, Vec2::new(22.0, 10.0))[3] > 0,
            "the original external edge must retain its halo"
        );
    }

    #[test]
    fn post_material_clip_limits_raster_work_to_the_fragment_neighbourhood() {
        let fill = Rgba {
            r: 200,
            g: 30,
            b: 20,
            a: 255,
        };
        let source_path = rectangle_path(0.0, 0.0, 300.0, 300.0);
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![source_path.clone()],
            fill: Some(fill),
            stroke: None,
        };
        let whole = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 12.0,
                opacity: 0.6,
            },
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let fragment = VectorAppearance {
            material: whole.material,
            erase_mask: Vec::new(),
            material_source: vec![source_path],
            clip_mask: vec![rectangle_path(-10.0, 120.0, 20.0, 180.0)],
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let whole_tile = rasterize_vector_halo_local(&vector, &whole, 4.0).unwrap();
        let fragment_tile = rasterize_vector_halo_local(&vector, &fragment, 4.0).unwrap();
        assert!(
            fragment_tile.width < whole_tile.width / 4,
            "tiny post-material clip must not allocate the full source width: fragment={} whole={}",
            fragment_tile.width,
            whole_tile.width,
        );
        assert!(
            fragment_tile.height < whole_tile.height / 2,
            "fragment raster height should be bounded around its clip: fragment={} whole={}",
            fragment_tile.height,
            whole_tile.height,
        );
        assert!(appearance_pixel(&fragment_tile, Vec2::new(-5.0, 150.0))[3] > 0);
        assert_eq!(
            appearance_pixel(&fragment_tile, Vec2::new(100.0, 150.0))[3],
            0
        );
    }

    #[test]
    fn appearance_mask_is_applied_after_blur_so_halo_cannot_grow_back() {
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![rectangle_path(0.0, 0.0, 20.0, 20.0)],
            fill: Some(Rgba {
                r: 255,
                g: 80,
                b: 40,
                a: 255,
            }),
            stroke: None,
        };
        let appearance = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 12.0,
                opacity: 0.8,
            },
            erase_mask: vec![rectangle_path(22.0, 7.0, 26.0, 13.0)],
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: crate::transform::Affine::IDENTITY,
            fill_gradient: None,
        };
        let tile =
            rasterize_vector_appearance_local(&vector, &appearance, 4.0).expect("appearance tile");
        assert_eq!(appearance_pixel(&tile, Vec2::new(24.0, 10.0))[3], 0);
        assert!(
            appearance_pixel(&tile, Vec2::new(21.0, 10.0))[3] > 0,
            "unmasked neighbouring halo must remain visible"
        );
    }

    #[test]
    fn nested_transformed_q0rg_keeps_appearance_and_erase_mask() {
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![rectangle_path(0.0, 0.0, 10.0, 10.0)],
            fill: Some(Rgba {
                r: 230,
                g: 30,
                b: 20,
                a: 255,
            }),
            stroke: None,
        };
        let mut appearances = std::collections::HashMap::new();
        appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::SoftHalo {
                    radius: 6.0,
                    opacity: 0.8,
                },
                erase_mask: vec![rectangle_path(3.0, 3.0, 7.0, 7.0)],
                material_source: Vec::new(),
                clip_mask: Vec::new(),
                field_transform: crate::transform::Affine::IDENTITY,
                fill_gradient: None,
            },
        );
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "nested appearance".into(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Vector(vector)],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: appearances,
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![
                Q0rg {
                    q0rg_id: 1,
                    name: "stage".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 1,
                        timeline_frame_count: None,
                        name: "instance".into(),
                        explicit_keyframes: Vec::new(),
                        placements: vec![Placement {
                            pivot: None,
                            instance_id: 0,
                            frame: 0,
                            target: Target::Q0rg(2),
                            transform: Transform2D {
                                tx: 20.0,
                                ty: 15.0,
                                sx: 2.0,
                                sy: 2.0,
                                ..Transform2D::IDENTITY
                            },
                            tween: Tween::None,
                            fx: Default::default(),
                        }],
                    }],
                },
                Q0rg {
                    q0rg_id: 2,
                    name: "symbol".into(),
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
                },
            ],
        };

        let frame = rasterize_q0rg_frame(&project, 1, 0, 64, 64, 1, [0, 0, 0, 0]);
        let alpha = |x: u32, y: u32| frame[((y * 64 + x) * 4 + 3) as usize];
        assert_eq!(
            alpha(30, 25),
            0,
            "transformed mask centre must remain erased"
        );
        assert!(alpha(24, 25) > 200, "transformed source must remain opaque");
        assert!(
            alpha(18, 25) > 0,
            "transformed halo must survive q0rg nesting"
        );

        // The export cache must retain alpha and masks at different scales,
        // and a held drawing can safely reuse both of its material tiles.
        let sequence = FrameRasterizer::new(&project);
        for (width, height) in [(64, 64), (80, 92), (64, 64)] {
            assert_eq!(
                sequence.render_scaled(1, 0, width, height, 1, [0; 4]),
                rasterize_q0rg_frame_scaled(&project, 1, 0, width, height, 1, [0; 4]),
            );
        }
        assert_eq!(sequence.cache.appearances.lock().unwrap().entries.len(), 4);
    }

    #[test]
    fn scaled_offscreen_render_maps_the_whole_stage_to_output() {
        use crate::v2::{BitmapAsset, ProjectMeta, Q0rg};

        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "scaled".into(),
                fps: 24,
                stage_width: 2,
                stage_height: 2,
                background_color: Rgba {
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
                name: "stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![placement(0, 1, 0.0, Tween::None)],
                }],
            }],
        };

        let frame = rasterize_q0rg_frame_scaled(&project, 1, 0, 4, 4, 1, [0, 0, 0, 0]);
        assert_eq!(frame.len(), 4 * 4 * 4);
        assert_eq!(&frame[((3 * 4 + 3) * 4)..][..4], &[255, 0, 0, 255]);
    }
    #[test]
    fn hidden_layer_is_omitted_from_runtime_raster_output() {
        use crate::v2::{BitmapAsset, LayerKey, LayerMetadata, ProjectMeta, Q0rg};

        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "hidden layer".into(),
                fps: 24,
                stage_width: 2,
                stage_height: 2,
                background_color: Rgba {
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
                name: "stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: Vec::new(),
                    placements: vec![placement(0, 1, 0.0, Tween::None)],
                }],
            }],
        };

        let visible = rasterize_q0rg_frame(&project, 1, 0, 2, 2, 1, [0, 0, 0, 0]);
        assert_eq!(&visible[..4], &[255, 0, 0, 255]);

        let mut with_fx = project.clone();
        with_fx.meta.stage_width = 16;
        with_fx.meta.stage_height = 16;
        with_fx.q0rgs[0].layers[0].placements[0].transform.tx = 4.0;
        with_fx.q0rgs[0].layers[0].placements[0].transform.ty = 4.0;
        let overlapping = with_fx.q0rgs[0].layers[0].placements[0].clone();
        with_fx.q0rgs[0].layers[0].placements.push(overlapping);
        let fx = &mut with_fx
            .layer_metadata
            .entry(LayerKey::new(1, 1))
            .or_default()
            .fx;
        fx.filters.opacity = 0.5;
        fx.outline = Some(crate::v2::Outline2d {
            width: 2.0,
            color: Rgba {
                r: 0,
                g: 0,
                b: 255,
                a: 255,
            },
        });
        let saved = crate::v2::write(&with_fx).unwrap();
        let restored = crate::v2::parse(&saved).unwrap();
        assert_eq!(restored.layer_metadata, with_fx.layer_metadata);
        for zoom in [1u32, 2] {
            let size = 16 * zoom;
            let pixels = rasterize_q0rg_frame_scaled(&restored, 1, 0, size, size, 1, [0; 4]);
            let pixel = |x, y| &pixels[((y * size + x) * 4) as usize..][..4];
            let edge = 4 * zoom;
            assert_eq!(pixel(edge, edge), &[255, 0, 0, 128]);
            assert_eq!(pixel(edge - 2, edge), &[0, 0, 255, 128]);
            assert_eq!(pixel(edge - 3, edge), &[0, 0, 0, 0]);
        }

        project.layer_metadata.insert(
            LayerKey::new(1, 1),
            LayerMetadata {
                hidden: true,
                ..Default::default()
            },
        );
        let hidden = rasterize_q0rg_frame(&project, 1, 0, 2, 2, 1, [0, 0, 0, 0]);
        assert!(hidden.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0));
    }

    #[test]
    fn outline_covers_antialiased_silhouette_without_tinting_translucent_body() {
        let alpha = [0, 0, 128, 255, 255, 0, 0, 96, 96, 96, 0, 0];
        let width = alpha.len();
        let source: Vec<_> = alpha
            .repeat(3)
            .into_iter()
            .flat_map(|a| [0, 0, 0, a])
            .collect();
        let mut output = vec![255; source.len()];
        let outline = crate::v2::Outline2d {
            width: 2.0,
            color: Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            },
        };
        apply_visual_fx(
            &mut output,
            &source,
            width as u32,
            3,
            PlacementFx::default(),
            Some(outline),
        );
        let pixel = |x: usize| &output[(width + x) * 4..(width + x + 1) * 4];
        assert_eq!(pixel(1), &[255, 0, 0, 255]);
        assert_eq!(pixel(2), &[127, 0, 0, 255]);
        assert_eq!(pixel(3), &[0, 0, 0, 255]);
        assert_eq!(pixel(8), &[159, 159, 159, 255]);
    }

    #[test]
    fn software_raster_uses_shared_rig_pose_for_bound_display_object() {
        let vector = Asset::Vector(crate::v2::VectorAsset {
            asset_id: 1,
            paths: vec![VPath {
                closed: true,
                anchors: vec![
                    Anchor {
                        point: Vec2::new(0.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(5.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(5.0, 5.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(0.0, 5.0),
                        in_handle: None,
                        out_handle: None,
                    },
                ],
            }],
            fill: Some(Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            }),
            stroke: None,
        });
        let rig = Asset::Rig(crate::v2::RigAsset {
            asset_id: 2,
            owner_q0rg_id: 1,
            nodes: vec![crate::v2::RigNode {
                node_id: 1,
                name: "root".into(),
                parent: None,
                rest: Transform2D::IDENTITY,
                length: 5.0,
                binding: Some(crate::v2::RigBinding {
                    instance_id: 1,
                    bind_offset: Affine::IDENTITY,
                }),
            }],
            controls: vec![crate::v2::RigControl {
                control_id: 1,
                name: "move".into(),
                kind: crate::v2::RigControlKind::Position2D,
                target_node: Some(1),
                rest_x: 2.0,
                rest_y: 2.0,
                rest_value: 0.0,
                min_value: -100.0,
                max_value: 100.0,
                public_in_simple: true,
            }],
            constraints: Vec::new(),
            channels: vec![
                crate::v2::RigChannel {
                    property: crate::v2::RigPropertyRef::ControlX(1),
                    keys: vec![
                        crate::v2::RigKey {
                            frame: 0,
                            value: 2.0,
                            easing: crate::v2::Easing::Linear,
                        },
                        crate::v2::RigKey {
                            frame: 1,
                            value: 20.0,
                            easing: crate::v2::Easing::Linear,
                        },
                    ],
                },
                crate::v2::RigChannel {
                    property: crate::v2::RigPropertyRef::ControlY(1),
                    keys: vec![crate::v2::RigKey {
                        frame: 0,
                        value: 2.0,
                        easing: crate::v2::Easing::Linear,
                    }],
                },
            ],
            drivers: Vec::new(),
            poses: Vec::new(),
            deformers: Vec::new(),
            pose_drivers: Vec::new(),
            mirror_pairs: Vec::new(),
            variants: Vec::new(),
        });
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "rig raster".into(),
                fps: 24,
                stage_width: 32,
                stage_height: 16,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![vector, rig],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 2,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![Placement {
                        pivot: None,
                        instance_id: 1,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D::IDENTITY,
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };
        crate::v2::validate(&project).expect("rigged raster fixture validates");

        let bounds = |pixels: &[u8]| {
            let mut xs = Vec::new();
            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                if pixel[3] != 0 {
                    xs.push((index % 32) as u32);
                }
            }
            (*xs.iter().min().unwrap(), *xs.iter().max().unwrap())
        };
        let frame0 = rasterize_q0rg_frame(&project, 1, 0, 32, 16, 1, [0, 0, 0, 0]);
        let frame1 = rasterize_q0rg_frame(&project, 1, 1, 32, 16, 1, [0, 0, 0, 0]);
        let b0 = bounds(&frame0);
        let b1 = bounds(&frame1);
        assert!(b0.0 <= 3 && b0.1 < 10, "frame0 bounds={b0:?}");
        assert!(b1.0 >= 19 && b1.1 >= 24, "frame1 bounds={b1:?}");
        assert_ne!(frame0, frame1, "rig channels must move rendered pixels");

        // Reordering two placements with the same target must not change which
        // logical display object the rig drives. Persistent binding is by
        // instance_id, never by target occurrence.
        let mut identity_project = project.clone();
        identity_project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 2,
                frame: 0,
                target: Target::Asset(1),
                transform: Transform2D {
                    tx: 10.0,
                    ty: 2.0,
                    ..Transform2D::IDENTITY
                },
                tween: Tween::None,
                fx: Default::default(),
            });
        crate::v2::validate(&identity_project).expect("two-instance rig fixture validates");
        let before_reorder = rasterize_q0rg_frame(&identity_project, 1, 1, 32, 16, 1, [0, 0, 0, 0]);
        identity_project.q0rgs[0].layers[0].placements.swap(0, 1);
        crate::v2::validate(&identity_project).expect("reordered fixture validates");
        let after_reorder = rasterize_q0rg_frame(&identity_project, 1, 1, 32, 16, 1, [0, 0, 0, 0]);
        assert_eq!(
            before_reorder, after_reorder,
            "same-target reorder rebound the rig"
        );

        // FX are applied after the resolved rig transform. The glow therefore
        // has to travel with the bound object instead of staying at its rest pose.
        let mut fx_project = project.clone();
        fx_project.q0rgs[0].layers[0].placements[0].fx = crate::v2::PlacementFx {
            glow: Some(crate::v2::GlowFx {
                color: Rgba {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                radius_x: 2.0,
                radius_y: 2.0,
                strength: 1.0,
                quality: 3,
            }),
            ..Default::default()
        };
        let fx0 = rasterize_q0rg_frame(&fx_project, 1, 0, 32, 16, 1, [0, 0, 0, 0]);
        let fx1 = rasterize_q0rg_frame(&fx_project, 1, 1, 32, 16, 1, [0, 0, 0, 0]);
        let fx_b0 = bounds(&fx0);
        let fx_b1 = bounds(&fx1);
        assert!(fx_b0.1 < 12, "frame0 glow drifted: {fx_b0:?}");
        assert!(
            fx_b1.0 >= 16 && fx_b1.1 >= 24,
            "frame1 glow did not follow rig: {fx_b1:?}"
        );

        // The same rig must compose under a parent q0rg transform rather than
        // treating its solved world transform as stage-global.
        let mut nested = project.clone();
        if let Asset::Rig(rig) = &mut nested.assets[1] {
            rig.owner_q0rg_id = 2;
        }
        nested.q0rgs[0].q0rg_id = 2;
        nested.q0rgs[0].name = "rigged child".into();
        nested.q0rgs.insert(
            0,
            Q0rg {
                q0rg_id: 1,
                name: "stage".into(),
                frame_count: 2,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "child instance".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![Placement {
                        pivot: None,
                        instance_id: 0,
                        frame: 0,
                        target: Target::Q0rg(2),
                        transform: Transform2D {
                            tx: 5.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            },
        );
        nested.meta.entry_q0rg_id = 1;
        crate::v2::validate(&nested).expect("nested rig fixture validates");
        let nested_frame = rasterize_q0rg_frame(&nested, 1, 1, 32, 16, 1, [0, 0, 0, 0]);
        let nested_bounds = bounds(&nested_frame);
        assert!(
            nested_bounds.0 >= 24 && nested_bounds.1 >= 29,
            "parent transform did not compose with child rig: {nested_bounds:?}"
        );
    }
    /// Effected placements render into small tiles; the pixels must match
    /// rendering each one across the whole frame.
    #[test]
    fn effected_placements_render_the_same_in_tiles_as_across_the_frame() {
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| VPath {
            anchors: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .into_iter()
                .map(|(x, y)| Anchor {
                    point: Vec2::new(x, y),
                    in_handle: None,
                    out_handle: None,
                })
                .collect(),
            closed: true,
        };
        let modes = [
            BlendMode::Normal,
            BlendMode::Add,
            BlendMode::Screen,
            BlendMode::Multiply,
        ];
        let placements = (0..48u16)
            .map(|index| {
                let i = f32::from(index);
                Placement {
                    pivot: None,
                    instance_id: u32::from(index),
                    frame: 0,
                    target: Target::Asset(1),
                    transform: Transform2D {
                        // Some sit across the stage edges.
                        tx: -20.0 + (i * 37.0) % 440.0,
                        ty: -15.0 + (i * 53.0) % 330.0,
                        rotation: i * 0.3,
                        sx: 0.5 + (i % 5.0) * 0.4,
                        sy: 0.5 + (i % 3.0) * 0.5,
                        ..Transform2D::IDENTITY
                    },
                    tween: Tween::None,
                    fx: PlacementFx {
                        opacity: 0.3 + (i % 7.0) * 0.1,
                        tint: Some(crate::v2::TintFx {
                            color: Rgba {
                                r: (index * 40 % 256) as u8,
                                g: 200,
                                b: (index * 90 % 256) as u8,
                                a: 255,
                            },
                            amount: 0.8,
                        }),
                        blend_mode: modes[usize::from(index) % modes.len()],
                        glow: (index % 4 == 0).then_some(crate::v2::GlowFx {
                            color: Rgba {
                                r: 255,
                                g: 230,
                                b: 80,
                                a: 255,
                            },
                            radius_x: 6.0,
                            radius_y: 6.0,
                            strength: 1.0,
                            quality: 2,
                        }),
                        shadow: (index % 5 == 0).then_some(crate::v2::DropShadowFx {
                            quality: 3,
                            color: Rgba {
                                r: 0,
                                g: 0,
                                b: 0,
                                a: 200,
                            },
                            blur_radius: 4.0,
                            offset_x: 6.0,
                            offset_y: -5.0,
                            strength: 1.0,
                        }),
                        ..Default::default()
                    },
                }
            })
            .collect::<Vec<_>>();
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "tiles".to_string(),
                fps: 24,
                stage_width: 400,
                stage_height: 300,
                background_color: Rgba {
                    r: 30,
                    g: 40,
                    b: 60,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Vector(VectorAsset {
                asset_id: 1,
                paths: vec![rect(-12.0, -8.0, 12.0, 8.0)],
                fill: Some(Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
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
                name: "Stage".to_string(),
                frame_count: 1,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Particles".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements,
                }],
            }],
        };
        let background = [30, 40, 60, 255];
        let tiled = rasterize_q0rg_frame(&project, 1, 0, 400, 300, 2, background);
        // Overrides for a timeline that does not exist change nothing drawn
        // but make every placement take the whole-frame path.
        let mut unrelated = crate::rig::RigRuntimeOverrides::new();
        unrelated.insert(999, Vec::new());
        let whole = rasterize_q0rg_frame_with_rig_overrides(
            &project, 1, 0, 400, 300, 2, background, &unrelated,
        );
        assert_eq!(tiled.len(), whole.len());
        let differing = tiled
            .as_chunks::<4>()
            .0
            .iter()
            .zip(whole.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(differing, 0, "{differing} pixels differ");
    }
    /// Lights reveal what is under the light layer and leave layers above
    /// it as drawn.
    #[test]
    fn lights_shine_on_layers_under_the_light_layer_only() {
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| VPath {
            anchors: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .into_iter()
                .map(|(x, y)| Anchor {
                    point: Vec2::new(x, y),
                    in_handle: None,
                    out_handle: None,
                })
                .collect(),
            closed: true,
        };
        let filled = |asset_id: u16, path: VPath, rgb: [u8; 3]| {
            Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![path],
                fill: Some(Rgba {
                    r: rgb[0],
                    g: rgb[1],
                    b: rgb[2],
                    a: 255,
                }),
                stroke: None,
            })
        };
        let at_origin = |asset: u16| Placement {
            pivot: None,
            instance_id: u32::from(asset),
            frame: 0,
            target: Target::Asset(asset),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        };
        let layer = |layer_id: u16, placements: Vec<Placement>| Layer {
            layer_id,
            timeline_frame_count: None,
            name: format!("layer {layer_id}"),
            explicit_keyframes: Vec::new(),
            placements,
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "lights".to_string(),
                fps: 24,
                stage_width: 200,
                stage_height: 100,
                background_color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                filled(1, rect(0.0, 0.0, 200.0, 100.0), [200, 160, 80]),
                filled(2, rect(180.0, 0.0, 200.0, 20.0), [255, 0, 0]),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count: 1,
                script: String::new(),
                layers: vec![
                    layer(1, vec![at_origin(1)]),
                    layer(2, Vec::new()),
                    layer(3, vec![at_origin(2)]),
                ],
            }],
        };
        let setup = project.runtime.lighting.setup_mut(1);
        setup.layer_id = Some(2);
        setup.darkness = 1.0;
        setup.ambient = Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        };
        let mut lamp = crate::lighting::Light::new(1, [50.0, 50.0]);
        lamp.color = Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
        lamp.radius = 40.0;
        lamp.softness = 0.3;
        lamp.glow = 0.0;
        setup.lights.push(lamp);
        let frame = rasterize_q0rg_frame(&project, 1, 0, 200, 100, 1, [0, 0, 0, 255]);
        let pixel = |x: usize, y: usize| {
            let index = (y * 200 + x) * 4;
            [frame[index], frame[index + 1], frame[index + 2]]
        };
        assert_eq!(
            pixel(50, 50),
            [200, 160, 80],
            "the lamp shows the art as drawn"
        );
        assert_eq!(pixel(150, 80), [0, 0, 0], "darkness hides the rest");
        assert_eq!(pixel(190, 10), [255, 0, 0], "the layer above stays unlit");

        // Hiding the light layer turns the lights off.
        project.layer_metadata.insert(
            crate::v2::LayerKey::new(1, 2),
            crate::v2::LayerMetadata {
                hidden: true,
                ..Default::default()
            },
        );
        let off = rasterize_q0rg_frame(&project, 1, 0, 200, 100, 1, [0, 0, 0, 255]);
        let index = (80 * 200 + 150) * 4;
        assert_eq!(&off[index..index + 3], &[200, 160, 80]);
    }

    #[test]
    fn a_hidden_mask_stops_masking_instead_of_hiding_what_it_masks() {
        let square = |id: u16, min: f32, max: f32, rgba: [u8; 4]| {
            Asset::Vector(crate::v2::VectorAsset {
                asset_id: id,
                paths: vec![VPath {
                    anchors: [(min, min), (max, min), (max, max), (min, max)]
                        .into_iter()
                        .map(|(x, y)| Anchor {
                            point: Vec2::new(x, y),
                            in_handle: None,
                            out_handle: None,
                        })
                        .collect(),
                    closed: true,
                }],
                fill: Some(Rgba {
                    r: rgba[0],
                    g: rgba[1],
                    b: rgba[2],
                    a: rgba[3],
                }),
                stroke: None,
            })
        };
        let layer = |layer_id: u16, asset_id: u16| Layer {
            layer_id,
            timeline_frame_count: None,
            name: format!("layer {layer_id}"),
            explicit_keyframes: Vec::new(),
            placements: vec![Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(asset_id),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            }],
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "mask".into(),
                fps: 24,
                stage_width: 40,
                stage_height: 40,
                background_color: Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                square(1, 0.0, 40.0, [220, 20, 20, 255]),
                square(2, 10.0, 20.0, [0, 0, 255, 255]),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![layer(1, 1), layer(2, 2)],
            }],
        };
        project.layer_metadata.insert(
            crate::v2::LayerKey::new(1, 1),
            crate::v2::LayerMetadata {
                mask_layer_id: Some(2),
                ..Default::default()
            },
        );
        project.layer_metadata.insert(
            crate::v2::LayerKey::new(1, 2),
            crate::v2::LayerMetadata {
                kind: crate::v2::LayerKind::Mask,
                ..Default::default()
            },
        );
        let pixel = |frame: &[u8], x: usize, y: usize| {
            let at = (y * 40 + x) * 4;
            [frame[at], frame[at + 1], frame[at + 2]]
        };
        let masked = rasterize_q0rg_frame(&project, 1, 0, 40, 40, 1, [255, 255, 255, 255]);
        assert_eq!(pixel(&masked, 15, 15), [220, 20, 20], "inside the mask");
        assert_eq!(
            pixel(&masked, 4, 4),
            [255, 255, 255],
            "cut away outside the mask"
        );

        project
            .layer_metadata
            .get_mut(&crate::v2::LayerKey::new(1, 2))
            .unwrap()
            .hidden = true;
        let unmasked = rasterize_q0rg_frame(&project, 1, 0, 40, 40, 1, [255, 255, 255, 255]);
        assert_eq!(
            pixel(&unmasked, 4, 4),
            [220, 20, 20],
            "a hidden mask cuts nothing"
        );
        assert_eq!(pixel(&unmasked, 15, 15), [220, 20, 20]);
    }
}
