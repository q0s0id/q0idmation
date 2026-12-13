use egui::epaint::{CubicBezierShape, PathShape};
use egui::{
    pos2, vec2, Color32, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, WidgetInfo,
    WidgetType,
};

use crate::app::{Action, EditorApp};
use crate::state::Tool;

const TOOL_BUTTON_SIZE: f32 = 32.0;
const TOOL_ICON_SIZE: f32 = 19.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ToolIcon {
    SelectPointer,
    Lasso,
    Hand,
    SubselectPointer,
    Pen,
    Pencil,
    Brush,
    Eraser,
    Knife,
    Line,
    Rectangle,
    Oval,
    Polygon,
    Bucket,
    Eyedropper,
    Text,
    Rig,
}

impl ToolIcon {
    const fn for_tool(tool: Tool) -> Self {
        match tool {
            Tool::Select => Self::SelectPointer,
            Tool::Lasso => Self::Lasso,
            Tool::Hand => Self::Hand,
            Tool::Subselect => Self::SubselectPointer,
            Tool::Pen => Self::Pen,
            Tool::Pencil => Self::Pencil,
            Tool::Brush => Self::Brush,
            Tool::Eraser => Self::Eraser,
            Tool::Knife => Self::Knife,
            Tool::Line => Self::Line,
            Tool::Rectangle => Self::Rectangle,
            Tool::Oval => Self::Oval,
            Tool::Polygon => Self::Polygon,
            Tool::Bucket => Self::Bucket,
            Tool::Eyedropper => Self::Eyedropper,
            Tool::Text => Self::Text,
            Tool::Rig => Self::Rig,
        }
    }
}

pub fn render(app: &mut EditorApp, ui: &mut Ui) {
    let three = app.state.project_uses_3d();
    let raster = crate::raster::offered(&app.state.project);
    let style = app.settings.theme.toolbar_style;
    match style {
        crate::settings::ToolbarStyle::ClassicTwoColumn => {
            render_classic_two_column(app, ui, raster, three);
            return;
        }
        crate::settings::ToolbarStyle::FramedRack => {
            render_framed_rack(app, ui, raster, three);
            return;
        }
        crate::settings::ToolbarStyle::LabeledDock => {
            render_labeled_dock(app, ui, raster, three);
            return;
        }
        crate::settings::ToolbarStyle::FloatingPills => {
            render_floating_pills(app, ui, raster, three);
            return;
        }
        crate::settings::ToolbarStyle::Auto | crate::settings::ToolbarStyle::CompactStrip => {}
    }
    if ui.available_width() >= 90.0 {
        ui.horizontal_wrapped(|ui| {
            let gap = if style == crate::settings::ToolbarStyle::CompactStrip {
                2.0
            } else {
                4.0
            };
            ui.spacing_mut().item_spacing = vec2(gap, gap);
            for tool in Tool::ALL {
                render_tool_button(app, ui, tool);
            }
        });
        ui.add_space(6.0);
        render_paint_section(app, ui);
        if raster {
            ui.add_space(4.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                for tool in crate::raster::RasterTool::ALL {
                    render_raster_button(app, ui, tool);
                }
            });
        }
        if three {
            ui.add_space(4.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                for tool in crate::tools3d::Tool3d::ALL {
                    render_tool3d_button(app, ui, tool);
                }
            });
        }
    } else {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y =
                if style == crate::settings::ToolbarStyle::CompactStrip {
                    1.0
                } else {
                    2.0
                };
            ui.add_space(4.0);
            for tool in Tool::ALL {
                if matches!(tool, Tool::Pen | Tool::Line | Tool::Bucket | Tool::Text) {
                    ui.add_space(3.0);
                    ui.separator();
                }
                render_tool_button(app, ui, tool);
            }
            ui.add_space(3.0);
            ui.separator();
            ui.add_space(2.0);
            render_paint_well(app, ui);
            ui.add_space(2.0);
            render_paint_buttons(app, ui);
            if raster {
                ui.add_space(3.0);
                ui.separator();
                ui.label(
                    egui::RichText::new("Raster")
                        .small()
                        .color(app.settings.theme.text_dim.to_color32()),
                );
                for tool in crate::raster::RasterTool::ALL {
                    render_raster_button(app, ui, tool);
                }
            }
            if three {
                ui.add_space(3.0);
                ui.separator();
                ui.label(
                    egui::RichText::new("3D")
                        .small()
                        .color(app.settings.theme.text_dim.to_color32()),
                );
                for tool in crate::tools3d::Tool3d::ALL {
                    render_tool3d_button(app, ui, tool);
                }
            }
            ui.add_space(8.0);
        });
    }
}

/// Classic Flash 2-column tool dock with horizontal section dividers and a
/// framed fill/stroke swatch section at the bottom.
fn render_classic_two_column(app: &mut EditorApp, ui: &mut Ui, raster: bool, three: bool) {
    const GROUPS: &[&[Tool]] = &[
        &[Tool::Select, Tool::Subselect, Tool::Lasso, Tool::Hand],
        &[
            Tool::Pen,
            Tool::Pencil,
            Tool::Brush,
            Tool::Eraser,
            Tool::Knife,
        ],
        &[Tool::Line, Tool::Rectangle, Tool::Oval, Tool::Polygon],
        &[Tool::Bucket, Tool::Eyedropper, Tool::Text, Tool::Rig],
    ];
    let columns = classic_columns(ui.available_width());
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
        ui.add_space(4.0);
        for (idx, group) in GROUPS.iter().enumerate() {
            if idx > 0 {
                ui.add_space(3.0);
                ui.separator();
                ui.add_space(3.0);
            }
            for pair in group.chunks(columns) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
                    for &tool in pair {
                        render_tool_button(app, ui, tool);
                    }
                });
            }
        }
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        egui::Frame::none()
            .fill(crate::ui::chrome(ui.ctx()).deep_flat)
            .stroke(Stroke::new(
                1.0_f32,
                app.settings.theme.stroke_dark.to_color32(),
            ))
            .inner_margin(egui::Margin::symmetric(2.0, 4.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    render_paint_well(app, ui);
                    ui.add_space(3.0);
                    render_paint_buttons(app, ui);
                });
            });
        if raster {
            ui.add_space(4.0);
            ui.separator();
            for pair in crate::raster::RasterTool::ALL.chunks(columns) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
                    for &tool in pair {
                        render_raster_button(app, ui, tool);
                    }
                });
            }
        }
        if three {
            ui.add_space(4.0);
            ui.separator();
            for pair in crate::tools3d::Tool3d::ALL.chunks(columns) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
                    for &tool in pair {
                        render_tool3d_button(app, ui, tool);
                    }
                });
            }
        }
        ui.add_space(6.0);
    });
}

