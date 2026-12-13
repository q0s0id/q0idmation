use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use geo::{Area, BooleanOps, MultiPolygon};
use q0s_format::v2::{
    Asset, Path as VPath, Placement, ProjectV2, Target, Transform2D, Tween, Vec2, VectorAsset,
};

use crate::state::{ClipboardPayload, PathRef, PlacementRef, RawVectorClipboard, Selection};

#[derive(Debug, Clone, Default)]
pub struct PasteResult {
    pub objects: Vec<PlacementRef>,
    pub raw_paths: Vec<PathRef>,
    pub raw_placements: Vec<PlacementRef>,
    pub raw_bounds: Option<(Vec2, Vec2)>,
}

pub fn selection_can_clip(selection: &Selection) -> bool {
    match selection {
        Selection::Placement { .. } | Selection::Path { .. } | Selection::StrokeSegment(_) => true,
        Selection::Paths(items) => !items.is_empty(),
        Selection::RawParts {
            fills,
            strokes,
            stroke_segments,
            objects,
        } => {
            !fills.is_empty()
                || !strokes.is_empty()
                || !stroke_segments.is_empty()
                || !objects.is_empty()
        }
        Selection::Multi(items) => !items.is_empty(),
        Selection::Mixed { paths, objects } => !paths.is_empty() || !objects.is_empty(),
        Selection::RawArea {
            placements,
            objects,
            ..
        } => !placements.is_empty() || !objects.is_empty(),
        Selection::None
        | Selection::Asset(_)
        | Selection::Q0rg(_)
        | Selection::PathPoints { .. }
        | Selection::SubselectPoints { .. } => false,
    }
}

pub fn capture_clipboard(project: &ProjectV2, selection: &Selection) -> ClipboardPayload {
    let placements = selected_object_placements(project, selection);
    let raw_vectors = selected_raw_vectors(project, selection);
    let artwork_center = clipboard_artwork_bounds(project, &placements, &raw_vectors)
        .map(|(min, max)| Vec2::new((min.x + max.x) * 0.5, (min.y + max.y) * 0.5));
    ClipboardPayload {
        placements,
        raw_vectors,
        artwork_center,
        timeline: None,
    }
}

fn union_vec_bounds(
    left: Option<(Vec2, Vec2)>,
    right: Option<(Vec2, Vec2)>,
) -> Option<(Vec2, Vec2)> {
    match (left, right) {
        (Some((a_min, a_max)), Some((b_min, b_max))) => Some((
            Vec2::new(a_min.x.min(b_min.x), a_min.y.min(b_min.y)),
            Vec2::new(a_max.x.max(b_max.x), a_max.y.max(b_max.y)),
        )),
        (Some(bounds), None) | (None, Some(bounds)) => Some(bounds),
        (None, None) => None,
    }
}

fn raw_clipboard_bounds(source: &RawVectorClipboard) -> Option<(Vec2, Vec2)> {
    #[cfg(feature = "appearance-mask-eraser")]
    if let Some(appearance) = source.appearance.as_ref() {
        let indices: Vec<usize> = (0..source.vector.paths.len()).collect();
        if let Some((min_x, min_y, max_x, max_y)) =
            crate::appearance::fast_visible_material_bounds_for_paths(
                &source.vector,
                Some(appearance),
                &indices,
            )
        {
            return Some((Vec2::new(min_x, min_y), Vec2::new(max_x, max_y)));
        }
    }

    let mut bounds: Option<(Vec2, Vec2)> = None;
    for path in &source.vector.paths {
        for point in crate::render::flatten_path(path) {
            let point_bounds = Some((point, point));
            bounds = union_vec_bounds(bounds, point_bounds);
        }
    }
    let (mut min, mut max) = bounds?;
    if let Some(stroke) = source.vector.stroke {
        let pad = stroke.width.max(0.0) * 0.5;
        min.x -= pad;
        min.y -= pad;
        max.x += pad;
        max.y += pad;
    }
    Some((min, max))
}

fn clipboard_artwork_bounds(
    project: &ProjectV2,
    placements: &[Placement],
    raw_vectors: &[RawVectorClipboard],
) -> Option<(Vec2, Vec2)> {
    let raw_bounds = raw_vectors.iter().fold(None, |bounds, source| {
        union_vec_bounds(bounds, raw_clipboard_bounds(source))
    });
    placements.iter().fold(raw_bounds, |bounds, placement| {
        let placement_bounds = crate::render::placement_bbox(project, placement)
            .map(|(min_x, min_y, max_x, max_y)| (Vec2::new(min_x, min_y), Vec2::new(max_x, max_y)));
        union_vec_bounds(bounds, placement_bounds)
    })
}

pub fn paste_offset_for_target(payload: &ClipboardPayload, target_center: Vec2) -> Vec2 {
    payload
        .artwork_center
        .map_or(Vec2::new(0.0, 0.0), |center| {
            Vec2::new(target_center.x - center.x, target_center.y - center.y)
        })
}

pub fn selected_object_refs(project: &ProjectV2, selection: &Selection) -> Vec<PlacementRef> {
    let refs: Vec<PlacementRef> = match selection {
        Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        } => vec![PlacementRef {
            q0rg_id: *q0rg_id,
            layer_id: *layer_id,
            placement_idx: *placement_idx,
        }],
        Selection::Multi(items) => items.clone(),
        Selection::Mixed { objects, .. } => objects.clone(),
        Selection::RawArea { objects, .. } | Selection::RawParts { objects, .. } => objects.clone(),
        _ => Vec::new(),
    };
    let mut refs: Vec<_> = refs
        .into_iter()
        .filter(|reference| placement_clone(project, *reference).is_some())
        .collect();
    refs.sort_by_key(|reference| {
        let q0rg_order = project
            .q0rgs
            .iter()
            .position(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .unwrap_or(usize::MAX);
        let layer_order = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter()
                    .position(|layer| layer.layer_id == reference.layer_id)
            })
            .unwrap_or(usize::MAX);
        (q0rg_order, layer_order, reference.placement_idx)
    });
    refs.dedup();
    refs
}

/// The selected objects as they show on the stage: an object on a parented
/// layer is kept relative to its parent, and is copied with its parent's
/// place taken in, so it pastes where it was seen.
fn selected_object_placements(project: &ProjectV2, selection: &Selection) -> Vec<Placement> {
    selected_object_refs(project, selection)
        .into_iter()
        .filter_map(|reference| {
            let mut placement = placement_clone(project, reference)?;
            if let Some(world) = q0s_format::parenting::parent_world(
                project,
                reference.q0rg_id,
                reference.layer_id,
                placement.frame,
            )
            .map(|parent| {
                q0s_format::transform::Affine::compose(
                    parent,
                    q0s_format::transform::Affine::from_transform(placement.transform),
                )
            })
            .and_then(q0s_format::parenting::affine_to_transform)
            {
                placement.transform = world;
            }
            Some(placement)
        })
        .collect()
}

