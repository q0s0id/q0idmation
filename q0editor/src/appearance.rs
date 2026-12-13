use std::collections::BTreeSet;

use geo::{BooleanOps, Buffer, Contains, Coord, LineString, MultiPolygon, Point, Polygon};
use q0s_format::transform::Affine;
use q0s_format::v2::{
    Anchor, Asset, Path as VPath, ProjectV2, Rgba, Target, Transform2D, Vec2, VectorAppearance,
    VectorAsset, VectorMaterial,
};

use crate::app::EditorApp;

pub const DEFAULT_HALO_RADIUS: f32 = 10.0;
pub const DEFAULT_HALO_OPACITY: f32 = 0.55;

pub fn default_brush_appearance() -> VectorAppearance {
    VectorAppearance {
        material: VectorMaterial::SoftHalo {
            radius: DEFAULT_HALO_RADIUS,
            opacity: DEFAULT_HALO_OPACITY,
        },
        erase_mask: Vec::new(),
        material_source: Vec::new(),
        clip_mask: Vec::new(),
        field_transform: Affine::IDENTITY,
        fill_gradient: None,
    }
}

/// Build the appearance for the single merged raw-fill asset produced by a
/// classic brush commit. Existing mask cuts follow same-colour paint through
/// merge drawing, while the freshly painted region clears those cuts so a new
/// stroke can genuinely paint back over an erased area.
pub(crate) fn merged_brush_appearance(
    project: &ProjectV2,
    same_color_asset_ids: &BTreeSet<u16>,
    freshly_painted: &MultiPolygon<f64>,
    material: VectorMaterial,
) -> VectorAppearance {
    let mut mask = MultiPolygon(Vec::new());
    for asset_id in same_color_asset_ids {
        let Some(appearance) = project.asset_appearances.get(asset_id) else {
            continue;
        };
        let coverage = transform_surface(
            &mask_paths_to_coverage(&appearance.erase_mask),
            appearance.field_transform,
        );
        if !coverage.0.is_empty() {
            mask = mask.union(&coverage);
        }
    }
    if !freshly_painted.0.is_empty() && !mask.0.is_empty() {
        mask = mask.difference(freshly_painted);
    }
    VectorAppearance {
        material,
        erase_mask: crate::brush::coverage_to_paths(&mask),
        material_source: Vec::new(),
        clip_mask: Vec::new(),
        field_transform: Affine::IDENTITY,
        fill_gradient: None,
    }
}

pub(crate) fn clone_asset_appearance(project: &mut ProjectV2, source: u16, destination: u16) {
    if let Some(appearance) = project.asset_appearances.get(&source).cloned() {
        project.asset_appearances.insert(destination, appearance);
    }
}

pub(crate) fn partition_appearance(
    original: &VectorAppearance,
    original_paths: &[VPath],
    partition_region: &MultiPolygon<f64>,
) -> Option<(VectorAppearance, VectorAppearance)> {
    let material_source = if original.material_source.is_empty() {
        original_paths.to_vec()
    } else {
        original.material_source.clone()
    };
    let material_geometry = rendered_curve_paths_surface(&material_source);
    if material_geometry.0.is_empty() {
        return None;
    }
    let full_support = material_support(&material_geometry, original.material);
    let old_clip = if original.clip_mask.is_empty() {
        full_support
    } else {
        mask_paths_to_coverage(&original.clip_mask)
    };
    let inverse_field = original.field_transform.inverse()?;
    let canonical_partition = transform_surface(partition_region, inverse_field);
    let selected_clip = old_clip.intersection(&canonical_partition);
    let source_clip = old_clip.difference(&canonical_partition);

    let make = |clip: MultiPolygon<f64>| VectorAppearance {
        material: original.material,
        erase_mask: original.erase_mask.clone(),
        material_source: material_source.clone(),
        clip_mask: crate::brush::coverage_to_linear_paths(&clip),
        field_transform: original.field_transform,
        fill_gradient: original.fill_gradient.clone(),
    };
    Some((make(source_clip), make(selected_clip)))
}

/// Fast partition for the common case where the appearance has no existing
/// post-material clip. Instead of buffering the entire material support just to
/// subtract one selected component, the stationary remainder keeps the original
/// source and records the selected resolved support as an additional erase mask.
/// The moving fragment freezes the original material source and clips that same
/// resolved field to the selected support. The two visible results are identical
/// to `partition_appearance`, but work scales with the selected component rather
/// than with the whole Advanced Brush asset.
pub(crate) fn partition_unclipped_appearance_by_source_subset(
    original: &VectorAppearance,
    original_paths: &[VPath],
    selected_paths: &[VPath],
) -> Option<(VectorAppearance, VectorAppearance)> {
    if !original.clip_mask.is_empty() || selected_paths.is_empty() {
        return None;
    }
    let inverse_field = original.field_transform.inverse()?;
    let selected_source = rendered_curve_paths_surface(selected_paths);
    if selected_source.0.is_empty() {
        return None;
    }
    let canonical_selected_source = transform_surface(&selected_source, inverse_field);
    let selected_support = material_support(&canonical_selected_source, original.material);
    if selected_support.0.is_empty() {
        return None;
    }

    let old_erase = mask_paths_to_coverage(&original.erase_mask);
    let remainder_erase = if old_erase.0.is_empty() {
        selected_support.clone()
    } else {
        old_erase.union(&selected_support)
    };

    let mut remainder = original.clone();
    remainder.erase_mask = crate::brush::coverage_to_linear_paths(&remainder_erase);

    let material_source = if original.material_source.is_empty() {
        original_paths.to_vec()
    } else {
        original.material_source.clone()
    };
    let selected = VectorAppearance {
        material: original.material,
        erase_mask: original.erase_mask.clone(),
        material_source,
        clip_mask: crate::brush::coverage_to_linear_paths(&selected_support),
        field_transform: original.field_transform,
        fill_gradient: original.fill_gradient.clone(),
    };
    Some((remainder, selected))
}

pub(crate) fn split_asset_appearance(
    project: &mut ProjectV2,
    source_asset_id: u16,
    selected_asset_id: u16,
    original_paths: &[VPath],
    partition_region: &MultiPolygon<f64>,
    source_empty: bool,
) {
    let Some(original) = project.asset_appearances.get(&source_asset_id).cloned() else {
        return;
    };
    if source_empty {
        project
            .asset_appearances
            .insert(selected_asset_id, original);
        return;
    }
    let Some((source, selected)) =
        partition_appearance(&original, original_paths, partition_region)
    else {
        return;
    };
    project
        .asset_appearances
        .insert(selected_asset_id, selected);
    project.asset_appearances.insert(source_asset_id, source);
}

pub(crate) fn freeze_material_source_from_current_body(
    vector: &VectorAsset,
    appearance: &mut VectorAppearance,
) -> bool {
    if !appearance.material_source.is_empty() {
        return false;
    }
    let Some(inverse_field) = appearance.field_transform.inverse() else {
        return false;
    };
    appearance.material_source = vector
        .paths
        .iter()
        .cloned()
        .map(|mut path| {
            for anchor in &mut path.anchors {
                anchor.point = inverse_field.apply(anchor.point);
                if let Some(point) = &mut anchor.in_handle {
                    *point = inverse_field.apply(*point);
                }
                if let Some(point) = &mut anchor.out_handle {
                    *point = inverse_field.apply(*point);
                }
            }
            path
        })
        .collect();
    true
}

