//! Lines that cross are cut where they cross, the way Animate's merge
//! drawing does, so each piece between crossings can be picked, moved,
//! recoloured or deleted on its own. Double-clicking a piece picks every
//! line joined to it.
//!
//! Only plain lines are cut: open strokes, and closed outlines without a
//! fill. A filled shape's outline keeps being picked side by side.

use q0s_format::transform::Affine;
use q0s_format::v2::{Anchor, Asset, Path as VPath, ProjectV2, Target, Vec2};

use crate::state::{PathRef, Selection, StrokeSegmentRef};

/// Steps each curve is followed in to find where it crosses another.
const STEPS: usize = 24;
/// Pieces shorter than this, in path parameter, are not cut off.
const MIN_PIECE: f32 = 1.0e-3;
/// How near, in stage pixels, a line's end has to come to another line to
/// meet it.
const MEET: f32 = 0.35;
/// How near, in stage pixels, two lines have to come to count as joined.
const JOINED: f32 = 0.75;

type Cubic = [Vec2; 4];

fn handle_or(point: Vec2, handle: Option<Vec2>) -> Vec2 {
    handle.unwrap_or(point)
}

fn segment_count(path: &VPath) -> usize {
    match path.anchors.len() {
        0 | 1 => 0,
        count if path.closed => count,
        count => count - 1,
    }
}

fn cubic(path: &VPath, segment: usize) -> Cubic {
    let a = &path.anchors[segment];
    let b = &path.anchors[(segment + 1) % path.anchors.len()];
    [
        a.point,
        handle_or(a.point, a.out_handle),
        handle_or(b.point, b.in_handle),
        b.point,
    ]
}

fn lerp(a: Vec2, b: Vec2, t: f32) -> Vec2 {
    Vec2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

fn at(c: &Cubic, t: f32) -> Vec2 {
    let u = 1.0 - t;
    let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
    Vec2::new(
        w[0] * c[0].x + w[1] * c[1].x + w[2] * c[2].x + w[3] * c[3].x,
        w[0] * c[0].y + w[1] * c[1].y + w[2] * c[2].y + w[3] * c[3].y,
    )
}

/// `c` cut in two at `t`.
fn split_cubic(c: &Cubic, t: f32) -> (Cubic, Cubic) {
    let ab = lerp(c[0], c[1], t);
    let bc = lerp(c[1], c[2], t);
    let cd = lerp(c[2], c[3], t);
    let abc = lerp(ab, bc, t);
    let bcd = lerp(bc, cd, t);
    let middle = lerp(abc, bcd, t);
    ([c[0], ab, abc, middle], [middle, bcd, cd, c[3]])
}

fn overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32), pad: f32) -> bool {
    a.0 - pad <= b.2 && b.0 - pad <= a.2 && a.1 - pad <= b.3 && b.1 - pad <= a.3
}

fn distance(a: Vec2, b: Vec2) -> f32 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// The path followed in small straight steps: (parameter, point) pairs,
/// the parameter being segment index plus how far along it.
fn samples(path: &VPath, affine: Affine) -> Vec<Vec<(f32, Vec2)>> {
    (0..segment_count(path))
        .map(|segment| {
            let c = cubic(path, segment);
            (0..=STEPS)
                .map(|step| {
                    let t = step as f32 / STEPS as f32;
                    (segment as f32 + t, affine.apply(at(&c, t)))
                })
                .collect()
        })
        .collect()
}

/// Where segments `p0..p1` and `q0..q1` cross, as how far along each.
fn segments_cross(p0: Vec2, p1: Vec2, q0: Vec2, q1: Vec2) -> Option<(f32, f32)> {
    let r = Vec2::new(p1.x - p0.x, p1.y - p0.y);
    let s = Vec2::new(q1.x - q0.x, q1.y - q0.y);
    let denominator = r.x * s.y - r.y * s.x;
    // Lines this near parallel are taken as parallel: run along each other
    // and the noise in their sampling crosses them over and over.
    if denominator.abs() < 1.0e-9 || denominator.abs() <= r.x.hypot(r.y) * s.x.hypot(s.y) * 1.0e-5 {
        return None;
    }
    let qp = Vec2::new(q0.x - p0.x, q0.y - p0.y);
    let u = (qp.x * s.y - qp.y * s.x) / denominator;
    let v = (qp.x * r.y - qp.y * r.x) / denominator;
    ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some((u, v))
}

/// The nearest place on a sampled path to `point`: its parameter and how
/// far away it is.
fn nearest_on(samples: &[Vec<(f32, Vec2)>], point: Vec2) -> Option<(f32, f32)> {
    let mut best: Option<(f32, f32)> = None;
    for run in samples {
        for pair in run.windows(2) {
            let (t0, a) = pair[0];
            let (t1, b) = pair[1];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let length_sq = dx * dx + dy * dy;
            let k = if length_sq <= 1.0e-12 {
                0.0
            } else {
                (((point.x - a.x) * dx + (point.y - a.y) * dy) / length_sq).clamp(0.0, 1.0)
            };
            let on = Vec2::new(a.x + dx * k, a.y + dy * k);
            let away = distance(on, point);
            if best.is_none_or(|(_, nearest)| away < nearest) {
                best = Some((t0 + (t1 - t0) * k, away));
            }
        }
    }
    best
}

fn ends(path: &VPath) -> Vec<(f32, Vec2)> {
    if path.closed || path.anchors.len() < 2 {
        return Vec::new();
    }
    vec![
        (0.0, path.anchors[0].point),
        (
            segment_count(path) as f32,
            path.anchors[path.anchors.len() - 1].point,
        ),
    ]
}

/// How near, in stage pixels, two cuts on one line are taken as one, and a
/// cut to an open line's end as no cut at all.
const SAME_CUT: f32 = 0.05;
/// Pieces shorter than this, in stage pixels, are dropped.
const MIN_LENGTH: f32 = 0.01;
/// The most pieces one new line may leave behind. Past it nothing is cut:
/// a pile of lines through one point must never freeze drawing.
const MAX_PIECES: usize = 2048;

/// `c` placed by `affine`, at `t`.
fn placed_at(c: &Cubic, affine: Affine, t: f32) -> Vec2 {
    affine.apply(at(c, t))
}

/// Whether `c` is a straight segment: one without handles.
fn is_straight(c: &Cubic) -> bool {
    same(c[1], c[0]) && same(c[2], c[3])
}

/// A straight segment is a cubic whose handles sit on its ends, so it
/// covers `3t^2 - 2t^3` of its length at `t`. The `t` covering `share`.
fn straight_param(share: f32) -> f32 {
    let share = share.clamp(0.0, 1.0);
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..40 {
        let middle = (low + high) * 0.5;
        if middle * middle * (3.0 - 2.0 * middle) < share {
            low = middle;
        } else {
            high = middle;
        }
    }
    (low + high) * 0.5
}

/// Where two straight segments, in stage space, cross: how far along each
/// and the point. Parallel ones never cross; their ends may still meet.
fn straight_crossing(p0: Vec2, p1: Vec2, q0: Vec2, q1: Vec2) -> Option<(f32, f32, Vec2)> {
    let (p0, p1, q0, q1) = (
        (f64::from(p0.x), f64::from(p0.y)),
        (f64::from(p1.x), f64::from(p1.y)),
        (f64::from(q0.x), f64::from(q0.y)),
        (f64::from(q1.x), f64::from(q1.y)),
    );
    let r = (p1.0 - p0.0, p1.1 - p0.1);
    let s = (q1.0 - q0.0, q1.1 - q0.1);
    let denominator = r.0 * s.1 - r.1 * s.0;
    let lengths = (r.0.hypot(r.1)) * (s.0.hypot(s.1));
    if lengths <= 1.0e-12 || denominator.abs() <= lengths * 1.0e-6 {
        return None;
    }
    let qp = (q0.0 - p0.0, q0.1 - p0.1);
    let u = (qp.0 * s.1 - qp.1 * s.0) / denominator;
    let v = (qp.0 * r.1 - qp.1 * r.0) / denominator;
    const SLACK: f64 = 1.0e-9;
    if !(-SLACK..=1.0 + SLACK).contains(&u) || !(-SLACK..=1.0 + SLACK).contains(&v) {
        return None;
    }
    let point = Vec2::new((p0.0 + r.0 * u) as f32, (p0.1 + r.1 * u) as f32);
    Some((u.clamp(0.0, 1.0) as f32, v.clamp(0.0, 1.0) as f32, point))
}

