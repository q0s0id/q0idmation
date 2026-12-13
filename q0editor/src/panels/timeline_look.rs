//! The timeline's look: how spans, keyframes, the playhead and the ruler are
//! painted, and the springs and fades that move them.
//!
//! Nothing here loops on its own. Every motion is a glide or a fade started
//! by something the user did (a click, a key, a toggle), and each one asks
//! for repaints only until it settles, so an idle timeline costs nothing.

use std::cell::Cell;

use egui::{pos2, vec2, Color32, Context, FontId, Id, Mesh, Painter, Pos2, Rect, Shape, Stroke};

use crate::settings::TimelineStyle;

thread_local! {
    /// The Motion switch in the Timeline settings, set as each timeline is
    /// drawn.
    static MOTION: Cell<bool> = const { Cell::new(true) };
    /// The Keyframe corners and Dot shine settings, the same way.
    static KEYS: Cell<KeyLook> = const { Cell::new(KeyLook { round: 4.0, shine: true }) };
    /// Active timeline visual style pack from the theme.
    static STYLE: Cell<TimelineStyle> = const { Cell::new(TimelineStyle::Modern) };
}

pub(super) fn set_style(style: TimelineStyle) {
    STYLE.with(|cell| cell.set(style));
}

fn style() -> TimelineStyle {
    STYLE.with(Cell::get)
}

pub(super) fn set_motion(on: bool) {
    MOTION.with(|motion| motion.set(on));
}

/// How keyframes are drawn, from the Timeline settings.
#[derive(Clone, Copy)]
pub(super) struct KeyLook {
    /// How round a keyframe block's corners are, in points.
    pub round: f32,
    /// Whether filled dots carry their white shine.
    pub shine: bool,
}

pub(super) fn set_key_look(look: KeyLook) {
    KEYS.with(|keys| keys.set(look));
}

fn key_look() -> KeyLook {
    KEYS.with(Cell::get)
}

fn motion() -> bool {
    MOTION.with(Cell::get)
}

/// A 0..1 fade toward `on`, over `secs`; snaps when motion is off.
pub(super) fn fade(ctx: &Context, id: Id, on: bool, secs: f32) -> f32 {
    ctx.animate_bool_with_time(id, on, if motion() { secs } else { 1.0e-4 })
}

#[derive(Clone, Copy)]
struct Spring {
    value: f32,
    velocity: f32,
    time: f64,
}

/// Follows `target` like a weight on a critically damped spring: quick, no
/// overshoot, and a target that moves mid-glide bends the path instead of
/// restarting it. `period` is about how long a glide takes to settle.
/// Calling it twice in one frame with the same id gives the same value, so
/// the ruler and the rows can share one glide.
pub(super) fn glide(ctx: &Context, id: Id, target: f32, period: f32) -> f32 {
    let now = ctx.input(|input| input.time);
    let id = id.with("q0editor.timeline.glide");
    let fresh = Spring {
        value: target,
        velocity: 0.0,
        time: now,
    };
    let mut spring = ctx
        .data(|data| data.get_temp::<Spring>(id))
        .unwrap_or(fresh);
    if !motion() || period <= 0.0 || !spring.value.is_finite() {
        spring = fresh;
    } else if now > spring.time {
        let dt = ((now - spring.time) as f32).min(0.1);
        let omega = 6.0 / period;
        let offset = spring.value - target;
        let push = spring.velocity + omega * offset;
        let decay = (-omega * dt).exp();
        let offset = (offset + push * dt) * decay;
        spring.velocity = (spring.velocity - omega * push * dt) * decay;
        spring.value = target + offset;
        spring.time = now;
        if offset.abs() < 0.002 && spring.velocity.abs() < 0.05 {
            spring = fresh;
        }
    }
    if spring.value != target {
        ctx.request_repaint();
    }
    ctx.data_mut(|data| data.insert_temp(id, spring));
    spring.value
}

/// How long a new keyframe takes to pop in.
const POP_SECS: f32 = 0.36;

#[derive(Clone, Default)]
struct Seen {
    initialized: bool,
    items: Vec<u16>,
    arrivals: Vec<(u16, f64)>,
}

/// Remembers a list (a row's keyframes, a timeline's layers) from the last
/// frame drawn and when each new item turned up, and gives the ones that
/// came less than `secs` ago with their age in seconds. A list seen for the
/// first time brings nothing in, and neither does a change of more than
/// `most` items at once (pasting a whole stretch, opening a symbol), which
/// would only flicker.
pub(super) fn arrivals(
    ctx: &Context,
    id: Id,
    items: &[u16],
    secs: f32,
    most: usize,
) -> Vec<(u16, f32)> {
    let id = id.with("q0editor.timeline.arrivals");
    let now = ctx.input(|input| input.time);
    let ages = ctx.data_mut(|data| {
        let seen = data.get_temp_mut_or_default::<Seen>(id);
        if !seen.initialized {
            seen.initialized = true;
            seen.items.clear();
            seen.items.extend_from_slice(items);
            return Vec::new();
        }
        if seen.items != items {
            let prev: std::collections::HashSet<u16> = seen.items.iter().copied().collect();
            let fresh: Vec<u16> = items
                .iter()
                .copied()
                .filter(|item| !prev.contains(item))
                .collect();
            if motion() && fresh.len() <= most {
                seen.arrivals
                    .extend(fresh.into_iter().map(|item| (item, now)));
            }
            seen.items.clear();
            seen.items.extend_from_slice(items);
        }
        if !seen.arrivals.is_empty() {
            seen.arrivals
                .retain(|(item, born)| now - born < f64::from(secs) && items.contains(item));
        }
        seen.arrivals
            .iter()
            .map(|(item, born)| (*item, (now - born) as f32))
            .collect::<Vec<_>>()
    });
    if !ages.is_empty() {
        ctx.request_repaint();
    }
    ages
}

#[derive(Clone, Default)]
struct Shown {
    /// The rows drawn last frame, the leaving ones among them, in order.
    rows: Vec<u16>,
    /// Rows on their way out, and when they set off.
    leaving: Vec<(u16, f64)>,
}

/// The rows to draw: `items`, with the ones that have just gone (a folder
/// or mask closed over them) still among them where they were, closing.
/// Each closing row comes with the share of its height still open, 1 down
/// to 0 over `secs`. Only rows `kept` still has (hidden, not deleted) close
/// this way, and only up to `most` at a time.
pub(super) fn with_leaving(
    ctx: &Context,
    id: Id,
    items: &[u16],
    kept: impl Fn(u16) -> bool,
    secs: f32,
    most: usize,
) -> (Vec<u16>, Vec<(u16, f32)>) {
    let id = id.with("q0editor.timeline.leaving");
    let now = ctx.input(|input| input.time);
    let Some(mut shown) = ctx.data(|data| data.get_temp::<Shown>(id)) else {
        ctx.data_mut(|data| {
            data.insert_temp(
                id,
                Shown {
                    rows: items.to_vec(),
                    leaving: Vec::new(),
                },
            )
        });
        return (items.to_vec(), Vec::new());
    };
    let gone: Vec<u16> = shown
        .rows
        .iter()
        .copied()
        .filter(|row| {
            !items.contains(row) && !shown.leaving.iter().any(|(id, _)| id == row) && kept(*row)
        })
        .collect();
    if motion() && gone.len() <= most {
        shown.leaving.extend(gone.into_iter().map(|row| (row, now)));
    }
    shown
        .leaving
        .retain(|(row, since)| now - since < f64::from(secs) && !items.contains(row) && kept(*row));
    // Each leaving row goes back in after the row it followed last time.
    let mut rows = items.to_vec();
    for (index, row) in shown.rows.iter().enumerate() {
        if !shown.leaving.iter().any(|(id, _)| id == row) {
            continue;
        }
        let at = shown.rows[..index]
            .iter()
            .rev()
            .find_map(|before| rows.iter().position(|row| row == before))
            .map_or(0, |position| position + 1);
        rows.insert(at, *row);
    }
    let shares = shown
        .leaving
        .iter()
        .map(|(row, since)| {
            let t = ((now - since) as f32 / secs).clamp(0.0, 1.0);
            (*row, 1.0 - t * t * (3.0 - 2.0 * t))
        })
        .collect::<Vec<_>>();
    if !shares.is_empty() {
        ctx.request_repaint();
    }
    shown.rows = rows.clone();
    ctx.data_mut(|data| data.insert_temp(id, shown));
    (rows, shares)
}

