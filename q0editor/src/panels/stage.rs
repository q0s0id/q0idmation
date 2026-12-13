use egui::{
    pos2, vec2, Align2, Color32, FontId, Key, PointerButton, Rect, Sense, Shape, Stroke, Ui,
};

use crate::app::{Action, EditorApp};
use crate::render::{
    centered_target_transform, render_target_preview_with_revision, StageRenderPass, StageView,
};
use crate::state::{LibraryDragPayload, LibraryItem};
use crate::ui::FitToScreen;

pub const ZOOM_MIN: f32 = 0.05;
pub const ZOOM_MAX: f32 = 32.0;
const ZOOM_WHEEL_FACTOR: f32 = 0.0015;
const SYMBOL_EDIT_MASK_ALPHA: u8 = 48;

pub(crate) fn render_animation_preview(app: &mut EditorApp, ctx: &egui::Context) {
    if !app.session.show_animation_preview {
        app.session.animation_preview_playing = false;
        if app.animation_preview_revision.take().is_some() {
            app.animation_preview_textures = Default::default();
        }
        return;
    }
    let project = &app.state.project;
    let active = app
        .session
        .breadcrumb
        .first()
        .copied()
        .unwrap_or(app.session.current_q0rg_id);
    let root = if project.is_scene_root(active) {
        active
    } else {
        project.meta.entry_q0rg_id
    };
    let timeline_camera_applied = project.camera_on(root);
    let frame_count = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == root)
        .map(|q| q.frame_count.max(1))
        .unwrap_or(1);
    let (loop_start, loop_end) = app
        .session
        .preview_loop_ranges
        .get(&root)
        .filter(|range| range.0)
        .map(|range| {
            let start = range.1.min(frame_count - 1);
            (start, range.2.max(start).min(frame_count - 1))
        })
        .unwrap_or((0, frame_count - 1));
    app.session.animation_preview_frame = app.session.animation_preview_frame.min(frame_count - 1);
    if app.session.animation_preview_playing {
        let interval =
            std::time::Duration::from_secs_f64(1.0 / f64::from(app.state.project.meta.fps.max(1)));
        let elapsed = app.session.animation_preview_tick.elapsed();
        let steps = elapsed.as_nanos() / interval.as_nanos().max(1);
        if steps > 0 {
            let current = app.session.animation_preview_frame;
            let current = if current < loop_start || current > loop_end {
                loop_start
            } else {
                current
            };
            app.session.animation_preview_frame = loop_start
                + ((u128::from(current - loop_start) + steps)
                    % u128::from(loop_end - loop_start + 1)) as u16;
            app.session.animation_preview_tick = std::time::Instant::now()
                - std::time::Duration::from_nanos(
                    (elapsed.as_nanos() % interval.as_nanos().max(1)) as u64,
                );
        }
        ctx.request_repaint_after(interval);
    }
    let mut open = true;
    crate::dialog::Dialog::new("Animation Preview")
        .id(egui::Id::new("animation_camera_preview"))
        .open(&mut open)
        .default_size(vec2(560.0, 390.0))
        .fit_to_screen(ctx)
        .show(ctx, |ui| {
            let mut preview_scrubbing = false;
            ui.horizontal(|ui| {
                if ui
                    .button(if app.session.animation_preview_playing {
                        "Pause"
                    } else {
                        "Play"
                    })
                    .clicked()
                {
                    app.session.animation_preview_playing = !app.session.animation_preview_playing;
                    if app.session.animation_preview_playing
                        && (app.session.animation_preview_frame < loop_start
                            || app.session.animation_preview_frame > loop_end)
                    {
                        app.session.animation_preview_frame = loop_start;
                    }
                    app.session.animation_preview_tick = std::time::Instant::now();
                }
                if ui.button("Start").clicked() {
                    app.session.animation_preview_frame = loop_start;
                }
                let mut display_frame = app.session.animation_preview_frame + 1;
                let slider_response =
                    ui.add(egui::Slider::new(&mut display_frame, 1..=frame_count).text("Frame"));
                if slider_response.changed() {
                    app.session.animation_preview_frame = display_frame - 1;
                    app.session.animation_preview_tick = std::time::Instant::now();
                }
                preview_scrubbing = slider_response.dragged();
            });
            let width = f32::from(app.state.project.meta.stage_width).max(1.0);
            let height = f32::from(app.state.project.meta.stage_height).max(1.0);
            let available = ui.available_size();
            let scale = (available.x.max(1.0) / width).min(available.y.max(1.0) / height);
            let (rect, _) =
                ui.allocate_exact_size(vec2(width * scale, height * scale), Sense::hover());
            let painter = ui.painter_at(rect);
            let bg = app.state.project.meta.background_color;
            painter.rect_filled(
                rect,
                0.0,
                Color32::from_rgba_unmultiplied(bg.r, bg.g, bg.b, bg.a),
            );
            let frame = app.session.animation_preview_frame;
            let view = StageView {
                origin: rect.min,
                scale,
                stage_rect: rect,
                edit_transform: if timeline_camera_applied {
                    app.state.project.camera_affine_in(root, frame)
                } else {
                    q0s_format::transform::Affine::IDENTITY
                },
            };
            let revision = (
                app.active_project_tab_id().unwrap_or(0),
                app.state.revision(),
            );
            if app.animation_preview_revision != Some(revision) {
                app.animation_preview_textures.invalidate();
                app.animation_preview_revision = Some(revision);
            }
            app.animation_preview_textures.video_playback_active =
                app.session.animation_preview_playing;
            app.animation_preview_textures.video_scrubbing_active =
                !app.session.animation_preview_playing && preview_scrubbing;
            let pass = StageRenderPass::new_with_revision(
                &app.state.project,
                &mut app.animation_preview_textures,
                Some(revision),
            )
            .through_timeline_camera(timeline_camera_applied);
            pass.render(
                &painter,
                root,
                frame,
                &view,
                &mut app.animation_preview_textures,
                ctx,
            );
        });
    if !open {
        app.session.show_animation_preview = false;
        app.session.animation_preview_playing = false;
    }
}

/// Use only the gap between the breadcrumbs and the zoom buttons. These
/// readouts do not reserve space or intercept drags in a narrow stage.
fn paint_stage_readout(ui: &Ui, space: Rect, app: &EditorApp, pointer: Option<egui::Vec2>) {
    use crate::settings::StageStyle;
    if space.width() < 70.0 {
        return;
    }
    let meta = &app.state.project.meta;
    let frame = u32::from(app.session.timeline_frame());
    let (tag, value) = match app.settings.theme.stage_style {
        StageStyle::BroadcastSafe | StageStyle::CinemaFrame => {
            let fps = u32::from(meta.fps.max(1));
            let seconds = frame / fps;
            (
                "TC",
                format!(
                    "{:02}:{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60,
                    frame % fps
                ),
            )
        }
        StageStyle::Lightbox => ("FRAME", format!("{:04}", frame + 1)),
        StageStyle::Rulers | StageStyle::PixelGrid => {
            let label = if let Some(p) = pointer {
                format!("X {}   Y {}", p.x.floor() as i32, p.y.floor() as i32)
            } else {
                format!("{} × {}", meta.stage_width, meta.stage_height)
            };
            ("PX", label)
        }
        _ => return,
    };
    let ch = crate::ui::chrome(ui.ctx());
    let p = ui.painter_at(space);
    let ink = crate::ui::blend(ch.accent, ch.text, 0.62);
    let tag = p.layout_no_wrap(tag.to_owned(), FontId::monospace(10.0), ink);
    let value = p.layout_no_wrap(value, FontId::monospace(11.0), ch.text);
    let width = tag.size().x + value.size().x + 24.0;
    if width > space.width() {
        return;
    }
    let r = Rect::from_center_size(
        pos2(space.left() + width * 0.5, space.center().y),
        vec2(width, 18.0),
    );
    p.rect_filled(r, 2.0, ch.deep_flat);
    let x = r.left() + tag.size().x + 12.0;
    p.rect_filled(
        Rect::from_min_max(r.min, pos2(x, r.bottom())),
        2.0,
        ch.accent.gamma_multiply(0.19),
    );
    p.galley(
        pos2(r.left() + 6.0, r.center().y - tag.size().y * 0.5),
        tag,
        ink,
    );
    p.galley(
        pos2(x + 6.0, r.center().y - value.size().y * 0.5),
        value,
        ch.text,
    );
}

pub fn render(app: &mut EditorApp, ui: &mut Ui) {
    render_view(app, ui, true);
}