/// Recessed framed trays grouping Selection, Draw, Shapes, and Paint tools.
fn render_framed_rack(app: &mut EditorApp, ui: &mut Ui, raster: bool, three: bool) {
    const TRAYS: &[(&str, &[Tool])] = &[
        (
            "Select",
            &[Tool::Select, Tool::Subselect, Tool::Lasso, Tool::Hand],
        ),
        (
            "Draw",
            &[
                Tool::Pen,
                Tool::Pencil,
                Tool::Brush,
                Tool::Eraser,
                Tool::Knife,
            ],
        ),
        (
            "Shapes",
            &[Tool::Line, Tool::Rectangle, Tool::Oval, Tool::Polygon],
        ),
        (
            "Paint",
            &[Tool::Bucket, Tool::Eyedropper, Tool::Text, Tool::Rig],
        ),
    ];
    let tray_bg = crate::ui::chrome(ui.ctx()).deep_flat;
    let tray_border = app.settings.theme.stroke_dark.to_color32();
    let dim = app.settings.theme.text_dim.to_color32();
    let show_labels = ui.available_width() >= 76.0;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 5.0);
        for (title, tools) in TRAYS {
            egui::Frame::none()
                .fill(tray_bg)
                .stroke(Stroke::new(1.0_f32, tray_border))
                .rounding(2.0)
                .inner_margin(egui::Margin::same(4.0))
                .show(ui, |ui| {
                    if show_labels {
                        ui.label(egui::RichText::new(*title).small().color(dim));
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                        for &tool in *tools {
                            render_tool_button(app, ui, tool);
                        }
                    });
                });
        }
        egui::Frame::none()
            .fill(tray_bg)
            .stroke(Stroke::new(1.0_f32, tray_border))
            .rounding(2.0)
            .inner_margin(egui::Margin::same(5.0))
            .show(ui, |ui| {
                render_paint_section(app, ui);
            });
        if raster {
            egui::Frame::none()
                .fill(tray_bg)
                .stroke(Stroke::new(1.0_f32, tray_border))
                .rounding(2.0)
                .inner_margin(egui::Margin::same(4.0))
                .show(ui, |ui| {
                    if show_labels {
                        ui.label(egui::RichText::new("Raster").small().color(dim));
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                        for tool in crate::raster::RasterTool::ALL {
                            render_raster_button(app, ui, tool);
                        }
                    });
                });
        }
        if three {
            egui::Frame::none()
                .fill(tray_bg)
                .stroke(Stroke::new(1.0_f32, tray_border))
                .rounding(2.0)
                .inner_margin(egui::Margin::same(4.0))
                .show(ui, |ui| {
                    if show_labels {
                        ui.label(egui::RichText::new("3D").small().color(dim));
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                        for tool in crate::tools3d::Tool3d::ALL {
                            render_tool3d_button(app, ui, tool);
                        }
                    });
                });
        }
    });
}

/// Studio tool dock showing crisp icons alongside short tool labels when wide enough,
/// falling back cleanly to compact icon tiles when docked into a narrow strip.
fn render_labeled_dock(app: &mut EditorApp, ui: &mut Ui, raster: bool, three: bool) {
    const GROUPS: &[(&str, &[Tool])] = &[
        (
            "Select",
            &[Tool::Select, Tool::Subselect, Tool::Lasso, Tool::Hand],
        ),
        (
            "Draw",
            &[
                Tool::Pen,
                Tool::Pencil,
                Tool::Brush,
                Tool::Eraser,
                Tool::Knife,
            ],
        ),
        (
            "Shapes",
            &[Tool::Line, Tool::Rectangle, Tool::Oval, Tool::Polygon],
        ),
        (
            "Paint",
            &[Tool::Bucket, Tool::Eyedropper, Tool::Text, Tool::Rig],
        ),
    ];
    let wide = ui.available_width() >= 104.0;
    let two_cols = ui.available_width() >= 200.0;
    let dim = app.settings.theme.text_dim.to_color32();
    let text = app.settings.theme.text.to_color32();
    let accent = app.settings.theme.accent.to_color32();
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
        for (idx, (title, tools)) in GROUPS.iter().enumerate() {
            if idx > 0 {
                ui.add_space(2.0);
                ui.separator();
                ui.add_space(2.0);
            }
            if wide {
                ui.label(egui::RichText::new(*title).small().color(dim));
            }
            if !wide {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
                    for &tool in *tools {
                        render_tool_button(app, ui, tool);
                    }
                });
            } else if two_cols {
                let chip_w = ((ui.available_width() - 4.0) * 0.5).max(88.0);
                for pair in tools.chunks(2) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
                        for &tool in pair {
                            render_labeled_tool_chip(app, ui, tool, chip_w, text, accent);
                        }
                    });
                }
            } else {
                let chip_w = ui.available_width().max(88.0);
                for &tool in *tools {
                    render_labeled_tool_chip(app, ui, tool, chip_w, text, accent);
                }
            }
        }
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        render_paint_section(app, ui);
        if raster {
            ui.add_space(4.0);
            ui.separator();
            if wide {
                ui.label(egui::RichText::new("Raster").small().color(dim));
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                for tool in crate::raster::RasterTool::ALL {
                    render_raster_button(app, ui, tool);
                }
            });
        }
        if three {
            ui.add_space(4.0);
            ui.separator();
            if wide {
                ui.label(egui::RichText::new("3D").small().color(dim));
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                for tool in crate::tools3d::Tool3d::ALL {
                    render_tool3d_button(app, ui, tool);
                }
            });
        }
    });
}