/// A wave across the rows when another project's timeline takes this one's
/// place: each row opens a moment after the one above it. Gives each row's
/// open share by its place in `rows`, or nothing once the wave has passed.
pub(super) fn switch_wave(ctx: &Context, id: Id, project: u64, rows: &[u16]) -> Vec<(u16, f32)> {
    const OPEN: f32 = 0.24;
    let id = id.with("q0editor.timeline.wave");
    let now = ctx.input(|input| input.time);
    let last: Option<(u64, f64)> = ctx.data(|data| data.get_temp(id));
    let since = match last {
        Some((seen, since)) if seen == project => since,
        // The first timeline drawn opens as it is; a switch starts a wave.
        None => f64::NEG_INFINITY,
        Some(_) => now,
    };
    ctx.data_mut(|data| data.insert_temp(id, (project, since)));
    if !motion() || !since.is_finite() {
        return Vec::new();
    }
    let age = (now - since) as f32;
    let stagger = (0.4 / rows.len().max(1) as f32).min(0.035);
    if age > OPEN + stagger * rows.len() as f32 {
        return Vec::new();
    }
    ctx.request_repaint();
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let t = (age - stagger * index as f32) / OPEN;
            (*row, ease_out(t.max(0.0)))
        })
        .collect()
}

/// The keyframes of a row still popping in, with their age in seconds.
pub(super) fn key_pops(ctx: &Context, id: Id, keys: &[u16]) -> Vec<(u16, f32)> {
    arrivals(ctx, id, keys, POP_SECS, 16)
}

/// Fast, then settling: 0 at 0, 1 at 1 and after.
pub(super) fn ease_out(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// `a` toward `b` by `t`, alpha included.
pub(super) fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
        channel(a.a(), b.a()),
    )
}

/// Text that reads on top of `fill`.
pub(super) fn ink_on(fill: Color32) -> Color32 {
    let light =
        0.299 * f32::from(fill.r()) + 0.587 * f32::from(fill.g()) + 0.114 * f32::from(fill.b());
    if light > 150.0 {
        Color32::from_gray(22)
    } else {
        Color32::from_gray(250)
    }
}

/// Geometry and paint shared by the layer batch and the camera track.
/// Position is separate so adjacent one-frame keys can reuse the same mesh.
#[derive(Clone, Copy, PartialEq)]
struct ModernSpan {
    size: egui::Vec2,
    round: f32,
    fill: Color32,
    edge: Color32,
    hold_end: bool,
}

impl ModernSpan {
    fn new(cells: Rect, fill: Color32, edge: Color32, hold_end: bool) -> Option<Self> {
        let size = cells.size() - vec2(1.0, 1.0);
        if size.x <= 0.5 || size.y <= 1.0 {
            return None;
        }
        Some(Self {
            size,
            round: key_look().round.max(0.0).min(size.x.min(size.y) * 0.5),
            fill,
            edge,
            hold_end,
        })
    }

    fn paint(self, ctx: &Context, origin: Pos2, mut emit: impl FnMut(Shape)) {
        let block = Rect::from_min_size(origin + vec2(0.5, 0.5), self.size);
        emit(crate::ui::gradient_shape(
            ctx,
            block,
            self.round,
            [
                mix(self.fill, Color32::WHITE, 0.1),
                mix(self.fill, Color32::BLACK, 0.05),
            ],
        ));
        if block.width() > self.round * 2.0 + 2.0 {
            emit(Shape::line_segment(
                [
                    pos2(block.left() + self.round, block.top() + 0.75),
                    pos2(block.right() - self.round, block.top() + 0.75),
                ],
                Stroke::new(1.0_f32, Color32::from_white_alpha(24)),
            ));
        }
        emit(Shape::rect_stroke(
            block,
            self.round,
            Stroke::new(1.0_f32, self.edge.gamma_multiply(0.55)),
        ));
        if self.hold_end && block.width() > 11.0 && block.height() > 9.0 {
            let glyph = Rect::from_min_size(
                pos2(block.right() - 6.5, block.bottom() - 6.5),
                vec2(4.0, 4.0),
            );
            emit(Shape::rect_stroke(
                glyph,
                1.0,
                Stroke::new(1.0_f32, self.edge),
            ));
        }
    }
}

/// Pre-tessellated per-row batch for dense timeline geometry (grid lines,
/// waveform columns, single-frame baked spans, and steady-state keyframe dots).
/// Turns thousands of individual egui `Shape`s into a single `Shape::Mesh`.
#[derive(Default)]
pub(super) struct RowMesh {
    mesh: Mesh,
    modern_cell: Option<(ModernSpan, Mesh)>,
}

impl RowMesh {
    pub(super) fn push_rect(&mut self, rect: Rect, color: Color32) {
        if rect.width() <= 0.0 || rect.height() <= 0.0 || color.a() == 0 {
            return;
        }
        let base = self.mesh.vertices.len() as u32;
        self.mesh.colored_vertex(rect.left_top(), color);
        self.mesh.colored_vertex(rect.right_top(), color);
        self.mesh.colored_vertex(rect.right_bottom(), color);
        self.mesh.colored_vertex(rect.left_bottom(), color);
        self.mesh.add_triangle(base, base + 1, base + 2);
        self.mesh.add_triangle(base, base + 2, base + 3);
    }

    fn push_modern_cell(&mut self, ctx: &Context, origin: Pos2, span: ModernSpan) {
        // Tessellate once per run of identical cells, including the rounded
        // outline and highlight. Only translation varies along a dense row.
        if self.modern_cell.as_ref().map(|(key, _)| *key) != Some(span) {
            let mut tess = egui::epaint::Tessellator::new(
                ctx.pixels_per_point(),
                ctx.tessellation_options(|options| *options),
                [1, 1],
                Vec::new(),
            );
            let mut mesh = Mesh::default();
            span.paint(ctx, Pos2::ZERO, |shape| {
                tess.tessellate_shape(shape, &mut mesh)
            });
            self.modern_cell = Some((span, mesh));
        }
        let (_, template) = self.modern_cell.as_ref().unwrap();
        let first = self.mesh.vertices.len();
        self.mesh.append_ref(template);
        for v in &mut self.mesh.vertices[first..] {
            v.pos += origin.to_vec2();
        }
    }

    pub(super) fn push_rect_stroke(&mut self, rect: Rect, width: f32, color: Color32) {
        if rect.width() <= 0.0 || rect.height() <= 0.0 || width <= 0.0 || color.a() == 0 {
            return;
        }
        let half = width * 0.5;
        let l = rect.left();
        let r = rect.right();
        let t = rect.top();
        let b = rect.bottom();
        self.push_rect(
            Rect::from_min_max(pos2(l - half, t - half), pos2(r + half, t + half)),
            color,
        );
        self.push_rect(
            Rect::from_min_max(pos2(l - half, b - half), pos2(r + half, b + half)),
            color,
        );
        self.push_rect(
            Rect::from_min_max(pos2(l - half, t + half), pos2(l + half, b - half)),
            color,
        );
        self.push_rect(
            Rect::from_min_max(pos2(r - half, t + half), pos2(r + half, b - half)),
            color,
        );
    }

    pub(super) fn push_disc(&mut self, center: Pos2, radius: f32, color: Color32) {
        if radius <= 0.1 || color.a() == 0 {
            return;
        }
        const SIDES: usize = 10;
        let base = self.mesh.vertices.len() as u32;
        self.mesh.colored_vertex(center, color);
        for i in 0..SIDES {
            let angle = (i as f32) * (std::f32::consts::TAU / SIDES as f32);
            let (sin, cos) = angle.sin_cos();
            self.mesh.colored_vertex(
                pos2(center.x + cos * radius, center.y + sin * radius),
                color,
            );
        }
        for i in 0..SIDES as u32 {
            let next = (i + 1) % (SIDES as u32);
            self.mesh.add_triangle(base, base + 1 + i, base + 1 + next);
        }
    }

    pub(super) fn push_ring(&mut self, center: Pos2, outer_r: f32, inner_r: f32, color: Color32) {
        if outer_r <= inner_r || outer_r <= 0.1 || color.a() == 0 {
            return;
        }
        const SIDES: usize = 10;
        let base = self.mesh.vertices.len() as u32;
        for i in 0..SIDES {
            let angle = (i as f32) * (std::f32::consts::TAU / SIDES as f32);
            let (sin, cos) = angle.sin_cos();
            self.mesh.colored_vertex(
                pos2(center.x + cos * outer_r, center.y + sin * outer_r),
                color,
            );
            self.mesh.colored_vertex(
                pos2(center.x + cos * inner_r, center.y + sin * inner_r),
                color,
            );
        }
        for i in 0..SIDES as u32 {
            let next = (i + 1) % (SIDES as u32);
            let o0 = base + i * 2;
            let i0 = base + i * 2 + 1;
            let o1 = base + next * 2;
            let i1 = base + next * 2 + 1;
            self.mesh.add_triangle(o0, o1, i1);
            self.mesh.add_triangle(o0, i1, i0);
        }
    }

    pub(super) fn push_diamond(&mut self, center: Pos2, radius: f32, color: Color32) {
        if radius <= 0.1 || color.a() == 0 {
            return;
        }
        let base = self.mesh.vertices.len() as u32;
        self.mesh
            .colored_vertex(pos2(center.x, center.y - radius), color);
        self.mesh
            .colored_vertex(pos2(center.x + radius, center.y), color);
        self.mesh
            .colored_vertex(pos2(center.x, center.y + radius), color);
        self.mesh
            .colored_vertex(pos2(center.x - radius, center.y), color);
        self.mesh.add_triangle(base, base + 1, base + 2);
        self.mesh.add_triangle(base, base + 2, base + 3);
    }