/// Narrow down where the spans `ta` of `a` and `tb` of `b` (parameter
/// ranges of one segment each, known to cross near `guess`) cross, by
/// following both ever more finely. Returns the parameters on each.
fn refine_crossing(
    a: &Cubic,
    a_affine: Affine,
    mut ta: (f32, f32),
    b: &Cubic,
    b_affine: Affine,
    mut tb: (f32, f32),
    guess: (f32, f32),
) -> (f32, f32) {
    const SPLIT: usize = 6;
    let along = |c: &Cubic, affine: Affine, span: (f32, f32)| -> Vec<(f32, Vec2)> {
        (0..=SPLIT)
            .map(|step| {
                let t = span.0 + (span.1 - span.0) * step as f32 / SPLIT as f32;
                (t, placed_at(c, affine, t))
            })
            .collect()
    };
    let mut best = guess;
    for _ in 0..5 {
        let run_a = along(a, a_affine, ta);
        let run_b = along(b, b_affine, tb);
        let mut found = None;
        'search: for pa in run_a.windows(2) {
            for pb in run_b.windows(2) {
                if let Some((u, v)) = segments_cross(pa[0].1, pa[1].1, pb[0].1, pb[1].1) {
                    found = Some((
                        (pa[0].0, pa[1].0),
                        (pb[0].0, pb[1].0),
                        pa[0].0 + (pa[1].0 - pa[0].0) * u,
                        pb[0].0 + (pb[1].0 - pb[0].0) * v,
                    ));
                    break 'search;
                }
            }
        }
        let Some((next_a, next_b, guess_a, guess_b)) = found else {
            break;
        };
        best = (guess_a, guess_b);
        ta = next_a;
        tb = next_b;
    }
    best
}

/// The parameter on segment `c` nearest to `point`, searching one sampling
/// step either side of `guess`.
fn refine_nearest(c: &Cubic, affine: Affine, point: Vec2, guess: f32) -> f32 {
    if is_straight(c) {
        let (a, b) = (affine.apply(c[0]), affine.apply(c[3]));
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let length_sq = dx * dx + dy * dy;
        if length_sq <= 1.0e-12 {
            return 0.0;
        }
        let share = ((point.x - a.x) * dx + (point.y - a.y) * dy) / length_sq;
        return straight_param(share);
    }
    let step = 1.0 / STEPS as f32;
    let (mut low, mut high) = ((guess - step).max(0.0), (guess + step).min(1.0));
    for _ in 0..32 {
        let left = low + (high - low) / 3.0;
        let right = high - (high - low) / 3.0;
        if distance(placed_at(c, affine, left), point)
            <= distance(placed_at(c, affine, right), point)
        {
            high = right;
        } else {
            low = left;
        }
    }
    (low + high) * 0.5
}

fn cubic_tangent(c: &Cubic, affine: Affine, t: f32) -> Vec2 {
    let u = 1.0 - t;
    let local = Vec2::new(
        3.0 * u * u * (c[1].x - c[0].x)
            + 6.0 * u * t * (c[2].x - c[1].x)
            + 3.0 * t * t * (c[3].x - c[2].x),
        3.0 * u * u * (c[1].y - c[0].y)
            + 6.0 * u * t * (c[2].y - c[1].y)
            + 3.0 * t * t * (c[3].y - c[2].y),
    );
    Vec2::new(
        affine.a11 * local.x + affine.a12 * local.y,
        affine.a21 * local.x + affine.a22 * local.y,
    )
}

/// Returns true when two curved segments run nearly parallel and stay within
/// `MEET * 2.0` of each other on both sides of `(ta, tb)` (coincident or
/// flattened copies of the same curve), rather than crossing transversely.
fn is_coincident_grazing(
    a: &Cubic,
    a_affine: Affine,
    ta: f32,
    b: &Cubic,
    b_affine: Affine,
    tb: f32,
) -> bool {
    let da = cubic_tangent(a, a_affine, ta);
    let db = cubic_tangent(b, b_affine, tb);
    let len_a = da.x.hypot(da.y);
    let len_b = db.x.hypot(db.y);
    if len_a <= 1.0e-6 || len_b <= 1.0e-6 {
        return false;
    }
    let sin_angle = (da.x * db.y - da.y * db.x).abs() / (len_a * len_b);
    if sin_angle >= 0.08 {
        return false;
    }
    // Two curved segments meeting tangentially at a shared anchor/endpoint are
    // continuing smoothly along the same contour (e.g. an oval's adjacent
    // quadrants meeting its own fill), not crossing transversely.
    if ta <= 0.02 || ta >= 0.98 || tb <= 0.02 || tb >= 0.98 {
        return true;
    }
    let near_curve = |target: Vec2, curve: &Cubic, affine: Affine, center: f32| {
        let t = refine_nearest(curve, affine, target, center);
        distance(placed_at(curve, affine, t), target) <= MEET * 2.0
    };
    let a_lo = placed_at(a, a_affine, (ta - 0.04).max(0.0));
    let a_hi = placed_at(a, a_affine, (ta + 0.04).min(1.0));
    if near_curve(a_lo, b, b_affine, tb) && near_curve(a_hi, b, b_affine, tb) {
        return true;
    }
    let b_lo = placed_at(b, b_affine, (tb - 0.04).max(0.0));
    let b_hi = placed_at(b, b_affine, (tb + 0.04).min(1.0));
    near_curve(b_lo, a, a_affine, ta) && near_curve(b_hi, a, a_affine, ta)
}

fn is_sharp_boundary_corner(boundary: &VPath, index: usize) -> bool {
    let count = boundary.anchors.len();
    if !boundary.closed || count < 3 {
        return false;
    }
    let prev_seg = (index + count - 1) % count;
    let prev_cubic = cubic(boundary, prev_seg);
    let next_cubic = cubic(boundary, index);
    let mut incoming = cubic_tangent(&prev_cubic, Affine::IDENTITY, 1.0);
    if incoming.x.hypot(incoming.y) <= 1.0e-5 {
        let p = boundary.anchors[prev_seg].point;
        let c = boundary.anchors[index].point;
        incoming = Vec2::new(c.x - p.x, c.y - p.y);
    }
    let mut outgoing = cubic_tangent(&next_cubic, Affine::IDENTITY, 0.0);
    if outgoing.x.hypot(outgoing.y) <= 1.0e-5 {
        let c = boundary.anchors[index].point;
        let n = boundary.anchors[(index + 1) % count].point;
        outgoing = Vec2::new(n.x - c.x, n.y - c.y);
    }
    let len_in = incoming.x.hypot(incoming.y);
    let len_out = outgoing.x.hypot(outgoing.y);
    if len_in <= 1.0e-5 || len_out <= 1.0e-5 {
        return false;
    }
    let dot = (incoming.x * outgoing.x + incoming.y * outgoing.y) / (len_in * len_out);
    // Smooth Bezier anchors (e.g. an oval's 4 handles) have dot ~ 1.0, and
    // flattened circle polygons have dot ~ 0.99. Only sharp corners turn > ~32 deg.
    dot < 0.85
}

/// Parameters along a line, each with the stage point it is cut at.
type Cuts = Vec<(f32, Vec2)>;