fn render_labeled_tool_chip(
    app: &mut EditorApp,
    ui: &mut Ui,
    tool: Tool,
    width: f32,
    text: Color32,
    accent: Color32,
) {
    let selected = app.session.current_tool == tool
        && !app.session.tools3d.active()
        && !app.session.raster.active();
    let height = if crate::touch::ENABLED { 34.0 } else { 24.0 };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, selected, tool.label()));
    if ui.is_rect_visible(rect) {
        crate::ui::paint_control(ui, &response, rect.shrink(0.5), 5.0, selected);
        let icon_rect =
            Rect::from_center_size(pos2(rect.left() + 13.0, rect.center().y), vec2(15.0, 15.0));
        let (primary, secondary) = tool_icon_colors(text, accent, selected);
        draw_tool_icon(
            ui.painter(),
            icon_rect,
            ToolIcon::for_tool(tool),
            primary,
            secondary,
        );
        let label_rect = Rect::from_min_max(
            pos2(rect.left() + 24.0, rect.top()),
            pos2(rect.right() - 4.0, rect.bottom()),
        );
        crate::ui::clipped_label(
            ui.painter(),
            label_rect,
            tool.label(),
            egui::FontId::proportional(11.5),
            text,
        );
    }
    let response = response.on_hover_text(
        tool_shortcut(tool)
            .map(|command| app.settings.hotkeys.hint(command, tool.label()))
            .unwrap_or_else(|| tool.label().to_string()),
    );
    if response.clicked() {
        app.queue(Action::SelectTool(tool));
    }
}

/// Softly rounded elevated pill pods separating each tool group and the paint well.
fn render_floating_pills(app: &mut EditorApp, ui: &mut Ui, raster: bool, three: bool) {
    const PODS: &[&[Tool]] = &[
        &[Tool::Select, Tool::Subselect, Tool::Lasso, Tool::Hand],
        &[
            Tool::Pen,
            Tool::Pencil,
            Tool::Brush,
            Tool::Eraser,
            Tool::Knife,
        ],
        &[Tool::Line, Tool::Rectangle, Tool::Oval, Tool::Polygon],
        &[Tool::Bucket, Tool::Eyedropper, Tool::Text, Tool::Rig],
    ];
    let chrome = crate::ui::chrome(ui.ctx());
    let pod_bg = crate::ui::blend(chrome.panel_flat, chrome.deep_flat, 0.45).gamma_multiply(0.76);
    let pod_border = ui.visuals().widgets.noninteractive.bg_stroke.color;
    let pod_frame = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| {
        egui::Frame::none()
            .fill(pod_bg)
            .stroke(Stroke::new(1.0_f32, pod_border))
            .rounding(10.0)
            .inner_margin(egui::Margin::same(5.0))
            .show(ui, |ui| add(ui));
    };
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 6.0);
        ui.add_space(2.0);
        for tools in PODS {
            pod_frame(ui, &mut |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                    for &tool in *tools {
                        render_tool_button(app, ui, tool);
                    }
                });
            });
        }
        pod_frame(ui, &mut |ui| {
            render_paint_section(app, ui);
        });
        if raster {
            pod_frame(ui, &mut |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                    for tool in crate::raster::RasterTool::ALL {
                        render_raster_button(app, ui, tool);
                    }
                });
            });
        }
        if three {
            pod_frame(ui, &mut |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
                    for tool in crate::tools3d::Tool3d::ALL {
                        render_tool3d_button(app, ui, tool);
                    }
                });
            });
        }
        ui.add_space(4.0);
    });
}

/// Swatch well with the three mini action buttons (default, swap, none)
/// stacked cleanly underneath so they never poke out past narrow toolbars.
fn render_paint_section(app: &mut EditorApp, ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing = vec2(2.0, 3.0);
        render_paint_well(app, ui);
        render_paint_buttons(app, ui);
    });
}