    pub(super) fn flush(self, painter: &Painter) {
        if !self.mesh.indices.is_empty() {
            painter.add(Shape::mesh(self.mesh));
        }
    }
}

/// Batch dense rows of one-frame keys while preserving the shape of each style.
pub(super) fn paint_span_batched(
    batch: &mut RowMesh,
    painter: &Painter,
    cells: Rect,
    fill: Color32,
    edge: Color32,
    hold_end: bool,
) {
    match style() {
        TimelineStyle::Modern => {
            let Some(span) = ModernSpan::new(cells, fill, edge, hold_end) else {
                return;
            };
            if span.size.x <= 14.0 || span.round == 0.0 {
                batch.push_modern_cell(painter.ctx(), cells.min, span);
            } else {
                span.paint(painter.ctx(), cells.min, |shape| {
                    painter.add(shape);
                });
            }
        }
        TimelineStyle::ClassicFlash => {
            let block = Rect::from_min_max(
                pos2(cells.left(), cells.top() + 0.5),
                pos2(cells.right(), cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            batch.push_rect(block, fill);
            batch.push_rect_stroke(block, 1.0, edge);
            if hold_end && block.width() > 10.0 && block.height() > 10.0 {
                let h = (block.height() * 0.52).clamp(6.0, 10.0);
                let w = 4.5_f32;
                let glyph = Rect::from_center_size(
                    pos2(block.right() - 4.5, block.bottom() - h * 0.5 - 2.0),
                    vec2(w, h),
                );
                batch.push_rect(glyph, mix(fill, Color32::WHITE, 0.7));
                batch.push_rect_stroke(glyph, 1.0, edge);
            }
        }
        TimelineStyle::StudioBars => {
            let inset_y = (cells.height() * 0.16).clamp(1.5, 4.0);
            let block = Rect::from_min_max(
                pos2(cells.left() + 1.0, cells.top() + inset_y),
                pos2(cells.right() - 1.0, cells.bottom() - inset_y),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            if block.width() <= 14.0 {
                batch.push_rect(block, fill);
                batch.push_rect_stroke(block, 1.0, edge.gamma_multiply(0.75));
            } else {
                paint_span(painter, cells, fill, edge, hold_end);
            }
        }
        TimelineStyle::CelSheet => {
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 0.5),
                pos2(cells.right() - 0.5, cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            batch.push_rect(block, fill);
            batch.push_rect(
                Rect::from_min_max(block.left_top(), pos2(block.right(), block.top() + 1.5)),
                Color32::from_white_alpha(38),
            );
            batch.push_rect_stroke(block, 1.0, edge);
            if block.width() > 5.0 {
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.left() + 1.5, block.top() + 1.5),
                        pos2(block.left() + 2.5, block.bottom() - 1.5),
                    ),
                    edge.gamma_multiply(0.35),
                );
            }
            if hold_end && block.width() > 9.0 && block.height() > 8.0 {
                let rx = block.right() - 3.5;
                let t = block.top() + 3.0;
                let b = block.bottom() - 3.0;
                batch.push_rect(
                    Rect::from_min_max(pos2(rx - 0.5, t), pos2(rx + 0.5, b)),
                    edge,
                );
                batch.push_rect(
                    Rect::from_min_max(pos2(rx - 3.0, t), pos2(rx + 0.5, t + 1.0)),
                    edge,
                );
                batch.push_rect(
                    Rect::from_min_max(pos2(rx - 3.0, b - 1.0), pos2(rx + 0.5, b)),
                    edge,
                );
            }
        }
        TimelineStyle::Filmstrip => {
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 1.0),
                pos2(cells.right() - 0.5, cells.bottom() - 1.0),
            );
            if block.width() <= 0.5 || block.height() <= 2.0 {
                return;
            }
            batch.push_rect(block, mix(fill, Color32::BLACK, 0.14));
            let mid_inset = (block.height() * 0.22).clamp(2.0, 4.5);
            if block.height() > mid_inset * 2.0 + 1.0 {
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.left() + 1.0, block.top() + mid_inset),
                        pos2(block.right() - 1.0, block.bottom() - mid_inset),
                    ),
                    mix(fill, Color32::WHITE, 0.08),
                );
            }
            batch.push_rect_stroke(block, 1.0, edge);
            if block.width() > 6.0 && block.height() >= 10.0 {
                let hole = mix(edge, Color32::BLACK, 0.45);
                let mut sx = block.left() + 2.5;
                while sx + 2.5 <= block.right() - 1.5 {
                    batch.push_rect(
                        Rect::from_min_size(pos2(sx, block.top() + 1.2), vec2(2.4, 1.5)),
                        hole,
                    );
                    batch.push_rect(
                        Rect::from_min_size(pos2(sx, block.bottom() - 2.7), vec2(2.4, 1.5)),
                        hole,
                    );
                    sx += 6.5;
                }
            }
            if hold_end && block.width() > 10.0 {
                let rx = block.right() - 3.0;
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(rx - 0.5, block.top() + 3.0),
                        pos2(rx + 0.5, block.bottom() - 3.0),
                    ),
                    edge,
                );
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(rx - 3.0, block.top() + 3.0),
                        pos2(rx - 2.0, block.bottom() - 3.0),
                    ),
                    edge.gamma_multiply(0.65),
                );
            }
        }
        TimelineStyle::BlenderDope => {
            let rail_h = (cells.height() * 0.34).clamp(4.0, 7.0);
            let cy = cells.center().y;
            let block = Rect::from_min_max(
                pos2(cells.left() + 1.0, cy - rail_h * 0.5),
                pos2(cells.right() - 1.0, cy + rail_h * 0.5),
            );
            if block.width() <= 0.5 {
                return;
            }
            batch.push_rect(block, fill.gamma_multiply(0.75));
            batch.push_rect(
                Rect::from_min_max(block.left_top(), pos2(block.right(), block.top() + 1.0)),
                edge.gamma_multiply(0.6),
            );
            batch.push_rect(
                Rect::from_min_max(
                    pos2(block.left(), block.bottom() - 1.0),
                    block.right_bottom(),
                ),
                edge.gamma_multiply(0.6),
            );
            if hold_end && block.width() > 6.0 {
                let tick_h = (cells.height() * 0.62).clamp(6.0, 12.0);
                batch.push_rect(
                    Rect::from_center_size(pos2(block.right() - 1.0, cy), vec2(1.5, tick_h)),
                    edge,
                );
            }
        }
        TimelineStyle::RetroMX => {
            let block = Rect::from_min_max(
                pos2(cells.left(), cells.top() + 0.5),
                pos2(cells.right(), cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            batch.push_rect(block, fill);
            // 3D classic MX bevel inside each frame block.
            if block.width() > 3.0 && block.height() > 3.0 {
                let hi = Color32::from_white_alpha(95);
                let lo = Color32::from_black_alpha(70);
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.left() + 1.0, block.top() + 1.0),
                        pos2(block.right() - 1.0, block.top() + 2.0),
                    ),
                    hi,
                );
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.left() + 1.0, block.top() + 1.0),
                        pos2(block.left() + 2.0, block.bottom() - 1.0),
                    ),
                    hi,
                );
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.left() + 1.0, block.bottom() - 2.0),
                        pos2(block.right() - 1.0, block.bottom() - 1.0),
                    ),
                    lo,
                );
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.right() - 2.0, block.top() + 1.0),
                        pos2(block.right() - 1.0, block.bottom() - 1.0),
                    ),
                    lo,
                );
            }
            batch.push_rect_stroke(block, 1.0, edge);
            if hold_end && block.width() > 10.0 && block.height() > 10.0 {
                let h = (block.height() * 0.5).clamp(6.0, 9.5);
                let glyph = Rect::from_center_size(
                    pos2(block.right() - 5.0, block.bottom() - h * 0.5 - 2.5),
                    vec2(4.5, h),
                );
                batch.push_rect(glyph, mix(fill, Color32::WHITE, 0.78));
                batch.push_rect_stroke(glyph, 1.0, edge);
            }
        }
        TimelineStyle::NeonWire => {
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 1.0),
                pos2(cells.right() - 0.5, cells.bottom() - 1.0),
            );
            if block.width() <= 0.5 || block.height() <= 1.5 {
                return;
            }
            let rail = mix(fill, Color32::WHITE, 0.42);
            batch.push_rect(block, fill.gamma_multiply(0.32));
            batch.push_rect(
                Rect::from_min_max(block.left_top(), pos2(block.right(), block.top() + 2.0)),
                rail,
            );
            batch.push_rect_stroke(block, 1.0, edge.gamma_multiply(0.85));
            if hold_end && block.width() > 8.0 {
                batch.push_rect(
                    Rect::from_min_max(
                        pos2(block.right() - 2.5, block.top() + 2.0),
                        pos2(block.right() - 1.0, block.bottom() - 2.0),
                    ),
                    rail,
                );
            }
        }
    }
}