pub(crate) fn render_view(app: &mut EditorApp, ui: &mut Ui, interactive: bool) {
    let stage_started = std::time::Instant::now();
    let readout = (!crate::touch::ENABLED).then(|| {
        let row = ui.horizontal(|ui| {
            breadcrumbs(app, ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                zoom_controls(app, ui);
                ui.available_rect_before_wrap().x_range()
            })
            .inner
        });
        ui.separator();
        Rect::from_x_y_ranges(row.inner, row.response.rect.y_range()).shrink2(vec2(6.0, 0.0))
    });

    let avail = ui.available_size_before_wrap();
    let (canvas_rect, response) = ui.allocate_exact_size(
        vec2(avail.x.max(40.0), avail.y.max(40.0)),
        Sense::click_and_drag(),
    );
    let painter = ui.painter_at(canvas_rect);
    // online chat lines float over the canvas, never over the timeline
    ui.ctx()
        .data_mut(|data| data.insert_temp(egui::Id::new(crate::online::CANVAS_RECT), canvas_rect));

    // Clicking the stage leaves any Properties/TextEdit field behind. Without
    // this, egui keeps keyboard focus in the last text box and correctly blocks
    // Backspace/Ctrl+G as text-editing shortcuts even though the user is already
    // manipulating artwork on the canvas.
    let canvas_interacted = interactive
        && (response.clicked_by(PointerButton::Primary)
            || response.drag_started_by(PointerButton::Primary)
            || response.is_pointer_button_down_on()
            || response.secondary_clicked());
    release_canvas_keyboard_focus(
        ui.ctx(),
        canvas_interacted && app.session.text_editor.is_none(),
    );
    if canvas_interacted {
        // A stale row selection makes Copy/Cut treat stage artwork as a
        // whole-layer operation. A canvas interaction returns focus to stage.
        app.session.timeline_selection = None;
        app.session.timeline_cell_selection = None;
        app.session.timeline_layer_selection = None;
        app.session.pending_timeline_frame = None;
    }

    // Canvas backdrop — area outside the stage paper. An optional theme
    // bitmap is cropped to cover the viewport, with the theme colour as fallback.
    let backdrop_path = app.settings.theme.canvas_background_image.clone();
    let backdrop_darkening = app.settings.theme.canvas_background_darkening;
    let painted_image = backdrop_path.as_deref().and_then(|path| {
        app.textures
            .canvas_background_texture(ui.ctx(), path)
            .map(|(texture, [width, height])| {
                let image_size = vec2(width as f32, height as f32);
                let scale =
                    (canvas_rect.width() / image_size.x).max(canvas_rect.height() / image_size.y);
                let image_rect = Rect::from_center_size(canvas_rect.center(), image_size * scale);
                painter.image(
                    texture,
                    image_rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            })
    });
    if painted_image.is_none() {
        painter.rect_filled(canvas_rect, 0.0, app.settings.theme.canvas_bg.to_color32());
    } else if backdrop_darkening > 0 {
        let alpha = ((u16::from(backdrop_darkening) * 255) / 100) as u8;
        painter.rect_filled(canvas_rect, 0.0, Color32::from_black_alpha(alpha));
    }

    let stage_w = app.state.project.meta.stage_width as f32;
    let stage_h = app.state.project.meta.stage_height as f32;

    // Auto-fit base scale; user zoom is a multiplier on top of that, so zoom=1
    // always means "fits the canvas no matter the canvas size".
    let fit_scale = (canvas_rect.width() * 0.9 / stage_w)
        .min(canvas_rect.height() * 0.9 / stage_h)
        .max(ZOOM_MIN);

    // The free 3D view has its own way of coming closer and sliding.
    if interactive && app.session.tools3d.orbit.is_none() {
        handle_viewport_input(app, &response, canvas_rect, fit_scale, ui.ctx());
    }
    let frame_time = ui.ctx().input(|input| input.predicted_dt);
    if app.session.viewport.step_glide(frame_time) {
        ui.ctx().request_repaint();
    }

    // The free 3D camera looks from the middle of the canvas. Seen through
    // the 2D pan and zoom, the scene it circles sat wherever the canvas had
    // been slid to, so turning and coming closer happened off to one side.
    // The 2D view is kept for when the free camera is put away.
    let (zoom, pan) = if app.session.tools3d.orbit.is_some() {
        (1.0, egui::Vec2::ZERO)
    } else {
        let pan = app.session.viewport.pan;
        (app.session.viewport.zoom, vec2(pan.x, pan.y))
    };
    let scale = (fit_scale * zoom).clamp(ZOOM_MIN, fit_scale * ZOOM_MAX);
    let scaled = vec2(stage_w * scale, stage_h * scale);
    let center = canvas_rect.center() + pan;
    let stage_rect = Rect::from_min_size(
        pos2(center.x - scaled.x * 0.5, center.y - scaled.y * 0.5),
        scaled,
    );

    let free_view = crate::tools3d::free_view(app);
    let _free_view = q0glblend::FreeViewGuard::set(free_view);
    if free_view.is_none() {
        let stage_style = app.settings.theme.stage_style;
        let chrome = crate::ui::chrome(ui.ctx());
        chrome.pasteboard(
            &painter,
            canvas_rect,
            stage_rect,
            painted_image
                .is_none()
                .then(|| app.settings.theme.canvas_bg.to_color32()),
            scale,
        );

        if let Some(space) = readout {
            let pointer = response.hover_pos().map(|p| (p - stage_rect.min) / scale);
            paint_stage_readout(ui, space, app, pointer);
        }

        // Drop shadow or light-table glow under stage paper.
        match stage_style {
            crate::settings::StageStyle::ClassicFlash => {
                painter.rect_filled(
                    stage_rect.translate(vec2(1.0, 1.0)),
                    0.0,
                    Color32::from_black_alpha(145),
                );
            }
            crate::settings::StageStyle::CinemaFrame
            | crate::settings::StageStyle::BroadcastSafe => {
                painter.rect_filled(stage_rect.expand(3.0), 0.0, Color32::from_black_alpha(120));
            }
            crate::settings::StageStyle::Aurora => {
                for (radius, alpha) in [(12.0, 0.06), (6.0, 0.12), (2.0, 0.32)] {
                    painter.rect_stroke(
                        stage_rect.expand(radius * 0.5),
                        radius * 0.5,
                        Stroke::new(radius, Color32::WHITE.gamma_multiply(alpha)),
                    );
                }
            }
            crate::settings::StageStyle::DotMatrix => {
                painter.rect_filled(
                    stage_rect.translate(vec2(0.0, 5.0)).expand(4.0),
                    4.0,
                    Color32::from_black_alpha(38),
                );
                painter.rect_filled(
                    stage_rect.translate(vec2(0.0, 2.0)).expand(1.5),
                    2.0,
                    Color32::from_black_alpha(72),
                );
            }
            crate::settings::StageStyle::Lightbox => {
                // Soft backlit animation light-table halo radiating around the sheet.
                let glow = Color32::from_white_alpha(34);
                let inner_glow = Color32::from_white_alpha(62);
                painter.rect_filled(stage_rect.expand(11.0), 6.0, glow);
                painter.rect_filled(stage_rect.expand(4.5), 3.0, inner_glow);
            }
            crate::settings::StageStyle::Rulers
            | crate::settings::StageStyle::PixelGrid
            | crate::settings::StageStyle::Clean
            | crate::settings::StageStyle::DraftingGrid => {
                painter.rect_filled(
                    stage_rect.translate(vec2(2.0, 2.0)),
                    0.0,
                    Color32::from_black_alpha(110),
                );
            }
        }
        // Stage paper — always white (it's the user's drawing canvas, not
        // chrome). The border colour does follow the theme so dark/light
        // backdrops can frame it appropriately.
        let bg = app.state.project.meta.background_color;
        painter.rect_filled(
            stage_rect,
            0.0,
            Color32::from_rgba_unmultiplied(bg.r, bg.g, bg.b, bg.a),
        );
        let border_color = app.settings.theme.stage_border.to_color32();
        painter.rect_stroke(stage_rect, 0.0, Stroke::new(1.0_f32, border_color));

        // Framing ornaments outside the stage paper.
        match stage_style {
            crate::settings::StageStyle::ClassicFlash => {
                // Classic corner crop marks just off each corner of the stage.
                let tick = Stroke::new(1.0_f32, border_color.gamma_multiply(0.75));
                let g = 3.0;
                let len = 7.0;
                let (l, r, t, b) = (
                    stage_rect.left(),
                    stage_rect.right(),
                    stage_rect.top(),
                    stage_rect.bottom(),
                );
                painter.line_segment([pos2(l - g - len, t), pos2(l - g, t)], tick);
                painter.line_segment([pos2(l, t - g - len), pos2(l, t - g)], tick);
                painter.line_segment([pos2(r + g, t), pos2(r + g + len, t)], tick);
                painter.line_segment([pos2(r, t - g - len), pos2(r, t - g)], tick);
                painter.line_segment([pos2(l - g - len, b), pos2(l - g, b)], tick);
                painter.line_segment([pos2(l, b + g), pos2(l, b + g + len)], tick);
                painter.line_segment([pos2(r + g, b), pos2(r + g + len, b)], tick);
                painter.line_segment([pos2(r, b + g), pos2(r, b + g + len)], tick);
            }
            crate::settings::StageStyle::DraftingGrid => {
                let badge = format!(
                    "{} × {} · {} fps",
                    app.state.project.meta.stage_width,
                    app.state.project.meta.stage_height,
                    app.state.project.meta.fps
                );
                let ink = app.settings.theme.text_dim.to_color32();
                painter.text(
                    pos2(stage_rect.left(), stage_rect.top() - 4.0),
                    egui::Align2::LEFT_BOTTOM,
                    badge,
                    egui::FontId::monospace(10.5),
                    ink,
                );
            }
            crate::settings::StageStyle::DotMatrix => {
                let badge = format!(
                    "{} × {}  ·  {} fps",
                    app.state.project.meta.stage_width,
                    app.state.project.meta.stage_height,
                    app.state.project.meta.fps
                );
                let ink = app.settings.theme.text_dim.to_color32();
                let galley = painter.layout_no_wrap(badge, egui::FontId::proportional(10.5), ink);
                let pill = Rect::from_min_size(
                    pos2(
                        stage_rect.right() - galley.size().x - 12.0,
                        stage_rect.bottom() + 6.0,
                    ),
                    galley.size() + vec2(12.0, 5.0),
                );
                painter.rect_filled(
                    pill,
                    4.0,
                    app.settings.theme.panel.to_color32().gamma_multiply(0.88),
                );
                painter.rect_stroke(
                    pill,
                    4.0,
                    Stroke::new(1.0_f32, border_color.gamma_multiply(0.6)),
                );
                painter.galley(pill.center() - galley.size() * 0.5, galley, ink);
            }
            crate::settings::StageStyle::CinemaFrame => {
                let bracket = Stroke::new(
                    2.0_f32,
                    app.settings.theme.accent.to_color32().gamma_multiply(0.8),
                );
                let out = stage_rect.expand(6.0);
                let len = 14.0;
                let (l, r, t, b) = (out.left(), out.right(), out.top(), out.bottom());
                painter.line_segment([pos2(l, t), pos2(l + len, t)], bracket);
                painter.line_segment([pos2(l, t), pos2(l, t + len)], bracket);
                painter.line_segment([pos2(r, t), pos2(r - len, t)], bracket);
                painter.line_segment([pos2(r, t), pos2(r, t + len)], bracket);
                painter.line_segment([pos2(l, b), pos2(l + len, b)], bracket);
                painter.line_segment([pos2(l, b), pos2(l, b - len)], bracket);
                painter.line_segment([pos2(r, b), pos2(r - len, b)], bracket);
                painter.line_segment([pos2(r, b), pos2(r, b - len)], bracket);
            }
            crate::settings::StageStyle::Lightbox => {
                // Classic 2D animation 3-hole pegbar strip centered just above the stage paper.
                let bar_w = (stage_rect.width() * 0.54).clamp(110.0, 280.0);
                let bar_h = 14.0_f32;
                let cx = stage_rect.center().x;
                let peg_rect = Rect::from_center_size(
                    pos2(cx, stage_rect.top() - bar_h * 0.5 - 3.0),
                    vec2(bar_w, bar_h),
                );
                let bar_fill = chrome.panel_flat.gamma_multiply(0.92);
                let bar_stroke = border_color.gamma_multiply(0.85);
                let hole_fill = chrome.deep_flat;
                painter.rect_filled(peg_rect, 3.0, bar_fill);
                painter.rect_stroke(peg_rect, 3.0, Stroke::new(1.0_f32, bar_stroke));
                // Center round registration peg + two outer elongated ACME peg slots.
                let cy = peg_rect.center().y;
                painter.circle_filled(pos2(cx, cy), 3.2, hole_fill);
                painter.circle_stroke(pos2(cx, cy), 3.2, Stroke::new(1.0_f32, bar_stroke));
                let slot_dx = (bar_w * 0.34).max(26.0);
                for sign in [-1.0_f32, 1.0_f32] {
                    let slot =
                        Rect::from_center_size(pos2(cx + sign * slot_dx, cy), vec2(15.0, 5.2));
                    painter.rect_filled(slot, 2.6, hole_fill);
                    painter.rect_stroke(slot, 2.6, Stroke::new(1.0_f32, bar_stroke));
                }
            }
            crate::settings::StageStyle::BroadcastSafe => {
                let badge = format!(
                    "{}×{} @ {}fps · SAFE",
                    app.state.project.meta.stage_width,
                    app.state.project.meta.stage_height,
                    app.state.project.meta.fps
                );
                let accent = app.settings.theme.accent.to_color32();
                painter.text(
                    pos2(stage_rect.right(), stage_rect.top() - 4.0),
                    egui::Align2::RIGHT_BOTTOM,
                    badge,
                    egui::FontId::monospace(10.0),
                    accent.gamma_multiply(0.85),
                );
            }
            crate::settings::StageStyle::Rulers => {
                crate::ui::pasteboard::rulers(&painter, stage_rect, scale, chrome);
            }
            crate::settings::StageStyle::PixelGrid => {
                crate::ui::pasteboard::pixel_corners(&painter, stage_rect, chrome.accent, 3.0);
            }
            crate::settings::StageStyle::Aurora | crate::settings::StageStyle::Clean => {}
        }
    }

    let view = StageView {
        origin: stage_rect.min,
        scale,
        stage_rect,
        edit_transform: app
            .session
            .edit_in_place
            .last()
            .map(|context| context.child_to_stage)
            .unwrap_or(q0s_format::transform::Affine::IDENTITY),
    };
    app.textures.editing_mask_q0rg_id = Some(app.session.current_q0rg_id);
    let hidden_mask_art_layers = app
        .state
        .project
        .layer_metadata
        .iter()
        .filter(|(_, metadata)| {
            metadata.kind == q0s_format::v2::LayerKind::Mask && metadata.mask_preview
        })
        .map(|(key, _)| (key.q0rg_id, key.layer_id))
        .collect::<std::collections::HashSet<_>>();
    if app.textures.hidden_mask_art_layers != hidden_mask_art_layers {
        app.textures.mask_visibility_revision =
            app.textures.mask_visibility_revision.wrapping_add(1);
        app.textures.hidden_mask_art_layers = hidden_mask_art_layers;
    }
    if let Some(pointer) = interactive
        .then(|| {
            ui.ctx()
                .pointer_hover_pos()
                .filter(|pointer| canvas_rect.contains(*pointer))
        })
        .flatten()
    {
        let stage_cursor = view.screen_to_stage(pointer);
        if stage_cursor.x.is_finite() && stage_cursor.y.is_finite() {
            app.session.stage_cursor = Some(stage_cursor);
        }
    }

    // Resolve interaction before painting the project. egui is immediate-mode:
    // if tools mutate the model after `render_stage`, artwork is one UI frame
    // behind its selection handles. Input-first keeps both on the same state.
    let editing_text = app.session.text_editor.is_some() || app.session.text_canvas_click_consumed;
    let library_payload = response.dnd_hover_payload::<LibraryDragPayload>();
    let library_drag_active = library_payload.is_some();
    let ctx = ui.ctx().clone();
    if library_payload.as_deref().is_some_and(|payload| {
        !crate::panels::library::library_drag_item_is_audio_only(app, *payload)
    }) {
        crate::cursors::request(&ctx, crate::cursors::CursorKind::LibraryDrop);
    }
    let camera_editing = app.camera_track_is_selected();
    if interactive && camera_editing && !library_drag_active && !editing_text {
        handle_camera_stage_input(app, &response, &view, &ctx);
    }
    if free_view.is_none() && app.state.project.camera_on(app.session.current_q0rg_id) {
        draw_camera_background_outside_stage(
            app,
            &painter,
            &view,
            canvas_rect,
            app.session.current_frame,
        );
    }
    if interactive && !library_drag_active && !editing_text && !camera_editing {
        let tools_started = std::time::Instant::now();
        if app.session.tools3d.active() {
            crate::tools3d::handle(app, &response, &view);
        } else if app.session.raster.active() {
            crate::raster::handle(app, &response, &view, &ctx);
        } else if !crate::frame_edit::handle(app, &response, &view, &ctx)
            && !crate::plugins::stage_input(app, &response, &view)
        {
            crate::tools::handle(app, &response, &painter, &view, &ctx);
        }
        app.perf
            .record(crate::perf::PerfSpan::ToolHandle, tools_started.elapsed());
    }
    // Tool input can enter another q0rg on double-click, so resolve the scene
    // identity only after interaction has finished for this frame.
    let q0rg_id = app.session.current_q0rg_id;
    let frame = app.session.current_frame;
    let timeline = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id);
    let frame_count = timeline.map_or(0, |q| q.frame_count);
    let onion_enabled = app.session.onion.enabled
        && (!app.session.playing || app.settings.onion_skin_during_playback)
        && ((app.session.onion.before > 0 && frame > 0)
            || (app.session.onion.after > 0 && frame.saturating_add(1) < frame_count));
    let outlined_layers = app
        .session
        .outline_layers
        .iter()
        .filter_map(|(outlined_q0rg, layer_id)| {
            (free_view.is_none() && *outlined_q0rg == q0rg_id).then_some(*layer_id)
        })
        .collect::<std::collections::HashSet<_>>();
    let text_preview = crate::text_tool::scene_preview(app, &ctx);
    // A running physics preview draws its baked copy of the project instead.
    let physics_preview = text_preview
        .is_none()
        .then(|| crate::sim_preview::stage_project(app))
        .flatten();
    let preview_state_id = egui::Id::new("painted_text_scene_preview");
    let previous_preview = ctx.data(|data| data.get_temp::<(u64, u16)>(preview_state_id));
    let current_preview = text_preview.as_ref().map(|p| (p.revision, p.asset_id));
    if previous_preview != current_preview {
        if let Some((_, id)) = current_preview.or(previous_preview) {
            app.textures.invalidate_asset(id);
        }
        ctx.data_mut(|data| {
            if let Some(current) = current_preview {
                data.insert_temp(preview_state_id, current);
            } else {
                data.remove::<(u64, u16)>(preview_state_id);
            }
        });
    }
    app.textures.hidden_text_placement = if text_preview.is_some() {
        None
    } else {
        app.session
            .text_editor
            .as_ref()
            .and_then(|draft| draft.placement)
            .map(|r| (r.q0rg_id, r.layer_id, r.placement_idx))
    };
    app.textures.interactive_transform = ui.input(|i| i.pointer.primary_down());
    app.textures.gpu_filter_cache_enabled = !app.session.playing
        && !app.textures.interactive_transform
        && !onion_enabled
        && !app.session.onion.edit_frames;

    // Editing inside a q0rg uses a subtle full-stage veil. The veil is drawn
    // before the symbol, so the current q0rg remains crisp while the canvas
    // behind it recedes. Its RGB comes from the active theme/.q7s.
    if !breadcrumb_is_at_root(app) {
        draw_symbol_edit_backdrop(app, &painter, &view);
    }

    // A single render pass owns immutable id lookups and rig-pose memoization for
    // every onion frame plus the live frame painted below.
    let render_revision = (
        app.active_project_tab_id().unwrap_or(0),
        text_preview
            .as_ref()
            .map(|p| p.revision)
            .or(physics_preview.as_ref().map(|(_, revision)| *revision))
            .unwrap_or(app.state.render_revision()),
    );
    app.textures.editing_mask_q0rg_id = Some(q0rg_id);
    app.textures.update_video_scrubbing(
        q0rg_id,
        frame,
        app.session.playing,
        app.session.timeline_scrubbing,
    );
    app.textures.reset_stage_traversal_stats();
    q0glblend::reset_paint_diagnostics();
    let scene_started = std::time::Instant::now();
    let mut render_pass = StageRenderPass::new_with_revision(
        text_preview
            .as_ref()
            .map(|p| p.project.as_ref())
            .or(physics_preview
                .as_ref()
                .map(|(project, _)| project.as_ref()))
            .unwrap_or(&app.state.project),
        &mut app.textures,
        Some(render_revision),
    );
    if let Some(context) = app.session.edit_in_place.last().copied() {
        let parent_view = StageView {
            edit_transform: context.parent_to_stage,
            ..view
        };
        render_pass.render_tinted_excluding_placement(
            &painter,
            context.parent_q0rg_id,
            context.parent_frame,
            &parent_view,
            &mut app.textures,
            ui.ctx(),
            Color32::from_rgba_unmultiplied(175, 175, 185, 150),
            context.layer_id,
            context.placement_idx,
        );
    }
    // Seen from aside, everything goes through the 3D pass.
    let _free_view = q0glblend::FreeViewGuard::set(free_view);
    let free_view_onion = free_view.is_some() && onion_enabled;
    if free_view.is_some() {
        crate::tools3d::paint_ground(app, &painter, &view);
        if free_view_onion {
            render_pass.draw_free_view_paper_separately(&painter, q0rg_id, frame, &view);
        }
    }
    if free_view.is_some() && !free_view_onion {
        render_pass.render(&painter, q0rg_id, frame, &view, &mut app.textures, ui.ctx());
    } else if free_view.is_none() && app.session.outline_mode {
        crate::render::render_stage_outline(
            &painter,
            &render_pass,
            q0rg_id,
            frame,
            &view,
            &app.textures.hidden_mask_art_layers,
            (text_preview.is_none() && physics_preview.is_none()).then(|| app.state.revision()),
        );
    } else {
        // Ghosts (onion skin's `before` past and `after` upcoming frames, and
        // Edit frames' other frames) are drawn inside the live frame, each
        // right under its own layer: the layers below stay under it, the
        // layer's own art covers it, and lights and 3D still see one frame.
        // Past frames get a cool (blueish) tint, upcoming a warm (orange) one.
        let mut ghosts: Vec<crate::render::OnionFrame> = Vec::new();
        if app.session.onion.edit_frames {
            for (sample, layers) in crate::frame_edit::preview_layers(app) {
                ghosts.push(crate::render::OnionFrame {
                    frame: sample,
                    tint: Color32::WHITE,
                    layers: layers.into_iter().collect(),
                });
            }
        }
        if onion_enabled && frame_count > 0 {
            let layers = onion_layers(app, q0rg_id);
            for offset in (-(app.session.onion.before as i32)..=(app.session.onion.after as i32))
                .filter(|offset| *offset != 0)
            {
                let target = frame as i32 + offset;
                if layers.is_empty() || target < 0 || target >= frame_count as i32 {
                    continue;
                }
                ghosts.push(crate::render::OnionFrame {
                    frame: target as u16,
                    tint: onion_tint_for(
                        offset,
                        app.session.onion.before,
                        app.session.onion.after,
                        app.settings.theme.onion_past.to_color32(),
                        app.settings.theme.onion_future.to_color32(),
                    ),
                    layers: layers.clone(),
                });
            }
        }
        let excluded = (!outlined_layers.is_empty()).then_some(&outlined_layers);
        if !ghosts.is_empty() {
            render_pass.render_with_onion(
                &painter,
                q0rg_id,
                frame,
                &view,
                &mut app.textures,
                ui.ctx(),
                excluded,
                crate::render::OnionGhosts::new(&ghosts, onion_enabled && app.settings.onion_unlit),
            );
        } else if let Some(excluded) = excluded {
            render_pass.render_tinted_excluding_layers(
                &painter,
                q0rg_id,
                frame,
                &view,
                &mut app.textures,
                ui.ctx(),
                Color32::WHITE,
                excluded,
            );
        } else {
            render_pass.render(&painter, q0rg_id, frame, &view, &mut app.textures, ui.ctx());
        }
        if !outlined_layers.is_empty() {
            crate::render::render_stage_outline_layers(
                &painter,
                &render_pass,
                q0rg_id,
                frame,
                &view,
                &outlined_layers,
                &app.textures.hidden_mask_art_layers,
                (text_preview.is_none() && physics_preview.is_none()).then(|| app.state.revision()),
            );
        }
    }

    // Inside a symbol, its registration point: where its instances' X and
    // Y are measured from.
    if !breadcrumb_is_at_root(app) && free_view.is_none() {
        draw_registration_mark(
            &painter,
            view.stage_to_screen(q0s_format::v2::Vec2::new(0.0, 0.0)),
        );
    }
    crate::select_all::note_stage(ui.ctx(), response.rect);
    let scene_elapsed = scene_started.elapsed();
    let traversal = app.textures.stage_traversal_stats();
    app.textures.record_stage_work_timings(&mut app.perf);
    let gpu = q0glblend::take_paint_diagnostics();
    let gpu_timing = q0glblend::take_gpu_callback_timing();
    app.perf.set_scene_context(crate::perf::ScenePerfContext {
        zoom: app.session.viewport.zoom,
        view_scale: view.effective_scale(),
        pan_x: app.session.viewport.pan.x,
        pan_y: app.session.viewport.pan.y,
        pointer_over_stage: response.hovered(),
        cursor_stage: response.hover_pos().map(|position| {
            let stage = view.screen_to_stage(position);
            [stage.x, stage.y]
        }),
        q0rg_id,
        frame,
        tool: app.session.current_tool.label(),
        q0rg_visits: traversal.q0rg_visits,
        active_placements: traversal.active_placements,
        vector_instances_batched: traversal.vector_instances_batched,
        vector_batches: traversal.vector_batches,
        vector_vertices: traversal.vector_vertices,
        vector_indices: traversal.vector_indices,
        vector_fallbacks: traversal.vector_fallbacks,
        gpu_callbacks: gpu.callbacks,
        filtered_callbacks: gpu.filtered_callbacks,
        blur_passes: gpu.blur_passes,
        glow_passes: gpu.glow_passes,
        filter_pixel_passes: gpu.filter_pixel_passes,
        max_filter_region_pixels: gpu.max_filter_region_pixels,
        gpu_timer_initialized: gpu_timing.timer_queries_initialized,
        gpu_timer_supported: gpu_timing.timer_queries_supported,
        gpu_filter_samples: gpu_timing.gpu_samples,
        gpu_filter_total_ns: gpu_timing.gpu_total_ns,
        gpu_filter_max_ns: gpu_timing.gpu_max_ns,
        gpu_filter_dropped_samples: gpu_timing.gpu_dropped_samples,
        gpu_filter_cpu_callbacks: gpu_timing.cpu_samples,
        gpu_filter_cpu_total_ns: gpu_timing.cpu_total_ns,
        gpu_filter_cpu_max_ns: gpu_timing.cpu_max_ns,
        gpu_filter_cpu_max_region_width: gpu_timing.cpu_max_region_width,
        gpu_filter_cpu_max_region_height: gpu_timing.cpu_max_region_height,
        gpu_filter_cpu_max_blur_passes: gpu_timing.cpu_max_blur_passes,
        gpu_filter_cpu_max_glow_passes: gpu_timing.cpu_max_glow_passes,
        gpu_filter_cpu_max_primitive_count: gpu_timing.cpu_max_primitive_count,
        gpu_filter_cpu_max_vertex_count: gpu_timing.cpu_max_vertex_count,
        gpu_filter_cpu_max_index_count: gpu_timing.cpu_max_index_count,
        gpu_filter_cpu_max_target_setup_ns: gpu_timing.cpu_max_target_setup_ns,
        gpu_filter_cpu_max_raster_ns: gpu_timing.cpu_max_raster_ns,
        gpu_filter_cpu_max_raster_clear_ns: gpu_timing.cpu_max_raster_clear_ns,
        gpu_filter_cpu_max_raster_upload_ns: gpu_timing.cpu_max_raster_upload_ns,
        gpu_filter_cpu_max_raster_draw_ns: gpu_timing.cpu_max_raster_draw_ns,
        gpu_filter_cpu_max_raster_resolve_ns: gpu_timing.cpu_max_raster_resolve_ns,
        gpu_filter_cpu_max_raster_other_ns: gpu_timing.cpu_max_raster_other_ns,
        gpu_filter_cpu_max_filter_ns: gpu_timing.cpu_max_filter_ns,
        gpu_filter_cpu_max_composite_ns: gpu_timing.cpu_max_composite_ns,
        gpu_filter_cache_hits: gpu_timing.filtered_cache_hits,
        gpu_filter_cache_misses: gpu_timing.filtered_cache_misses,
    });
    app.perf
        .record(crate::perf::PerfSpan::SceneRender, scene_elapsed);

    if app.state.project.camera_on(q0rg_id) && free_view.is_none() {
        draw_camera_overlay(app, &painter, &view, frame);
    }
    if free_view.is_none()
        && app.settings.theme.stage_style == crate::settings::StageStyle::BroadcastSafe
    {
        let accent = app.settings.theme.accent.to_color32();
        let action_safe = stage_rect.shrink2(stage_rect.size() * 0.05);
        let title_safe = stage_rect.shrink2(stage_rect.size() * 0.10);
        painter.rect_stroke(
            action_safe,
            0.0,
            Stroke::new(1.0_f32, accent.gamma_multiply(0.38)),
        );
        painter.rect_stroke(
            title_safe,
            0.0,
            Stroke::new(1.0_f32, Color32::from_white_alpha(120)),
        );
        // Crisp center registration crosshair.
        let c = stage_rect.center();
        let cross = Stroke::new(1.0_f32, accent.gamma_multiply(0.55));
        painter.line_segment([pos2(c.x - 8.0, c.y), pos2(c.x - 2.5, c.y)], cross);
        painter.line_segment([pos2(c.x + 2.5, c.y), pos2(c.x + 8.0, c.y)], cross);
        painter.line_segment([pos2(c.x, c.y - 8.0), pos2(c.x, c.y - 2.5)], cross);
        painter.line_segment([pos2(c.x, c.y + 2.5), pos2(c.x, c.y + 8.0)], cross);
    }

    // Library drag-and-drop uses the real renderer for items from the active
    // project. Cross-project ids may collide with the active texture cache, so
    // foreign items use their source project's real bounds as a safe ghost until
    // drop imports/remaps the graph into this project.
    if let (Some(payload), Some(pointer)) =
        (library_payload.as_deref(), ui.ctx().pointer_interact_pos())
    {
        if crate::panels::library::library_drag_item_is_audio_only(app, *payload) {
            // Audio is timeline media, never a display object.
        } else {
            let stage_position = view.screen_to_stage(pointer);
            if Some(payload.source_tab_id) == app.active_project_tab_id() {
                if let Some(target) = library_item_target(&app.state.project, payload.item) {
                    let transform =
                        centered_target_transform(&app.state.project, target, stage_position);
                    render_target_preview_with_revision(
                        &painter,
                        &app.state.project,
                        target,
                        frame,
                        transform,
                        &view,
                        &mut app.textures,
                        ui.ctx(),
                        Color32::from_white_alpha(176),
                        Some(render_revision),
                    );
                    let preview = q0s_format::v2::Placement {
                        pivot: None,
                        instance_id: 0,
                        frame,
                        target,
                        transform,
                        tween: q0s_format::v2::Tween::None,
                        fx: Default::default(),
                    };
                    if let Some((min_x, min_y, max_x, max_y)) =
                        crate::render::placement_bbox(&app.state.project, &preview)
                    {
                        painter.rect_stroke(
                            view.stage_bounds_to_screen(
                                q0s_format::v2::Vec2::new(min_x, min_y),
                                q0s_format::v2::Vec2::new(max_x, max_y),
                            ),
                            0.0,
                            Stroke::new(1.5_f32, app.settings.theme.accent.to_color32()),
                        );
                    }
                }
            } else if let Some(source) = app.project_for_document_tab(payload.source_tab_id) {
                if let Some(target) = library_item_target(source, payload.item) {
                    let transform = centered_target_transform(source, target, stage_position);
                    if let Some((min_x, min_y, max_x, max_y)) =
                        crate::render::target_local_bbox(source, target, None)
                    {
                        let affine = q0s_format::transform::Affine::from_transform(transform);
                        let corners = [
                            affine.apply(q0s_format::v2::Vec2::new(min_x, min_y)),
                            affine.apply(q0s_format::v2::Vec2::new(max_x, min_y)),
                            affine.apply(q0s_format::v2::Vec2::new(max_x, max_y)),
                            affine.apply(q0s_format::v2::Vec2::new(min_x, max_y)),
                        ];
                        let min_x = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
                        let min_y = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
                        let max_x = corners
                            .iter()
                            .map(|p| p.x)
                            .fold(f32::NEG_INFINITY, f32::max);
                        let max_y = corners
                            .iter()
                            .map(|p| p.y)
                            .fold(f32::NEG_INFINITY, f32::max);
                        painter.rect_stroke(
                            view.stage_bounds_to_screen(
                                q0s_format::v2::Vec2::new(min_x, min_y),
                                q0s_format::v2::Vec2::new(max_x, max_y),
                            ),
                            0.0,
                            Stroke::new(1.5_f32, app.settings.theme.accent.to_color32()),
                        );
                    }
                }
            }
        }
    }
    let stage_drop_pos = ui.input(|input| {
        input
            .pointer
            .interact_pos()
            .or_else(|| input.pointer.latest_pos())
    });
    if let Some(payload) = interactive
        .then(|| {
            response
                .dnd_release_payload::<LibraryDragPayload>()
                .or_else(|| {
                    (ui.input(|input| input.pointer.any_released())
                        && stage_drop_pos.is_some_and(|pos| response.rect.contains(pos)))
                    .then(|| egui::DragAndDrop::take_payload::<LibraryDragPayload>(ui.ctx()))
                    .flatten()
                })
        })
        .flatten()
    {
        if crate::panels::library::library_drag_item_is_audio_only(app, *payload) {
            app.session.status = "drop audio onto a timeline frame".to_string();
        } else if let Some(pointer) = stage_drop_pos {
            let stage_position = view.screen_to_stage(pointer);
            app.queue(Action::PlaceLibraryDragAt(*payload, stage_position));
        }
    }

    if interactive && app.settings.show_fps {
        crate::fps::paint(ui.ctx(), canvas_rect);
    }
    // Canvas text UI and transient overlays stay above the freshly rendered scene.
    let editing_text = interactive && crate::text_tool::render_canvas(app, ui, &view, canvas_rect);
    if app.session.tools3d.active() {
        crate::tools3d::draw_overlay(app, &response, &painter, &view);
    } else if app.session.raster.active() {
        crate::raster::stage::draw_overlay(app, &response, &painter, &view);
    } else if !editing_text {
        if interactive {
            crate::tools::draw_overlay(app, &response, &painter, &view);
        }
        let selection_started = std::time::Instant::now();
        if crate::frame_edit::owns_selection_overlay(app) {
            crate::frame_edit::draw_overlay(app, &painter, &view);
        } else {
            crate::tools::draw_selection_overlay(app, &painter, &view);
        }
        if interactive {
            crate::tween_tools::draw_motion_paths(app, &painter, &view);
        }
        app.perf.record(
            crate::perf::PerfSpan::SelectionOverlay,
            selection_started.elapsed(),
        );
    }
    crate::tools::draw_brush_size_preview(app, &painter, &view);
    crate::plugins::paint_stage(app, &painter, &view);
    crate::online::paint_stage_edits(app, &painter, &view);
    if interactive && !editing_text {
        crate::tools3d::view_bar(app, ui, canvas_rect);
    }

    // Right-click context menu — pre-select the placement under cursor so the
    // menu's actions act on what the user actually right-clicked. While a
    // freehand stroke is active, suppress egui's long-touch secondary click so
    // resting a stylus on the canvas never hijacks drawing with a context menu.
    let drawing_now = matches!(
        app.session.tool_state,
        crate::state::ToolState::BrushDrawing { .. }
            | crate::state::ToolState::AdvancedBrushDrawing { .. }
            | crate::state::ToolState::EraserDrawing { .. }
            | crate::state::ToolState::FreehandDrawing { .. }
    ) || app.session.raster.painting();
    let allow_stage_menu = interactive && !editing_text && !drawing_now;
    if allow_stage_menu && response.secondary_clicked() && !app.session.onion.edit_frames {
        if let Some(p) = response.interact_pointer_pos() {
            let stage_pos = view.screen_to_stage(p);
            let clicked_selection = crate::tools::selection_at_point_cached_for_scale(
                &app.state.project,
                &mut app.textures,
                q0rg_id,
                app.session.current_frame,
                stage_pos,
                view.effective_scale(),
            )
            .unwrap_or(crate::state::Selection::None);
            if !right_click_inside_selection(app, stage_pos, &clicked_selection) {
                app.session.selection = clicked_selection;
            }
        }
    }
    if allow_stage_menu {
        if response.secondary_clicked() {
            // Where the menu was opened, for plugins' stage menu items.
            let at = app.session.stage_cursor;
            ui.ctx()
                .data_mut(|data| data.insert_temp(egui::Id::new("stage_menu_at"), at));
        }
        response.context_menu(|ui| stage_context_menu(app, ui));
    }

    if !breadcrumb_is_at_root(app) {
        let inner = Rect::from_min_size(stage_rect.min, vec2(stage_rect.width(), 18.0));
        painter.rect_filled(inner, 0.0, Color32::from_black_alpha(64));
        painter.text(
            inner.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            format!("inside {}", current_q0rg_name(app)),
            FontId::proportional(11.0),
            Color32::WHITE,
        );
    }
    app.textures.editing_mask_q0rg_id = None;
    app.perf
        .record(crate::perf::PerfSpan::Stage, stage_started.elapsed());
}

