//! Decorations in the editor's pasteboard, in screen points. Nothing here
//! participates in the project renderer, navigation or picking.
use super::Chrome;
use crate::settings::StageStyle;
use egui::{pos2, vec2, Align2, Color32, FontId, Mesh, Painter, Rect, Shape, Stroke};

impl Chrome {
    pub(crate) fn pasteboard(
        self,
        painter: &Painter,
        canvas: Rect,
        paper: Rect,
        base: Option<Color32>,
        scale: f32,
    ) {
        let clip = canvas.intersect(painter.clip_rect());
        if !clip.is_positive() || paper.contains_rect(clip) {
            return;
        }
        let style = self.stage_style;
        if !matches!(
            style,
            StageStyle::DotMatrix
                | StageStyle::PixelGrid
                | StageStyle::Rulers
                | StageStyle::DraftingGrid
        ) {
            return;
        }
        let bg = base.unwrap_or(self.deep_flat);
        let dark = u16::from(bg.r()) + u16::from(bg.g()) + u16::from(bg.b()) < 384;
        let ink = if dark { Color32::WHITE } else { Color32::BLACK };
        // Clip to the four exposed strips. This also keeps the pattern out of
        // projects with a translucent stage background and makes zoom cheap.
        let mut top = clip;
        top.max.y = paper.top().min(clip.bottom());
        let mut bottom = clip;
        bottom.min.y = paper.bottom().max(clip.top());
        let mut left = clip;
        left.min.y = paper.top().max(clip.top());
        left.max.y = paper.bottom().min(clip.bottom());
        let mut right = left;
        left.max.x = paper.left().min(clip.right());
        right.min.x = paper.right().max(clip.left());

        for strip in [top, bottom, left, right] {
            if !strip.is_positive() {
                continue;
            }
            let p = painter.with_clip_rect(strip);
            pattern(&p, paper, style, scale, ink);
        }
    }
}

fn pattern(p: &Painter, paper: Rect, style: StageStyle, scale: f32, ink: Color32) {
    let area = p.clip_rect();
    let (step, major) = match style {
        StageStyle::DotMatrix => (20.0, 1),
        StageStyle::PixelGrid => (16.0, 1),
        StageStyle::Rulers => ruler_ticks(scale),
        _ => (24.0, 4),
    };
    // Start at the first visible cell, anchored to the paper even after pan.
    let x0 = ((area.left() - paper.left()) / step).floor() as i32;
    let y0 = ((area.top() - paper.top()) / step).floor() as i32;
    let xs = x0..=x0.saturating_add((area.width() / step).ceil() as i32 + 1);
    let ys = y0..=y0.saturating_add((area.height() / step).ceil() as i32 + 1);
    let at_x = |x: i32| paper.left() + x as f32 * step;
    let at_y = |y: i32| paper.top() + y as f32 * step;
    if matches!(style, StageStyle::Rulers | StageStyle::DraftingGrid) {
        let stroke = |i| {
            Stroke::new(
                1.0_f32,
                ink.gamma_multiply(if i % major == 0 { 0.14 } else { 0.065 }),
            )
        };
        for x in xs {
            p.vline(at_x(x).floor() + 0.5, area.y_range(), stroke(x));
        }
        for y in ys {
            p.hline(area.x_range(), at_y(y).floor() + 0.5, stroke(y));
        }
        return;
    }
    let mut mesh = Mesh::default();
    let dot = style == StageStyle::DotMatrix;
    let color = ink.gamma_multiply(if dot { 0.19 } else { 0.074 });
    for y in ys {
        for x in xs.clone() {
            let at = pos2(at_x(x), at_y(y));
            if dot {
                mesh.add_colored_rect(Rect::from_center_size(at, vec2(1.6, 1.6)), color);
            } else if (x ^ y) & 1 == 0 {
                mesh.add_colored_rect(Rect::from_min_size(at, vec2(step, step)), color);
            }
        }
    }
    if !mesh.is_empty() {
        p.add(Shape::mesh(mesh));
    }
}

// Choose a 1/2/5 multiple with enough room for a numeric label.
fn ruler_ticks(scale: f32) -> (f32, i32) {
    let minimum = (52.0 / scale).max(1.0);
    let decade = 10.0_f32.powf(minimum.log10().floor());
    let factor = minimum / decade;
    let major = decade
        * if factor <= 1.0 {
            1.0
        } else if factor <= 2.0 {
            2.0
        } else if factor <= 5.0 {
            5.0
        } else {
            10.0
        };
    let subdivisions = if major >= 5.0 { 5 } else { major as i32 };
    (major * scale / subdivisions as f32, subdivisions)
}

