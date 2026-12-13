//! Editor-only range selection. Every reference retains its own frame, so
//! editing a range never materializes all its objects onto the playhead.
use std::collections::{BTreeMap, BTreeSet};

use egui::{
    pos2, Color32, Context, CursorIcon, Painter, PointerButton, Pos2, Rect, Response, Shape, Stroke,
};
use geo::{Area as GeoArea, BoundingRect, Coord, Intersects, LineString};
use q0s_format::transform::Affine;
use q0s_format::v2::{
    Asset, Placement, ProjectV2, Stroke as VStroke, Target, Transform2D, Vec2, VectorAsset,
};

use crate::app::{Action, EditorApp};
use crate::cursors::CursorKind;
use crate::render::{PlacementBoundsCache, StageView};
use crate::state::{
    ClipboardPayload, GroupTransformOperation, PlacementRef, RawVectorClipboard, Selection,
    Session, TimelineSelection, Tool, ToolState, TransformPivot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameRef {
    pub reference: PlacementRef,
    pub frame: u16,
}

/// Active partial marquee/lasso clip over raw vector placements in Edit frames.
/// While present, overlays and bounds reflect only the clipped portion inside
/// `rect` / `clip_region`, and the first edit (drag, scale, rotate, flip,
/// delete, duplicate, recolor) cuts the raw geometry per frame before acting.
#[derive(Debug, Clone)]
pub(crate) struct FrameEditClip {
    pub rect: (f32, f32, f32, f32),
    pub clip_region: Option<geo::MultiPolygon<f64>>,
    pub raw_refs: Vec<FrameRef>,
}

#[derive(Debug, Clone)]
pub(crate) struct Pose {
    reference: FrameRef,
    transform: Transform2D,
    raw_asset: Option<u16>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawSnapshot {
    asset: VectorAsset,
    #[cfg(feature = "appearance-mask-eraser")]
    appearance: Option<q0s_format::v2::VectorAppearance>,
}

#[derive(Debug, Clone)]
pub(crate) enum Gesture {
    Pivot,
    Marquee {
        start: Vec2,
        cursor: Vec2,
        base: Vec<FrameRef>,
    },
    Lasso {
        points: Vec<Vec2>,
        base: Vec<FrameRef>,
    },
    Transform {
        operation: GroupTransformOperation,
        pivot: Vec2,
        poses: Vec<Pose>,
        raw: Vec<RawSnapshot>,
        single_oriented: bool,
    },
}

pub(crate) fn is_transforming(app: &EditorApp) -> bool {
    matches!(
        app.session.frame_edit_gesture,
        Some(Gesture::Transform { .. })
    )
}

pub(crate) fn is_rotating(app: &EditorApp) -> bool {
    matches!(
        app.session.frame_edit_gesture,
        Some(Gesture::Transform {
            operation: GroupTransformOperation::Rotate { .. },
            ..
        })
    )
}

pub(crate) fn held_transform_hit(app: &EditorApp) -> Option<crate::tools::TransformHit> {
    match &app.session.frame_edit_gesture {
        Some(Gesture::Transform {
            operation: GroupTransformOperation::Scale { handle, .. },
            ..
        }) => Some(crate::tools::TransformHit::Scale(*handle)),
        Some(Gesture::Transform {
            operation: GroupTransformOperation::Skew { edge, .. },
            ..
        }) => Some(crate::tools::TransformHit::Skew(*edge)),
        _ => None,
    }
}

/// Whether `frame_edit` owns the selection overlay for the current tool.
/// Drawing tools and Subselect keep their own normal overlays.
pub(crate) fn owns_selection_overlay(app: &EditorApp) -> bool {
    app.session.onion.edit_frames && matches!(app.session.current_tool, Tool::Select | Tool::Lasso)
}

/// Collects every `PlacementRef` referenced by any selection variant (including
/// raw vector selections like `Paths`, `RawParts`, `RawArea`, `StrokeSegment`).
fn placement_refs_from_selection(project: &ProjectV2, selection: &Selection) -> Vec<PlacementRef> {
    let mut refs = crate::selection_edit::selected_object_refs(project, selection);
    let mut push = |r: PlacementRef| {
        if !refs.contains(&r) {
            refs.push(r);
        }
    };
    match selection {
        Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx,
            ..
        } => push(PlacementRef {
            q0rg_id: *q0rg_id,
            layer_id: *layer_id,
            placement_idx: *placement_idx,
        }),
        Selection::Paths(items) => {
            for p in items {
                push(PlacementRef {
                    q0rg_id: p.q0rg_id,
                    layer_id: p.layer_id,
                    placement_idx: p.placement_idx,
                });
            }
        }
        Selection::StrokeSegment(seg) => push(PlacementRef {
            q0rg_id: seg.path.q0rg_id,
            layer_id: seg.path.layer_id,
            placement_idx: seg.path.placement_idx,
        }),
        Selection::RawParts {
            fills,
            strokes,
            stroke_segments,
            ..
        } => {
            for p in fills
                .iter()
                .chain(strokes.iter())
                .chain(stroke_segments.iter().map(|s| &s.path))
            {
                push(PlacementRef {
                    q0rg_id: p.q0rg_id,
                    layer_id: p.layer_id,
                    placement_idx: p.placement_idx,
                });
            }
        }
        Selection::Mixed { paths, .. } => {
            for p in paths {
                push(PlacementRef {
                    q0rg_id: p.q0rg_id,
                    layer_id: p.layer_id,
                    placement_idx: p.placement_idx,
                });
            }
        }
        Selection::RawArea { placements, .. } => {
            for r in placements {
                push(*r);
            }
        }
        Selection::PathPoints { path, .. } => push(PlacementRef {
            q0rg_id: path.q0rg_id,
            layer_id: path.layer_id,
            placement_idx: path.placement_idx,
        }),
        _ => {}
    }
    refs
}

pub(crate) fn enable(app: &mut EditorApp) {
    if !crate::text_tool::finish_edit(app) {
        return;
    }
    app.session.onion.enabled = false;
    app.session.onion.edit_frames = true;
    app.session.playing = false;
    app.session.current_tool = Tool::Select;
    app.session.tool_state = ToolState::Idle;
    app.session.frame_edit_gesture = None;
    app.session.frame_edit_clip = None;
    let _ = app.refresh_audio_playback();
    if let Some(selection) = app.session.timeline_selection {
        let first = selection.anchor_frame.min(selection.focus_frame);
        let last = selection.anchor_frame.max(selection.focus_frame);
        let frame = app.session.timeline_frame();
        app.session.onion.before = frame.saturating_sub(first);
        app.session.onion.after = last.saturating_sub(frame);
    }
    if let Some((q, cells)) = &app.session.timeline_cell_selection {
        if *q == app.session.current_q0rg_id {
            if let (Some(first), Some(last)) = (
                cells.iter().map(|(_, f)| *f).min(),
                cells.iter().map(|(_, f)| *f).max(),
            ) {
                app.session.onion.before = app.session.current_frame.saturating_sub(first);
                app.session.onion.after = last.saturating_sub(app.session.current_frame);
                if let Some(q0rg) = app
                    .state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q0rg| q0rg.q0rg_id == *q)
                {
                    let layers: Vec<_> = q0rg
                        .layers
                        .iter()
                        .filter(|l| cells.iter().any(|(id, _)| *id == l.layer_id))
                        .collect();
                    if let (Some(a), Some(b)) = (layers.first(), layers.last()) {
                        app.session.timeline_selection = Some(TimelineSelection {
                            anchor_layer_id: a.layer_id,
                            anchor_frame: first,
                            focus_layer_id: b.layer_id,
                            focus_frame: last,
                        });
                    }
                }
            }
        }
    }
    let selected = placement_refs_from_selection(&app.state.project, &app.session.selection);
    app.session.frame_edit_selection = candidates(app)
        .into_iter()
        .filter(|r| selected.contains(&r.reference))
        .collect();
    sync_selection(app);
}

pub(crate) fn disable(app: &mut EditorApp) {
    app.session.onion.edit_frames = false;
    app.session.frame_edit_gesture = None;
    app.session.frame_edit_selection.clear();
    app.session.frame_edit_clip = None;
    app.session.group_frame_drag = None;
    app.session.group_frame_live = None;
    app.session
        .clear_inactive_frame_selection(&app.state.project);
}

pub(crate) fn select_all(app: &mut EditorApp) {
    app.session.frame_edit_clip = None;
    app.session.frame_edit_selection = candidates(app);
    sync_selection(app);
}

fn samples(project: &ProjectV2, session: &Session) -> BTreeMap<u16, Vec<u16>> {
    let mut result = BTreeMap::new();
    let Some(q) = project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == session.current_q0rg_id)
    else {
        return result;
    };
    let frame = session.current_frame;
    let first = frame.saturating_sub(session.onion.before);
    let last = frame
        .saturating_add(session.onion.after)
        .min(q.frame_count.saturating_sub(1));
    let sparse = session
        .timeline_cell_selection
        .as_ref()
        .filter(|(id, cells)| *id == q.q0rg_id && !cells.is_empty());
    let selected_rows = session
        .timeline_selection
        .filter(|_| sparse.is_none() && !session.onion.all_unlocked_layers)
        .and_then(|s| {
            let a = q
                .layers
                .iter()
                .position(|l| l.layer_id == s.anchor_layer_id)?;
            let b = q
                .layers
                .iter()
                .position(|l| l.layer_id == s.focus_layer_id)?;
            Some(a.min(b)..=a.max(b))
        });
    for (index, layer) in q.layers.iter().enumerate() {
        if project.layer_is_folder(q.q0rg_id, layer.layer_id)
            || project.layer_is_locked(q.q0rg_id, layer.layer_id)
            || !project.layer_is_visible(q.q0rg_id, layer.layer_id)
            || selected_rows
                .as_ref()
                .is_some_and(|rows| !rows.contains(&index))
            || (sparse.is_none()
                && selected_rows.is_none()
                && !session.onion.all_unlocked_layers
                && layer.layer_id != session.current_layer_id)
        {
            continue;
        }
        if let Some((selected_q, cells)) = &session.timeline_cell_selection {
            if *selected_q == q.q0rg_id && !cells.is_empty() {
                let keys: BTreeSet<_> = cells
                    .iter()
                    .filter(|(l, _)| session.onion.all_unlocked_layers || *l == layer.layer_id)
                    .map(|(_, f)| *f)
                    .filter(|f| *f >= first && *f <= last)
                    .collect();
                if !keys.is_empty() {
                    result.insert(layer.layer_id, keys.into_iter().collect());
                }
                continue;
            }
        }
        let mut keys: Vec<_> = layer
            .keyframe_frames()
            .into_iter()
            .filter(|f| *f >= first && *f <= last)
            .collect();
        // A held cell at the left boundary is shown once. On first edit it is
        // baked there, preserving the key before the chosen range.
        if !keys.contains(&first) {
            keys.insert(0, first);
        }
        result.insert(layer.layer_id, keys);
    }
    result
}

pub(crate) fn preview_layers(app: &EditorApp) -> BTreeMap<u16, BTreeSet<u16>> {
    let mut result: BTreeMap<u16, BTreeSet<u16>> = BTreeMap::new();
    let Some(q) = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == app.session.current_q0rg_id)
    else {
        return result;
    };
    for (layer_id, frames) in samples(&app.state.project, &app.session) {
        let Some(layer) = q.layers.iter().find(|l| l.layer_id == layer_id) else {
            continue;
        };
        let timeline = q0s_format::raster::LayerTimeline::new(layer);
        let current = q0s_format::raster::active_placement_states_with(
            layer,
            app.session.current_frame,
            &timeline,
        );
        for sample in frames {
            let active = q0s_format::raster::active_placement_states_with(layer, sample, &timeline);
            if !active.is_empty()
                && !active.iter().all(|a| {
                    current
                        .iter()
                        .any(|b| a.index == b.index && a.transform == b.transform)
                })
            {
                result.entry(sample).or_default().insert(layer_id);
            }
        }
    }
    result
}

fn candidates_for(project: &ProjectV2, session: &Session) -> Vec<FrameRef> {
    let mut result = Vec::new();
    let Some(q) = project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == session.current_q0rg_id)
    else {
        return result;
    };
    for (layer_id, frames) in samples(project, session) {
        let Some(layer) = q.layers.iter().find(|l| l.layer_id == layer_id) else {
            continue;
        };
        let timeline = q0s_format::raster::LayerTimeline::new(layer);
        let mut seen = BTreeSet::new();
        for frame in frames {
            for active in q0s_format::raster::active_placement_states_with(layer, frame, &timeline)
            {
                let reference = PlacementRef {
                    q0rg_id: q.q0rg_id,
                    layer_id,
                    placement_idx: active.index,
                };
                if seen.insert(active.index) {
                    result.push(FrameRef { reference, frame });
                }
            }
        }
    }
    result
}

fn candidates(app: &EditorApp) -> Vec<FrameRef> {
    candidates_for(&app.state.project, &app.session)
}

pub(crate) fn refresh_session(session: &mut Session, project: &ProjectV2) {
    if session.frame_edit_gesture.is_some() {
        return;
    }
    if session.current_tool == Tool::Subselect
        && matches!(
            session.selection,
            Selection::SubselectPoints { .. } | Selection::Path { .. }
        )
    {
        return;
    }
    let refs = placement_refs_from_selection(project, &session.selection);
    if refs.is_empty() {
        session.frame_edit_selection.clear();
        session.frame_edit_clip = None;
        return;
    }
    let previous = session.frame_edit_selection.clone();
    let available = candidates_for(project, session);
    let mut kept = Vec::new();
    for r in &refs {
        if let Some(found) = previous
            .iter()
            .find(|old| old.reference == *r && available.iter().any(|c| c.reference == *r))
            .copied()
            .or_else(|| available.iter().find(|c| c.reference == *r).copied())
        {
            if !kept.contains(&found) {
                kept.push(found);
            }
        }
    }
    session.frame_edit_selection = kept;
    if let Some(clip) = &mut session.frame_edit_clip {
        clip.raw_refs
            .retain(|r| session.frame_edit_selection.contains(r));
        if clip.raw_refs.is_empty() {
            session.frame_edit_clip = None;
        }
    }
    if !refs.is_empty() {
        let selected: Vec<_> = session
            .frame_edit_selection
            .iter()
            .map(|r| r.reference)
            .collect();
        session.selection = match selected.as_slice() {
            [] => Selection::None,
            [r] => Selection::Placement {
                q0rg_id: r.q0rg_id,
                layer_id: r.layer_id,
                placement_idx: r.placement_idx,
            },
            _ => Selection::Multi(selected),
        };
    }
}

/// Syncs `frame_edit_selection` right after Paste (or any command that sets
/// `app.session.selection` to freshly created placements on `current_frame`).
pub(crate) fn sync_from_current_selection(app: &mut EditorApp) {
    if !app.session.onion.edit_frames {
        return;
    }
    let refs = placement_refs_from_selection(&app.state.project, &app.session.selection);
    let frame = app.session.current_frame;
    app.session.frame_edit_clip = None;
    app.session.frame_edit_selection = refs
        .into_iter()
        .map(|reference| FrameRef { reference, frame })
        .collect();
    sync_selection(app);
}