pub(crate) fn selected_raw_vectors(
    project: &ProjectV2,
    selection: &Selection,
) -> Vec<RawVectorClipboard> {
    if let Selection::RawParts {
        fills,
        strokes,
        stroke_segments,
        ..
    } = selection
    {
        let mut vectors = selected_raw_vectors(project, &Selection::Paths(fills.clone()));
        for source in &mut vectors {
            // Whole-path legacy selections may refer to stroke-only artwork.
            if source.vector.fill.is_some() {
                source.vector.stroke = None;
            }
        }
        let mut outlines = selected_raw_vectors(project, &Selection::Paths(strokes.clone()));
        for source in &mut outlines {
            if source.vector.stroke.is_some() {
                source.vector.fill = None;
                source.appearance = None;
            }
        }
        vectors.extend(outlines);
        for segment in stroke_segments {
            if strokes.contains(&segment.path) {
                continue;
            }
            vectors.extend(selected_raw_vectors(
                project,
                &Selection::StrokeSegment(*segment),
            ));
        }
        return vectors;
    }
    if let Selection::StrokeSegment(segment) = selection {
        return crate::tools::stroke_segment_snapshot(project, *segment)
            .map(|vector| {
                vec![RawVectorClipboard {
                    vector,
                    appearance: None,
                }]
            })
            .unwrap_or_default();
    }
    let path_refs: Option<Vec<PathRef>> = match selection {
        Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx,
            path_idx,
        } => Some(vec![PathRef {
            q0rg_id: *q0rg_id,
            layer_id: *layer_id,
            placement_idx: *placement_idx,
            path_idx: *path_idx,
        }]),
        Selection::Paths(refs) if !refs.is_empty() => Some(refs.clone()),
        Selection::Mixed { paths, .. } if !paths.is_empty() => Some(paths.clone()),
        _ => None,
    };

    if let Some(refs) = path_refs {
        let mut groups: BTreeMap<(u16, u16, usize), Vec<usize>> = BTreeMap::new();
        for reference in refs {
            groups
                .entry((
                    reference.q0rg_id,
                    reference.layer_id,
                    reference.placement_idx,
                ))
                .or_default()
                .push(reference.path_idx);
        }
        let mut vectors = Vec::new();
        for ((q0rg_id, layer_id, placement_idx), mut indices) in groups {
            let Some(placement) = placement_clone(
                project,
                PlacementRef {
                    q0rg_id,
                    layer_id,
                    placement_idx,
                },
            ) else {
                continue;
            };
            let Target::Asset(asset_id) = placement.target else {
                continue;
            };
            let Some(Asset::Vector(vector)) =
                project.assets.iter().find(|asset| asset.id() == asset_id)
            else {
                continue;
            };
            indices.sort_unstable();
            indices.dedup();
            let paths: Vec<VPath> = indices
                .into_iter()
                .filter_map(|index| vector.paths.get(index).cloned())
                .collect();
            if paths.is_empty() {
                continue;
            }
            let snapshot = VectorAsset {
                asset_id: 0,
                paths,
                fill: vector.fill,
                stroke: vector.stroke,
            };
            #[cfg(feature = "appearance-mask-eraser")]
            let appearance = project
                .asset_appearances
                .get(&asset_id)
                .and_then(|appearance| {
                    let selected_geometry = crate::tools::vector_fill_geometry(&snapshot);
                    let partition = crate::appearance::material_support(
                        &selected_geometry,
                        appearance.material,
                    );
                    crate::appearance::partition_appearance(appearance, &vector.paths, &partition)
                        .map(|(_, selected)| selected)
                });
            #[cfg(not(feature = "appearance-mask-eraser"))]
            let appearance = None;
            vectors.push(RawVectorClipboard {
                vector: snapshot,
                appearance,
            });
        }
        return vectors;
    }

    let Selection::RawArea {
        placements,
        bounds_min,
        bounds_max,
        clip_region,
        ..
    } = selection
    else {
        return Vec::new();
    };
    let clip = crate::tools::selection_clip_region(
        (bounds_min.x, bounds_min.y, bounds_max.x, bounds_max.y),
        clip_region.as_ref(),
    );
    let mut vectors = Vec::new();
    for reference in placements {
        let Some(placement) = placement_clone(project, *reference) else {
            continue;
        };
        let Target::Asset(asset_id) = placement.target else {
            continue;
        };
        let Some(Asset::Vector(vector)) =
            project.assets.iter().find(|asset| asset.id() == asset_id)
        else {
            continue;
        };
        if vector.fill.is_none() && vector.stroke.is_some() {
            let (paths, _) = crate::tools::clip_stroked_paths_in_region(vector, &clip);
            if !paths.is_empty() {
                vectors.push(RawVectorClipboard {
                    vector: VectorAsset {
                        asset_id: 0,
                        paths,
                        fill: None,
                        stroke: vector.stroke,
                    },
                    appearance: None,
                });
            }
            continue;
        }
        let source = crate::tools::vector_fill_geometry(vector);
        if vector.fill.is_some() && vector.stroke.is_some() {
            let selected_fill = source.intersection(&clip);
            let (selected_stroke, remainder_stroke) =
                crate::tools::clip_stroked_paths_in_region(vector, &clip);
            let whole_fill = source.difference(&clip).unsigned_area() <= 0.05;
            #[cfg(feature = "appearance-mask-eraser")]
            let source_appearance = project.asset_appearances.get(&asset_id).cloned();
            #[cfg(not(feature = "appearance-mask-eraser"))]
            let source_appearance = None;
            if whole_fill && remainder_stroke.is_empty() {
                let mut snapshot = vector.clone();
                snapshot.asset_id = 0;
                vectors.push(RawVectorClipboard {
                    vector: snapshot,
                    appearance: source_appearance,
                });
                continue;
            }
            if selected_fill.unsigned_area() > 0.05 {
                #[cfg(feature = "appearance-mask-eraser")]
                let fill_appearance = match source_appearance {
                    Some(appearance) if whole_fill => Some(appearance),
                    Some(appearance)
                        if matches!(appearance.material, q0s_format::v2::VectorMaterial::Solid)
                            && appearance.erase_mask.is_empty()
                            && appearance.clip_mask.is_empty() =>
                    {
                        Some(appearance)
                    }
                    Some(appearance) => {
                        crate::appearance::partition_appearance(&appearance, &vector.paths, &clip)
                            .map(|(_, selected)| selected)
                    }
                    None => None,
                };
                #[cfg(not(feature = "appearance-mask-eraser"))]
                let fill_appearance = source_appearance;
                vectors.push(RawVectorClipboard {
                    vector: VectorAsset {
                        asset_id: 0,
                        paths: if whole_fill {
                            vector
                                .paths
                                .iter()
                                .filter(|path| path.closed)
                                .cloned()
                                .collect()
                        } else {
                            crate::tools::geo_multi_polygon_to_linear_paths(&selected_fill)
                        },
                        fill: vector.fill,
                        stroke: None,
                    },
                    appearance: fill_appearance,
                });
            }
            if !selected_stroke.is_empty() {
                vectors.push(RawVectorClipboard {
                    vector: VectorAsset {
                        asset_id: 0,
                        paths: selected_stroke,
                        fill: None,
                        stroke: vector.stroke,
                    },
                    appearance: None,
                });
            }
            continue;
        }
        // A marquee can be recorded from authored anchor bounds while the cubic
        // handles bow a tiny amount outside that rectangle. Treat that as a
        // whole-path selection rather than destructively polygonizing the curve.
        let authored_whole_path = if clip_region.is_none() {
            let mut saw_closed_anchor = false;
            let mut all_inside = true;
            for path in vector.paths.iter().filter(|path| path.closed) {
                for anchor in &path.anchors {
                    saw_closed_anchor = true;
                    all_inside &= anchor.point.x >= bounds_min.x - 1.0e-3
                        && anchor.point.x <= bounds_max.x + 1.0e-3
                        && anchor.point.y >= bounds_min.y - 1.0e-3
                        && anchor.point.y <= bounds_max.y + 1.0e-3;
                }
            }
            saw_closed_anchor && all_inside
        } else {
            false
        };

        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = project.asset_appearances.get(&asset_id) {
            let visible =
                crate::appearance::visible_material_surface_for_vector(vector, Some(appearance));
            let selected_visible = visible.intersection(&clip);
            if selected_visible.unsigned_area() <= 0.05 {
                continue;
            }
            let selected_body = source.intersection(&clip);
            let body_remainder = source.difference(&clip);
            let paths = if selected_body.unsigned_area() > 0.05 {
                if body_remainder.unsigned_area() <= 0.05 {
                    // Whole-body capture keeps the original curves verbatim.
                    vector.paths.clone()
                } else {
                    crate::tools::geo_multi_polygon_to_linear_paths(&selected_body)
                }
            } else {
                // Halo-only marquee: preserve hidden carrier geometry internally;
                // the post-material clip remains authoritative for what is visible.
                vector
                    .paths
                    .iter()
                    .filter(|path| path.closed)
                    .cloned()
                    .collect()
            };
            if paths.is_empty() {
                continue;
            }
            let selected_appearance = if visible.difference(&clip).unsigned_area() <= 0.05 {
                let mut frozen = appearance.clone();
                let plain_gradient_only =
                    matches!(frozen.material, q0s_format::v2::VectorMaterial::Solid)
                        && frozen.erase_mask.is_empty()
                        && frozen.clip_mask.is_empty()
                        && frozen.material_source.is_empty();
                if !plain_gradient_only && frozen.material_source.is_empty() {
                    frozen.material_source = vector.paths.clone();
                }
                frozen
            } else {
                let Some((_, selected)) =
                    crate::appearance::partition_appearance(appearance, &vector.paths, &clip)
                else {
                    continue;
                };
                selected
            };
            vectors.push(RawVectorClipboard {
                vector: VectorAsset {
                    asset_id: 0,
                    paths,
                    fill: vector.fill,
                    stroke: None,
                },
                appearance: Some(selected_appearance),
            });
            continue;
        }

        let selected = source.intersection(&clip);
        if selected.unsigned_area() <= 0.05 {
            continue;
        }
        let whole_body = authored_whole_path || source.difference(&clip).unsigned_area() <= 0.05;
        let paths = if whole_body {
            // A marquee enclosing the complete raw fill is a selection, not a
            // geometric cut. Keep the authored VPaths verbatim so Convert to
            // q0rg/copy/paste cannot throw away cubic handles and turn smooth
            // brush boundaries into anchor-only polygons.
            vector
                .paths
                .iter()
                .filter(|path| path.closed)
                .cloned()
                .collect()
        } else {
            crate::tools::geo_multi_polygon_to_linear_paths(&selected)
        };
        if !paths.is_empty() {
            vectors.push(RawVectorClipboard {
                vector: VectorAsset {
                    asset_id: 0,
                    paths,
                    fill: vector.fill,
                    // A true partial fill selection must not invent a stroke on the cut edge.
                    stroke: None,
                },
                appearance: None,
            });
        }
    }
    vectors
}

