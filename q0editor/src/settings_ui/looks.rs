//! The gallery only changes style fields, so a look can be tried on any
//! palette without replacing the user's colours, fonts or image.
use crate::settings::{
    ControlShape, PanelBorders, StageStyle, SurfaceStyle, Theme, TimelineStyle, ToolbarStyle,
    UiDensity, UiStyle,
};
use crate::ui::{blend, paint_icon, Chrome, Icon};
use egui::{pos2, vec2, Color32, FontId, Painter, Rect, Sense, Stroke, Ui};

struct QuickLook {
    name: &'static str,
    subtitle: &'static str,
    ui: UiStyle,
    surface: SurfaceStyle,
    timeline: TimelineStyle,
    toolbar: ToolbarStyle,
    stage: StageStyle,
    density: UiDensity,
    borders: PanelBorders,
    corners: ControlShape,
}
const QUICK_LOOKS: [QuickLook; 12] = [
    QuickLook {
        name: "Q0S Modern",
        subtitle: "Soft chrome · glossy timeline",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::Modern,
        timeline: TimelineStyle::Modern,
        toolbar: ToolbarStyle::Auto,
        stage: StageStyle::Clean,
        density: UiDensity::Normal,
        borders: PanelBorders::Default,
        corners: ControlShape::Auto,
    },
    QuickLook {
        name: "Classic Flash",
        subtitle: "CS3–CS6 cells · 2-col tools",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::ClassicFlash,
        timeline: TimelineStyle::ClassicFlash,
        toolbar: ToolbarStyle::ClassicTwoColumn,
        stage: StageStyle::ClassicFlash,
        density: UiDensity::Compact,
        borders: PanelBorders::Crisp,
        corners: ControlShape::Auto,
    },
    QuickLook {
        name: "Pro Studio",
        subtitle: "Flush tabs · drafting grid",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::ProStudio,
        timeline: TimelineStyle::StudioBars,
        toolbar: ToolbarStyle::FramedRack,
        stage: StageStyle::DraftingGrid,
        density: UiDensity::Normal,
        borders: PanelBorders::Crisp,
        corners: ControlShape::Auto,
    },
    QuickLook {
        name: "Retro MX",
        subtitle: "3D bevel chrome & MX cells",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::RetroBevel,
        timeline: TimelineStyle::RetroMX,
        toolbar: ToolbarStyle::ClassicTwoColumn,
        stage: StageStyle::ClassicFlash,
        density: UiDensity::Compact,
        borders: PanelBorders::Crisp,
        corners: ControlShape::Sharp,
    },
    QuickLook {
        name: "Animator Desk",
        subtitle: "Cel sheet · pegbar light table",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::ClassicFlash,
        timeline: TimelineStyle::CelSheet,
        toolbar: ToolbarStyle::LabeledDock,
        stage: StageStyle::Lightbox,
        density: UiDensity::Normal,
        borders: PanelBorders::Default,
        corners: ControlShape::Soft,
    },
    QuickLook {
        name: "Soft Glass",
        subtitle: "Frosted pills · dot matrix",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::GlassSoft,
        timeline: TimelineStyle::Modern,
        toolbar: ToolbarStyle::FloatingPills,
        stage: StageStyle::DotMatrix,
        density: UiDensity::Roomy,
        borders: PanelBorders::Soft,
        corners: ControlShape::Pill,
    },
    QuickLook {
        name: "Minimal Swiss",
        subtitle: "Flat tabs · dope sheet rails",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::MinimalFlat,
        timeline: TimelineStyle::BlenderDope,
        toolbar: ToolbarStyle::CompactStrip,
        stage: StageStyle::DotMatrix,
        density: UiDensity::Normal,
        borders: PanelBorders::Borderless,
        corners: ControlShape::Soft,
    },
    QuickLook {
        name: "Broadcast NLE",
        subtitle: "35mm filmstrip · safe guides",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::Industrial,
        timeline: TimelineStyle::Filmstrip,
        toolbar: ToolbarStyle::FramedRack,
        stage: StageStyle::BroadcastSafe,
        density: UiDensity::Compact,
        borders: PanelBorders::Crisp,
        corners: ControlShape::Sharp,
    },
    QuickLook {
        name: "Cyber HUD",
        subtitle: "Neon wire · cinema frame",
        surface: SurfaceStyle::Auto,
        ui: UiStyle::Industrial,
        timeline: TimelineStyle::NeonWire,
        toolbar: ToolbarStyle::CompactStrip,
        stage: StageStyle::CinemaFrame,
        density: UiDensity::Compact,
        borders: PanelBorders::Accent,
        corners: ControlShape::Sharp,
    },
    QuickLook {
        name: "Blueprint",
        subtitle: "Pixel rulers and calibrated grid",
        ui: UiStyle::ProStudio,
        surface: SurfaceStyle::Blueprint,
        timeline: TimelineStyle::StudioBars,
        toolbar: ToolbarStyle::LabeledDock,
        stage: StageStyle::Rulers,
        density: UiDensity::Normal,
        borders: PanelBorders::Crisp,
        corners: ControlShape::Sharp,
    },
    QuickLook {
        name: "Aurora",
        subtitle: "Wave trim · floating tools",
        ui: UiStyle::GlassSoft,
        surface: SurfaceStyle::Aurora,
        timeline: TimelineStyle::BlenderDope,
        toolbar: ToolbarStyle::FloatingPills,
        stage: StageStyle::Aurora,
        density: UiDensity::Normal,
        borders: PanelBorders::Soft,
        corners: ControlShape::Pill,
    },
    QuickLook {
        name: "Pixel Arcade",
        subtitle: "Pixel trim · checkerboard and cel keys",
        ui: UiStyle::RetroBevel,
        surface: SurfaceStyle::Arcade,
        timeline: TimelineStyle::CelSheet,
        toolbar: ToolbarStyle::ClassicTwoColumn,
        stage: StageStyle::PixelGrid,
        density: UiDensity::Compact,
        borders: PanelBorders::Accent,
        corners: ControlShape::Sharp,
    },
];