/// Returns `Some(frame)` if every selected item in Edit frames lives on the
/// same single frame, or `None` if empty or spanning multiple frames.
pub(crate) fn single_selected_frame(app: &mut EditorApp) -> Option<u16> {
    refresh_session(&mut app.session, &app.state.project);
    let first = app.session.frame_edit_selection.first()?.frame;
    app.session
        .frame_edit_selection
        .iter()
        .all(|r| r.frame == first)
        .then_some(first)
}

fn is_raw_placement(project: &ProjectV2, reference: PlacementRef) -> bool {
    project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == reference.q0rg_id)
        .and_then(|q| q.layers.iter().find(|l| l.layer_id == reference.layer_id))
        .and_then(|l| l.placements.get(reference.placement_idx))
        .is_some_and(|p| crate::tools::is_raw_graphics_placement(project, p))
}

/// Returns the sole selected display (non-raw) placement, which uses an exact
/// oriented transform box and its own `placement.pivot` just like normal mode.
fn single_display_placement(app: &EditorApp) -> Option<FrameRef> {
    let [only] = app.session.frame_edit_selection.as_slice() else {
        return None;
    };
    (!is_raw_placement(&app.state.project, only.reference)).then_some(*only)
}

fn placement(app: &EditorApp, reference: FrameRef) -> Option<Placement> {
    let r = reference.reference;
    let layer = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == r.q0rg_id)?
        .layers
        .iter()
        .find(|l| l.layer_id == r.layer_id)?;
    let mut p = layer.placements.get(r.placement_idx)?.clone();
    if let Some((transform, _)) = crate::tools::placement_transform_for_edit(
        &app.state.project,
        r.q0rg_id,
        r.layer_id,
        r.placement_idx,
        reference.frame,
    ) {
        p.transform = transform;
    }
    if let Some(active) = q0s_format::raster::active_placement_states_at(layer, reference.frame)
        .into_iter()
        .find(|a| a.index == r.placement_idx)
    {
        p.fx = active.fx;
    }
    Some(p)
}

type Bounds = (f32, f32, f32, f32);

fn bounds_for(app: &EditorApp, r: FrameRef, cache: &mut PlacementBoundsCache) -> Option<Bounds> {
    let project = &app.state.project;
    let placed = placement(app, r)?;
    let layer = cache.layer(project, r.reference.q0rg_id, r.reference.layer_id)?;
    match crate::render::placement_shown_frame(
        project,
        r.reference.q0rg_id,
        layer,
        r.reference.placement_idx,
        r.frame,
    ) {
        Some(shown) => cache.placement_frame_bbox(project, &placed, shown),
        None => cache.placement_bbox(project, &placed),
    }
}

fn selection_boxes(app: &mut EditorApp) -> Vec<(FrameRef, Bounds)> {
    let revision = (
        app.active_project_tab_id().unwrap_or(0),
        app.state.render_revision(),
    );
    let mut cache = app
        .textures
        .take_placement_bounds_cache(&app.state.project, revision);
    let clip = app.session.frame_edit_clip.clone();
    let boxes = app
        .session
        .frame_edit_selection
        .iter()
        .filter_map(|r| {
            if let Some(clip) = clip.as_ref().filter(|c| c.raw_refs.contains(r)) {
                if let Some((clipped, _)) = crate::tools::raw_placement_clipped_bounds(
                    &app.state.project,
                    r.reference,
                    clip.rect,
                    clip.clip_region.as_ref(),
                ) {
                    return Some((*r, clipped));
                }
            }
            Some((*r, bounds_for(app, *r, &mut cache)?))
        })
        .collect();
    app.textures.store_placement_bounds_cache(cache, revision);
    boxes
}

fn combined_bounds(boxes: impl IntoIterator<Item = Bounds>) -> Option<Bounds> {
    boxes
        .into_iter()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
}

fn selected_bounds(app: &mut EditorApp) -> Option<Bounds> {
    combined_bounds(selection_boxes(app).into_iter().map(|(_, b)| b))
}

fn point_in_bounds(p: Vec2, b: Bounds) -> bool {
    p.x >= b.0 && p.x <= b.2 && p.y >= b.1 && p.y <= b.3
}

fn point_in_clip(p: Vec2, clip: &FrameEditClip) -> bool {
    if let Some(region) = &clip.clip_region {
        use geo::Contains;
        region.contains(&geo::Point::new(f64::from(p.x), f64::from(p.y)))
    } else {
        point_in_bounds(p, clip.rect)
    }
}

fn sync_selection(app: &mut EditorApp) {
    let refs: Vec<_> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.reference)
        .collect();
    app.session.selection = match refs.as_slice() {
        [] => Selection::None,
        [r] => Selection::Placement {
            q0rg_id: r.q0rg_id,
            layer_id: r.layer_id,
            placement_idx: r.placement_idx,
        },
        _ => Selection::Multi(refs),
    };
}

pub(crate) fn frame_for(app: &EditorApp, reference: PlacementRef) -> u16 {
    if app.session.onion.edit_frames {
        app.session
            .frame_edit_selection
            .iter()
            .find(|r| r.reference == reference)
            .map(|r| r.frame)
            .unwrap_or_else(|| {
                app.state
                    .project
                    .q0rgs
                    .iter()
                    .find(|q| q.q0rg_id == reference.q0rg_id)
                    .and_then(|q| q.layers.iter().find(|l| l.layer_id == reference.layer_id))
                    .and_then(|l| l.placements.get(reference.placement_idx))
                    .map(|p| {
                        p.frame.max(
                            app.session
                                .current_frame
                                .saturating_sub(app.session.onion.before),
                        )
                    })
                    .unwrap_or(app.session.current_frame)
            })
    } else {
        app.session.current_frame
    }
}

pub(crate) fn set_transform_at_frame(
    app: &mut EditorApp,
    reference: PlacementRef,
    frame: u16,
    transform: Transform2D,
) -> bool {
    let saved = app.session.current_frame;
    app.session.current_frame = frame;
    let changed = crate::tools::set_placement_transform_for_edit(
        app,
        reference.q0rg_id,
        reference.layer_id,
        reference.placement_idx,
        transform,
    );
    app.session.current_frame = saved;
    changed
}

pub(crate) fn remap(app: &mut EditorApp, original: &[PlacementRef], mapped: &[PlacementRef]) {
    for r in &mut app.session.frame_edit_selection {
        if let Some(index) = original.iter().position(|old| *old == r.reference) {
            r.reference = mapped[index];
        }
    }
    if let Some(clip) = &mut app.session.frame_edit_clip {
        for r in &mut clip.raw_refs {
            if let Some(index) = original.iter().position(|old| *old == r.reference) {
                r.reference = mapped[index];
            }
        }
    }
    sync_selection(app);
}

pub(crate) fn materialize_refs(
    project: &mut ProjectV2,
    refs: &[PlacementRef],
    frames: &[u16],
) -> Option<Vec<PlacementRef>> {
    let mut mappings = BTreeMap::new();
    for (r, frame) in refs.iter().zip(frames) {
        let key = (r.q0rg_id, r.layer_id, *frame);
        if let std::collections::btree_map::Entry::Vacant(e) = mappings.entry(key) {
            e.insert(crate::tools::materialize_layer_keyframe_for_edit(
                project, key.0, key.1, key.2,
            )?);
        }
    }
    refs.iter()
        .zip(frames)
        .map(|(r, frame)| {
            Some(PlacementRef {
                placement_idx: *mappings
                    .get(&(r.q0rg_id, r.layer_id, *frame))?
                    .get(&r.placement_idx)?,
                ..*r
            })
        })
        .collect()
}

fn pick(app: &mut EditorApp, p: Vec2, scale: f32) -> Option<FrameRef> {
    let mut refs = candidates(app);
    refs.sort_by_key(|r| {
        (
            r.frame == app.session.current_frame,
            r.frame,
            app.state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == r.reference.q0rg_id)
                .and_then(|q| {
                    q.layers
                        .iter()
                        .position(|l| l.layer_id == r.reference.layer_id)
                })
                .unwrap_or(0),
            r.reference.placement_idx,
        )
    });
    let slop = crate::tools::frame_range_hit_slop(scale);
    hits_in_region(app, refs, (p.x - slop, p.y - slop, p.x + slop, p.y + slop)).next_back()
}

fn hits_in_region(
    app: &mut EditorApp,
    refs: Vec<FrameRef>,
    rect: Bounds,
) -> impl DoubleEndedIterator<Item = FrameRef> + use<> {
    let poses: Vec<_> = refs.iter().map(|r| (r.reference, r.frame)).collect();
    let revision = (
        app.active_project_tab_id().unwrap_or(0),
        app.state.render_revision(),
    );
    let hits = crate::render::frame_region_hits(
        &app.state.project,
        app.session.current_q0rg_id,
        &poses,
        rect,
        &mut app.textures,
        revision,
    );
    refs.into_iter()
        .zip(hits)
        .filter_map(|(r, hit)| hit.then_some(r))
}

fn hits_in_lasso(app: &mut EditorApp, points: &[Vec2]) -> Vec<FrameRef> {
    if points.len() < 3 {
        return Vec::new();
    }
    let region = crate::tools::selection_clip_polygon((0.0, 0.0, 0.0, 0.0), Some(points));
    if region.unsigned_area() < 1.0 {
        return Vec::new();
    }
    let Some(bounds) = region.bounding_rect() else {
        return Vec::new();
    };
    let rect = (
        bounds.min().x as f32,
        bounds.min().y as f32,
        bounds.max().x as f32,
        bounds.max().y as f32,
    );
    let refs = candidates(app);
    let aabb_hits: Vec<FrameRef> = hits_in_region(app, refs, rect).collect();
    if aabb_hits.is_empty() {
        return Vec::new();
    }
    let revision = (
        app.active_project_tab_id().unwrap_or(0),
        app.state.render_revision(),
    );
    let mut cache = app
        .textures
        .take_placement_bounds_cache(&app.state.project, revision);
    let mut selected = Vec::new();
    for r in aabb_hits {
        let matched = placement(app, r).is_some_and(|placed| {
            let affine = Affine::from_transform(placed.transform);
            if let Target::Asset(id) = placed.target {
                if let Some(Asset::Vector(vector)) =
                    app.state.project.assets.iter().find(|a| a.id() == id)
                {
                    let touches_path = vector.paths.iter().any(|path| {
                        let pts = crate::render::flatten_path(path);
                        if pts.is_empty() {
                            return false;
                        }
                        let coords: Vec<Coord<f64>> = pts
                            .iter()
                            .map(|pt| {
                                let w = affine.apply(*pt);
                                Coord {
                                    x: f64::from(w.x),
                                    y: f64::from(w.y),
                                }
                            })
                            .collect();
                        if coords.len() == 1 {
                            return region.intersects(&geo::Point(coords[0]));
                        }
                        if path.closed && vector.fill.is_some() && coords.len() >= 3 {
                            let mut ring = coords.clone();
                            if ring.first() != ring.last() {
                                ring.push(ring[0]);
                            }
                            let poly = geo::Polygon::new(LineString::from(ring), Vec::new());
                            if region.intersects(&poly) {
                                return true;
                            }
                        }
                        region.intersects(&LineString::from(coords))
                    });
                    if touches_path {
                        return true;
                    }
                    return false;
                }
            }
            bounds_for(app, r, &mut cache)
                .is_some_and(|bbox| region.intersects(&crate::tools::rect_polygon(bbox)))
        });
        if matched {
            selected.push(r);
        }
    }
    app.textures.store_placement_bounds_cache(cache, revision);
    selected
}

/// Applies a marquee or lasso hit set to `frame_edit_selection`, tracking
/// partial raw-vector cuts in `frame_edit_clip` so only the portion inside
/// the selection region is highlighted, bounded, and cut on first edit.
fn finalize_region_selection(
    app: &mut EditorApp,
    base: Vec<FrameRef>,
    hits: Vec<FrameRef>,
    rect: Bounds,
    clip_region: Option<geo::MultiPolygon<f64>>,
) {
    let had_base = !base.is_empty();
    let mut selected = base;
    let mut partial_raw = Vec::new();
    let mut whole_raw = Vec::new();
    for r in hits {
        let already = selected.contains(&r);
        if is_raw_placement(&app.state.project, r.reference) {
            let Some((_, is_partial)) = crate::tools::raw_placement_clipped_bounds(
                &app.state.project,
                r.reference,
                rect,
                clip_region.as_ref(),
            ) else {
                continue;
            };
            if !already {
                selected.push(r);
                if is_partial {
                    partial_raw.push(r);
                } else {
                    whole_raw.push(r);
                }
            } else if !is_partial {
                whole_raw.push(r);
            } else if app
                .session
                .frame_edit_clip
                .as_ref()
                .is_some_and(|clip| clip.raw_refs.contains(&r))
            {
                partial_raw.push(r);
            }
        } else if !already {
            selected.push(r);
        }
    }
    app.session.frame_edit_selection = selected;
    let previous_clip = app.session.frame_edit_clip.take();
    if !partial_raw.is_empty() {
        if let Some(old) = previous_clip.filter(|_| had_base) {
            let old_poly = crate::tools::selection_clip_region(old.rect, old.clip_region.as_ref());
            let new_poly = crate::tools::selection_clip_region(rect, clip_region.as_ref());
            let combined = geo::BooleanOps::union(&old_poly, &new_poly);
            let merged_rect = (
                old.rect.0.min(rect.0),
                old.rect.1.min(rect.1),
                old.rect.2.max(rect.2),
                old.rect.3.max(rect.3),
            );
            let mut merged_refs = old.raw_refs;
            merged_refs.retain(|r| !whole_raw.contains(r));
            for r in partial_raw {
                if !merged_refs.contains(&r) {
                    merged_refs.push(r);
                }
            }
            app.session.frame_edit_clip = (!merged_refs.is_empty()).then_some(FrameEditClip {
                rect: merged_rect,
                clip_region: Some(combined),
                raw_refs: merged_refs,
            });
        } else {
            app.session.frame_edit_clip = Some(FrameEditClip {
                rect,
                clip_region,
                raw_refs: partial_raw,
            });
        }
    } else if let Some(mut old) = previous_clip.filter(|_| had_base) {
        old.raw_refs
            .retain(|r| !whole_raw.contains(r) && app.session.frame_edit_selection.contains(r));
        app.session.frame_edit_clip = (!old.raw_refs.is_empty()).then_some(old);
    }
    sync_selection(app);
}