/// Where `a` and `b` (placed by their affines) cross or one ends on the
/// other: the parameters on `a` and on `b`, each with the stage point both
/// lines share there, so the pieces of the two meet exactly.
fn crossings(a: &VPath, a_affine: Affine, b: &VPath, b_affine: Affine) -> (Cuts, Cuts) {
    let mut on_a = Vec::new();
    let mut on_b = Vec::new();
    let a_samples = samples(a, a_affine);
    let b_samples = samples(b, b_affine);
    let box_of = |run: &Vec<(f32, Vec2)>| {
        run.iter()
            .fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |b, (_, point)| {
                (
                    b.0.min(point.x),
                    b.1.min(point.y),
                    b.2.max(point.x),
                    b.3.max(point.y),
                )
            })
    };
    let b_boxes: Vec<_> = b_samples.iter().map(box_of).collect();
    for (segment_a, run_a) in a_samples.iter().enumerate() {
        let box_a = box_of(run_a);
        let cubic_a = cubic(a, segment_a);
        let base_a = segment_a as f32;
        for (segment_b, (run_b, box_b)) in b_samples.iter().zip(&b_boxes).enumerate() {
            if !overlap(box_a, *box_b, MEET) {
                continue;
            }
            let cubic_b = cubic(b, segment_b);
            let base_b = segment_b as f32;
            if is_straight(&cubic_a) && is_straight(&cubic_b) {
                if let Some((u, v, point)) = straight_crossing(
                    a_affine.apply(cubic_a[0]),
                    a_affine.apply(cubic_a[3]),
                    b_affine.apply(cubic_b[0]),
                    b_affine.apply(cubic_b[3]),
                ) {
                    on_a.push((base_a + straight_param(u), point));
                    on_b.push((base_b + straight_param(v), point));
                }
                continue;
            }
            for pa in run_a.windows(2) {
                for pb in run_b.windows(2) {
                    let Some((u, v)) = segments_cross(pa[0].1, pa[1].1, pb[0].1, pb[1].1) else {
                        continue;
                    };
                    let (ta, tb) = refine_crossing(
                        &cubic_a,
                        a_affine,
                        (pa[0].0 - base_a, pa[1].0 - base_a),
                        &cubic_b,
                        b_affine,
                        (pb[0].0 - base_b, pb[1].0 - base_b),
                        (
                            pa[0].0 + (pa[1].0 - pa[0].0) * u - base_a,
                            pb[0].0 + (pb[1].0 - pb[0].0) * v - base_b,
                        ),
                    );
                    let point_a = placed_at(&cubic_a, a_affine, ta);
                    let point_b = placed_at(&cubic_b, b_affine, tb);
                    if distance(point_a, point_b) > MEET
                        || is_coincident_grazing(&cubic_a, a_affine, ta, &cubic_b, b_affine, tb)
                    {
                        continue;
                    }
                    let shared = lerp(point_a, point_b, 0.5);
                    on_a.push((base_a + ta, shared));
                    on_b.push((base_b + tb, shared));
                }
            }
        }
    }
    // A line that ends on another cuts that one there, right at its end.
    let ends_on = |line: &VPath,
                   line_affine: Affine,
                   other: &VPath,
                   other_affine: Affine,
                   other_samples: &[Vec<(f32, Vec2)>],
                   into: &mut Cuts| {
        for (_, end) in ends(line) {
            let end = line_affine.apply(end);
            let Some((t, away)) = nearest_on(other_samples, end) else {
                continue;
            };
            if away > MEET {
                continue;
            }
            let segment = (t.floor().max(0.0) as usize).min(segment_count(other).saturating_sub(1));
            let local = refine_nearest(
                &cubic(other, segment),
                other_affine,
                end,
                t - segment as f32,
            );
            into.push((segment as f32 + local, end));
        }
    };
    ends_on(a, a_affine, b, b_affine, &b_samples, &mut on_b);
    ends_on(b, b_affine, a, a_affine, &a_samples, &mut on_a);
    (on_a, on_b)
}

/// The point `param` along `path`.
#[cfg(test)]
fn path_point(path: &VPath, param: f32) -> Vec2 {
    let count = segment_count(path);
    let segment = (param.floor().max(0.0) as usize).min(count.saturating_sub(1));
    at(
        &cubic(path, segment),
        (param - segment as f32).clamp(0.0, 1.0),
    )
}