/// Which part of the camera frame `pointer` is on: a corner zooms it, just
/// outside a corner turns it, anywhere else moves it.
fn camera_drag_mode(
    corners: &[egui::Pos2; 4],
    pointer: egui::Pos2,
) -> crate::state::CameraDragMode {
    let nearest = corners
        .iter()
        .map(|corner| corner.distance(pointer))
        .fold(f32::INFINITY, f32::min);
    if nearest <= 9.0 {
        crate::state::CameraDragMode::Zoom
    } else if nearest <= 28.0 && !camera_frame_contains(corners, pointer) {
        crate::state::CameraDragMode::Rotate
    } else {
        crate::state::CameraDragMode::Move
    }
}

fn camera_frame_contains(corners: &[egui::Pos2; 4], point: egui::Pos2) -> bool {
    let mut sign = 0.0_f32;
    for index in 0..4 {
        let a = corners[index];
        let b = corners[(index + 1) % 4];
        let cross = (b.x - a.x) * (point.y - a.y) - (b.y - a.y) * (point.x - a.x);
        if cross.abs() < 1.0e-6 {
            continue;
        }
        if sign == 0.0 {
            sign = cross.signum();
        } else if cross.signum() != sign {
            return false;
        }
    }
    true
}

/// The camera track selected: drag its frame on stage to move, zoom (its
/// corners) or turn it (just outside them). The key this makes inside a
/// camera tween splits it, so the camera keeps moving on to the next key.
/// Space and the middle button still pan the view, never the camera.
fn handle_camera_stage_input(
    app: &mut EditorApp,
    response: &egui::Response,
    view: &StageView,
    ctx: &egui::Context,
) {
    let panning = app.session.viewport.hand_active
        || app.session.viewport.panning
        || ctx.input(|input| input.key_down(Key::Space) || input.pointer.middle_down());
    if panning {
        app.session.camera_stage_drag = None;
        return;
    }
    let frame = app.session.current_frame;
    let corners = camera_viewport_corners(app, view, frame);
    if app.session.camera_stage_drag.is_none() {
        if let Some(hover) = response.hover_pos() {
            ctx.set_cursor_icon(match camera_drag_mode(&corners, hover) {
                crate::state::CameraDragMode::Move => egui::CursorIcon::Grab,
                crate::state::CameraDragMode::Zoom => egui::CursorIcon::ResizeNwSe,
                crate::state::CameraDragMode::Rotate => egui::CursorIcon::Alias,
            });
        }
    }
    if response.drag_started_by(PointerButton::Primary) {
        let press = ctx
            .input(|input| input.pointer.press_origin())
            .or_else(|| response.interact_pointer_pos());
        if let Some(press) = press {
            let scene = app.session.current_q0rg_id;
            let state = app.state.project.camera_state_in(scene, frame);
            // Zoom and turn round where the camera is shown, parent and all.
            let shown = app.state.project.camera_world_state_in(scene, frame);
            let center =
                view.stage_to_screen(q0s_format::v2::Vec2::new(shown.center_x, shown.center_y));
            app.history
                .snapshot_with_session(&app.state.project, &app.session);
            app.camera_mut().insert_key(frame, state);
            app.state.mark_dirty();
            app.session.camera_stage_drag = Some(crate::state::CameraStageDrag {
                mode: camera_drag_mode(&corners, press),
                start: state,
                press: (press.x, press.y),
                center: (center.x, center.y),
            });
        }
    }
    let Some(drag) = app.session.camera_stage_drag else {
        return;
    };
    if !response.dragged_by(PointerButton::Primary) {
        if !ctx.input(|input| input.pointer.primary_down()) {
            app.session.camera_stage_drag = None;
        }
        return;
    }
    let Some(pointer) = ctx.input(|input| input.pointer.latest_pos()) else {
        return;
    };
    let press = pos2(drag.press.0, drag.press.1);
    let center = pos2(drag.center.0, drag.center.1);
    let mut state = drag.start;
    match drag.mode {
        crate::state::CameraDragMode::Move => {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            let from = view.screen_to_stage(press);
            let to = view.screen_to_stage(pointer);
            state.center_x += to.x - from.x;
            state.center_y += to.y - from.y;
        }
        crate::state::CameraDragMode::Zoom => {
            ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
            let before = press.distance(center).max(1.0);
            let now = pointer.distance(center).max(1.0);
            state.zoom = (drag.start.zoom * before / now).clamp(0.02, 64.0);
        }
        crate::state::CameraDragMode::Rotate => {
            ctx.set_cursor_icon(egui::CursorIcon::Alias);
            let angle = |point: egui::Pos2| (point.y - center.y).atan2(point.x - center.x);
            let mut turn = angle(pointer) - angle(press);
            if ctx.input(|input| input.modifiers.shift) {
                let step = std::f32::consts::PI / 12.0;
                turn = ((drag.start.rotation + turn) / step).round() * step - drag.start.rotation;
            }
            state.rotation = drag.start.rotation + turn;
        }
    }
    if !(state.center_x.is_finite()
        && state.center_y.is_finite()
        && state.zoom.is_finite()
        && state.rotation.is_finite())
    {
        return;
    }
    if let Some(key) = app
        .state
        .project
        .runtime
        .camera
        .keys
        .iter_mut()
        .find(|key| key.frame == frame)
    {
        key.state = state;
        app.state.mark_dirty();
        app.session.status = match drag.mode {
            crate::state::CameraDragMode::Move => format!("camera moved at frame {}", frame + 1),
            crate::state::CameraDragMode::Zoom => format!(
                "camera zoom {:.0}% at frame {}",
                state.zoom * 100.0,
                frame + 1
            ),
            crate::state::CameraDragMode::Rotate => format!(
                "camera turned {:.0}\u{b0} at frame {}",
                state.rotation.to_degrees(),
                frame + 1
            ),
        };
    }
}

