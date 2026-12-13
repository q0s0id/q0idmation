use crate::settings::{UiDensity, UiStyle};
use crate::ui::{blend, Chrome};
use crate::ui::{icon_button, icon_toggle, Icon};
use egui::{pos2, vec2, Context, Frame, Rect, Stroke, Ui};

use crate::app::{Action, EditorApp};

pub fn render(app: &mut EditorApp, ctx: &Context) {
    let padding = match app.settings.theme.ui_density {
        UiDensity::Compact => 1.0,
        UiDensity::Normal => 3.0,
        UiDensity::Roomy => 5.0,
    };
    egui::TopBottomPanel::top("document_tabs")
        .resizable(false)
        .exact_height(36.0 + 2.0 * padding)
        .show(ctx, |ui| {
            crate::ui::paint_bar(ui);
            ui.add_space(padding);
            strip(app, ui);
        });
}

/// Home, new document, and a tab for every open document, in one row.
pub(crate) fn strip(app: &mut EditorApp, ui: &mut egui::Ui) {
    let summaries = app.document_tab_summaries();
    let ch = crate::ui::chrome(ui.ctx());
    let mut switch_to = None;
    let mut close = None;
    let mut reorder_to = None;
    let mut show_home = false;
    let mut create = false;

    ui.horizontal(|ui| {
        if icon_toggle(ui, Icon::Home, "Home", app.home_visible()).clicked() {
            show_home = true;
        }
        if icon_button(
            ui,
            Icon::Add,
            &app.settings
                .hotkeys
                .hint(crate::hotkeys::ShortcutCommand::NewProject, "New project"),
        )
        .clicked()
        {
            create = true;
        }
        ui.separator();
        egui::ScrollArea::horizontal()
            .id_source("project_tab_scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (tab_index, tab) in summaries.iter().enumerate() {
                        let tab_rect = document_frame(ui, ch, tab.active)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (grip_rect, drag_handle) = ui.allocate_exact_size(
                                        egui::vec2(12.0, 24.0),
                                        egui::Sense::drag(),
                                    );
                                    crate::ui::paint_icon(
                                        ui.painter(),
                                        grip_rect.shrink2(egui::vec2(0.0, 4.0)),
                                        Icon::Grip,
                                        ui.visuals().weak_text_color(),
                                    );
                                    let drag_handle =
                                        drag_handle.on_hover_text("Drag to reorder tabs");
                                    drag_handle.dnd_set_drag_payload(tab.id);
                                    if tab.dirty {
                                        let (dot_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(6.0, 26.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().circle_filled(
                                            dot_rect.center(),
                                            2.5,
                                            ui.visuals().text_color(),
                                        );
                                    }
                                    let mut hover = tab
                                        .path
                                        .as_ref()
                                        .map(|path| path.display().to_string())
                                        .unwrap_or_else(|| "Unsaved project".to_string());
                                    if tab.dirty {
                                        hover.push_str("\nUnsaved changes");
                                    }
                                    let tab_label = document_title(ui, &tab.title, tab.active)
                                        .on_hover_text(hover);
                                    if tab_label.clicked() {
                                        switch_to = Some(tab.id);
                                    }
                                    if let Some(source_id) = tab_label.dnd_release_payload::<u64>()
                                    {
                                        reorder_to = Some((*source_id, tab_index));
                                    }
                                    if icon_button(ui, Icon::Close, "Close document tab").clicked()
                                    {
                                        close = Some(tab.id);
                                    }
                                });
                            })
                            .response
                            .rect;
                        if tab.active {
                            mark_active(ui, ch, tab_rect);
                        }
                    }
                });
            });
    });

    if show_home {
        app.queue(Action::ShowHome);
    }
    if let Some(tab_id) = switch_to {
        app.queue(Action::SwitchDocumentTab(tab_id));
    }
    if let Some((tab_id, target_index)) = reorder_to {
        app.queue(Action::MoveDocumentTab(tab_id, target_index));
    }
    if let Some(tab_id) = close {
        app.queue(Action::CloseDocumentTab(tab_id));
    }
    if create {
        app.queue(Action::NewProject);
    }
}