/// Batched version of [`paint_key`]: appends steady-state keyframe dots into
/// `batch` as one shared mesh; animated/playhead-ringed keys use [`paint_key`].
pub(super) fn paint_key_batched(batch: &mut RowMesh, painter: &Painter, key: &Key) {
    if key.age.is_some() || key.ring.is_some() {
        paint_key(painter, key);
        return;
    }
    let r = key.radius;
    if r <= 0.2 {
        return;
    }
    match style() {
        TimelineStyle::Modern => {
            batch.push_disc(key.center, r + 0.9, key.rim);
            if key.blank {
                batch.push_disc(key.center, r, key.hole);
                batch.push_ring(key.center, r + 0.1, (r - 1.2).max(0.2), key.color);
            } else {
                batch.push_disc(key.center, r, key.color);
                if key_look().shine {
                    batch.push_disc(
                        key.center + vec2(-r * 0.3, -r * 0.32),
                        r * 0.36,
                        Color32::from_white_alpha(90),
                    );
                }
            }
        }
        TimelineStyle::ClassicFlash => {
            let c = key.center + vec2(0.0, 1.5);
            let r = (r * 0.95).max(2.6);
            if key.blank {
                batch.push_disc(c, r, key.hole);
                batch.push_ring(c, r + 0.6, (r - 0.65).max(0.2), key.color);
            } else {
                batch.push_disc(c, r + 0.5, key.rim);
                batch.push_disc(c, r, key.color);
            }
        }
        TimelineStyle::StudioBars => {
            let d = (r * 1.25).max(3.2);
            if key.blank {
                batch.push_diamond(key.center, d + 0.7, key.color);
                batch.push_diamond(key.center, (d - 0.7).max(0.4), key.hole);
            } else {
                batch.push_diamond(key.center, d + 0.5, key.rim);
                batch.push_diamond(key.center, d, key.color);
            }
        }
        TimelineStyle::CelSheet => {
            let side = (r * 1.85).max(5.0);
            let sq = Rect::from_center_size(key.center, vec2(side, side));
            if key.blank {
                batch.push_rect(sq, key.hole);
                batch.push_rect_stroke(sq, 1.25, key.color);
            } else {
                batch.push_rect(sq.expand(0.6), key.rim);
                batch.push_rect(sq, key.color);
                batch.push_rect(
                    Rect::from_min_max(sq.left_top(), pos2(sq.right(), sq.top() + 1.0)),
                    Color32::from_white_alpha(70),
                );
            }
        }
        TimelineStyle::Filmstrip => {
            let outer = (r * 1.1).max(3.0);
            batch.push_disc(key.center, outer + 0.6, key.rim);
            batch.push_ring(key.center, outer, (outer * 0.45).max(0.9), key.color);
            if key.blank {
                batch.push_disc(key.center, (outer * 0.45).max(0.9), key.hole);
            } else {
                batch.push_disc(
                    key.center,
                    (outer * 0.48).max(1.1),
                    mix(key.color, Color32::WHITE, 0.5),
                );
            }
        }
        TimelineStyle::BlenderDope => {
            let d = (r * 1.38).max(3.6);
            if key.blank {
                batch.push_diamond(key.center, d + 0.8, key.color);
                batch.push_diamond(key.center, (d - 0.8).max(0.5), key.hole);
            } else {
                batch.push_diamond(key.center, d + 0.7, key.rim);
                batch.push_diamond(key.center, d, key.color);
                batch.push_diamond(
                    key.center + vec2(0.0, -d * 0.34),
                    d * 0.32,
                    Color32::from_white_alpha(85),
                );
            }
        }
        TimelineStyle::RetroMX => {
            let c = key.center + vec2(0.0, 1.4);
            let r = (r * 0.96).max(2.7);
            if key.blank {
                batch.push_disc(c + vec2(0.7, 0.7), r + 0.3, Color32::from_black_alpha(65));
                batch.push_disc(c, r, key.hole);
                batch.push_ring(c, r + 0.6, (r - 0.65).max(0.2), key.color);
            } else {
                batch.push_disc(c + vec2(0.8, 0.8), r + 0.4, Color32::from_black_alpha(85));
                batch.push_disc(c, r + 0.5, key.rim);
                batch.push_disc(c, r, key.color);
            }
        }
        TimelineStyle::NeonWire => {
            let outer = (r * 1.25).max(3.4);
            batch.push_ring(
                key.center,
                outer,
                (outer - 1.1).max(0.5),
                key.color.gamma_multiply(0.9),
            );
            if key.blank {
                batch.push_disc(key.center, (outer - 1.1).max(0.4), key.hole);
                batch.push_rect(
                    Rect::from_center_size(key.center, vec2(outer * 1.3, 1.0)),
                    key.color.gamma_multiply(0.7),
                );
            } else {
                batch.push_disc(
                    key.center,
                    (outer * 0.48).max(1.3),
                    mix(key.color, Color32::WHITE, 0.42),
                );
            }
        }
    }
}

/// A left-to-right gradient over `rect`.
pub(super) fn sideways(rect: Rect, [left, right]: [Color32; 2]) -> Shape {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), left);
    mesh.colored_vertex(rect.right_top(), right);
    mesh.colored_vertex(rect.right_bottom(), right);
    mesh.colored_vertex(rect.left_bottom(), left);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    Shape::mesh(mesh)
}

