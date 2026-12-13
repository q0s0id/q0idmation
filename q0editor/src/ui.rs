//! Small, font-independent controls shared by the editor's working panels.
pub(crate) mod pasteboard;
mod surfaces;

use egui::epaint::CubicBezierShape;
use egui::{pos2, vec2, Color32, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, Ui};

pub(crate) const ICON_CONTROL_SIZE: f32 = 26.0;

/// Logical screen size the editor's layout is designed never to go below.
pub(crate) const MIN_SCREEN_SIZE: egui::Vec2 = vec2(900.0, 560.0);

/// Makes a floating window usable on a screen smaller than the layout was
/// designed for. egui already stops a window growing past the screen; without
/// scrolling, whatever does not fit would simply be cut off at that edge.
pub(crate) trait FitToScreen {
    fn fit_to_screen(self, ctx: &egui::Context) -> Self;
}

impl FitToScreen for egui::Window<'_> {
    fn fit_to_screen(self, ctx: &egui::Context) -> Self {
        let screen_rect = ctx.screen_rect();
        let screen = screen_rect.size();
        let window = self.constrain_to(screen_rect);
        if screen.x >= MIN_SCREEN_SIZE.x && screen.y >= MIN_SCREEN_SIZE.y {
            window
        } else {
            window.scroll2([true, true])
        }
    }
}

/// Shrinks the whole interface when the device's screen is too small for the
/// editor at the system's own scale.
#[cfg(target_os = "android")]
pub(crate) fn apply_compact_zoom(ctx: &egui::Context, screen: Option<Rect>) {
    let (Some(screen), Some(native_scale)) = (screen, ctx.native_pixels_per_point()) else {
        return;
    };
    let native_points = screen.size() * ctx.pixels_per_point() / native_scale;
    // Whole percents only: the size computed above shifts by rounding error
    // from frame to frame, and every new factor costs a full relayout.
    let zoom = (compact_zoom_factor(native_points) * 100.0).floor() / 100.0;
    ctx.set_zoom_factor(zoom);
}

/// Interface zoom for a screen measuring `native_points` at the system's own
/// scale, where 1.0 leaves the interface at its normal size.
#[cfg(target_os = "android")]
fn compact_zoom_factor(native_points: egui::Vec2) -> f32 {
    // The touch layout keeps the canvas large by itself, so phones only get a
    // little denser and tablets keep the normal size. The long side barely
    // changes with the system bars, so turning the device keeps text the same.
    const FULL_SIZE_LONG_SIDE: f32 = 1000.0;
    (native_points.max_elem() / FULL_SIZE_LONG_SIDE).clamp(0.75, 1.0)
}

pub(crate) fn hidden_palette_note_trigger(ui: &Ui, label: &Response) {
    // A deliberately obscure gesture on an existing, otherwise inert label.
    // The counter and reveal live only in this UI session, never in a project.
    let chord = ui.input(|input| {
        let modifiers = input.modifiers;
        modifiers.ctrl && modifiers.alt && modifiers.shift
    });
    if !chord {
        return;
    }
    if label.interact(Sense::click()).secondary_clicked() {
        ui.ctx().data_mut(|data| {
            let id = egui::Id::new("palette_border_note_knocks");
            let knocks = data.get_temp::<u8>(id).unwrap_or(0) + 1;
            if knocks >= 7 {
                data.insert_temp(id, 0_u8);
                data.insert_temp(egui::Id::new("palette_border_note_open"), true);
            } else {
                data.insert_temp(id, knocks);
            }
        });
    }
}

pub(crate) fn hidden_palette_note(ctx: &egui::Context, settings_open: bool, accent: Color32) {
    let id = egui::Id::new("palette_border_note_open");
    if !settings_open {
        ctx.data_mut(|data| {
            data.remove::<bool>(id);
            data.remove::<u8>(egui::Id::new("palette_border_note_knocks"));
        });
        return;
    }
    let mut open = ctx.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
    if !open {
        return;
    }
    crate::dialog::Dialog::new(" ")
        .id(egui::Id::new("palette_border_note_inline_window"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(300.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .fit_to_screen(ctx)
        .show(ctx, |ui| {
            ui.add_space(12.0);
            let text_color = ui.visuals().text_color();
            let text = ui.painter().layout_no_wrap(
                "I love you, Walibite".to_string(),
                egui::FontId::proportional(22.0),
                text_color,
            );
            let width = text.size().x + 8.0 + 18.0;
            let (row, _) = ui.allocate_exact_size(
                vec2(ui.available_width().max(width), text.size().y.max(24.0)),
                Sense::hover(),
            );
            let text_pos = pos2(
                row.center().x - width * 0.5,
                row.center().y - text.size().y * 0.5,
            );
            let heart = Rect::from_min_size(
                pos2(text_pos.x + text.size().x + 8.0, row.center().y - 9.0),
                vec2(18.0, 18.0),
            );
            ui.painter().galley(text_pos, text, text_color);
            paint_note_heart(ui.painter(), heart, accent);
            ui.add_space(12.0);
        });
    ctx.data_mut(|data| data.insert_temp(id, open));
}

fn paint_note_heart(painter: &Painter, rect: Rect, color: Color32) {
    // Rounded notch and tip keep the silhouette smooth and avoid acute stroke
    // joins. The small heart remains vector geometry at every display scale.
    const CURVES: [[(f32, f32); 4]; 7] = [
        [(10.0, 4.1), (9.75, 4.1), (9.5, 4.0), (9.35, 3.7)],
        [(9.35, 3.7), (6.7, 0.1), (1.0, 0.6), (1.0, 5.3)],
        [(1.0, 5.3), (1.0, 9.0), (5.8, 12.7), (9.1, 15.6)],
        [(9.1, 15.6), (9.6, 16.1), (10.4, 16.1), (10.9, 15.6)],
        [(10.9, 15.6), (14.2, 12.7), (19.0, 9.0), (19.0, 5.3)],
        [(19.0, 5.3), (19.0, 0.6), (13.3, 0.1), (10.65, 3.7)],
        [(10.65, 3.7), (10.5, 4.0), (10.25, 4.1), (10.0, 4.1)],
    ];
    let scale = rect.width() / 22.0;
    let point = |(x, y): (f32, f32)| rect.center() + vec2(x - 10.0, y - 8.0) * scale;
    let mut contour = Vec::new();
    for controls in CURVES {
        let curve = egui::epaint::CubicBezierShape::from_points_stroke(
            controls.map(point),
            false,
            Color32::TRANSPARENT,
            Stroke::NONE,
        );
        let points = curve.flatten(Some(0.03));
        contour.extend(points.into_iter().skip(usize::from(!contour.is_empty())));
    }
    contour.pop(); // The final point repeats the first one.
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(point((10.0, 8.0)), color);
    for position in &contour {
        mesh.colored_vertex(*position, color);
    }
    let count = contour.len() as u32;
    for index in 0..count {
        mesh.add_triangle(0, index + 1, (index + 1) % count + 1);
    }
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::closed_line(contour, Stroke::new(0.65_f32, color)));
}

/// Keep a dock's assigned size independent of its contents' minimum size.
/// egui panels otherwise persist an overflowing child's size as the next panel
/// size, which can cause a small overflow to grow the panel on every frame.
pub(crate) fn panel_contents<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let available = ui.available_rect_before_wrap();
    let rect = Rect::from_min_size(available.min, available.size().max(egui::Vec2::ZERO));
    let mut content = ui.child_ui_with_id_source(rect, *ui.layout(), "panel_contents");
    content.set_clip_rect(ui.clip_rect().intersect(rect));
    let result = add_contents(&mut content);
    ui.advance_cursor_after_rect(rect);
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Icon {
    Add,
    Close,
    Check,
    Rename,
    Delete,
    Import,
    Home,
    Grip,
    Search,
    Camera,
    Play,
    Pause,
    First,
    Previous,
    Next,
    Last,
    Onion,
    Layer,
    /// A new raster layer: a sheet of pixels.
    RasterLayer,
    Folder,
    Mask,
    Symbol,
    Frame,
    Keyframe,
    BlankKeyframe,
    RemoveFrames,
    RemoveColumns,
    Tween,
    ShapeTween,
    Up,
    Down,
    Indent,
    Outdent,
    Fit,
    Back,
    Menu,
    Record,
    Undo,
    Redo,
    Properties,
    Library,
    Tools,
    Timeline,
    /// Two chevrons pointing left: put everything back.
    Expand,
    /// A parent square with two children hanging from it: layer parenting.
    Parenting,
    /// A folder with a bezier stroke across it: a timeline's graphics.
    Graphics,
    /// A filled square with a hollow one over its corner: fill and stroke.
    Color,
}

pub(crate) fn icon_button(ui: &mut Ui, icon: Icon, label: &str) -> Response {
    icon_button_enabled(ui, true, icon, label)
}

pub(crate) fn shortcut_button<'a>(
    hotkeys: &crate::hotkeys::HotkeySettings,
    command: crate::hotkeys::ShortcutCommand,
    label: &'a str,
) -> egui::Button<'a> {
    let shortcut = if hotkeys.shortcuts(command).is_empty() {
        String::new()
    } else {
        hotkeys.display(command)
    };
    egui::Button::new(label).shortcut_text(shortcut)
}