fn draw_camera_overlay(app: &EditorApp, painter: &egui::Painter, view: &StageView, frame: u16) {
    let state = app
        .state
        .project
        .camera_world_state_in(app.session.current_q0rg_id, frame);
    let corners = camera_viewport_corners(app, view, frame);
    let selected = app.session.camera_track_selected;
    let color = if selected {
        app.settings.theme.accent.to_color32()
    } else {
        app.settings.theme.accent.to_color32().gamma_multiply(0.65)
    };
    let stroke = Stroke::new(if selected { 2.0_f32 } else { 1.25_f32 }, color);
    for index in 0..4 {
        painter.line_segment([corners[index], corners[(index + 1) % 4]], stroke);
    }
    if selected {
        for corner in corners {
            painter.rect_filled(Rect::from_center_size(corner, vec2(7.0, 7.0)), 1.0, color);
        }
        let center =
            view.stage_to_screen(q0s_format::v2::Vec2::new(state.center_x, state.center_y));
        painter.circle_stroke(center, 5.0, Stroke::new(1.5_f32, color));
        painter.line_segment(
            [
                pos2(center.x - 8.0, center.y),
                pos2(center.x + 8.0, center.y),
            ],
            Stroke::new(1.0_f32, color),
        );
        painter.line_segment(
            [
                pos2(center.x, center.y - 8.0),
                pos2(center.x, center.y + 8.0),
            ],
            Stroke::new(1.0_f32, color),
        );
    }
}