/// Splits a subset of paths out of a stroke-only raw vector placement into a
/// sibling placement inserted immediately after it, so Edit frames can move,
/// transform, or delete only the clipped stroke portion without touching the
/// uncut remainder.
fn split_partial_paths_into_sibling(
    app: &mut EditorApp,
    reference: PlacementRef,
    selected_indices: &BTreeSet<usize>,
) -> PlacementRef {
    let Some(source_placement) = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == reference.q0rg_id)
        .and_then(|q| q.layers.iter().find(|l| l.layer_id == reference.layer_id))
        .and_then(|l| l.placements.get(reference.placement_idx))
        .cloned()
    else {
        return reference;
    };
    let Target::Asset(asset_id) = source_placement.target else {
        return reference;
    };
    let Some((selected_paths, fill, stroke)) =
        app.state
            .project
            .assets
            .iter_mut()
            .find_map(|asset| match asset {
                Asset::Vector(vector) if vector.asset_id == asset_id => {
                    if selected_indices.is_empty() || selected_indices.len() >= vector.paths.len() {
                        return None;
                    }
                    let mut remainder =
                        Vec::with_capacity(vector.paths.len() - selected_indices.len());
                    let mut selected = Vec::with_capacity(selected_indices.len());
                    for (index, path) in std::mem::take(&mut vector.paths).into_iter().enumerate() {
                        if selected_indices.contains(&index) {
                            selected.push(path);
                        } else {
                            remainder.push(path);
                        }
                    }
                    vector.paths = remainder;
                    Some((selected, vector.fill, vector.stroke))
                }
                _ => None,
            })
    else {
        return reference;
    };
    let new_asset_id = crate::tools::next_asset_id_pub(&app.state.project);
    app.state.project.assets.push(Asset::Vector(VectorAsset {
        asset_id: new_asset_id,
        paths: selected_paths,
        fill,
        stroke,
    }));
    let insertion = reference.placement_idx + 1;
    let mut new_placement = source_placement;
    new_placement.target = Target::Asset(new_asset_id);
    if let Some(layer) = app
        .state
        .project
        .q0rgs
        .iter_mut()
        .find(|q| q.q0rg_id == reference.q0rg_id)
        .and_then(|q| {
            q.layers
                .iter_mut()
                .find(|l| l.layer_id == reference.layer_id)
        })
    {
        layer.placements.insert(insertion, new_placement);
    }
    app.textures.invalidate_asset(asset_id);
    app.textures.invalidate_asset(new_asset_id);
    PlacementRef {
        placement_idx: insertion,
        ..reference
    }
}

/// Materializes an active `frame_edit_clip` by cutting each partially selected
/// raw vector placement on its own frame into remainder + selected pieces and
/// updating `frame_edit_selection` to point solely at the cut pieces.
fn materialize_clip_if_needed(app: &mut EditorApp) -> bool {
    let Some(clip) = app.session.frame_edit_clip.take() else {
        return false;
    };
    if clip.raw_refs.is_empty() {
        return false;
    }
    let orig_refs: Vec<PlacementRef> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.reference)
        .collect();
    let orig_frames: Vec<u16> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.frame)
        .collect();
    let mut clip_raw_refs = clip.raw_refs;
    if let Some(mapped) = materialize_refs(&mut app.state.project, &orig_refs, &orig_frames) {
        for (item, new_ref) in app.session.frame_edit_selection.iter_mut().zip(&mapped) {
            item.reference = *new_ref;
        }
        for raw_ref in &mut clip_raw_refs {
            if let Some(pos) = orig_refs
                .iter()
                .zip(&orig_frames)
                .position(|(r, f)| *r == raw_ref.reference && *f == raw_ref.frame)
            {
                raw_ref.reference = mapped[pos];
            }
        }
    }
    clip_raw_refs.retain(|r| app.session.frame_edit_selection.contains(r));
    clip_raw_refs.sort_by(|a, b| {
        b.reference
            .q0rg_id
            .cmp(&a.reference.q0rg_id)
            .then(b.reference.layer_id.cmp(&a.reference.layer_id))
            .then(b.reference.placement_idx.cmp(&a.reference.placement_idx))
            .then(b.frame.cmp(&a.frame))
    });
    clip_raw_refs.dedup();
    if clip_raw_refs.is_empty() {
        sync_selection(app);
        return false;
    }

    let mut next_selection: Vec<FrameRef> = app
        .session
        .frame_edit_selection
        .iter()
        .copied()
        .filter(|r| !clip_raw_refs.contains(r))
        .collect();

    let saved_frame = app.session.current_frame;
    for item in clip_raw_refs {
        let before_len = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == item.reference.q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter()
                    .find(|l| l.layer_id == item.reference.layer_id)
            })
            .map(|l| l.placements.len())
            .unwrap_or(0);
        app.session.current_frame = item.frame;
        let cut_paths = crate::tools::cut_raw_areas_for_drag_prepared(
            app,
            &[item.reference],
            clip.rect,
            clip.clip_region.as_ref(),
        );
        let mut by_placement: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for path in cut_paths {
            by_placement
                .entry(path.placement_idx)
                .or_default()
                .insert(path.path_idx);
        }
        let mut added_refs = Vec::new();
        for (placement_idx, path_indices) in by_placement.into_iter().rev() {
            let cut_ref = PlacementRef {
                q0rg_id: item.reference.q0rg_id,
                layer_id: item.reference.layer_id,
                placement_idx,
            };
            let split_ref = split_partial_paths_into_sibling(app, cut_ref, &path_indices);
            if split_ref.placement_idx != cut_ref.placement_idx {
                for existing in &mut added_refs {
                    if *existing >= split_ref.placement_idx {
                        *existing += 1;
                    }
                }
            }
            added_refs.push(split_ref.placement_idx);
        }
        let after_len = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == item.reference.q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter()
                    .find(|l| l.layer_id == item.reference.layer_id)
            })
            .map(|l| l.placements.len())
            .unwrap_or(before_len);
        let delta = after_len.saturating_sub(before_len);
        if delta > 0 {
            for existing in &mut next_selection {
                if existing.reference.q0rg_id == item.reference.q0rg_id
                    && existing.reference.layer_id == item.reference.layer_id
                    && existing.reference.placement_idx > item.reference.placement_idx
                {
                    existing.reference.placement_idx += delta;
                }
            }
        }
        for placement_idx in added_refs.into_iter().rev() {
            let fref = FrameRef {
                reference: PlacementRef {
                    q0rg_id: item.reference.q0rg_id,
                    layer_id: item.reference.layer_id,
                    placement_idx,
                },
                frame: item.frame,
            };
            if !next_selection.contains(&fref) {
                next_selection.push(fref);
            }
        }
    }
    app.session.current_frame = saved_frame;
    app.session.frame_edit_selection = next_selection;
    sync_selection(app);
    app.state.mark_dirty();
    true
}

fn prepare(
    app: &mut EditorApp,
    operation: GroupTransformOperation,
    pivot: Vec2,
    single_oriented: bool,
    record_history: bool,
) -> Gesture {
    if record_history {
        app.history
            .snapshot_with_session(&app.state.project, &app.session);
    }
    let asset_count = app.state.project.assets.len();
    let mut rekeyed = materialize_clip_if_needed(app);
    let mut mappings = BTreeMap::new();
    for r in &app.session.frame_edit_selection {
        let key = (r.reference.q0rg_id, r.reference.layer_id, r.frame);
        mappings.entry(key).or_insert_with(|| {
            crate::tools::materialize_layer_keyframe_for_edit(
                &mut app.state.project,
                key.0,
                key.1,
                key.2,
            )
        });
    }
    for r in &mut app.session.frame_edit_selection {
        if let Some(Some(map)) = mappings.get(&(r.reference.q0rg_id, r.reference.layer_id, r.frame))
        {
            if let Some(index) = map.get(&r.reference.placement_idx) {
                rekeyed |= r.reference.placement_idx != *index;
                r.reference.placement_idx = *index;
            }
        }
    }
    sync_selection(app);
    let mut raw_groups: BTreeMap<(u16, u16, u16), BTreeSet<u16>> = BTreeMap::new();
    for r in &app.session.frame_edit_selection {
        if let Some(p) = placement(app, *r) {
            if crate::tools::is_raw_graphics_placement(&app.state.project, &p) {
                if let Target::Asset(id) = p.target {
                    if app
                        .state
                        .project
                        .assets
                        .iter()
                        .any(|a| a.id() == id && matches!(a, Asset::Vector(_)))
                    {
                        raw_groups
                            .entry((r.reference.q0rg_id, r.reference.layer_id, r.frame))
                            .or_default()
                            .insert(id);
                    }
                }
            }
        }
    }
    let mut raw = Vec::new();
    for ((q, l, f), ids) in raw_groups {
        for id in crate::brush::prepare_writable_raw_assets(&mut app.state.project, q, l, f, &ids)
            .into_values()
        {
            if raw.iter().any(|s: &RawSnapshot| s.asset.asset_id == id) {
                continue;
            }
            if let Some(Asset::Vector(asset)) =
                app.state.project.assets.iter().find(|a| a.id() == id)
            {
                raw.push(RawSnapshot {
                    asset: asset.clone(),
                    #[cfg(feature = "appearance-mask-eraser")]
                    appearance: app.state.project.asset_appearances.get(&id).cloned(),
                });
            }
        }
    }
    let poses = app
        .session
        .frame_edit_selection
        .iter()
        .filter_map(|r| {
            let p = placement(app, *r)?;
            let raw_asset = match p.target {
                Target::Asset(id) if raw.iter().any(|s| s.asset.asset_id == id) => Some(id),
                _ => None,
            };
            Some(Pose {
                reference: *r,
                transform: p.transform,
                raw_asset,
            })
        })
        .collect();
    if rekeyed || app.state.project.assets.len() != asset_count {
        let document = app.active_project_tab_id().unwrap_or(0);
        let old_revision = (document, app.state.render_revision());
        app.state.mark_dirty();
        app.textures.rekey_placement_bounds_cache(
            &app.state.project,
            old_revision,
            (document, app.state.render_revision()),
        );
    }
    Gesture::Transform {
        operation,
        pivot,
        poses,
        raw,
        single_oriented,
    }
}

fn apply(app: &mut EditorApp, poses: &[Pose], raw: &[RawSnapshot], affine: Affine, pivot: Vec2) {
    let saved_frame = app.session.current_frame;
    let mut changed = Vec::new();
    let any_3d = q0glblend::free_view().is_some() || app.state.project_uses_3d();
    let mut object_poses: Vec<&Pose> = poses.iter().filter(|p| p.raw_asset.is_none()).collect();
    object_poses.sort_by_key(|pose| {
        let r = pose.reference.reference;
        (
            r.q0rg_id,
            crate::tools::placement_rig_hierarchy_depth(&app.state.project, r),
            r.layer_id,
            r.placement_idx,
        )
    });
    for pose in object_poses {
        let r = pose.reference.reference;
        let projection = any_3d
            .then(|| {
                crate::tools::placement_3d_projection_for_ref(
                    &app.state.project,
                    r.q0rg_id,
                    r.layer_id,
                    r.placement_idx,
                    pose.reference.frame,
                    Some(Affine::from_transform(pose.transform)),
                    None,
                )
            })
            .flatten();
        let object_affine = projection
            .and_then(|proj| {
                let inv = proj.plane_to_stage_affine.inverse()?;
                Some(Affine::compose(
                    inv,
                    Affine::compose(affine, proj.plane_to_stage_affine),
                ))
            })
            .unwrap_or(affine);
        if let Some(transform) = crate::app::affine_to_transform(Affine::compose(
            object_affine,
            Affine::from_transform(pose.transform),
        )) {
            app.session.current_frame = pose.reference.frame;
            if crate::tools::set_placement_transform_for_edit(
                app,
                r.q0rg_id,
                r.layer_id,
                r.placement_idx,
                transform,
            ) {
                changed.push((r.q0rg_id, r.layer_id, r.placement_idx));
            }
        }
    }
    app.session.current_frame = saved_frame;
    for source in raw {
        let mut transformed = source.asset.clone();
        for path in &mut transformed.paths {
            for anchor in &mut path.anchors {
                anchor.point = affine.apply(anchor.point);
                anchor.in_handle = anchor.in_handle.map(|p| affine.apply(p));
                anchor.out_handle = anchor.out_handle.map(|p| affine.apply(p));
            }
        }
        if let Some(asset) = app
            .state
            .project
            .assets
            .iter_mut()
            .find(|a| a.id() == source.asset.asset_id)
        {
            *asset = Asset::Vector(transformed);
        }
        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = &source.appearance {
            app.state.project.asset_appearances.insert(
                source.asset.asset_id,
                crate::appearance::transform_appearance(appearance, affine),
            );
        }
        app.textures.invalidate_asset(source.asset.asset_id);
    }
    app.session.transform_pivot = Some(TransformPivot {
        selection: app.session.selection.clone(),
        point: affine.apply(pivot),
    });
    if !changed.is_empty() {
        app.mark_placement_transforms_changed(&changed);
    } else if !raw.is_empty() {
        app.state.mark_artwork_dirty();
    }
}