pub(crate) fn transform_appearance(
    appearance: &VectorAppearance,
    transform: Affine,
) -> VectorAppearance {
    let mut transformed = appearance.clone();
    if !appearance.material_source.is_empty() {
        // Frozen canonical field: material_source, erase_mask, clip_mask, and
        // fill_gradient.transform live in canonical field space; renderers
        // compose `field_transform * gradient.transform`, so only update
        // `field_transform` and never double-transform `fill_gradient.transform`.
        transformed.field_transform = Affine::compose(transform, appearance.field_transform);
        return transformed;
    }
    // Unfrozen appearance (`material_source` is empty): `v2::validate` requires
    // `field_transform == Affine::IDENTITY`. Transform masks and gradient
    // directly in local vector space so the effective gradient moves once.
    let apply_paths = |paths: &mut [VPath]| {
        for path in paths {
            for anchor in &mut path.anchors {
                anchor.point = transform.apply(anchor.point);
                if let Some(handle) = &mut anchor.in_handle {
                    *handle = transform.apply(*handle);
                }
                if let Some(handle) = &mut anchor.out_handle {
                    *handle = transform.apply(*handle);
                }
            }
        }
    };
    apply_paths(&mut transformed.erase_mask);
    apply_paths(&mut transformed.clip_mask);
    if let Some(gradient) = &mut transformed.fill_gradient {
        gradient.transform = Affine::compose(
            transform,
            Affine::compose(appearance.field_transform, gradient.transform),
        );
    }
    transformed.field_transform = Affine::IDENTITY;
    transformed
}

pub(crate) fn transform_surface(
    surface: &MultiPolygon<f64>,
    transform: Affine,
) -> MultiPolygon<f64> {
    fn ring(line: &LineString<f64>, transform: Affine) -> LineString<f64> {
        LineString::new(
            line.0
                .iter()
                .map(|coord| {
                    let mapped =
                        transform.apply(q0s_format::v2::Vec2::new(coord.x as f32, coord.y as f32));
                    Coord {
                        x: f64::from(mapped.x),
                        y: f64::from(mapped.y),
                    }
                })
                .collect(),
        )
    }
    MultiPolygon(
        surface
            .0
            .iter()
            .map(|polygon| {
                Polygon::new(
                    ring(polygon.exterior(), transform),
                    polygon
                        .interiors()
                        .iter()
                        .map(|interior| ring(interior, transform))
                        .collect(),
                )
            })
            .collect(),
    )
}

pub(crate) fn paths_to_coverage(paths: &[VPath]) -> MultiPolygon<f64> {
    if paths.is_empty() {
        return MultiPolygon(Vec::new());
    }
    crate::brush::vector_fill_geometry(&VectorAsset {
        asset_id: 0,
        paths: paths.to_vec(),
        fill: Some(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        }),
        stroke: None,
    })
}

// The canonical brush geometry intentionally uses anchors alone for fast paint
// merging. A clipped appearance is rendered from this surface, however, so it
// must follow the same sampled Bezier outline as an uncut vector.
fn rendered_curve_surface(vector: &VectorAsset) -> MultiPolygon<f64> {
    if !vector.paths.iter().any(|path| {
        path.anchors
            .iter()
            .any(|anchor| anchor.in_handle.is_some() || anchor.out_handle.is_some())
    }) {
        return crate::brush::vector_fill_geometry(vector);
    }
    let flattened = VectorAsset {
        asset_id: vector.asset_id,
        paths: vector
            .paths
            .iter()
            .map(|path| VPath {
                anchors: crate::render::flatten_path(path)
                    .into_iter()
                    .map(|point| Anchor {
                        point,
                        in_handle: None,
                        out_handle: None,
                    })
                    .collect(),
                closed: path.closed,
            })
            .collect(),
        fill: vector.fill,
        stroke: None,
    };
    crate::brush::vector_fill_geometry(&flattened)
}

fn rendered_curve_paths_surface(paths: &[VPath]) -> MultiPolygon<f64> {
    rendered_curve_surface(&VectorAsset {
        asset_id: 0,
        paths: paths.to_vec(),
        fill: Some(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        }),
        stroke: None,
    })
}

pub(crate) fn mask_paths_to_coverage(paths: &[VPath]) -> MultiPolygon<f64> {
    paths_to_coverage(paths)
}

pub(crate) fn material_support(
    source: &MultiPolygon<f64>,
    material: VectorMaterial,
) -> MultiPolygon<f64> {
    match material {
        VectorMaterial::Solid => source.clone(),
        VectorMaterial::SoftHalo { radius, .. } => {
            use geo::algorithm::buffer::{BufferStyle, LineJoin};
            use geo::Simplify;
            let r = f64::from(radius.max(0.0));
            if r <= 1.0e-6 || source.0.is_empty() {
                return source.clone();
            }
            let vertex_count: usize = source
                .0
                .iter()
                .map(|p| {
                    p.exterior().0.len() + p.interiors().iter().map(|i| i.0.len()).sum::<usize>()
                })
                .sum();
            let style =
                BufferStyle::new(r).line_join(LineJoin::Round(std::f64::consts::TAU / 16.0));
            if vertex_count > 192 {
                let tol = (r * 0.04).clamp(0.15, 2.0);
                let simplified = source.simplify(tol);
                if !simplified.0.is_empty() {
                    return simplified.buffer_with_style(style);
                }
            }
            source.buffer_with_style(style)
        }
    }
}
fn point_segment_distance_sq(point: Point<f64>, a: Coord<f64>, b: Coord<f64>) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= f64::EPSILON {
        let px = point.x() - a.x;
        let py = point.y() - a.y;
        return px * px + py * py;
    }
    let t = (((point.x() - a.x) * dx + (point.y() - a.y) * dy) / len_sq).clamp(0.0, 1.0);
    let x = a.x + dx * t;
    let y = a.y + dy * t;
    let px = point.x() - x;
    let py = point.y() - y;
    px * px + py * py
}

fn ring_near_point(ring: &LineString<f64>, point: Point<f64>, distance: f64) -> bool {
    if distance < 0.0 {
        return false;
    }
    let limit_sq = distance * distance;
    ring.0
        .windows(2)
        .any(|segment| point_segment_distance_sq(point, segment[0], segment[1]) <= limit_sq)
}

pub(crate) fn surface_contains_or_near(
    surface: &MultiPolygon<f64>,
    point: Vec2,
    distance: f32,
) -> bool {
    let point = Point::new(f64::from(point.x), f64::from(point.y));
    if surface.contains(&point) {
        return true;
    }
    let distance = f64::from(distance.max(0.0));
    if distance <= 0.0 {
        return false;
    }
    surface.0.iter().any(|polygon| {
        ring_near_point(polygon.exterior(), point, distance)
            || polygon
                .interiors()
                .iter()
                .any(|ring| ring_near_point(ring, point, distance))
    })
}