/// Fill and stroke, Animate style: the fill a solid square, the stroke a
/// hollow frame lower and to the right over it, the one being edited in
/// front. Click either to pick its colour; a change paints the selection
/// too.
fn render_paint_well(app: &mut EditorApp, ui: &mut Ui) {
    use crate::color_panel::{self as colors, Slot};
    let ctx = ui.ctx().clone();
    let size = (tool_button_size_for(ui).max(28.0) + 4.0).min(ui.available_width().max(24.0));
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let swatch = (size * 0.64).round();
    let fill_rect = Rect::from_min_size(rect.min + vec2(1.0, 1.0), vec2(swatch, swatch));
    let stroke_rect = Rect::from_min_size(
        rect.max - vec2(swatch + 1.0, swatch + 1.0),
        vec2(swatch, swatch),
    );
    let band = (swatch * 0.24).round().max(3.0);
    let hole = stroke_rect.shrink(band);
    let active = colors::active_slot(&ctx);
    // What is under a point: the stroke's frame, else the fill, else the
    // hole in the frame.
    let slot_at = |point: Pos2| {
        let on_frame = stroke_rect.contains(point) && !hole.contains(point);
        let on_fill = fill_rect.contains(point);
        match (on_frame, on_fill) {
            (true, true) => active,
            (true, false) => Slot::Stroke,
            (false, true) => Slot::Fill,
            (false, false) => Slot::Stroke,
        }
    };
    let fill = colors::look_now(app, &ctx, Slot::Fill);
    let stroke = colors::look_now(app, &ctx, Slot::Stroke);
    let hovered = response.hover_pos().map(slot_at);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let accent = app.settings.theme.accent.to_color32();
        let order = match active {
            Slot::Fill => [Slot::Stroke, Slot::Fill],
            Slot::Stroke => [Slot::Fill, Slot::Stroke],
        };
        for slot in order {
            let area = match slot {
                Slot::Fill => fill_rect,
                Slot::Stroke => stroke_rect,
            };
            match slot {
                Slot::Fill => colors::paint_fill_swatch(painter, area, &fill),
                Slot::Stroke => colors::paint_stroke_swatch(painter, area, &stroke, band),
            }
            if slot == active {
                painter.rect_stroke(area.expand(1.5), 2.0, Stroke::new(1.25_f32, accent));
            } else if hovered == Some(slot) {
                painter.rect_stroke(
                    area.expand(1.5),
                    2.0,
                    Stroke::new(1.0_f32, ui.visuals().strong_text_color()),
                );
            }
        }
    }
    let response = response.on_hover_text(match hovered {
        Some(Slot::Stroke) => "Stroke colour: click to pick it, or none",
        _ => "Fill colour: click to pick it, a gradient, or none",
    });
    let clicked = response
        .clicked()
        .then(|| response.interact_pointer_pos().map(slot_at))
        .flatten();
    if let Some(slot) = clicked {
        colors::set_active_slot(&ctx, slot);
    }
    for slot in [Slot::Fill, Slot::Stroke] {
        let owner = ui.id().with(("toolbar_paint_popup", slot));
        let toggle = clicked == Some(slot);
        if toggle && !ctx.memory(|memory| memory.is_popup_open(owner)) {
            colors::arm(&ctx);
        }
        let look = if slot == Slot::Fill { &fill } else { &stroke };
        let mut color =
            Color32::from_rgba_unmultiplied(look.color.r, look.color.g, look.color.b, look.color.a);
        let mut gradient = look.gradient.clone();
        let mut none = look.none;
        let allowed = colors::none_allowed(&app.session, slot);
        let anchor = if slot == Slot::Fill {
            fill_rect
        } else {
            stroke_rect
        };
        let (changed, change) = crate::color_picker::paint_popup(
            ui,
            owner,
            toggle,
            anchor,
            egui::color_picker::Alpha::BlendOrAdditive,
            crate::color_picker::PaintTarget {
                color: &mut color,
                gradient: (slot == Slot::Fill).then_some(&mut gradient),
                none: Some(crate::color_picker::NoneSlot {
                    none: &mut none,
                    allowed,
                }),
            },
        );
        if changed {
            let [r, g, b, a] = color.to_srgba_unmultiplied();
            let paint = colors::Look {
                color: q0s_format::v2::Rgba { r, g, b, a },
                gradient,
                none,
            }
            .paint(change == crate::color_picker::PaintChange::Shape);
            colors::apply(app, &ctx, slot, &paint, false);
        }
    }
}

/// Default colours, swap, and none, in a row under the swatches.
fn render_paint_buttons(app: &mut EditorApp, ui: &mut Ui) {
    use crate::color_panel::{self as colors, Mini};
    let ctx = ui.ctx().clone();
    let gap = 1.0;
    let side = if crate::touch::ENABLED {
        18.0
    } else {
        ((ui.available_width() - gap * 2.0) / 3.0).clamp(9.0, 13.0)
    };
    let (row, _) = ui.allocate_exact_size(vec2(side * 3.0 + gap * 2.0, side), Sense::hover());
    for (index, mini) in Mini::ALL.into_iter().enumerate() {
        let rect = Rect::from_min_size(
            pos2(row.left() + index as f32 * (side + gap), row.top()),
            vec2(side, side),
        );
        let enabled =
            mini != Mini::None || colors::none_allowed(&app.session, colors::active_slot(&ctx));
        if colors::mini_button(ui, rect, mini, enabled).clicked() {
            colors::press_mini(app, &ctx, mini);
        }
    }
}

/// The magnet in the stage's header: snapping on or off.
pub(crate) fn render_snap_button(app: &mut EditorApp, ui: &mut Ui) {
    let size = if crate::touch::ENABLED { 30.0 } else { 22.0 };
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let on = app.settings.aids.snap;
    let text = app.settings.theme.text.to_color32();
    let accent = app.settings.theme.accent.to_color32();
    if ui.is_rect_visible(rect) {
        crate::ui::paint_control(ui, &response, rect.shrink(1.0), 5.0, on);
        let painter = ui.painter_at(rect);
        let _ = accent;
        paint_magnet(&painter, rect.center(), rect.width() * 0.3, text);
    }
    let hint = app.settings.hotkeys.hint(
        crate::hotkeys::ShortcutCommand::ToggleSnap,
        if on { "Snapping: on" } else { "Snapping: off" },
    );
    let response = response.on_hover_text(format!("{hint}\nwithin 10 screen pixels: anchors, line ends, outlines, object corners and centers. a ring marks a point snap; a square marks an outline snap."));
    response.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, on, "Snapping"));
    if response.clicked() {
        app.queue(Action::ToggleSnap);
    }
}