pub(crate) fn blend(a: Color32, b: Color32, amount: f32) -> Color32 {
    let channel =
        |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * amount).round() as u8;
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

/// The theme's chrome gradients as colours, handed from `Theme::apply` to
/// every widget through the egui context.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Chrome {
    pub enabled: bool,
    pub bar: [Color32; 2],
    pub panel: [Color32; 2],
    pub hover: [Color32; 2],
    pub selected: [Color32; 2],
    pub accent: Color32,
    pub text: Color32,
    pub stroke_dark: Color32,
    pub panel_flat: Color32,
    pub window_flat: Color32,
    pub deep_flat: Color32,
    pub dark: bool,
    pub ui_style: crate::settings::UiStyle,
    pub surface: crate::settings::SurfaceStyle,
    pub timeline_style: crate::settings::TimelineStyle,
    pub toolbar_style: crate::settings::ToolbarStyle,
    pub stage_style: crate::settings::StageStyle,
    pub ui_density: crate::settings::UiDensity,
    pub panel_borders: crate::settings::PanelBorders,
    pub control_shape: crate::settings::ControlShape,
}

/// Paint a classic 3D chisel bevel along the inner edges of `rect`.
pub(crate) fn paint_bevel(
    painter: &Painter,
    rect: Rect,
    sunken: bool,
    double: bool,
    dark_theme: bool,
    stroke_dark: Color32,
) {
    let hi = if dark_theme {
        Color32::from_white_alpha(48)
    } else {
        Color32::from_white_alpha(200)
    };
    let lo = if stroke_dark == Color32::TRANSPARENT {
        Color32::from_black_alpha(if dark_theme { 130 } else { 85 })
    } else {
        stroke_dark
    };
    let (tl, br) = if sunken { (lo, hi) } else { (hi, lo) };
    let r = rect.shrink(0.5);
    if r.width() <= 1.0 || r.height() <= 1.0 {
        return;
    }
    painter.line_segment([r.left_top(), r.right_top()], Stroke::new(1.0_f32, tl));
    painter.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.0_f32, tl));
    painter.line_segment(
        [r.left_bottom(), r.right_bottom()],
        Stroke::new(1.0_f32, br),
    );
    painter.line_segment([r.right_top(), r.right_bottom()], Stroke::new(1.0_f32, br));
    if double {
        let r2 = rect.shrink(1.5);
        if r2.width() > 2.0 && r2.height() > 2.0 {
            let (tl2, br2) = if sunken {
                (Color32::from_black_alpha(60), hi.gamma_multiply(0.55))
            } else {
                (hi.gamma_multiply(0.5), Color32::from_black_alpha(55))
            };
            painter.line_segment([r2.left_top(), r2.right_top()], Stroke::new(1.0_f32, tl2));
            painter.line_segment([r2.left_top(), r2.left_bottom()], Stroke::new(1.0_f32, tl2));
            painter.line_segment(
                [r2.left_bottom(), r2.right_bottom()],
                Stroke::new(1.0_f32, br2),
            );
            painter.line_segment(
                [r2.right_top(), r2.right_bottom()],
                Stroke::new(1.0_f32, br2),
            );
        }
    }
}

impl Chrome {
    /// The stops when gradients are on, otherwise `flat` top to bottom.
    pub(crate) fn pick(&self, stops: [Color32; 2], flat: Color32) -> [Color32; 2] {
        if self.enabled {
            stops
        } else {
            [flat, flat]
        }
    }
}

const CHROME_ID: &str = "q0editor_chrome_gradients";

pub(crate) fn set_chrome(ctx: &egui::Context, chrome: Chrome) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new(CHROME_ID), chrome));
}

pub(crate) fn chrome(ctx: &egui::Context) -> Chrome {
    ctx.data(|data| data.get_temp(egui::Id::new(CHROME_ID)))
        .unwrap_or_default()
}

/// Blend of two premultiplied colours, alpha included.
fn mix_premultiplied(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
        channel(a.a(), b.a()),
    )
}

/// A rounded rectangle fading from `top` to `bottom`, with egui's own soft
/// edges: the outline is tessellated as usual and then recoloured by height.
pub(crate) fn gradient_shape(
    ctx: &egui::Context,
    rect: Rect,
    rounding: impl Into<egui::Rounding>,
    [top, bottom]: [Color32; 2],
) -> Shape {
    let rounding = rounding.into();
    if top == bottom || rect.height() <= 0.0 || rect.width() <= 0.0 {
        return Shape::rect_filled(rect, rounding, top);
    }
    if rounding == egui::Rounding::ZERO {
        let mut mesh = egui::epaint::Mesh::default();
        mesh.colored_vertex(rect.left_top(), top);
        mesh.colored_vertex(rect.right_top(), top);
        mesh.colored_vertex(rect.right_bottom(), bottom);
        mesh.colored_vertex(rect.left_bottom(), bottom);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        return Shape::mesh(mesh);
    }
    let mut outline = Vec::new();
    egui::epaint::tessellator::path::rounded_rectangle(&mut outline, rect, rounding);
    let mut tessellator = egui::epaint::Tessellator::new(
        ctx.pixels_per_point(),
        Default::default(),
        [1, 1],
        Vec::new(),
    );
    let mut mesh = egui::epaint::Mesh::default();
    tessellator.tessellate_shape(
        Shape::convex_polygon(outline, Color32::WHITE, Stroke::NONE),
        &mut mesh,
    );
    for vertex in &mut mesh.vertices {
        let t = ((vertex.pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
        let coverage = f32::from(vertex.color.a()) / 255.0;
        vertex.color = mix_premultiplied(top, bottom, t).gamma_multiply(coverage);
    }
    Shape::mesh(mesh)
}

pub(crate) fn paint_gradient(painter: &Painter, rect: Rect, rounding: f32, stops: [Color32; 2]) {
    painter.add(gradient_shape(painter.ctx(), rect, rounding, stops));
}

/// Fills a bar (the menu bar, the document tabs) with the theme's bar
/// gradient. Call it first thing inside a top or bottom panel with egui's
/// default frame: the panel is its content plus that frame's margin (the
/// clip rect is not the panel, it reaches over the panels above).
pub(crate) fn paint_bar(ui: &Ui) {
    let chrome = chrome(ui.ctx());
    let margin = egui::Frame::side_top_panel(ui.style()).inner_margin;
    let content = ui.max_rect();
    let panel = Rect::from_min_max(
        content.min - vec2(margin.left, margin.top),
        content.max + vec2(margin.right, margin.bottom),
    );
    chrome.paint_surface(ui.painter(), panel, true);
    match chrome.ui_style {
        crate::settings::UiStyle::Modern => {}
        crate::settings::UiStyle::ClassicFlash | crate::settings::UiStyle::RetroBevel => {
            let hi = if chrome.dark {
                Color32::from_white_alpha(28)
            } else {
                Color32::from_white_alpha(180)
            };
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.top() + 0.5),
                    pos2(panel.right(), panel.top() + 0.5),
                ],
                Stroke::new(1.0_f32, hi),
            );
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 0.5),
                    pos2(panel.right(), panel.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, chrome.stroke_dark),
            );
        }
        crate::settings::UiStyle::ProStudio => {
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 0.5),
                    pos2(panel.right(), panel.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, chrome.stroke_dark),
            );
        }
        crate::settings::UiStyle::MinimalFlat => {
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 0.5),
                    pos2(panel.right(), panel.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, chrome.stroke_dark.gamma_multiply(0.35)),
            );
        }
        crate::settings::UiStyle::GlassSoft => {
            let rim = if chrome.dark {
                Color32::from_white_alpha(24)
            } else {
                Color32::from_white_alpha(165)
            };
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.top() + 0.5),
                    pos2(panel.right(), panel.top() + 0.5),
                ],
                Stroke::new(1.0_f32, rim),
            );
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 0.5),
                    pos2(panel.right(), panel.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, chrome.stroke_dark.gamma_multiply(0.45)),
            );
        }
        crate::settings::UiStyle::Industrial => {
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 1.5),
                    pos2(panel.right(), panel.bottom() - 1.5),
                ],
                Stroke::new(1.0_f32, chrome.stroke_dark),
            );
            ui.painter().line_segment(
                [
                    pos2(panel.left(), panel.bottom() - 0.5),
                    pos2(panel.right(), panel.bottom() - 0.5),
                ],
                Stroke::new(
                    1.0_f32,
                    if chrome.dark {
                        Color32::from_white_alpha(18)
                    } else {
                        Color32::from_black_alpha(35)
                    },
                ),
            );
        }
    }
}