pub fn paste_payload(
    project: &mut ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
    payload: &ClipboardPayload,
    offset: Vec2,
) -> PasteResult {
    paste_payload_with_depth(project, q0rg_id, layer_id, frame, payload, offset, &[])
}

pub fn paste_payload_with_depth(
    project: &mut ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
    payload: &ClipboardPayload,
    offset: Vec2,
    source_depths: &[usize],
) -> PasteResult {
    let mut result = PasteResult::default();
    if payload.validate_for_q0rg(project, q0rg_id).is_err() {
        return result;
    }
    let Some(materialized) =
        crate::tools::materialize_layer_keyframe_for_edit(project, q0rg_id, layer_id, frame)
    else {
        return result;
    };
    let preserve_depth =
        source_depths.len() == payload.placements.len() && !source_depths.is_empty();
    let mut active_indices: Vec<usize> = materialized.values().copied().collect();
    // Pasted objects come in stage space; on a parented layer they are kept
    // in the parent's. (Ones without an id are moved there as they take
    // one.)
    let into_parent = q0s_format::parenting::parent_world(project, q0rg_id, layer_id, frame)
        .and_then(|parent| parent.inverse());

    for source in &payload.raw_vectors {
        let asset_id = next_asset_id(project);
        let mut vector = source.vector.clone();
        vector.asset_id = asset_id;
        translate_vector(&mut vector, offset);
        let path_count = vector.paths.len();
        let bounds = vector_bounds(&vector);
        project.assets.push(Asset::Vector(vector));
        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = &source.appearance {
            let translated = crate::appearance::transform_appearance(
                appearance,
                q0s_format::transform::Affine {
                    tx: offset.x,
                    ty: offset.y,
                    ..q0s_format::transform::Affine::IDENTITY
                },
            );
            project.asset_appearances.insert(asset_id, translated);
        }

        let Some(layer) = project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == layer_id)
            })
        else {
            continue;
        };
        let placement_idx = layer.placements.len();
        layer.push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame,
            target: Target::Asset(asset_id),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        let placement_ref = PlacementRef {
            q0rg_id,
            layer_id,
            placement_idx,
        };
        result.raw_placements.push(placement_ref);
        result
            .raw_paths
            .extend((0..path_count).map(|path_idx| PathRef {
                q0rg_id,
                layer_id,
                placement_idx,
                path_idx,
            }));
        if let Some((min, max)) = bounds {
            result.raw_bounds = Some(match result.raw_bounds {
                None => (min, max),
                Some((old_min, old_max)) => (
                    Vec2::new(old_min.x.min(min.x), old_min.y.min(min.y)),
                    Vec2::new(old_max.x.max(max.x), old_max.y.max(max.y)),
                ),
            });
        }
    }

    let mut used_instance_ids = project
        .q0rgs
        .iter()
        .flat_map(|q0rg| &q0rg.layers)
        .flat_map(|layer| &layer.placements)
        .filter_map(|placement| (placement.instance_id != 0).then_some(placement.instance_id))
        .collect::<HashSet<_>>();
    let mut next_instance_id = 1_u32;
    let mut instance_remap = HashMap::<u32, u32>::new();
    let mut pasted_objects = Vec::with_capacity(payload.placements.len());
    let mut pasted_depths = Vec::with_capacity(payload.placements.len());
    let mut cloned_groups = HashMap::<u16, u16>::new();
    for (index, source) in payload.placements.iter().enumerate() {
        let mut placement = source.clone();
        if let Target::Q0rg(target_q0rg_id) = placement.target {
            if crate::graphics::is_group_id(project, target_q0rg_id) {
                let fresh_id = if let Some(&mapped) = cloned_groups.get(&target_q0rg_id) {
                    mapped
                } else if crate::graphics::q0rg_is_referenced(project, target_q0rg_id) {
                    if let Some(cloned_id) =
                        crate::graphics::clone_group_q0rg(project, target_q0rg_id)
                    {
                        cloned_groups.insert(target_q0rg_id, cloned_id);
                        cloned_id
                    } else {
                        target_q0rg_id
                    }
                } else {
                    target_q0rg_id
                };
                placement.target = Target::Q0rg(fresh_id);
            }
        }
        if placement.instance_id != 0 {
            let fresh = match instance_remap.get(&placement.instance_id).copied() {
                Some(id) => id,
                None => {
                    while next_instance_id != 0 && used_instance_ids.contains(&next_instance_id) {
                        next_instance_id = next_instance_id.checked_add(1).unwrap_or(0);
                    }
                    if next_instance_id == 0 {
                        continue;
                    }
                    let id = next_instance_id;
                    used_instance_ids.insert(id);
                    instance_remap.insert(placement.instance_id, id);
                    next_instance_id = next_instance_id.checked_add(1).unwrap_or(0);
                    id
                }
            };
            placement.instance_id = fresh;
        }
        placement.frame = frame;
        placement.transform.tx += offset.x;
        placement.transform.ty += offset.y;
        if let Some(inverse) = into_parent.filter(|_| placement.instance_id != 0) {
            if let Some(local) =
                q0s_format::parenting::affine_to_transform(q0s_format::transform::Affine::compose(
                    inverse,
                    q0s_format::transform::Affine::from_transform(placement.transform),
                ))
            {
                placement.transform = local;
            }
        }
        pasted_objects.push(placement);
        if preserve_depth {
            pasted_depths.push(source_depths[index]);
        }
    }

    if let Some(layer) = project
        .q0rgs
        .iter_mut()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| {
            q0rg.layers
                .iter_mut()
                .find(|layer| layer.layer_id == layer_id)
        })
    {
        let mut tail_inserted = 0_usize;
        for (object_index, placement) in pasted_objects.into_iter().enumerate() {
            let insertion_idx = if preserve_depth && !active_indices.is_empty() {
                let depth = pasted_depths[object_index];
                if depth < active_indices.len() {
                    active_indices[depth]
                } else {
                    let after_active = active_indices
                        .last()
                        .copied()
                        .unwrap_or(layer.placements.len())
                        .saturating_add(1);
                    after_active.saturating_add(tail_inserted)
                }
            } else {
                layer.placements.len()
            };
            if preserve_depth
                && !active_indices.is_empty()
                && pasted_depths[object_index] >= active_indices.len()
            {
                tail_inserted += 1;
            }
            let insertion_idx = insertion_idx.min(layer.placements.len());
            layer.placements.insert(insertion_idx, placement);
            for active_idx in &mut active_indices {
                if *active_idx >= insertion_idx {
                    *active_idx += 1;
                }
            }
            for reference in &mut result.raw_placements {
                if reference.q0rg_id == q0rg_id
                    && reference.layer_id == layer_id
                    && reference.placement_idx >= insertion_idx
                {
                    reference.placement_idx += 1;
                }
            }
            for reference in &mut result.raw_paths {
                if reference.q0rg_id == q0rg_id
                    && reference.layer_id == layer_id
                    && reference.placement_idx >= insertion_idx
                {
                    reference.placement_idx += 1;
                }
            }
            for reference in &mut result.objects {
                if reference.q0rg_id == q0rg_id
                    && reference.layer_id == layer_id
                    && reference.placement_idx >= insertion_idx
                {
                    reference.placement_idx += 1;
                }
            }
            result.objects.push(PlacementRef {
                q0rg_id,
                layer_id,
                placement_idx: insertion_idx,
            });
        }
    }

    result
}