/// One held stretch of frames: styled per `TimelineStyle`.
pub(super) fn paint_span(
    painter: &Painter,
    cells: Rect,
    fill: Color32,
    edge: Color32,
    hold_end: bool,
) {
    match style() {
        TimelineStyle::Modern => {
            if let Some(span) = ModernSpan::new(cells, fill, edge, hold_end) {
                span.paint(painter.ctx(), cells.min, |shape| {
                    painter.add(shape);
                });
            }
        }
        TimelineStyle::ClassicFlash => {
            // Classic Macromedia / Flash CS3-CS6 sharp rectangular cell block
            // with crisp 1px outer frame and tall hollow end-of-span box.
            let block = Rect::from_min_max(
                pos2(cells.left(), cells.top() + 0.5),
                pos2(cells.right(), cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            painter.rect_filled(block, 0.0, fill);
            painter.rect_stroke(block, 0.0, Stroke::new(1.0_f32, edge));
            if hold_end && block.width() > 10.0 && block.height() > 10.0 {
                let h = (block.height() * 0.52).clamp(6.0, 10.0);
                let w = 4.5_f32;
                let glyph = Rect::from_center_size(
                    pos2(block.right() - 4.5, block.bottom() - h * 0.5 - 2.0),
                    vec2(w, h),
                );
                painter.rect_filled(glyph, 0.0, mix(fill, Color32::WHITE, 0.7));
                painter.rect_stroke(glyph, 0.0, Stroke::new(1.0_f32, edge));
            }
        }
        TimelineStyle::StudioBars => {
            // Sleek centered track capsule bar.
            let inset_y = (cells.height() * 0.16).clamp(1.5, 4.0);
            let block = Rect::from_min_max(
                pos2(cells.left() + 1.0, cells.top() + inset_y),
                pos2(cells.right() - 1.0, cells.bottom() - inset_y),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            let round = (block.height() * 0.35).min(block.width() * 0.5);
            painter.rect_filled(block, round, fill);
            painter.rect_stroke(
                block,
                round,
                Stroke::new(1.0_f32, edge.gamma_multiply(0.75)),
            );
            if hold_end && block.width() > 11.0 {
                painter.line_segment(
                    [
                        pos2(block.right() - 4.0, block.top() + 2.5),
                        pos2(block.right() - 4.0, block.bottom() - 2.5),
                    ],
                    Stroke::new(1.5_f32, edge),
                );
            }
        }
        TimelineStyle::CelSheet => {
            // Traditional X-sheet / cel exposure block with top highlight & bracket end.
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 0.5),
                pos2(cells.right() - 0.5, cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            painter.rect_filled(block, 1.0, fill);
            painter.line_segment(
                [
                    pos2(block.left() + 1.0, block.top() + 1.0),
                    pos2(block.right() - 1.0, block.top() + 1.0),
                ],
                Stroke::new(1.5_f32, Color32::from_white_alpha(38)),
            );
            painter.rect_stroke(block, 1.0, Stroke::new(1.0_f32, edge));
            if block.width() > 5.0 {
                painter.line_segment(
                    [
                        pos2(block.left() + 2.0, block.top() + 1.5),
                        pos2(block.left() + 2.0, block.bottom() - 1.5),
                    ],
                    Stroke::new(1.0_f32, edge.gamma_multiply(0.35)),
                );
            }
            if hold_end && block.width() > 9.0 && block.height() > 8.0 {
                let rx = block.right() - 3.5;
                let t = block.top() + 3.0;
                let b = block.bottom() - 3.0;
                let s = Stroke::new(1.2_f32, edge);
                painter.line_segment([pos2(rx, t), pos2(rx, b)], s);
                painter.line_segment([pos2(rx - 3.0, t), pos2(rx, t)], s);
                painter.line_segment([pos2(rx - 3.0, b), pos2(rx, b)], s);
            }
        }
        TimelineStyle::Filmstrip => {
            // 35mm cinema strip with sprocket holes along top and bottom borders.
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 1.0),
                pos2(cells.right() - 0.5, cells.bottom() - 1.0),
            );
            if block.width() <= 0.5 || block.height() <= 2.0 {
                return;
            }
            painter.rect_filled(block, 1.5, mix(fill, Color32::BLACK, 0.14));
            let mid_inset = (block.height() * 0.22).clamp(2.0, 4.5);
            if block.height() > mid_inset * 2.0 + 1.0 {
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(block.left() + 1.0, block.top() + mid_inset),
                        pos2(block.right() - 1.0, block.bottom() - mid_inset),
                    ),
                    0.5,
                    mix(fill, Color32::WHITE, 0.08),
                );
            }
            painter.rect_stroke(block, 1.5, Stroke::new(1.0_f32, edge));
            if block.width() > 6.0 && block.height() >= 10.0 {
                let hole = mix(edge, Color32::BLACK, 0.45);
                let mut sx = block.left() + 2.5;
                while sx + 2.5 <= block.right() - 1.5 {
                    painter.rect_filled(
                        Rect::from_min_size(pos2(sx, block.top() + 1.2), vec2(2.4, 1.5)),
                        0.5,
                        hole,
                    );
                    painter.rect_filled(
                        Rect::from_min_size(pos2(sx, block.bottom() - 2.7), vec2(2.4, 1.5)),
                        0.5,
                        hole,
                    );
                    sx += 6.5;
                }
            }
            if hold_end && block.width() > 10.0 {
                let rx = block.right() - 3.0;
                painter.line_segment(
                    [pos2(rx, block.top() + 3.0), pos2(rx, block.bottom() - 3.0)],
                    Stroke::new(1.2_f32, edge),
                );
                painter.line_segment(
                    [
                        pos2(rx - 2.5, block.top() + 3.0),
                        pos2(rx - 2.5, block.bottom() - 3.0),
                    ],
                    Stroke::new(1.0_f32, edge.gamma_multiply(0.65)),
                );
            }
        }
        TimelineStyle::BlenderDope => {
            // Minimalist centered duration rail so jewel keys stand out clearly.
            let rail_h = (cells.height() * 0.34).clamp(4.0, 7.0);
            let cy = cells.center().y;
            let block = Rect::from_min_max(
                pos2(cells.left() + 1.0, cy - rail_h * 0.5),
                pos2(cells.right() - 1.0, cy + rail_h * 0.5),
            );
            if block.width() <= 0.5 {
                return;
            }
            painter.rect_filled(block, 2.0, fill.gamma_multiply(0.75));
            painter.rect_stroke(block, 2.0, Stroke::new(1.0_f32, edge.gamma_multiply(0.6)));
            if hold_end && block.width() > 6.0 {
                let tick_h = (cells.height() * 0.62).clamp(6.0, 12.0);
                painter.line_segment(
                    [
                        pos2(block.right() - 1.0, cy - tick_h * 0.5),
                        pos2(block.right() - 1.0, cy + tick_h * 0.5),
                    ],
                    Stroke::new(1.5_f32, edge),
                );
            }
        }
        TimelineStyle::RetroMX => {
            // Macromedia MX 2004 chiselled 3D beveled cell with recessed end box.
            let block = Rect::from_min_max(
                pos2(cells.left(), cells.top() + 0.5),
                pos2(cells.right(), cells.bottom() - 0.5),
            );
            if block.width() <= 0.5 || block.height() <= 1.0 {
                return;
            }
            painter.rect_filled(block, 0.0, fill);
            if block.width() > 3.0 && block.height() > 3.0 {
                let hi = Stroke::new(1.0_f32, Color32::from_white_alpha(95));
                let lo = Stroke::new(1.0_f32, Color32::from_black_alpha(70));
                let inner = block.shrink(1.0);
                painter.line_segment([inner.left_top(), inner.right_top()], hi);
                painter.line_segment([inner.left_top(), inner.left_bottom()], hi);
                painter.line_segment([inner.left_bottom(), inner.right_bottom()], lo);
                painter.line_segment([inner.right_top(), inner.right_bottom()], lo);
            }
            painter.rect_stroke(block, 0.0, Stroke::new(1.0_f32, edge));
            if hold_end && block.width() > 10.0 && block.height() > 10.0 {
                let h = (block.height() * 0.5).clamp(6.0, 9.5);
                let glyph = Rect::from_center_size(
                    pos2(block.right() - 5.0, block.bottom() - h * 0.5 - 2.5),
                    vec2(4.5, h),
                );
                painter.rect_filled(glyph, 0.0, mix(fill, Color32::WHITE, 0.78));
                painter.rect_stroke(glyph, 0.0, Stroke::new(1.0_f32, edge));
            }
        }
        TimelineStyle::NeonWire => {
            // High-contrast HUD wireframe block with glowing top accent rail.
            let block = Rect::from_min_max(
                pos2(cells.left() + 0.5, cells.top() + 1.0),
                pos2(cells.right() - 0.5, cells.bottom() - 1.0),
            );
            if block.width() <= 0.5 || block.height() <= 1.5 {
                return;
            }
            let rail = mix(fill, Color32::WHITE, 0.42);
            painter.rect_filled(block, 1.0, fill.gamma_multiply(0.32));
            painter.rect_filled(
                Rect::from_min_max(block.left_top(), pos2(block.right(), block.top() + 2.0)),
                0.0,
                rail,
            );
            painter.rect_stroke(block, 1.0, Stroke::new(1.0_f32, edge.gamma_multiply(0.85)));
            if hold_end && block.width() > 8.0 {
                painter.line_segment(
                    [
                        pos2(block.right() - 2.0, block.top() + 2.5),
                        pos2(block.right() - 2.0, block.bottom() - 2.5),
                    ],
                    Stroke::new(1.5_f32, rail),
                );
            }
        }
    }
}

/// A tween's arrow from one key to the next.
pub(super) fn paint_tween_arrow(
    painter: &Painter,
    (from_x, to_x): (f32, f32),
    y: f32,
    color: Color32,
    bead: Option<f32>,
) {
    if to_x <= from_x + 2.0 {
        return;
    }
    match style() {
        TimelineStyle::Modern => {
            let head = ((to_x - from_x) * 0.5).min(5.0);
            painter.line_segment(
                [pos2(from_x, y), pos2(to_x - head + 0.5, y)],
                Stroke::new(1.25_f32, color),
            );
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(to_x, y),
                    pos2(to_x - head, y - head * 0.62),
                    pos2(to_x - head, y + head * 0.62),
                ],
                color,
                Stroke::NONE,
            ));
            if let Some(x) = bead.filter(|x| *x >= from_x && *x <= to_x - head) {
                painter.circle_filled(pos2(x, y), 4.4, color.gamma_multiply(0.22));
                painter.circle_filled(pos2(x, y), 2.1, color);
            }
        }
        TimelineStyle::ClassicFlash | TimelineStyle::RetroMX => {
            // Bold classic Flash horizontal arrow shaft + sharp arrowhead.
            let head = ((to_x - from_x) * 0.5).min(6.0);
            painter.line_segment(
                [pos2(from_x, y), pos2(to_x - head + 0.5, y)],
                Stroke::new(1.75_f32, color),
            );
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(to_x, y),
                    pos2(to_x - head, y - head * 0.65),
                    pos2(to_x - head, y + head * 0.65),
                ],
                color,
                Stroke::NONE,
            ));
        }
        TimelineStyle::StudioBars => {
            let head = ((to_x - from_x) * 0.45).min(4.5);
            painter.line_segment(
                [pos2(from_x, y), pos2(to_x - head, y)],
                Stroke::new(1.5_f32, color),
            );
            painter.line_segment(
                [pos2(to_x - head, y - 3.0), pos2(to_x, y)],
                Stroke::new(1.5_f32, color),
            );
            painter.line_segment(
                [pos2(to_x - head, y + 3.0), pos2(to_x, y)],
                Stroke::new(1.5_f32, color),
            );
        }
        TimelineStyle::CelSheet => {
            // Dashed cel interpolation track ending in a twin chevron.
            let head = ((to_x - from_x) * 0.45).min(5.0);
            let shaft_end = (to_x - head - 2.0).max(from_x);
            let mut x = from_x;
            while x < shaft_end {
                let next = (x + 3.5).min(shaft_end);
                painter.line_segment([pos2(x, y), pos2(next, y)], Stroke::new(1.3_f32, color));
                x += 6.0;
            }
            for offset in [0.0_f32, 3.5] {
                let tip = to_x - offset;
                if tip - head >= from_x {
                    painter.line_segment(
                        [pos2(tip - head * 0.85, y - 2.8), pos2(tip, y)],
                        Stroke::new(1.3_f32, color),
                    );
                    painter.line_segment(
                        [pos2(tip - head * 0.85, y + 2.8), pos2(tip, y)],
                        Stroke::new(1.3_f32, color),
                    );
                }
            }
        }
        TimelineStyle::Filmstrip => {
            let head = ((to_x - from_x) * 0.45).min(5.0);
            painter.circle_filled(pos2(from_x + 1.5, y), 1.8, color);
            painter.line_segment(
                [pos2(from_x + 2.5, y), pos2(to_x - head + 0.5, y)],
                Stroke::new(1.35_f32, color),
            );
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(to_x, y),
                    pos2(to_x - head, y - head * 0.55),
                    pos2(to_x - head, y + head * 0.55),
                ],
                color,
                Stroke::NONE,
            ));
        }
        TimelineStyle::BlenderDope => {
            // Twin horizontal interpolation rails ending in a small wedge cap.
            let head = ((to_x - from_x) * 0.4).min(4.0);
            let end = (to_x - head).max(from_x);
            painter.line_segment(
                [pos2(from_x, y - 1.3), pos2(end, y - 1.3)],
                Stroke::new(1.0_f32, color),
            );
            painter.line_segment(
                [pos2(from_x, y + 1.3), pos2(end, y + 1.3)],
                Stroke::new(1.0_f32, color),
            );
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(to_x, y),
                    pos2(to_x - head, y - 2.6),
                    pos2(to_x - head, y + 2.6),
                ],
                color,
                Stroke::NONE,
            ));
        }
        TimelineStyle::NeonWire => {
            let head = ((to_x - from_x) * 0.48).min(5.5);
            painter.line_segment(
                [pos2(from_x, y), pos2(to_x - head + 0.5, y)],
                Stroke::new(3.5_f32, color.gamma_multiply(0.24)),
            );
            painter.line_segment(
                [pos2(from_x, y), pos2(to_x - head + 0.5, y)],
                Stroke::new(1.3_f32, mix(color, Color32::WHITE, 0.3)),
            );
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(to_x, y),
                    pos2(to_x - head, y - head * 0.52),
                    pos2(to_x - head, y + head * 0.52),
                ],
                mix(color, Color32::WHITE, 0.3),
                Stroke::NONE,
            ));
            if let Some(x) = bead.filter(|x| *x >= from_x && *x <= to_x - head) {
                painter.circle_filled(pos2(x, y), 4.6, color.gamma_multiply(0.28));
                painter.circle_filled(pos2(x, y), 2.0, mix(color, Color32::WHITE, 0.5));
            }
        }
    }
}