fn draw_camera_background_outside_stage(
    app: &EditorApp,
    painter: &egui::Painter,
    view: &StageView,
    canvas_rect: Rect,
    frame: u16,
) {
    let camera = Shape::convex_polygon(
        camera_viewport_corners(app, view, frame).to_vec(),
        {
            let bg = app.state.project.meta.background_color;
            Color32::from_rgba_unmultiplied(bg.r, bg.g, bg.b, bg.a)
        },
        Stroke::NONE,
    );
    let visible_stage = view.stage_rect.intersect(canvas_rect);
    if !visible_stage.is_positive() {
        painter.add(camera);
        return;
    }

    // The stage already has the project background. Extend that same color
    // only into the camera viewport beyond the visible stage paper.
    let outside_stage = [
        (
            canvas_rect.min,
            pos2(canvas_rect.right(), visible_stage.top()),
        ),
        (
            pos2(canvas_rect.left(), visible_stage.bottom()),
            canvas_rect.max,
        ),
        (
            pos2(canvas_rect.left(), visible_stage.top()),
            pos2(visible_stage.left(), visible_stage.bottom()),
        ),
        (
            pos2(visible_stage.right(), visible_stage.top()),
            pos2(canvas_rect.right(), visible_stage.bottom()),
        ),
    ];
    for (min, max) in outside_stage {
        let clip = Rect::from_min_max(min, max);
        if clip.is_positive() {
            painter.with_clip_rect(clip).add(camera.clone());
        }
    }
}

fn camera_viewport_corners(app: &EditorApp, view: &StageView, frame: u16) -> [egui::Pos2; 4] {
    let state = app
        .state
        .project
        .camera_world_state_in(app.session.current_q0rg_id, frame);
    let half_w = f32::from(app.state.project.meta.stage_width) * 0.5 / state.zoom.max(0.01);
    let half_h = f32::from(app.state.project.meta.stage_height) * 0.5 / state.zoom.max(0.01);
    let (sin, cos) = state.rotation.sin_cos();
    let to_screen = |dx: f32, dy: f32| {
        let x = state.center_x + cos * dx - sin * dy;
        let y = state.center_y + sin * dx + cos * dy;
        view.stage_to_screen(q0s_format::v2::Vec2::new(x, y))
    };
    [
        to_screen(-half_w, -half_h),
        to_screen(half_w, -half_h),
        to_screen(half_w, half_h),
        to_screen(-half_w, half_h),
    ]
}

fn library_item_target(
    project: &q0s_format::v2::ProjectV2,
    item: LibraryItem,
) -> Option<q0s_format::v2::Target> {
    match item {
        LibraryItem::Q0rg(id) => project
            .q0rgs
            .iter()
            .any(|q0rg| q0rg.q0rg_id == id)
            .then_some(q0s_format::v2::Target::Q0rg(id)),
        LibraryItem::Asset(id) => project
            .assets
            .iter()
            .any(|asset| asset.id() == id)
            .then_some(q0s_format::v2::Target::Asset(id)),
    }
}

fn draw_symbol_edit_backdrop(app: &EditorApp, painter: &egui::Painter, view: &StageView) {
    let (rect, color) =
        symbol_edit_backdrop_spec(view.stage_rect, app.settings.theme.symbol_edit_mask);
    painter.rect_filled(rect, 0.0, color);
}

/// A small ringed cross at a symbol's registration point.
fn draw_registration_mark(painter: &egui::Painter, at: egui::Pos2) {
    let dark = Stroke::new(3.0_f32, Color32::from_black_alpha(140));
    let light = Stroke::new(1.25_f32, Color32::WHITE);
    for stroke in [dark, light] {
        painter.circle_stroke(at, 4.5, stroke);
        painter.line_segment(
            [at - egui::vec2(9.0, 0.0), at + egui::vec2(9.0, 0.0)],
            stroke,
        );
        painter.line_segment(
            [at - egui::vec2(0.0, 9.0), at + egui::vec2(0.0, 9.0)],
            stroke,
        );
    }
}

fn symbol_edit_backdrop_spec(stage: Rect, mask: crate::settings::ColorRgb) -> (Rect, Color32) {
    (
        stage,
        Color32::from_rgba_unmultiplied(mask.r, mask.g, mask.b, SYMBOL_EDIT_MASK_ALPHA),
    )
}

/// Wheel-zoom (zoom-around-cursor), middle-mouse pan, and drag-stop reset of
/// the panning flag.  Tools see `Sense::click_and_drag` on the primary button
/// only, so middle-button gestures don't bleed into pen/brush/select.
fn handle_viewport_input(
    app: &mut crate::app::EditorApp,
    response: &egui::Response,
    canvas_rect: Rect,
    fit_scale: f32,
    ctx: &egui::Context,
) {
    if touch_navigation(app, canvas_rect, fit_scale, ctx) {
        return;
    }

    // --- Wheel zoom (only when hovering the canvas) -------------------------
    if response.contains_pointer() {
        let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() > 0.5 {
            let cursor = ctx
                .input(|i| i.pointer.hover_pos())
                .unwrap_or(canvas_rect.center());
            zoom_around(
                app,
                cursor,
                canvas_rect,
                fit_scale,
                scroll * ZOOM_WHEEL_FACTOR,
            );
        }
    }

    // --- Hand tool + temporary Space override + middle-click pan -----------
    // H selects Tool::Hand through the normal shortcut path. Space does not
    // replace the selected tool: while held over the stage, primary drag pans
    // exactly like MMB and releasing it restores the underlying tool.
    let typing = ctx.wants_keyboard_input();
    // A raster tool stands in for the 2D tool underneath, Hand included.
    let tool = if app.session.raster.active() {
        crate::state::Tool::Select
    } else {
        app.session.current_tool
    };
    let hand_held = hand_mode_requested(
        tool,
        typing,
        app.session.tool_state.is_drawing() || app.session.raster.painting(),
        ctx.input(|i| i.key_down(Key::Space)),
    );
    let middle_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Middle));
    let middle_released = ctx.input(|i| i.pointer.button_released(PointerButton::Middle));
    let middle_down = ctx.input(|i| i.pointer.button_down(PointerButton::Middle));
    let primary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary));
    let primary_released = ctx.input(|i| i.pointer.button_released(PointerButton::Primary));
    let primary_down = ctx.input(|i| i.pointer.button_down(PointerButton::Primary));

    if middle_pressed && response.contains_pointer() {
        app.session.viewport.panning = true;
    }
    if hand_held && primary_pressed && response.contains_pointer() {
        app.session.viewport.panning = true;
    }

    // Keep the hand latched until the current primary drag ends, even if
    // temporary Space is released a fraction earlier than the mouse button.
    app.session.viewport.hand_active =
        hand_held || (app.session.viewport.panning && primary_down && !middle_down);

    if middle_released || (primary_released && !middle_down) {
        app.session.viewport.panning = false;
        if !hand_held {
            app.session.viewport.hand_active = false;
        }
    }
    if !middle_down && !primary_down && !hand_held {
        app.session.viewport.panning = false;
        app.session.viewport.hand_active = false;
    }

    if app.session.viewport.panning {
        let d = ctx.input(|i| i.pointer.delta());
        if d != egui::Vec2::ZERO {
            app.session.viewport.glide = None;
            app.session.viewport.pan.x += d.x;
            app.session.viewport.pan.y += d.y;
        }
    }
}

/// A two-finger touch shorter than this, that barely moved, counts as a tap.
const TOUCH_TAP_SECONDS: f64 = 0.3;
const TOUCH_TAP_TRAVEL: f32 = 12.0;