pub(crate) fn rulers(p: &Painter, paper: Rect, scale: f32, ch: Chrome) {
    if scale <= 0.0 || !scale.is_finite() {
        return;
    }
    let (step, subdivisions) = ruler_ticks(scale);
    for horizontal in [true, false] {
        let (axis, cross, span, clip) = if horizontal {
            (
                paper.left(),
                paper.top(),
                paper.width(),
                p.clip_rect().x_range(),
            )
        } else {
            (
                paper.top(),
                paper.left(),
                paper.height(),
                p.clip_rect().y_range(),
            )
        };
        let point = |a, b| if horizontal { pos2(a, b) } else { pos2(b, a) };
        let depth = if horizontal { 19.0 } else { 39.0 };
        let strip = Rect::from_min_max(
            point(axis, cross - depth - 2.0),
            point(axis + span, cross - 2.0),
        );
        if !strip.intersects(p.clip_rect()) {
            continue;
        }
        let p = p.with_clip_rect(strip);
        p.rect_filled(strip, 0.0, ch.deep_flat.gamma_multiply(0.93));
        let start = ((clip.min - axis).max(0.0) / step).ceil() as i32;
        let end = ((clip.max - axis).min(span) / step).floor() as i32;
        for i in start..=end {
            let a = axis + i as f32 * step;
            let full = i % subdivisions == 0;
            let tick = if full { 6.0 } else { 3.0 };
            p.line_segment(
                [point(a, cross - 2.0), point(a, cross - 2.0 - tick)],
                Stroke::new(
                    1.0_f32,
                    ch.text.gamma_multiply(if full { 0.9 } else { 0.45 }),
                ),
            );
            if full {
                let label = format!("{:.0}", i as f32 * step / scale);
                let (at, align) = if horizontal {
                    (point(a + 2.0, cross - 7.0), Align2::LEFT_BOTTOM)
                } else {
                    (point(a + 1.0, cross - 9.0), Align2::RIGHT_TOP)
                };
                if axis + span - a
                    > if horizontal {
                        label.len() as f32 * 6.0
                    } else {
                        12.0
                    }
                {
                    p.text(at, align, label, FontId::monospace(9.5), ch.text);
                }
            }
        }
    }
}

pub(crate) fn pixel_corners(p: &Painter, paper: Rect, ink: Color32, size: f32) {
    for (corner, dx, dy) in [
        (paper.left_top(), -1., -1.),
        (paper.right_top(), 1., -1.),
        (paper.left_bottom(), -1., 1.),
        (paper.right_bottom(), 1., 1.),
    ] {
        for (x, y) in [(0., 2.), (1., 2.), (2., 1.), (2., 0.)] {
            p.rect_filled(
                Rect::from_center_size(
                    corner + vec2(dx * (x + 0.5), dy * (y + 0.5)) * size,
                    vec2(size, size),
                ),
                0.0,
                ink,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Theme;

    #[test]
    fn ruler_ticks_are_in_stage_pixels_and_keep_labels_apart() {
        for scale in [0.05, 0.375, 0.9, 1.0, 2.0, 16.0, 32.0, 100.0] {
            let (step, subdivisions) = ruler_ticks(scale);
            let pixels = step / scale;
            assert!((pixels - pixels.round()).abs() < 0.001);
            assert!(step * subdivisions as f32 >= 51.99);
        }
    }

    #[test]
    fn pasteboard_never_draws_inside_the_paper_after_pan_or_zoom() {
        let ctx = egui::Context::default();
        let canvas = Rect::from_min_size(pos2(84., 53.), vec2(800., 460.));
        for style in StageStyle::ALL {
            let theme = Theme {
                stage_style: style,
                ..Default::default()
            };
            let ch = Chrome::from_theme(&theme);
            for paper in [
                canvas.shrink(50.0),
                canvas.translate(vec2(345., -231.)),
                canvas.translate(vec2(-1100., 0.)),
                canvas.expand(100.),
            ] {
                let out = ctx.run(Default::default(), |ctx| {
                    let p = ctx
                        .layer_painter(egui::LayerId::background())
                        .with_clip_rect(canvas);
                    ch.pasteboard(&p, canvas, paper, Some(theme.canvas_bg.to_color32()), 0.8);
                    if style == StageStyle::Rulers {
                        rulers(&p, paper, 0.8, ch);
                    }
                });
                assert_eq!(
                    out.shapes.is_empty(),
                    paper.contains_rect(canvas)
                        || !matches!(
                            style,
                            StageStyle::DotMatrix
                                | StageStyle::PixelGrid
                                | StageStyle::Rulers
                                | StageStyle::DraftingGrid
                        ),
                    "{style:?}"
                );
                for painted in out.shapes {
                    assert!(
                        !painted.clip_rect.intersect(paper).is_positive(),
                        "{style:?}"
                    );
                    assert!(canvas.contains_rect(painted.clip_rect));
                }
            }
        }
    }
}