pub(crate) fn material_support_contains_point(
    source: &MultiPolygon<f64>,
    material: VectorMaterial,
    point: Vec2,
    edge_tolerance: f32,
) -> bool {
    let radius = match material {
        VectorMaterial::Solid => 0.0,
        VectorMaterial::SoftHalo { radius, .. } => radius.max(0.0),
    };
    surface_contains_or_near(source, point, radius + edge_tolerance.max(0.0))
}

/// Hit-test the resolved material without constructing a polygonal buffer.
/// This is mathematically the same finite support test for a soft halo: a
/// point belongs to the buffer iff its distance to the filled source is at
/// most the halo radius. Selection/hover calls this every frame, so avoiding
/// `geo::Buffer` here is critical for dense classic-brush contours.
pub(crate) struct VisibleMaterialHitTester {
    inverse_field: Affine,
    support: MultiPolygon<f64>,
    material: VectorMaterial,
    support_is_post_material_clip: bool,
    erase: MultiPolygon<f64>,
}

impl VisibleMaterialHitTester {
    pub(crate) fn canonical_point(&self, point: Vec2) -> Vec2 {
        self.inverse_field.apply(point)
    }

    pub(crate) fn contains(&self, point: Vec2, edge_tolerance: f32) -> bool {
        let canonical_point = self.canonical_point(point);
        let inside_support = if self.support_is_post_material_clip {
            surface_contains_or_near(&self.support, canonical_point, edge_tolerance)
        } else {
            material_support_contains_point(
                &self.support,
                self.material,
                canonical_point,
                edge_tolerance,
            )
        };
        inside_support && !surface_contains_or_near(&self.erase, canonical_point, 0.001)
    }
}

pub(crate) fn prepare_visible_material_hit_tester(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> Option<VisibleMaterialHitTester> {
    let Some(appearance) = appearance else {
        return Some(VisibleMaterialHitTester {
            inverse_field: Affine::IDENTITY,
            support: crate::brush::vector_fill_geometry(vector),
            material: VectorMaterial::Solid,
            support_is_post_material_clip: false,
            erase: MultiPolygon(Vec::new()),
        });
    };
    let inverse_field = appearance.field_transform.inverse()?;
    let support_is_post_material_clip = !appearance.clip_mask.is_empty();
    let support = if support_is_post_material_clip {
        let clip = mask_paths_to_coverage(&appearance.clip_mask);
        if appearance.material == VectorMaterial::Solid {
            material_source_surface(vector, appearance).intersection(&clip)
        } else {
            clip
        }
    } else {
        material_source_surface(vector, appearance)
    };
    Some(VisibleMaterialHitTester {
        inverse_field,
        support,
        material: appearance.material,
        support_is_post_material_clip,
        erase: mask_paths_to_coverage(&appearance.erase_mask),
    })
}

pub(crate) fn visible_material_contains_point(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
    point: Vec2,
    edge_tolerance: f32,
) -> bool {
    prepare_visible_material_hit_tester(vector, appearance)
        .is_some_and(|tester| tester.contains(point, edge_tolerance))
}

fn path_anchor_bounds(paths: &[VPath]) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut found = false;
    for anchor in paths
        .iter()
        .filter(|path| path.closed)
        .flat_map(|path| path.anchors.iter())
    {
        if !anchor.point.x.is_finite() || !anchor.point.y.is_finite() {
            continue;
        }
        min_x = min_x.min(anchor.point.x);
        min_y = min_y.min(anchor.point.y);
        max_x = max_x.max(anchor.point.x);
        max_y = max_y.max(anchor.point.y);
        found = true;
    }
    found.then_some((min_x, min_y, max_x, max_y))
}

pub(crate) fn transform_bounds(
    bounds: (f32, f32, f32, f32),
    transform: Affine,
) -> Option<(f32, f32, f32, f32)> {
    let (min_x, min_y, max_x, max_y) = bounds;
    let corners = [
        Vec2::new(min_x, min_y),
        Vec2::new(max_x, min_y),
        Vec2::new(max_x, max_y),
        Vec2::new(min_x, max_y),
    ];
    let mut out = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    for corner in corners {
        let point = transform.apply(corner);
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        out.0 = out.0.min(point.x);
        out.1 = out.1.min(point.y);
        out.2 = out.2.max(point.x);
        out.3 = out.3.max(point.y);
    }
    Some(out)
}

fn intersect_bounds(
    left: (f32, f32, f32, f32),
    right: (f32, f32, f32, f32),
) -> Option<(f32, f32, f32, f32)> {
    let bounds = (
        left.0.max(right.0),
        left.1.max(right.1),
        left.2.min(right.2),
        left.3.min(right.3),
    );
    (bounds.0 <= bounds.2 && bounds.1 <= bounds.3).then_some(bounds)
}

/// Cheap conservative visual bounds for interactive selection UI. Unlike the
/// exact material surface this never buffers a dense brush polygon. Partial erase-mask
/// cutouts are ignored for the outer box unless they provably erase the complete
/// finite envelope. Hit-testing remains exact while the transform UI stays cheap.
pub(crate) fn fast_visible_material_bounds_for_paths(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
    path_indices: &[usize],
) -> Option<(f32, f32, f32, f32)> {
    if let Some(appearance) = appearance.filter(|appearance| is_masked_solid(appearance)) {
        let visible = visible_material_surface_for_paths(vector, Some(appearance), path_indices);
        let bounds = geo::BoundingRect::bounding_rect(&visible)?;
        return Some((
            bounds.min().x as f32,
            bounds.min().y as f32,
            bounds.max().x as f32,
            bounds.max().y as f32,
        ));
    }
    conservative_visible_material_bounds_for_paths(vector, appearance, path_indices)
}