/// Painted before the contents, including the stage toolbar. The canvas
/// itself covers the backdrop with its own pasteboard.
pub(crate) fn panel_backdrop(ui: &Ui) {
    let ch = chrome(ui.ctx());
    ch.paint_surface(ui.painter(), ui.clip_rect(), false);
}

fn resolved_control_rounding(chrome: Chrome, default_r: f32, rect: Rect) -> f32 {
    match chrome.control_shape {
        crate::settings::ControlShape::Auto => default_r,
        crate::settings::ControlShape::Sharp => 0.0,
        crate::settings::ControlShape::Soft => 6.0_f32.min(rect.height() * 0.5),
        crate::settings::ControlShape::Pill => (rect.height() * 0.5).min(rect.width() * 0.5),
    }
}

/// The surface a tool or icon button wears, styled by `chrome.ui_style`.
fn paint_button_surface(ui: &Ui, rect: Rect, rounding: f32, selected: bool, strength: f32) {
    let chrome = chrome(ui.ctx());
    let accent = if chrome.accent == Color32::TRANSPARENT {
        ui.visuals().selection.bg_fill
    } else {
        chrome.accent
    };
    match chrome.ui_style {
        crate::settings::UiStyle::Modern => {
            let r = resolved_control_rounding(chrome, rounding, rect);
            if selected {
                let stops = chrome.pick(chrome.selected, ui.visuals().selection.bg_fill);
                paint_gradient(ui.painter(), rect, r, stops);
                ui.painter()
                    .rect_stroke(rect, r, Stroke::new(1.0_f32, accent.gamma_multiply(0.7)));
                if rect.width() > r * 2.0 + 2.0 {
                    ui.painter().line_segment(
                        [
                            pos2(rect.left() + r, rect.top() + 1.0),
                            pos2(rect.right() - r, rect.top() + 1.0),
                        ],
                        Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
                    );
                }
            } else if strength > 0.0 {
                let [top, bottom] =
                    chrome.pick(chrome.hover, ui.visuals().widgets.hovered.weak_bg_fill);
                paint_gradient(
                    ui.painter(),
                    rect,
                    r,
                    [
                        top.gamma_multiply(strength),
                        bottom.gamma_multiply(strength),
                    ],
                );
            }
        }
        crate::settings::UiStyle::ClassicFlash => {
            // Flash 8 / CS3-CS6: sunken bevel well when selected, crisp raised
            // bevel tile when hovered.
            let r = resolved_control_rounding(chrome, 1.5, rect);
            if selected {
                let well = if chrome.dark {
                    mix_premultiplied(chrome.deep_flat, accent, 0.22)
                } else {
                    mix_premultiplied(chrome.panel_flat, accent, 0.25)
                };
                ui.painter().rect_filled(rect, r, well);
                paint_bevel(
                    ui.painter(),
                    rect,
                    true,
                    false,
                    chrome.dark,
                    chrome.stroke_dark,
                );
                // Crisp bottom accent marker bar inside the sunken tool well.
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        pos2(rect.left() + 2.0, rect.bottom() - 2.5),
                        pos2(rect.right() - 2.0, rect.bottom() - 1.0),
                    ),
                    0.0,
                    accent,
                );
            } else if strength > 0.05 {
                let fill = chrome.pick(chrome.hover, ui.visuals().widgets.hovered.weak_bg_fill);
                paint_gradient(
                    ui.painter(),
                    rect,
                    r,
                    [
                        fill[0].gamma_multiply(strength),
                        fill[1].gamma_multiply(strength),
                    ],
                );
                paint_bevel(
                    ui.painter(),
                    rect,
                    false,
                    false,
                    chrome.dark,
                    chrome.stroke_dark,
                );
            }
        }
        crate::settings::UiStyle::ProStudio => {
            let r = resolved_control_rounding(chrome, 2.0, rect);
            if selected {
                let fill = mix_premultiplied(chrome.panel_flat, accent, 0.24);
                ui.painter().rect_filled(rect, r, fill);
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, accent.gamma_multiply(0.85)),
                );
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        pos2(rect.left() + 1.0, rect.top() + 3.0),
                        pos2(rect.left() + 3.0, rect.bottom() - 3.0),
                    ),
                    0.0,
                    accent,
                );
            } else if strength > 0.05 {
                ui.painter().rect_filled(
                    rect,
                    r,
                    chrome.panel_flat.gamma_multiply(0.55 * strength),
                );
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, chrome.stroke_dark.gamma_multiply(strength)),
                );
            }
        }
        crate::settings::UiStyle::RetroBevel => {
            // Macromedia MX / Win2000 hard 3D double-bevel button.
            let r = resolved_control_rounding(chrome, 0.0, rect);
            if selected {
                let well = mix_premultiplied(chrome.deep_flat, accent, 0.28);
                ui.painter().rect_filled(rect, r, well);
                paint_bevel(
                    ui.painter(),
                    rect,
                    true,
                    true,
                    chrome.dark,
                    chrome.stroke_dark,
                );
            } else if strength > 0.05 {
                ui.painter()
                    .rect_filled(rect, r, chrome.panel_flat.gamma_multiply(strength));
                paint_bevel(
                    ui.painter(),
                    rect,
                    false,
                    true,
                    chrome.dark,
                    chrome.stroke_dark,
                );
            } else {
                ui.painter()
                    .rect_filled(rect, r, chrome.panel_flat.gamma_multiply(0.45));
                paint_bevel(
                    ui.painter(),
                    rect,
                    false,
                    false,
                    chrome.dark,
                    chrome.stroke_dark,
                );
            }
        }
        crate::settings::UiStyle::MinimalFlat => {
            let r = resolved_control_rounding(chrome, 4.0, rect);
            if selected {
                let fill = mix_premultiplied(chrome.window_flat, accent, 0.26);
                ui.painter().rect_filled(rect, r, fill);
            } else if strength > 0.03 {
                let wash = mix_premultiplied(chrome.window_flat, chrome.text, 0.09);
                ui.painter()
                    .rect_filled(rect, r, wash.gamma_multiply(strength));
            }
        }
        crate::settings::UiStyle::GlassSoft => {
            let r = resolved_control_rounding(chrome, rounding.max(7.5), rect);
            let rim = if chrome.dark {
                Color32::from_white_alpha(50)
            } else {
                Color32::from_white_alpha(190)
            };
            if selected {
                let stops = [
                    mix_premultiplied(chrome.panel_flat, accent, 0.36),
                    mix_premultiplied(chrome.window_flat, accent, 0.22),
                ];
                paint_gradient(ui.painter(), rect, r, stops);
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, accent.gamma_multiply(0.75)),
                );
                if rect.width() > r * 1.6 + 4.0 {
                    ui.painter().line_segment(
                        [
                            pos2(rect.left() + r * 0.7, rect.top() + 1.2),
                            pos2(rect.right() - r * 0.7, rect.top() + 1.2),
                        ],
                        Stroke::new(1.0_f32, rim),
                    );
                }
            } else if strength > 0.03 {
                let fill = mix_premultiplied(
                    chrome.panel_flat,
                    Color32::WHITE,
                    if chrome.dark { 0.08 } else { 0.35 },
                );
                ui.painter()
                    .rect_filled(rect, r, fill.gamma_multiply(0.75 * strength));
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, rim.gamma_multiply(0.55 * strength)),
                );
            }
        }
        crate::settings::UiStyle::Industrial => {
            let r = resolved_control_rounding(chrome, 1.0, rect);
            if selected {
                let well = mix_premultiplied(chrome.deep_flat, accent, 0.16);
                ui.painter().rect_filled(rect, r, well);
                ui.painter()
                    .rect_stroke(rect, r, Stroke::new(1.0_f32, chrome.stroke_dark));
                // Glowing hardware LED strip across the top of the keycap.
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        pos2(rect.left() + 2.0, rect.top() + 1.0),
                        pos2(rect.right() - 2.0, rect.top() + 3.0),
                    ),
                    0.0,
                    accent,
                );
            } else if strength > 0.05 {
                ui.painter()
                    .rect_filled(rect, r, chrome.deep_flat.gamma_multiply(0.6 * strength));
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, accent.gamma_multiply(0.55 * strength)),
                );
            } else {
                ui.painter().rect_stroke(
                    rect,
                    r,
                    Stroke::new(1.0_f32, chrome.stroke_dark.gamma_multiply(0.4)),
                );
            }
        }
    }
}

/// 0…1: how lit a control is, eased so the pointer passing over a row of
/// buttons leaves a short glow instead of a blink.
pub(crate) fn hover_strength(ui: &Ui, response: &Response) -> f32 {
    let lit = response.hovered() || response.has_focus() || response.is_pointer_button_down_on();
    ui.ctx()
        .animate_bool_with_time(response.id.with("lit"), lit, 0.12)
}