/// How a keyframe dot is drawn.
pub(super) struct Key {
    pub center: Pos2,
    pub radius: f32,
    /// A blank keyframe: a ring with the cell showing through.
    pub blank: bool,
    pub color: Color32,
    /// The dark rim that keeps it readable on any span colour.
    pub rim: Color32,
    /// What shows through a blank one.
    pub hole: Color32,
    /// Seconds since it appeared, while it is still popping in.
    pub age: Option<f32>,
    /// A ring round it: the playhead is on it.
    pub ring: Option<Color32>,
}

pub(super) fn paint_key(painter: &Painter, key: &Key) {
    let (scale, ripple) = match key.age {
        Some(age) => {
            let p = (age / POP_SECS).clamp(0.0, 1.0);
            let (c1, q) = (2.2_f32, p - 1.0);
            (1.0 + (c1 + 1.0) * q * q * q + c1 * q * q, Some(p))
        }
        None => (1.0, None),
    };
    let r = key.radius * scale.max(0.0);
    if let Some(p) = ripple {
        let fade = 1.0 - p;
        painter.circle_stroke(
            key.center,
            key.radius * (1.0 + 2.4 * p),
            Stroke::new(1.6 * fade, key.color.gamma_multiply(fade)),
        );
    }
    if let Some(ring) = key.ring {
        painter.circle_stroke(key.center, key.radius + 2.6, Stroke::new(1.3_f32, ring));
    }
    if r <= 0.2 {
        return;
    }
    match style() {
        TimelineStyle::Modern => {
            painter.circle_filled(key.center, r + 0.9, key.rim);
            if key.blank {
                painter.circle_filled(key.center, r, key.hole);
                painter.circle_stroke(key.center, r - 0.55, Stroke::new(1.3_f32, key.color));
            } else {
                painter.circle_filled(key.center, r, key.color);
                if key_look().shine {
                    painter.circle_filled(
                        key.center + vec2(-r * 0.3, -r * 0.32),
                        r * 0.36,
                        Color32::from_white_alpha(90),
                    );
                }
            }
        }
        TimelineStyle::ClassicFlash => {
            // Iconic Flash matte dot sitting slightly low in the frame cell.
            let c = key.center + vec2(0.0, 1.5);
            let r = (r * 0.95).max(2.6);
            if key.blank {
                painter.circle_filled(c, r, key.hole);
                painter.circle_stroke(c, r, Stroke::new(1.25_f32, key.color));
            } else {
                painter.circle_filled(c, r + 0.5, key.rim);
                painter.circle_filled(c, r, key.color);
            }
        }
        TimelineStyle::StudioBars => {
            // Crisp rotated diamond keyframe marker.
            let d = (r * 1.25).max(3.2);
            let diamond = vec![
                pos2(key.center.x, key.center.y - d),
                pos2(key.center.x + d, key.center.y),
                pos2(key.center.x, key.center.y + d),
                pos2(key.center.x - d, key.center.y),
            ];
            if key.blank {
                painter.add(Shape::convex_polygon(
                    diamond,
                    key.hole,
                    Stroke::new(1.4_f32, key.color),
                ));
            } else {
                painter.add(Shape::convex_polygon(
                    diamond,
                    key.color,
                    Stroke::new(1.0_f32, key.rim),
                ));
            }
        }
        TimelineStyle::CelSheet => {
            let side = (r * 1.85).max(5.0);
            let sq = Rect::from_center_size(key.center, vec2(side, side));
            if key.blank {
                painter.rect_filled(sq, 1.0, key.hole);
                painter.rect_stroke(sq, 1.0, Stroke::new(1.3_f32, key.color));
            } else {
                painter.rect_filled(sq.expand(0.6), 1.2, key.rim);
                painter.rect_filled(sq, 1.0, key.color);
                painter.line_segment(
                    [
                        pos2(sq.left() + 0.5, sq.top() + 0.8),
                        pos2(sq.right() - 0.5, sq.top() + 0.8),
                    ],
                    Stroke::new(1.0_f32, Color32::from_white_alpha(75)),
                );
            }
        }
        TimelineStyle::Filmstrip => {
            let outer = (r * 1.1).max(3.0);
            painter.circle_filled(key.center, outer + 0.6, key.rim);
            if key.blank {
                painter.circle_filled(key.center, outer, key.hole);
                painter.circle_stroke(key.center, outer - 0.5, Stroke::new(1.3_f32, key.color));
            } else {
                painter.circle_filled(key.center, outer, key.color);
                painter.circle_filled(
                    key.center,
                    (outer * 0.45).max(1.1),
                    mix(key.color, Color32::WHITE, 0.5),
                );
            }
        }
        TimelineStyle::BlenderDope => {
            let d = (r * 1.38).max(3.6);
            let diamond = vec![
                pos2(key.center.x, key.center.y - d),
                pos2(key.center.x + d, key.center.y),
                pos2(key.center.x, key.center.y + d),
                pos2(key.center.x - d, key.center.y),
            ];
            if key.blank {
                painter.add(Shape::convex_polygon(
                    diamond,
                    key.hole,
                    Stroke::new(1.5_f32, key.color),
                ));
            } else {
                painter.add(Shape::convex_polygon(
                    diamond,
                    key.color,
                    Stroke::new(1.1_f32, key.rim),
                ));
                let g = d * 0.34;
                let glint = vec![
                    pos2(key.center.x, key.center.y - d * 0.68),
                    pos2(key.center.x + g, key.center.y - d * 0.34),
                    pos2(key.center.x, key.center.y),
                    pos2(key.center.x - g, key.center.y - d * 0.34),
                ];
                painter.add(Shape::convex_polygon(
                    glint,
                    Color32::from_white_alpha(85),
                    Stroke::NONE,
                ));
            }
        }
        TimelineStyle::RetroMX => {
            let c = key.center + vec2(0.0, 1.4);
            let r = (r * 0.96).max(2.7);
            if key.blank {
                painter.circle_filled(c + vec2(0.7, 0.7), r + 0.3, Color32::from_black_alpha(65));
                painter.circle_filled(c, r, key.hole);
                painter.circle_stroke(c, r, Stroke::new(1.25_f32, key.color));
            } else {
                painter.circle_filled(c + vec2(0.8, 0.8), r + 0.4, Color32::from_black_alpha(85));
                painter.circle_filled(c, r + 0.5, key.rim);
                painter.circle_filled(c, r, key.color);
            }
        }
        TimelineStyle::NeonWire => {
            let outer = (r * 1.25).max(3.4);
            if key.blank {
                painter.circle_filled(key.center, outer, key.hole);
                painter.circle_stroke(key.center, outer, Stroke::new(1.2_f32, key.color));
                painter.line_segment(
                    [
                        pos2(key.center.x - outer * 0.65, key.center.y),
                        pos2(key.center.x + outer * 0.65, key.center.y),
                    ],
                    Stroke::new(1.0_f32, key.color.gamma_multiply(0.75)),
                );
            } else {
                painter.circle_stroke(
                    key.center,
                    outer,
                    Stroke::new(1.2_f32, key.color.gamma_multiply(0.9)),
                );
                painter.circle_filled(
                    key.center,
                    (outer * 0.48).max(1.3),
                    mix(key.color, Color32::WHITE, 0.45),
                );
            }
        }
    }
}