/// Two or more fingers on the canvas navigate instead of drawing: pinching
/// zooms around them and dragging pans. A quick tap with two fingers undoes,
/// with three it redoes.
///
/// Returns true while the gesture owns the canvas, including the frame in
/// which the last finger lifts, so tools never see that release.
fn touch_navigation(
    app: &mut crate::app::EditorApp,
    canvas_rect: Rect,
    fit_scale: f32,
    ctx: &egui::Context,
) -> bool {
    let gesture = app.session.viewport.touch;
    if let Some(touch) = ctx.input(|i| i.multi_touch()) {
        if !gesture.active {
            if !canvas_rect.contains(touch.start_pos) {
                return false;
            }
            match touch_gesture_effect(&app.session.tool_state) {
                TouchGestureEffect::Blocked => return false,
                TouchGestureEffect::DiscardStroke => {
                    app.session.tool_state = crate::state::ToolState::Idle;
                }
                TouchGestureEffect::Keep => {}
            }
            app.session.viewport.touch = crate::state::TouchGesture {
                active: true,
                started: touch.start_time,
                center: touch.start_pos,
                ..Default::default()
            };
        }
        let gesture = &mut app.session.viewport.touch;
        gesture.most_fingers = gesture.most_fingers.max(touch.num_touches);
        gesture.center += touch.translation_delta;
        gesture.travel +=
            touch.translation_delta.length() + touch.zoom_delta.ln().abs() * canvas_rect.width();
        let center = gesture.center;
        app.session.viewport.glide = None;
        app.session.viewport.pan.x += touch.translation_delta.x;
        app.session.viewport.pan.y += touch.translation_delta.y;
        if touch.zoom_delta != 1.0 {
            zoom_around(app, center, canvas_rect, fit_scale, touch.zoom_delta.ln());
        }
        app.session.viewport.panning = true;
        return true;
    }
    if !gesture.active {
        return false;
    }
    app.session.viewport.panning = true;
    // Lifting all but one finger does not hand the touch back to the tool.
    if ctx.input(|i| i.any_touches()) {
        return true;
    }
    let quick = ctx.input(|i| i.time) - gesture.started <= TOUCH_TAP_SECONDS;
    if quick && gesture.travel <= TOUCH_TAP_TRAVEL {
        match gesture.most_fingers {
            2 => app.queue(Action::Undo),
            3 => app.queue(Action::Redo),
            _ => {}
        }
    }
    app.session.viewport.touch = crate::state::TouchGesture::default();
    true
}

enum TouchGestureEffect {
    /// Navigate and leave the tool as it is.
    Keep,
    /// The touch was the start of a stroke that has not been committed yet.
    DiscardStroke,
    /// Artwork is being edited live and cannot be abandoned halfway.
    Blocked,
}

fn touch_gesture_effect(state: &crate::state::ToolState) -> TouchGestureEffect {
    use crate::state::ToolState;
    match state {
        // Pen anchors are placed by taps, so zooming between them must not
        // lose the path.
        ToolState::Idle | ToolState::PenDrawing { .. } => TouchGestureEffect::Keep,
        ToolState::LassoDrawing { .. }
        | ToolState::FreehandDrawing { .. }
        | ToolState::BrushDrawing { .. }
        | ToolState::AdvancedBrushDrawing { .. }
        | ToolState::EraserDrawing { .. }
        | ToolState::PrimitiveDrawing { .. }
        | ToolState::Marquee { .. }
        | ToolState::SubselectMarquee { .. } => TouchGestureEffect::DiscardStroke,
        _ => TouchGestureEffect::Blocked,
    }
}

fn release_canvas_keyboard_focus(ctx: &egui::Context, interacted: bool) {
    if !interacted {
        return;
    }
    if let Some(focused) = ctx.memory(|memory| memory.focused()) {
        ctx.memory_mut(|memory| memory.surrender_focus(focused));
    }
}

fn hand_mode_requested(
    current_tool: crate::state::Tool,
    typing: bool,
    drawing: bool,
    space_down: bool,
) -> bool {
    current_tool == crate::state::Tool::Hand || (!typing && !drawing && space_down)
}

/// Apply a zoom delta keeping `cursor` (in screen px) anchored to the same
/// stage point — i.e. Photoshop/Flash-style zoom-to-cursor.
pub fn zoom_around(
    app: &mut crate::app::EditorApp,
    cursor: egui::Pos2,
    canvas_rect: Rect,
    fit_scale: f32,
    log_factor: f32,
) {
    let stage_w = app.state.project.meta.stage_width as f32;
    let stage_h = app.state.project.meta.stage_height as f32;
    app.session.viewport.glide = None;

    let old_zoom = app.session.viewport.zoom;
    let scale_old = (fit_scale * old_zoom).clamp(ZOOM_MIN, fit_scale * ZOOM_MAX);
    let center_old =
        canvas_rect.center() + vec2(app.session.viewport.pan.x, app.session.viewport.pan.y);
    let origin_old = pos2(
        center_old.x - stage_w * scale_old * 0.5,
        center_old.y - stage_h * scale_old * 0.5,
    );
    // Stage point under cursor at the old zoom
    let stage_x = (cursor.x - origin_old.x) / scale_old;
    let stage_y = (cursor.y - origin_old.y) / scale_old;

    let new_zoom = (old_zoom * (log_factor.exp())).clamp(0.05, ZOOM_MAX);
    if (new_zoom - old_zoom).abs() < f32::EPSILON {
        return;
    }
    app.session.viewport.zoom = new_zoom;

    // Solve for pan such that the same stage point lands under the same cursor.
    // origin_new = canvas.center + pan_new - half_stage_screen_new
    // cursor.x = origin_new.x + stage_x * scale_new
    // → pan_new.x = cursor.x - stage_x*scale_new - canvas.center.x + half_w*scale_new
    let scale_new = (fit_scale * new_zoom).clamp(ZOOM_MIN, fit_scale * ZOOM_MAX);
    app.session.viewport.pan.x =
        cursor.x - stage_x * scale_new - canvas_rect.center().x + stage_w * scale_new * 0.5;
    app.session.viewport.pan.y =
        cursor.y - stage_y * scale_new - canvas_rect.center().y + stage_h * scale_new * 0.5;
    app.session.status = format!("zoom {:.0}%", new_zoom * 100.0);
}

/// The way back out of nested q0rgs: a back button and the chain of parents.
/// Shows nothing at the root.
pub(crate) fn breadcrumbs(app: &mut EditorApp, ui: &mut Ui) {
    if !app.session.breadcrumb.is_empty()
        && crate::ui::icon_button(ui, crate::ui::Icon::Back, "Return to parent timeline").clicked()
    {
        app.queue(Action::ExitQ0rg);
    }
    // Build the breadcrumb chain: each entry is a clickable jump-to depth.
    // depth=0 is the root stage. depth>=1 walks down into nested q0rgs.
    let mut chain: Vec<(usize, String, bool)> = Vec::new();
    // Root: the q0rg at the bottom of the breadcrumb stack, or the current
    // q0rg itself if breadcrumb is empty.
    let root_q0rg_id = app
        .session
        .breadcrumb
        .first()
        .copied()
        .unwrap_or(app.session.current_q0rg_id);
    if !app.session.breadcrumb.is_empty() {
        let root_name = q0rg_name(app, root_q0rg_id, "Stage");
        chain.push((0, root_name, false));
    }
    for (i, parent_id) in app.session.breadcrumb.iter().enumerate().skip(1) {
        let nm = q0rg_name(app, *parent_id, "Unknown");
        chain.push((i, nm, false));
    }
    // Final tail: the q0rg we're currently editing (only show if nested).
    if !app.session.breadcrumb.is_empty() {
        let nm = q0rg_name(app, app.session.current_q0rg_id, "Unknown");
        chain.push((app.session.breadcrumb.len(), nm, true));
    }

    let mut jump: Option<usize> = None;
    for (i, (depth, name, is_current)) in chain.iter().enumerate() {
        if i > 0 {
            ui.label(
                egui::RichText::new(">")
                    .color(app.settings.theme.text_dim.to_color32())
                    .small(),
            );
        }
        let display_name = truncate_label(name, 24);
        let resp = ui
            .add(
                egui::Label::new(
                    egui::RichText::new(display_name)
                        .color(if *is_current {
                            app.settings.theme.text.to_color32()
                        } else {
                            app.settings.theme.text_dim.to_color32()
                        })
                        .small(),
                )
                .sense(Sense::click()),
            )
            .on_hover_text(name.as_str());
        if resp.clicked() && !is_current {
            jump = Some(*depth);
        }
    }
    if let Some(d) = jump {
        app.queue(Action::BreadcrumbJumpTo(d));
    }
}

/// Fit-to-window and the current zoom, laid out right to left.
pub(crate) fn zoom_controls(app: &mut EditorApp, ui: &mut Ui) {
    if crate::ui::icon_button(
        ui,
        crate::ui::Icon::Fit,
        &app.settings.hotkeys.hint(
            crate::hotkeys::ShortcutCommand::ZoomReset,
            "Fit stage to window",
        ),
    )
    .clicked()
    {
        app.queue(Action::ZoomReset);
    }
    ui.label(
        egui::RichText::new(format!("{:.0}%", app.session.viewport.zoom * 100.0,))
            .color(app.settings.theme.text_dim.to_color32())
            .small(),
    )
    .on_hover_text(format!(
        "{} x {} · {} fps · frame {}",
        app.state.project.meta.stage_width,
        app.state.project.meta.stage_height,
        app.state.project.meta.fps,
        app.session.current_frame + 1
    ));
    crate::panels::toolbar::render_snap_button(app, ui);
}

fn q0rg_name(app: &EditorApp, id: u16, fallback: &str) -> String {
    app.state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == id)
        .map(|q| crate::graphics::display_q0rg_name(q).to_string())
        .unwrap_or_else(|| fallback.to_string())
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut shortened: String = text.chars().take(keep).collect();
    shortened.push_str("...");
    shortened
}

fn breadcrumb_is_at_root(app: &EditorApp) -> bool {
    app.session.breadcrumb.is_empty()
}

fn current_q0rg_name(app: &EditorApp) -> String {
    q0rg_name(app, app.session.current_q0rg_id, "Unknown")
}

fn right_click_inside_selection(
    app: &mut EditorApp,
    stage_pos: q0s_format::v2::Vec2,
    clicked_selection: &crate::state::Selection,
) -> bool {
    use crate::state::{PlacementRef, Selection};

    let current = app.session.selection.clone();
    if matches!(
        current,
        Selection::None | Selection::Asset(_) | Selection::Q0rg(_)
    ) {
        return false;
    }

    if let Selection::RawArea {
        ref objects,
        bounds_min,
        bounds_max,
        ref clip_region,
        ..
    } = current
    {
        let in_box = stage_pos.x >= bounds_min.x
            && stage_pos.x <= bounds_max.x
            && stage_pos.y >= bounds_min.y
            && stage_pos.y <= bounds_max.y;
        if in_box {
            let inside = match clip_region {
                Some(poly) => {
                    use geo::Contains;
                    poly.contains(&geo::Point::new(
                        f64::from(stage_pos.x),
                        f64::from(stage_pos.y),
                    ))
                }
                None => true,
            };
            if inside {
                return true;
            }
        }
        let clicked_objects =
            crate::selection_edit::selected_object_refs(&app.state.project, clicked_selection);
        if !clicked_objects.is_empty()
            && clicked_objects
                .iter()
                .all(|clicked| objects.contains(clicked))
        {
            return true;
        }
        return false;
    }

    let clicked_objects =
        crate::selection_edit::selected_object_refs(&app.state.project, clicked_selection);
    let selected_objects =
        crate::selection_edit::selected_object_refs(&app.state.project, &current);
    if !clicked_objects.is_empty()
        && clicked_objects
            .iter()
            .all(|clicked| selected_objects.contains(clicked))
    {
        return true;
    }

    let selected_paths = selection_raw_paths(&current);
    let clicked_paths = selection_raw_paths(clicked_selection);
    if !clicked_paths.is_empty()
        && clicked_paths
            .iter()
            .all(|path| selected_paths.contains(path))
    {
        return true;
    }

    let selected_raw_placements: Vec<PlacementRef> = selection_raw_placements(&current);
    let clicked_raw_placements: Vec<PlacementRef> = selection_raw_placements(clicked_selection);
    if !clicked_raw_placements.is_empty()
        && clicked_raw_placements
            .iter()
            .all(|placement| selected_raw_placements.contains(placement))
    {
        return true;
    }

    if matches!(clicked_selection, Selection::None) {
        if let Some((min_x, min_y, max_x, max_y)) =
            crate::tools::selection_transform_bounds_scoped(app)
        {
            if stage_pos.x >= min_x
                && stage_pos.x <= max_x
                && stage_pos.y >= min_y
                && stage_pos.y <= max_y
            {
                return true;
            }
        }
    }

    false
}