pub fn remove_materialized_paths_and_objects(
    project: &mut ProjectV2,
    paths: &[PathRef],
    objects: &[PlacementRef],
    frame: u16,
) -> bool {
    if paths.is_empty() && objects.is_empty() {
        return false;
    }
    let mut by_asset: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
    let mut affected_layers: BTreeSet<(u16, u16)> = objects
        .iter()
        .map(|reference| (reference.q0rg_id, reference.layer_id))
        .collect();
    for reference in paths {
        affected_layers.insert((reference.q0rg_id, reference.layer_id));
        let Some(asset_id) = placement_asset_id(
            project,
            PlacementRef {
                q0rg_id: reference.q0rg_id,
                layer_id: reference.layer_id,
                placement_idx: reference.placement_idx,
            },
        ) else {
            continue;
        };
        by_asset
            .entry(asset_id)
            .or_default()
            .push(reference.path_idx);
    }

    // Lines that go give back the hairline they parted fills along.
    let mut deleted_lines: BTreeMap<(u16, u16), Vec<crate::crossings::StageLine>> = BTreeMap::new();
    for reference in paths {
        if let Some(line) = crate::crossings::stage_line(project, *reference) {
            deleted_lines
                .entry((reference.q0rg_id, reference.layer_id))
                .or_default()
                .push(line);
        }
    }

    let mut emptied_assets = BTreeSet::new();
    let mut changed = !objects.is_empty();
    for (asset_id, indices) in &mut by_asset {
        indices.sort_unstable();
        indices.dedup();
        indices.reverse();
        let Some(Asset::Vector(vector)) = project
            .assets
            .iter_mut()
            .find(|asset| asset.id() == *asset_id)
        else {
            continue;
        };
        for index in indices.iter().copied() {
            if index < vector.paths.len() {
                vector.paths.remove(index);
                changed = true;
            }
        }
        if vector.paths.is_empty() {
            emptied_assets.insert(*asset_id);
        }
    }
    if !changed {
        return false;
    }

    let mut remove_refs = objects.to_vec();
    if !emptied_assets.is_empty() {
        for q0rg in &project.q0rgs {
            for layer in &q0rg.layers {
                for (placement_idx, placement) in layer.placements.iter().enumerate() {
                    if matches!(placement.target, Target::Asset(id) if emptied_assets.contains(&id))
                    {
                        remove_refs.push(PlacementRef {
                            q0rg_id: q0rg.q0rg_id,
                            layer_id: layer.layer_id,
                            placement_idx,
                        });
                    }
                }
            }
        }
    }
    remove_refs.sort_by(|left, right| {
        left.q0rg_id
            .cmp(&right.q0rg_id)
            .then(left.layer_id.cmp(&right.layer_id))
            .then(right.placement_idx.cmp(&left.placement_idx))
    });
    remove_refs.dedup();
    for reference in remove_refs {
        if let Some(layer) = project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == reference.layer_id)
            })
        {
            if reference.placement_idx < layer.placements.len() {
                layer.placements.remove(reference.placement_idx);
            }
        }
    }
    if !emptied_assets.is_empty() {
        crate::tools::remove_assets_and_metadata(project, emptied_assets.iter().copied());
    }
    for ((q0rg_id, layer_id), lines) in deleted_lines {
        let remaining = crate::crossings::stage_lines(project, q0rg_id, layer_id, frame);
        crate::brush::heal_raw_fills_along_lines(
            project, q0rg_id, layer_id, frame, &lines, &remaining,
        );
    }
    for (q0rg_id, layer_id) in affected_layers {
        crate::tools::preserve_blank_keyframe_after_content_delete(
            project, q0rg_id, layer_id, frame,
        );
    }
    true
}