impl QuickLook {
    fn apply(&self, t: &mut Theme) {
        t.ui_style = self.ui;
        t.surface_style = self.surface;
        t.timeline_style = self.timeline;
        t.toolbar_style = self.toolbar;
        t.stage_style = self.stage;
        t.ui_density = self.density;
        t.panel_borders = self.borders;
        t.control_shape = self.corners;
    }
}

pub(super) fn picker(ui: &mut Ui, theme: &mut Theme) {
    let mut sample = theme.clone();
    let mut chosen = None;
    let gap = 8.0;
    let available = ui.available_width();
    let columns = (((available + gap) / 150.0).floor() as usize).clamp(1, 4);
    let width = ((available + gap) / columns as f32 - gap).floor().max(1.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(gap, gap);
        for row in QUICK_LOOKS.chunks(columns) {
            ui.horizontal(|ui| {
                for look in row {
                    look.apply(&mut sample);
                    let active = &sample == theme;
                    let (r, response) = ui.allocate_exact_size(vec2(width, 78.0), Sense::click());
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            active,
                            look.name,
                        )
                    });
                    if response.clicked() {
                        chosen = Some(look);
                    }
                    if !ui.is_rect_visible(r) {
                        continue;
                    }
                    let ch = Chrome::from_theme(&sample);
                    let p = ui.painter();
                    let focused = response.hovered() || response.has_focus();
                    let bg = ui.visuals().panel_fill;
                    let edge = if active {
                        ch.accent
                    } else if focused {
                        blend(bg, ch.accent, 0.76)
                    } else {
                        blend(bg, ch.text, 0.21)
                    };
                    let fill = if active {
                        blend(bg, ch.accent, 0.19)
                    } else if focused {
                        blend(bg, ch.text, 0.09)
                    } else {
                        blend(bg, ch.text, 0.04)
                    };
                    p.rect(
                        r,
                        7.0,
                        fill,
                        Stroke::new(if active { 2.0_f32 } else { 1.0_f32 }, edge),
                    );
                    let preview =
                        Rect::from_min_max(r.min + vec2(5.0, 5.0), r.max - vec2(5.0, 24.0));
                    if preview.width() > 88.0 && ui.is_rect_visible(preview) {
                        miniature(p, preview, ch, sample.canvas_bg.to_color32());
                    }
                    let title = Rect::from_min_max(
                        r.left_bottom() + vec2(8.0, -23.0),
                        r.max - vec2(24.0, 1.0),
                    );
                    crate::ui::clipped_label(
                        p,
                        title,
                        look.name,
                        FontId::proportional(12.5),
                        ch.text,
                    );
                    if active {
                        let center = r.right_bottom() - vec2(14.0, 12.0);
                        p.circle_filled(center, 7.0, ch.accent);
                        paint_icon(
                            p,
                            Rect::from_center_size(center, vec2(9., 9.)),
                            Icon::Check,
                            crate::theme::on_accent(ch.accent),
                        );
                    }
                    response
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_ui(|ui| {
                            ui.strong(look.name);
                            ui.label(look.subtitle);
                            ui.weak(format!(
                                "{} · {} · {} · {}",
                                look.ui.label(),
                                look.timeline.label(),
                                look.toolbar.label(),
                                look.stage.label()
                            ));
                        });
                }
            });
        }
    });
    if let Some(look) = chosen {
        look.apply(theme);
    }
}