fn selection_raw_paths(selection: &crate::state::Selection) -> Vec<crate::state::PathRef> {
    use crate::state::{PathRef, Selection};
    match selection {
        Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx,
            path_idx,
        } => vec![PathRef {
            q0rg_id: *q0rg_id,
            layer_id: *layer_id,
            placement_idx: *placement_idx,
            path_idx: *path_idx,
        }],
        Selection::StrokeSegment(seg) => vec![seg.path],
        Selection::Paths(paths) | Selection::Mixed { paths, .. } => paths.clone(),
        Selection::RawParts {
            fills,
            strokes,
            stroke_segments,
            ..
        } => {
            let mut out = fills.clone();
            out.extend(strokes.iter().copied());
            out.extend(stroke_segments.iter().map(|seg| seg.path));
            out
        }
        _ => Vec::new(),
    }
}

fn selection_raw_placements(
    selection: &crate::state::Selection,
) -> Vec<crate::state::PlacementRef> {
    use crate::state::{PlacementRef, Selection};
    match selection {
        Selection::RawArea { placements, .. } => placements.clone(),
        _ => selection_raw_paths(selection)
            .into_iter()
            .map(|p| PlacementRef {
                q0rg_id: p.q0rg_id,
                layer_id: p.layer_id,
                placement_idx: p.placement_idx,
            })
            .collect(),
    }
}

fn stage_context_menu(app: &mut EditorApp, ui: &mut egui::Ui) {
    use crate::state::Selection;
    let has_selection = !matches!(app.session.selection, Selection::None);
    let has_clip = app.has_clipboard();
    let is_placement = matches!(app.session.selection, Selection::Placement { .. });
    let is_object_selection = matches!(
        app.session.selection,
        Selection::Placement { .. } | Selection::Multi(_)
    );
    let can_clip = crate::selection_edit::selection_can_clip(&app.session.selection);
    let selected_q0rg_placement = match app.session.selection.clone() {
        Selection::Placement {
            q0rg_id,
            layer_id,
            placement_idx,
        } => app
            .state
            .project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == q0rg_id)
            .and_then(|q0rg| q0rg.layers.iter().find(|layer| layer.layer_id == layer_id))
            .and_then(|layer| layer.placements.get(placement_idx))
            .and_then(|placement| {
                matches!(placement.target, q0s_format::v2::Target::Q0rg(_)).then_some((
                    q0rg_id,
                    layer_id,
                    placement_idx,
                ))
            }),
        _ => None,
    };

    if can_clip {
        if ui
            .add(crate::ui::shortcut_button(
                &app.settings.hotkeys,
                crate::hotkeys::ShortcutCommand::Cut,
                "Cut",
            ))
            .clicked()
        {
            app.queue(Action::CutSelection);
            ui.close_menu();
        }
        if ui
            .add(crate::ui::shortcut_button(
                &app.settings.hotkeys,
                crate::hotkeys::ShortcutCommand::Copy,
                "Copy",
            ))
            .clicked()
        {
            app.queue(Action::CopySelection);
            ui.close_menu();
        }
    }
    if ui
        .add_enabled(
            has_clip,
            crate::ui::shortcut_button(
                &app.settings.hotkeys,
                crate::hotkeys::ShortcutCommand::Paste,
                "Paste",
            ),
        )
        .clicked()
    {
        app.queue(Action::Paste);
        ui.close_menu();
    }
    if has_selection {
        if can_clip
            && ui
                .add(crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::Duplicate,
                    "Duplicate",
                ))
                .clicked()
        {
            app.queue(Action::DuplicateSelection);
            ui.close_menu();
        }
        if ui
            .add(crate::ui::shortcut_button(
                &app.settings.hotkeys,
                crate::hotkeys::ShortcutCommand::Delete,
                "Delete",
            ))
            .clicked()
        {
            app.queue(Action::DeleteSelection);
            ui.close_menu();
        }
        ui.separator();
        let can_convert_to_symbol =
            crate::selection_edit::selection_can_clip(&app.session.selection);
        if can_convert_to_symbol
            && ui
                .add(crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::ConvertToSymbol,
                    "Convert to Symbol",
                ))
                .clicked()
        {
            app.queue(Action::PromptSymbol(
                crate::symbol_prompt::SymbolRequest::Convert,
            ));
            ui.close_menu();
        }
        if can_convert_to_symbol
            && ui
                .add(crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::GroupSelection,
                    "Group",
                ))
                .clicked()
        {
            app.queue(Action::GroupSelection);
            ui.close_menu();
        }
        if ui
            .add_enabled(
                app.can_break_apart_selection(),
                crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::BreakApart,
                    "Break Apart",
                ),
            )
            .clicked()
        {
            app.queue(Action::BreakApartSelection);
            ui.close_menu();
        }
        if app.can_trace_bitmap_selection() && ui.button("Trace Bitmap…").clicked() {
            app.queue(Action::PromptTraceBitmap);
            ui.close_menu();
        }
        let spread_objects =
            crate::selection_edit::selected_object_refs(&app.state.project, &app.session.selection);
        let spread_between_keyframes_enabled = spread_objects.first().is_some_and(|first| {
            spread_objects.iter().all(|reference| {
                reference.q0rg_id == first.q0rg_id && reference.layer_id == first.layer_id
            }) && !app
                .state
                .project
                .layer_is_locked(first.q0rg_id, first.layer_id)
                && !app
                    .state
                    .project
                    .layer_is_folder(first.q0rg_id, first.layer_id)
        });
        let spread_between_layers_enabled = spread_between_keyframes_enabled
            && spread_objects.first().is_some_and(|first| {
                app.state
                    .project
                    .layer_metadata(first.q0rg_id, first.layer_id)
                    .kind
                    == q0s_format::v2::LayerKind::Normal
            });
        if ui
            .add_enabled(
                spread_between_layers_enabled,
                egui::Button::new("Spread between layers"),
            )
            .on_hover_text(
                "Move selected depth tracks onto named layers; a lone object names its existing layer",
            )
            .clicked()
        {
            app.queue(Action::SpreadBetweenLayers);
            ui.close_menu();
        }
        if ui
            .add_enabled(
                spread_between_keyframes_enabled,
                egui::Button::new("Spread between keyframes"),
            )
            .on_hover_text(
                "Create consecutive keyframes in depth order; unselected objects stay present and later keys on this layer shift right",
            )
            .clicked()
        {
            app.queue(Action::SpreadBetweenKeyframes);
            ui.close_menu();
        }
        let can_flip = crate::selection_edit::selection_can_clip(&app.session.selection);
        if can_flip {
            let flip_horizontal = app
                .settings
                .hotkeys
                .display(crate::hotkeys::ShortcutCommand::FlipHorizontal)
                .to_lowercase();
            if ui
                .button(format!("flip horizontally ({flip_horizontal})"))
                .clicked()
            {
                app.queue(Action::FlipHorizontal);
                ui.close_menu();
            }
            let flip_vertical = app
                .settings
                .hotkeys
                .display(crate::hotkeys::ShortcutCommand::FlipVertical)
                .to_lowercase();
            if ui
                .button(format!("flip vertically ({flip_vertical})"))
                .clicked()
            {
                app.queue(Action::FlipVertical);
                ui.close_menu();
            }
            ui.separator();
        }
        if is_object_selection {
            if is_placement {
                if let Some((q0rg_id, layer_id, placement_idx)) = selected_q0rg_placement {
                    if ui.button("Edit In Place").clicked() {
                        if let Some(q0s_format::v2::Target::Q0rg(child)) = app
                            .state
                            .project
                            .q0rgs
                            .iter()
                            .find(|q| q.q0rg_id == q0rg_id)
                            .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id))
                            .and_then(|l| l.placements.get(placement_idx))
                            .map(|p| p.target)
                        {
                            app.queue(Action::EnterQ0rgInPlace {
                                q0rg_id: child,
                                layer_id,
                                placement_idx,
                            });
                        }
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(
                            !app.state.project.layer_is_locked(q0rg_id, layer_id),
                            egui::Button::new("Duplicate Symbol"),
                        )
                        .on_hover_text(
                            "Create an independent library symbol and use it on this keyframe",
                        )
                        .clicked()
                    {
                        app.queue(Action::PromptSymbol(
                            crate::symbol_prompt::SymbolRequest::Duplicate(
                                q0rg_id,
                                layer_id,
                                placement_idx,
                            ),
                        ));
                        ui.close_menu();
                    }
                    if ui.button("Replace q0rg").clicked() {
                        app.open_replace_q0rg_dialog(q0rg_id, layer_id, placement_idx);
                        ui.close_menu();
                    }
                }
            } else {
                let replaceable = app.replaceable_symbol_count_in_selection();
                if replaceable > 0 {
                    let label = if replaceable == 1 {
                        "Replace q0rg".to_string()
                    } else {
                        format!("Replace {replaceable} q0rgs")
                    };
                    if ui.button(label).clicked() {
                        app.open_replace_q0rg_dialog_for_selection();
                        ui.close_menu();
                    }
                }
            }
            // Lines → fills: enabled when lines are selected, or an object
            // that has lines.
            let can_convert = selected_has_stroke(app);
            if ui
                .add_enabled(can_convert, egui::Button::new("Convert Lines to Fills"))
                .on_hover_text(
                    "The selected lines become fills of their colour, so a gradient can paint them",
                )
                .clicked()
            {
                app.queue(Action::ConvertStrokeToFill);
                ui.close_menu();
            }
            ui.separator();
            if ui.button("Bring to Front").clicked() {
                app.queue(Action::BringToFront);
                ui.close_menu();
            }
            if ui.button("Send to Back").clicked() {
                app.queue(Action::SendToBack);
                ui.close_menu();
            }
            if ui
                .add(crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::BringForward,
                    "Bring Forward",
                ))
                .on_hover_text("Move one step forward in the layer's drawing order")
                .clicked()
            {
                app.queue(Action::BringForward);
                ui.close_menu();
            }
            if ui
                .add(crate::ui::shortcut_button(
                    &app.settings.hotkeys,
                    crate::hotkeys::ShortcutCommand::SendBackward,
                    "Send Backward",
                ))
                .on_hover_text("Move one step backward in the layer's drawing order")
                .clicked()
            {
                app.queue(Action::SendBackward);
                ui.close_menu();
            }
        }
    } else {
        ui.label(
            egui::RichText::new("(empty scene)")
                .color(app.settings.theme.text_dim.to_color32())
                .small(),
        );
    }
    if app.session.onion.edit_frames {
        ui.separator();
        if ui.button("Select all objects in range").clicked() {
            crate::frame_edit::select_all(app);
            ui.close_menu();
        }
        if ui.button("Exit Edit frames").clicked() {
            crate::frame_edit::disable(app);
            ui.close_menu();
        }
    }
    let at = ui
        .ctx()
        .data(|data| data.get_temp::<Option<q0s_format::v2::Vec2>>(egui::Id::new("stage_menu_at")))
        .flatten()
        .or(app.session.stage_cursor);
    let args = at.map_or_else(Vec::new, |at| {
        vec![
            q0ex::Value::Num(f64::from(at.x)),
            q0ex::Value::Num(f64::from(at.y)),
        ]
    });
    crate::plugins::menu_items(app, ui, "stage_menu", args);
}

fn selected_has_stroke(app: &EditorApp) -> bool {
    if crate::tools::selected_paint(&app.state.project, &app.session.selection)
        .stroke
        .is_some()
    {
        return true;
    }
    let crate::state::Selection::Placement {
        q0rg_id,
        layer_id,
        placement_idx,
    } = app.session.selection.clone()
    else {
        return false;
    };
    let target = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id)
        .and_then(|q| q.layers.iter().find(|l| l.layer_id == layer_id))
        .and_then(|l| l.placements.get(placement_idx))
        .map(|p| p.target);
    match target {
        Some(q0s_format::v2::Target::Asset(id)) => app
            .state
            .project
            .assets
            .iter()
            .find(|a| a.id() == id)
            .map(|a| matches!(a, q0s_format::v2::Asset::Vector(v) if v.stroke.is_some()))
            .unwrap_or(false),
        _ => false,
    }
}