/// A tool or icon button's surface: selection gradient, or the eased hover.
pub(crate) fn paint_control(
    ui: &Ui,
    response: &Response,
    rect: Rect,
    rounding: f32,
    selected: bool,
) {
    let strength = hover_strength(ui, response);
    paint_button_surface(ui, rect, rounding, selected, strength);
}

pub(crate) fn icon_button_enabled(ui: &mut Ui, enabled: bool, icon: Icon, label: &str) -> Response {
    ui.add_enabled_ui(enabled, |ui| icon_control(ui, icon, label, false))
        .inner
}

pub(crate) fn icon_toggle(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    icon_control(ui, icon, label, selected)
}

/// Side of an icon control meant for a fingertip rather than a mouse.
pub(crate) const TOUCH_CONTROL_SIZE: f32 = 40.0;

pub(crate) fn touch_icon_button(ui: &mut Ui, enabled: bool, icon: Icon, label: &str) -> Response {
    ui.add_enabled_ui(enabled, |ui| {
        icon_control_sized(ui, icon, label, false, TOUCH_CONTROL_SIZE)
    })
    .inner
}

pub(crate) fn touch_icon_toggle(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    icon_control_sized(ui, icon, label, selected, TOUCH_CONTROL_SIZE)
}

pub(crate) fn sized_icon_toggle(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    selected: bool,
    size: f32,
) -> Response {
    icon_control_sized(ui, icon, label, selected, size)
}

pub(crate) fn sized_icon_button(ui: &mut Ui, icon: Icon, label: &str, size: f32) -> Response {
    icon_control_sized(ui, icon, label, false, size)
}

fn icon_control(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    icon_control_sized(ui, icon, label, selected, ICON_CONTROL_SIZE)
}

fn icon_control_sized(ui: &mut Ui, icon: Icon, label: &str, selected: bool, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, selected, label));
    if ui.is_rect_visible(rect) {
        let rounding = (size * 0.24).round();
        let body = rect.shrink(1.0);
        paint_control(ui, &response, body, rounding, selected);
        let color = if selected {
            ui.visuals().selection.stroke.color
        } else if response.hovered() {
            ui.visuals().widgets.hovered.fg_stroke.color
        } else {
            ui.style().interact(&response).fg_stroke.color
        };
        let glyph = size * 16.0 / ICON_CONTROL_SIZE;
        // A pressed button sinks by half a point.
        let sink = if response.is_pointer_button_down_on() {
            vec2(0.0, 0.5)
        } else {
            egui::Vec2::ZERO
        };
        paint_icon(
            ui.painter(),
            Rect::from_center_size(rect.center() + sink, vec2(glyph, glyph)),
            icon,
            color,
        );
        if response.has_focus() {
            ui.painter()
                .rect_stroke(body, rounding, ui.visuals().selection.stroke);
        }
    }
    response
        .on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(crate) fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(16.0, 24.0), Sense::hover());
        paint_icon(
            ui.painter(),
            rect.shrink2(vec2(0.0, 4.0)),
            Icon::Search,
            ui.visuals().weak_text_color(),
        );
        let has_text = !text.is_empty();
        let clear_width = if has_text {
            ICON_CONTROL_SIZE + ui.spacing().item_spacing.x
        } else {
            0.0
        };
        // TextEdit's desired_width excludes its margins. Reserve those as well
        // as the trailing button and gap so the entire row fits its viewport.
        let margin = egui::Margin::symmetric(4.0, 2.0);
        let width = (ui.available_width() - clear_width - margin.sum().x).max(24.0);
        let mut response = ui.add(
            egui::TextEdit::singleline(text)
                .margin(margin)
                .hint_text(hint)
                .desired_width(width),
        );
        if response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            text.clear();
            response.mark_changed();
            response.surrender_focus();
        }
        if has_text && icon_button(ui, Icon::Close, "clear search").clicked() {
            text.clear();
            response.mark_changed();
            response.request_focus();
        }
        response
    })
    .inner
}

pub(crate) fn name_button(ui: &mut Ui, text: &str, selected: bool, width: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(1.0), 26.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, selected, text)
    });
    if ui.is_rect_visible(rect) {
        if selected || response.hovered() || response.has_focus() {
            let fill = if selected {
                blend(
                    ui.visuals().panel_fill,
                    ui.visuals().selection.bg_fill,
                    0.22,
                )
            } else {
                ui.style().interact(&response).weak_bg_fill
            };
            ui.painter().rect_filled(rect, 4.0, fill);
        }
        if selected {
            ui.painter().rect_filled(
                Rect::from_min_max(rect.left_bottom() - vec2(0.0, 2.0), rect.right_bottom()),
                1.0,
                ui.visuals().selection.bg_fill,
            );
        }
        clipped_label(
            ui.painter(),
            rect.shrink2(vec2(6.0, 1.0)),
            text,
            egui::FontId::proportional(13.0),
            ui.visuals().text_color(),
        );
    }
    response
        .on_hover_text(text)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// An on/off switch for a settings row: the track fills with the accent as