/// `params` sorted, without ones at the ends of `path` or next to each
/// other.
#[cfg(test)]
fn cut_points(path: &VPath, params: Vec<f32>) -> Vec<f32> {
    let cuts = params
        .into_iter()
        .filter(|t| t.is_finite())
        .map(|t| (t, path_point(path, t)))
        .collect();
    clean_cuts(path, Affine::IDENTITY, cuts)
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

/// Cuts on `path` (placed by `affine`) sorted along it, without ones at the
/// ends of an open line or on top of each other. Each keeps its stage
/// point.
fn clean_cuts(path: &VPath, affine: Affine, mut cuts: Cuts) -> Cuts {
    let total = segment_count(path) as f32;
    if total <= 0.0 {
        return Vec::new();
    }
    cuts.retain(|(t, point)| t.is_finite() && point.x.is_finite() && point.y.is_finite());
    for (t, _) in &mut cuts {
        *t = if path.closed {
            let wrapped = t.rem_euclid(total);
            if wrapped >= total - 1.0e-6 {
                0.0
            } else {
                wrapped
            }
        } else {
            t.clamp(0.0, total)
        };
    }
    cuts.sort_by(|left, right| left.0.total_cmp(&right.0));
    let start = affine.apply(path.anchors[0].point);
    let finish = affine.apply(path.anchors[path.anchors.len() - 1].point);
    let mut kept: Cuts = Vec::new();
    for (t, point) in cuts {
        if !path.closed
            && (t <= MIN_PIECE
                || t >= total - MIN_PIECE
                || distance(point, start) <= SAME_CUT
                || distance(point, finish) <= SAME_CUT)
        {
            continue;
        }
        if kept.last().is_some_and(|(last_t, last)| {
            t - last_t <= 1.0e-5 || distance(point, *last) <= SAME_CUT
        }) {
            continue;
        }
        kept.push((t, point));
    }
    if path.closed && kept.len() > 1 && distance(kept[0].1, kept[kept.len() - 1].1) <= SAME_CUT {
        kept.pop();
    }
    kept
}

fn same(a: Vec2, b: Vec2) -> bool {
    distance(a, b) <= 1.0e-4
}

/// A cubic that does not go anywhere.
fn degenerate(c: &Cubic) -> bool {
    same(c[0], c[1]) && same(c[1], c[2]) && same(c[2], c[3])
}

/// Anchors running along `cubics`, straight pieces kept without handles.
fn anchors_of(cubics: &[Cubic]) -> Vec<Anchor> {
    let mut anchors: Vec<Anchor> = Vec::with_capacity(cubics.len() + 1);
    for (index, c) in cubics.iter().enumerate() {
        let out = (!same(c[1], c[0])).then_some(c[1]);
        let into = (!same(c[2], c[3])).then_some(c[2]);
        if index == 0 {
            anchors.push(Anchor {
                point: c[0],
                in_handle: None,
                out_handle: out,
            });
        } else if let Some(last) = anchors.last_mut() {
            last.out_handle = out;
        }
        anchors.push(Anchor {
            point: c[3],
            in_handle: into,
            out_handle: None,
        });
    }
    anchors
}

/// The cubics of `path` cut at `cuts` (sorted, inside the path), piece by
/// piece. A closed path's run before its first cut carries on after its
/// last, so its piece `k` runs from cut `k` to the next cut round.
fn split_cubics(path: &VPath, cuts: &[f32]) -> Vec<Vec<Cubic>> {
    let with_points: Vec<(f32, Option<Vec2>)> = cuts.iter().map(|&t| (t, None)).collect();
    split_cubics_inner(path, &with_points)
}

fn split_cubics_with_points(path: &VPath, cuts: &[(f32, Vec2)]) -> Vec<Vec<Cubic>> {
    let with_points: Vec<(f32, Option<Vec2>)> = cuts.iter().map(|&(t, p)| (t, Some(p))).collect();
    split_cubics_inner(path, &with_points)
}

fn split_cubics_inner(path: &VPath, cuts: &[(f32, Option<Vec2>)]) -> Vec<Vec<Cubic>> {
    let count = segment_count(path);
    let mut pieces: Vec<Vec<Cubic>> = vec![Vec::new()];
    for segment in 0..count {
        let whole = cubic(path, segment);
        // A straight segment is cut into straight pieces without handles.
        let straight = same(whole[1], whole[0]) && same(whole[2], whole[3]);
        let mut rest = whole;
        let mut done = 0.0;
        for (t, exact_point) in cuts
            .iter()
            .filter(|(t, _)| (t.floor().max(0.0) as usize).min(count - 1) == segment)
            .map(|(t, p)| ((t - segment as f32).clamp(0.0, 1.0), *p))
        {
            let (left, right) = if straight {
                let cut = exact_point.unwrap_or_else(|| at(&whole, t));
                ([rest[0], rest[0], cut, cut], [cut, cut, whole[3], whole[3]])
            } else {
                split_cubic(
                    &rest,
                    ((t - done) / (1.0 - done).max(1.0e-6)).clamp(0.0, 1.0),
                )
            };
            if let Some(piece) = pieces.last_mut() {
                piece.push(left);
            }
            pieces.push(Vec::new());
            rest = right;
            done = t;
        }
        if let Some(piece) = pieces.last_mut() {
            piece.push(rest);
        }
    }
    if path.closed && pieces.len() > 1 {
        let head = pieces.remove(0);
        if let Some(last) = pieces.last_mut() {
            last.extend(head);
        }
    }
    pieces
}

/// Pieces as open paths, without steps that go nowhere or pieces too short
/// to see.
fn finish_pieces(pieces: Vec<Vec<Cubic>>, affine: Affine) -> Vec<VPath> {
    pieces
        .into_iter()
        .filter_map(|mut cubics| {
            cubics.retain(|c| !degenerate(c));
            let length: f32 = cubics
                .iter()
                .map(|c| distance(affine.apply(c[0]), affine.apply(c[3])))
                .sum();
            (!cubics.is_empty() && length >= MIN_LENGTH).then(|| VPath {
                anchors: anchors_of(&cubics),
                closed: false,
            })
        })
        .collect()
}

/// `path` cut at the parameters `cuts` (sorted, inside the path) into open
/// pieces. A closed path cut once opens into one line from the cut round
/// to it again.
#[cfg(test)]
fn split_path(path: &VPath, cuts: &[f32]) -> Vec<VPath> {
    if cuts.is_empty() || segment_count(path) == 0 {
        return vec![path.clone()];
    }
    finish_pieces(split_cubics(path, cuts), Affine::IDENTITY)
}

/// Subtract a brush footprint from a stroke's centerline without refitting its
/// surviving curves. Explicit boundary crossings also catch gaps much smaller
/// than the distance between samples on a long line.
pub(crate) fn trim_path_in_region(
    path: &VPath,
    affine: Affine,
    region: &geo::MultiPolygon<f64>,
    boundaries: &[VPath],
) -> Option<Vec<VPath>> {
    use geo::{BoundingRect, Contains};

    let count = segment_count(path);
    if count == 0 {
        return None;
    }
    let bounds = region.bounding_rect()?;
    let path_box = control_box(path, affine);
    let region_box = (
        bounds.min().x as f32,
        bounds.min().y as f32,
        bounds.max().x as f32,
        bounds.max().y as f32,
    );
    if !overlap(path_box, region_box, 0.0) {
        return None;
    }
    let mut cuts: Vec<f32> = boundaries
        .iter()
        .filter(|boundary| overlap(path_box, control_box(boundary, Affine::IDENTITY), 0.0))
        .flat_map(|boundary| crossings(path, affine, boundary, Affine::IDENTITY).0)
        .map(|(t, _)| t)
        .map(|t| {
            if path.closed && t == count as f32 {
                0.0
            } else {
                t
            }
        })
        .filter(|t| (path.closed || 0.0 < *t) && *t < count as f32)
        .collect();
    cuts.sort_by(f32::total_cmp);
    cuts.dedup_by(|a, b| (*a - *b).abs() <= f32::EPSILON);
    let mut removed = false;
    let mut pieces = split_cubics(path, &cuts);
    pieces.retain(|piece| {
        let Some(cubic) = piece.iter().find(|cubic| !degenerate(cubic)) else {
            return false;
        };
        let point = placed_at(cubic, affine, 0.5);
        let inside = region.contains(&geo::Point::new(f64::from(point.x), f64::from(point.y)));
        removed |= inside;
        !inside
    });
    removed.then(|| finish_pieces(pieces, affine))
}

fn region_boundary_paths(region: &geo::MultiPolygon<f64>) -> Vec<VPath> {
    let mut paths = Vec::new();
    for polygon in &region.0 {
        for ring in std::iter::once(polygon.exterior()).chain(polygon.interiors()) {
            let mut coords = ring.0.as_slice();
            if coords.len() >= 2 && coords.first() == coords.last() {
                coords = &coords[..coords.len() - 1];
            }
            if coords.len() < 3 {
                continue;
            }
            let anchors = coords
                .iter()
                .map(|coord| Anchor {
                    point: Vec2::new(coord.x as f32, coord.y as f32),
                    in_handle: None,
                    out_handle: None,
                })
                .collect();
            paths.push(VPath {
                anchors,
                closed: true,
            });
        }
    }
    paths
}

/// Split a stroked path by `region` into `(selected, remainder)` pieces while
/// preserving exact cubic Bezier curves on both sides instead of flattening to
/// linear segments.
pub(crate) fn split_path_by_region(
    path: &VPath,
    region: &geo::MultiPolygon<f64>,
) -> (Vec<VPath>, Vec<VPath>) {
    use geo::{BoundingRect, Intersects};

    let count = segment_count(path);
    if count == 0 {
        return (Vec::new(), vec![path.clone()]);
    }
    let Some(bounds) = region.bounding_rect() else {
        return (Vec::new(), vec![path.clone()]);
    };
    let path_box = control_box(path, Affine::IDENTITY);
    let region_box = (
        bounds.min().x as f32,
        bounds.min().y as f32,
        bounds.max().x as f32,
        bounds.max().y as f32,
    );
    if !overlap(path_box, region_box, MEET) {
        return (Vec::new(), vec![path.clone()]);
    }

    let boundaries = region_boundary_paths(region);
    let raw_cuts: Cuts = boundaries
        .iter()
        .filter(|boundary| overlap(path_box, control_box(boundary, Affine::IDENTITY), MEET))
        .flat_map(|boundary| crossings(path, Affine::IDENTITY, boundary, Affine::IDENTITY).0)
        .collect();
    let cuts = clean_cuts(path, Affine::IDENTITY, raw_cuts);

    if cuts.is_empty() {
        let inside = (0..count).any(|segment| {
            let c = cubic(path, segment);
            let mid = at(&c, 0.5);
            region.intersects(&geo::Point::new(f64::from(mid.x), f64::from(mid.y)))
        });
        return if inside {
            (vec![path.clone()], Vec::new())
        } else {
            (Vec::new(), vec![path.clone()])
        };
    }

    let raw_pieces = split_cubics_with_points(path, &cuts);
    let mut classified: Vec<(bool, Vec<Cubic>)> = Vec::with_capacity(raw_pieces.len());
    for mut cubics in raw_pieces {
        cubics.retain(|c| !degenerate(c));
        let Some(sample_cubic) = cubics.get(cubics.len() / 2) else {
            continue;
        };
        let mid = at(sample_cubic, 0.5);
        let inside = region.intersects(&geo::Point::new(f64::from(mid.x), f64::from(mid.y)));
        if let Some((last_inside, last_cubics)) = classified.last_mut() {
            if *last_inside == inside
                && last_cubics
                    .last()
                    .is_some_and(|prev| same(prev[3], cubics[0][0]))
            {
                last_cubics.extend(cubics);
                continue;
            }
        }
        classified.push((inside, cubics));
    }
    if path.closed && classified.len() > 1 && classified[0].0 == classified[classified.len() - 1].0
    {
        let (first_inside, first_cubics) = classified.remove(0);
        let merged = classified.last_mut().is_some_and(|(_, last_cubics)| {
            if last_cubics
                .last()
                .is_some_and(|prev| same(prev[3], first_cubics[0][0]))
            {
                last_cubics.extend(first_cubics.iter().copied());
                true
            } else {
                false
            }
        });
        if !merged {
            classified.insert(0, (first_inside, first_cubics));
        }
    }

    let any_inside = classified.iter().any(|(inside, _)| *inside);
    let any_outside = classified.iter().any(|(inside, _)| !*inside);
    if !any_inside {
        return (Vec::new(), vec![path.clone()]);
    }
    if !any_outside {
        return (vec![path.clone()], Vec::new());
    }
    let mut inside_runs = Vec::new();
    let mut outside_runs = Vec::new();
    for (inside, cubics) in classified {
        if inside {
            inside_runs.push(cubics);
        } else {
            outside_runs.push(cubics);
        }
    }
    (
        finish_pieces(inside_runs, Affine::IDENTITY),
        finish_pieces(outside_runs, Affine::IDENTITY),
    )
}

/// Move the start of a run of cubics to `point`, a straight start staying
/// straight.
fn snap_start(cubics: &mut [Cubic], point: Vec2) {
    if let Some(c) = cubics.first_mut() {
        if same(c[1], c[0]) {
            c[1] = point;
        }
        c[0] = point;
    }
}

fn snap_end(cubics: &mut [Cubic], point: Vec2) {
    if let Some(c) = cubics.last_mut() {
        if same(c[2], c[3]) {
            c[2] = point;
        }
        c[3] = point;
    }
}

/// `path` cut at `cuts` (sorted and cleaned, each with the point in the
/// path's own space where its pieces meet whatever cut it).
fn split_path_at(path: &VPath, cuts: &[(f32, Vec2)], affine: Affine) -> Vec<VPath> {
    if cuts.is_empty() || segment_count(path) == 0 {
        return vec![path.clone()];
    }
    let params: Vec<f32> = cuts.iter().map(|(t, _)| *t).collect();
    let mut pieces = split_cubics(path, &params);
    if path.closed {
        for (index, piece) in pieces.iter_mut().enumerate() {
            snap_start(piece, cuts[index % cuts.len()].1);
            snap_end(piece, cuts[(index + 1) % cuts.len()].1);
        }
    } else {
        for (index, (_, point)) in cuts.iter().enumerate() {
            if let Some(piece) = pieces.get_mut(index) {
                snap_end(piece, *point);
            }
            if let Some(piece) = pieces.get_mut(index + 1) {
                snap_start(piece, *point);
            }
        }
    }
    finish_pieces(pieces, affine)
}

/// A box around `path` placed by `affine`: its points and handles, which
/// hold its curves inside them.
fn control_box(path: &VPath, affine: Affine) -> (f32, f32, f32, f32) {
    path.anchors
        .iter()
        .flat_map(|anchor| [Some(anchor.point), anchor.in_handle, anchor.out_handle])
        .flatten()
        .map(|point| affine.apply(point))
        .fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |b, point| {
            (
                b.0.min(point.x),
                b.1.min(point.y),
                b.2.max(point.x),
                b.3.max(point.y),
            )
        })
}