/// A horseshoe magnet opening downwards.
fn paint_magnet(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    let width = radius * 0.55;
    let arc: Vec<Pos2> = (0..=16)
        .map(|step| {
            let angle = std::f32::consts::PI * (1.0 + step as f32 / 16.0);
            center + vec2(angle.cos(), angle.sin()) * radius * 0.75
        })
        .collect();
    let mut points = vec![pos2(center.x - radius * 0.75, center.y + radius * 0.9)];
    points.extend(arc);
    points.push(pos2(center.x + radius * 0.75, center.y + radius * 0.9));
    painter.add(Shape::line(points, Stroke::new(width, color)));
    for side in [-1.0, 1.0] {
        let tip = Rect::from_center_size(
            pos2(center.x + side * radius * 0.75, center.y + radius * 0.95),
            vec2(width, width * 0.7),
        );
        painter.rect_filled(tip, 0.0, color.gamma_multiply(0.55));
    }
}

/// A 3D tool's button, styled like the 2D ones.
fn render_tool3d_button(app: &mut EditorApp, ui: &mut Ui, tool: crate::tools3d::Tool3d) {
    let selected = app.session.tools3d.tool == Some(tool);
    let size = tool_button_size_for(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, selected, tool.label()));
    let text = app.settings.theme.text.to_color32();
    let accent = app.settings.theme.accent.to_color32();
    if ui.is_rect_visible(rect) {
        crate::ui::paint_control(
            ui,
            &response,
            rect.shrink(1.0),
            (size * 0.25).round(),
            selected,
        );
        let icon = Rect::from_center_size(
            rect.center(),
            vec2(TOOL_ICON_SIZE, TOOL_ICON_SIZE) * (size / TOOL_BUTTON_SIZE),
        );
        crate::tools3d::paint_icon(ui.painter(), icon, tool, text, accent);
    }
    if response.on_hover_text(tool.hint()).clicked() && crate::text_tool::finish_edit(app) {
        app.plugins.active_tool = None;
        crate::raster::select::let_go(app);
        app.session.raster.leave();
        app.session.tools3d.tool = Some(tool);
        app.session.tool_state = crate::state::ToolState::Idle;
    }
}

/// A raster tool's button, styled like the 2D ones.
fn render_raster_button(app: &mut EditorApp, ui: &mut Ui, tool: crate::raster::RasterTool) {
    let selected = app.session.raster.tool == Some(tool);
    let size = tool_button_size_for(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, selected, tool.label()));
    let text = app.settings.theme.text.to_color32();
    let accent = app.settings.theme.accent.to_color32();
    if ui.is_rect_visible(rect) {
        crate::ui::paint_control(
            ui,
            &response,
            rect.shrink(1.0),
            (size * 0.25).round(),
            selected,
        );
        let icon = Rect::from_center_size(
            rect.center(),
            vec2(TOOL_ICON_SIZE, TOOL_ICON_SIZE) * (size / TOOL_BUTTON_SIZE),
        );
        let (primary, secondary) = tool_icon_colors(text, accent, selected);
        crate::raster::ui::paint_icon(ui.painter(), icon, tool, primary, secondary);
    }
    if response.on_hover_text(tool.hint()).clicked() {
        crate::raster::pick_tool(app, tool);
    }
}

fn render_tool_button(app: &mut EditorApp, ui: &mut Ui, tool: Tool) {
    let response = tool_button(
        ui,
        tool,
        app.session.current_tool == tool
            && !app.session.tools3d.active()
            && !app.session.raster.active(),
        app.settings.theme.text.to_color32(),
        app.settings.theme.panel.to_color32(),
        app.settings.theme.accent.to_color32(),
    )
    .on_hover_text(
        tool_shortcut(tool)
            .map(|command| app.settings.hotkeys.hint(command, tool.label()))
            .unwrap_or_else(|| tool.label().to_string()),
    );
    if response.clicked() {
        app.queue(Action::SelectTool(tool));
    }
}

fn tool_shortcut(tool: Tool) -> Option<crate::hotkeys::ShortcutCommand> {
    use crate::hotkeys::ShortcutCommand as C;
    Some(match tool {
        Tool::Select => C::ToolSelect,
        Tool::Lasso => C::ToolLasso,
        Tool::Subselect => C::ToolSubselect,
        Tool::Hand => C::ToolHand,
        Tool::Pen => C::ToolPen,
        Tool::Pencil => C::ToolPencil,
        Tool::Brush => C::ToolBrush,
        Tool::Eraser => C::ToolEraser,
        Tool::Knife => C::ToolKnife,
        Tool::Line => C::ToolLine,
        Tool::Rectangle => C::ToolRectangle,
        Tool::Oval => C::ToolOval,
        Tool::Polygon => C::ToolPolygon,
        Tool::Bucket => C::ToolBucket,
        Tool::Eyedropper => C::ToolEyedropper,
        Tool::Text => C::ToolText,
        Tool::Rig => C::ToolRig,
    })
}

/// Tool buttons grow to fingertip size in the touch layout, and tighten up
/// in Flash 2-column / Compact toolbar packs.
fn tool_button_size_for(ui: &Ui) -> f32 {
    if crate::touch::ENABLED {
        return crate::ui::TOUCH_CONTROL_SIZE;
    }
    match crate::ui::chrome(ui.ctx()).toolbar_style {
        crate::settings::ToolbarStyle::CompactStrip => 25.0,
        crate::settings::ToolbarStyle::ClassicTwoColumn => {
            let width = ui.max_rect().width();
            if classic_columns(width) == 2 {
                ((width - 2.0) * 0.5).floor().min(28.0)
            } else {
                width.clamp(20.0, 28.0)
            }
        }
        crate::settings::ToolbarStyle::Auto
        | crate::settings::ToolbarStyle::FramedRack
        | crate::settings::ToolbarStyle::LabeledDock
        | crate::settings::ToolbarStyle::FloatingPills => {
            ui.max_rect().width().clamp(20.0, TOOL_BUTTON_SIZE)
        }
    }
}