/// Batch the miniature into one mesh. Using the full stage and its four clip
/// regions per card multiplied the number of draw calls while scrolling.
fn miniature(p: &Painter, r: Rect, ch: Chrome, bg: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.reserve_vertices(256);
    mesh.reserve_triangles(128);
    let two = ch.toolbar_style == ToolbarStyle::ClassicTwoColumn;
    let tools = if two { 18.0 } else { 11.0 };
    let bar = Rect::from_min_size(r.min, vec2(r.width(), 8.0));
    let canvas = Rect::from_min_max(r.min + vec2(tools, 8.0), r.max - vec2(26.0, 9.0));
    for (rect, [top, bottom]) in [
        (r, ch.pick(ch.panel, ch.window_flat)),
        (bar, ch.pick(ch.bar, ch.panel_flat)),
    ] {
        let i = mesh.vertices.len() as u32;
        mesh.colored_vertex(rect.left_top(), top);
        mesh.colored_vertex(rect.right_top(), top);
        mesh.colored_vertex(rect.right_bottom(), bottom);
        mesh.colored_vertex(rect.left_bottom(), bottom);
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i, i + 2, i + 3);
    }
    let mut fill = |rect, color| mesh.add_colored_rect(rect, color);
    let muted = ch.text.gamma_multiply(0.43);
    let tab = Rect::from_min_size(bar.min + vec2(2.0, 1.0), vec2(25.0, 7.0));
    fill(tab, ch.window_flat);
    fill(tab.shrink2(vec2(5.0, 2.5)), ch.text);
    for i in 0..4 {
        for j in 0..if two { 2 } else { 1 } {
            let center = pos2(
                r.left() + 5.5 + j as f32 * 7.0,
                canvas.top() + 4.0 + i as f32 * 8.0,
            );
            let selected = i == 1 && j == 0;
            let side = if selected { 6.0 } else { 4.0 };
            let rect = Rect::from_center_size(center, vec2(side, side));
            let ink = if selected { ch.accent } else { muted };
            if ch.toolbar_style == ToolbarStyle::FloatingPills {
                fill(rect.shrink2(vec2(1.0, 0.0)), ink);
                fill(rect.shrink2(vec2(0.0, 1.0)), ink);
            } else {
                fill(rect, ink);
            }
        }
    }
    for i in 0..3 {
        let x = canvas.right() + 4.0;
        let y = canvas.top() + 4.0 + i as f32 * 10.0;
        fill(
            Rect::from_min_size(pos2(x, y), vec2(17.0, 4.0)),
            ch.deep_flat,
        );
        let knob = pos2(x + [5., 12., 8.][i], y + 2.0);
        fill(
            Rect::from_center_size(knob, vec2(4., 4.)),
            if i == 0 { ch.accent } else { muted },
        );
    }

    fill(canvas, bg);
    let paper = Rect::from_center_size(canvas.center(), vec2(36.0, 19.0));
    let grid = ch.text.gamma_multiply(0.18);
    match ch.stage_style {
        StageStyle::DraftingGrid | StageStyle::Rulers => {
            for x in (0..canvas.width() as usize).step_by(6) {
                fill(
                    Rect::from_min_size(canvas.min + vec2(x as f32, 0.), vec2(1., canvas.height())),
                    grid,
                );
            }
            for y in (0..canvas.height() as usize).step_by(6) {
                fill(
                    Rect::from_min_size(canvas.min + vec2(0., y as f32), vec2(canvas.width(), 1.)),
                    grid,
                );
            }
            if ch.stage_style == StageStyle::Rulers {
                for i in 0..9 {
                    fill(
                        Rect::from_min_size(paper.min + vec2(i as f32 * 4., -4.), vec2(1., 3.)),
                        ch.text,
                    );
                }
            }
        }
        StageStyle::PixelGrid | StageStyle::DotMatrix => {
            let dots = ch.stage_style == StageStyle::DotMatrix;
            let side = if dots { 1.5 } else { 5.0 };
            for y in 0..6 {
                for x in 0..(canvas.width() / 5.) as usize {
                    if dots || (x + y) % 2 == 0 {
                        let at = canvas.min + vec2(x as f32 * 5., y as f32 * 5.);
                        fill(Rect::from_min_size(at, vec2(side, side)), grid);
                    }
                }
            }
        }
        StageStyle::ClassicFlash | StageStyle::CinemaFrame => {
            let ink = if ch.stage_style == StageStyle::CinemaFrame {
                ch.accent
            } else {
                ch.text
            };
            let frame = paper.expand(2.);
            for (point, sign) in [(frame.left_top(), 1.), (frame.right_bottom(), -1.)] {
                for d in [vec2(5., 1.), vec2(1., 5.)] {
                    fill(Rect::from_two_pos(point, point + d * sign), ink);
                }
            }
        }
        StageStyle::Lightbox => {
            for dx in [-8., 0., 8.] {
                fill(
                    Rect::from_center_size(paper.center_top() + vec2(dx, -3.), vec2(3., 3.)),
                    ch.deep_flat,
                );
            }
        }
        StageStyle::Aurora => {
            for size in [2., 4.] {
                fill(paper.expand(size), Color32::from_white_alpha(48));
            }
        }
        _ => {}
    }
    fill(paper.translate(vec2(1., 1.)), Color32::from_black_alpha(84));
    fill(paper, Color32::WHITE);
    if ch.stage_style == StageStyle::BroadcastSafe {
        fill(paper.shrink(3.), ch.accent);
        fill(paper.shrink(4.), Color32::WHITE);
    }
    let y = canvas.bottom() + 4.5;
    let track = Rect::from_min_size(pos2(r.left() + 4.0, y - 2.0), vec2(r.width() - 8., 4.0));
    fill(track, ch.deep_flat);
    for i in 0..6 {
        let x = track.left() + track.width() * i as f32 / 6.;
        let key = if i == 2 { ch.accent } else { muted };
        let span = Rect::from_min_size(pos2(x, y - 2.), vec2(track.width() / 6. - 2., 4.));
        if matches!(
            ch.timeline_style,
            TimelineStyle::BlenderDope | TimelineStyle::NeonWire
        ) {
            fill(span.shrink2(vec2(0., 1.5)), key);
            fill(
                Rect::from_center_size(span.left_center(), vec2(4., 4.)),
                key,
            );
        } else if ch.timeline_style == TimelineStyle::Modern {
            // Leave the four corner pixels clear on this four-point-high key.
            fill(span.shrink2(vec2(1., 0.)), key);
            for x in [span.left(), span.right() - 1.] {
                fill(Rect::from_min_size(pos2(x, y - 1.), vec2(1., 2.)), key);
            }
        } else {
            fill(span, key);
        }
    }
    let playhead = track.left() + track.width() * 0.41;
    fill(
        Rect::from_center_size(pos2(playhead, y), vec2(2., 8.)),
        ch.accent,
    );
    p.add(egui::Shape::mesh(mesh));
    ch.trim(p, Rect::from_min_max(tab.right_top(), bar.max));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, Pos2, RawInput, Shape};

    #[test]
    fn every_look_uses_the_themes_actual_colours() {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        for preset in Theme::PRESETS {
            let original = Theme::from_builtin(preset);
            for look in &QUICK_LOOKS {
                let mut theme = original.clone();
                look.apply(&mut theme);
                theme.apply(&ctx);
                let ch = crate::ui::chrome(&ctx);
                let g = original.gradients();
                assert_eq!(ch.enabled, g.enabled);
                assert_eq!(ch.bar, g.bar.to_color32());
                assert_eq!(ch.panel, g.panel.to_color32());
                assert_eq!(ch.hover, g.hover.to_color32());
                assert_eq!(ch.selected, g.selected.to_color32());
                assert_eq!(ch.accent, original.accent.to_color32());
                assert_eq!(ch.text, original.text.to_color32());
                assert_eq!(ch.stroke_dark, original.stroke_dark.to_color32());
                assert_eq!(ch.panel_flat, original.panel.to_color32());
                assert_eq!(ch.window_flat, original.window.to_color32());
                assert_eq!(ch.deep_flat, original.deep_bg.to_color32());

                let v = &ctx.style().visuals;
                assert_eq!(v.panel_fill, ch.window_flat);
                assert_eq!(v.window_fill, ch.window_flat);
                assert_eq!(v.extreme_bg_color, ch.deep_flat);
                assert_eq!(v.widgets.inactive.bg_fill, ch.panel_flat);
                assert_eq!(v.widgets.active.bg_fill, v.widgets.hovered.bg_fill);
            }
        }
    }

    #[test]
    fn gallery_clicks_preserve_the_palette_and_fit_at_different_widths() {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        crate::q0lang::fonts::install(&ctx, "Consolas");
        for (width, preset) in [(318.0, 0), (550.0, 2), (760.0, 1)] {
            let mut original = Theme::from_builtin(&Theme::PRESETS[preset]);
            original.ui_font_size = Some(16);
            original.canvas_background_image = Some("drawing-desk.png".into());
            let mut theme = original.clone();
            let rect = Rect::from_min_size(Pos2::ZERO, vec2(width, 800.0));
            let frame = |theme: &mut Theme, events| {
                ctx.run(
                    RawInput {
                        screen_rect: Some(rect),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::none())
                            .show(ctx, |ui| {
                                picker(ui, theme);
                                assert!(ui.min_rect().right() <= rect.right() + 0.5);
                            });
                    },
                )
            };
            for look in QUICK_LOOKS.iter().rev() {
                theme.apply(&ctx);
                let installed = crate::ui::chrome(&ctx);
                let output = frame(&mut theme, vec![]);
                assert_eq!(
                    crate::ui::chrome(&ctx),
                    installed,
                    "a sample changed the editor"
                );
                let pos = output
                    .shapes
                    .iter()
                    .find_map(|item| {
                        let Shape::Text(text) = &item.shape else {
                            return None;
                        };
                        if text.galley.job.text != look.name {
                            return None;
                        }
                        assert!(!text.galley.elided, "{} at {width}", look.name);
                        let pos = text.visual_bounding_rect().center();
                        assert!(item.clip_rect.contains(pos) && rect.contains(pos));
                        Some(pos)
                    })
                    .unwrap_or_else(|| panic!("missing {} at {width}", look.name));
                for pressed in [true, false] {
                    frame(
                        &mut theme,
                        vec![
                            Event::PointerMoved(pos),
                            Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            },
                        ],
                    );
                }
                let mut expected = original.clone();
                look.apply(&mut expected);
                assert_eq!(theme, expected, "{} at {width}", look.name);
                let mut swapped = Theme::from_builtin(&Theme::PRESETS[3]);
                let actual = swapped.clone().with_style_packs_from(&theme);
                swapped.ui_font_size = original.ui_font_size;
                look.apply(&mut swapped);
                assert_eq!(actual, swapped);
            }
        }
    }
}