/// How long `path` is at most, in stage pixels: its control polygon.
fn rough_length(path: &VPath, affine: Affine) -> f32 {
    (0..segment_count(path))
        .map(|segment| {
            let c = cubic(path, segment);
            let p = c.map(|point| affine.apply(point));
            distance(p[0], p[1]) + distance(p[1], p[2]) + distance(p[2], p[3])
        })
        .sum()
}

/// A line that can be cut: an open stroke, or an outline with no fill.
fn cuttable(vector: &q0s_format::v2::VectorAsset, path: &VPath) -> bool {
    vector.stroke.is_some() && (!path.closed || vector.fill.is_none()) && path.anchors.len() >= 2
}

/// Plain drawings on `layer_id` at `frame` whose lines can be cut: the
/// placement index, its asset and where it is placed.
fn drawings(
    project: &ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
) -> Vec<(usize, u16, Affine)> {
    let Some(layer) = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut needed = std::collections::HashSet::new();
    for (placement_idx, transform) in crate::render::active_placements_at(layer, frame) {
        let Some(placement) = layer.placements.get(placement_idx) else {
            continue;
        };
        if placement.frame != frame || placement.tween.is_motion() {
            continue;
        }
        let Target::Asset(asset_id) = placement.target else {
            continue;
        };
        candidates.push((placement_idx, asset_id, Affine::from_transform(transform)));
        needed.insert(asset_id);
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let stroked: std::collections::HashSet<u16> = project
        .assets
        .iter()
        .filter_map(|asset| match asset {
            Asset::Vector(vector)
                if needed.contains(&vector.asset_id) && vector.stroke.is_some() =>
            {
                Some(vector.asset_id)
            }
            _ => None,
        })
        .collect();
    candidates
        .into_iter()
        .filter(|(_, asset_id, _)| stroked.contains(asset_id))
        .collect()
}

fn vector(project: &ProjectV2, asset_id: u16) -> Option<&q0s_format::v2::VectorAsset> {
    match project.assets.iter().find(|asset| asset.id() == asset_id)? {
        Asset::Vector(vector) => Some(vector),
        _ => None,
    }
}

/// A moved fill parts existing raw strokes wherever its visible edge meets
/// them. The fill stays intact and each resulting stroke remains selectable.
pub(crate) fn part_strokes_at_edited_fills(
    project: &mut ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
    edited: &std::collections::BTreeSet<u16>,
) -> std::collections::BTreeSet<u16> {
    let mut changed = std::collections::BTreeSet::new();
    if edited.is_empty()
        || !project.layer_is_visible(q0rg_id, layer_id)
        || project.layer_is_locked(q0rg_id, layer_id)
    {
        return changed;
    }
    let Some(layer) = project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id)
        .and_then(|q| q.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return changed;
    };
    let active = crate::render::active_placements_at(layer, frame);
    let mut needed_ids = std::collections::HashSet::new();
    let mut has_edited = false;
    for &(index, _) in &active {
        let placement = &layer.placements[index];
        if placement.frame != frame || placement.tween.is_motion() {
            continue;
        }
        let Target::Asset(id) = placement.target else {
            continue;
        };
        if edited.contains(&id)
            && placement.transform == q0s_format::v2::Transform2D::IDENTITY
            && placement.fx.is_identity()
        {
            has_edited = true;
            needed_ids.insert(id);
        } else if crate::tools::is_raw_vector_placement(project, placement, id)
            && placement.fx.is_identity()
        {
            needed_ids.insert(id);
        }
    }
    if !has_edited {
        return changed;
    }
    let mut vectors_by_id: std::collections::HashMap<u16, &q0s_format::v2::VectorAsset> =
        std::collections::HashMap::with_capacity(needed_ids.len());
    for asset in &project.assets {
        if let Asset::Vector(vector) = asset {
            if needed_ids.contains(&vector.asset_id) {
                vectors_by_id.insert(vector.asset_id, vector);
            }
        }
    }
    let mut boundaries = Vec::new();
    for &(index, _) in &active {
        let placement = &layer.placements[index];
        let Target::Asset(id) = placement.target else {
            continue;
        };
        if !edited.contains(&id)
            || placement.frame != frame
            || placement.transform != q0s_format::v2::Transform2D::IDENTITY
            || placement.tween.is_motion()
            || !placement.fx.is_identity()
        {
            continue;
        }
        let Some(fill) = vectors_by_id
            .get(&id)
            .copied()
            .filter(|fill| fill.fill.is_some())
        else {
            continue;
        };
        #[cfg(feature = "appearance-mask-eraser")]
        if project
            .asset_appearances
            .get(&id)
            .is_some_and(|appearance| {
                !appearance.clip_mask.is_empty() || !appearance.erase_mask.is_empty()
            })
        {
            let visible = crate::tools::raw_selectable_fill_surface(project, id, fill);
            boundaries.extend(crate::brush::coverage_to_linear_paths(&visible));
            continue;
        }
        boundaries.extend(
            fill.paths
                .iter()
                .filter(|path| path.closed && path.anchors.len() >= 3)
                .cloned(),
        );
    }
    if boundaries.is_empty() {
        return changed;
    }

    let boundary_boxes: Vec<(f32, f32, f32, f32)> = boundaries
        .iter()
        .map(|boundary| control_box(boundary, Affine::IDENTITY))
        .collect();
    let all_boundaries_box =
        boundary_boxes
            .iter()
            .copied()
            .fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |acc, b| {
                (
                    acc.0.min(b.0),
                    acc.1.min(b.1),
                    acc.2.max(b.2),
                    acc.3.max(b.3),
                )
            });

    let mut updates = std::collections::BTreeMap::new();
    for &(index, transform) in &active {
        let placement = &layer.placements[index];
        if placement.frame != frame || placement.tween.is_motion() || !placement.fx.is_identity() {
            continue;
        }
        let Target::Asset(id) = placement.target else {
            continue;
        };
        if !crate::tools::is_raw_vector_placement(project, placement, id) {
            continue;
        }
        let Some(strokes) = vectors_by_id
            .get(&id)
            .copied()
            .filter(|v| v.stroke.is_some())
        else {
            continue;
        };
        let affine = Affine::from_transform(transform);
        for (index, path) in strokes
            .paths
            .iter()
            .enumerate()
            .filter(|(_, path)| cuttable(strokes, path))
        {
            let path_box = control_box(path, affine);
            let reach = strokes
                .stroke
                .map_or(MEET, |stroke| stroke.width * 0.5 + MEET);
            if !overlap(path_box, all_boundaries_box, reach) {
                continue;
            }
            let mut cuts = Vec::new();
            let mut samples_on_stroke = None;
            for (boundary, &boundary_box) in boundaries.iter().zip(&boundary_boxes) {
                if !overlap(path_box, boundary_box, reach) {
                    continue;
                }
                let (crossed, _) = crossings(path, affine, boundary, Affine::IDENTITY);
                if !crossed.is_empty() {
                    cuts.extend(crossed);
                    continue;
                }
                // A genuine sharp corner can touch the visible width of the
                // stroke while staying just outside its centerline. Smooth
                // curve anchors and flattened curve vertices running along the
                // stroke must not shatter an oval outline.
                let samples = samples_on_stroke.get_or_insert_with(|| samples(path, affine));
                let closest = boundary
                    .anchors
                    .iter()
                    .enumerate()
                    .filter(|(anchor_idx, _)| is_sharp_boundary_corner(boundary, *anchor_idx))
                    .filter_map(|(anchor_idx, anchor)| {
                        let point = anchor.point;
                        let point_box = (point.x, point.y, point.x, point.y);
                        if !overlap(path_box, point_box, reach) {
                            return None;
                        }
                        let (t, dist) = nearest_on(samples, point)?;
                        if dist > reach {
                            return None;
                        }
                        let count = boundary.anchors.len();
                        let prev_sample =
                            at(&cubic(boundary, (anchor_idx + count - 1) % count), 0.85);
                        let next_sample = at(&cubic(boundary, anchor_idx), 0.15);
                        let prev_near =
                            nearest_on(samples, prev_sample).is_some_and(|(_, d)| d <= reach);
                        let next_near =
                            nearest_on(samples, next_sample).is_some_and(|(_, d)| d <= reach);
                        if prev_near && next_near {
                            return None;
                        }
                        Some((t, dist, point))
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((t, _, point)) = closest {
                    let segment = (t.floor() as usize).min(segment_count(path) - 1);
                    let cubic = cubic(path, segment);
                    let local = refine_nearest(&cubic, affine, point, t - segment as f32);
                    cuts.push((segment as f32 + local, placed_at(&cubic, affine, local)));
                }
            }
            let cuts: Vec<_> = clean_cuts(path, affine, cuts)
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            if !cuts.is_empty() {
                let pieces = finish_pieces(split_cubics(path, &cuts), affine);
                if !pieces.is_empty() {
                    updates
                        .entry(id)
                        .or_insert_with(std::collections::BTreeMap::new)
                        .insert(index, pieces);
                }
            }
        }
    }
    let ids = updates.keys().copied().collect();
    let writable =
        crate::brush::prepare_writable_raw_assets(project, q0rg_id, layer_id, frame, &ids);
    for (original, replacements) in updates {
        let id = writable.get(&original).copied().unwrap_or(original);
        let Some(Asset::Vector(vector)) = project.assets.iter_mut().find(|asset| asset.id() == id)
        else {
            continue;
        };
        for (index, pieces) in replacements {
            let mut pieces = pieces.into_iter();
            vector.paths[index] = pieces.next().expect("stroke has a surviving piece");
            vector.paths.extend(pieces);
        }
        changed.insert(id);
    }
    changed
}

/// Cuts the line `new_path` of `asset_id` on `layer_id` and every line it
/// crosses or touches there where they meet. Returns whether anything was
/// cut. Assets shared with other keyframes are copied before they change.
///
/// Both lines are cut at one shared point, so their pieces meet exactly
/// and the paint bucket finds a closed corner there. Lines too short to
/// see are swept away rather than cut into ever smaller crumbs.
pub fn cut_at_crossings(
    project: &mut ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
    asset_id: u16,
    new_path: usize,
) -> bool {
    cut_line_at_crossings(project, q0rg_id, layer_id, frame, asset_id, new_path).is_some()
}

/// [`cut_at_crossings`], telling where the line `new_path` ended up when
/// anything was cut: the indices of its pieces in its drawing, which may
/// have been copied to a new asset on the same placement.
pub fn cut_line_at_crossings(
    project: &mut ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
    asset_id: u16,
    new_path: usize,
) -> Option<Vec<usize>> {
    let placed = drawings(project, q0rg_id, layer_id, frame);
    let &(_, _, new_affine) = placed.iter().find(|(_, id, _)| *id == asset_id)?;
    let line = vector(project, asset_id).and_then(|vector| {
        let path = vector.paths.get(new_path)?;
        (cuttable(vector, path) && rough_length(path, new_affine) >= MIN_LENGTH)
            .then(|| path.clone())
    })?;
    let affine_of = |asset: u16| {
        placed
            .iter()
            .find(|(_, id, _)| *id == asset)
            .map(|(_, _, affine)| *affine)
    };
    // Cuts per (asset, path), each with the stage point it is shared at.
    let mut cuts: std::collections::BTreeMap<(u16, usize), Cuts> = Default::default();
    // Lines too short to see, to sweep away.
    let mut crumbs: std::collections::BTreeMap<u16, Vec<usize>> = Default::default();
    let line_box = control_box(&line, new_affine);
    for &(_, other_asset, affine) in &placed {
        let Some(other) = vector(project, other_asset) else {
            continue;
        };
        for (path_idx, path) in other.paths.iter().enumerate() {
            if (other_asset == asset_id && path_idx == new_path) || !cuttable(other, path) {
                continue;
            }
            if !path.closed && rough_length(path, affine) < MIN_LENGTH {
                crumbs.entry(other_asset).or_default().push(path_idx);
                continue;
            }
            if !overlap(line_box, control_box(path, affine), JOINED) {
                continue;
            }
            let (on_new, on_other) = crossings(&line, new_affine, path, affine);
            if !on_new.is_empty() {
                cuts.entry((asset_id, new_path)).or_default().extend(on_new);
            }
            if !on_other.is_empty() {
                cuts.entry((other_asset, path_idx))
                    .or_default()
                    .extend(on_other);
            }
        }
    }
    let mut by_asset: std::collections::BTreeMap<u16, Vec<(usize, Cuts)>> = Default::default();
    let mut pieces_made = 0usize;
    for ((asset, path_idx), found) in cuts {
        let (Some(path), Some(affine)) = (
            vector(project, asset).and_then(|vector| vector.paths.get(path_idx)),
            affine_of(asset),
        ) else {
            continue;
        };
        let Some(inverse) = affine.inverse() else {
            continue;
        };
        let kept: Cuts = clean_cuts(path, affine, found)
            .into_iter()
            .map(|(t, point)| (t, inverse.apply(point)))
            .collect();
        if !kept.is_empty() {
            pieces_made += kept.len() + 1;
            by_asset.entry(asset).or_default().push((path_idx, kept));
        }
    }
    if pieces_made > MAX_PIECES || (by_asset.is_empty() && crumbs.is_empty()) {
        return None;
    }
    let touched: std::collections::BTreeSet<u16> =
        by_asset.keys().chain(crumbs.keys()).copied().collect();
    let writable =
        crate::brush::prepare_writable_raw_assets(project, q0rg_id, layer_id, frame, &touched);
    let mut cut_any = false;
    // Where the line itself lands: unmoved unless its drawing changes.
    let mut line_pieces = vec![new_path];
    for original in touched {
        let asset = *writable.get(&original).unwrap_or(&original);
        let affine = affine_of(original).unwrap_or(Affine::IDENTITY);
        let Some(Asset::Vector(vector)) = project.assets.iter_mut().find(|item| item.id() == asset)
        else {
            continue;
        };
        let mut replaced: Vec<Option<Vec<VPath>>> = vec![None; vector.paths.len()];
        for (path_idx, kept) in by_asset.get(&original).into_iter().flatten() {
            if let Some(path) = vector.paths.get(*path_idx) {
                replaced[*path_idx] = Some(split_path_at(path, kept, affine));
            }
        }
        for path_idx in crumbs.get(&original).into_iter().flatten() {
            if let Some(slot) = replaced.get_mut(*path_idx) {
                *slot = Some(Vec::new());
            }
        }
        // A cut path keeps its place with its first piece; the rest of its
        // pieces go on the end.
        let mut tail = Vec::new();
        let mut paths = Vec::with_capacity(vector.paths.len());
        // The line's places among `paths` and, from the second piece on,
        // among `tail`.
        let mut line_head = None;
        let mut line_tail = Vec::new();
        for (path_idx, (path, replacement)) in vector.paths.drain(..).zip(replaced).enumerate() {
            let is_line = original == asset_id && path_idx == new_path;
            match replacement {
                None => {
                    if is_line {
                        line_head = Some(paths.len());
                    }
                    paths.push(path);
                }
                Some(pieces) => {
                    let mut pieces = pieces.into_iter();
                    if let Some(first) = pieces.next() {
                        if is_line {
                            line_head = Some(paths.len());
                        }
                        paths.push(first);
                    }
                    for piece in pieces {
                        if is_line {
                            line_tail.push(tail.len());
                        }
                        tail.push(piece);
                    }
                    cut_any = true;
                }
            }
        }
        if original == asset_id {
            let head_count = paths.len();
            line_pieces = line_head
                .into_iter()
                .chain(line_tail.into_iter().map(|offset| head_count + offset))
                .collect();
        }
        paths.extend(tail);
        vector.paths = paths;
    }
    cut_any.then_some(line_pieces)
}

/// The most lines one edit cuts and parts paint along.
const MAX_SETTLED: usize = 256;

/// A line's stage points and stroke width.
/// A line on the stage, and its stroke width.
pub(crate) type StageLine = (Vec<Vec2>, f32);

/// A line that was just drawn, moved or reshaped, as it is now.
struct Edited {
    reference: PathRef,
    path: VPath,
    /// Its stage points and stroke width, to part fills along.
    stage: StageLine,
}

/// Where the line `reference` names lies on the stage, and its width: what
/// fills are parted along. None when it is not a plain line.
pub(crate) fn stage_line(project: &ProjectV2, reference: PathRef) -> Option<(Vec<Vec2>, f32)> {
    edited_line(project, reference).map(|line| line.stage)
}

/// Every plain line on `layer_id` at `frame`, on the stage.
pub(crate) fn stage_lines(
    project: &ProjectV2,
    q0rg_id: u16,
    layer_id: u16,
    frame: u16,
) -> Vec<(Vec<Vec2>, f32)> {
    drawings(project, q0rg_id, layer_id, frame)
        .into_iter()
        .flat_map(|(placement_idx, asset_id, _)| {
            let count = vector(project, asset_id).map_or(0, |vector| vector.paths.len());
            (0..count).filter_map(move |path_idx| {
                stage_line(
                    project,
                    PathRef {
                        q0rg_id,
                        layer_id,
                        placement_idx,
                        path_idx,
                    },
                )
            })
        })
        .collect()
}

fn edited_line(project: &ProjectV2, reference: PathRef) -> Option<Edited> {
    let placement = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)?
        .layers
        .iter()
        .find(|layer| layer.layer_id == reference.layer_id)?
        .placements
        .get(reference.placement_idx)?;
    let Target::Asset(asset_id) = placement.target else {
        return None;
    };
    let vector = vector(project, asset_id)?;
    let path = vector.paths.get(reference.path_idx)?;
    let stroke = vector.stroke?;
    if path.anchors.len() < 2 || (path.closed && vector.fill.is_some()) {
        return None;
    }
    let affine = Affine::from_transform(placement.transform);
    let mut points: Vec<Vec2> = crate::render::flatten_path(path)
        .into_iter()
        .map(|point| affine.apply(point))
        .collect();
    if path.closed && points.len() > 2 && points.first() != points.last() {
        points.push(points[0]);
    }
    Some(Edited {
        reference,
        path: path.clone(),
        stage: (points, stroke.width),
    })
}

