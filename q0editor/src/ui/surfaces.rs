//! Resolve a look from the unmodified theme each time. The picker and the
//! editor use the same colours, including custom stops and flat themes.
use super::{blend, gradient_shape, Chrome};
use crate::settings::{SurfaceStyle, Theme, TimelineStyle, UiDensity, UiStyle};
use egui::{pos2, vec2, Color32, Painter, Rect, Stroke};

impl Chrome {
    pub(crate) fn from_theme(t: &Theme) -> Self {
        let dark = u16::from(t.text.r) + u16::from(t.text.g) + u16::from(t.text.b) > 384;
        let accent = t.accent.to_color32();
        let text = t.text.to_color32();
        let panel = t.panel.to_color32();
        let window = t.window.to_color32();
        let deep = t.deep_bg.to_color32();
        let surface = match (t.surface_style, t.ui_style, t.timeline_style) {
            (SurfaceStyle::Auto, UiStyle::ClassicFlash, TimelineStyle::CelSheet) => {
                SurfaceStyle::Paper
            }
            _ => t.surface_style,
        };

        let gradients = t.gradients();
        Self {
            enabled: gradients.enabled,
            bar: gradients.bar.to_color32(),
            panel: gradients.panel.to_color32(),
            hover: gradients.hover.to_color32(),
            selected: gradients.selected.to_color32(),
            accent,
            text,
            stroke_dark: t.stroke_dark.to_color32(),
            panel_flat: panel,
            window_flat: window,
            deep_flat: deep,
            dark,
            surface,
            ui_style: t.ui_style,
            timeline_style: t.timeline_style,
            toolbar_style: t.toolbar_style,
            stage_style: t.stage_style,
            ui_density: t.ui_density,
            panel_borders: t.panel_borders,
            control_shape: t.control_shape,
        }
    }

    pub(crate) fn tab_height(self) -> f32 {
        match self.ui_density {
            UiDensity::Compact => 24.0,
            UiDensity::Normal => 27.0,
            UiDensity::Roomy => 32.0,
        }
    }

    /// A small mesh rather than a separate texture for every resized panel.
    pub(crate) fn paint_surface(self, p: &Painter, r: Rect, bar: bool) {
        if self.enabled && r.is_positive() && p.clip_rect().intersects(r) {
            let stops = if bar { self.bar } else { self.panel };
            p.add(gradient_shape(p.ctx(), r, 0.0, stops));
        }
    }

    /// Ornament only the free end of a tab strip, clear of text and close buttons.
    pub(crate) fn trim(self, p: &Painter, r: Rect) {
        if r.width() < 26.0 || self.surface == SurfaceStyle::Palette {
            return;
        }
        let y = r.center().y.round() + 0.5;
        let edge = r.right().floor() - 7.0;
        let left = (r.left().ceil() + 5.0).max(edge - 96.0);
        let line = self.text.gamma_multiply(0.19);
        let strong = blend(self.accent, self.text, 0.35);
        let rule = |y: f32, c| p.hline(left..=edge, y, Stroke::new(1.0_f32, c));
        match self.surface {
            SurfaceStyle::Paper => {
                rule(y + 2.0, line);
                rule(y - 2.0, line);
                p.vline(edge - 7.5, y - 6.0..=y + 6.0, Stroke::new(1.0_f32, strong));
            }
            SurfaceStyle::Aurora => {
                let mid = (left + edge) * 0.5;
                for dy in [-1.5, 1.5] {
                    p.add(egui::epaint::CubicBezierShape::from_points_stroke(
                        [
                            pos2(left, y + dy),
                            pos2(mid, y + dy - 10.0),
                            pos2(mid, y + dy + 10.0),
                            pos2(edge, y + dy),
                        ],
                        false,
                        Color32::TRANSPARENT,
                        Stroke::new(1.0_f32, strong.gamma_multiply(0.65)),
                    ));
                }
            }
            SurfaceStyle::Arcade => {
                for i in 0..8 {
                    let x = edge - 4.0 * i as f32;
                    if x < left {
                        break;
                    }
                    let pos = pos2(x, y - 4.0 + (i % 2) as f32 * 4.0);
                    p.rect_filled(
                        Rect::from_min_size(pos, vec2(4.0, 4.0)),
                        0.0,
                        strong.gamma_multiply(1.0 - i as f32 * 0.1),
                    );
                }
            }
            SurfaceStyle::Blueprint => {
                rule(y, line);
                for i in 0..3 {
                    let x = edge - 7.5 - i as f32 * 20.0;
                    if x < left {
                        break;
                    }
                    p.vline(
                        x,
                        y - 3.0..=y + 3.0,
                        Stroke::new(1.0_f32, self.text.gamma_multiply(0.48)),
                    );
                }
            }
            SurfaceStyle::Auto => match self.ui_style {
                UiStyle::RetroBevel | UiStyle::ClassicFlash => {
                    for dy in [-3.0, 0.0, 3.0] {
                        rule(y + dy, Color32::from_black_alpha(42));
                        rule(y + dy + 1.0, Color32::WHITE.gamma_multiply(0.14));
                    }
                }
                UiStyle::Industrial => {
                    let n = if self.timeline_style == TimelineStyle::NeonWire {
                        10
                    } else {
                        4
                    };
                    for i in 0..n {
                        let x = edge - i as f32 * 6.0;
                        if x - 4.0 < left {
                            break;
                        }
                        p.line_segment(
                            [pos2(x - 4.0, y + 4.0), pos2(x, y - 4.0)],
                            Stroke::new(2.0_f32, if i < 2 { strong } else { line }),
                        );
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}