fn conservative_visible_material_bounds_for_paths(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
    path_indices: &[usize],
) -> Option<(f32, f32, f32, f32)> {
    let mut selected_bounds: Option<(f32, f32, f32, f32)> = None;
    for path in path_indices
        .iter()
        .filter_map(|index| vector.paths.get(*index))
        .filter(|path| path.closed)
    {
        for anchor in &path.anchors {
            let point = anchor.point;
            if !point.x.is_finite() || !point.y.is_finite() {
                continue;
            }
            selected_bounds = Some(match selected_bounds {
                Some((min_x, min_y, max_x, max_y)) => (
                    min_x.min(point.x),
                    min_y.min(point.y),
                    max_x.max(point.x),
                    max_y.max(point.y),
                ),
                None => (point.x, point.y, point.x, point.y),
            });
        }
    }
    let selected_bounds = selected_bounds?;
    let Some(appearance) = appearance else {
        return Some(selected_bounds);
    };

    // Fresh, untransformed glow has no separate frozen field yet. Its visible
    // support is exactly the selected body bounds expanded by the material
    // radius, so the selection UI must not walk a dense source path every frame.
    if appearance.material_source.is_empty()
        && appearance.clip_mask.is_empty()
        && appearance.erase_mask.is_empty()
        && appearance.field_transform == Affine::IDENTITY
    {
        let radius = match appearance.material {
            VectorMaterial::Solid => 0.0,
            VectorMaterial::SoftHalo { radius, .. } => radius.max(0.0),
        };
        return Some((
            selected_bounds.0 - radius,
            selected_bounds.1 - radius,
            selected_bounds.2 + radius,
            selected_bounds.3 + radius,
        ));
    }

    let all_closed_selected = vector
        .paths
        .iter()
        .enumerate()
        .filter(|(_, path)| path.closed)
        .all(|(index, _)| path_indices.contains(&index));

    let radius = match appearance.material {
        VectorMaterial::Solid => 0.0,
        VectorMaterial::SoftHalo { radius, .. } => radius.max(0.0),
    };
    let row_x = (appearance.field_transform.a11 * appearance.field_transform.a11
        + appearance.field_transform.a12 * appearance.field_transform.a12)
        .sqrt();
    let row_y = (appearance.field_transform.a21 * appearance.field_transform.a21
        + appearance.field_transform.a22 * appearance.field_transform.a22)
        .sqrt();

    let canonical_whole_bounds = if appearance.clip_mask.is_empty() {
        let source_paths = if appearance.material_source.is_empty() {
            &vector.paths
        } else {
            &appearance.material_source
        };
        let mut bounds = path_anchor_bounds(source_paths)?;
        if let VectorMaterial::SoftHalo { radius, .. } = appearance.material {
            let radius = radius.max(0.0);
            bounds.0 -= radius;
            bounds.1 -= radius;
            bounds.2 += radius;
            bounds.3 += radius;
        }
        bounds
    } else {
        path_anchor_bounds(&appearance.clip_mask)?
    };

    if !appearance.erase_mask.is_empty() {
        // Usually a partial eraser cannot possibly cover the complete visual
        // envelope, so reject that case using anchor bounds alone. Only when
        // the erase bbox encloses the whole finite support do we pay for one
        // rectangle-vs-mask boolean operation. This preserves the important
        // "fully erased => no selection" invariant without ever buffering the
        // dense brush source in the per-frame UI path.
        if let Some(erase_bounds) = path_anchor_bounds(&appearance.erase_mask) {
            let can_cover_whole = erase_bounds.0 <= canonical_whole_bounds.0
                && erase_bounds.1 <= canonical_whole_bounds.1
                && erase_bounds.2 >= canonical_whole_bounds.2
                && erase_bounds.3 >= canonical_whole_bounds.3;
            if can_cover_whole {
                let (min_x, min_y, max_x, max_y) = canonical_whole_bounds;
                let envelope = MultiPolygon(vec![Polygon::new(
                    LineString::new(vec![
                        Coord {
                            x: f64::from(min_x),
                            y: f64::from(min_y),
                        },
                        Coord {
                            x: f64::from(max_x),
                            y: f64::from(min_y),
                        },
                        Coord {
                            x: f64::from(max_x),
                            y: f64::from(max_y),
                        },
                        Coord {
                            x: f64::from(min_x),
                            y: f64::from(max_y),
                        },
                        Coord {
                            x: f64::from(min_x),
                            y: f64::from(min_y),
                        },
                    ]),
                    Vec::new(),
                )]);
                let erase = mask_paths_to_coverage(&appearance.erase_mask);
                if envelope.difference(&erase).0.is_empty() {
                    return None;
                }
            }
        }
    }

    let whole_bounds = transform_bounds(canonical_whole_bounds, appearance.field_transform)?;

    if all_closed_selected {
        return Some(whole_bounds);
    }

    let partial = (
        selected_bounds.0 - radius * row_x,
        selected_bounds.1 - radius * row_y,
        selected_bounds.2 + radius * row_x,
        selected_bounds.3 + radius * row_y,
    );
    intersect_bounds(partial, whole_bounds).or(Some(partial))
}

/// Opaque/vector body that is still visible after the non-destructive erase
/// mask. This is what the editor tessellates as real vector geometry.
pub(crate) fn material_source_surface(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
) -> MultiPolygon<f64> {
    let source = if appearance.material_source.is_empty() {
        vector
    } else {
        return rendered_curve_paths_surface(&appearance.material_source);
    };
    rendered_curve_surface(source)
}

fn clip_surface(surface: MultiPolygon<f64>, appearance: &VectorAppearance) -> MultiPolygon<f64> {
    if appearance.clip_mask.is_empty() {
        surface
    } else {
        let clip = transform_surface(
            &mask_paths_to_coverage(&appearance.clip_mask),
            appearance.field_transform,
        );
        surface.intersection(&clip)
    }
}