/// The asset placed at `reference`'s placement now, and where its path
/// equal to `path` is: an earlier cut may have moved it.
fn find_again(project: &ProjectV2, reference: PathRef, path: &VPath) -> Option<(u16, usize)> {
    let placement = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)?
        .layers
        .iter()
        .find(|layer| layer.layer_id == reference.layer_id)?
        .placements
        .get(reference.placement_idx)?;
    let Target::Asset(asset_id) = placement.target else {
        return None;
    };
    let paths = &vector(project, asset_id)?.paths;
    let index = if paths.get(reference.path_idx) == Some(path) {
        reference.path_idx
    } else {
        paths.iter().position(|candidate| candidate == path)?
    };
    Some((asset_id, index))
}

/// What settling edited lines changed.
#[derive(Debug, Default)]
pub(crate) struct Settled {
    /// Each edited line that was cut, and its pieces.
    pub pieces: Vec<(PathRef, Vec<PathRef>)>,
    /// Drawings that changed and need painting again.
    pub assets: std::collections::BTreeSet<u16>,
}

impl Settled {
    pub fn changed(&self) -> bool {
        !self.pieces.is_empty() || !self.assets.is_empty()
    }
}

/// After lines were drawn, moved or reshaped on `frame`: each is cut where
/// it crosses other lines, and the fills it now runs right across are
/// parted along it, so every region between lines can be picked on its
/// own. Lines of filled shapes are left as they are. The caller has made
/// the keyframe and taken the undo step.
pub(crate) fn settle_edited_lines(
    project: &mut ProjectV2,
    frame: u16,
    lines: &[PathRef],
) -> Settled {
    let mut settled = Settled::default();
    // A whole drawing dropped somewhere is left as it is rather than
    // holding up the drop.
    if lines.len() > MAX_SETTLED {
        return settled;
    }
    let edited: Vec<Edited> = lines
        .iter()
        .filter_map(|reference| edited_line(project, *reference))
        .collect();
    if edited.is_empty() {
        return settled;
    }
    for line in &edited {
        let reference = line.reference;
        let Some((asset_id, path_idx)) = find_again(project, reference, &line.path) else {
            continue;
        };
        let Some(pieces) = cut_line_at_crossings(
            project,
            reference.q0rg_id,
            reference.layer_id,
            frame,
            asset_id,
            path_idx,
        ) else {
            continue;
        };
        if let Some(Target::Asset(now)) = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == reference.q0rg_id)
            .and_then(|q0rg| {
                q0rg.layers
                    .iter()
                    .find(|layer| layer.layer_id == reference.layer_id)
            })
            .and_then(|layer| layer.placements.get(reference.placement_idx))
            .map(|placement| placement.target)
        {
            settled.assets.insert(now);
        }
        // Other drawings on the layer may have been cut too.
        settled.assets.extend(
            drawings(project, reference.q0rg_id, reference.layer_id, frame)
                .into_iter()
                .map(|(_, asset, _)| asset),
        );
        if pieces != [reference.path_idx] {
            settled.pieces.push((
                reference,
                pieces
                    .into_iter()
                    .map(|path_idx| PathRef {
                        path_idx,
                        ..reference
                    })
                    .collect(),
            ));
        }
    }
    let mut by_layer: std::collections::BTreeMap<(u16, u16), Vec<StageLine>> = Default::default();
    for line in edited {
        by_layer
            .entry((line.reference.q0rg_id, line.reference.layer_id))
            .or_default()
            .push(line.stage);
    }
    for ((q0rg_id, layer_id), lines) in by_layer {
        settled
            .assets
            .extend(crate::brush::part_raw_fills_along_lines(
                project, q0rg_id, layer_id, frame, &lines,
            ));
    }
    settled
}