fn classic_columns(width: f32) -> usize {
    let minimum = if crate::touch::ENABLED {
        crate::ui::TOUCH_CONTROL_SIZE
    } else {
        20.0
    };
    if width >= minimum * 2.0 + 2.0 {
        2
    } else {
        1
    }
}

fn tool_button(
    ui: &mut Ui,
    tool: Tool,
    selected: bool,
    text: Color32,
    _panel: Color32,
    accent: Color32,
) -> Response {
    let size = tool_button_size_for(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    response.widget_info(|| {
        WidgetInfo::selected(
            WidgetType::SelectableLabel,
            selected,
            tool.label().to_string(),
        )
    });
    if ui.is_rect_visible(rect) {
        crate::ui::paint_control(
            ui,
            &response,
            rect.shrink(1.0),
            (size * 0.25).round(),
            selected,
        );
        let sink = if response.is_pointer_button_down_on() {
            vec2(0.0, 0.5)
        } else {
            egui::Vec2::ZERO
        };
        let icon_rect = Rect::from_center_size(
            rect.center() + sink,
            vec2(TOOL_ICON_SIZE, TOOL_ICON_SIZE) * (size / TOOL_BUTTON_SIZE),
        );
        let (primary, secondary) = tool_icon_colors(text, accent, selected);
        draw_tool_icon(
            ui.painter(),
            icon_rect,
            ToolIcon::for_tool(tool),
            primary,
            secondary,
        );
    }
    response
}

fn tool_icon_colors(text: Color32, accent: Color32, _selected: bool) -> (Color32, Color32) {
    // Selection belongs to the button chrome, never to the icon silhouette.
    // Keeping these stable prevents the icon from visually changing shape
    // or losing contrast when the user selects a tool.
    (text, accent)
}

/// Unit-square drawing helpers for the tool icons.
#[derive(Clone, Copy)]
struct IconCanvas {
    rect: Rect,
}

impl IconCanvas {
    fn point(self, x: f32, y: f32) -> Pos2 {
        pos2(
            self.rect.left() + self.rect.width() * x,
            self.rect.top() + self.rect.height() * y,
        )
    }

    fn rect(self, x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(self.point(x0, y0), self.point(x1, y1))
    }

    fn unit(self) -> f32 {
        self.rect.width().min(self.rect.height())
    }

    /// `t` of the way from `tip` to `end`, pushed `side` across the line.
    fn along(self, tip: (f32, f32), end: (f32, f32), t: f32, side: f32) -> Pos2 {
        let (dx, dy) = (end.0 - tip.0, end.1 - tip.1);
        let length = (dx * dx + dy * dy).sqrt().max(f32::EPSILON);
        let (nx, ny) = (-dy / length, dx / length);
        self.point(tip.0 + dx * t + nx * side, tip.1 + dy * t + ny * side)
    }

    /// The slice of a stick from `t0` to `t1`, `half` thick on each side.
    fn band(self, tip: (f32, f32), end: (f32, f32), t0: f32, t1: f32, half: f32) -> Vec<Pos2> {
        vec![
            self.along(tip, end, t0, -half),
            self.along(tip, end, t1, -half),
            self.along(tip, end, t1, half),
            self.along(tip, end, t0, half),
        ]
    }

    /// A pill from `a` to `b`, `radius` round at both ends.
    fn capsule(self, a: (f32, f32), b: (f32, f32), radius: f32) -> Vec<Pos2> {
        use std::f32::consts::{FRAC_PI_2, PI};
        let angle = (b.1 - a.1).atan2(b.0 - a.0);
        let arc = |center: (f32, f32), from: f32| {
            (0..=8).map(move |step| {
                let turn = from + PI * step as f32 / 8.0;
                (
                    center.0 + turn.cos() * radius,
                    center.1 + turn.sin() * radius,
                )
            })
        };
        arc(b, angle - FRAC_PI_2)
            .chain(arc(a, angle + FRAC_PI_2))
            .map(|(x, y)| self.point(x, y))
            .collect()
    }

    fn ellipse(self, cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<Pos2> {
        (0..32)
            .map(|step| {
                let angle = std::f32::consts::TAU * step as f32 / 32.0;
                self.point(cx + angle.cos() * rx, cy + angle.sin() * ry)
            })
            .collect()
    }

    fn pts(self, points: &[(f32, f32)]) -> Vec<Pos2> {
        points.iter().map(|&(x, y)| self.point(x, y)).collect()
    }
}

fn fill(painter: &Painter, points: Vec<Pos2>, color: Color32, stroke: Stroke) {
    painter.add(Shape::Path(PathShape {
        points,
        closed: true,
        fill: color,
        stroke,
    }));
}

/// The tool icons: the tool's own shape outlined in the text colour, with
/// the part that does the work (a nib, bristles, paint) in the accent.
fn draw_tool_icon(
    painter: &Painter,
    rect: Rect,
    icon: ToolIcon,
    primary: Color32,
    accent: Color32,
) {
    let c = IconCanvas { rect };
    let unit = c.unit();
    let width = (unit * 0.085).clamp(1.3, 2.6);
    let line = Stroke::new(width, primary);
    let fine = Stroke::new(width * 0.7, primary);
    let soft = primary.gamma_multiply(0.22);
    let glow = accent.gamma_multiply(0.26);
    let none = Stroke::NONE;
    // Diagonal tools lie from the lower left (their working end) up.
    let tip = (0.13, 0.87);
    let end = (0.87, 0.13);

    match icon {
        ToolIcon::SelectPointer => {
            fill(
                painter,
                c.pts(&[(0.24, 0.08), (0.24, 0.78), (0.74, 0.58)]),
                primary,
                none,
            );
            painter.line_segment(
                [c.point(0.44, 0.62), c.point(0.57, 0.88)],
                Stroke::new(unit * 0.13, primary),
            );
            painter.circle_filled(c.point(0.57, 0.88), unit * 0.065, primary);
        }
        ToolIcon::SubselectPointer => {
            fill(
                painter,
                c.pts(&[(0.20, 0.10), (0.20, 0.76), (0.66, 0.57)]),
                soft,
                line,
            );
            fill(
                painter,
                c.pts(&[(0.37, 0.62), (0.47, 0.58), (0.59, 0.84), (0.49, 0.88)]),
                soft,
                line,
            );
            painter.rect(c.rect(0.70, 0.12, 0.90, 0.32), unit * 0.03, accent, fine);
        }
        ToolIcon::Lasso => {
            fill(painter, c.ellipse(0.52, 0.40, 0.35, 0.26), glow, line);
            painter.add(CubicBezierShape::from_points_stroke(
                [
                    c.point(0.30, 0.60),
                    c.point(0.20, 0.72),
                    c.point(0.40, 0.80),
                    c.point(0.30, 0.92),
                ],
                false,
                Color32::TRANSPARENT,
                Stroke::new(width, accent),
            ));
            painter.circle_filled(c.point(0.30, 0.60), unit * 0.06, accent);
        }
        ToolIcon::Hand => {
            // Fingers, palm and thumb as one solid shape.
            let finger = |x: f32, top: f32, radius: f32| {
                fill(
                    painter,
                    c.capsule((x, 0.56), (x, top), radius),
                    primary,
                    none,
                );
            };
            finger(0.36, 0.20, 0.058);
            finger(0.50, 0.12, 0.058);
            finger(0.64, 0.17, 0.058);
            finger(0.77, 0.32, 0.052);
            painter.rect_filled(c.rect(0.30, 0.46, 0.83, 0.88), unit * 0.17, primary);
            fill(
                painter,
                c.capsule((0.36, 0.72), (0.15, 0.50), 0.06),
                primary,
                none,
            );
            painter.line_segment(
                [c.point(0.40, 0.80), c.point(0.72, 0.80)],
                Stroke::new(width * 0.8, accent),
            );
        }
        ToolIcon::Pen => {
            fill(
                painter,
                c.pts(&[
                    (0.50, 0.90),
                    (0.26, 0.54),
                    (0.35, 0.32),
                    (0.65, 0.32),
                    (0.74, 0.54),
                ]),
                glow,
                line,
            );
            painter.line_segment([c.point(0.50, 0.60), c.point(0.50, 0.88)], fine);
            painter.circle_filled(c.point(0.50, 0.57), unit * 0.055, primary);
            painter.rect_filled(c.rect(0.35, 0.10, 0.65, 0.26), unit * 0.04, primary);
        }
        ToolIcon::Pencil => {
            let half = 0.11;
            fill(painter, c.band(tip, end, 0.24, 0.80, half), accent, line);
            fill(
                painter,
                vec![
                    c.along(tip, end, 0.0, 0.0),
                    c.along(tip, end, 0.24, -half),
                    c.along(tip, end, 0.24, half),
                ],
                soft,
                line,
            );
            fill(
                painter,
                vec![
                    c.along(tip, end, 0.0, 0.0),
                    c.along(tip, end, 0.09, -half * 0.38),
                    c.along(tip, end, 0.09, half * 0.38),
                ],
                primary,
                none,
            );
            fill(painter, c.band(tip, end, 0.80, 0.86, half), primary, none);
            fill(painter, c.band(tip, end, 0.86, 0.99, half), soft, line);
        }
        ToolIcon::Brush => {
            fill(painter, c.band(tip, end, 0.52, 1.0, 0.05), primary, none);
            fill(painter, c.band(tip, end, 0.38, 0.52, 0.085), soft, line);
            fill(
                painter,
                vec![
                    c.along(tip, end, 0.0, 0.0),
                    c.along(tip, end, 0.12, -0.075),
                    c.along(tip, end, 0.38, -0.088),
                    c.along(tip, end, 0.38, 0.088),
                    c.along(tip, end, 0.12, 0.075),
                ],
                accent,
                fine,
            );
        }
        ToolIcon::Eraser => {
            let (a, b) = ((0.14, 0.66), (0.86, 0.34));
            fill(painter, c.band(a, b, 0.0, 0.42, 0.17), accent, none);
            fill(painter, c.band(a, b, 0.42, 1.0, 0.17), soft, none);
            fill(
                painter,
                c.band(a, b, 0.0, 1.0, 0.17),
                Color32::TRANSPARENT,
                line,
            );
            painter.line_segment(
                [c.along(a, b, 0.42, -0.17), c.along(a, b, 0.42, 0.17)],
                fine,
            );
            painter.line_segment(
                [c.point(0.10, 0.92), c.point(0.60, 0.92)],
                Stroke::new(width * 0.8, primary.gamma_multiply(0.55)),
            );
        }
        ToolIcon::Knife => {
            fill(
                painter,
                vec![
                    c.along(tip, end, 0.0, 0.0),
                    c.along(tip, end, 0.6, -0.10),
                    c.along(tip, end, 0.6, 0.03),
                    c.along(tip, end, 0.3, 0.055),
                ],
                soft,
                line,
            );
            painter.line_segment(
                [
                    c.along(tip, end, 0.10, 0.03),
                    c.along(tip, end, 0.52, 0.045),
                ],
                Stroke::new(width * 0.9, accent),
            );
            fill(painter, c.band(tip, end, 0.63, 0.98, 0.075), primary, none);
        }
        ToolIcon::Line => {
            painter.line_segment([c.point(0.17, 0.83), c.point(0.83, 0.17)], line);
            for (x, y) in [(0.17, 0.83), (0.83, 0.17)] {
                painter.circle(c.point(x, y), unit * 0.085, accent, fine);
            }
        }
        ToolIcon::Rectangle => {
            painter.rect(c.rect(0.12, 0.22, 0.88, 0.78), unit * 0.07, glow, line);
        }
        ToolIcon::Oval => {
            fill(painter, c.ellipse(0.5, 0.5, 0.38, 0.29), glow, line);
        }
        ToolIcon::Polygon => {
            let mut pts = Vec::with_capacity(5);
            for i in 0..5 {
                let a = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 5.0;
                pts.push(c.point(0.5 + 0.38 * a.cos(), 0.52 + 0.36 * a.sin()));
            }
            fill(painter, pts, glow, line);
        }
        ToolIcon::Bucket => {
            // A pail tipped to the right, paint running from its lip.
            let (cx, cy, turn) = (0.42, 0.50, 0.55_f32);
            let rotate = |x: f32, y: f32| {
                let (sin, cos) = turn.sin_cos();
                (cx + x * cos - y * sin, cy + x * sin + y * cos)
            };
            let corners = [
                rotate(-0.25, -0.20),
                rotate(0.25, -0.20),
                rotate(0.19, 0.22),
                rotate(-0.19, 0.22),
            ];
            fill(painter, c.pts(&corners), soft, line);
            let (left, right) = (corners[0], corners[1]);
            painter.add(CubicBezierShape::from_points_stroke(
                [
                    c.point(left.0, left.1),
                    c.point(left.0 - 0.14, left.1 - 0.30),
                    c.point(right.0 - 0.30, right.1 - 0.26),
                    c.point(right.0, right.1),
                ],
                false,
                Color32::TRANSPARENT,
                fine,
            ));
            fill(
                painter,
                c.pts(&[(0.80, 0.50), (0.88, 0.70), (0.72, 0.70)]),
                accent,
                none,
            );
            painter.circle_filled(c.point(0.80, 0.73), unit * 0.085, accent);
            painter.line_segment(
                [c.point(right.0, right.1), c.point(0.80, 0.52)],
                Stroke::new(width, accent),
            );
        }
        ToolIcon::Eyedropper => {
            fill(
                painter,
                c.capsule(
                    (0.13 + 0.74 * 0.80, 0.87 - 0.74 * 0.80),
                    (0.13 + 0.74 * 0.96, 0.87 - 0.74 * 0.96),
                    0.10,
                ),
                primary,
                none,
            );
            fill(painter, c.band(tip, end, 0.70, 0.78, 0.12), primary, none);
            fill(painter, c.band(tip, end, 0.12, 0.70, 0.065), soft, line);
            fill(painter, c.band(tip, end, 0.15, 0.42, 0.040), accent, none);
            painter.line_segment(
                [c.along(tip, end, 0.0, 0.0), c.along(tip, end, 0.12, 0.0)],
                line,
            );
        }
        ToolIcon::Text => {
            painter.rect_filled(c.rect(0.10, 0.14, 0.72, 0.26), unit * 0.02, primary);
            painter.rect_filled(c.rect(0.10, 0.14, 0.17, 0.36), unit * 0.02, primary);
            painter.rect_filled(c.rect(0.65, 0.14, 0.72, 0.36), unit * 0.02, primary);
            painter.rect_filled(c.rect(0.34, 0.14, 0.48, 0.86), 0.0, primary);
            painter.rect_filled(c.rect(0.25, 0.80, 0.57, 0.88), unit * 0.02, primary);
            let caret = Stroke::new(width, accent);
            painter.line_segment([c.point(0.86, 0.40), c.point(0.86, 0.90)], caret);
            painter.line_segment([c.point(0.80, 0.40), c.point(0.92, 0.40)], caret);
            painter.line_segment([c.point(0.80, 0.90), c.point(0.92, 0.90)], caret);
        }
        ToolIcon::Rig => {
            let joints = [(0.20, 0.78), (0.50, 0.47), (0.82, 0.20)];
            for pair in joints.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                fill(
                    painter,
                    vec![
                        c.point(a.0, a.1),
                        c.along(a, b, 0.25, 0.08),
                        c.point(b.0, b.1),
                        c.along(a, b, 0.25, -0.08),
                    ],
                    soft,
                    line,
                );
            }
            for (x, y) in joints {
                painter.circle(c.point(x, y), unit * 0.09, accent, fine);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_tool_has_its_own_painter_icon() {
        let icons: HashSet<_> = Tool::ALL.into_iter().map(ToolIcon::for_tool).collect();
        assert_eq!(icons.len(), Tool::ALL.len());
    }

    #[test]
    fn selected_tool_keeps_the_same_icon_colours() {
        let text = Color32::from_rgb(230, 230, 230);
        let accent = Color32::from_rgb(200, 16, 46);
        assert_eq!(
            tool_icon_colors(text, accent, false),
            tool_icon_colors(text, accent, true)
        );
    }

    #[test]
    fn hand_tool_uses_a_hand_not_the_selection_pointer() {
        assert_eq!(ToolIcon::for_tool(Tool::Hand), ToolIcon::Hand);
        assert_ne!(
            ToolIcon::for_tool(Tool::Hand),
            ToolIcon::for_tool(Tool::Select)
        );
        assert_ne!(
            ToolIcon::for_tool(Tool::Hand),
            ToolIcon::for_tool(Tool::Subselect)
        );
    }
}