/// Opaque/vector body that is still visible after the post-material fragment
/// clip and the non-destructive erase mask. The body itself remains real vector
/// geometry; the frozen material source is used only by the filter layer.
pub(crate) fn visible_source_surface_for_vector(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> MultiPolygon<f64> {
    let source = rendered_curve_surface(vector);
    let Some(appearance) = appearance else {
        return source;
    };
    let clipped = clip_surface(source, appearance);
    let mask = transform_surface(
        &mask_paths_to_coverage(&appearance.erase_mask),
        appearance.field_transform,
    );
    if mask.0.is_empty() {
        clipped
    } else {
        clipped.difference(&mask)
    }
}

/// Same visible vector body expressed in the appearance field's canonical
/// coordinates. Clip/erase masks already live in this space. Caching this result
/// lets affine edits change only `field_transform`; the expensive booleans do not
/// need to run again for every repaint while the object moves or the view zooms.
pub(crate) fn canonical_visible_source_surface_for_vector(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
) -> Option<MultiPolygon<f64>> {
    let inverse_field = appearance.field_transform.inverse()?;
    let source = transform_surface(&rendered_curve_surface(vector), inverse_field);
    let clipped = if appearance.clip_mask.is_empty() {
        source
    } else {
        source.intersection(&mask_paths_to_coverage(&appearance.clip_mask))
    };
    let erase = mask_paths_to_coverage(&appearance.erase_mask);
    Some(if erase.0.is_empty() {
        clipped
    } else {
        clipped.difference(&erase)
    })
}

/// Full selectable visual support. Split fragments keep a frozen material
/// source and a post-material clip, so moving a cut piece carries the exact
/// resolved slice instead of generating a fresh glow along the cut edge.
/// Computes the exact canonical-space intersection between `region` (in stage space)
/// and the asset's visible material support without buffering the entire stroke.
/// For `SoftHalo { radius }`, only source geometry within `radius` of `canonical_region`
/// can contribute to `buffer(source, radius) ∩ canonical_region`.
fn canonical_erase_cut_for_region(
    vector: &VectorAsset,
    appearance: &VectorAppearance,
    region: &MultiPolygon<f64>,
) -> Option<MultiPolygon<f64>> {
    let inverse_field = appearance.field_transform.inverse()?;
    let canonical_region = transform_surface(region, inverse_field);
    let region_rect = geo::BoundingRect::bounding_rect(&canonical_region)?;
    let local_support = if appearance.clip_mask.is_empty() {
        match appearance.material {
            VectorMaterial::Solid => {
                material_source_surface(vector, appearance).intersection(&canonical_region)
            }
            VectorMaterial::SoftHalo { radius, .. } => {
                let pad = f64::from(radius.max(0.0)) + 2.0;
                let window = geo::Rect::new(
                    geo::coord! {
                        x: region_rect.min().x - pad,
                        y: region_rect.min().y - pad,
                    },
                    geo::coord! {
                        x: region_rect.max().x + pad,
                        y: region_rect.max().y + pad,
                    },
                )
                .to_polygon();
                let local_source =
                    material_source_surface(vector, appearance).intersection(&window);
                if local_source.0.is_empty() {
                    return None;
                }
                material_support(&local_source, appearance.material).intersection(&canonical_region)
            }
        }
    } else if appearance.material == VectorMaterial::Solid {
        material_source_surface(vector, appearance)
            .intersection(&mask_paths_to_coverage(&appearance.clip_mask))
            .intersection(&canonical_region)
    } else {
        mask_paths_to_coverage(&appearance.clip_mask).intersection(&canonical_region)
    };
    if local_support.0.is_empty() {
        return None;
    }
    let mask = mask_paths_to_coverage(&appearance.erase_mask);
    let canonical_cut = if mask.0.is_empty() {
        local_support
    } else {
        local_support.difference(&mask)
    };
    (!canonical_cut.0.is_empty()).then_some(canonical_cut)
}

pub(crate) fn visible_material_surface_for_vector(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> MultiPolygon<f64> {
    let Some(appearance) = appearance else {
        return crate::brush::vector_fill_geometry(vector);
    };
    // A post-material fragment clip is already a partition of the finite
    // resolved material support. Re-buffering the frozen source on every
    // selection/hover frame is both redundant and extremely expensive.
    let clipped = if appearance.clip_mask.is_empty() {
        let material_source = material_source_surface(vector, appearance);
        material_support(&material_source, appearance.material)
    } else if appearance.material == VectorMaterial::Solid {
        material_source_surface(vector, appearance)
            .intersection(&mask_paths_to_coverage(&appearance.clip_mask))
    } else {
        mask_paths_to_coverage(&appearance.clip_mask)
    };
    let mask = mask_paths_to_coverage(&appearance.erase_mask);
    let canonical_visible = if mask.0.is_empty() {
        clipped
    } else {
        clipped.difference(&mask)
    };
    transform_surface(&canonical_visible, appearance.field_transform)
}

pub(crate) fn is_masked_solid(appearance: &VectorAppearance) -> bool {
    appearance.material == VectorMaterial::Solid
        && (!appearance.clip_mask.is_empty() || !appearance.erase_mask.is_empty())
}

pub(crate) fn solid_masked_surface(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
) -> Option<MultiPolygon<f64>> {
    let appearance = appearance.filter(|appearance| is_masked_solid(appearance))?;
    Some(visible_material_surface_for_vector(
        vector,
        Some(appearance),
    ))
}

pub(crate) fn visible_material_surface_for_paths(
    vector: &VectorAsset,
    appearance: Option<&VectorAppearance>,
    path_indices: &[usize],
) -> MultiPolygon<f64> {
    if let Some(appearance) = appearance {
        let all_closed_selected = vector
            .paths
            .iter()
            .enumerate()
            .filter(|(_, path)| path.closed)
            .all(|(index, _)| path_indices.contains(&index));
        if all_closed_selected {
            return visible_material_surface_for_vector(vector, Some(appearance));
        }
    }
    let subset = VectorAsset {
        asset_id: vector.asset_id,
        paths: path_indices
            .iter()
            .filter_map(|index| vector.paths.get(*index).cloned())
            .collect(),
        fill: vector.fill,
        stroke: None,
    };
    let subset_source = rendered_curve_surface(&subset);
    let Some(appearance) = appearance else {
        return subset_source;
    };
    let Some(inverse_field) = appearance.field_transform.inverse() else {
        return MultiPolygon(Vec::new());
    };
    let canonical_subset = transform_surface(&subset_source, inverse_field);
    let canonical_support = material_support(&canonical_subset, appearance.material);
    let visible_subset_support = transform_surface(&canonical_support, appearance.field_transform);
    visible_material_surface_for_vector(vector, Some(appearance))
        .intersection(&visible_subset_support)
}

pub(crate) fn asset_visible_material_bounds_fast(
    project: &ProjectV2,
    asset_id: u16,
) -> Option<(f32, f32, f32, f32)> {
    let Asset::Vector(vector) = project.assets.iter().find(|asset| asset.id() == asset_id)? else {
        return None;
    };
    if vector.fill.is_none() || vector.stroke.is_some() {
        return None;
    }
    let path_indices: Vec<usize> = vector
        .paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| path.closed.then_some(index))
        .collect();
    fast_visible_material_bounds_for_paths(
        vector,
        project.asset_appearances.get(&asset_id),
        &path_indices,
    )
}
#[cfg(test)]
pub(crate) fn asset_visible_material_bounds(
    project: &ProjectV2,
    asset_id: u16,
) -> Option<(f32, f32, f32, f32)> {
    let Asset::Vector(vector) = project.assets.iter().find(|asset| asset.id() == asset_id)? else {
        return None;
    };
    if vector.fill.is_none() || vector.stroke.is_some() {
        return None;
    }
    let surface =
        visible_material_surface_for_vector(vector, project.asset_appearances.get(&asset_id));
    let bounds = geo::BoundingRect::bounding_rect(&surface)?;
    Some((
        bounds.min().x as f32,
        bounds.min().y as f32,
        bounds.max().x as f32,
        bounds.max().y as f32,
    ))
}

/// Erase the resolved appearance, not the source vector. The exact eraser
/// footprint is intersected with the finite material support and then unioned
/// into the asset-local mask. No radius is added to the eraser region.
pub fn erase_visible_region(app: &mut EditorApp, region: MultiPolygon<f64>) -> bool {
    let mut changed = std::collections::HashSet::new();
    let mut touches_named_or_filed = false;
    erase_visible_region_impl(
        app,
        region,
        true,
        None,
        &mut changed,
        &mut touches_named_or_filed,
    )
}

pub(crate) fn erase_visible_region_with_patch(
    app: &mut EditorApp,
    region: MultiPolygon<f64>,
    patch: Option<&mut crate::state::LayerPatch>,
    changed_out: &mut std::collections::HashSet<u16>,
    touches_named_or_filed_out: &mut bool,
) -> bool {
    erase_visible_region_impl(
        app,
        region,
        false,
        patch,
        changed_out,
        touches_named_or_filed_out,
    )
}

fn erase_visible_region_impl(
    app: &mut EditorApp,
    region: MultiPolygon<f64>,
    snapshot: bool,
    mut external_patch: Option<&mut crate::state::LayerPatch>,
    changed_out: &mut std::collections::HashSet<u16>,
    touches_named_or_filed_out: &mut bool,
) -> bool {
    if region.0.is_empty() || app.state.project.asset_appearances.is_empty() {
        return false;
    }
    let q0rg_id = app.session.current_q0rg_id;
    let layer_id = app.session.current_layer_id;
    let frame = app.session.current_frame;
    if !app.state.project.layer_is_visible(q0rg_id, layer_id)
        || app.state.project.layer_is_locked(q0rg_id, layer_id)
    {
        return false;
    }
    let Some(layer) = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return false;
    };

    let Some(region_bounds) = geo::BoundingRect::bounding_rect(&region) else {
        return false;
    };
    let mut candidate_ids = std::collections::HashSet::new();
    for (placement_idx, _) in crate::render::active_placements_at(layer, frame) {
        let Some(placement) = layer.placements.get(placement_idx) else {
            continue;
        };
        if placement.transform != Transform2D::IDENTITY || placement.tween.is_motion() {
            continue;
        }
        let Target::Asset(asset_id) = placement.target else {
            continue;
        };
        if app.state.project.asset_appearances.contains_key(&asset_id) {
            candidate_ids.insert(asset_id);
        }
    }
    if candidate_ids.is_empty() {
        return false;
    }
    let mut cuts_by_asset = std::collections::BTreeMap::new();
    let mut seen = 0_usize;
    for asset in &app.state.project.assets {
        let asset_id = asset.id();
        if !candidate_ids.contains(&asset_id) {
            continue;
        }
        seen += 1;
        if let Asset::Vector(vector) = asset {
            if vector.fill.is_some() && vector.stroke.is_none() {
                if let Some(appearance) = app.state.project.asset_appearances.get(&asset_id) {
                    let indices: Vec<_> = (0..vector.paths.len()).collect();
                    if let Some((min_x, min_y, max_x, max_y)) =
                        conservative_visible_material_bounds_for_paths(
                            vector,
                            Some(appearance),
                            &indices,
                        )
                    {
                        if !(f64::from(max_x) < region_bounds.min().x
                            || f64::from(min_x) > region_bounds.max().x
                            || f64::from(max_y) < region_bounds.min().y
                            || f64::from(min_y) > region_bounds.max().y)
                        {
                            if let Some(canonical_cut) =
                                canonical_erase_cut_for_region(vector, appearance, &region)
                            {
                                cuts_by_asset.insert(asset_id, canonical_cut);
                            }
                        }
                    }
                }
            }
        }
        if seen == candidate_ids.len() {
            break;
        }
    }
    if cuts_by_asset.is_empty() {
        return false;
    }

    let writable_asset_ids = cuts_by_asset.keys().copied().collect::<BTreeSet<_>>();
    let pivot_before = app.session.history_pivot_state();
    let mut own_patch = if snapshot {
        crate::state::LayerPatch::capture_layers(&app.state.project, &[(q0rg_id, layer_id)])
    } else {
        None
    };
    if snapshot && own_patch.is_none() {
        app.history
            .snapshot_with_session(&app.state.project, &app.session);
    }
    if let Some(patch) = own_patch.as_mut().or(external_patch.as_deref_mut()) {
        patch.record_assets_before(&app.state.project, writable_asset_ids.iter().copied());
    }
    for &asset_id in &writable_asset_ids {
        if app
            .state
            .project
            .runtime
            .library_item_folders
            .contains_key(&q0s_format::v2::LibraryItemReference::Asset(asset_id))
            || !crate::graphics::plain_name(
                app.state
                    .project
                    .asset_names
                    .get(&asset_id)
                    .map(String::as_str),
            )
        {
            *touches_named_or_filed_out = true;
        }
    }
    if crate::tools::materialize_layer_keyframe_for_edit(
        &mut app.state.project,
        q0rg_id,
        layer_id,
        frame,
    )
    .is_none()
    {
        return false;
    }
    let writable = crate::brush::prepare_writable_raw_assets(
        &mut app.state.project,
        q0rg_id,
        layer_id,
        frame,
        &writable_asset_ids,
    );
    let mut cloned_count: isize = 0;
    for (&original_id, &new_id) in &writable {
        if new_id != original_id {
            cloned_count += 1;
            if let Some(patch) = own_patch.as_mut().or(external_patch.as_deref_mut()) {
                patch.record_new_asset(new_id);
            }
        }
    }

    let mut changed = false;
    for (original_asset_id, canonical_cut) in cuts_by_asset {
        let asset_id = writable
            .get(&original_asset_id)
            .copied()
            .unwrap_or(original_asset_id);
        let Some(appearance) = app.state.project.asset_appearances.get(&asset_id).cloned() else {
            continue;
        };
        let old_mask = mask_paths_to_coverage(&appearance.erase_mask);
        let new_mask = if old_mask.0.is_empty() {
            canonical_cut
        } else {
            old_mask.union(&canonical_cut)
        };
        let new_paths = crate::brush::coverage_to_linear_paths(&new_mask);
        if new_paths != appearance.erase_mask {
            if let Some(entry) = app.state.project.asset_appearances.get_mut(&asset_id) {
                entry.erase_mask = new_paths;
                changed_out.insert(asset_id);
                changed = true;
            }
        }
    }

    if changed {
        app.session.selection = crate::state::Selection::None;
        app.session.status = "Appearance mask erased".to_string();
        if snapshot {
            if let Some(patch) = own_patch {
                app.history
                    .push_layer_patch_with_pivot(patch, Some(pivot_before));
            }
            app.mark_raw_drawing_changed(
                q0rg_id,
                layer_id,
                changed_out,
                false,
                cloned_count,
                *touches_named_or_filed_out,
            );
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use geo::{Area, BoundingRect, Contains, Coord, LineString, Point, Polygon};
    use q0s_format::v2::{Anchor, GradientFill, GradientKind, GradientStop, Placement};

    use super::*;

    fn square_path(min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> VPath {
        VPath {
            anchors: [
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ]
            .into_iter()
            .map(|(x, y)| Anchor {
                point: q0s_format::v2::Vec2::new(x, y),
                in_handle: None,
                out_handle: None,
            })
            .collect(),
            closed: true,
        }
    }

    fn rect_region(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> MultiPolygon<f64> {
        MultiPolygon(vec![Polygon::new(
            LineString::new(vec![
                Coord { x: min_x, y: min_y },
                Coord { x: max_x, y: min_y },
                Coord { x: max_x, y: max_y },
                Coord { x: min_x, y: max_y },
                Coord { x: min_x, y: min_y },
            ]),
            Vec::new(),
        )])
    }

    fn app_with_appearance() -> EditorApp {
        let mut app = EditorApp::default();
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 1,
            paths: vec![square_path(0.0, 0.0, 10.0, 10.0)],
            fill: Some(Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            }),
            stroke: None,
        }));
        app.state.project.asset_appearances.insert(
            1,
            VectorAppearance {
                material: VectorMaterial::SoftHalo {
                    radius: 10.0,
                    opacity: 0.5,
                },
                erase_mask: Vec::new(),
                material_source: Vec::new(),
                clip_mask: Vec::new(),
                field_transform: q0s_format::transform::Affine::IDENTITY,
                fill_gradient: None,
            },
        );
        app.state.project.q0rgs[0].layers[0]
            .placements
            .push(Placement {
                pivot: None,
                instance_id: 0,
                frame: 0,
                target: Target::Asset(1),
                transform: Transform2D::IDENTITY,
                tween: q0s_format::v2::Tween::None,
                fx: Default::default(),
            });
        app
    }

    #[test]
    fn splitting_gradient_fill_preserves_the_same_gradient_field_on_both_fragments() {
        let path = square_path(0.0, 0.0, 10.0, 10.0);
        let gradient = GradientFill {
            kind: GradientKind::Radial,
            stops: vec![
                GradientStop {
                    position: 0.0,
                    color: Rgba {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 48,
                    },
                },
                GradientStop {
                    position: 1.0,
                    color: Rgba {
                        r: 0,
                        g: 0,
                        b: 255,
                        a: 220,
                    },
                },
            ],
            transform: Affine {
                a11: 5.0,
                a12: 0.5,
                a21: -0.25,
                a22: 4.0,
                tx: 5.0,
                ty: 5.0,
            },
        };
        let original = VectorAppearance {
            material: VectorMaterial::Solid,
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: Some(gradient.clone()),
        };
        let partition = rect_region(5.0, -5.0, 15.0, 15.0);
        let (left, right) =
            partition_appearance(&original, std::slice::from_ref(&path), &partition)
                .expect("gradient partition");
        assert_eq!(left.fill_gradient.as_ref(), Some(&gradient));
        assert_eq!(right.fill_gradient.as_ref(), Some(&gradient));
    }

    #[test]
    fn splitting_glowing_fill_partitions_original_material_instead_of_reblurring_fragments() {
        let mut app = app_with_appearance();
        let original_paths = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let original_vector = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.clone(),
            _ => unreachable!(),
        };
        let original_appearance = app.state.project.asset_appearances[&1].clone();
        let original_visible =
            visible_material_surface_for_vector(&original_vector, Some(&original_appearance));

        let left_path = square_path(0.0, 0.0, 5.0, 10.0);
        let right_path = square_path(5.0, 0.0, 10.0, 10.0);
        if let Asset::Vector(vector) = &mut app.state.project.assets[0] {
            vector.paths = vec![left_path];
        }
        app.state.project.assets.push(Asset::Vector(VectorAsset {
            asset_id: 2,
            paths: vec![right_path],
            fill: original_vector.fill,
            stroke: None,
        }));
        let partition = rect_region(5.0, -20.0, 30.0, 30.0);
        split_asset_appearance(
            &mut app.state.project,
            1,
            2,
            &original_paths,
            &partition,
            false,
        );

        let left_appearance = &app.state.project.asset_appearances[&1];
        let right_appearance = &app.state.project.asset_appearances[&2];
        assert_eq!(left_appearance.material_source, original_paths);
        assert_eq!(right_appearance.material_source, original_paths);
        let left_vector = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector,
            _ => unreachable!(),
        };
        let right_vector = match &app.state.project.assets[1] {
            Asset::Vector(vector) => vector,
            _ => unreachable!(),
        };
        let left_visible = visible_material_surface_for_vector(left_vector, Some(left_appearance));
        let right_visible =
            visible_material_surface_for_vector(right_vector, Some(right_appearance));
        let reconstructed = left_visible.union(&right_visible);
        assert!(
            original_visible
                .difference(&reconstructed)
                .union(&reconstructed.difference(&original_visible))
                .unsigned_area()
                < 0.05,
            "post-material fragments must reconstruct the pre-split appearance field"
        );
        assert!(left_visible.intersection(&right_visible).unsigned_area() < 0.05);
        let right_bounds = right_visible
            .bounding_rect()
            .expect("right fragment bounds");
        assert!(
            right_bounds.min().x >= 4.95,
            "right fragment must not generate a new halo across the cut edge: {right_bounds:?}"
        );
    }

    #[test]
    fn canonical_visible_body_matches_current_space_clip_and_erase_after_affine() {
        let canonical_path = square_path(0.0, 0.0, 20.0, 20.0);
        let field = Affine::from_transform(Transform2D {
            tx: 31.0,
            ty: -17.0,
            sx: 1.2,
            sy: 0.85,
            rotation: 0.23,
            skew_x: 0.08,
            skew_y: -0.04,
        });
        let mut current_path = canonical_path.clone();
        for anchor in &mut current_path.anchors {
            anchor.point = field.apply(anchor.point);
            if let Some(point) = &mut anchor.in_handle {
                *point = field.apply(*point);
            }
            if let Some(point) = &mut anchor.out_handle {
                *point = field.apply(*point);
            }
        }
        let vector = VectorAsset {
            asset_id: 17,
            paths: vec![current_path],
            fill: Some(Rgba {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            }),
            stroke: None,
        };
        let appearance = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 9.0,
                opacity: 0.6,
            },
            erase_mask: vec![square_path(3.0, 3.0, 6.0, 6.0)],
            material_source: vec![canonical_path],
            clip_mask: vec![square_path(-2.0, -2.0, 13.0, 22.0)],
            field_transform: field,
            fill_gradient: None,
        };

        let current = visible_source_surface_for_vector(&vector, Some(&appearance));
        let canonical = canonical_visible_source_surface_for_vector(&vector, &appearance)
            .expect("invertible field");
        let rebuilt_current = transform_surface(&canonical, field);
        let mismatch = current.difference(&rebuilt_current).unsigned_area()
            + rebuilt_current.difference(&current).unsigned_area();
        assert!(
            mismatch < 0.05,
            "canonical cached body changed visible vector pixels: mismatch={mismatch}",
        );
    }

    #[test]
    fn fast_unclipped_partition_matches_exact_resolved_material() {
        let left = square_path(0.0, 0.0, 20.0, 20.0);
        let right = square_path(28.0, 0.0, 48.0, 20.0);
        let vector = VectorAsset {
            asset_id: 1,
            paths: vec![left.clone(), right.clone()],
            fill: Some(Rgba {
                r: 32,
                g: 48,
                b: 64,
                a: 255,
            }),
            stroke: None,
        };
        let mut original = VectorAppearance {
            material: VectorMaterial::SoftHalo {
                radius: 8.0,
                opacity: 0.7,
            },
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: None,
        };
        // Exercise pre-existing mask content too: both partition paths must retain
        // the same already-erased pixels while assigning the selected glow support.
        original.erase_mask = crate::brush::coverage_to_paths(&rect_region(5.0, 5.0, 9.0, 9.0));

        let selected_visible = visible_material_surface_for_paths(&vector, Some(&original), &[0]);
        let (exact_remainder, exact_selected) =
            partition_appearance(&original, &vector.paths, &selected_visible).expect("exact split");
        let (fast_remainder, fast_selected) = partition_unclipped_appearance_by_source_subset(
            &original,
            &vector.paths,
            std::slice::from_ref(&left),
        )
        .expect("fast split");

        let selected_vector = VectorAsset {
            asset_id: 1,
            paths: vec![left],
            fill: vector.fill,
            stroke: None,
        };
        let remainder_vector = VectorAsset {
            asset_id: 2,
            paths: vec![right],
            fill: vector.fill,
            stroke: None,
        };
        let mismatch = |left: &MultiPolygon<f64>, right: &MultiPolygon<f64>| {
            left.difference(right).unsigned_area() + right.difference(left).unsigned_area()
        };
        let exact_selected_surface =
            visible_material_surface_for_vector(&selected_vector, Some(&exact_selected));
        let fast_selected_surface =
            visible_material_surface_for_vector(&selected_vector, Some(&fast_selected));
        let exact_remainder_surface =
            visible_material_surface_for_vector(&remainder_vector, Some(&exact_remainder));
        let fast_remainder_surface =
            visible_material_surface_for_vector(&remainder_vector, Some(&fast_remainder));

        assert!(
            mismatch(&fast_selected_surface, &exact_selected_surface) < 0.05,
            "fast selected fragment changed resolved material",
        );
        assert!(
            mismatch(&fast_remainder_surface, &exact_remainder_surface) < 0.05,
            "fast remainder changed resolved material",
        );
        assert!(
            fast_remainder.material_source.is_empty(),
            "first split must not freeze the whole dense source into the stationary remainder",
        );
        assert_eq!(
            fast_selected.material_source, vector.paths,
            "moving fragment needs the original source so its post-material slice cannot regrow halo",
        );
    }

    #[test]
    fn mask_eraser_never_mutates_source_geometry() {
        let mut app = app_with_appearance();
        let before = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let eraser = rect_region(15.0, 4.0, 17.0, 6.0);
        assert!(erase_visible_region(&mut app, eraser));
        let after = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        assert_eq!(
            before, after,
            "appearance erasing must not cut source paths"
        );
    }

    #[test]
    fn classic_geometry_eraser_refuses_to_cut_appearance_source_paths() {
        let mut app = app_with_appearance();
        let before = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        let eraser = rect_region(2.0, 2.0, 8.0, 8.0);
        assert!(
            !crate::brush::erase_brush_region(&mut app, eraser),
            "appearance assets must be owned exclusively by the mask eraser"
        );
        let after = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector.paths.clone(),
            _ => unreachable!(),
        };
        assert_eq!(before, after);
    }

    #[test]
    fn mask_eraser_records_exact_footprint_not_halo_expansion() {
        let mut app = app_with_appearance();
        let eraser = rect_region(15.0, 4.0, 17.0, 6.0);
        let eraser_area = eraser.unsigned_area();
        assert!(erase_visible_region(&mut app, eraser));
        let mask = mask_paths_to_coverage(&app.state.project.asset_appearances[&1].erase_mask);
        let bounds = mask.bounding_rect().expect("mask bounds");
        assert!((bounds.min().x - 15.0).abs() < 0.05);
        assert!((bounds.max().x - 17.0).abs() < 0.05);
        assert!((bounds.min().y - 4.0).abs() < 0.05);
        assert!((bounds.max().y - 6.0).abs() < 0.05);
        assert!((mask.unsigned_area() - eraser_area).abs() < 0.1);
    }
    #[test]
    fn fast_material_point_hit_matches_exact_halo_surface_and_erase_hole() {
        let mut app = app_with_appearance();
        app.state
            .project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .erase_mask = vec![square_path(4.0, 4.0, 6.0, 6.0)];
        let vector = match &app.state.project.assets[0] {
            Asset::Vector(vector) => vector,
            _ => unreachable!(),
        };
        let appearance = &app.state.project.asset_appearances[&1];
        let exact = visible_material_surface_for_vector(vector, Some(appearance));

        for point in [
            Vec2::new(-5.0, 5.0),  // visible halo
            Vec2::new(5.0, 5.0),   // erased hole
            Vec2::new(-11.0, 5.0), // outside finite support
            Vec2::new(5.0, 19.0),  // halo near the lower edge
        ] {
            let exact_hit = exact.contains(&Point::new(f64::from(point.x), f64::from(point.y)));
            let fast_hit = visible_material_contains_point(vector, Some(appearance), point, 0.0);
            assert_eq!(
                fast_hit, exact_hit,
                "distance-based hot-path hit must match exact buffered support at {point:?}"
            );
        }
    }

    #[test]
    fn fast_visual_bounds_enclose_exact_glow_before_and_after_field_transform() {
        let mut app = app_with_appearance();
        let assert_fast_encloses_exact = |project: &ProjectV2| {
            let exact = asset_visible_material_bounds(project, 1).expect("exact glow bounds");
            let fast = asset_visible_material_bounds_fast(project, 1).expect("fast glow bounds");
            assert!(
                fast.0 <= exact.0 + 0.01
                    && fast.1 <= exact.1 + 0.01
                    && fast.2 >= exact.2 - 0.01
                    && fast.3 >= exact.3 - 0.01,
                "fast selection bounds must conservatively enclose visible glow: fast={fast:?}, exact={exact:?}"
            );
            assert!(
                [fast.0, fast.1, fast.2, fast.3]
                    .into_iter()
                    .all(f32::is_finite),
                "selection bounds must stay finite"
            );
        };

        assert_fast_encloses_exact(&app.state.project);
        app.state
            .project
            .asset_appearances
            .get_mut(&1)
            .unwrap()
            .field_transform = Affine {
            a11: 1.0,
            a12: 0.6,
            a21: 0.2,
            a22: 1.0,
            tx: 30.0,
            ty: -5.0,
        };
        assert_fast_encloses_exact(&app.state.project);
    }

    #[test]
    fn transform_appearance_moves_frozen_and_unfrozen_gradients_exactly_once() {
        let base_grad = GradientFill {
            kind: GradientKind::Radial,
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
                        b: 0,
                        a: 0,
                    },
                },
            ],
            transform: Affine {
                a11: 30.0,
                a12: 0.0,
                a21: 0.0,
                a22: 30.0,
                tx: 250.0,
                ty: 180.0,
            },
        };
        let shift = Affine {
            tx: -200.0,
            ty: -150.0,
            ..Affine::IDENTITY
        };

        // Frozen appearance: only field_transform changes; effective = field * gradient shifts once.
        let frozen = VectorAppearance {
            material: VectorMaterial::Solid,
            erase_mask: Vec::new(),
            material_source: vec![square_path(220.0, 150.0, 280.0, 210.0)],
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: Some(base_grad.clone()),
        };
        let moved_frozen = transform_appearance(&frozen, shift);
        assert_eq!(moved_frozen.field_transform, shift);
        let eff_frozen =
            crate::paint::effective_fill_gradient(&moved_frozen).expect("effective gradient");
        assert!((eff_frozen.transform.tx - 50.0).abs() < 1e-3);
        assert!((eff_frozen.transform.ty - 30.0).abs() < 1e-3);

        // Unfrozen appearance: field_transform stays IDENTITY (required by v2::validate),
        // and fill_gradient.transform shifts once.
        let unfrozen = VectorAppearance {
            material: VectorMaterial::Solid,
            erase_mask: Vec::new(),
            material_source: Vec::new(),
            clip_mask: Vec::new(),
            field_transform: Affine::IDENTITY,
            fill_gradient: Some(base_grad),
        };
        let moved_unfrozen = transform_appearance(&unfrozen, shift);
        assert_eq!(moved_unfrozen.field_transform, Affine::IDENTITY);
        let eff_unfrozen =
            crate::paint::effective_fill_gradient(&moved_unfrozen).expect("effective gradient");
        assert!((eff_unfrozen.transform.tx - 50.0).abs() < 1e-3);
        assert!((eff_unfrozen.transform.ty - 30.0).abs() < 1e-3);
    }
}