/// it turns on, and the knob slides across with the theme's easing.
pub(crate) fn toggle_switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(vec2(34.0, 18.0), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, *on, ""));
    if ui.is_rect_visible(rect) {
        paint_switch(ui, &response, rect, *on, false);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A compact switch with its label to the right, the inspector panels'
/// stand-in for egui's checkbox. Clicking the label flips it too.
pub(crate) fn switch(ui: &mut Ui, on: &mut bool, text: &str) -> Response {
    switch_mixed(ui, on, false, text)
}

/// `switch`, with the knob parked in the middle while `mixed`: the selected
/// things disagree.
pub(crate) fn switch_mixed(ui: &mut Ui, on: &mut bool, mixed: bool, text: &str) -> Response {
    let track = vec2(28.0, 16.0);
    const GAP: f32 = 6.0;
    let galley = (!text.is_empty()).then(|| {
        ui.painter().layout_no_wrap(
            text.to_owned(),
            egui::TextStyle::Body.resolve(ui.style()),
            ui.visuals().text_color(),
        )
    });
    let width = track.x + galley.as_ref().map_or(0.0, |galley| GAP + galley.size().x);
    let height = ui.spacing().interact_size.y.clamp(track.y, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, *on, text));
    if ui.is_rect_visible(rect) {
        let track = Rect::from_min_size(pos2(rect.left(), rect.center().y - track.y * 0.5), track);
        paint_switch(ui, &response, track, *on, mixed);
        if let Some(galley) = galley {
            let color = if response.hovered() {
                ui.visuals().strong_text_color()
            } else {
                ui.visuals().text_color()
            };
            let at = pos2(track.right() + GAP, rect.center().y - galley.size().y * 0.5);
            ui.painter().galley(at, galley, color);
        }
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The theme's accent, or egui's selection colour before a theme is applied.
fn accent(ui: &Ui) -> Color32 {
    match chrome(ui.ctx()).accent {
        Color32::TRANSPARENT => ui.visuals().selection.bg_fill,
        accent => accent,
    }
}

fn paint_switch(ui: &Ui, response: &Response, rect: Rect, on: bool, mixed: bool) {
    let how_on = ui.ctx().animate_bool(response.id, on);
    let how_on = if mixed { 0.5 } else { how_on };
    let accent = accent(ui);
    let radius = rect.height() * 0.5;
    let track = blend(ui.visuals().extreme_bg_color, accent, how_on);
    let edge = if response.hovered() || response.has_focus() {
        ui.visuals().widgets.hovered.bg_stroke
    } else {
        ui.visuals().widgets.inactive.bg_stroke
    };
    ui.painter().rect(rect, radius, track, edge);
    let knob = blend(
        ui.visuals().widgets.inactive.fg_stroke.color,
        crate::theme::on_accent(accent),
        how_on,
    );
    let x = egui::lerp(rect.left() + radius..=rect.right() - radius, how_on);
    ui.painter()
        .circle_filled(pos2(x, rect.center().y), radius - 3.0, knob);
}

/// A section title in an inspector panel, styled by `chrome.ui_style`.
/// Put buttons after it in the same row when the section has actions.
pub(crate) fn section_title(ui: &mut Ui, title: &str) -> Response {
    let color = ui.visuals().strong_text_color();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
    let size = vec2(galley.size().x + 12.0, galley.size().y.max(18.0));
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let ch = chrome(ui.ctx());
        match ch.ui_style {
            crate::settings::UiStyle::Modern => {
                let tick = Rect::from_center_size(
                    pos2(rect.left() + 1.5, rect.center().y),
                    vec2(3.0, 12.0),
                );
                ui.painter().rect_filled(tick, 1.5, accent(ui));
                let at = pos2(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
            crate::settings::UiStyle::ClassicFlash | crate::settings::UiStyle::RetroBevel => {
                // Classic Flash small right-pointing disclosure triangle before title.
                let cy = rect.center().y;
                let lx = rect.left() + 2.0;
                ui.painter().add(Shape::convex_polygon(
                    vec![pos2(lx, cy - 3.5), pos2(lx + 5.0, cy), pos2(lx, cy + 3.5)],
                    accent(ui),
                    Stroke::NONE,
                ));
                let at = pos2(rect.left() + 11.0, cy - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
            crate::settings::UiStyle::ProStudio => {
                let tick = Rect::from_center_size(
                    pos2(rect.left() + 1.5, rect.center().y),
                    vec2(2.0, 14.0),
                );
                ui.painter().rect_filled(tick, 0.0, accent(ui));
                let at = pos2(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
            crate::settings::UiStyle::MinimalFlat => {
                ui.painter().circle_filled(
                    pos2(rect.left() + 3.0, rect.center().y),
                    2.4,
                    accent(ui),
                );
                let at = pos2(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
            crate::settings::UiStyle::GlassSoft => {
                let pill = Rect::from_center_size(
                    pos2(rect.left() + 2.5, rect.center().y),
                    vec2(4.0, 12.0),
                );
                ui.painter().rect_filled(pill, 2.0, accent(ui));
                let at = pos2(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
            crate::settings::UiStyle::Industrial => {
                let led = Rect::from_center_size(
                    pos2(rect.left() + 3.0, rect.center().y),
                    vec2(4.5, 4.5),
                );
                ui.painter().rect_filled(led, 0.0, accent(ui));
                let at = pos2(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(at, galley, color);
            }
        }
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
    response
}

/// Opens a section of an inspector panel, styled by `chrome.ui_style`.
pub(crate) fn section_header(ui: &mut Ui, title: &str) {
    // In a row, a rule to the edge would push what follows past it, and a
    // window sized to its contents would widen every frame to fit.
    if ui.layout().is_horizontal() {
        section_title(ui, title);
        return;
    }
    let ch = chrome(ui.ctx());
    match ch.ui_style {
        crate::settings::UiStyle::Modern => {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                section_title(ui, title);
                let width = ui.available_width().max(0.0);
                let (rect, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
                ui.painter().hline(
                    rect.x_range(),
                    rect.center().y.round() + 0.5,
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
            });
            ui.add_space(2.0);
        }
        crate::settings::UiStyle::ClassicFlash => {
            // Classic Macromedia/Flash CS3-CS6 full-width shaded inspector header bar.
            ui.add_space(5.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let color = ui.visuals().strong_text_color();
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
            let height = (galley.size().y + 6.0).max(21.0);
            let width = ui.available_width().max(galley.size().x + 20.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                let stops = ch.pick(ch.bar, ch.panel_flat);
                paint_gradient(ui.painter(), rect, 1.0, stops);
                paint_bevel(ui.painter(), rect, false, false, ch.dark, ch.stroke_dark);
                let cy = rect.center().y;
                let lx = rect.left() + 6.0;
                ui.painter().add(Shape::convex_polygon(
                    vec![pos2(lx, cy - 3.5), pos2(lx + 5.0, cy), pos2(lx, cy + 3.5)],
                    accent(ui),
                    Stroke::NONE,
                ));
                ui.painter().galley(
                    pos2(rect.left() + 16.0, cy - galley.size().y * 0.5),
                    galley,
                    color,
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
        crate::settings::UiStyle::ProStudio => {
            // Crisp recessed studio subheader strip with left accent bar and bottom rule.
            ui.add_space(5.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let color = ui.visuals().strong_text_color();
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
            let height = (galley.size().y + 5.0).max(20.0);
            let width = ui.available_width().max(galley.size().x + 16.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    mix_premultiplied(ch.window_flat, ch.panel_flat, 0.65),
                );
                ui.painter().rect_filled(
                    Rect::from_min_max(rect.left_top(), pos2(rect.left() + 3.0, rect.bottom())),
                    0.0,
                    accent(ui),
                );
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, ch.stroke_dark),
                );
                ui.painter().galley(
                    pos2(rect.left() + 9.0, rect.center().y - galley.size().y * 0.5),
                    galley,
                    color,
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
        crate::settings::UiStyle::RetroBevel => {
            // Bold classic MX / Win2000 title bar filled with the theme's accent.
            ui.add_space(5.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let bar_accent = accent(ui);
            let ink = crate::theme::on_accent(bar_accent);
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, ink);
            let height = (galley.size().y + 5.0).max(20.0);
            let width = ui.available_width().max(galley.size().x + 16.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                let stops = [
                    mix_premultiplied(bar_accent, Color32::WHITE, 0.14),
                    mix_premultiplied(bar_accent, Color32::BLACK, 0.18),
                ];
                paint_gradient(ui.painter(), rect, 0.0, stops);
                paint_bevel(ui.painter(), rect, false, false, ch.dark, ch.stroke_dark);
                ui.painter().galley(
                    pos2(rect.left() + 7.0, rect.center().y - galley.size().y * 0.5),
                    galley,
                    ink,
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
        crate::settings::UiStyle::MinimalFlat => {
            // Swiss flat hairline header with quiet bottom rule and accent dot.
            ui.add_space(7.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let color = ui.visuals().strong_text_color();
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
            let height = (galley.size().y + 6.0).max(20.0);
            let width = ui.available_width().max(galley.size().x + 16.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                let cy = rect.center().y - 1.5;
                ui.painter()
                    .circle_filled(pos2(rect.left() + 3.0, cy), 2.3, accent(ui));
                ui.painter().galley(
                    pos2(rect.left() + 10.0, cy - galley.size().y * 0.5),
                    galley,
                    color,
                );
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, ch.stroke_dark.gamma_multiply(0.35)),
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
        crate::settings::UiStyle::GlassSoft => {
            // Rounded frosted capsule header with luminous specular top highlight.
            ui.add_space(6.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let color = ui.visuals().strong_text_color();
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
            let height = (galley.size().y + 7.0).max(22.0);
            let width = ui.available_width().max(galley.size().x + 20.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                let r = 7.0_f32;
                let tint = mix_premultiplied(ch.panel_flat, accent(ui), 0.14);
                ui.painter().rect_filled(rect, r, tint);
                let rim = if ch.dark {
                    Color32::from_white_alpha(38)
                } else {
                    Color32::from_white_alpha(180)
                };
                ui.painter()
                    .rect_stroke(rect, r, Stroke::new(1.0_f32, rim.gamma_multiply(0.55)));
                let pill = Rect::from_center_size(
                    pos2(rect.left() + 7.5, rect.center().y),
                    vec2(3.5, 11.0),
                );
                ui.painter().rect_filled(pill, 1.75, accent(ui));
                ui.painter().galley(
                    pos2(rect.left() + 15.0, rect.center().y - galley.size().y * 0.5),
                    galley,
                    color,
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
        crate::settings::UiStyle::Industrial => {
            // Recessed broadcast console bar with square accent status LED.
            ui.add_space(5.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let color = ui.visuals().strong_text_color();
            let galley = ui.painter().layout_no_wrap(title.to_owned(), font, color);
            let height = (galley.size().y + 5.0).max(20.0);
            let width = ui.available_width().max(galley.size().x + 18.0);
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            if ui.is_rect_visible(rect) {
                ui.painter().rect_filled(rect, 0.0, ch.deep_flat);
                ui.painter()
                    .rect_stroke(rect, 0.0, Stroke::new(1.0_f32, ch.stroke_dark));
                let led = Rect::from_center_size(
                    pos2(rect.left() + 7.5, rect.center().y),
                    vec2(4.5, 4.5),
                );
                ui.painter().rect_filled(led, 0.0, accent(ui));
                ui.painter().galley(
                    pos2(rect.left() + 15.0, rect.center().y - galley.size().y * 0.5),
                    galley,
                    color,
                );
            }
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, title));
            ui.add_space(3.0);
        }
    }
}

/// Spacing for the inspector panels (Properties, Library): a little more
/// air between rows than egui's default.
pub(crate) fn inspector_style(ui: &mut Ui) {
    let spacing = ui.spacing_mut();
    spacing.item_spacing = vec2(6.0, 6.0);
    spacing.interact_size.y = spacing.interact_size.y.min(24.0);
}

/// Allocate the entire grid, but interact with and paint only visible rows.
/// The source rectangle remains available even before it has scrolled on screen.
pub(crate) fn preview_card_grid(
    ui: &mut Ui,
    count: usize,
    source_index: Option<usize>,
    mut paint_card: impl FnMut(&mut Ui, usize, Rect),
) -> Option<Rect> {
    if count == 0 {
        return None;
    }
    let width = ui.available_width().max(56.0);
    let gap = ui.spacing().item_spacing.x.max(8.0);
    let columns = (((width + gap) / (84.0 + gap)).floor() as usize).max(1);
    let size = ((width - gap * columns.saturating_sub(1) as f32) / columns as f32).max(56.0);
    let rows = count.div_ceil(columns);
    // A square preview over a strip for the name.
    let card_height = size + CARD_FOOTER;
    let (stride_x, stride_y) = (size + gap, card_height + gap);
    let height = rows as f32 * stride_y - gap + CARD_LIFT;
    let (grid, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let card_rect = |index: usize| {
        Rect::from_min_size(
            grid.min
                + vec2(
                    (index % columns) as f32 * stride_x,
                    (index / columns) as f32 * stride_y + CARD_LIFT,
                ),
            vec2(size, card_height),
        )
    };
    let stride = stride_y;
    let source_rect = source_index.filter(|index| *index < count).map(card_rect);
    let visible = grid.intersect(ui.clip_rect());
    if visible.is_positive() {
        let first_row =
            (((visible.top() - grid.top()) / stride).floor().max(0.0) as usize).min(rows);
        let last_row =
            (((visible.bottom() - grid.top()) / stride).floor().max(0.0) as usize + 1).min(rows);
        for index in first_row * columns..(last_row * columns).min(count) {
            let rect = card_rect(index);
            if ui.is_rect_visible(rect) {
                // A child UI gives each visible cell a stable ID without
                // advancing the parent cursor beyond the allocated grid.
                let mut card_ui = ui.child_ui_with_id_source(rect, *ui.layout(), index);
                paint_card(&mut card_ui, index, rect);
            }
        }
    }
    source_rect
}

/// The strip under a card's preview that holds its name.
const CARD_FOOTER: f32 = 20.0;
/// How far a card rises under the pointer; the grid leaves room above.
const CARD_LIFT: f32 = 2.0;

/// How far along a card's hover, press and pick are, eased.
fn card_motion(ui: &Ui, response: &Response, selected: bool) -> (f32, f32, f32) {
    let ctx = ui.ctx();
    let hover = ctx.animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.14);
    let press = ctx.animate_bool_with_time(
        response.id.with("press"),
        response.is_pointer_button_down_on(),
        0.08,
    );
    let pick = ctx.animate_bool_with_time(response.id.with("pick"), selected, 0.2);
    (hover, press, pick)
}

/// Where a card is drawn this frame: lifted by the pointer, pressed in a
/// little while held.
fn card_shape(rect: Rect, hover: f32, press: f32) -> Rect {
    let lifted = rect.translate(vec2(0.0, -CARD_LIFT * hover * (1.0 - press)));
    let shrink = press * 0.025;
    Rect::from_center_size(lifted.center(), lifted.size() * (1.0 - shrink))
}

/// The preview's square in a card drawn at `card`.
fn card_preview(card: Rect) -> Rect {
    Rect::from_min_max(
        card.min + vec2(4.0, 4.0),
        pos2(card.right() - 4.0, card.bottom() - CARD_FOOTER),
    )
}

/// A card in a preview grid: a picture over its name. It lifts and throws a
/// shadow under the pointer, sinks a touch when pressed, and the chosen
/// one wears an accent ring and a check. Draw the preview into the rect
/// this returns, then finish the card with [`preview_card_overlay`].
pub(crate) fn preview_card_at(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    rect: Rect,
) -> (Response, Rect) {
    let response = ui.interact(rect, ui.id().with("preview_card"), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, selected, label)
    });
    let (hover, press, pick) = card_motion(ui, &response, selected);
    let card = card_shape(rect, hover, press);
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let accent = visuals.selection.stroke.color;
        let painter = ui.painter_at(rect.expand(6.0));
        let shadow = Color32::from_black_alpha((24.0 + 46.0 * hover) as u8);
        painter.rect_filled(
            card.translate(vec2(0.0, 1.5 + 2.0 * hover))
                .expand(0.5 + hover),
            8.0,
            shadow,
        );
        let base = visuals.widgets.inactive.weak_bg_fill;
        let fill = blend(
            blend(base, visuals.widgets.hovered.weak_bg_fill, hover),
            accent,
            0.12 * pick,
        );
        let edge = blend(
            visuals.widgets.noninteractive.bg_stroke.color,
            accent,
            (0.55 * hover).max(pick),
        );
        painter.rect(card, 7.0, fill, Stroke::new(1.0_f32, edge));
        // A well for the picture, a shade darker than the card.
        painter.rect_filled(
            card_preview(card).expand(1.0),
            5.0,
            visuals.extreme_bg_color,
        );
        let text = blend(visuals.text_color(), accent, pick);
        clipped_label(
            &painter,
            Rect::from_min_max(
                pos2(card.left() + 7.0, card.bottom() - CARD_FOOTER + 1.0),
                pos2(card.right() - 7.0, card.bottom() - 1.0),
            ),
            label,
            egui::FontId::proportional(11.5),
            text,
        );
    }
    (
        response
            .on_hover_text(label)
            .on_hover_cursor(egui::CursorIcon::PointingHand),
        card_preview(card),
    )
}

/// Finishes a card over the preview drawn into it: rounds the picture's
/// corners into the card, and rings and checks the chosen one.
pub(crate) fn preview_card_overlay(ui: &Ui, response: &Response, rect: Rect, selected: bool) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let (hover, press, pick) = card_motion(ui, response, selected);
    let card = card_shape(rect, hover, press);
    let visuals = ui.visuals();
    let accent = visuals.selection.stroke.color;
    let painter = ui.painter_at(rect.expand(6.0));
    let preview = card_preview(card);
    // The picture's square corners, tucked under the well's rounded edge.
    painter.rect_stroke(
        preview.expand(1.5),
        5.5,
        Stroke::new(2.0_f32, visuals.extreme_bg_color),
    );
    if hover > 0.01 && pick < 0.99 {
        painter.rect_stroke(
            preview.expand(0.5),
            4.5,
            Stroke::new(1.0_f32, accent.gamma_multiply(0.45 * hover)),
        );
    }
    if pick > 0.01 {
        painter.rect_stroke(
            card.expand(1.5 * pick),
            8.5,
            Stroke::new(2.0_f32, accent.gamma_multiply(pick)),
        );
        // The check, popping in with a little overshoot.
        let pop = {
            let t = pick;
            let back = 1.6;
            1.0 + (back + 1.0) * (t - 1.0).powi(3) + back * (t - 1.0).powi(2)
        };
        let center = pos2(preview.right() - 7.0, preview.top() + 7.0);
        let radius = 7.0 * pop;
        painter.circle_filled(
            center + vec2(0.0, 1.0),
            radius + 1.0,
            Color32::from_black_alpha(60),
        );
        painter.circle_filled(center, radius, accent);
        let ink = if accent.r() as u32 + accent.g() as u32 + accent.b() as u32 > 520 {
            Color32::from_gray(20)
        } else {
            Color32::WHITE
        };
        painter.add(Shape::line(
            vec![
                center + vec2(-3.2, 0.2) * pop,
                center + vec2(-0.9, 2.5) * pop,
                center + vec2(3.3, -2.3) * pop,
            ],
            Stroke::new(1.7_f32 * pop.min(1.0), ink),
        ));
    }
}

/// Pixel-based ellipsis: long names use all available room without covering controls.
pub(crate) fn clipped_label(
    painter: &Painter,
    rect: Rect,
    text: &str,
    font: egui::FontId,
    color: Color32,
) {
    if rect.width() <= 2.0 {
        return;
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap.max_width = rect.width();
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = painter.layout_job(job);
    painter.with_clip_rect(rect).galley(
        pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
}

/// The editor's icons: one colour in two strengths, an outline over a soft
/// fill of the same colour, with round line ends. They are drawn on a unit
/// square, so they stay sharp at any size.
pub(crate) fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let p = |x: f32, y: f32| {
        pos2(
            rect.left() + x * rect.width(),
            rect.top() + y * rect.height(),
        )
    };
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(p(x0, y0), p(x1, y1));
    let unit = rect.width().min(rect.height());
    let width = (unit * 0.095).clamp(1.25, 2.6);
    let stroke = Stroke::new(width, color);
    let thin = Stroke::new(width * 0.75, color);
    let tint = color.gamma_multiply(0.30);
    let cap = |at: Pos2| {
        painter.circle_filled(at, width * 0.5, color);
    };
    // An open stroke with round ends.
    let path = |points: &[(f32, f32)]| {
        let points: Vec<Pos2> = points.iter().map(|&(x, y)| p(x, y)).collect();
        if let (Some(first), Some(last)) = (points.first(), points.last()) {
            cap(*first);
            cap(*last);
        }
        painter.add(Shape::line(points, stroke));
    };
    let line = |a: (f32, f32), b: (f32, f32)| path(&[a, b]);
    // A closed outline over a soft fill: the body of most icons.
    let body = |points: &[(f32, f32)]| {
        painter.add(Shape::convex_polygon(
            points.iter().map(|&(x, y)| p(x, y)).collect(),
            tint,
            stroke,
        ));
    };
    let solid = |points: &[(f32, f32)]| {
        painter.add(Shape::convex_polygon(
            points.iter().map(|&(x, y)| p(x, y)).collect(),
            color,
            Stroke::NONE,
        ));
    };
    let dot = |x: f32, y: f32, radius: f32| painter.circle_filled(p(x, y), unit * radius, color);
    let ring = |x: f32, y: f32, radius: f32| painter.circle(p(x, y), unit * radius, tint, stroke);
    let card = |rect: Rect| painter.rect(rect, unit * 0.08, tint, stroke);
    // The small "+" in the lower right of the "new ..." icons.
    let plus = || {
        line((0.78, 0.63), (0.78, 0.93));
        line((0.63, 0.78), (0.93, 0.78));
    };
    match icon {
        Icon::Add => {
            line((0.5, 0.2), (0.5, 0.8));
            line((0.2, 0.5), (0.8, 0.5));
        }
        Icon::Close => {
            line((0.28, 0.28), (0.72, 0.72));
            line((0.72, 0.28), (0.28, 0.72));
        }
        Icon::Check => path(&[(0.18, 0.52), (0.41, 0.74), (0.82, 0.28)]),
        Icon::Rename => {
            body(&[(0.30, 0.56), (0.62, 0.24), (0.80, 0.42), (0.48, 0.74)]);
            solid(&[(0.27, 0.59), (0.45, 0.77), (0.15, 0.87)]);
            line((0.55, 0.31), (0.73, 0.49));
        }
        Icon::Delete => {
            line((0.16, 0.27), (0.84, 0.27));
            path(&[(0.39, 0.26), (0.42, 0.15), (0.58, 0.15), (0.61, 0.26)]);
            body(&[(0.25, 0.35), (0.75, 0.35), (0.70, 0.86), (0.30, 0.86)]);
            line((0.43, 0.48), (0.43, 0.73));
            line((0.57, 0.48), (0.57, 0.73));
        }
        Icon::Import => {
            painter.rect_filled(r(0.14, 0.66, 0.86, 0.84), 0.0, tint);
            path(&[(0.14, 0.58), (0.14, 0.84), (0.86, 0.84), (0.86, 0.58)]);
            line((0.5, 0.14), (0.5, 0.62));
            path(&[(0.32, 0.45), (0.5, 0.63), (0.68, 0.45)]);
        }
        Icon::Home => {
            body(&[
                (0.16, 0.46),
                (0.5, 0.16),
                (0.84, 0.46),
                (0.84, 0.86),
                (0.16, 0.86),
            ]);
            painter.rect_filled(r(0.42, 0.60, 0.58, 0.86), unit * 0.03, color);
        }
        Icon::Grip => {
            for x in [0.36, 0.64] {
                for y in [0.26, 0.5, 0.74] {
                    dot(x, y, 0.075);
                }
            }
        }
        Icon::Search => {
            ring(0.43, 0.43, 0.25);
            let heavy = Stroke::new(width * 1.5, color);
            painter.line_segment([p(0.62, 0.62), p(0.84, 0.84)], heavy);
            painter.circle_filled(p(0.84, 0.84), width * 0.75, color);
        }
        Icon::Camera => {
            card(r(0.08, 0.28, 0.64, 0.74));
            solid(&[(0.68, 0.44), (0.92, 0.30), (0.92, 0.72), (0.68, 0.58)]);
            dot(0.22, 0.40, 0.05);
        }
        Icon::Play => solid(&[(0.30, 0.17), (0.84, 0.5), (0.30, 0.83)]),
        Icon::Pause => {
            painter.rect_filled(r(0.26, 0.18, 0.42, 0.82), unit * 0.05, color);
            painter.rect_filled(r(0.58, 0.18, 0.74, 0.82), unit * 0.05, color);
        }
        Icon::Previous | Icon::Back => path(&[(0.62, 0.20), (0.34, 0.5), (0.62, 0.80)]),
        Icon::Next => path(&[(0.38, 0.20), (0.66, 0.5), (0.38, 0.80)]),
        Icon::First => {
            line((0.24, 0.20), (0.24, 0.80));
            solid(&[(0.78, 0.20), (0.36, 0.5), (0.78, 0.80)]);
        }
        Icon::Last => {
            line((0.76, 0.20), (0.76, 0.80));
            solid(&[(0.22, 0.20), (0.64, 0.5), (0.22, 0.80)]);
        }
        Icon::Onion => {
            painter.circle(
                p(0.37, 0.5),
                unit * 0.27,
                tint,
                Stroke::new(width * 0.8, color.gamma_multiply(0.5)),
            );
            painter.circle_stroke(p(0.63, 0.5), unit * 0.27, stroke);
        }
        Icon::Layer => {
            body(&[(0.10, 0.34), (0.46, 0.16), (0.82, 0.34), (0.46, 0.52)]);
            path(&[(0.10, 0.50), (0.46, 0.68), (0.58, 0.62)]);
            plus();
        }
        Icon::RasterLayer => {
            // A sheet of pixels: a square of cells, every other one lit.
            for row in 0..3 {
                for column in 0..3 {
                    let x = 0.12 + column as f32 * 0.18;
                    let y = 0.16 + row as f32 * 0.18;
                    let cell = r(x, y, x + 0.16, y + 0.16);
                    if (row + column) % 2 == 0 {
                        painter.rect_filled(cell, 0.0, color);
                    } else {
                        painter.rect_filled(cell, 0.0, color.gamma_multiply(0.35));
                    }
                }
            }
            plus();
        }
        Icon::Folder => {
            painter.add(Shape::convex_polygon(
                [
                    (0.10, 0.34),
                    (0.88, 0.34),
                    (0.88, 0.56),
                    (0.62, 0.80),
                    (0.10, 0.80),
                ]
                .iter()
                .map(|&(x, y)| p(x, y))
                .collect(),
                tint,
                Stroke::NONE,
            ));
            path(&[
                (0.60, 0.80),
                (0.10, 0.80),
                (0.10, 0.22),
                (0.36, 0.22),
                (0.45, 0.34),
                (0.88, 0.34),
                (0.88, 0.58),
            ]);
            plus();
        }
        Icon::Mask => {
            ring(0.36, 0.40, 0.24);
            painter.rect_stroke(r(0.34, 0.24, 0.74, 0.62), unit * 0.06, stroke);
            plus();
        }
        Icon::Symbol => {
            body(&[(0.42, 0.10), (0.74, 0.42), (0.42, 0.74), (0.10, 0.42)]);
            plus();
        }
        Icon::Frame | Icon::Keyframe | Icon::BlankKeyframe => {
            card(r(0.10, 0.18, 0.66, 0.66));
            match icon {
                Icon::Keyframe => {
                    dot(0.38, 0.42, 0.10);
                }
                Icon::BlankKeyframe => {
                    painter.circle_stroke(p(0.38, 0.42), unit * 0.10, stroke);
                }
                _ => line((0.27, 0.42), (0.49, 0.42)),
            }
            plus();
        }
        Icon::RemoveFrames | Icon::RemoveColumns => {
            card(r(0.10, 0.16, 0.90, 0.62));
            if icon == Icon::RemoveColumns {
                painter.line_segment([p(0.37, 0.16), p(0.37, 0.62)], thin);
                painter.line_segment([p(0.63, 0.16), p(0.63, 0.62)], thin);
            }
            line((0.32, 0.83), (0.68, 0.83));
        }
        Icon::Tween => {
            dot(0.15, 0.5, 0.10);
            painter.circle_stroke(p(0.85, 0.5), unit * 0.10, stroke);
            line((0.31, 0.5), (0.66, 0.5));
            path(&[(0.54, 0.37), (0.67, 0.5), (0.54, 0.63)]);
        }
        Icon::ShapeTween => {
            painter.rect_filled(r(0.05, 0.38, 0.27, 0.62), unit * 0.03, color);
            painter.circle(p(0.84, 0.5), unit * 0.12, tint, stroke);
            line((0.36, 0.5), (0.61, 0.5));
            path(&[(0.50, 0.38), (0.62, 0.5), (0.50, 0.62)]);
        }
        Icon::Up => {
            line((0.5, 0.82), (0.5, 0.20));
            path(&[(0.27, 0.43), (0.5, 0.20), (0.73, 0.43)]);
        }
        Icon::Down => {
            line((0.5, 0.18), (0.5, 0.80));
            path(&[(0.27, 0.57), (0.5, 0.80), (0.73, 0.57)]);
        }
        Icon::Indent => {
            line((0.14, 0.18), (0.14, 0.82));
            line((0.30, 0.5), (0.84, 0.5));
            path(&[(0.64, 0.30), (0.84, 0.5), (0.64, 0.70)]);
        }
        Icon::Outdent => {
            line((0.86, 0.18), (0.86, 0.82));
            line((0.16, 0.5), (0.70, 0.5));
            path(&[(0.36, 0.30), (0.16, 0.5), (0.36, 0.70)]);
        }
        Icon::Fit => {
            painter.rect_filled(r(0.32, 0.32, 0.68, 0.68), unit * 0.06, tint);
            path(&[(0.14, 0.36), (0.14, 0.14), (0.36, 0.14)]);
            path(&[(0.64, 0.14), (0.86, 0.14), (0.86, 0.36)]);
            path(&[(0.86, 0.64), (0.86, 0.86), (0.64, 0.86)]);
            path(&[(0.36, 0.86), (0.14, 0.86), (0.14, 0.64)]);
        }
        Icon::Menu => {
            for y in [0.28, 0.5, 0.72] {
                line((0.2, y), (0.8, y));
            }
        }
        Icon::Record => {
            painter.circle_filled(p(0.5, 0.5), unit * 0.36, tint);
            dot(0.5, 0.5, 0.22);
        }
        Icon::Undo | Icon::Redo => {
            // A hook bending back to its arrowhead; redo is its mirror.
            let x = |x: f32| if icon == Icon::Undo { x } else { 1.0 - x };
            painter.add(CubicBezierShape::from_points_stroke(
                [
                    p(x(0.80), 0.82),
                    p(x(0.82), 0.46),
                    p(x(0.62), 0.38),
                    p(x(0.26), 0.38),
                ],
                false,
                Color32::TRANSPARENT,
                stroke,
            ));
            cap(p(x(0.80), 0.82));
            path(&[(x(0.40), 0.21), (x(0.23), 0.38), (x(0.40), 0.55)]);
        }
        Icon::Properties => {
            for (y, knob) in [(0.26, 0.34), (0.5, 0.66), (0.74, 0.42)] {
                line((0.14, y), (0.86, y));
                painter.circle(p(knob, y), unit * 0.10, color, Stroke::NONE);
            }
        }
        Icon::Library => {
            // Three books, the last leaning on the others.
            body(&[(0.12, 0.20), (0.30, 0.20), (0.30, 0.84), (0.12, 0.84)]);
            body(&[(0.36, 0.14), (0.54, 0.14), (0.54, 0.84), (0.36, 0.84)]);
            body(&[(0.60, 0.30), (0.76, 0.24), (0.92, 0.80), (0.76, 0.86)]);
            painter.line_segment([p(0.12, 0.34), p(0.30, 0.34)], thin);
            painter.line_segment([p(0.36, 0.28), p(0.54, 0.28)], thin);
        }
        Icon::Tools => {
            body(&[(0.26, 0.10), (0.26, 0.76), (0.74, 0.56)]);
            let tail = Stroke::new(unit * 0.12, color);
            painter.line_segment([p(0.46, 0.64), p(0.58, 0.88)], tail);
            painter.circle_filled(p(0.58, 0.88), unit * 0.06, color);
        }
        Icon::Timeline => {
            card(r(0.06, 0.30, 0.94, 0.70));
            for x in [0.28, 0.5, 0.72] {
                painter.line_segment([p(x, 0.30), p(x, 0.70)], thin);
            }
            dot(0.17, 0.5, 0.07);
            painter.line_segment([p(0.62, 0.16), p(0.62, 0.88)], stroke);
            solid(&[(0.52, 0.08), (0.72, 0.08), (0.62, 0.20)]);
        }
        Icon::Expand => {
            path(&[(0.48, 0.22), (0.22, 0.5), (0.48, 0.78)]);
            path(&[(0.78, 0.22), (0.52, 0.5), (0.78, 0.78)]);
        }
        Icon::Parenting => {
            painter.rect(r(0.12, 0.10, 0.40, 0.34), unit * 0.05, tint, stroke);
            painter.rect(r(0.60, 0.40, 0.88, 0.62), unit * 0.05, tint, stroke);
            painter.rect(r(0.60, 0.70, 0.88, 0.92), unit * 0.05, tint, stroke);
            path(&[(0.26, 0.36), (0.26, 0.81), (0.58, 0.81)]);
            line((0.26, 0.51), (0.58, 0.51));
        }
        Icon::Color => {
            painter.rect(r(0.10, 0.10, 0.62, 0.62), unit * 0.06, tint, stroke);
            painter.rect_stroke(r(0.40, 0.40, 0.90, 0.90), unit * 0.06, stroke);
            painter.rect_stroke(r(0.53, 0.53, 0.77, 0.77), unit * 0.03, thin);
        }
        Icon::Graphics => {
            painter.rect_filled(r(0.08, 0.30, 0.92, 0.84), unit * 0.04, tint);
            path(&[
                (0.08, 0.84),
                (0.08, 0.18),
                (0.36, 0.18),
                (0.45, 0.30),
                (0.92, 0.30),
                (0.92, 0.84),
                (0.08, 0.84),
            ]);
            // A pen stroke between two anchors, one handle pulled out.
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                [p(0.25, 0.70), p(0.36, 0.42), p(0.56, 0.80), p(0.72, 0.50)],
                false,
                Color32::TRANSPARENT,
                stroke,
            ));
            painter.line_segment([p(0.72, 0.50), p(0.82, 0.40)], thin);
            dot(0.25, 0.70, 0.075);
            dot(0.72, 0.50, 0.075);
            dot(0.82, 0.40, 0.045);
        }
    }
}

/// The theme editor's gradient section: every stop of every surface, a
/// preview of each, and a way back to the theme's own.
pub(crate) fn gradient_editor(ui: &mut Ui, theme: &mut crate::settings::Theme) {
    use crate::settings::{ColorRgb, GradientStops};
    let pinned = theme.gradients.is_some();
    let mut gradients = theme.gradients();
    let before = gradients;
    let dim = theme.text_dim.to_color32();
    ui.horizontal(|ui| {
        ui.checkbox(&mut gradients.enabled, "Paint gradients");
        ui.label(
            egui::RichText::new(if pinned {
                "your own stops"
            } else {
                "following the colours above"
            })
            .small()
            .color(dim),
        );
    });
    let edit = |ui: &mut Ui, color: &mut ColorRgb| {
        let mut c = [color.r, color.g, color.b];
        if crate::color_picker::color_edit_button_srgb(ui, &mut c).changed() {
            *color = ColorRgb::new(c[0], c[1], c[2]);
        }
    };
    ui.add_enabled_ui(gradients.enabled, |ui| {
        egui::Grid::new("editor_theme_gradients")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let rows: [(&str, &str, &mut GradientStops); 4] = [
                    (
                        "Bars",
                        "The menu bar, the document tabs and every panel's tab strip.",
                        &mut gradients.bar,
                    ),
                    (
                        "Panels",
                        "Behind each panel's contents. The stage keeps its canvas colour.",
                        &mut gradients.panel,
                    ),
                    (
                        "Hover",
                        "A tool or icon button under the pointer.",
                        &mut gradients.hover,
                    ),
                    (
                        "Selected",
                        "The chosen tool and the toggles that are on.",
                        &mut gradients.selected,
                    ),
                ];
                for (label, hint, stops) in rows {
                    ui.label(label).on_hover_text(hint);
                    ui.horizontal(|ui| {
                        edit(ui, &mut stops.top);
                        let (preview, _) = ui.allocate_exact_size(vec2(72.0, 20.0), Sense::hover());
                        paint_gradient(ui.painter(), preview, 4.0, stops.to_color32());
                        ui.painter().rect_stroke(
                            preview,
                            4.0,
                            Stroke::new(
                                1.0_f32,
                                ui.visuals().widgets.noninteractive.bg_stroke.color,
                            ),
                        );
                        edit(ui, &mut stops.bottom);
                        if ui
                            .small_button("⇅")
                            .on_hover_text("Swap the top and bottom colours")
                            .clicked()
                        {
                            std::mem::swap(&mut stops.top, &mut stops.bottom);
                        }
                    });
                    ui.end_row();
                }
            });
    });
    let mut follow = false;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(pinned, egui::Button::new("Follow the colours"))
            .on_hover_text("Forget these stops: the gradients follow the base colours again")
            .clicked()
        {
            follow = true;
        }
        fn surfaces(gradients: &mut crate::settings::ThemeGradients) -> [&mut GradientStops; 4] {
            [
                &mut gradients.bar,
                &mut gradients.panel,
                &mut gradients.hover,
                &mut gradients.selected,
            ]
        }
        if ui
            .button("Softer")
            .on_hover_text("Bring each pair of stops closer together")
            .clicked()
        {
            for stops in surfaces(&mut gradients) {
                let (top, bottom) = (stops.top, stops.bottom);
                stops.top = crate::settings::blend(top, bottom, 0.25);
                stops.bottom = crate::settings::blend(bottom, top, 0.25);
            }
        }
        if ui
            .button("Stronger")
            .on_hover_text("Push each pair of stops further apart")
            .clicked()
        {
            for stops in surfaces(&mut gradients) {
                let middle = crate::settings::blend(stops.top, stops.bottom, 0.5);
                stops.top = crate::settings::blend(middle, stops.top, 1.35);
                stops.bottom = crate::settings::blend(middle, stops.bottom, 1.35);
            }
        }
    });
    if follow {
        theme.gradients = None;
    } else if gradients != before {
        theme.gradients = Some(gradients);
    }
}