/// The playhead's head on the ruler: styled per `TimelineStyle`.
pub(super) fn paint_playhead_head(
    painter: &Painter,
    x: f32,
    ruler: Rect,
    label: String,
    color: Color32,
) {
    let ink = ink_on(color);
    let galley = painter.layout_no_wrap(label, FontId::proportional(10.0), ink);
    match style() {
        TimelineStyle::Modern => {
            let width = (galley.size().x + 9.0).max(15.0);
            let head = Rect::from_center_size(pos2(x, ruler.bottom() - 11.5), vec2(width, 14.0));
            painter.rect_filled(
                head.translate(vec2(0.0, 1.2)).expand(0.6),
                4.6,
                Color32::from_black_alpha(70),
            );
            painter.add(crate::ui::gradient_shape(
                painter.ctx(),
                head,
                4.0,
                [mix(color, Color32::WHITE, 0.2), color],
            ));
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(x - 4.0, head.bottom() - 0.5),
                    pos2(x + 4.0, head.bottom() - 0.5),
                    pos2(x, ruler.bottom()),
                ],
                color,
                Stroke::NONE,
            ));
            painter.galley(head.center() - galley.size() * 0.5, galley, ink);
        }
        TimelineStyle::ClassicFlash => {
            // Iconic Flash wide rectangular playhead box spanning the ruler height.
            let width = (galley.size().x + 7.0).max(11.0);
            let head = Rect::from_min_max(
                pos2(x - width * 0.5, ruler.top() + 2.0),
                pos2(x + width * 0.5, ruler.bottom() - 1.0),
            );
            painter.rect_filled(head, 0.0, color.gamma_multiply(0.88));
            painter.rect_stroke(
                head,
                0.0,
                Stroke::new(1.0_f32, mix(color, Color32::BLACK, 0.45)),
            );
            painter.line_segment(
                [
                    pos2(head.left() + 1.0, head.top() + 1.0),
                    pos2(head.right() - 1.0, head.top() + 1.0),
                ],
                Stroke::new(1.0_f32, Color32::from_white_alpha(90)),
            );
            painter.galley(head.center() - galley.size() * 0.5, galley, ink);
        }
        TimelineStyle::StudioBars => {
            // Compact crisp dark-rimmed shield pill.
            let width = (galley.size().x + 10.0).max(18.0);
            let head = Rect::from_center_size(pos2(x, ruler.bottom() - 10.0), vec2(width, 15.0));
            painter.rect_filled(head, 2.0, color);
            painter.rect_stroke(
                head,
                2.0,
                Stroke::new(1.0_f32, mix(color, Color32::BLACK, 0.35)),
            );
            painter.galley(head.center() - galley.size() * 0.5, galley, ink);
        }
        TimelineStyle::CelSheet => {
            // Traditional animation film-gate pennant pointing to the frame.
            let half_w = ((galley.size().x + 10.0) * 0.5).max(9.0);
            let top = ruler.top() + 2.0;
            let shoulder = ruler.bottom() - 5.0;
            let poly = vec![
                pos2(x - half_w, top),
                pos2(x + half_w, top),
                pos2(x + half_w, shoulder),
                pos2(x, ruler.bottom()),
                pos2(x - half_w, shoulder),
            ];
            painter.add(Shape::convex_polygon(
                poly,
                color,
                Stroke::new(1.0_f32, mix(color, Color32::BLACK, 0.4)),
            ));
            painter.line_segment(
                [
                    pos2(x - half_w + 1.5, top + 1.0),
                    pos2(x + half_w - 1.5, top + 1.0),
                ],
                Stroke::new(1.0_f32, Color32::from_white_alpha(85)),
            );
            painter.galley(
                pos2(
                    x - galley.size().x * 0.5,
                    (top + shoulder) * 0.5 - galley.size().y * 0.5,
                ),
                galley,
                ink,
            );
        }
        TimelineStyle::Filmstrip => {
            // NLE trapezoidal home-plate playhead shield.
            let half_w = ((galley.size().x + 12.0) * 0.5).max(10.0);
            let top = ruler.top() + 2.5;
            let mid = ruler.bottom() - 6.0;
            let poly = vec![
                pos2(x - half_w, top),
                pos2(x + half_w, top),
                pos2(x + half_w * 0.78, mid),
                pos2(x, ruler.bottom()),
                pos2(x - half_w * 0.78, mid),
            ];
            painter.add(Shape::convex_polygon(
                poly,
                color,
                Stroke::new(1.0_f32, mix(color, Color32::BLACK, 0.45)),
            ));
            painter.galley(
                pos2(
                    x - galley.size().x * 0.5,
                    (top + mid) * 0.5 - galley.size().y * 0.5,
                ),
                galley,
                ink,
            );
        }
        TimelineStyle::BlenderDope => {
            // Flush wide rounded frame-counter pill seated on the ruler baseline.
            let width = (galley.size().x + 12.0).max(22.0);
            let head = Rect::from_min_max(
                pos2(x - width * 0.5, ruler.bottom() - 16.0),
                pos2(x + width * 0.5, ruler.bottom() - 0.5),
            );
            painter.rect_filled(head, 5.0, color);
            painter.rect_stroke(
                head,
                5.0,
                Stroke::new(1.0_f32, mix(color, Color32::WHITE, 0.25)),
            );
            painter.galley(head.center() - galley.size() * 0.5, galley, ink);
        }
        TimelineStyle::RetroMX => {
            // Classic Macromedia MX 3D chiselled playhead box.
            let width = (galley.size().x + 8.0).max(13.0);
            let head = Rect::from_min_max(
                pos2(x - width * 0.5, ruler.top() + 1.5),
                pos2(x + width * 0.5, ruler.bottom() - 1.0),
            );
            painter.rect_filled(head, 0.0, color);
            let hi = Stroke::new(1.0_f32, Color32::from_white_alpha(150));
            let lo = Stroke::new(1.0_f32, Color32::from_black_alpha(130));
            painter.line_segment([head.left_top(), head.right_top()], hi);
            painter.line_segment([head.left_top(), head.left_bottom()], hi);
            painter.line_segment([head.left_bottom(), head.right_bottom()], lo);
            painter.line_segment([head.right_top(), head.right_bottom()], lo);
            painter.galley(head.center() - galley.size() * 0.5, galley, ink);
        }
        TimelineStyle::NeonWire => {
            // Sharp HUD bracketed cap with luminous top rail and laser tip.
            let width = (galley.size().x + 10.0).max(18.0);
            let head = Rect::from_center_size(pos2(x, ruler.bottom() - 11.0), vec2(width, 13.5));
            let rail = mix(color, Color32::WHITE, 0.45);
            painter.rect_filled(head, 1.0, mix(color, Color32::BLACK, 0.45));
            painter.rect_filled(
                Rect::from_min_max(head.left_top(), pos2(head.right(), head.top() + 2.0)),
                0.0,
                rail,
            );
            painter.rect_stroke(head, 1.0, Stroke::new(1.0_f32, color));
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(x - 3.5, head.bottom()),
                    pos2(x + 3.5, head.bottom()),
                    pos2(x, ruler.bottom()),
                ],
                rail,
                Stroke::NONE,
            ));
            painter.galley(
                head.center() - galley.size() * 0.5,
                galley,
                Color32::from_gray(248),
            );
        }
    }
}

/// The frame under the pointer, on the ruler: an outlined tab that says
/// which frame a click there would go to.
pub(super) fn paint_ghost_head(
    painter: &Painter,
    x: f32,
    ruler: Rect,
    label: String,
    (fill, line, ink): (Color32, Color32, Color32),
    shown: f32,
) {
    if shown <= 0.01 {
        return;
    }
    let galley =
        painter.layout_no_wrap(label, FontId::proportional(10.0), ink.gamma_multiply(shown));
    let width = (galley.size().x + 9.0).max(15.0);
    let head = Rect::from_center_size(pos2(x, ruler.bottom() - 11.5), vec2(width, 14.0));
    let rounding = match style() {
        TimelineStyle::Modern => 4.0,
        TimelineStyle::BlenderDope => 5.0,
        TimelineStyle::ClassicFlash | TimelineStyle::RetroMX => 0.0,
        TimelineStyle::StudioBars | TimelineStyle::Filmstrip => 2.0,
        TimelineStyle::CelSheet | TimelineStyle::NeonWire => 1.0,
    };
    painter.line_segment(
        [pos2(x, head.bottom()), pos2(x, ruler.bottom())],
        Stroke::new(1.0_f32, line.gamma_multiply(shown)),
    );
    painter.rect_filled(head, rounding, fill.gamma_multiply(shown));
    painter.rect_stroke(
        head,
        rounding,
        Stroke::new(1.0_f32, line.gamma_multiply(shown)),
    );
    painter.galley(
        head.center() - galley.size() * 0.5,
        galley,
        ink.gamma_multiply(shown),
    );
}