pub fn remove_raw_area_and_objects(
    project: &mut ProjectV2,
    raw_placements: &[PlacementRef],
    objects: &[PlacementRef],
    bounds_min: Vec2,
    bounds_max: Vec2,
    clip_region: Option<&MultiPolygon<f64>>,
    frame: u16,
) -> bool {
    let clip = crate::tools::selection_clip_region(
        (bounds_min.x, bounds_min.y, bounds_max.x, bounds_max.y),
        clip_region,
    );
    let affected_layers: BTreeSet<(u16, u16)> = raw_placements
        .iter()
        .chain(objects.iter())
        .map(|reference| (reference.q0rg_id, reference.layer_id))
        .collect();

    let mut mappings: BTreeMap<(u16, u16), BTreeMap<usize, usize>> = BTreeMap::new();
    for reference in raw_placements.iter().chain(objects.iter()) {
        if mappings.contains_key(&(reference.q0rg_id, reference.layer_id)) {
            continue;
        }
        let Some(mapping) = crate::tools::materialize_layer_keyframe_for_edit(
            project,
            reference.q0rg_id,
            reference.layer_id,
            frame,
        ) else {
            return false;
        };
        mappings.insert((reference.q0rg_id, reference.layer_id), mapping);
    }
    let remap = |reference: PlacementRef| -> Option<PlacementRef> {
        let mapping = mappings.get(&(reference.q0rg_id, reference.layer_id))?;
        Some(PlacementRef {
            q0rg_id: reference.q0rg_id,
            layer_id: reference.layer_id,
            placement_idx: *mapping.get(&reference.placement_idx)?,
        })
    };
    let raw_placements: Vec<PlacementRef> =
        raw_placements.iter().copied().filter_map(remap).collect();
    let objects: Vec<PlacementRef> = objects.iter().copied().filter_map(remap).collect();

    let mut groups: BTreeMap<(u16, u16), BTreeSet<u16>> = BTreeMap::new();
    for reference in &raw_placements {
        if let Some(asset_id) = placement_asset_id(project, *reference) {
            groups
                .entry((reference.q0rg_id, reference.layer_id))
                .or_default()
                .insert(asset_id);
        }
    }
    for ((q0rg_id, source_layer_id), asset_ids) in groups {
        crate::brush::prepare_writable_raw_assets(
            project,
            q0rg_id,
            source_layer_id,
            frame,
            &asset_ids,
        );
    }

    let mut remove_refs = objects.clone();
    let mut changed = !objects.is_empty();
    let mut outline_remainders = Vec::new();
    for reference in &raw_placements {
        let Some(asset_id) = placement_asset_id(project, *reference) else {
            continue;
        };
        let Some(Asset::Vector(snapshot)) = project
            .assets
            .iter()
            .find(|asset| asset.id() == asset_id)
            .cloned()
        else {
            continue;
        };
        if snapshot.fill.is_some() && snapshot.stroke.is_some() {
            let surface = crate::tools::vector_fill_geometry(&snapshot);
            let selected_fill = surface.intersection(&clip);
            let (selected_stroke, remainder_stroke) =
                crate::tools::clip_stroked_paths_in_region(&snapshot, &clip);
            if selected_fill.unsigned_area() <= 0.05 && selected_stroke.is_empty() {
                continue;
            }
            changed = true;
            let remainder_fill = surface.difference(&clip);
            let fill_paths = if selected_fill.unsigned_area() <= 0.05 {
                snapshot
                    .paths
                    .iter()
                    .filter(|path| path.closed)
                    .cloned()
                    .collect()
            } else {
                crate::tools::geo_multi_polygon_to_linear_paths(&remainder_fill)
            };
            if fill_paths.is_empty() && remainder_stroke.is_empty() {
                remove_refs.push(*reference);
                continue;
            }
            let mut replacement = snapshot.clone();
            if fill_paths.is_empty() {
                replacement.paths = remainder_stroke;
                replacement.fill = None;
            } else {
                replacement.paths = fill_paths;
                replacement.stroke = None;
                if !remainder_stroke.is_empty() {
                    if let Some(placement) = placement_clone(project, *reference) {
                        outline_remainders.push((
                            *reference,
                            placement,
                            VectorAsset {
                                asset_id: 0,
                                paths: remainder_stroke,
                                fill: None,
                                stroke: snapshot.stroke,
                            },
                        ));
                    }
                }
            }
            if let Some(Asset::Vector(vector)) = project
                .assets
                .iter_mut()
                .find(|asset| asset.id() == asset_id)
            {
                *vector = replacement;
            }
            continue;
        }
        if snapshot.fill.is_none() && snapshot.stroke.is_some() {
            let (selected, remainder) =
                crate::tools::clip_stroked_paths_in_region(&snapshot, &clip);
            if selected.is_empty() {
                continue;
            }
            changed = true;
            if remainder.is_empty() {
                remove_refs.push(*reference);
            } else if let Some(Asset::Vector(vector)) = project
                .assets
                .iter_mut()
                .find(|asset| asset.id() == asset_id)
            {
                vector.paths = remainder;
            }
            continue;
        }
        let surface = crate::tools::vector_fill_geometry(&snapshot);
        let selected = surface.intersection(&clip);
        #[cfg(feature = "appearance-mask-eraser")]
        let appearance = project.asset_appearances.get(&asset_id).cloned();
        #[cfg(feature = "appearance-mask-eraser")]
        let visible = appearance.as_ref().map(|appearance| {
            crate::appearance::visible_material_surface_for_vector(&snapshot, Some(appearance))
        });
        #[cfg(feature = "appearance-mask-eraser")]
        let selected_visual_area = visible
            .as_ref()
            .map(|visible| visible.intersection(&clip).unsigned_area());
        #[cfg(not(feature = "appearance-mask-eraser"))]
        let selected_visual_area: Option<f64> = None;
        if selected_visual_area.unwrap_or_else(|| selected.unsigned_area()) <= 0.05 {
            continue;
        }
        changed = true;
        let remainder = surface.difference(&clip);

        #[cfg(feature = "appearance-mask-eraser")]
        let visible_remainder_area = visible
            .as_ref()
            .map(|visible| visible.difference(&clip).unsigned_area());
        #[cfg(not(feature = "appearance-mask-eraser"))]
        let visible_remainder_area: Option<f64> = None;

        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = appearance {
            if let Some((source_appearance, _)) =
                crate::appearance::partition_appearance(&appearance, &snapshot.paths, &clip)
            {
                project
                    .asset_appearances
                    .insert(asset_id, source_appearance);
            }
            if visible_remainder_area.is_some_and(|area| area <= 0.05) {
                remove_refs.push(*reference);
                continue;
            }
        }

        if selected.unsigned_area() <= 0.05 {
            // Halo-only removal changed just the post-material clip. The carrier
            // vector stays untouched and remains invisible outside that clip.
            continue;
        }

        let mut paths: Vec<VPath> = snapshot
            .paths
            .iter()
            .filter(|path| !path.closed)
            .cloned()
            .collect();
        if remainder.unsigned_area() > 0.05 {
            paths.extend(crate::tools::geo_multi_polygon_to_linear_paths(&remainder));
        } else if visible_remainder_area.is_some_and(|area| area > 0.05) {
            // The body was fully selected but some resolved material remains.
            // Keep closed source paths only as an internal carrier for that halo.
            paths.extend(snapshot.paths.iter().filter(|path| path.closed).cloned());
        }
        if paths.is_empty() {
            remove_refs.push(*reference);
        } else if let Some(Asset::Vector(vector)) = project
            .assets
            .iter_mut()
            .find(|asset| asset.id() == asset_id)
        {
            vector.paths = paths;
        }
    }

    remove_refs.sort_by(|left, right| {
        left.q0rg_id
            .cmp(&right.q0rg_id)
            .then(left.layer_id.cmp(&right.layer_id))
            .then(right.placement_idx.cmp(&left.placement_idx))
    });
    remove_refs.dedup();
    for reference in &remove_refs {
        if let Some(layer) = project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == reference.layer_id)
            })
        {
            if reference.placement_idx < layer.placements.len() {
                layer.placements.remove(reference.placement_idx);
            }
        }
    }
    // Insert surviving real outlines after their fill, once all removals are
    // finished. This keeps source indices stable while processing the selection.
    outline_remainders.sort_by_key(|(reference, _, _)| {
        (
            reference.q0rg_id,
            reference.layer_id,
            std::cmp::Reverse(reference.placement_idx),
        )
    });
    for (reference, mut placement, mut vector) in outline_remainders {
        let removed_before = remove_refs
            .iter()
            .filter(|removed| {
                removed.q0rg_id == reference.q0rg_id
                    && removed.layer_id == reference.layer_id
                    && removed.placement_idx < reference.placement_idx
            })
            .count();
        let index = reference.placement_idx - removed_before + 1;
        vector.asset_id = next_asset_id(project);
        placement.target = Target::Asset(vector.asset_id);
        if let Some(layer) = project
            .q0rgs
            .iter_mut()
            .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter_mut()
                    .find(|layer| layer.layer_id == reference.layer_id)
            })
        {
            layer.placements.insert(index, placement);
            project.assets.push(Asset::Vector(vector));
        }
    }
    if changed {
        for (q0rg_id, layer_id) in affected_layers {
            crate::tools::preserve_blank_keyframe_after_content_delete(
                project, q0rg_id, layer_id, frame,
            );
        }
    }

    changed
}