fn document_frame(ui: &Ui, ch: Chrome, active: bool) -> Frame {
    let (radius, inset) = match ch.ui_style {
        UiStyle::Modern => (7.0, 8.0),
        UiStyle::ClassicFlash => (2.0, 5.0),
        UiStyle::ProStudio => (0.0, 6.0),
        UiStyle::RetroBevel => (0.0, 6.0),
        UiStyle::GlassSoft => (16.0, 10.0),
        UiStyle::Industrial => (1.0, 5.0),
        UiStyle::MinimalFlat => (0.0, 4.0),
    };
    let bg = ui.visuals().panel_fill;
    Frame::none()
        .rounding(radius)
        .inner_margin(egui::Margin::symmetric(inset, 2.0))
        .fill(if active {
            blend(bg, ui.visuals().selection.bg_fill, 0.18)
        } else {
            bg
        })
}

fn mark_active(ui: &Ui, ch: Chrome, r: Rect) {
    let p = ui.painter();
    let ink = ch.accent;
    match ch.ui_style {
        UiStyle::GlassSoft => {
            p.rect_stroke(r, r.height() * 0.5, Stroke::new(1.0_f32, ink));
        }
        UiStyle::ClassicFlash | UiStyle::RetroBevel => {
            crate::ui::paint_bevel(
                p,
                r,
                false,
                ch.ui_style == UiStyle::RetroBevel,
                ch.dark,
                ch.stroke_dark,
            );
        }
        UiStyle::Industrial => {
            p.rect_stroke(r, 1.0, Stroke::new(1.0_f32, ch.stroke_dark));
            p.vline(
                r.left() + 2.5,
                r.top() + 4.0..=r.bottom() - 4.0,
                Stroke::new(3.0_f32, ink),
            );
        }
        UiStyle::Modern | UiStyle::MinimalFlat | UiStyle::ProStudio => {
            let (y, margin) = if ch.ui_style == UiStyle::ProStudio {
                (r.top() + 1.0, 0.0)
            } else {
                (r.bottom() - 1.0, 6.0)
            };
            p.hline(
                r.left() + margin..=r.right() - margin,
                y,
                Stroke::new(2.0_f32, ink),
            );
        }
    }
}

// Measure and draw the same galley. A second wrap at the measured width
// could lose the extension to an ellipsis after subpixel rounding.
fn document_title(ui: &mut Ui, text: &str, selected: bool) -> egui::Response {
    let color = ui.visuals().text_color();
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        egui::TextStyle::Button.resolve(ui.style()),
        color,
    );
    job.wrap.max_width = 180.0;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    let (rect, response) = ui.allocate_exact_size(
        vec2(galley.size().x.max(65.0) + 8.0, 26.0),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, selected, text)
    });
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(
            rect,
            ui.visuals().widgets.hovered.rounding,
            color.gamma_multiply(0.10),
        );
    }
    ui.painter().galley(
        pos2(rect.left() + 4.0, rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_document_titles_fit_and_switch_tabs_under_every_chrome() {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        crate::q0lang::fonts::install(&ctx, "Consolas");
        let mut app = EditorApp::default();
        app.settings = Default::default();
        let mut project = crate::state::default_project();
        project.meta.name = "run cycle".into();
        let first = app.open_online_project(project.clone()).unwrap();
        project.meta.name = "skyline".into();
        let second = app.open_online_project(project).unwrap();
        for style in UiStyle::ALL {
            app.settings.theme.ui_style = style;
            app.settings.theme.apply(&ctx);
            let frame = |app: &mut EditorApp, events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(860., 480.))),
                        events,
                        ..Default::default()
                    },
                    |ctx| render(app, ctx),
                )
            };
            for (title, id) in [("run cycle.q1s", first), ("skyline.q1s", second)] {
                let out = frame(&mut app, Vec::new());
                let pos = out
                    .shapes
                    .iter()
                    .find_map(|item| {
                        let egui::Shape::Text(label) = &item.shape else {
                            return None;
                        };
                        if label.galley.job.text != title {
                            return None;
                        }
                        assert!(!label.galley.elided, "{style:?} {title}");
                        Some(label.visual_bounding_rect().center())
                    })
                    .expect("document tab");
                for pressed in [true, false] {
                    let _ = frame(
                        &mut app,
                        vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            },
                        ],
                    );
                }
                app.flush_pending_actions();
                assert_eq!(app.active_project_tab_id(), Some(id), "{style:?} {title}");
            }
        }
    }
}