/// The playhead's line down through the rows.
pub(super) fn paint_playhead_line(
    painter: &Painter,
    x: f32,
    (top, bottom): (f32, f32),
    color: Color32,
    trail: Option<f32>,
) {
    match style() {
        TimelineStyle::Modern => {
            if let Some(width) = trail.filter(|width| *width > 1.0) {
                painter.add(sideways(
                    Rect::from_min_max(pos2(x - width, top), pos2(x, bottom)),
                    [Color32::TRANSPARENT, color.gamma_multiply(0.16)],
                ));
            }
            painter.line_segment(
                [pos2(x, top), pos2(x, bottom)],
                Stroke::new(5.0_f32, color.gamma_multiply(0.16)),
            );
            painter.line_segment([pos2(x, top), pos2(x, bottom)], Stroke::new(1.5_f32, color));
        }
        TimelineStyle::ClassicFlash | TimelineStyle::RetroMX => {
            // Crisp 1px vertical hairline — classic Flash precision.
            let x = x.round() + 0.5;
            painter.line_segment([pos2(x, top), pos2(x, bottom)], Stroke::new(1.0_f32, color));
        }
        TimelineStyle::StudioBars | TimelineStyle::CelSheet => {
            let x = x.round() + 0.5;
            painter.line_segment([pos2(x, top), pos2(x, bottom)], Stroke::new(1.5_f32, color));
        }
        TimelineStyle::Filmstrip => {
            let x = x.round() + 0.5;
            painter.line_segment(
                [pos2(x, top), pos2(x, bottom)],
                Stroke::new(3.5_f32, Color32::from_black_alpha(75)),
            );
            painter.line_segment([pos2(x, top), pos2(x, bottom)], Stroke::new(1.5_f32, color));
        }
        TimelineStyle::BlenderDope => {
            let x = x.round();
            painter.line_segment([pos2(x, top), pos2(x, bottom)], Stroke::new(2.0_f32, color));
        }
        TimelineStyle::NeonWire => {
            if let Some(width) = trail.filter(|width| *width > 1.0) {
                painter.add(sideways(
                    Rect::from_min_max(pos2(x - width, top), pos2(x, bottom)),
                    [Color32::TRANSPARENT, color.gamma_multiply(0.24)],
                ));
            }
            painter.line_segment(
                [pos2(x, top), pos2(x, bottom)],
                Stroke::new(6.0_f32, color.gamma_multiply(0.22)),
            );
            painter.line_segment(
                [pos2(x, top), pos2(x, bottom)],
                Stroke::new(1.5_f32, mix(color, Color32::WHITE, 0.35)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_frame_keys_keep_modern_corners_and_share_one_row_mesh() {
        let ctx = Context::default();
        let settings = crate::settings::Settings::default();
        settings.theme.apply(&ctx);
        set_style(settings.theme.timeline_style);
        let original = key_look();
        let render = |round: f32, width: f32| {
            set_key_look(KeyLook { round, ..original });
            let mut batch = RowMesh::default();
            let output = ctx.run(Default::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                for i in 0..3 {
                    let cells = Rect::from_min_size(pos2(i as f32 * width, 0.0), vec2(width, 24.0));
                    paint_span_batched(
                        &mut batch,
                        &painter,
                        cells,
                        if i == 2 { Color32::BLUE } else { Color32::GRAY },
                        Color32::BLACK,
                        false,
                    );
                }
            });
            assert!(output.shapes.is_empty(), "single keys should stay batched");
            let mesh = batch.mesh;
            assert!(mesh.is_valid() && !mesh.is_empty());
            assert!(mesh
                .vertices
                .iter()
                .any(|v| v.pos.x > 2.0 * width && v.color.b() > v.color.r()));
            mesh
        };
        for width in [4.0, 9.0, 12.0, 15.0] {
            let rounded = render(settings.timeline_key_round, width);
            let square = render(0.0, width);
            let pill = render(16.0, width);
            assert_ne!(rounded.vertices, square.vertices);
            assert_eq!(pill, render((width - 1.0) * 0.5, width));
            if width == 12.0 {
                let in_corner = |mesh: &Mesh| {
                    mesh.vertices
                        .iter()
                        .any(|v| v.color.a() > 0 && v.pos.x <= 1.0 && v.pos.y <= 1.0)
                };
                assert!(in_corner(&square));
                assert!(!in_corner(&rounded));
            }
        }
        set_key_look(original);
    }

    #[test]
    fn mixing_reaches_both_ends() {
        let a = Color32::from_rgb(10, 20, 30);
        let b = Color32::from_rgb(210, 220, 230);
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color32::from_rgb(110, 120, 130));
    }

    #[test]
    fn ink_reads_on_light_and_dark() {
        assert_eq!(ink_on(Color32::WHITE), Color32::from_gray(22));
        assert_eq!(
            ink_on(Color32::from_rgb(200, 40, 40)),
            Color32::from_gray(250)
        );
    }

    #[test]
    fn a_glide_settles_on_its_target_and_new_keys_pop() {
        let ctx = Context::default();
        let id = Id::new("glide-test");
        let mut value = 0.0;
        let mut pops = Vec::new();
        for frame in 0..90 {
            let mut input = egui::RawInput {
                time: Some(f64::from(frame) / 60.0),
                ..Default::default()
            };
            input.predicted_dt = 1.0 / 60.0;
            let _ = ctx.run(input, |ctx| {
                set_motion(true);
                let target = if frame == 0 { 0.0 } else { 10.0 };
                value = glide(ctx, id, target, 0.2);
                let keys: &[u16] = if frame < 3 { &[0] } else { &[0, 5] };
                let ages = key_pops(ctx, id, keys);
                if frame == 3 {
                    pops = ages;
                }
            });
        }
        assert_eq!(value, 10.0);
        assert_eq!(pops.len(), 1);
        assert_eq!(pops[0].0, 5);
    }

    #[test]
    fn rows_a_folder_closes_over_shrink_where_they_were() {
        set_motion(true);
        let ctx = Context::default();
        let id = Id::new("rows");
        let (rows, _) = with_leaving(&ctx, id, &[1, 2, 3, 4], |_| true, 0.24, 64);
        assert_eq!(rows, vec![1, 2, 3, 4]);
        let (rows, closing) = with_leaving(&ctx, id, &[1, 4], |_| true, 0.24, 64);
        assert_eq!(rows, vec![1, 2, 3, 4], "still in their places");
        assert_eq!(closing.len(), 2);
        // A deleted row just goes.
        let (rows, _) = with_leaving(&ctx, id, &[1], |row| row != 4, 0.24, 64);
        assert_eq!(rows, vec![1, 2, 3]);
    }

    #[test]
    fn all_timeline_styles_paint_spans_keys_arrows_and_playheads_cleanly() {
        let ctx = Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let cells = Rect::from_min_size(pos2(10.0, 40.0), vec2(60.0, 20.0));
                let narrow = Rect::from_min_size(pos2(80.0, 40.0), vec2(9.0, 20.0));
                let ruler = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 22.0));
                for variant in TimelineStyle::ALL {
                    set_style(variant);
                    let mut batch = RowMesh::default();
                    paint_span_batched(
                        &mut batch,
                        painter,
                        narrow,
                        Color32::GRAY,
                        Color32::DARK_GRAY,
                        true,
                    );
                    paint_span(painter, cells, Color32::GRAY, Color32::DARK_GRAY, true);
                    for blank in [false, true] {
                        let key = Key {
                            center: pos2(20.0, 50.0),
                            radius: 3.5,
                            blank,
                            color: Color32::WHITE,
                            rim: Color32::BLACK,
                            hole: Color32::DARK_GRAY,
                            age: None,
                            ring: None,
                        };
                        paint_key_batched(&mut batch, painter, &key);
                        paint_key(painter, &key);
                    }
                    batch.flush(painter);
                    paint_tween_arrow(painter, (20.0, 70.0), 50.0, Color32::LIGHT_BLUE, Some(45.0));
                    paint_playhead_head(painter, 40.0, ruler, "12".into(), Color32::RED);
                    paint_ghost_head(
                        painter,
                        60.0,
                        ruler,
                        "18".into(),
                        (Color32::DARK_GRAY, Color32::GRAY, Color32::WHITE),
                        0.8,
                    );
                    paint_playhead_line(painter, 40.0, (22.0, 100.0), Color32::RED, Some(8.0));
                }
            });
        });
    }
}