pub fn selection_from_paste(result: PasteResult) -> Selection {
    if !result.raw_placements.is_empty() && !result.objects.is_empty() {
        let (bounds_min, bounds_max) = result
            .raw_bounds
            .unwrap_or((Vec2::new(0.0, 0.0), Vec2::new(0.0, 0.0)));
        return Selection::RawArea {
            placements: result.raw_placements,
            objects: result.objects,
            bounds_min,
            bounds_max,
            clip_region: None,
        };
    }
    if !result.raw_paths.is_empty() {
        return match result.raw_paths.len() {
            1 => {
                let reference = result.raw_paths[0];
                Selection::Path {
                    q0rg_id: reference.q0rg_id,
                    layer_id: reference.layer_id,
                    placement_idx: reference.placement_idx,
                    path_idx: reference.path_idx,
                }
            }
            _ => Selection::Paths(result.raw_paths),
        };
    }
    match result.objects.len() {
        0 => Selection::None,
        1 => Selection::Placement {
            q0rg_id: result.objects[0].q0rg_id,
            layer_id: result.objects[0].layer_id,
            placement_idx: result.objects[0].placement_idx,
        },
        _ => Selection::Multi(result.objects),
    }
}

fn placement_clone(project: &ProjectV2, reference: PlacementRef) -> Option<Placement> {
    project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)?
        .layers
        .iter()
        .find(|layer| layer.layer_id == reference.layer_id)?
        .placements
        .get(reference.placement_idx)
        .cloned()
}

fn placement_asset_id(project: &ProjectV2, reference: PlacementRef) -> Option<u16> {
    match placement_clone(project, reference)?.target {
        Target::Asset(asset_id) => Some(asset_id),
        Target::Q0rg(_) => None,
    }
}

fn next_asset_id(project: &ProjectV2) -> u16 {
    project
        .assets
        .iter()
        .map(Asset::id)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(1)
}

/// Moves everything in `q0rg_id` by `offset`, in the symbol's own space:
/// objects by their transforms and drawings by their points. A drawing also
/// shown outside the symbol is copied first, so only the symbol's moves.
pub(crate) fn move_symbol_content(project: &mut ProjectV2, q0rg_id: u16, offset: Vec2) {
    let Some(index) = project
        .q0rgs
        .iter()
        .position(|q0rg| q0rg.q0rg_id == q0rg_id)
    else {
        return;
    };
    let is_drawing = |project: &ProjectV2, id: u16| {
        project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Vector(vector) if vector.asset_id == id))
    };
    // How many placements show each drawing: everywhere, and in the symbol.
    let mut everywhere: HashMap<u16, usize> = HashMap::new();
    for q0rg in &project.q0rgs {
        for layer in &q0rg.layers {
            for placement in &layer.placements {
                if let Target::Asset(id) = placement.target {
                    *everywhere.entry(id).or_default() += 1;
                }
            }
        }
    }
    let mut here: HashMap<u16, usize> = HashMap::new();
    for layer in &project.q0rgs[index].layers {
        for placement in &layer.placements {
            if let Target::Asset(id) = placement.target {
                *here.entry(id).or_default() += 1;
            }
        }
    }
    let drawings: BTreeSet<u16> = here
        .keys()
        .copied()
        .filter(|id| is_drawing(project, *id))
        .collect();
    let mut moved: HashMap<u16, u16> = HashMap::new();
    for id in drawings {
        let Some(mut vector) = project.assets.iter().find_map(|asset| match asset {
            Asset::Vector(vector) if vector.asset_id == id => Some(vector.clone()),
            _ => None,
        }) else {
            continue;
        };
        translate_vector(&mut vector, offset);
        let shared = everywhere.get(&id) != here.get(&id);
        let new_id = if shared { next_asset_id(project) } else { id };
        vector.asset_id = new_id;
        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = project.asset_appearances.get(&id) {
            let moved = moved_appearance(appearance, offset);
            project.asset_appearances.insert(new_id, moved);
        }
        if shared {
            if let Some(name) = project.asset_names.get(&id).cloned() {
                project.asset_names.insert(new_id, name);
            }
            project.assets.push(Asset::Vector(vector));
        } else if let Some(slot) = project.assets.iter_mut().find_map(|asset| match asset {
            Asset::Vector(slot) if slot.asset_id == id => Some(slot),
            _ => None,
        }) {
            *slot = vector;
        }
        moved.insert(id, new_id);
    }
    for layer in &mut project.q0rgs[index].layers {
        for placement in &mut layer.placements {
            match placement.target {
                Target::Asset(id) if moved.contains_key(&id) => {
                    placement.target = Target::Asset(moved[&id]);
                }
                _ => {
                    placement.transform.tx += offset.x;
                    placement.transform.ty += offset.y;
                }
            }
        }
    }
}

/// Like `move_symbol_content`, but respects internal layer parenting (only
/// unparented root layers shift so parented children are never double-shifted)
/// and avoids translating points of rotated/scaled vectors (shifting their
/// placement translation instead so their pivot and linear transform stay exact).
pub(crate) fn move_q0rg_unparented_content(project: &mut ProjectV2, q0rg_id: u16, offset: Vec2) {
    if offset.x == 0.0 && offset.y == 0.0 {
        return;
    }
    let Some(index) = project
        .q0rgs
        .iter()
        .position(|q0rg| q0rg.q0rg_id == q0rg_id)
    else {
        return;
    };
    let parented_layers: HashSet<u16> = project
        .runtime
        .layer_parents
        .keys()
        .filter(|key| key.q0rg_id == q0rg_id)
        .map(|key| key.layer_id)
        .collect();
    let is_drawing = |project: &ProjectV2, id: u16| {
        project
            .assets
            .iter()
            .any(|asset| matches!(asset, Asset::Vector(vector) if vector.asset_id == id))
    };
    let linear_is_identity = |t: Transform2D| {
        (t.sx - 1.0).abs() <= 1e-6
            && (t.sy - 1.0).abs() <= 1e-6
            && t.rotation.abs() <= 1e-6
            && t.skew_x.abs() <= 1e-6
            && t.skew_y.abs() <= 1e-6
    };
    let mut everywhere: HashMap<u16, usize> = HashMap::new();
    for q0rg in &project.q0rgs {
        for layer in &q0rg.layers {
            for placement in &layer.placements {
                if let Target::Asset(id) = placement.target {
                    *everywhere.entry(id).or_default() += 1;
                }
            }
        }
    }
    let mut here_unparented: HashMap<u16, usize> = HashMap::new();
    let mut ineligible_vectors: HashSet<u16> = HashSet::new();
    for layer in &project.q0rgs[index].layers {
        let is_parented = parented_layers.contains(&layer.layer_id);
        for placement in &layer.placements {
            if let Target::Asset(id) = placement.target {
                if is_parented || !linear_is_identity(placement.transform) {
                    ineligible_vectors.insert(id);
                } else {
                    *here_unparented.entry(id).or_default() += 1;
                }
            }
        }
    }
    let drawings: BTreeSet<u16> = here_unparented
        .keys()
        .copied()
        .filter(|id| is_drawing(project, *id) && !ineligible_vectors.contains(id))
        .collect();
    let mut moved: HashMap<u16, u16> = HashMap::new();
    for id in drawings {
        let Some(mut vector) = project.assets.iter().find_map(|asset| match asset {
            Asset::Vector(vector) if vector.asset_id == id => Some(vector.clone()),
            _ => None,
        }) else {
            continue;
        };
        translate_vector(&mut vector, offset);
        let shared = everywhere.get(&id) != here_unparented.get(&id);
        let new_id = if shared { next_asset_id(project) } else { id };
        vector.asset_id = new_id;
        #[cfg(feature = "appearance-mask-eraser")]
        if let Some(appearance) = project.asset_appearances.get(&id) {
            let moved_app = moved_appearance(appearance, offset);
            project.asset_appearances.insert(new_id, moved_app);
        }
        if shared {
            if let Some(name) = project.asset_names.get(&id).cloned() {
                project.asset_names.insert(new_id, name);
            }
            project.assets.push(Asset::Vector(vector));
        } else if let Some(slot) = project.assets.iter_mut().find_map(|asset| match asset {
            Asset::Vector(slot) if slot.asset_id == id => Some(slot),
            _ => None,
        }) {
            *slot = vector;
        }
        moved.insert(id, new_id);
    }
    for layer in &mut project.q0rgs[index].layers {
        if parented_layers.contains(&layer.layer_id) {
            continue;
        }
        for placement in &mut layer.placements {
            match placement.target {
                Target::Asset(id) if moved.contains_key(&id) => {
                    placement.target = Target::Asset(moved[&id]);
                }
                _ => {
                    placement.transform.tx += offset.x;
                    placement.transform.ty += offset.y;
                }
            }
        }
    }
}