/// `selection` with each cut line swapped for its pieces. Points picked on
/// a line that was cut no longer name the same places, so they are let go.
pub(crate) fn follow_cut_lines(
    selection: &Selection,
    pieces: &[(PathRef, Vec<PathRef>)],
) -> Selection {
    if pieces.is_empty() {
        return selection.clone();
    }
    let swap = |refs: &[PathRef]| -> Vec<PathRef> {
        let mut out = Vec::new();
        for reference in refs {
            match pieces.iter().find(|(cut, _)| cut == reference) {
                Some((_, parts)) => out.extend(parts.iter().copied()),
                None => out.push(*reference),
            }
            out.dedup();
        }
        out
    };
    match selection {
        Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx,
            path_idx,
        } => {
            let reference = PathRef {
                q0rg_id: *q0rg_id,
                layer_id: *layer_id,
                placement_idx: *placement_idx,
                path_idx: *path_idx,
            };
            let swapped = swap(&[reference]);
            if swapped.len() == 1 {
                let only = swapped[0];
                Selection::Path {
                    q0rg_id: only.q0rg_id,
                    layer_id: only.layer_id,
                    placement_idx: only.placement_idx,
                    path_idx: only.path_idx,
                }
            } else {
                Selection::Paths(swapped)
            }
        }
        Selection::Paths(refs) => Selection::Paths(swap(refs)),
        Selection::RawParts {
            fills,
            strokes,
            stroke_segments,
            objects,
        } => Selection::RawParts {
            fills: fills.clone(),
            strokes: swap(strokes),
            stroke_segments: stroke_segments.clone(),
            objects: objects.clone(),
        },
        Selection::PathPoints { path, .. } | Selection::SubselectPoints { path, .. }
            if pieces.iter().any(|(cut, _)| cut == path) =>
        {
            Selection::None
        }
        other => other.clone(),
    }
}