/// Inserts a keyframe (F6 / live record) mid-drag during an Edit frames
/// transform gesture, freezing the current pose on the previous keyframe and
/// carrying the live drag seamlessly onto the new keyframe.
pub(crate) fn key_held_gesture(app: &mut EditorApp, undo_step: bool) {
    let Some(Gesture::Transform {
        operation,
        pivot,
        mut poses,
        mut raw,
        single_oriented,
    }) = app.session.frame_edit_gesture.take()
    else {
        return;
    };
    let q0rg_id = app.session.current_q0rg_id;
    let layers: Vec<u16> = poses
        .iter()
        .filter(|pose| pose.reference.reference.q0rg_id == q0rg_id)
        .map(|pose| pose.reference.reference.layer_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if layers.is_empty() {
        app.session.frame_edit_gesture = Some(Gesture::Transform {
            operation,
            pivot,
            poses,
            raw,
            single_oriented,
        });
        return;
    }
    if layers
        .iter()
        .any(|layer_id| app.state.project.layer_is_locked(q0rg_id, *layer_id))
    {
        app.session.status = "unlock the layer before keying it".to_string();
        app.session.frame_edit_gesture = Some(Gesture::Transform {
            operation,
            pivot,
            poses,
            raw,
            single_oriented,
        });
        return;
    }
    let current = app.session.current_frame;
    let anchor_frame = if poses.iter().any(|pose| pose.reference.frame == current) {
        current
    } else if let Some(first_frame) = poses.first().map(|pose| pose.reference.frame) {
        if poses.iter().all(|pose| pose.reference.frame == first_frame) {
            first_frame
        } else {
            current
        }
    } else {
        current
    };
    let keyed_here = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .is_some_and(|q0rg| {
            q0rg.layers
                .iter()
                .filter(|layer| layers.contains(&layer.layer_id))
                .all(|layer| layer.has_keyframe(anchor_frame))
        });
    let target = if keyed_here {
        anchor_frame.saturating_add(1)
    } else {
        anchor_frame
    };
    let cells: Vec<(u16, u16)> = layers.iter().map(|layer_id| (*layer_id, target)).collect();
    let before_project = undo_step.then(|| app.state.project.clone());
    let old_assets_len = app.state.project.assets.len();
    let old_frame_count = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .map(|q0rg| q0rg.frame_count);
    let before_layers: BTreeMap<u16, q0s_format::v2::Layer> = if before_project.is_none() {
        app.state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .map(|q0rg| {
                q0rg.layers
                    .iter()
                    .filter(|layer| layers.contains(&layer.layer_id))
                    .map(|layer| (layer.layer_id, layer.clone()))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    for layer_id in &layers {
        crate::timeline_edit::extend_layer_through_frame(
            &mut app.state.project,
            q0rg_id,
            *layer_id,
            target,
            true,
        );
    }
    match crate::timeline_edit::materialize_keyframes_at_cells(
        &mut app.state.project,
        q0rg_id,
        &cells,
    ) {
        Some(created) if created > 0 => {
            if let Some(before) = before_project.as_ref() {
                app.history.snapshot_with_session(before, &app.session);
            }
            let before_q0rg = before_project
                .as_ref()
                .and_then(|before| before.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id));
            let after_q0rg = app
                .state
                .project
                .q0rgs
                .iter()
                .find(|q0rg| q0rg.q0rg_id == q0rg_id);
            for pose in &mut poses {
                let r = pose.reference.reference;
                if r.q0rg_id != q0rg_id || !layers.contains(&r.layer_id) {
                    continue;
                }
                let before_layer = before_q0rg
                    .and_then(|q| q.layers.iter().find(|l| l.layer_id == r.layer_id))
                    .or_else(|| before_layers.get(&r.layer_id));
                let after_layer =
                    after_q0rg.and_then(|q| q.layers.iter().find(|l| l.layer_id == r.layer_id));
                let new_idx = match (before_layer, after_layer) {
                    (Some(b), Some(a)) => {
                        crate::app::remapped_keyframe_placement_index_from_layers(
                            b,
                            a,
                            r.placement_idx,
                            target,
                        )
                    }
                    _ => r.placement_idx,
                };
                pose.reference.reference.placement_idx = new_idx;
                let placed_frame = after_layer
                    .and_then(|l| l.placements.get(new_idx))
                    .map(|p| p.frame);
                if placed_frame == Some(target) {
                    pose.reference.frame = target;
                }
            }
            // Fork shared raw vector assets on the new keyframe so the previous
            // keyframe stays frozen at the current dragged pose while the live
            // drag continues mutating `target`.
            let mut raw_groups: BTreeMap<(u16, u16, u16), BTreeSet<u16>> = BTreeMap::new();
            for pose in &poses {
                if pose.reference.frame == target {
                    if let Some(asset_id) = pose.raw_asset {
                        raw_groups
                            .entry((
                                pose.reference.reference.q0rg_id,
                                pose.reference.reference.layer_id,
                                target,
                            ))
                            .or_default()
                            .insert(asset_id);
                    }
                }
            }
            for ((q, l, f), ids) in raw_groups {
                let remapped_ids = crate::brush::prepare_writable_raw_assets(
                    &mut app.state.project,
                    q,
                    l,
                    f,
                    &ids,
                );
                for (old_id, new_id) in remapped_ids {
                    if old_id == new_id {
                        continue;
                    }
                    for pose in &mut poses {
                        if pose.reference.reference.q0rg_id == q
                            && pose.reference.reference.layer_id == l
                            && pose.reference.frame == f
                            && pose.raw_asset == Some(old_id)
                        {
                            pose.raw_asset = Some(new_id);
                        }
                    }
                    let old_still_held = poses.iter().any(|p| p.raw_asset == Some(old_id));
                    if let Some(existing) = raw.iter().position(|s| s.asset.asset_id == old_id) {
                        if old_still_held {
                            let mut cloned = raw[existing].clone();
                            cloned.asset.asset_id = new_id;
                            raw.push(cloned);
                        } else {
                            raw[existing].asset.asset_id = new_id;
                        }
                    }
                }
            }
            let previous_selection = app.session.selection.clone();
            app.session.frame_edit_selection = poses.iter().map(|pose| pose.reference).collect();
            sync_selection(app);
            if let Some(pivot_state) = app
                .session
                .transform_pivot
                .as_mut()
                .filter(|p| p.selection == previous_selection)
            {
                pivot_state.selection = app.session.selection.clone();
            }
            app.session.current_frame = target;
            app.session.pending_timeline_frame = None;
            let added_assets = app.state.project.assets.len() != old_assets_len;
            if added_assets || !raw.is_empty() {
                app.state.mark_dirty();
            } else {
                app.state.mark_render_dirty();
            }
            if added_assets {
                app.textures.invalidate_assets(
                    app.state.project.assets[old_assets_len..]
                        .iter()
                        .map(Asset::id),
                );
            }
            app.session.status = format!("keyed frame {}", u32::from(target) + 1);
        }
        _ => {
            if let Some(before) = before_project {
                app.state.project = before;
            } else {
                app.state.project.assets.truncate(old_assets_len);
                if let Some(q0rg) = app
                    .state
                    .project
                    .q0rgs
                    .iter_mut()
                    .find(|q0rg| q0rg.q0rg_id == q0rg_id)
                {
                    if let Some(count) = old_frame_count {
                        q0rg.frame_count = count;
                    }
                    for (layer_id, saved) in before_layers {
                        if let Some(layer) = q0rg.layers.iter_mut().find(|l| l.layer_id == layer_id)
                        {
                            *layer = saved;
                        }
                    }
                }
            }
            app.session.status = "could not key the held objects here".to_string();
        }
    }
    app.session.frame_edit_gesture = Some(Gesture::Transform {
        operation,
        pivot,
        poses,
        raw,
        single_oriented,
    });
}

/// Computes the transform pivot for the current Edit frames selection:
/// explicit user anchor if set, otherwise the single placement's pivot/center
/// or the combined bounds center.
fn selection_pivot(app: &mut EditorApp, bounds: Option<Bounds>) -> Option<Vec2> {
    if let Some(pivot) = app
        .session
        .transform_pivot
        .as_ref()
        .filter(|p| p.selection == app.session.selection)
        .map(|p| p.point)
    {
        return Some(pivot);
    }
    if let Some(only) = single_display_placement(app) {
        if let Some(frame) =
            crate::tools::frames_single_placement_frame(app, only.reference, only.frame)
        {
            if let Some(default_pivot) = frame.default_pivot {
                return Some(default_pivot);
            }
        }
    }
    bounds.map(|b| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5))
}

fn hit_test_box(
    app: &mut EditorApp,
    view: &StageView,
    bounds: Option<Bounds>,
    pointer: Pos2,
) -> Option<crate::tools::TransformHit> {
    if !crate::tools::transform_box_shown(app) {
        return None;
    }
    if let Some(only) = single_display_placement(app) {
        let frame = crate::tools::frames_single_placement_frame(app, only.reference, only.frame)?;
        return crate::tools::hit_test_oriented_frames_box(app, view, frame, pointer);
    }
    let bounds = bounds?;
    crate::tools::hit_test_frames_group_box(app, view, bounds, pointer)
}

fn hit_test_pivot(
    app: &mut EditorApp,
    view: &StageView,
    bounds: Option<Bounds>,
    pointer: Pos2,
) -> bool {
    if !crate::tools::transform_box_shown(app) {
        return false;
    }
    selection_pivot(app, bounds).is_some_and(|pivot| {
        view.stage_to_screen(pivot).distance(pointer) <= crate::tools::PIVOT_HIT_RADIUS_PX
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameEditInput {
    started: bool,
    dragging: bool,
    stopped: bool,
    clicked: bool,
}

/// Same low-latency early-drag gesture detection as normal `Select`
/// (`HANDLE_DRAG_START` on transform handles / Alt+pivot, `MOVE_DRAG_START`
/// elsewhere, `PointerButton::Primary` only).
fn primary_select_gesture(
    app: &mut EditorApp,
    response: &Response,
    view: &StageView,
    bounds: Option<Bounds>,
    alt_down: bool,
) -> FrameEditInput {
    let ctx = &response.ctx;
    let id = egui::Id::new("q0editor.frame_edit.early_drag");
    let early: bool = ctx.data(|data| data.get_temp(id)).unwrap_or(false);
    let down = ctx.input(|input| input.pointer.primary_down());
    let mut gesture = FrameEditInput {
        started: response.drag_started_by(PointerButton::Primary) && !early,
        dragging: response.dragged_by(PointerButton::Primary) || (early && down),
        stopped: response.drag_stopped_by(PointerButton::Primary) || (early && !down),
        clicked: response.clicked_by(PointerButton::Primary) && !early,
    };
    if early {
        if !down {
            ctx.data_mut(|data| data.insert_temp(id, false));
        }
        return gesture;
    }
    if down
        && response.is_pointer_button_down_on()
        && !response.dragged()
        && app.session.frame_edit_gesture.is_none()
        && !ctx.input(|input| input.any_touches())
    {
        let (press, now) =
            ctx.input(|input| (input.pointer.press_origin(), input.pointer.latest_pos()));
        if let (Some(press), Some(now)) = (press, now) {
            let moved = press.distance(now);
            let starts = moved >= crate::tools::MOVE_DRAG_START
                || (moved >= crate::tools::HANDLE_DRAG_START
                    && if alt_down {
                        hit_test_pivot(app, view, bounds, press)
                    } else {
                        hit_test_box(app, view, bounds, press).is_some()
                    });
            if starts {
                ctx.data_mut(|data| data.insert_temp(id, true));
                gesture.started = true;
                gesture.dragging = true;
            }
        }
    }
    gesture
}

fn focus_layer_for(app: &mut EditorApp, reference: PlacementRef) {
    app.session.current_layer_id = reference.layer_id;
    app.session.timeline_scroll_to_layer = Some((reference.q0rg_id, reference.layer_id));
}

fn start_transform_gesture(
    app: &mut EditorApp,
    operation: GroupTransformOperation,
    start: Vec2,
    bounds: Option<Bounds>,
    record_history: bool,
) -> Gesture {
    let b = bounds
        .or_else(|| selected_bounds(app))
        .unwrap_or((start.x, start.y, start.x, start.y));
    let pivot = selection_pivot(app, Some(b))
        .unwrap_or_else(|| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
    let mut single_oriented = false;
    if let Some(only) = single_display_placement(app) {
        if let Some(frame) =
            crate::tools::frames_single_placement_frame(app, only.reference, only.frame)
        {
            if let Some(local_bbox) = frame.local_bbox {
                crate::tools::start_oriented_frame_drag(app, frame.visual_affine, local_bbox);
                single_oriented = true;
            } else {
                crate::tools::start_group_frame_drag(app, b);
            }
        } else {
            crate::tools::start_group_frame_drag(app, b);
        }
    } else {
        crate::tools::start_group_frame_drag(app, b);
    }
    prepare(app, operation, pivot, single_oriented, record_history)
}

fn handle_lasso(app: &mut EditorApp, response: &Response, view: &StageView, ctx: &Context) {
    let shift = ctx.input(|i| i.modifiers.shift);
    let pointer = response
        .interact_pointer_pos()
        .or_else(|| response.hover_pos())
        .map(|p| view.screen_to_stage(p))
        .filter(|p| p.x.is_finite() && p.y.is_finite());

    if response.drag_started_by(PointerButton::Primary) {
        if let Some(point) = pointer {
            let base = if shift {
                app.session.frame_edit_selection.clone()
            } else {
                Vec::new()
            };
            app.session.frame_edit_gesture = Some(Gesture::Lasso {
                points: vec![point],
                base,
            });
        }
    }
    if !response.drag_stopped_by(PointerButton::Primary)
        && (response.drag_started_by(PointerButton::Primary)
            || response.dragged_by(PointerButton::Primary))
    {
        let samples = crate::tools::raw_freehand_points(ctx, response, view);
        if let Some(Gesture::Lasso { points, .. }) = &mut app.session.frame_edit_gesture {
            for point in samples {
                crate::tools::append_freehand_point(points, point, view.effective_scale());
            }
        }
    }
    if response.drag_stopped_by(PointerButton::Primary) {
        if let Some(Gesture::Lasso { mut points, base }) = app.session.frame_edit_gesture.take() {
            if let Some(point) = pointer {
                crate::tools::append_freehand_point(&mut points, point, view.effective_scale());
            }
            let region = crate::tools::selection_clip_polygon((0.0, 0.0, 0.0, 0.0), Some(&points));
            if let Some(bounds) = region.bounding_rect() {
                let rect = (
                    bounds.min().x as f32,
                    bounds.min().y as f32,
                    bounds.max().x as f32,
                    bounds.max().y as f32,
                );
                let hits = hits_in_lasso(app, &points);
                finalize_region_selection(app, base, hits, rect, Some(region.into()));
            } else {
                app.session.frame_edit_clip = None;
                app.session.frame_edit_selection = base;
                sync_selection(app);
            }
            app.session.status = if app.session.frame_edit_selection.is_empty() {
                "Lasso: nothing selected".to_string()
            } else {
                "Lasso selection ready".to_string()
            };
            ctx.request_repaint();
        }
    }
    if response.hovered() {
        crate::tools::apply_stage_cursor(app, ctx, CursorIcon::Crosshair);
    }
}

fn update_select_cursor(
    app: &mut EditorApp,
    response: &Response,
    view: &StageView,
    ctx: &Context,
    bounds: Option<Bounds>,
) {
    if !response.hovered() {
        return;
    }
    if let Some(gesture) = &app.session.frame_edit_gesture {
        match gesture {
            Gesture::Pivot => {
                crate::cursors::request(ctx, CursorKind::Pivot);
            }
            Gesture::Marquee { .. } => {
                ctx.set_cursor_icon(CursorIcon::Default);
            }
            Gesture::Lasso { .. } => {
                crate::tools::apply_stage_cursor(app, ctx, CursorIcon::Crosshair);
            }
            Gesture::Transform { operation, .. } => match operation {
                GroupTransformOperation::Move { .. } => {
                    if app.settings.aids.snap && crate::snap::snapped_in(ctx.frame_nr()) {
                        crate::cursors::request(ctx, CursorKind::Snap);
                    } else {
                        ctx.set_cursor_icon(CursorIcon::Grabbing);
                    }
                }
                GroupTransformOperation::Scale { handle, .. } => {
                    crate::tools::apply_stage_cursor(
                        app,
                        ctx,
                        crate::tools::cursor_for_transform_hit(crate::tools::TransformHit::Scale(
                            *handle,
                        )),
                    );
                }
                GroupTransformOperation::Rotate { .. } => {
                    crate::tools::apply_stage_cursor(
                        app,
                        ctx,
                        crate::tools::cursor_for_transform_hit(crate::tools::TransformHit::Rotate(
                            crate::state::Handle::TopLeft,
                        )),
                    );
                }
                GroupTransformOperation::Skew { edge, .. } => {
                    crate::tools::apply_stage_cursor(
                        app,
                        ctx,
                        crate::tools::cursor_for_transform_hit(crate::tools::TransformHit::Skew(
                            *edge,
                        )),
                    );
                }
            },
        }
        return;
    }
    let Some(hover_screen) = response.hover_pos() else {
        crate::tools::note_frame_hover(ctx, None);
        return;
    };
    let (shift, alt) = ctx.input(|i| (i.modifiers.shift, i.modifiers.alt));
    if alt && hit_test_pivot(app, view, bounds, hover_screen) {
        crate::tools::note_frame_hover(ctx, None);
        crate::cursors::request(ctx, CursorKind::Pivot);
        return;
    }
    let hit = hit_test_box(app, view, bounds, hover_screen);
    crate::tools::note_frame_hover(ctx, hit);
    if let Some(hit) = hit {
        crate::tools::apply_stage_cursor(app, ctx, crate::tools::cursor_for_transform_hit(hit));
        return;
    }
    let hover_stage = view.screen_to_stage(hover_screen);
    let picked = pick(app, hover_stage, view.effective_scale());
    let over_selected =
        picked.is_some_and(|h| {
            app.session.frame_edit_selection.contains(&h)
                && app.session.frame_edit_clip.as_ref().is_none_or(|clip| {
                    !clip.raw_refs.contains(&h) || point_in_clip(hover_stage, clip)
                })
        });
    let inside_bounds = bounds.is_some_and(|b| point_in_bounds(hover_stage, b));
    if alt && (over_selected || inside_bounds) && !app.session.frame_edit_selection.is_empty() {
        crate::cursors::request(ctx, CursorKind::CopyDrag);
        return;
    }
    if shift && over_selected {
        crate::cursors::request(ctx, CursorKind::SelectRemove);
        return;
    }
    if shift && picked.is_some() {
        crate::cursors::request(ctx, CursorKind::SelectAdd);
        return;
    }
    if picked.is_some() || inside_bounds {
        ctx.set_cursor_icon(CursorIcon::Grab);
    } else {
        ctx.set_cursor_icon(CursorIcon::Default);
    }
}

pub(crate) fn handle(
    app: &mut EditorApp,
    response: &Response,
    view: &StageView,
    ctx: &Context,
) -> bool {
    if !app.session.onion.edit_frames
        || !matches!(app.session.current_tool, Tool::Select | Tool::Lasso)
    {
        return false;
    }
    // Hand tool / Space temporary pan / middle-mouse pan own the gesture
    // completely, identically to `tools::handle`.
    if app.session.viewport.hand_active || app.session.viewport.panning {
        return false;
    }
    refresh_session(&mut app.session, &app.state.project);
    if app.session.playing
        && (response.clicked_by(PointerButton::Primary)
            || response.drag_started_by(PointerButton::Primary))
    {
        app.session.playing = false;
        app.stop_audio_playback();
    }
    if app.session.current_tool == Tool::Lasso {
        handle_lasso(app, response, view, ctx);
        return true;
    }

    let (shift, ctrl, alt) = ctx.input(|i| (i.modifiers.shift, i.modifiers.ctrl, i.modifiers.alt));
    let selection_bounds = app
        .session
        .frame_edit_gesture
        .is_none()
        .then(|| selected_bounds(app))
        .flatten();
    let gesture = primary_select_gesture(app, response, view, selection_bounds, alt);

    if response.secondary_clicked() {
        if let Some(screen) = response.interact_pointer_pos() {
            let stage_pos = view.screen_to_stage(screen);
            if let Some(hit) = pick(app, stage_pos, view.effective_scale()) {
                let inside_selected = app.session.frame_edit_selection.contains(&hit)
                    && app.session.frame_edit_clip.as_ref().is_none_or(|clip| {
                        !clip.raw_refs.contains(&hit) || point_in_clip(stage_pos, clip)
                    });
                if !inside_selected {
                    app.session.frame_edit_clip = None;
                    app.session.frame_edit_selection = vec![hit];
                    focus_layer_for(app, hit.reference);
                    sync_selection(app);
                }
            }
        }
    }

    // Double-click detection (identical to normal `Select`: enter q0rg in place
    // on a selected symbol, or exit q0rg when double-clicking outside).
    if gesture.clicked && !shift && !ctrl && !alt {
        if let Some(screen) = response.interact_pointer_pos() {
            let p = view.screen_to_stage(screen);
            let q0rg_id = app.session.current_q0rg_id;
            let hit = pick(app, p, view.effective_scale());
            let hit_key = hit.map(|h| (h.reference.layer_id, h.reference.placement_idx));
            let now = ctx.input(|input| input.time);
            let deliberate_pair = app.session.symbol_edit_click.is_some_and(
                |(previous_q0rg, previous_hit, time, point)| {
                    previous_q0rg == q0rg_id
                        && previous_hit == hit_key
                        && now - time <= 0.28
                        && screen.distance(point) <= 4.0
                },
            );
            app.session.symbol_edit_click = if deliberate_pair {
                None
            } else {
                Some((q0rg_id, hit_key, now, screen))
            };
            if deliberate_pair {
                if let Some(hit) = hit {
                    let already_selected = app.session.frame_edit_selection.as_slice() == [hit];
                    let child = app
                        .state
                        .project
                        .q0rgs
                        .iter()
                        .find(|q| q.q0rg_id == q0rg_id)
                        .and_then(|q| {
                            q.layers
                                .iter()
                                .find(|layer| layer.layer_id == hit.reference.layer_id)
                        })
                        .and_then(|layer| layer.placements.get(hit.reference.placement_idx))
                        .and_then(|placement| match placement.target {
                            Target::Q0rg(id) => Some(id),
                            _ => None,
                        });
                    if let Some(child) = child.filter(|_| already_selected) {
                        app.session.current_frame = hit.frame;
                        disable(app);
                        app.queue(Action::EnterQ0rgInPlace {
                            q0rg_id: child,
                            layer_id: hit.reference.layer_id,
                            placement_idx: hit.reference.placement_idx,
                        });
                        return true;
                    }
                }
                if hit.is_none() && !app.session.edit_in_place.is_empty() {
                    let outside = crate::render::q0rg_frame_bbox(
                        &app.state.project,
                        q0rg_id,
                        app.session.current_frame,
                    )
                    .map(|(min_x, min_y, max_x, max_y)| {
                        p.x < min_x || p.y < min_y || p.x > max_x || p.y > max_y
                    })
                    .unwrap_or(true);
                    if outside {
                        disable(app);
                        app.queue(Action::ExitQ0rg);
                        return true;
                    }
                }
            }
        }
    } else if gesture.started || shift || ctrl || alt {
        app.session.symbol_edit_click = None;
    }

    if gesture.clicked {
        if let Some(pointer) = response.interact_pointer_pos() {
            let hit = pick(app, view.screen_to_stage(pointer), view.effective_scale());
            app.session.frame_edit_clip = None;
            if !shift {
                app.session.frame_edit_selection.clear();
            }
            if let Some(hit) = hit {
                focus_layer_for(app, hit.reference);
                if shift && app.session.frame_edit_selection.contains(&hit) {
                    app.session.frame_edit_selection.retain(|r| *r != hit);
                    app.session.status = "Taken out of the selection".to_string();
                } else {
                    if !app.session.frame_edit_selection.contains(&hit) {
                        app.session.frame_edit_selection.push(hit);
                    }
                    app.session.status = "Object selected".to_string();
                }
            } else if !shift {
                app.session.status = "Selection cleared".to_string();
            }
            sync_selection(app);
        }
    }

    if gesture.started {
        if let Some(pointer) = ctx.input(|i| i.pointer.press_origin()).or_else(|| {
            response
                .interact_pointer_pos()
                .map(|screen| screen - response.drag_delta())
        }) {
            let start = view.screen_to_stage(pointer);
            let mut started_gesture = None;

            // 1. Alt + pivot knob moves the transform anchor.
            if alt && hit_test_pivot(app, view, selection_bounds, pointer) {
                app.history
                    .snapshot_with_session(&app.state.project, &app.session);
                app.session.transform_pivot = Some(TransformPivot {
                    selection: app.session.selection.clone(),
                    point: start,
                });
                app.session.status = "Moving transform anchor".to_string();
                started_gesture = Some(Gesture::Pivot);
            }

            // 2. Alt + drag on selected object or inside selection bounds duplicates
            //    and immediately drags the copies across their frames.
            if started_gesture.is_none() && alt && !app.session.frame_edit_selection.is_empty() {
                let picked = pick(app, start, view.effective_scale());
                let over_selected = picked.is_some_and(|h| {
                    app.session.frame_edit_selection.contains(&h)
                        && app.session.frame_edit_clip.as_ref().is_none_or(|clip| {
                            !clip.raw_refs.contains(&h) || point_in_clip(start, clip)
                        })
                }) || selection_bounds
                    .is_some_and(|b| point_in_bounds(start, b));
                if over_selected && duplicate_selection_in_place(app, Vec2::new(0.0, 0.0), true) {
                    let b = selected_bounds(app);
                    app.session.status = "Dragging copy".to_string();
                    started_gesture = Some(start_transform_gesture(
                        app,
                        GroupTransformOperation::Move {
                            start_cursor: start,
                        },
                        start,
                        b,
                        false,
                    ));
                }
            }

            // 3. Transform box handles / rotate / skew (Shift constrains).
            if started_gesture.is_none() && !alt {
                if let Some(hit) = hit_test_box(app, view, selection_bounds, pointer) {
                    let b = selection_bounds
                        .or_else(|| selected_bounds(app))
                        .unwrap_or((start.x, start.y, start.x, start.y));
                    let pivot = selection_pivot(app, Some(b))
                        .unwrap_or_else(|| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
                    let operation = crate::tools::frames_hit_to_operation(hit, b, start, pivot);
                    app.session.status = match hit {
                        crate::tools::TransformHit::Scale(_) => "Resizing selection",
                        crate::tools::TransformHit::Rotate(_) => "Rotating selection",
                        crate::tools::TransformHit::Skew(_) => "Skewing selection",
                    }
                    .to_string();
                    started_gesture = Some(start_transform_gesture(
                        app,
                        operation,
                        start,
                        Some(b),
                        true,
                    ));
                }
            }

            // 4. Body hit or drag inside selection bounds -> Move; empty -> Marquee.
            if started_gesture.is_none() {
                let picked = pick(app, start, view.effective_scale());
                let inside_bounds = !app.session.frame_edit_selection.is_empty()
                    && selection_bounds.is_some_and(|b| point_in_bounds(start, b));
                if let Some(hit) = picked {
                    focus_layer_for(app, hit.reference);
                    let already_selected = app.session.frame_edit_selection.contains(&hit)
                        && app.session.frame_edit_clip.as_ref().is_none_or(|clip| {
                            !clip.raw_refs.contains(&hit) || point_in_clip(start, clip)
                        });
                    if !already_selected {
                        app.session.frame_edit_clip = None;
                        if !shift {
                            app.session.frame_edit_selection.clear();
                        }
                        if !app.session.frame_edit_selection.contains(&hit) {
                            app.session.frame_edit_selection.push(hit);
                        }
                        sync_selection(app);
                    }
                    let b = selected_bounds(app);
                    app.session.status = "Moving selection".to_string();
                    started_gesture = Some(start_transform_gesture(
                        app,
                        GroupTransformOperation::Move {
                            start_cursor: start,
                        },
                        start,
                        b,
                        true,
                    ));
                } else if inside_bounds && (!shift || alt) {
                    app.session.status = "Moving selection".to_string();
                    started_gesture = Some(start_transform_gesture(
                        app,
                        GroupTransformOperation::Move {
                            start_cursor: start,
                        },
                        start,
                        selection_bounds,
                        true,
                    ));
                } else {
                    let base = if shift {
                        app.session.frame_edit_selection.clone()
                    } else {
                        app.session.frame_edit_clip = None;
                        app.session.frame_edit_selection.clear();
                        sync_selection(app);
                        Vec::new()
                    };
                    app.session.status = "Drag to select".to_string();
                    started_gesture = Some(Gesture::Marquee {
                        start,
                        cursor: start,
                        base,
                    });
                }
            }

            app.session.frame_edit_gesture = started_gesture;
        }
    }

    if gesture.started || gesture.dragging || gesture.stopped {
        if let (Some(mut active_gesture), Some(pointer)) = (
            app.session.frame_edit_gesture.take(),
            response
                .interact_pointer_pos()
                .or_else(|| ctx.pointer_interact_pos())
                .or_else(|| response.hover_pos()),
        ) {
            let mut cursor = view.screen_to_stage(pointer);
            match &mut active_gesture {
                Gesture::Pivot => {
                    app.session.transform_pivot = Some(TransformPivot {
                        selection: app.session.selection.clone(),
                        point: cursor,
                    });
                }
                Gesture::Marquee {
                    start,
                    cursor: last,
                    base,
                } => {
                    *last = cursor;
                    if gesture.stopped {
                        let rect =
                            Rect::from_two_pos(pos2(start.x, start.y), pos2(cursor.x, cursor.y));
                        let base = std::mem::take(base);
                        let bounds = (rect.min.x, rect.min.y, rect.max.x, rect.max.y);
                        let refs = candidates(app);
                        let hits: Vec<FrameRef> = hits_in_region(app, refs, bounds).collect();
                        if rect.width() >= 0.5 || rect.height() >= 0.5 {
                            finalize_region_selection(app, base, hits, bounds, None);
                        } else {
                            let mut selected = base;
                            for r in hits {
                                if !selected.contains(&r) {
                                    selected.push(r);
                                }
                            }
                            app.session.frame_edit_clip = None;
                            app.session.frame_edit_selection = selected;
                            sync_selection(app);
                        }
                        app.session.status = match app.session.frame_edit_selection.len() {
                            0 => "Selection cleared".to_string(),
                            1 => "Selected object".to_string(),
                            n => format!("Selected {n} object(s)"),
                        };
                    }
                }
                Gesture::Lasso { .. } => {}
                Gesture::Transform {
                    operation,
                    pivot,
                    poses,
                    raw,
                    single_oriented,
                } => {
                    if let GroupTransformOperation::Move { start_cursor } = *operation {
                        if !shift {
                            cursor = crate::snap::move_cursor(
                                app,
                                start_cursor,
                                cursor,
                                view,
                                ctx.frame_nr(),
                            );
                        }
                    }
                    if let Some(affine) = crate::tools::group_drag_affine(
                        app, *operation, *pivot, cursor, shift, ctrl,
                    ) {
                        apply(app, poses, raw, affine, *pivot);
                    }
                    if gesture.stopped {
                        crate::snap::end_move();
                        crate::tools::keep_frame_edit_group_frame(app, !*single_oriented);
                    }
                }
            }
            if !gesture.stopped {
                app.session.frame_edit_gesture = Some(active_gesture);
            }
        } else if gesture.stopped {
            crate::snap::end_move();
            crate::tools::keep_frame_edit_group_frame(app, false);
        }
    }

    let cursor_bounds = app
        .session
        .frame_edit_gesture
        .is_none()
        .then(|| selected_bounds(app))
        .flatten();
    update_select_cursor(app, response, view, ctx, cursor_bounds);

    if gesture.clicked || gesture.stopped {
        ctx.request_repaint();
    }
    true
}

/// Renders Edit frames selection overlays 1:1 with normal selection: Flash
/// stipple on selected raw vector graphics, crisp outlines on multi-selected
/// objects, exact oriented transform box on a single display object, kept
/// rotated/skewed transform box on groups, plus normal Marquee & Lasso visuals.
pub(crate) fn draw_overlay(app: &mut EditorApp, painter: &Painter, view: &StageView) {
    let boxed = crate::tools::transform_box_shown(app);
    crate::tools::set_free_move_flag(painter.ctx(), !boxed);
    let accent = crate::tools::selection_color(app);

    let clip = app.session.frame_edit_clip.clone();
    let mut whole_raw = Vec::new();
    let mut clipped_raw = Vec::new();
    for r in &app.session.frame_edit_selection {
        if !is_raw_placement(&app.state.project, r.reference) {
            continue;
        }
        if clip.as_ref().is_some_and(|c| c.raw_refs.contains(r)) {
            clipped_raw.push(r.reference);
        } else {
            whole_raw.push(r.reference);
        }
    }
    if !whole_raw.is_empty() {
        crate::tools::draw_raw_placement_selection_stipple(app, painter, view, &whole_raw);
    }
    if let Some(clip) = clip.as_ref().filter(|_| !clipped_raw.is_empty()) {
        crate::tools::draw_raw_placement_clipped_stipple(
            app,
            painter,
            view,
            &clipped_raw,
            clip.rect,
            clip.clip_region.as_ref(),
        );
    }

    if let Some(only) = single_display_placement(app) {
        if let Some(frame) =
            crate::tools::frames_single_placement_frame(app, only.reference, only.frame)
        {
            let pivot = app
                .session
                .transform_pivot
                .as_ref()
                .filter(|p| p.selection == app.session.selection)
                .map(|p| p.point)
                .or(frame.default_pivot);
            crate::tools::paint_oriented_frames_box(app, painter, view, frame, pivot);
        }
    } else {
        let boxes = selection_boxes(app);
        let draw_object_outlines = app.session.frame_edit_selection.len() > 1 || !boxed;
        if draw_object_outlines {
            for &(r, b) in &boxes {
                if is_raw_placement(&app.state.project, r.reference) {
                    continue;
                }
                let rect = view
                    .stage_bounds_to_screen(Vec2::new(b.0, b.1), Vec2::new(b.2, b.3))
                    .expand(2.0);
                painter.rect_stroke(
                    rect,
                    0.0,
                    Stroke::new(2.0_f32, Color32::from_black_alpha(180)),
                );
                painter.rect_stroke(rect, 0.0, Stroke::new(1.0_f32, accent));
            }
        }
        if let Some(b) = combined_bounds(boxes.into_iter().map(|(_, b)| b)) {
            let pivot = selection_pivot(app, Some(b))
                .unwrap_or_else(|| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
            crate::tools::paint_frames_box(app, painter, view, b, pivot);
        }
    }

    match &app.session.frame_edit_gesture {
        Some(Gesture::Marquee { start, cursor, .. }) => {
            let rect =
                Rect::from_two_pos(view.stage_to_screen(*start), view.stage_to_screen(*cursor));
            painter.rect_filled(rect, 0.0, crate::tools::selection_fill_color(app, 48));
            painter.rect_stroke(rect, 0.0, Stroke::new(1.0_f32, accent));
        }
        Some(Gesture::Lasso { points, .. }) if points.len() >= 2 => {
            let outline: Vec<Pos2> = points.iter().map(|p| view.stage_to_screen(*p)).collect();
            painter.add(Shape::line(outline, Stroke::new(1.5_f32, accent)));
            painter.circle_filled(view.stage_to_screen(points[0]), 3.0, accent);
        }
        _ => {}
    }
}

pub(crate) fn nudge(app: &mut EditorApp, delta: Vec2) -> bool {
    refresh_session(&mut app.session, &app.state.project);
    let Some(b) = selected_bounds(app) else {
        return false;
    };
    let pivot = selection_pivot(app, Some(b))
        .unwrap_or_else(|| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
    if let Gesture::Transform { poses, raw, .. } = prepare(
        app,
        GroupTransformOperation::Move {
            start_cursor: Vec2::new(0.0, 0.0),
        },
        pivot,
        false,
        true,
    ) {
        apply(
            app,
            &poses,
            &raw,
            Affine {
                tx: delta.x,
                ty: delta.y,
                ..Affine::IDENTITY
            },
            pivot,
        );
    }
    true
}

pub(crate) fn flip(app: &mut EditorApp, horizontal: bool) -> bool {
    refresh_session(&mut app.session, &app.state.project);
    let Some(b) = selected_bounds(app) else {
        return false;
    };
    let pivot = selection_pivot(app, Some(b))
        .unwrap_or_else(|| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
    if let Gesture::Transform { poses, raw, .. } = prepare(
        app,
        GroupTransformOperation::Move {
            start_cursor: Vec2::new(0.0, 0.0),
        },
        pivot,
        false,
        true,
    ) {
        let affine = if horizontal {
            Affine {
                a11: -1.0,
                tx: 2.0 * pivot.x,
                ..Affine::IDENTITY
            }
        } else {
            Affine {
                a22: -1.0,
                ty: 2.0 * pivot.y,
                ..Affine::IDENTITY
            }
        };
        apply(app, &poses, &raw, affine, pivot);
    }
    true
}

pub(crate) fn delete(app: &mut EditorApp) -> bool {
    refresh_session(&mut app.session, &app.state.project);
    if app.session.frame_edit_selection.is_empty() {
        return false;
    }
    let gesture = prepare(
        app,
        GroupTransformOperation::Move {
            start_cursor: Vec2::new(0.0, 0.0),
        },
        Vec2::new(0.0, 0.0),
        false,
        true,
    );
    if let Gesture::Transform { poses, .. } = gesture {
        let mut refs: Vec<_> = poses.into_iter().map(|p| p.reference.reference).collect();
        refs.sort_by_key(|r| (r.q0rg_id, r.layer_id, r.placement_idx));
        refs.dedup();
        for r in refs.into_iter().rev() {
            if let Some(layer) = app
                .state
                .project
                .q0rgs
                .iter_mut()
                .find(|q| q.q0rg_id == r.q0rg_id)
                .and_then(|q| q.layers.iter_mut().find(|l| l.layer_id == r.layer_id))
            {
                if let Some(placement) = layer.placements.get(r.placement_idx) {
                    let frame = placement.frame;
                    layer.ensure_explicit_keyframe(frame);
                    layer.placements.remove(r.placement_idx);
                }
            }
        }
    }
    app.session.frame_edit_selection.clear();
    app.session.frame_edit_clip = None;
    sync_selection(app);
    app.state.mark_dirty();
    app.textures.invalidate();
    true
}

/// Captures a `ClipboardPayload` from all items selected in Edit frames,
/// resolving each item's transform/fx at its own frame (and clipping raw
/// vectors when a partial marquee/lasso clip is active).
pub(crate) fn capture_clipboard(app: &mut EditorApp) -> ClipboardPayload {
    refresh_session(&mut app.session, &app.state.project);
    let clip = app.session.frame_edit_clip.clone();
    let mut placements = Vec::new();
    let mut raw_vectors = Vec::new();
    for r in &app.session.frame_edit_selection {
        let Some(mut placed) = placement(app, *r) else {
            continue;
        };
        if crate::tools::is_raw_graphics_placement(&app.state.project, &placed) {
            if let Some(clip) = clip.as_ref().filter(|c| c.raw_refs.contains(r)) {
                let area_selection = Selection::RawArea {
                    placements: vec![r.reference],
                    bounds_min: Vec2::new(clip.rect.0, clip.rect.1),
                    bounds_max: Vec2::new(clip.rect.2, clip.rect.3),
                    clip_region: clip.clip_region.clone(),
                    objects: Vec::new(),
                };
                raw_vectors.extend(crate::selection_edit::selected_raw_vectors(
                    &app.state.project,
                    &area_selection,
                ));
                continue;
            }
            if let Target::Asset(asset_id) = placed.target {
                if let Some(Asset::Vector(vector)) =
                    app.state.project.assets.iter().find(|a| a.id() == asset_id)
                {
                    raw_vectors.push(RawVectorClipboard {
                        vector: vector.clone(),
                        #[cfg(feature = "appearance-mask-eraser")]
                        appearance: app.state.project.asset_appearances.get(&asset_id).cloned(),
                    });
                    continue;
                }
            }
        }
        if let Some(world) = q0s_format::parenting::parent_world(
            &app.state.project,
            r.reference.q0rg_id,
            r.reference.layer_id,
            r.frame,
        )
        .map(|parent| Affine::compose(parent, Affine::from_transform(placed.transform)))
        .and_then(q0s_format::parenting::affine_to_transform)
        {
            placed.transform = world;
        }
        placements.push(placed);
    }
    let artwork_center =
        selected_bounds(app).map(|b| Vec2::new((b.0 + b.2) * 0.5, (b.1 + b.3) * 0.5));
    ClipboardPayload {
        placements,
        raw_vectors,
        artwork_center,
        timeline: None,
    }
}

fn fresh_instance_id(project: &ProjectV2) -> u32 {
    let used: std::collections::HashSet<u32> = project
        .q0rgs
        .iter()
        .flat_map(|q| q.layers.iter())
        .flat_map(|l| l.placements.iter())
        .filter_map(|p| (p.instance_id != 0).then_some(p.instance_id))
        .collect();
    let mut id = 1_u32;
    while id != 0 && used.contains(&id) {
        id = id.wrapping_add(1);
    }
    id
}

/// Duplicates every selected item on its own `(q0rg_id, layer_id, frame)` with
/// `offset`, selecting the new copies in `frame_edit_selection`.
pub(crate) fn duplicate_selection_in_place(
    app: &mut EditorApp,
    offset: Vec2,
    record_history: bool,
) -> bool {
    refresh_session(&mut app.session, &app.state.project);
    if app.session.frame_edit_selection.is_empty() {
        return false;
    }
    if record_history {
        app.history
            .snapshot_with_session(&app.state.project, &app.session);
    }
    let clip = app.session.frame_edit_clip.take();
    let original = app.session.frame_edit_selection.clone();
    let refs: Vec<_> = original.iter().map(|r| r.reference).collect();
    let frames: Vec<_> = original.iter().map(|r| r.frame).collect();
    let Some(mapped) = materialize_refs(&mut app.state.project, &refs, &frames) else {
        return false;
    };
    let mut created = Vec::new();
    for ((orig, reference), frame) in original.iter().zip(mapped).zip(frames) {
        let Some(mut cloned) = app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == reference.q0rg_id)
            .and_then(|q| q.layers.iter().find(|l| l.layer_id == reference.layer_id))
            .and_then(|l| l.placements.get(reference.placement_idx))
            .cloned()
        else {
            continue;
        };
        cloned.frame = frame;
        if cloned.instance_id != 0 {
            cloned.instance_id = fresh_instance_id(&app.state.project);
        }
        if crate::tools::is_raw_graphics_placement(&app.state.project, &cloned) {
            if let Some(clip) = clip.as_ref().filter(|c| c.raw_refs.contains(orig)) {
                let area_selection = Selection::RawArea {
                    placements: vec![reference],
                    bounds_min: Vec2::new(clip.rect.0, clip.rect.1),
                    bounds_max: Vec2::new(clip.rect.2, clip.rect.3),
                    clip_region: clip.clip_region.clone(),
                    objects: Vec::new(),
                };
                let clipped_vectors = crate::selection_edit::selected_raw_vectors(
                    &app.state.project,
                    &area_selection,
                );
                for mut item in clipped_vectors {
                    let new_id = crate::tools::next_asset_id_pub(&app.state.project);
                    item.vector.asset_id = new_id;
                    for path in &mut item.vector.paths {
                        for anchor in &mut path.anchors {
                            anchor.point.x += offset.x;
                            anchor.point.y += offset.y;
                            if let Some(h) = &mut anchor.in_handle {
                                h.x += offset.x;
                                h.y += offset.y;
                            }
                            if let Some(h) = &mut anchor.out_handle {
                                h.x += offset.x;
                                h.y += offset.y;
                            }
                        }
                    }
                    app.state.project.assets.push(Asset::Vector(item.vector));
                    #[cfg(feature = "appearance-mask-eraser")]
                    if let Some(appearance) = item.appearance {
                        app.state.project.asset_appearances.insert(
                            new_id,
                            crate::appearance::transform_appearance(
                                &appearance,
                                Affine {
                                    tx: offset.x,
                                    ty: offset.y,
                                    ..Affine::IDENTITY
                                },
                            ),
                        );
                    }
                    let mut piece = cloned.clone();
                    if piece.instance_id != 0 {
                        piece.instance_id = fresh_instance_id(&app.state.project);
                    }
                    piece.target = Target::Asset(new_id);
                    if let Some(layer) = app
                        .state
                        .project
                        .q0rgs
                        .iter_mut()
                        .find(|q| q.q0rg_id == reference.q0rg_id)
                        .and_then(|q| {
                            q.layers
                                .iter_mut()
                                .find(|l| l.layer_id == reference.layer_id)
                        })
                    {
                        layer.ensure_explicit_keyframe(frame);
                        let new_idx = layer.placements.len();
                        layer.placements.push(piece);
                        created.push(FrameRef {
                            reference: PlacementRef {
                                q0rg_id: reference.q0rg_id,
                                layer_id: reference.layer_id,
                                placement_idx: new_idx,
                            },
                            frame,
                        });
                    }
                }
                continue;
            }
            if let Target::Asset(asset_id) = cloned.target {
                if let Some(Asset::Vector(mut vector)) = app
                    .state
                    .project
                    .assets
                    .iter()
                    .find(|a| a.id() == asset_id)
                    .cloned()
                {
                    let new_id = crate::tools::next_asset_id_pub(&app.state.project);
                    vector.asset_id = new_id;
                    for path in &mut vector.paths {
                        for anchor in &mut path.anchors {
                            anchor.point.x += offset.x;
                            anchor.point.y += offset.y;
                            if let Some(h) = &mut anchor.in_handle {
                                h.x += offset.x;
                                h.y += offset.y;
                            }
                            if let Some(h) = &mut anchor.out_handle {
                                h.x += offset.x;
                                h.y += offset.y;
                            }
                        }
                    }
                    app.state.project.assets.push(Asset::Vector(vector));
                    #[cfg(feature = "appearance-mask-eraser")]
                    if let Some(appearance) =
                        app.state.project.asset_appearances.get(&asset_id).cloned()
                    {
                        app.state.project.asset_appearances.insert(
                            new_id,
                            crate::appearance::transform_appearance(
                                &appearance,
                                Affine {
                                    tx: offset.x,
                                    ty: offset.y,
                                    ..Affine::IDENTITY
                                },
                            ),
                        );
                    }
                    cloned.target = Target::Asset(new_id);
                }
            }
        } else {
            cloned.transform.tx += offset.x;
            cloned.transform.ty += offset.y;
        }
        if let Some(layer) = app
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == reference.q0rg_id)
            .and_then(|q| {
                q.layers
                    .iter_mut()
                    .find(|l| l.layer_id == reference.layer_id)
            })
        {
            layer.ensure_explicit_keyframe(frame);
            let new_idx = layer.placements.len();
            layer.placements.push(cloned);
            created.push(FrameRef {
                reference: PlacementRef {
                    q0rg_id: reference.q0rg_id,
                    layer_id: reference.layer_id,
                    placement_idx: new_idx,
                },
                frame,
            });
        }
    }
    if created.is_empty() {
        return false;
    }
    app.session.frame_edit_selection = created;
    sync_selection(app);
    app.state.mark_dirty();
    app.textures.invalidate();
    true
}

/// Reorders selected items within each `(q0rg_id, layer_id, frame)` group
/// (Bring to Front / Send to Back / Bring Forward / Send Backward).
pub(crate) fn reorder_selection(app: &mut EditorApp, to_front: bool, one_step: bool) -> bool {
    refresh_session(&mut app.session, &app.state.project);
    if app.session.frame_edit_selection.is_empty() {
        app.session.status = "select objects to change their drawing order".to_string();
        return false;
    }
    if app.session.frame_edit_selection.iter().any(|r| {
        app.state
            .project
            .layer_is_locked(r.reference.q0rg_id, r.reference.layer_id)
    }) {
        app.session.status = "layer is locked".to_string();
        return false;
    }
    let build_orders = |project: &ProjectV2, items: &[FrameRef]| {
        let mut groups: BTreeMap<(u16, u16, u16), BTreeSet<usize>> = BTreeMap::new();
        for item in items {
            groups
                .entry((item.reference.q0rg_id, item.reference.layer_id, item.frame))
                .or_default()
                .insert(item.reference.placement_idx);
        }
        let mut orders = Vec::new();
        for ((q0rg_id, layer_id, frame), selected) in groups {
            let Some(layer) = project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == q0rg_id)
                .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id))
            else {
                continue;
            };
            let slots: Vec<usize> = crate::render::active_placements_at(layer, frame)
                .into_iter()
                .map(|(index, _)| index)
                .collect();
            let mut order = slots.clone();
            if one_step {
                if to_front {
                    for index in (0..order.len().saturating_sub(1)).rev() {
                        if selected.contains(&order[index]) && !selected.contains(&order[index + 1])
                        {
                            order.swap(index, index + 1);
                        }
                    }
                } else {
                    for index in 1..order.len() {
                        if selected.contains(&order[index]) && !selected.contains(&order[index - 1])
                        {
                            order.swap(index, index - 1);
                        }
                    }
                }
            } else {
                order.sort_by_key(|index| selected.contains(index) == to_front);
            }
            if order != slots {
                orders.push((q0rg_id, layer_id, frame, slots, order));
            }
        }
        orders
    };

    if build_orders(&app.state.project, &app.session.frame_edit_selection).is_empty() {
        app.session.status = "objects are already at the edge of the drawing order".to_string();
        return false;
    }
    app.history
        .snapshot_with_session(&app.state.project, &app.session);
    let refs: Vec<_> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.reference)
        .collect();
    let frames: Vec<_> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.frame)
        .collect();
    let Some(mapped) = materialize_refs(&mut app.state.project, &refs, &frames) else {
        app.session.status = "could not change drawing order".to_string();
        return false;
    };
    let mut items: Vec<FrameRef> = mapped
        .into_iter()
        .zip(frames)
        .map(|(reference, frame)| FrameRef { reference, frame })
        .collect();
    let orders = build_orders(&app.state.project, &items);
    for (q0rg_id, layer_id, frame, slots, order) in orders {
        let Some(layer) = app
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
            .and_then(|q| q.layers.iter_mut().find(|l| l.layer_id == layer_id))
        else {
            continue;
        };
        let placements: Vec<_> = order
            .iter()
            .map(|index| layer.placements[*index].clone())
            .collect();
        for item in items.iter_mut().filter(|i| {
            i.reference.q0rg_id == q0rg_id && i.reference.layer_id == layer_id && i.frame == frame
        }) {
            if let Some(pos) = order
                .iter()
                .position(|index| *index == item.reference.placement_idx)
            {
                item.reference.placement_idx = slots[pos];
            }
        }
        for (slot, placement) in slots.into_iter().zip(placements) {
            layer.placements[slot] = placement;
        }
    }
    app.session.frame_edit_selection = items;
    sync_selection(app);
    app.state.mark_dirty();
    app.textures.invalidate();
    app.session.status = match (to_front, one_step) {
        (true, false) => "brought to front",
        (false, false) => "sent to back",
        (true, true) => "brought forward",
        (false, true) => "sent backward",
    }
    .to_string();
    true
}

/// Prepares writable raw vector asset IDs for all selected raw placements in
/// Edit frames across all their frames.
fn prepare_selected_raw_assets(app: &mut EditorApp) -> BTreeSet<u16> {
    refresh_session(&mut app.session, &app.state.project);
    materialize_clip_if_needed(app);
    let refs: Vec<_> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.reference)
        .collect();
    let frames: Vec<_> = app
        .session
        .frame_edit_selection
        .iter()
        .map(|r| r.frame)
        .collect();
    if let Some(mapped) = materialize_refs(&mut app.state.project, &refs, &frames) {
        for (item, new_ref) in app.session.frame_edit_selection.iter_mut().zip(mapped) {
            item.reference = new_ref;
        }
        sync_selection(app);
    }
    let mut groups: BTreeMap<(u16, u16, u16), BTreeSet<u16>> = BTreeMap::new();
    for r in &app.session.frame_edit_selection {
        if let Some(p) = placement(app, *r) {
            if crate::tools::is_raw_graphics_placement(&app.state.project, &p) {
                if let Target::Asset(id) = p.target {
                    if app
                        .state
                        .project
                        .assets
                        .iter()
                        .any(|a| a.id() == id && matches!(a, Asset::Vector(_)))
                    {
                        groups
                            .entry((r.reference.q0rg_id, r.reference.layer_id, r.frame))
                            .or_default()
                            .insert(id);
                    }
                }
            }
        }
    }
    let mut writable = BTreeSet::new();
    for ((q, l, f), ids) in groups {
        writable.extend(
            crate::brush::prepare_writable_raw_assets(&mut app.state.project, q, l, f, &ids)
                .into_values(),
        );
    }
    writable
}

/// Paints fill color / gradient on every selected raw vector across frames.
pub(crate) fn paint_selected_fills(
    app: &mut EditorApp,
    paint: crate::tools::FillPaint<'_>,
) -> bool {
    let asset_ids = prepare_selected_raw_assets(app);
    if asset_ids.is_empty() {
        return false;
    }
    let mut changed = false;
    let project = &mut app.state.project;
    for &asset_id in &asset_ids {
        let Some(Asset::Vector(vector)) = project
            .assets
            .iter_mut()
            .find(|asset| asset.id() == asset_id)
        else {
            continue;
        };
        if vector.fill.is_none() {
            continue;
        }
        match &paint {
            crate::tools::FillPaint::Color(color) => {
                if vector.fill != Some(*color) {
                    vector.fill = Some(*color);
                    changed = true;
                }
                changed |= crate::tools::clear_fill_gradient(project, asset_id);
            }
            crate::tools::FillPaint::Gradient { pick: None, .. } => {
                changed |= crate::tools::clear_fill_gradient(project, asset_id);
            }
            crate::tools::FillPaint::Gradient {
                pick: Some(pick),
                refit,
            } => {
                let bounds = crate::paint::vector_bounds(vector)
                    .unwrap_or((Vec2::new(-50.0, -50.0), Vec2::new(50.0, 50.0)));
                let appearance = project
                    .asset_appearances
                    .entry(asset_id)
                    .or_insert_with(crate::tools::plain_appearance);
                let current_effective = crate::paint::effective_fill_gradient(appearance);
                let fill = match (current_effective.as_ref(), refit) {
                    (Some(old), false) if old.kind == pick.kind => q0s_format::v2::GradientFill {
                        kind: pick.kind,
                        stops: pick.stops.clone(),
                        transform: old.transform,
                    },
                    _ => pick.fit(bounds),
                };
                if current_effective.as_ref() != Some(&fill) {
                    crate::paint::set_fill_gradient_local(appearance, fill);
                    changed = true;
                }
            }
        }
    }
    if changed {
        app.textures.invalidate_assets(asset_ids);
        app.state.mark_dirty();
    }
    changed
}

/// Restyles strokes (color, width, cap, join) on every selected raw vector
/// across frames.
pub(crate) fn restyle_selected_strokes(
    app: &mut EditorApp,
    restyle: impl Fn(&mut VStroke),
) -> bool {
    let asset_ids = prepare_selected_raw_assets(app);
    if asset_ids.is_empty() {
        return false;
    }
    let mut changed = false;
    for &asset_id in &asset_ids {
        let Some(Asset::Vector(vector)) = app
            .state
            .project
            .assets
            .iter_mut()
            .find(|asset| asset.id() == asset_id)
        else {
            continue;
        };
        let Some(stroke) = vector.stroke.as_mut() else {
            continue;
        };
        let before = *stroke;
        restyle(stroke);
        stroke.width = stroke.width.clamp(0.1, 64.0);
        if *stroke != before {
            changed = true;
        }
    }
    if changed {
        app.textures.invalidate_assets(asset_ids);
        app.state.mark_dirty();
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use q0s_format::v2::{
        Anchor, GradientFill, GradientKind, GradientStop, Path as VPath, PlacementFx, Rgba,
        Stroke as VectorStroke, Tween,
    };

    fn rect_vector(
        asset_id: u16,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        fill: Option<Rgba>,
        stroke: Option<VectorStroke>,
    ) -> Asset {
        Asset::Vector(VectorAsset {
            asset_id,
            paths: vec![VPath {
                anchors: vec![
                    Anchor {
                        point: Vec2::new(x, y),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(x + w, y),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(x + w, y + h),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(x, y + h),
                        in_handle: None,
                        out_handle: None,
                    },
                ],
                closed: true,
            }],
            fill,
            stroke,
        })
    }

    fn make_multiframe_app() -> EditorApp {
        let mut app = EditorApp::default();
        let red = Rgba {
            r: 220,
            g: 40,
            b: 40,
            a: 255,
        };
        let blue = Rgba {
            r: 40,
            g: 80,
            b: 220,
            a: 255,
        };
        let stroke = VectorStroke {
            color: Rgba {
                r: 20,
                g: 20,
                b: 20,
                a: 255,
            },
            width: 3.0,
            cap: q0s_format::geom::CapShape::Round,
            join: q0s_format::geom::JoinShape::Round,
        };
        app.state.project.assets.push(rect_vector(
            10,
            10.0,
            10.0,
            40.0,
            40.0,
            Some(red),
            Some(stroke),
        ));
        app.state.project.assets.push(rect_vector(
            11,
            200.0,
            10.0,
            40.0,
            40.0,
            Some(blue),
            Some(stroke),
        ));
        app.state
            .project
            .assets
            .push(rect_vector(12, 10.0, 200.0, 40.0, 40.0, Some(red), None));

        let q0rg = app.state.project.q0rgs.first_mut().unwrap();
        q0rg.frame_count = 5;
        let layer = q0rg.layers.first_mut().unwrap();
        layer.ensure_explicit_keyframe(0);
        layer.ensure_explicit_keyframe(2);
        layer.placements = vec![
            Placement {
                frame: 0,
                target: Target::Asset(10),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
            Placement {
                frame: 0,
                target: Target::Asset(12),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
            Placement {
                frame: 2,
                target: Target::Asset(11),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
        ];
        app.session.current_q0rg_id = q0rg.q0rg_id;
        app.session.current_layer_id = layer.layer_id;
        app.session.current_frame = 0;
        app.session.onion.before = 0;
        app.session.onion.after = 3;
        app
    }

    #[test]
    fn enable_preserves_raw_vector_path_selection() {
        let mut app = make_multiframe_app();
        let q0rg_id = app.session.current_q0rg_id;
        let layer_id = app.session.current_layer_id;
        app.session.selection = Selection::Paths(vec![crate::state::PathRef {
            q0rg_id,
            layer_id,
            placement_idx: 0,
            path_idx: 0,
        }]);
        enable(&mut app);
        assert!(app.session.onion.edit_frames);
        assert_eq!(app.session.frame_edit_selection.len(), 1);
        assert_eq!(
            app.session.frame_edit_selection[0].reference.placement_idx,
            0
        );
        assert_eq!(app.session.frame_edit_selection[0].frame, 0);
    }

    #[test]
    fn subselect_and_drawing_tools_do_not_get_hijacked_by_frame_edit_overlay() {
        let mut app = make_multiframe_app();
        enable(&mut app);
        app.session.current_tool = Tool::Select;
        assert!(owns_selection_overlay(&app));
        app.session.current_tool = Tool::Lasso;
        assert!(owns_selection_overlay(&app));
        app.session.current_tool = Tool::Subselect;
        assert!(!owns_selection_overlay(&app));
        app.session.current_tool = Tool::Brush;
        assert!(!owns_selection_overlay(&app));
    }

    #[test]
    fn lasso_selects_only_objects_inside_polygon_across_frames() {
        let mut app = make_multiframe_app();
        enable(&mut app);
        // Polygon covering frame 0's (10..50, 10..50) and frame 2's (200..240, 10..50),
        // excluding frame 0's (10..50, 200..240).
        let lasso = vec![
            Vec2::new(0.0, 0.0),
            Vec2::new(260.0, 0.0),
            Vec2::new(260.0, 70.0),
            Vec2::new(0.0, 70.0),
        ];
        let hits = hits_in_lasso(&mut app, &lasso);
        assert_eq!(hits.len(), 2);
        assert!(hits
            .iter()
            .any(|h| h.frame == 0 && h.reference.placement_idx == 0));
        assert!(hits
            .iter()
            .any(|h| h.frame == 2 && h.reference.placement_idx == 2));
    }

    #[test]
    fn copy_cut_duplicate_and_reorder_work_across_frames() {
        let mut app = make_multiframe_app();
        enable(&mut app);
        select_all(&mut app);
        assert_eq!(app.session.frame_edit_selection.len(), 3);

        // Copy across frames succeeds and captures all 3 items.
        let clip = capture_clipboard(&mut app);
        assert_eq!(clip.raw_vectors.len(), 3);

        // Duplicate across frames creates 3 fresh copies on their own frames.
        assert!(duplicate_selection_in_place(
            &mut app,
            Vec2::new(15.0, 5.0),
            true
        ));
        assert_eq!(app.session.frame_edit_selection.len(), 3);
        let q0rg = app.state.project.q0rgs.first().unwrap();
        let layer = q0rg.layers.first().unwrap();
        assert_eq!(layer.placements.len(), 6);
        assert_eq!(
            app.session
                .frame_edit_selection
                .iter()
                .filter(|r| r.frame == 0)
                .count(),
            2
        );
        assert_eq!(
            app.session
                .frame_edit_selection
                .iter()
                .filter(|r| r.frame == 2)
                .count(),
            1
        );

        // Reorder selected items on frame 0 via SendToBack.
        let first_f0 = app
            .session
            .frame_edit_selection
            .iter()
            .find(|r| r.frame == 0)
            .copied()
            .unwrap();
        app.session.frame_edit_selection = vec![first_f0];
        sync_selection(&mut app);
        assert!(reorder_selection(&mut app, false, false));
        assert_eq!(
            app.session.frame_edit_selection[0].reference.placement_idx,
            0
        );

        // Cut via EditorApp::handle works across frames without blocking.
        select_all(&mut app);
        let ctx = Context::default();
        app.handle(&ctx, Action::CutSelection);
        assert!(app.session.frame_edit_selection.is_empty());
        assert_eq!(app.state.project.q0rgs[0].layers[0].placements.len(), 0);
    }

    #[test]
    fn paint_and_restyle_update_raw_vectors_across_multiple_frames() {
        let mut app = make_multiframe_app();
        enable(&mut app);
        select_all(&mut app);
        let green = Rgba {
            r: 30,
            g: 210,
            b: 60,
            a: 255,
        };
        assert!(crate::tools::set_selected_fill(&mut app, green));
        assert!(crate::tools::restyle_selected_strokes(&mut app, |s| s
            .width =
            7.5));

        for asset_id in [10_u16, 11, 12] {
            let Some(Asset::Vector(v)) =
                app.state.project.assets.iter().find(|a| a.id() == asset_id)
            else {
                panic!("missing asset {asset_id}");
            };
            assert_eq!(v.fill, Some(green));
            if let Some(s) = v.stroke {
                assert!((s.width - 7.5).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn transform_moves_fill_gradient_and_single_frame_command_runs_on_non_playhead_frame() {
        let mut app = make_multiframe_app();
        app.state.project.asset_appearances.insert(
            11,
            q0s_format::v2::VectorAppearance {
                fill_gradient: Some(GradientFill {
                    kind: GradientKind::Linear,
                    stops: vec![
                        GradientStop {
                            position: 0.0,
                            color: Rgba {
                                r: 255,
                                g: 0,
                                b: 0,
                                a: 255,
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
                        tx: 220.0,
                        ty: 30.0,
                        ..Affine::IDENTITY
                    },
                }),
                ..crate::tools::plain_appearance()
            },
        );
        enable(&mut app);
        // Select ONLY the frame-2 object while playhead stays on frame 0.
        let f2 = candidates(&app).into_iter().find(|r| r.frame == 2).unwrap();
        app.session.frame_edit_selection = vec![f2];
        sync_selection(&mut app);
        assert_eq!(single_selected_frame(&mut app), Some(2));

        // Nudge by (+50, +25) -> gradient transform must move by (+50, +25) too!
        assert!(nudge(&mut app, Vec2::new(50.0, 25.0)));
        let moved_grad = app
            .state
            .project
            .asset_appearances
            .get(&11)
            .and_then(|a| a.fill_gradient.as_ref())
            .expect("gradient preserved");
        assert!((moved_grad.transform.tx - 270.0).abs() < 1e-3);
        assert!((moved_grad.transform.ty - 55.0).abs() < 1e-3);

        // Single-frame command on frame 2 while playhead is on frame 0 runs seamlessly
        // and leaves playhead on frame 0.
        let ctx = Context::default();
        app.handle(&ctx, Action::ConvertStrokeToFill);
        assert_eq!(app.session.current_frame, 0);
        assert!(app.session.onion.edit_frames);
        assert!(!app.session.status.contains("exit Edit frames"));
    }

    #[test]
    fn flip_raw_graphics_reflects_asymmetric_polygon_and_preserves_selection() {
        let mut app = EditorApp::default();
        app.open_online_project(app.state.project.clone());
        // Right triangle with apex on the left: (0,0), (100,0), (0,100) -> centroid/bounds x in [0, 100].
        // Flipping horizontally around x=50 moves apex (0,100) to (100,100).
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 10,
            paths: vec![VPath {
                anchors: vec![
                    Anchor {
                        point: Vec2::new(0.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(100.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(0.0, 100.0),
                        in_handle: None,
                        out_handle: None,
                    },
                ],
                closed: true,
            }],
            fill: Some(Rgba {
                r: 220,
                g: 60,
                b: 60,
                a: 255,
            }),
            stroke: None,
        }));
        let q0rg = app.state.project.q0rgs.first_mut().unwrap();
        let q0rg_id = q0rg.q0rg_id;
        let layer = q0rg.layers.first_mut().unwrap();
        let layer_id = layer.layer_id;
        layer.placements = vec![Placement {
            frame: 0,
            target: Target::Asset(10),
            transform: Transform2D::IDENTITY,
            fx: PlacementFx::default(),
            tween: Tween::None,
            pivot: None,
            instance_id: 0,
        }];
        app.session.current_q0rg_id = q0rg_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;
        app.session.selection = Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx: 0,
            path_idx: 0,
        };

        assert!(crate::tools::flip_selected_placements(&mut app, true));
        let Asset::Vector(flipped) = app
            .state
            .project
            .assets
            .iter()
            .find(|a| a.id() == 10)
            .expect("flipped asset")
        else {
            panic!("expected vector");
        };
        let bottom_vertex = flipped.paths[0]
            .anchors
            .iter()
            .find(|a| (a.point.y - 100.0).abs() < 1e-2)
            .expect("bottom vertex");
        assert!(
            (bottom_vertex.point.x - 100.0).abs() < 1e-2,
            "horizontal flip should reflect (0, 100) to (100, 100), got {:?}",
            bottom_vertex.point
        );
        assert!(matches!(app.session.selection, Selection::Path { .. }));
    }

    #[test]
    fn mass_replace_q0rg_in_edit_frames_replaces_across_frames_in_one_undo() {
        let mut app = EditorApp::default();
        app.open_online_project(app.state.project.clone());
        let red = Rgba {
            r: 220,
            g: 40,
            b: 40,
            a: 255,
        };
        let green = Rgba {
            r: 40,
            g: 200,
            b: 80,
            a: 255,
        };
        app.state
            .project
            .assets
            .push(rect_vector(10, 0.0, 0.0, 40.0, 40.0, Some(red), None));
        app.state
            .project
            .assets
            .push(rect_vector(11, 0.0, 0.0, 40.0, 40.0, Some(green), None));

        let sym_a_id = 100;
        let sym_b_id = 101;
        app.state.project.q0rgs.push(q0s_format::v2::Q0rg {
            q0rg_id: sym_a_id,
            name: "SymA".to_string(),
            frame_count: 1,
            layers: vec![q0s_format::v2::Layer {
                layer_id: 1,
                name: "Layer 1".to_string(),
                timeline_frame_count: None,
                placements: vec![Placement {
                    frame: 0,
                    target: Target::Asset(10),
                    transform: Transform2D::IDENTITY,
                    fx: PlacementFx::default(),
                    tween: Tween::None,
                    pivot: None,
                    instance_id: 0,
                }],
                explicit_keyframes: vec![0],
            }],
            script: String::new(),
        });
        app.state.project.q0rgs.push(q0s_format::v2::Q0rg {
            q0rg_id: sym_b_id,
            name: "SymB".to_string(),
            frame_count: 1,
            layers: vec![q0s_format::v2::Layer {
                layer_id: 1,
                name: "Layer 1".to_string(),
                timeline_frame_count: None,
                placements: vec![Placement {
                    frame: 0,
                    target: Target::Asset(11),
                    transform: Transform2D::IDENTITY,
                    fx: PlacementFx::default(),
                    tween: Tween::None,
                    pivot: None,
                    instance_id: 0,
                }],
                explicit_keyframes: vec![0],
            }],
            script: String::new(),
        });

        let scene = app.state.project.q0rgs.first_mut().unwrap();
        let scene_id = scene.q0rg_id;
        scene.frame_count = 4;
        let layer = scene.layers.first_mut().unwrap();
        let layer_id = layer.layer_id;
        layer.ensure_explicit_keyframe(0);
        layer.ensure_explicit_keyframe(2);
        layer.placements = vec![
            Placement {
                frame: 0,
                target: Target::Q0rg(sym_a_id),
                transform: Transform2D {
                    tx: 20.0,
                    ty: 20.0,
                    ..Transform2D::IDENTITY
                },
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 1,
            },
            Placement {
                frame: 2,
                target: Target::Q0rg(sym_a_id),
                transform: Transform2D {
                    tx: 120.0,
                    ty: 20.0,
                    ..Transform2D::IDENTITY
                },
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 2,
            },
        ];
        app.session.current_q0rg_id = scene_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;
        app.session.onion.before = 0;
        app.session.onion.after = 3;

        enable(&mut app);
        select_all(&mut app);
        assert_eq!(app.session.frame_edit_selection.len(), 2);
        assert_eq!(app.replaceable_symbol_count_in_selection(), 2);
        app.open_replace_q0rg_dialog_for_selection();
        assert!(app.apply_pending_q0rg_replacement(sym_b_id));

        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(
            layer
                .placements
                .iter()
                .all(|p| p.target == Target::Q0rg(sym_b_id)),
            "all selected symbols across frames must be replaced with SymB"
        );
        assert_eq!(layer.placements.len(), 2);

        // Single Undo restores both frames back to SymA.
        app.handle(&Context::default(), Action::Undo);
        let layer = &app.state.project.q0rgs[0].layers[0];
        assert!(
            layer
                .placements
                .iter()
                .all(|p| p.target == Target::Q0rg(sym_a_id)),
            "single Undo must restore every replaced symbol"
        );
    }

    #[test]
    fn marquee_partial_clip_in_edit_frames_cuts_only_selected_portion_across_frames() {
        let mut app = EditorApp::default();
        let red = Rgba {
            r: 220,
            g: 40,
            b: 40,
            a: 255,
        };
        let blue = Rgba {
            r: 40,
            g: 80,
            b: 220,
            a: 255,
        };
        app.state
            .project
            .assets
            .push(rect_vector(10, 0.0, 0.0, 100.0, 100.0, Some(red), None));
        app.state
            .project
            .assets
            .push(rect_vector(11, 0.0, 0.0, 100.0, 100.0, Some(blue), None));

        let q0rg = app.state.project.q0rgs.first_mut().unwrap();
        let q0rg_id = q0rg.q0rg_id;
        q0rg.frame_count = 4;
        let layer = q0rg.layers.first_mut().unwrap();
        let layer_id = layer.layer_id;
        layer.ensure_explicit_keyframe(0);
        layer.ensure_explicit_keyframe(2);
        layer.placements = vec![
            Placement {
                frame: 0,
                target: Target::Asset(10),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
            Placement {
                frame: 2,
                target: Target::Asset(11),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
        ];
        app.session.current_q0rg_id = q0rg_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;
        app.session.onion.before = 0;
        app.session.onion.after = 3;
        enable(&mut app);

        // Simulate marquee over ONLY the right half (x in 50..120, y in -10..110).
        let rect = (50.0, -10.0, 120.0, 110.0);
        let hits = candidates(&app);
        finalize_region_selection(&mut app, Vec::new(), hits, rect, None);
        assert!(
            app.session.frame_edit_clip.is_some(),
            "partial marquee over raw graphics must activate frame_edit_clip"
        );
        let bounds = selected_bounds(&mut app).expect("clipped bounds");
        assert!(
            (bounds.0 - 50.0).abs() < 1.5 && (bounds.2 - 100.0).abs() < 1.5,
            "selected bounds should reflect clipped right half [50, 100], got {bounds:?}"
        );

        // Nudge by (+40, 0): should cut ONLY the right half on both frames and move it to [90, 140],
        // leaving the left half [0, 50] intact on both frames!
        assert!(nudge(&mut app, Vec2::new(40.0, 0.0)));
        assert!(app.session.frame_edit_clip.is_none());
        for frame in [0_u16, 2_u16] {
            let layer = &app.state.project.q0rgs[0].layers[0];
            let frame_placements: Vec<_> = layer
                .placements
                .iter()
                .filter(|p| p.frame == frame)
                .collect();
            assert_eq!(
                frame_placements.len(),
                2,
                "frame {frame} must have both remainder and moved cut piece"
            );
            let mut x_ranges: Vec<(f32, f32)> = frame_placements
                .iter()
                .filter_map(|p| match p.target {
                    Target::Asset(id) => app.state.project.assets.iter().find_map(|a| match a {
                        Asset::Vector(v) if v.asset_id == id => {
                            let surface = crate::tools::raw_selectable_fill_surface(
                                &app.state.project,
                                id,
                                v,
                            );
                            let rect = surface.bounding_rect()?;
                            Some((rect.min().x as f32, rect.max().x as f32))
                        }
                        _ => None,
                    }),
                    _ => None,
                })
                .collect();
            x_ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
            assert!(
                (x_ranges[0].0 - 0.0).abs() < 1.5 && (x_ranges[0].1 - 50.0).abs() < 1.5,
                "frame {frame} uncut remainder should stay at [0, 50], got {:?}",
                x_ranges[0]
            );
            assert!(
                (x_ranges[1].0 - 90.0).abs() < 1.5 && (x_ranges[1].1 - 140.0).abs() < 1.5,
                "frame {frame} moved cut piece should be at [90, 140], got {:?}",
                x_ranges[1]
            );
        }
    }

    #[test]
    fn key_held_gesture_inserts_keyframe_mid_drag_in_edit_frames() {
        let mut app = EditorApp::default();
        let red = Rgba {
            r: 220,
            g: 40,
            b: 40,
            a: 255,
        };
        app.state
            .project
            .assets
            .push(rect_vector(10, 10.0, 10.0, 40.0, 40.0, Some(red), None));
        let q0rg = app.state.project.q0rgs.first_mut().unwrap();
        let q0rg_id = q0rg.q0rg_id;
        q0rg.frame_count = 1;
        let layer = q0rg.layers.first_mut().unwrap();
        let layer_id = layer.layer_id;
        layer.ensure_explicit_keyframe(0);
        layer.placements = vec![Placement {
            frame: 0,
            target: Target::Asset(10),
            transform: Transform2D::IDENTITY,
            fx: PlacementFx::default(),
            tween: Tween::None,
            pivot: None,
            instance_id: 0,
        }];
        app.session.current_q0rg_id = q0rg_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;
        app.session.onion.before = 0;
        app.session.onion.after = 2;
        enable(&mut app);
        select_all(&mut app);

        // Start a live Move gesture in Edit frames and drag by +20 on frame 0.
        let gesture = start_transform_gesture(
            &mut app,
            GroupTransformOperation::Move {
                start_cursor: Vec2::new(30.0, 30.0),
            },
            Vec2::new(30.0, 30.0),
            None,
            true,
        );
        app.session.frame_edit_gesture = Some(gesture);
        if let Some(Gesture::Transform {
            poses, raw, pivot, ..
        }) = app.session.frame_edit_gesture.clone()
        {
            apply(
                &mut app,
                &poses,
                &raw,
                Affine {
                    tx: 20.0,
                    ty: 0.0,
                    ..Affine::IDENTITY
                },
                pivot,
            );
        }

        // Press F6 mid-drag (first key records undo, second simulates fast `record_held` tick)!
        app.handle(&Context::default(), Action::InsertKeyframe);
        assert_eq!(
            app.session.current_frame, 1,
            "F6 mid-drag must advance to frame 1"
        );
        assert!(
            is_transforming(&app),
            "transform gesture must remain active after F6"
        );

        // Continue dragging the SAME gesture to total +50 on frame 1, then trigger
        // a fast non-undo tick (the path `record_held` uses on frames 2..N).
        if let Some(Gesture::Transform {
            poses, raw, pivot, ..
        }) = app.session.frame_edit_gesture.clone()
        {
            apply(
                &mut app,
                &poses,
                &raw,
                Affine {
                    tx: 50.0,
                    ty: 0.0,
                    ..Affine::IDENTITY
                },
                pivot,
            );
        }
        key_held_gesture(&mut app, false);
        assert_eq!(
            app.session.current_frame, 2,
            "fast record tick must advance to frame 2"
        );
        if let Some(Gesture::Transform {
            poses, raw, pivot, ..
        }) = app.session.frame_edit_gesture.clone()
        {
            apply(
                &mut app,
                &poses,
                &raw,
                Affine {
                    tx: 80.0,
                    ty: 0.0,
                    ..Affine::IDENTITY
                },
                pivot,
            );
        }
        app.session.frame_edit_gesture = None;

        let left_edge = |frame: u16| -> f32 {
            let layer = &app.state.project.q0rgs[0].layers[0];
            let p = layer
                .placements
                .iter()
                .find(|p| p.frame == frame)
                .expect("placement at frame");
            let Target::Asset(id) = p.target else {
                panic!("expected raw vector");
            };
            let Asset::Vector(v) = app
                .state
                .project
                .assets
                .iter()
                .find(|a| a.id() == id)
                .expect("vector asset")
            else {
                panic!("expected vector");
            };
            crate::paint::vector_bounds(v).unwrap().0.x
        };
        assert!(
            (left_edge(0) - 30.0).abs() < 1e-2,
            "frame 0 must remain frozen at 10 + 20 = 30, got {}",
            left_edge(0)
        );
        assert!(
            (left_edge(1) - 60.0).abs() < 1e-2,
            "frame 1 must remain frozen at 10 + 50 = 60, got {}",
            left_edge(1)
        );
        assert!(
            (left_edge(2) - 90.0).abs() < 1e-2,
            "frame 2 must carry the fast record tick on to 10 + 80 = 90, got {}",
            left_edge(2)
        );
    }
}