/// `appearance` for its drawing's points moved by `offset`, drawing the same
/// as before. A glow made from the drawing's own outline moves with the
/// points already, so its field is carried round them (and its masks moved
/// with them); one made from a kept source outline is moved as a whole.
#[cfg(feature = "appearance-mask-eraser")]
fn moved_appearance(
    appearance: &q0s_format::v2::VectorAppearance,
    offset: Vec2,
) -> q0s_format::v2::VectorAppearance {
    use q0s_format::transform::Affine;
    let by = |x: f32, y: f32| Affine {
        tx: x,
        ty: y,
        ..Affine::IDENTITY
    };
    if !appearance.material_source.is_empty() {
        return crate::appearance::transform_appearance(appearance, by(offset.x, offset.y));
    }
    let mut moved = appearance.clone();
    moved.field_transform = Affine::compose(
        by(offset.x, offset.y),
        Affine::compose(appearance.field_transform, by(-offset.x, -offset.y)),
    );
    let mut masks = VectorAsset {
        asset_id: 0,
        paths: std::mem::take(&mut moved.erase_mask),
        fill: None,
        stroke: None,
    };
    translate_vector(&mut masks, offset);
    moved.erase_mask = masks.paths;
    masks.paths = std::mem::take(&mut moved.clip_mask);
    translate_vector(&mut masks, offset);
    moved.clip_mask = masks.paths;
    if let Some(gradient) = &mut moved.fill_gradient {
        gradient.transform = Affine::compose(by(offset.x, offset.y), gradient.transform);
    }
    moved
}

fn translate_vector(vector: &mut VectorAsset, offset: Vec2) {
    for path in &mut vector.paths {
        for anchor in &mut path.anchors {
            anchor.point.x += offset.x;
            anchor.point.y += offset.y;
            if let Some(handle) = &mut anchor.in_handle {
                handle.x += offset.x;
                handle.y += offset.y;
            }
            if let Some(handle) = &mut anchor.out_handle {
                handle.x += offset.x;
                handle.y += offset.y;
            }
        }
    }
}

fn vector_bounds(vector: &VectorAsset) -> Option<(Vec2, Vec2)> {
    let mut min = Vec2::new(f32::INFINITY, f32::INFINITY);
    let mut max = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut found = false;
    for path in &vector.paths {
        for anchor in &path.anchors {
            min.x = min.x.min(anchor.point.x);
            min.y = min.y.min(anchor.point.y);
            max.x = max.x.max(anchor.point.x);
            max.y = max.y.max(anchor.point.y);
            found = true;
        }
    }
    found.then_some((min, max))
}

#[cfg(all(test, feature = "appearance-mask-eraser"))]
mod tests {
    use super::*;
    use q0s_format::transform::Affine;
    use q0s_format::v2::{
        Anchor, Layer, ProjectMeta, Q0rg, Rgba, VectorAppearance, VectorMaterial,
    };

    fn appearance_raw_project() -> ProjectV2 {
        let path = VPath {
            anchors: vec![
                Anchor {
                    point: Vec2::new(0.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 20.0),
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
        };
        let mut appearances = std::collections::HashMap::new();
        appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::SoftHalo {
                    radius: 8.0,
                    opacity: 0.5,
                },
                erase_mask: Vec::new(),
                material_source: Vec::new(),
                clip_mask: Vec::new(),
                field_transform: Affine::IDENTITY,
                fill_gradient: None,
            },
        );
        ProjectV2 {
            meta: ProjectMeta {
                name: "delete appearance regression".into(),
                fps: 24,
                stage_width: 640,
                stage_height: 480,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Vector(VectorAsset {
                asset_id: 1,
                paths: vec![path],
                fill: Some(Rgba {
                    r: 20,
                    g: 30,
                    b: 40,
                    a: 255,
                }),
                stroke: None,
            })],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: appearances,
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
                    name: "Layer 1".into(),
                    explicit_keyframes: vec![0],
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
        }
    }