/// The root layers onion skin ghosts: every unlocked layer with "all
/// unlocked", else the active layer, or the unlocked layers inside it when it
/// is a folder. Folders draw nothing themselves; hidden layers are skipped
/// when drawn.
fn onion_layers(app: &EditorApp, q0rg_id: u16) -> std::collections::HashSet<u16> {
    let project = &app.state.project;
    let Some(timeline) = project.q0rgs.iter().find(|q| q.q0rg_id == q0rg_id) else {
        return Default::default();
    };
    let active = app.session.current_layer_id;
    let inside_active = |layer_id: u16| {
        let mut folder = project.layer_parent_folder(q0rg_id, layer_id);
        for _ in 0..timeline.layers.len() {
            match folder {
                Some(id) if id == active => return true,
                Some(id) => folder = project.layer_parent_folder(q0rg_id, id),
                None => return false,
            }
        }
        false
    };
    timeline
        .layers
        .iter()
        .map(|layer| layer.layer_id)
        .filter(|&layer_id| {
            !project.layer_is_locked(q0rg_id, layer_id)
                && !project.layer_is_folder(q0rg_id, layer_id)
                && (app.session.onion.all_unlocked_layers
                    || layer_id == active
                    || inside_active(layer_id))
        })
        .collect()
}

/// Pick the onion-skin tint for a frame `offset` away from the current
/// frame. Past frames (offset < 0) get a cool blue, future ones a warm
/// orange. Alpha falls off with distance so the closest neighbour reads
/// strongest, the furthest barely a ghost.
fn onion_tint_for(
    offset: i32,
    before: u16,
    after: u16,
    past: egui::Color32,
    future: egui::Color32,
) -> egui::Color32 {
    let distance = offset.unsigned_abs() as f32;
    let span = if offset < 0 {
        before.max(1) as f32
    } else {
        after.max(1) as f32
    };
    let t = (distance / span).clamp(0.0, 1.0);
    // Closer (t→0) = stronger; farther (t→1) = ghostly. Range 180→60.
    let alpha = (180.0 - t * 120.0).round() as u8;
    let color = if offset < 0 { past } else { future };
    egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

#[cfg(test)]
mod tests {
    use super::{hand_mode_requested, release_canvas_keyboard_focus, symbol_edit_backdrop_spec};
    use crate::state::Tool;

    #[test]
    fn stage_readouts_follow_the_playhead_and_yield_to_navigation() {
        use crate::settings::StageStyle;
        let ctx = egui::Context::default();
        let mut app = crate::app::EditorApp::default();
        app.state.project.meta.fps = 24;
        app.session.current_frame = 24 * 61 + 7;
        crate::theme::install(&ctx);
        for (style, expected) in [
            (StageStyle::Rulers, "X -4   Y 25"),
            (StageStyle::PixelGrid, "X -4   Y 25"),
            (StageStyle::Lightbox, "1472"),
            (StageStyle::CinemaFrame, "00:01:01:07"),
            (StageStyle::BroadcastSafe, "00:01:01:07"),
        ] {
            app.settings.theme.stage_style = style;
            app.settings.theme.apply(&ctx);
            for width in [80.0, 320.0] {
                let out = ctx.run(Default::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let r =
                            egui::Rect::from_min_size(ui.min_rect().min, egui::vec2(width, 28.0));
                        super::paint_stage_readout(ui, r, &app, Some(egui::vec2(-3.2, 25.9)));
                    });
                });
                let label = out.shapes.iter().any(|item| {
                    matches!(&item.shape, egui::Shape::Text(t) if t.galley.job.text == expected)
                });
                assert_eq!(label, width > 80.0, "{style:?} at {width}");
            }
        }
    }

    #[test]
    fn symbol_edit_backdrop_covers_the_whole_stage_and_stays_subtle() {
        let stage = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 100.0));
        let (rect, color) =
            symbol_edit_backdrop_spec(stage, crate::settings::ColorRgb::new(20, 30, 40));
        assert_eq!(rect, stage);
        let rgba = color.to_srgba_unmultiplied();
        assert!(rgba[0].abs_diff(20) <= 1);
        assert!(rgba[1].abs_diff(30) <= 1);
        assert!(rgba[2].abs_diff(40) <= 1);
        assert_eq!(rgba[3], 48);
    }

    #[test]
    fn h_selects_a_persistent_hand_tool() {
        assert!(hand_mode_requested(Tool::Hand, false, false, false));
        assert!(hand_mode_requested(Tool::Hand, false, false, true));
    }

    #[test]
    fn space_is_only_a_temporary_hand_override() {
        assert!(hand_mode_requested(Tool::Brush, false, false, true));
        assert!(!hand_mode_requested(Tool::Brush, false, false, false));
        assert!(!hand_mode_requested(Tool::Brush, true, false, true));
        assert!(!hand_mode_requested(Tool::Brush, false, true, true));
    }

    #[test]
    fn clicking_canvas_releases_properties_keyboard_focus() {
        let ctx = egui::Context::default();
        let field = egui::Id::new("properties-field");
        ctx.memory_mut(|memory| memory.request_focus(field));
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(field));

        release_canvas_keyboard_focus(&ctx, true);
        assert_eq!(ctx.memory(|memory| memory.focused()), None);
    }

    #[test]
    fn onion_skin_paints_3d_ghosts_through_both_stage_cameras() {
        use crate::app::{Action, EditorApp};
        use crate::tools3d::{Orbit, Tool3d};
        use q0s_format::three::{Space3d, V3};
        use q0s_format::v2::{Asset, BitmapAsset, Placement, PlacementFx, Target};

        let ctx = egui::Context::default();
        let mut app = crate::app::EditorApp::default();
        app.handle(&ctx, Action::CreateProject(Default::default()));
        app.handle(&ctx, Action::NewModel);
        let project = &mut app.state.project;
        project.assets.push(Asset::Bitmap(BitmapAsset {
            asset_id: 1234,
            width: 16,
            height: 16,
            rgba: std::sync::Arc::new(vec![255; 16 * 16 * 4]),
        }));
        let q0rg = &mut project.q0rgs[0];
        q0rg.frame_count = 3;
        let layer = &mut q0rg.layers[0];
        let model = layer.placements.pop().unwrap();
        layer.placements = vec![
            Placement {
                target: Target::Asset(1234),
                fx: PlacementFx {
                    three: Some(Space3d {
                        tilt_y: 45.0,
                        z: 60.0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..model.clone()
            },
            Placement {
                frame: 1,
                ..model.clone()
            },
            Placement { frame: 2, ..model },
        ];
        let mut blank = layer.clone();
        blank.layer_id += 1;
        blank.placements.clear();
        let (art_layer, blank_layer) = (layer.layer_id, blank.layer_id);
        q0rg.layers.push(blank);
        let (w, h) = (
            f32::from(project.meta.stage_width),
            f32::from(project.meta.stage_height),
        );
        let orbit = Orbit {
            target: V3::new(w * 0.5, h * 0.5, 0.0),
            yaw: 0.6,
            pitch: 0.3,
            distance: w,
        };
        app.state.mark_render_dirty();
        app.session.current_frame = 1;
        app.session.selection = crate::state::Selection::None;
        app.session.onion.before = 1;
        app.session.onion.after = 1;
        app.session.tools3d.tool = Some(Tool3d::View);
        crate::theme::install(&ctx);
        app.settings.theme.apply(&ctx);

        let passes = |app: &mut EditorApp| {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .show(ctx, |ui| super::render_view(app, ui, false));
                },
            );
            output
                .shapes
                .iter()
                .filter(|shape| matches!(shape.shape, egui::Shape::Callback(_)))
                .count()
        };

        for camera in [None, Some(orbit)] {
            app.session.tools3d.orbit = camera;
            app.session.current_layer_id = art_layer;
            app.session.playing = false;
            app.settings.onion_skin_during_playback = false;
            app.session.onion.enabled = false;
            assert_eq!(passes(&mut app), 1, "live 3D pass");

            app.session.onion.enabled = true;
            let paper = usize::from(camera.is_some());
            for all_unlocked in [false, true] {
                app.session.onion.all_unlocked_layers = all_unlocked;
                assert_eq!(
                    passes(&mut app),
                    paper + 3,
                    "past card, future model and live model"
                );
            }

            app.session.playing = true;
            assert_eq!(passes(&mut app), 1, "playing hides ghosts by default");
            assert!(
                app.session.onion.enabled,
                "playback keeps the editing preference"
            );
            app.settings.onion_skin_during_playback = true;
            assert_eq!(
                passes(&mut app),
                paper + 3,
                "the playback switch keeps ghosts visible"
            );
            app.session.playing = false;

            app.session.current_layer_id = blank_layer;
            app.session.onion.all_unlocked_layers = false;
            assert_eq!(
                passes(&mut app),
                paper + 1,
                "active layer filters the ghost passes"
            );
        }
    }

    #[test]
    fn right_click_preserves_raw_graphics_multi_selection() {
        use crate::state::{PathRef, PlacementRef, Selection};
        use q0s_format::v2::{
            Anchor, Asset, Path as VPath, Placement, PlacementFx, Rgba, Target, Transform2D, Tween,
            Vec2, VectorAsset,
        };

        let mut app = crate::app::EditorApp::default();
        let make_rect = |asset_id, x: f32, y: f32| {
            Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![VPath {
                    anchors: vec![
                        Anchor {
                            point: Vec2::new(x, y),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(x + 40.0, y),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(x + 40.0, y + 40.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(x, y + 40.0),
                            in_handle: None,
                            out_handle: None,
                        },
                    ],
                    closed: true,
                }],
                fill: Some(Rgba {
                    r: 220,
                    g: 50,
                    b: 50,
                    a: 255,
                }),
                stroke: None,
            })
        };
        app.state.project.assets.push(make_rect(10, 10.0, 10.0));
        app.state.project.assets.push(make_rect(11, 100.0, 10.0));
        let q0rg = app.state.project.q0rgs.first_mut().unwrap();
        let q0rg_id = q0rg.q0rg_id;
        let layer = q0rg.layers.first_mut().unwrap();
        let layer_id = layer.layer_id;
        layer.placements = vec![
            Placement {
                frame: 0,
                target: Target::Asset(10),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
            Placement {
                frame: 0,
                target: Target::Asset(11),
                transform: Transform2D::IDENTITY,
                fx: PlacementFx::default(),
                tween: Tween::None,
                pivot: None,
                instance_id: 0,
            },
        ];
        app.session.current_q0rg_id = q0rg_id;
        app.session.current_layer_id = layer_id;
        app.session.current_frame = 0;

        let p0 = PathRef {
            q0rg_id,
            layer_id,
            placement_idx: 0,
            path_idx: 0,
        };
        let p1 = PathRef {
            q0rg_id,
            layer_id,
            placement_idx: 1,
            path_idx: 0,
        };
        app.session.selection = Selection::Paths(vec![p0, p1]);

        let clicked_p0 = Selection::Path {
            q0rg_id,
            layer_id,
            placement_idx: 0,
            path_idx: 0,
        };
        assert!(
            super::right_click_inside_selection(&mut app, Vec2::new(25.0, 25.0), &clicked_p0),
            "right-clicking a selected raw shape must keep multi-selection"
        );
        assert!(
            super::right_click_inside_selection(&mut app, Vec2::new(75.0, 25.0), &Selection::None),
            "right-clicking empty gap inside multi-selection bounds must keep multi-selection"
        );
        assert!(
            !super::right_click_inside_selection(
                &mut app,
                Vec2::new(300.0, 300.0),
                &Selection::None
            ),
            "right-clicking far outside bounds should clear selection"
        );

        app.session.selection = Selection::RawArea {
            placements: vec![PlacementRef {
                q0rg_id,
                layer_id,
                placement_idx: 0,
            }],
            objects: Vec::new(),
            bounds_min: Vec2::new(30.0, 10.0),
            bounds_max: Vec2::new(50.0, 50.0),
            clip_region: None,
        };
        assert!(
            super::right_click_inside_selection(&mut app, Vec2::new(40.0, 30.0), &clicked_p0),
            "right-clicking inside RawArea clip must keep it"
        );
        assert!(
            !super::right_click_inside_selection(&mut app, Vec2::new(15.0, 30.0), &clicked_p0),
            "right-clicking outside RawArea clip on unselected half should not count as inside"
        );
    }
}