/// One line on the frame: where it is, how it is placed and its points.
struct Line {
    reference: PathRef,
    /// A filled shape's outline, picked side by side.
    filled: bool,
    sides: usize,
    samples: Vec<Vec<(f32, Vec2)>>,
    bounds: (f32, f32, f32, f32),
}

fn lines_on(project: &ProjectV2, q0rg_id: u16, layer_id: u16, frame: u16) -> Vec<Line> {
    let Some(layer) = project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
    else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for (placement_idx, transform) in crate::render::active_placements_at(layer, frame) {
        let Some(placement) = layer.placements.get(placement_idx) else {
            continue;
        };
        let Target::Asset(asset_id) = placement.target else {
            continue;
        };
        let Some(vector) = vector(project, asset_id).filter(|vector| vector.stroke.is_some())
        else {
            continue;
        };
        let affine = Affine::from_transform(if placement.tween.is_motion() {
            transform
        } else {
            placement.transform
        });
        for (path_idx, path) in vector.paths.iter().enumerate() {
            if path.anchors.len() < 2 {
                continue;
            }
            let samples = samples(path, affine);
            let bounds = samples
                .iter()
                .flatten()
                .fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |b, (_, p)| {
                    (b.0.min(p.x), b.1.min(p.y), b.2.max(p.x), b.3.max(p.y))
                });
            lines.push(Line {
                reference: PathRef {
                    q0rg_id,
                    layer_id,
                    placement_idx,
                    path_idx,
                },
                filled: path.closed && vector.fill.is_some(),
                sides: segment_count(path),
                samples,
                bounds,
            });
        }
    }
    lines
}

fn touching(a: &Line, b: &Line) -> bool {
    if !overlap(a.bounds, b.bounds, JOINED) {
        return false;
    }
    for run_a in &a.samples {
        for pa in run_a.windows(2) {
            for run_b in &b.samples {
                for pb in run_b.windows(2) {
                    if segments_cross(pa[0].1, pa[1].1, pb[0].1, pb[1].1).is_some() {
                        return true;
                    }
                }
            }
        }
    }
    let near = |from: &Line, to: &Line| {
        from.samples.iter().flatten().any(|(_, point)| {
            nearest_on(&to.samples, *point).is_some_and(|(_, away)| away <= JOINED)
        })
    };
    near(a, b) || near(b, a)
}

/// Every line on the layer of `start` joined to it, directly or through
/// other lines, as a selection: whole lines, and every side of a filled
/// shape's outline.
pub fn connected_selection(project: &ProjectV2, frame: u16, start: PathRef) -> Option<Selection> {
    let lines = lines_on(project, start.q0rg_id, start.layer_id, frame);
    let first = lines.iter().position(|line| line.reference == start)?;
    let mut picked = vec![false; lines.len()];
    picked[first] = true;
    let mut queue = vec![first];
    while let Some(index) = queue.pop() {
        for other in 0..lines.len() {
            if !picked[other] && touching(&lines[index], &lines[other]) {
                picked[other] = true;
                queue.push(other);
            }
        }
    }
    let mut strokes = Vec::new();
    let mut stroke_segments = Vec::new();
    for (line, _) in lines.iter().zip(&picked).filter(|(_, picked)| **picked) {
        if line.filled {
            stroke_segments.extend((0..line.sides).map(|segment_idx| StrokeSegmentRef {
                path: line.reference,
                segment_idx,
            }));
        } else {
            strokes.push(line.reference);
        }
    }
    Some(if stroke_segments.is_empty() && strokes.len() == 1 {
        let only = strokes[0];
        Selection::Path {
            q0rg_id: only.q0rg_id,
            layer_id: only.layer_id,
            placement_idx: only.placement_idx,
            path_idx: only.path_idx,
        }
    } else if stroke_segments.is_empty() {
        Selection::Paths(strokes)
    } else {
        Selection::RawParts {
            fills: Vec::new(),
            strokes,
            stroke_segments,
            objects: Vec::new(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(points: &[(f32, f32)]) -> VPath {
        VPath {
            anchors: points
                .iter()
                .map(|&(x, y)| Anchor {
                    point: Vec2::new(x, y),
                    in_handle: None,
                    out_handle: None,
                })
                .collect(),
            closed: false,
        }
    }

    #[test]
    fn a_cross_cuts_both_lines_in_two() {
        let a = line(&[(0.0, 50.0), (100.0, 50.0)]);
        let b = line(&[(50.0, 0.0), (50.0, 100.0)]);
        let (on_a, on_b) = crossings(&a, Affine::IDENTITY, &b, Affine::IDENTITY);
        let on_a = cut_points(&a, on_a.into_iter().map(|(t, _)| t).collect());
        let on_b = cut_points(&b, on_b.into_iter().map(|(t, _)| t).collect());
        assert_eq!(on_a.len(), 1);
        assert_eq!(on_b.len(), 1);
        let pieces = split_path(&a, &on_a);
        assert_eq!(pieces.len(), 2);
        let middle = pieces[0].anchors.last().unwrap().point;
        assert!((middle.x - 50.0).abs() < 0.01 && (middle.y - 50.0).abs() < 0.01);
        assert_eq!(pieces[1].anchors[0].point, middle);
        assert!(pieces.iter().all(|piece| piece
            .anchors
            .iter()
            .all(|anchor| anchor.in_handle.is_none() && anchor.out_handle.is_none())));
    }

    #[test]
    fn a_line_ending_on_another_cuts_only_that_one() {
        let a = line(&[(0.0, 50.0), (100.0, 50.0)]);
        let t = line(&[(30.0, 0.0), (30.0, 50.0)]);
        let (on_a, on_t) = crossings(&a, Affine::IDENTITY, &t, Affine::IDENTITY);
        let params = |cuts: Cuts| cuts.into_iter().map(|(t, _)| t).collect();
        assert_eq!(cut_points(&a, params(on_a)).len(), 1);
        assert!(
            cut_points(&t, params(on_t)).is_empty(),
            "its own end is not a cut"
        );
    }

    #[test]
    fn cutting_a_curve_keeps_its_shape() {
        let curve = VPath {
            anchors: vec![
                Anchor {
                    point: Vec2::new(0.0, 0.0),
                    in_handle: None,
                    out_handle: Some(Vec2::new(0.0, 60.0)),
                },
                Anchor {
                    point: Vec2::new(100.0, 0.0),
                    in_handle: Some(Vec2::new(100.0, 60.0)),
                    out_handle: None,
                },
            ],
            closed: false,
        };
        let pieces = split_path(&curve, &[0.3, 0.7]);
        assert_eq!(pieces.len(), 3);
        let whole = cubic(&curve, 0);
        for (piece, (from, to)) in pieces.iter().zip([(0.0, 0.3), (0.3, 0.7), (0.7, 1.0)]) {
            let part = cubic(piece, 0);
            for step in 0..=4 {
                let k = step as f32 / 4.0;
                let expected = at(&whole, from + (to - from) * k);
                let got = at(&part, k);
                assert!(distance(expected, got) < 0.01, "{expected:?} {got:?}");
            }
        }
    }

    #[test]
    fn a_ring_cut_twice_opens_into_two_arcs() {
        let mut ring = line(&[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)]);
        ring.closed = true;
        let pieces = split_path(&ring, &[0.5, 2.5]);
        assert_eq!(pieces.len(), 2);
        assert_eq!(
            pieces[0].anchors.first().unwrap().point,
            Vec2::new(50.0, 0.0)
        );
        assert_eq!(
            pieces[0].anchors.last().unwrap().point,
            Vec2::new(50.0, 100.0)
        );
        assert_eq!(
            pieces[1].anchors.first().unwrap().point,
            Vec2::new(50.0, 100.0)
        );
        assert_eq!(
            pieces[1].anchors.last().unwrap().point,
            Vec2::new(50.0, 0.0)
        );
    }
}