    #[test]
    fn deleting_last_appearance_raw_path_keeps_project_save_valid() {
        let mut project = appearance_raw_project();
        assert!(remove_materialized_paths_and_objects(
            &mut project,
            &[PathRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
                path_idx: 0
            }],
            &[],
            0,
        ));
        q0s_format::v2::validate(&project)
            .expect("deleting the asset must also remove its sparse appearance metadata");
        assert!(!project.asset_appearances.contains_key(&1));
    }

    #[test]
    fn mixed_raw_and_q0rg_clipboard_pastes_as_one_centered_group() {
        let mut project = appearance_raw_project();
        project.asset_appearances.clear();
        let child_path = VPath {
            anchors: vec![
                Anchor {
                    point: Vec2::new(0.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 0.0),
                    in_handle: None,
                    out_handle: None,
                },
                Anchor {
                    point: Vec2::new(20.0, 20.0),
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
        };
        project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 2,
            paths: vec![child_path],
            fill: Some(Rgba {
                r: 30,
                g: 40,
                b: 50,
                a: 255,
            }),
            stroke: None,
        }));
        project.q0rgs.push(Q0rg {
            q0rg_id: 2,
            name: "Child".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Child Layer".into(),
                explicit_keyframes: vec![0],
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 0,
                    frame: 0,
                    target: Target::Asset(2),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: Default::default(),
                }],
            }],
        });
        project.q0rgs[0].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 42,
            frame: 0,
            target: Target::Q0rg(2),
            transform: Transform2D {
                tx: 100.0,
                ty: 0.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        });

        let payload = capture_clipboard(
            &project,
            &Selection::Mixed {
                paths: vec![PathRef {
                    q0rg_id: 1,
                    layer_id: 1,
                    placement_idx: 0,
                    path_idx: 0,
                }],
                objects: vec![PlacementRef {
                    q0rg_id: 1,
                    layer_id: 1,
                    placement_idx: 1,
                }],
            },
        );
        assert_eq!(payload.artwork_center, Some(Vec2::new(60.0, 10.0)));
        let target = Vec2::new(300.0, 200.0);
        let offset = paste_offset_for_target(&payload, target);
        assert_eq!(offset, Vec2::new(240.0, 190.0));

        let result = paste_payload(&mut project, 1, 1, 0, &payload, offset);
        assert_eq!(result.raw_placements.len(), 1);
        assert_eq!(result.objects.len(), 1);
        let (raw_min, raw_max) = result.raw_bounds.expect("pasted raw bounds");
        assert_eq!(raw_min, Vec2::new(240.0, 190.0));
        assert_eq!(raw_max, Vec2::new(260.0, 210.0));
        let pasted_object = &project.q0rgs[0].layers[0].placements[result.objects[0].placement_idx];
        assert_eq!(pasted_object.transform.tx, 340.0);
        assert_eq!(pasted_object.transform.ty, 190.0);
        let object_bounds = crate::render::placement_bbox(&project, pasted_object).unwrap();
        let pasted_group_center = Vec2::new(
            (raw_min.x.min(object_bounds.0) + raw_max.x.max(object_bounds.2)) * 0.5,
            (raw_min.y.min(object_bounds.1) + raw_max.y.max(object_bounds.3)) * 0.5,
        );
        assert_eq!(pasted_group_center, target);
        assert_eq!(pasted_object.transform.tx - raw_min.x, 100.0);
    }

    #[test]
    fn pasted_display_object_gets_fresh_instance_identity() {
        let mut project = appearance_raw_project();
        project.q0rgs[0].layers[0].placements[0].instance_id = 50;
        let payload = capture_clipboard(
            &project,
            &Selection::Placement {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            },
        );
        let result = paste_payload(&mut project, 1, 1, 0, &payload, Vec2::new(40.0, 0.0));
        assert_eq!(result.objects.len(), 1);
        let pasted = result.objects[0];
        let pasted_id = project.q0rgs[0].layers[0].placements[pasted.placement_idx].instance_id;
        assert_ne!(pasted_id, 0);
        assert_ne!(pasted_id, 50);
        assert_eq!(project.q0rgs[0].layers[0].placements[0].instance_id, 50);
        q0s_format::v2::validate(&project).expect("fresh pasted identity must validate");
    }

    #[cfg(feature = "appearance-mask-eraser")]
    #[test]
    fn convert_gradient_fill_to_q0rg_preserves_gradient_in_stage_space() {
        use q0s_format::transform::Affine;
        use q0s_format::v2::{
            GradientFill, GradientKind, GradientStop, VectorAppearance, VectorMaterial,
        };

        let make_grad_app = |with_stroke: bool| {
            let mut app = crate::EditorApp::default();
            let grad = GradientFill {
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
                    a11: 80.0,
                    a12: 0.0,
                    a21: 0.0,
                    a22: 80.0,
                    tx: 380.0,
                    ty: 280.0,
                },
            };
            let asset_id = 10;
            app.state.project.assets.push(Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![VPath {
                    anchors: [
                        Vec2::new(300.0, 200.0),
                        Vec2::new(460.0, 200.0),
                        Vec2::new(460.0, 360.0),
                        Vec2::new(300.0, 360.0),
                    ]
                    .into_iter()
                    .map(|point| Anchor {
                        point,
                        in_handle: None,
                        out_handle: None,
                    })
                    .collect(),
                    closed: true,
                }],
                fill: Some(Rgba {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                stroke: with_stroke.then_some(q0s_format::v2::Stroke {
                    color: Rgba {
                        r: 255,
                        g: 255,
                        b: 255,
                        a: 255,
                    },
                    width: 4.0,
                    cap: q0s_format::geom::CapShape::Round,
                    join: q0s_format::geom::JoinShape::Round,
                }),
            }));
            app.state.project.asset_appearances.insert(
                asset_id,
                VectorAppearance {
                    material: VectorMaterial::Solid,
                    erase_mask: Vec::new(),
                    material_source: Vec::new(),
                    clip_mask: Vec::new(),
                    field_transform: Affine::IDENTITY,
                    fill_gradient: Some(grad),
                },
            );
            app.state.project.q0rgs[0].layers[0].push_placement(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(asset_id),
                transform: Transform2D::IDENTITY,
                tween: Tween::None,
                fx: Default::default(),
            });
            app
        };

        let check_converted_symbol = |app: &crate::EditorApp, label: &str| {
            q0s_format::v2::validate(&app.state.project)
                .unwrap_or_else(|e| panic!("{label}: project must validate: {e}"));
            let outer = &app.state.project.q0rgs[0].layers[0].placements[0];
            let Target::Q0rg(sym_id) = outer.target else {
                panic!("{label}: expected Q0rg target");
            };
            let sym = app
                .state
                .project
                .q0rgs
                .iter()
                .find(|q| q.q0rg_id == sym_id)
                .expect("created symbol");
            let inner = &sym.layers[0].placements[0];
            let Target::Asset(inner_asset_id) = inner.target else {
                panic!("{label}: expected inner vector asset");
            };
            let appearance = app
                .state
                .project
                .asset_appearances
                .get(&inner_asset_id)
                .unwrap_or_else(|| panic!("{label}: gradient appearance must be preserved"));
            let effective = crate::paint::effective_fill_gradient(appearance)
                .unwrap_or_else(|| panic!("{label}: fill_gradient must be preserved"));
            // Sampling at the left/center/right of the shape in stage space must stay 0.0 / 0.5 / 1.0!
            let inv_outer = Affine::from_transform(outer.transform).inverse().unwrap();
            let left_local = inv_outer.apply(Vec2::new(300.0, 280.0));
            let mid_local = inv_outer.apply(Vec2::new(380.0, 280.0));
            let right_local = inv_outer.apply(Vec2::new(460.0, 280.0));
            assert!(
                (effective.position_at(left_local).unwrap() - 0.0).abs() < 1e-3,
                "{label}: left edge must stay at t=0.0, got {:?}",
                effective.position_at(left_local)
            );
            assert!(
                (effective.position_at(mid_local).unwrap() - 0.5).abs() < 1e-3,
                "{label}: center must stay at t=0.5, got {:?}",
                effective.position_at(mid_local)
            );
            assert!(
                (effective.position_at(right_local).unwrap() - 1.0).abs() < 1e-3,
                "{label}: right edge must stay at t=1.0, got {:?}",
                effective.position_at(right_local)
            );
        };

        let ctx = egui::Context::default();

        // Case 1: click-selected raw gradient fill -> Convert to Symbol
        let mut app1 = make_grad_app(false);
        app1.session.selection = Selection::RawParts {
            fills: vec![PathRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
                path_idx: 0,
            }],
            strokes: Vec::new(),
            stroke_segments: Vec::new(),
            objects: Vec::new(),
        };
        app1.handle(&ctx, crate::app::Action::ConvertSelectionToQ0rg);
        check_converted_symbol(&app1, "click-select fill-only");

        // Case 2: marquee RawArea on fill-only gradient -> Convert to Symbol
        let mut app2 = make_grad_app(false);
        app2.session.selection = Selection::RawArea {
            placements: vec![PlacementRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            }],
            objects: Vec::new(),
            bounds_min: Vec2::new(290.0, 190.0),
            bounds_max: Vec2::new(470.0, 370.0),
            clip_region: None,
        };
        app2.handle(&ctx, crate::app::Action::ConvertSelectionToQ0rg);
        check_converted_symbol(&app2, "marquee fill-only");

        // Case 3: marquee RawArea on filled+stroked gradient -> Convert to Symbol
        let mut app3 = make_grad_app(true);
        app3.session.selection = Selection::RawArea {
            placements: vec![PlacementRef {
                q0rg_id: 1,
                layer_id: 1,
                placement_idx: 0,
            }],
            objects: Vec::new(),
            bounds_min: Vec2::new(290.0, 190.0),
            bounds_max: Vec2::new(470.0, 370.0),
            clip_region: None,
        };
        app3.handle(&ctx, crate::app::Action::ConvertSelectionToQ0rg);
        check_converted_symbol(&app3, "marquee fill+stroke");
    }
}
