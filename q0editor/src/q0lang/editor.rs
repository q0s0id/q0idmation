//! q0lang script editor window.
//!
//! Replaces the 4-row TextEdit that used to live in the Properties panel.
//! Three jobs:
//!   * a real text-editing surface (line numbers, current-line highlight,
//!     auto-indent, tab-as-spaces),
//!   * syntax highlighting via `super::syntax::layout_line`,
//!   * a font picker (default `Consolas`, anything from
//!     `super::fonts::available_fonts()`),
//!   * everything reads colours from `Settings::theme` so swapping presets
//!     in the Settings dialog instantly recolours the script editor too.
//!
//! Auto-indent is implemented as a pre-pass: we sniff `Enter` *before* the
//! TextEdit sees it, compute the new line's indent (matching the current
//! line, plus tab_width if the line ends in `{`), and rewrite the buffer
//! + cursor ourselves. This keeps the editor layout stable in egui 0.27; the
//!   widget doesn't expose an `on_enter` hook.

use egui::text::{CCursor, CCursorRange};
use egui::widgets::text_edit::TextEditState;
use egui::{Context, FontFamily, FontId, Key, Modifiers, Sense, Stroke, TextEdit, Vec2};

use crate::app::EditorApp;
use crate::settings::PersistFontSize;
use crate::ui::FitToScreen;

const EDITOR_ANALYSIS_INSTRUCTION_BUDGET: usize = 4_096;

#[derive(Clone)]
struct ExecutionSummary {
    source: String,
    report: super::runtime::ExecutionReport,
    variables: usize,
    listeners: usize,
}

fn execution_summary(
    ctx: &Context,
    id: egui::Id,
    source: &str,
) -> std::sync::Arc<ExecutionSummary> {
    let cache_id = id.with("execution_summary");
    if let Some(summary) =
        ctx.data(|data| data.get_temp::<std::sync::Arc<ExecutionSummary>>(cache_id))
    {
        if summary.source == source {
            return summary;
        }
    }
    let analysis = super::authoring::analyze(ctx, source);
    let mut runtime = super::runtime::Runtime::new();
    let report =
        runtime.execute_program_with_budget(&analysis.program, EDITOR_ANALYSIS_INSTRUCTION_BUDGET);
    let summary = std::sync::Arc::new(ExecutionSummary {
        source: source.to_owned(),
        report,
        variables: runtime.vars.len(),
        listeners: runtime.listeners.len(),
    });
    ctx.data_mut(|data| data.insert_temp(cache_id, summary.clone()));
    summary
}

/// Render the script editor window.  No-op when `session.show_q0lang_editor`
/// is false, so the caller can unconditionally invoke it from `App::update`.
pub fn render(app: &mut EditorApp, ctx: &Context) {
    if !app.session.show_q0lang_editor {
        return;
    }
    let q0rg_id = match app.session.q0lang_target {
        Some(id) => id,
        None => app.session.current_q0rg_id,
    };
    // Pull the q0rg name + script text out so we can build the title and
    // pass `&mut script` to the TextEdit. Bail with a small "missing"
    // window if the target was deleted while open.
    let (q0rg_name, mut owned_script) = match app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id)
    {
        Some(q) => (q.name.clone(), q.script.clone()),
        None => {
            // Target gone — close ourselves and bail.
            app.session.show_q0lang_editor = false;
            return;
        }
    };

    let mut close_requested = false;
    let mut open = true;
    let display_q0rg_name = truncate_label(&q0rg_name, 40);
    let title = format!("q0lang - {display_q0rg_name}");
    let theme = app.settings.theme.clone();
    let font_id = FontId::new(
        app.settings.q0lang_font_size.0.clamp(8.0, 72.0),
        FontFamily::Name(super::fonts::Q0LANG_FAMILY.into()),
    );
    let tab_width = app.settings.q0lang_tab_width.max(1) as usize;
    let show_lines = app.settings.q0lang_show_line_numbers;
    let mut new_font_name: Option<String> = None;
    let mut new_font_size: Option<f32> = None;
    let mut new_tab_width: Option<u8> = None;
    let mut new_show_lines: Option<bool> = None;
    let mut simple = app.settings.q0lang_simple;
    let names = super::blocks::Names::of_project(&app.state.project, q0rg_id);
    let mut blocks_changed = false;

    // The TextEdit gets a stable id so we can reach into its state from
    // the auto-indent / smart-tab pre-passes below.
    let text_edit_id = egui::Id::new(("q0lang_text_edit", q0rg_id));

    // -----------------------------------------------------------------
    // Auto-indent + smart-tab pre-pass.  Only run when the editor is
    // focused; otherwise the user might be typing in a regular text
    // box (the font picker, etc.) and we'd hijack their keys.
    // -----------------------------------------------------------------
    edit_shortcuts(ctx, text_edit_id, &mut owned_script, tab_width);

    // Captured from the TextEdit's Response inside the Window closure so
    // we can decide outside whether to (a) snapshot history (only on
    // `gained_focus`, not on every keystroke — that would explode the
    // undo stack) and (b) request a repaint after the buffer changes.
    let mut text_gained_focus = false;

    crate::dialog::Dialog::new(title)
        .id(egui::Id::new("q0lang_editor_window"))
        .open(&mut open)
        .default_size([920.0, 620.0])
        .min_width(560.0)
        .min_height(360.0)
        .resizable(true)
        .collapsible(true)
        .fit_to_screen(ctx)
        .show(ctx, |ui| {
            // ------ top toolbar: font picker, size, tab width, gutter toggle ------
            ui.horizontal(|ui| {
                super::blocks::mode_switch(ui, &mut simple);
                ui.separator();
                ui.label(
                    egui::RichText::new("font")
                        .color(theme.text_dim.to_color32())
                        .small(),
                );
                let current_font = app.settings.q0lang_font_name.clone();
                egui::ComboBox::from_id_source("q0lang_font_picker")
                    .width(160.0)
                    .selected_text(&current_font)
                    .show_ui(ui, |ui| {
                        for name in super::fonts::available_fonts(&current_font) {
                            if ui
                                .selectable_label(name.eq_ignore_ascii_case(&current_font), &name)
                                .clicked()
                                && !name.eq_ignore_ascii_case(&current_font)
                            {
                                new_font_name = Some(name);
                            }
                        }
                    });

                ui.separator();
                ui.label(
                    egui::RichText::new("size")
                        .color(theme.text_dim.to_color32())
                        .small(),
                );
                let mut size = app.settings.q0lang_font_size.0;
                if ui
                    .add(
                        egui::DragValue::new(&mut size)
                            .speed(0.5)
                            .clamp_range(8.0..=72.0),
                    )
                    .changed()
                {
                    new_font_size = Some(size);
                }

                ui.separator();
                ui.label(
                    egui::RichText::new("tab")
                        .color(theme.text_dim.to_color32())
                        .small(),
                );
                let mut tw = app.settings.q0lang_tab_width as i32;
                if ui
                    .add(egui::DragValue::new(&mut tw).clamp_range(1..=12))
                    .changed()
                {
                    new_tab_width = Some(tw.clamp(1, 12) as u8);
                }

                ui.separator();
                let mut sl = show_lines;
                if crate::ui::switch(ui, &mut sl, "line numbers").changed() {
                    new_show_lines = Some(sl);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("close")
                        .on_hover_text("hide the editor (the script stays in the project)")
                        .clicked()
                    {
                        close_requested = true;
                    }
                });
            });
            ui.separator();

            if simple {
                let issues = super::authoring::analyze(ctx, &owned_script)
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.line)
                    .collect::<Vec<_>>();
                let height = (ui.available_height() - 170.0).max(220.0);
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    ui.set_min_height(height);
                    blocks_changed = super::blocks::show(
                        ui,
                        text_edit_id.with("blocks"),
                        &mut owned_script,
                        &names,
                        &issues,
                    );
                });
            } else {
                super::authoring::tools_ui(ui, text_edit_id, &mut owned_script);
                ui.separator();

                // ------ main body: gutter + text edit, both inside one ScrollArea
                // so vertical / horizontal scroll stays in lockstep.
                let line_count = owned_script.lines().count().max(1)
                    + if owned_script.ends_with('\n') { 1 } else { 0 };
                // Layouter for the TextEdit — closure borrows `theme` and `font_id`.
                let theme_for_layouter = theme.clone();
                let font_for_layouter = font_id.clone();
                let mut layouter = move |ui: &egui::Ui, text: &str, _wrap_width: f32| {
                    let job = super::syntax::layout_line(
                        text,
                        &theme_for_layouter,
                        font_for_layouter.clone(),
                        f32::INFINITY,
                    );
                    ui.fonts(|f| f.layout_job(job))
                };

                // Approximate row height — used to draw the line-number column
                // so each number sits next to its row.  We pull it from the
                // font metrics on the current ctx.
                let row_height = ctx.fonts(|f| f.row_height(&font_id));

                egui::ScrollArea::both()
                    .id_source(text_edit_id.with("scroll"))
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - 170.0).max(140.0))
                    .show(ui, |ui| {
                        ui.horizontal_top(|ui| {
                            if show_lines {
                                // ----- Gutter: per-row line numbers, right-aligned.
                                let max_label = line_count.to_string().len().max(2);
                                let gutter_char_w = ctx.fonts(|f| f.glyph_width(&font_id, '0'));
                                let gutter_width = gutter_char_w * (max_label as f32) + 14.0;
                                let total_height = row_height * line_count as f32 + 4.0;
                                let (rect, _resp) = ui.allocate_exact_size(
                                    Vec2::new(gutter_width, total_height),
                                    Sense::hover(),
                                );
                                let painter = ui.painter_at(rect);
                                painter.rect_filled(rect, 0.0, theme.syntax_gutter_bg.to_color32());
                                let right_pad = 6.0;
                                for n in visible_lines(
                                    rect.top() + 2.0,
                                    row_height,
                                    line_count,
                                    ui.clip_rect(),
                                ) {
                                    let y = rect.top() + 2.0 + (n - 1) as f32 * row_height;
                                    let pos = egui::pos2(rect.right() - right_pad, y);
                                    painter.text(
                                        pos,
                                        egui::Align2::RIGHT_TOP,
                                        n.to_string(),
                                        font_id.clone(),
                                        theme.syntax_gutter_fg.to_color32(),
                                    );
                                }
                                // Faint vertical separator between gutter and text.
                                painter.line_segment(
                                    [
                                        egui::pos2(rect.right() - 0.5, rect.top()),
                                        egui::pos2(rect.right() - 0.5, rect.bottom()),
                                    ],
                                    Stroke::new(1.0_f32, theme.stroke_dark.to_color32()),
                                );
                                ui.add_space(4.0);
                            }

                            // ----- The actual TextEdit (custom layouter).
                            let avail = ui.available_width().max(200.0);
                            let edit = TextEdit::multiline(&mut owned_script)
                                .id(text_edit_id)
                                .desired_rows(line_count.max(20))
                                .desired_width(avail)
                                .frame(false)
                                .layouter(&mut layouter);
                            let output = edit.font(font_id.clone()).show(ui);
                            super::authoring::scroll_to_selection(ui, &output);
                            let resp = output.response;
                            if resp.gained_focus() {
                                text_gained_focus = true;
                            }
                            if resp.changed() {
                                // Force a repaint so the gutter line count tracks
                                // the buffer immediately after typing.
                                ctx.request_repaint();
                            }
                        });
                    });
            }

            let analysis = super::authoring::analyze(ctx, &owned_script);
            let diagnostics = &analysis.diagnostics;
            let statement_count = analysis.program.statements.len();
            ui.separator();
            if !diagnostics.is_empty() {
                egui::CollapsingHeader::new(format!("issues ({})", diagnostics.len()))
                    .default_open(true)
                    .show(ui, |ui| {
                        for d in diagnostics {
                            if ui
                                .selectable_label(
                                    false,
                                    egui::RichText::new(format!("line {}: {}", d.line, d.message))
                                        .color(theme.syntax_signal.to_color32())
                                        .small(),
                                )
                                .clicked()
                            {
                                super::authoring::select_line(
                                    ctx,
                                    text_edit_id,
                                    &owned_script,
                                    d.line,
                                );
                            }
                        }
                    });
                ui.separator();
            }
            egui::CollapsingHeader::new("execution preview")
                .default_open(false)
                .show(ui, |ui| {
                    let summary = execution_summary(ctx, text_edit_id, &owned_script);
                    let runtime_report = &summary.report;
                    ui.label(
                        egui::RichText::new(format!(
                            "{} action{}, {} variable{}, {} event listener{}",
                            runtime_report.actions.len(),
                            if runtime_report.actions.len() == 1 {
                                ""
                            } else {
                                "s"
                            },
                            summary.variables,
                            if summary.variables == 1 { "" } else { "s" },
                            summary.listeners,
                            if summary.listeners == 1 { "" } else { "s" },
                        ))
                        .color(theme.text_dim.to_color32())
                        .small(),
                    );
                    for diagnostic in &runtime_report.diagnostics {
                        if ui
                            .selectable_label(
                                false,
                                format!("line {}: {}", diagnostic.line, diagnostic.message),
                            )
                            .clicked()
                        {
                            super::authoring::select_line(
                                ctx,
                                text_edit_id,
                                &owned_script,
                                diagnostic.line,
                            );
                        }
                    }
                    for action in &runtime_report.actions {
                        ui.label(
                            egui::RichText::new(runtime_action_label(action))
                                .color(theme.syntax_signal.to_color32())
                                .small(),
                        );
                    }
                });
            ui.separator();
            egui::CollapsingHeader::new("built-in libraries")
                .default_open(false)
                .show(ui, |ui| {
                    for lib in super::parser::BUILTIN_LIBRARIES {
                        ui.label(egui::RichText::new(lib.name).strong());
                        ui.label(
                            egui::RichText::new(lib.symbols.join("  "))
                                .color(theme.text_dim.to_color32())
                                .small(),
                        );
                        ui.add_space(4.0);
                    }
                });
            ui.separator();
            // ------ status bar: line / col / file stats + auto-indent hint.
            ui.horizontal(|ui| {
                let cursor_range =
                    TextEditState::load(ctx, text_edit_id).and_then(|s| s.cursor.char_range());
                let (ln, col) = match cursor_range {
                    Some(r) => char_to_line_col(&owned_script, r.primary.index),
                    None => (1, 1),
                };
                let chars = owned_script.chars().count();
                let lines = owned_script.split('\n').count();
                ui.label(
                    egui::RichText::new(format!(
                        "ln {ln}, col {col} | {lines} line{}, {chars} char{} | q0lang: {}",
                        if lines == 1 { "" } else { "s" },
                        if chars == 1 { "" } else { "s" },
                        if diagnostics.is_empty() {
                            format!(
                                "ok ({statement_count} statement{})",
                                if statement_count == 1 { "" } else { "s" }
                            )
                        } else {
                            format!(
                                "{} issue{}",
                                diagnostics.len(),
                                if diagnostics.len() == 1 { "" } else { "s" }
                            )
                        },
                    ))
                    .color(theme.text_dim.to_color32())
                    .small(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(
                            "enter: auto-indent | shift+enter: plain newline | tab: spaces",
                        )
                        .color(theme.text_dim.to_color32())
                        .small(),
                    );
                });
            });
        });

    // ------------------------------------------------------------
    // Apply edits back into the project & settings, *outside* the
    // window closure so we're not holding any borrows on `app`.
    // ------------------------------------------------------------
    // History rule: snapshot ONCE per editing session, on the first
    // keystroke after the TextEdit gains focus. Subsequent keystrokes
    // mutate `q.script` without snapshotting — undo collapses to "the
    // text the way it was when the user clicked into the editor".
    let needs_write = app
        .state
        .project
        .q0rgs
        .iter()
        .find(|q| q.q0rg_id == q0rg_id)
        .map(|q| q.script != owned_script)
        .unwrap_or(false);
    // Re-arm the snapshot trigger whenever the editor gets focus — that
    // marks the start of a fresh edit session (user clicked back in
    // after navigating away).
    if text_gained_focus || blocks_changed {
        app.session.q0lang_edit_armed = true;
    }
    if simple != app.settings.q0lang_simple {
        app.settings.q0lang_simple = simple;
        app.settings.save();
    }
    if needs_write {
        if app.session.q0lang_edit_armed {
            let before = app.state.project.clone();
            app.history.snapshot_with_session(&before, &app.session);
            app.session.q0lang_edit_armed = false;
        }
        if let Some(q) = app
            .state
            .project
            .q0rgs
            .iter_mut()
            .find(|q| q.q0rg_id == q0rg_id)
        {
            q.script = owned_script;
            app.state.mark_dirty();
            app.session.reset_q0lang_preview();
        }
    }

    if let Some(name) = new_font_name {
        let (_, installed) =
            super::fonts::install_with_ui(ctx, app.settings.theme.ui_font.as_deref(), &name);
        app.settings.q0lang_font_name = name.clone();
        app.settings.save();
        app.session.status = if installed {
            format!("font: {name}")
        } else {
            format!("font {name} not found; using default")
        };
    }
    if let Some(size) = new_font_size {
        app.settings.q0lang_font_size = PersistFontSize(size);
        app.settings.save();
    }
    if let Some(tw) = new_tab_width {
        app.settings.q0lang_tab_width = tw;
        app.settings.save();
    }
    if let Some(sl) = new_show_lines {
        app.settings.q0lang_show_line_numbers = sl;
        app.settings.save();
    }

    if !open || close_requested {
        app.session.show_q0lang_editor = false;
    }
}

/// Full-document q0lang editor used by `.q0l` / `.q0lang` tabs.
/// It deliberately shares the same lexer/parser/theme as embedded q0rg scripts,
/// so standalone files never drift into a second dialect.
pub fn render_standalone(app: &mut EditorApp, ui: &mut egui::Ui) {
    let theme = app.settings.theme.clone();
    let font_id = FontId::new(
        app.settings.q0lang_font_size.0.clamp(8.0, 72.0),
        FontFamily::Name(super::fonts::Q0LANG_FAMILY.into()),
    );
    let tab_width = app.settings.q0lang_tab_width.max(1) as usize;
    let show_lines = app.settings.q0lang_show_line_numbers;

    // The switch lands next frame: the document borrows the app below.
    let pending_id = egui::Id::new("q0lang_simple_pending");
    if let Some(pending) = ui
        .ctx()
        .data_mut(|data| data.remove_temp::<bool>(pending_id))
    {
        if pending != app.settings.q0lang_simple {
            app.settings.q0lang_simple = pending;
            app.settings.save();
        }
    }
    let mut simple = app.settings.q0lang_simple;
    let was_simple = simple;
    let entry = app.state.project.meta.entry_q0rg_id;
    let names = super::blocks::Names::of_project(&app.state.project, entry);
    let Some(document) = app.active_q0lang_document_mut() else {
        ui.centered_and_justified(|ui| ui.label("no q0lang document"));
        return;
    };
    let text_edit_id = egui::Id::new(("q0lang_document_text", document.path.clone()));
    let focused = ui.ctx().memory(|memory| memory.has_focus(text_edit_id));

    document.dirty |= edit_shortcuts(ui.ctx(), text_edit_id, &mut document.text, tab_width);

    let analysis = super::authoring::analyze(ui.ctx(), &document.text);
    let diagnostics = &analysis.diagnostics;
    let path_text = document.path.display().to_string();

    ui.horizontal(|ui| {
        super::blocks::mode_switch(ui, &mut simple);
        crate::ui::section_header(ui, "q0lang");
        ui.separator();
        ui.label(
            egui::RichText::new(path_text)
                .color(theme.text_dim.to_color32())
                .small(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let state = if diagnostics.is_empty() {
                "no issues".to_string()
            } else {
                format!(
                    "{} issue{}",
                    diagnostics.len(),
                    if diagnostics.len() == 1 { "" } else { "s" }
                )
            };
            ui.label(
                egui::RichText::new(state)
                    .color(if diagnostics.is_empty() {
                        theme.text_dim.to_color32()
                    } else {
                        theme.syntax_signal.to_color32()
                    })
                    .small(),
            );
        });
    });

    if simple {
        let issues = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.line)
            .collect::<Vec<_>>();
        ui.separator();
        let height = (ui.available_height() - 40.0).max(220.0);
        ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
            ui.set_min_height(height);
            document.dirty |= super::blocks::show(
                ui,
                text_edit_id.with("blocks"),
                &mut document.text,
                &names,
                &issues,
            );
        });
        if simple != was_simple {
            ui.ctx()
                .data_mut(|data| data.insert_temp(pending_id, simple));
        }
        return;
    }
    if simple != was_simple {
        ui.ctx()
            .data_mut(|data| data.insert_temp(pending_id, simple));
    }

    document.dirty |= super::authoring::tools_ui(ui, text_edit_id, &mut document.text);

    ui.separator();
    let line_count =
        document.text.lines().count().max(1) + usize::from(document.text.ends_with('\n'));
    let theme_for_layouter = theme.clone();
    let font_for_layouter = font_id.clone();
    let mut layouter = move |ui: &egui::Ui, text: &str, _wrap_width: f32| {
        let job = super::syntax::layout_line(
            text,
            &theme_for_layouter,
            font_for_layouter.clone(),
            f32::INFINITY,
        );
        ui.fonts(|fonts| fonts.layout_job(job))
    };
    let row_height = ui.ctx().fonts(|fonts| fonts.row_height(&font_id));

    egui::ScrollArea::both()
        .id_source(("q0lang_document_scroll", &document.path))
        .auto_shrink([false, false])
        .max_height((ui.available_height() - 130.0).max(160.0))
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                if show_lines {
                    let max_label = line_count.to_string().len().max(2);
                    let gutter_char_w = ui.ctx().fonts(|fonts| fonts.glyph_width(&font_id, '0'));
                    let gutter_width = gutter_char_w * max_label as f32 + 14.0;
                    let total_height = row_height * line_count as f32 + 4.0;
                    let (rect, _) = ui
                        .allocate_exact_size(Vec2::new(gutter_width, total_height), Sense::hover());
                    let painter = ui.painter_at(rect);
                    painter.rect_filled(rect, 0.0, theme.syntax_gutter_bg.to_color32());
                    for n in visible_lines(rect.top() + 2.0, row_height, line_count, ui.clip_rect())
                    {
                        painter.text(
                            egui::pos2(
                                rect.right() - 6.0,
                                rect.top() + 2.0 + (n - 1) as f32 * row_height,
                            ),
                            egui::Align2::RIGHT_TOP,
                            n.to_string(),
                            font_id.clone(),
                            theme.syntax_gutter_fg.to_color32(),
                        );
                    }
                    painter.line_segment(
                        [
                            egui::pos2(rect.right() - 0.5, rect.top()),
                            egui::pos2(rect.right() - 0.5, rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, theme.stroke_dark.to_color32()),
                    );
                    ui.add_space(4.0);
                }

                let available = ui.available_width().max(300.0);
                let output = TextEdit::multiline(&mut document.text)
                    .id(text_edit_id)
                    .desired_rows(line_count.max(32))
                    .desired_width(available)
                    .frame(false)
                    .font(font_id.clone())
                    .layouter(&mut layouter)
                    .show(ui);
                super::authoring::scroll_to_selection(ui, &output);
                if output.response.changed() {
                    document.dirty = true;
                    ui.ctx().request_repaint();
                }
            });
        });

    if focused {
        if let Some(prefix) = completion_prefix(ui.ctx(), text_edit_id, &document.text) {
            if prefix.len() >= 2 {
                let suggestions = completion_candidates(&prefix);
                if !suggestions.is_empty() {
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new("complete")
                                .small()
                                .color(theme.text_dim.to_color32()),
                        );
                        for suggestion in suggestions.into_iter().take(8) {
                            if ui.small_button(&suggestion).clicked()
                                && replace_completion_prefix(
                                    ui.ctx(),
                                    text_edit_id,
                                    &mut document.text,
                                    &prefix,
                                    &suggestion,
                                )
                            {
                                document.dirty = true;
                            }
                        }
                    });
                }
            }
        }
    }

    let analysis = super::authoring::analyze(ui.ctx(), &document.text);
    let diagnostics = &analysis.diagnostics;
    if !diagnostics.is_empty() {
        ui.separator();
        egui::CollapsingHeader::new(format!("issues ({})", diagnostics.len()))
            .default_open(true)
            .show(ui, |ui| {
                for diagnostic in diagnostics {
                    let label = format!("line {}: {}", diagnostic.line, diagnostic.message);
                    if ui
                        .selectable_label(false, egui::RichText::new(label).small())
                        .clicked()
                    {
                        super::authoring::select_line(
                            ui.ctx(),
                            text_edit_id,
                            &document.text,
                            diagnostic.line,
                        );
                    }
                }
            });
    }

    ui.separator();
    let cursor =
        TextEditState::load(ui.ctx(), text_edit_id).and_then(|state| state.cursor.char_range());
    let (line, column) = cursor
        .map(|range| char_to_line_col(&document.text, range.primary.index))
        .unwrap_or((1, 1));
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "ln {line}, col {column}   utf-8   {} lines   {} chars{}",
                line_count,
                document.text.chars().count(),
                if document.dirty { "   modified" } else { "" }
            ))
            .small()
            .color(theme.text_dim.to_color32()),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(
                    "ctrl+f find  ctrl+h replace  ctrl+g line  ctrl+/ comment  ctrl+d duplicate  alt+up/down move",
                )
                .small()
                .color(theme.text_dim.to_color32()),
            );
        });
    });
}

/// Editing keys behave identically for standalone, scene and frame scripts,
/// and in the Plugin Studio:
/// Enter keeps the indent, Tab and Shift+Tab indent and outdent (every
/// selected line when the selection spans lines), Backspace in a line's
/// indent goes back a whole step, Ctrl+Shift+K deletes the line, Ctrl+D
/// copies it, Alt+Up/Down moves it and Ctrl+/ comments it.
pub(crate) fn edit_shortcuts(
    ctx: &Context,
    id: egui::Id,
    text: &mut String,
    tab_width: usize,
) -> bool {
    if !ctx.memory(|memory| memory.has_focus(id)) {
        return false;
    }
    let tab_width = tab_width.max(1);
    let (duplicate, comment, up, down, enter, tab, outdent_key, delete_line) =
        ctx.input_mut(|input| {
            // egui matches keys ignoring Shift, so the Shift ones go first:
            // a plain Tab would take Shift+Tab, and Enter Shift+Enter.
            let shift = input.modifiers.shift;
            let delete_line = input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::K);
            let outdent_key = input.consume_key(Modifiers::SHIFT, Key::Tab);
            (
                input.consume_key(Modifiers::COMMAND, Key::D),
                input.consume_key(Modifiers::COMMAND, Key::Slash),
                input.consume_key(Modifiers::ALT, Key::ArrowUp),
                input.consume_key(Modifiers::ALT, Key::ArrowDown),
                !shift && input.consume_key(Modifiers::NONE, Key::Enter),
                !shift && input.consume_key(Modifiers::NONE, Key::Tab),
                outdent_key,
                delete_line,
            )
        });
    // Backspace is only taken when it can do better than one character.
    let backspace = !(duplicate || comment || up || down || enter || tab || outdent_key)
        && ctx.input(|input| input.key_pressed(Key::Backspace) && input.modifiers.is_none())
        && indent_step_before_cursor(ctx, id, text, tab_width).is_some()
        && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Backspace));
    if !(duplicate
        || comment
        || up
        || down
        || enter
        || tab
        || outdent_key
        || delete_line
        || backspace)
    {
        return false;
    }
    let before = text.clone();
    let spans_lines = selection_spans_lines(ctx, id, text);
    if duplicate {
        duplicate_current_line(ctx, id, text);
    } else if comment {
        toggle_comment_selected_lines(ctx, id, text);
    } else if up || down {
        move_current_line(ctx, id, text, if up { -1 } else { 1 });
    } else if enter {
        apply_auto_indent(ctx, id, text, tab_width);
    } else if delete_line {
        delete_current_line(ctx, id, text);
    } else if backspace {
        if let Some((from, to)) = indent_step_before_cursor(ctx, id, text, tab_width) {
            let (start, end) = (char_to_byte(text, from), char_to_byte(text, to));
            text.replace_range(start..end, "");
            set_cursor_range(ctx, id, from, from);
        }
    } else if tab && spans_lines {
        shift_selected_lines(ctx, id, text, tab_width, false);
    } else if tab {
        insert_tab(ctx, id, text, tab_width);
    } else if spans_lines {
        shift_selected_lines(ctx, id, text, tab_width, true);
    } else {
        outdent(ctx, id, text, tab_width);
    }
    ctx.request_repaint();
    *text != before
}

/// The spaces Backspace takes when the cursor sits in a line's indent with
/// nothing selected: back to the previous indent step, as code editors do.
/// None when Backspace should just take one character.
fn indent_step_before_cursor(
    ctx: &Context,
    id: egui::Id,
    text: &str,
    tab_width: usize,
) -> Option<(usize, usize)> {
    let range = TextEditState::load(ctx, id)?.cursor.char_range()?;
    if range.primary.index != range.secondary.index {
        return None;
    }
    let cursor = range.primary.index.min(text.chars().count());
    let (line_start, _) = line_bounds_chars(text, cursor);
    let column = cursor - line_start;
    if column < 2
        || !text
            .chars()
            .skip(line_start)
            .take(column)
            .all(|ch| ch == ' ')
    {
        return None;
    }
    let step = (column - 1) % tab_width + 1;
    (step > 1).then_some((cursor - step, cursor))
}

fn selection_spans_lines(ctx: &Context, id: egui::Id, text: &str) -> bool {
    TextEditState::load(ctx, id)
        .and_then(|state| state.cursor.char_range())
        .is_some_and(|range| {
            let (a, b) = (
                range.primary.index.min(range.secondary.index),
                range.primary.index.max(range.secondary.index),
            );
            text.chars().skip(a).take(b - a).any(|ch| ch == '\n')
        })
}

/// Indents or outdents every line the selection touches, keeping them
/// selected.
fn shift_selected_lines(
    ctx: &Context,
    id: egui::Id,
    text: &mut String,
    tab_width: usize,
    outdent: bool,
) {
    let Some(range) = TextEditState::load(ctx, id).and_then(|state| state.cursor.char_range())
    else {
        return;
    };
    let min = range.primary.index.min(range.secondary.index);
    let max = range.primary.index.max(range.secondary.index);
    let (start, _) = line_bounds_chars(text, min);
    // A selection ending at the start of a line leaves that line alone.
    let last = if max > min && text.chars().nth(max - 1) == Some('\n') {
        max - 1
    } else {
        max
    };
    let (_, end) = line_bounds_chars(text, last);
    let (start_byte, end_byte) = (char_to_byte(text, start), char_to_byte(text, end));
    let pad = " ".repeat(tab_width);
    let shifted = text[start_byte..end_byte]
        .split('\n')
        .map(|line| {
            if outdent {
                let spaces = line.chars().take_while(|ch| *ch == ' ').count();
                line[spaces.min(tab_width)..].to_string()
            } else if line.trim().is_empty() {
                line.to_string()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    text.replace_range(start_byte..end_byte, &shifted);
    set_cursor_range(ctx, id, start, start + shifted.chars().count());
}

fn delete_current_line(ctx: &Context, id: egui::Id, text: &mut String) {
    let cursor = current_cursor_index(ctx, id, text.chars().count());
    let (start, end) = line_bounds_chars(text, cursor);
    let total = text.chars().count();
    // Take the line's newline too, or the one before it on the last line.
    let (from, to) = if end < total {
        (start, end + 1)
    } else {
        (start.saturating_sub(1), end)
    };
    let (from_byte, to_byte) = (char_to_byte(text, from), char_to_byte(text, to));
    text.replace_range(from_byte..to_byte, "");
    let (line_start, _) = line_bounds_chars(text, from.min(text.chars().count()));
    set_cursor_range(ctx, id, line_start, line_start);
}

fn visible_lines(
    top: f32,
    row_height: f32,
    count: usize,
    clip: egui::Rect,
) -> std::ops::RangeInclusive<usize> {
    let first = ((clip.top() - top) / row_height).floor().max(0.0) as usize + 1;
    let last = (((clip.bottom() - top) / row_height).ceil().max(0.0) as usize + 1).min(count);
    first..=last
}

fn current_cursor_index(ctx: &Context, id: egui::Id, fallback: usize) -> usize {
    TextEditState::load(ctx, id)
        .and_then(|state| state.cursor.char_range())
        .map(|range| range.primary.index)
        .unwrap_or(fallback)
}

fn set_cursor_range(ctx: &Context, id: egui::Id, start: usize, end: usize) {
    super::authoring::select_range(ctx, id, start..end);
}

fn line_bounds_chars(text: &str, cursor: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let start = chars[..cursor]
        .iter()
        .rposition(|ch| *ch == '\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let end = chars[cursor..]
        .iter()
        .position(|ch| *ch == '\n')
        .map(|offset| cursor + offset)
        .unwrap_or(chars.len());
    (start, end)
}

fn duplicate_current_line(ctx: &Context, id: egui::Id, text: &mut String) -> bool {
    let cursor = current_cursor_index(ctx, id, text.chars().count());
    let (start, end) = line_bounds_chars(text, cursor);
    let start_byte = char_to_byte(text, start);
    let end_byte = char_to_byte(text, end);
    let line = text[start_byte..end_byte].to_string();
    let insert = if end_byte < text.len() {
        format!("{line}\n")
    } else {
        format!("\n{line}")
    };
    let insert_byte = if end_byte < text.len() {
        start_byte
    } else {
        end_byte
    };
    text.insert_str(insert_byte, &insert);
    let shift = line.chars().count() + 1;
    set_cursor_range(ctx, id, cursor + shift, cursor + shift);
    true
}

fn toggle_comment_selected_lines(ctx: &Context, id: egui::Id, text: &mut String) -> bool {
    let Some(mut state) = TextEditState::load(ctx, id) else {
        return false;
    };
    let Some(range) = state.cursor.char_range() else {
        return false;
    };
    let min = range.primary.index.min(range.secondary.index);
    let max = range.primary.index.max(range.secondary.index);
    let (start, _) = line_bounds_chars(text, min);
    let last_selected = if max > min && text.chars().nth(max.saturating_sub(1)) == Some('\n') {
        max - 1
    } else {
        max
    };
    let (_, end) = line_bounds_chars(text, last_selected);
    let start_byte = char_to_byte(text, start);
    let end_byte = char_to_byte(text, end);
    let block = text[start_byte..end_byte].to_string();
    let uncomment = block
        .lines()
        .filter(|line| !line.trim().is_empty())
        .all(|line| line.trim_start().starts_with('#'));
    let mut rebuilt = String::new();
    for (index, line) in block.split('\n').enumerate() {
        if index > 0 {
            rebuilt.push('\n');
        }
        if uncomment {
            let indent = line.len() - line.trim_start().len();
            rebuilt.push_str(&line[..indent]);
            let rest = &line[indent..];
            rebuilt.push_str(
                rest.strip_prefix("# ")
                    .or_else(|| rest.strip_prefix('#'))
                    .unwrap_or(rest),
            );
        } else if line.trim().is_empty() {
            rebuilt.push_str(line);
        } else {
            let indent = line.len() - line.trim_start().len();
            rebuilt.push_str(&line[..indent]);
            rebuilt.push_str("# ");
            rebuilt.push_str(&line[indent..]);
        }
    }
    text.replace_range(start_byte..end_byte, &rebuilt);
    let new_end = start + rebuilt.chars().count();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(start),
        CCursor::new(new_end),
    )));
    state.store(ctx, id);
    true
}

fn move_current_line(ctx: &Context, id: egui::Id, text: &mut String, direction: i8) -> bool {
    let cursor = current_cursor_index(ctx, id, text.chars().count());
    let mut lines: Vec<String> = text.split('\n').map(ToString::to_string).collect();
    if lines.len() < 2 {
        return false;
    }
    let line_index = text
        .chars()
        .take(cursor)
        .filter(|ch| *ch == '\n')
        .count()
        .min(lines.len() - 1);
    let target = if direction < 0 {
        let Some(target) = line_index.checked_sub(1) else {
            return false;
        };
        target
    } else {
        if line_index + 1 >= lines.len() {
            return false;
        }
        line_index + 1
    };
    lines.swap(line_index, target);
    *text = lines.join("\n");
    let new_start: usize = lines[..target]
        .iter()
        .map(|line| line.chars().count() + 1)
        .sum();
    set_cursor_range(ctx, id, new_start, new_start);
    true
}

fn completion_prefix(ctx: &Context, id: egui::Id, text: &str) -> Option<String> {
    let cursor = current_cursor_index(ctx, id, text.chars().count());
    let before: String = text.chars().take(cursor).collect();
    let prefix: String = before
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '.')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    (!prefix.is_empty()).then_some(prefix)
}

fn completion_candidates(prefix: &str) -> Vec<String> {
    let mut candidates = vec![
        "import".to_string(),
        "listen".to_string(),
        "xlisten".to_string(),
        "pb".to_string(),
        "pr".to_string(),
        "func".to_string(),
        "if".to_string(),
        "else".to_string(),
        "while".to_string(),
        "for".to_string(),
        "in".to_string(),
        "range".to_string(),
        "break".to_string(),
        "continue".to_string(),
        "return".to_string(),
        "true".to_string(),
        "false".to_string(),
        "null".to_string(),
        "and".to_string(),
        "or".to_string(),
        "not".to_string(),
        "do!".to_string(),
        "gorun!".to_string(),
        "gostop!".to_string(),
    ];
    for library in super::parser::BUILTIN_LIBRARIES {
        candidates.push(library.name.to_string());
        candidates.extend(library.symbols.iter().map(|symbol| (*symbol).to_string()));
    }
    candidates.sort();
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|candidate| candidate.starts_with(prefix) && candidate != prefix)
        .collect()
}

fn replace_completion_prefix(
    ctx: &Context,
    id: egui::Id,
    text: &mut String,
    prefix: &str,
    suggestion: &str,
) -> bool {
    let cursor = current_cursor_index(ctx, id, text.chars().count());
    let prefix_chars = prefix.chars().count();
    if cursor < prefix_chars {
        return false;
    }
    let start = cursor - prefix_chars;
    let start_byte = char_to_byte(text, start);
    let end_byte = char_to_byte(text, cursor);
    text.replace_range(start_byte..end_byte, suggestion);
    let new_cursor = start + suggestion.chars().count();
    set_cursor_range(ctx, id, new_cursor, new_cursor);
    true
}

// ---------------- Auto-indent / tab helpers ----------------

/// On Enter: insert "\n" + indent matching the current line, plus an
/// extra `tab_width` spaces if the line ends with `{`.
fn apply_auto_indent(ctx: &Context, id: egui::Id, text: &mut String, tab_width: usize) {
    let mut state = match TextEditState::load(ctx, id) {
        Some(s) => s,
        None => return,
    };
    let cursor_range = state.cursor.char_range();
    let cur = cursor_range
        .map(|r| r.primary.index.min(r.secondary.index))
        .unwrap_or_else(|| text.chars().count());
    let selection_end = cursor_range
        .map(|r| r.primary.index.max(r.secondary.index))
        .unwrap_or(cur);
    let byte_pos = char_to_byte(text, cur);

    // Walk back from byte_pos to start of line (or string).
    let line_start = text[..byte_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let current_line = &text[line_start..byte_pos];
    let indent: String = current_line
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    // Trim trailing whitespace from `current_line` to look at last
    // non-whitespace char.
    let trimmed_end = current_line.trim_end();
    let extra = if trimmed_end.ends_with('{') || trimmed_end.ends_with('(') {
        " ".repeat(tab_width)
    } else {
        String::new()
    };
    let to_insert = format!("\n{indent}{extra}");
    text.replace_range(byte_pos..char_to_byte(text, selection_end), &to_insert);

    let new_cursor_chars = cur + to_insert.chars().count();
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor_chars))));
    state.store(ctx, id);
    ctx.request_repaint();
}

/// Tab → insert `tab_width` spaces (or however many fit before the next
/// tab-stop column, measured from the start of the line).
fn insert_tab(ctx: &Context, id: egui::Id, text: &mut String, tab_width: usize) {
    let mut state = match TextEditState::load(ctx, id) {
        Some(s) => s,
        None => return,
    };
    let cursor_range = state.cursor.char_range();
    let cur = cursor_range
        .map(|r| r.primary.index.min(r.secondary.index))
        .unwrap_or_else(|| text.chars().count());
    let selection_end = cursor_range
        .map(|r| r.primary.index.max(r.secondary.index))
        .unwrap_or(cur);
    let byte_pos = char_to_byte(text, cur);
    let line_start = text[..byte_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col_chars = text[line_start..byte_pos].chars().count();
    let spaces_to_next_stop = tab_width - (col_chars % tab_width);
    let pad: String = std::iter::repeat_n(' ', spaces_to_next_stop).collect();
    text.replace_range(byte_pos..char_to_byte(text, selection_end), &pad);
    let new_cursor_chars = cur + pad.chars().count();
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor_chars))));
    state.store(ctx, id);
    ctx.request_repaint();
}

/// Shift+Tab → if the cursor sits in leading whitespace, remove up to
/// `tab_width` spaces from the start of the current line.
fn outdent(ctx: &Context, id: egui::Id, text: &mut String, tab_width: usize) {
    let mut state = match TextEditState::load(ctx, id) {
        Some(s) => s,
        None => return,
    };
    let cursor_range = state.cursor.char_range();
    let cur = cursor_range
        .map(|r| r.primary.index)
        .unwrap_or_else(|| text.chars().count());
    let byte_pos = char_to_byte(text, cur);
    let line_start = text[..byte_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    // How many leading spaces?  Count from line_start, capped at tab_width.
    let leading: usize = text[line_start..]
        .chars()
        .take_while(|c| *c == ' ')
        .count()
        .min(tab_width);
    if leading == 0 {
        return;
    }
    // Remove `leading` spaces from line_start.
    text.replace_range(line_start..line_start + leading, "");
    // Cursor: if we were past line_start + leading, shift it left by `leading`.
    let line_start_chars = byte_to_char(text, line_start);
    let new_cursor = if cur >= line_start_chars + leading {
        cur - leading
    } else {
        line_start_chars
    };
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor))));
    state.store(ctx, id);
    ctx.request_repaint();
}

// ---------------- Char/byte index helpers ----------------

/// Convert char-index to byte-index in a UTF-8 string. Saturates at end.
fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Inverse of `char_to_byte`: count chars up to `byte_idx`.
fn byte_to_char(s: &str, byte_idx: usize) -> usize {
    s[..byte_idx.min(s.len())].chars().count()
}

/// Convert a char offset to (line, column), both 1-indexed, using
/// '\n' as the only line break.
fn char_to_line_col(s: &str, char_idx: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for (consumed, c) in s.chars().enumerate() {
        if consumed == char_idx {
            return (line, col);
        }
        if c == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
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

fn runtime_action_label(action: &super::runtime::RuntimeAction) -> String {
    use super::runtime::RuntimeAction;

    match action {
        RuntimeAction::GoRun(target) => format!("gorun! {}", timeline_target_label(target)),
        RuntimeAction::GoStop(target) => format!("gostop! {}", timeline_target_label(target)),
        RuntimeAction::ScenePose { instance, pose } => format!("scene {instance:?} {pose:?}"),
        RuntimeAction::SceneSwitch { alias } => format!("q0scene.switch! {:?}", alias),
        RuntimeAction::ShellCommand { command, args } => {
            let args = args
                .iter()
                .map(|arg| arg.display_lossy())
                .collect::<Vec<_>>()
                .join(", ");
            format!("q0shell.{command}! {args}")
        }
        RuntimeAction::RigSetPosition { control, x, y } => {
            format!("q0rig.position! {:?}, {x}, {y}", control)
        }
        RuntimeAction::RigSetValue { control, value } => {
            format!("q0rig.value! {:?}, {value}", control)
        }
        RuntimeAction::RigReset { control } => format!("q0rig.reset! {:?}", control),
        RuntimeAction::RigSetPose { pose, weight } => {
            format!("q0rig.pose! {:?}, {weight}", pose)
        }
        RuntimeAction::RigResetPose { pose } => format!("q0rig.pose_reset! {:?}", pose),
        RuntimeAction::Physics(command) => {
            use super::runtime::PhysicsCommand;
            match command {
                PhysicsCommand::Start => "q0physics.start!".to_string(),
                PhysicsCommand::Pause => "q0physics.pause!".to_string(),
                PhysicsCommand::Reset => "q0physics.reset!".to_string(),
                PhysicsCommand::Push { body, x, y } => {
                    format!("q0physics.push! {body:?}, {x}, {y}")
                }
                PhysicsCommand::Velocity { body, x, y } => {
                    format!("q0physics.velocity! {body:?}, {x}, {y}")
                }
                PhysicsCommand::Spin { body, degrees } => {
                    format!("q0physics.spin! {body:?}, {degrees}")
                }
                PhysicsCommand::Teleport { body, x, y } => {
                    format!("q0physics.teleport! {body:?}, {x}, {y}")
                }
                PhysicsCommand::Gravity { x, y } => format!("q0physics.gravity! {x}, {y}"),
                PhysicsCommand::Cut { link } => format!("q0physics.cut! {link:?}"),
            }
        }
        RuntimeAction::Particles(command) => {
            use super::runtime::ParticlesCommand;
            match command {
                ParticlesCommand::Start { emitter } => format!("q0particles.start! {emitter:?}"),
                ParticlesCommand::Stop { emitter } => format!("q0particles.stop! {emitter:?}"),
                ParticlesCommand::Burst { emitter, count } => {
                    format!("q0particles.burst! {emitter:?}, {count}")
                }
                ParticlesCommand::Move { emitter, x, y } => {
                    format!("q0particles.move! {emitter:?}, {x}, {y}")
                }
                ParticlesCommand::Clear { emitter } => format!("q0particles.clear! {emitter:?}"),
            }
        }
        RuntimeAction::Light(command) => {
            use super::runtime::LightCommand;
            match command {
                LightCommand::On { light } => format!("q0light.on! {light:?}"),
                LightCommand::Off { light } => format!("q0light.off! {light:?}"),
                LightCommand::Move { light, x, y } => format!("q0light.move! {light:?}, {x}, {y}"),
                LightCommand::Color { light, r, g, b } => {
                    format!("q0light.color! {light:?}, {r}, {g}, {b}")
                }
                LightCommand::Brightness { light, value } => {
                    format!("q0light.brightness! {light:?}, {value}")
                }
                LightCommand::Size { light, radius } => {
                    format!("q0light.size! {light:?}, {radius}")
                }
                LightCommand::Darkness { value } => format!("q0light.darkness! {value}"),
            }
        }
        RuntimeAction::Layer(command) => {
            use super::runtime::LayerCommand;
            match command {
                LayerCommand::Hide { layer } => format!("q0layer.hide! {layer}"),
                LayerCommand::Show { layer } => format!("q0layer.show! {layer}"),
                LayerCommand::Move { layer, x, y } => format!("q0layer.move! {layer}, {x}, {y}"),
                LayerCommand::Alpha { layer, value } => format!("q0layer.alpha! {layer}, {value}"),
                LayerCommand::Reset { layer } => format!("q0layer.reset! {layer}"),
                LayerCommand::Solid { layer, thing } => {
                    format!("q0layer.solid! {layer}, {thing:?}")
                }
                LayerCommand::Unsolid { layer, thing } => {
                    format!("q0layer.unsolid! {layer}, {thing:?}")
                }
            }
        }
        RuntimeAction::Window(command) => {
            use super::runtime::WindowCommand;
            match command {
                WindowCommand::Fullscreen(on) => format!("q0window.fullscreen! {on}"),
                WindowCommand::Ui(on) => format!("q0window.ui! {on}"),
                WindowCommand::Hotkeys(on) => format!("q0window.hotkeys! {on}"),
                WindowCommand::OnTop(on) => format!("q0window.top! {on}"),
                WindowCommand::Move { x, y } => format!("q0window.move! {x}, {y}"),
                WindowCommand::Size { width, height } => {
                    format!("q0window.size! {width}, {height}")
                }
                WindowCommand::Center => "q0window.center!".to_string(),
                WindowCommand::Title(text) => format!("q0window.title! {text:?}"),
                WindowCommand::Decorations(on) => format!("q0window.decorations! {on}"),
                WindowCommand::Icon(Some(asset)) => format!("q0window.icon! {asset:?}"),
                WindowCommand::Icon(None) => "q0window.icon! null".to_string(),
                WindowCommand::Minimize => "q0window.minimize!".to_string(),
                WindowCommand::PerformanceLog => "q0window.perf!".to_string(),
                WindowCommand::Quit => "q0window.quit!".to_string(),
                WindowCommand::AppSave { key, value } => {
                    format!("q0app.save! {key:?}, {}", value.display_lossy())
                }
                WindowCommand::AppForget(Some(key)) => format!("q0app.forget! {key:?}"),
                WindowCommand::AppForget(None) => "q0app.forget!".to_string(),
                WindowCommand::AppOpen(url) => format!("q0app.open! {url:?}"),
                WindowCommand::AppLog(text) => format!("q0app.log! {text:?}"),
                WindowCommand::RootTimeline { play, target } => format!(
                    "{} {}",
                    if *play { "rootrun!" } else { "rootstop!" },
                    timeline_target_label(target)
                ),
                WindowCommand::Background(choice) => format!("q0window.background! {choice:?}"),
            }
        }
    }
}

fn timeline_target_label(target: &super::runtime::TimelineTarget) -> String {
    use super::runtime::TimelineTarget;

    match target {
        TimelineTarget::Frame(frame) => frame.to_string(),
        TimelineTarget::Label(label) => label.clone(),
        TimelineTarget::Here => "this frame".to_string(),
        TimelineTarget::Next => "the next frame".to_string(),
        TimelineTarget::Previous => "the previous frame".to_string(),
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    /// Presses `key` with `modifiers` in a focused editor holding `text`,
    /// with the cursor (or selection) at `cursor`; gives back the text and
    /// the cursor afterwards.
    fn press(
        text: &str,
        cursor: (usize, usize),
        key: Key,
        modifiers: Modifiers,
    ) -> (String, (usize, usize)) {
        let ctx = Context::default();
        let id = egui::Id::new("key_test_editor");
        let mut state = TextEditState::default();
        state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(cursor.0),
            CCursor::new(cursor.1),
        )));
        state.store(&ctx, id);
        ctx.begin_frame(egui::RawInput {
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        });
        ctx.memory_mut(|memory| memory.request_focus(id));
        let mut text = text.to_string();
        edit_shortcuts(&ctx, id, &mut text, 4);
        let _ = ctx.end_frame();
        let range = TextEditState::load(&ctx, id)
            .and_then(|state| state.cursor.char_range())
            .unwrap();
        (text, (range.secondary.index, range.primary.index))
    }

    #[test]
    fn backspace_in_an_indent_goes_back_a_whole_step() {
        // An emptied line can be emptied for good: nothing puts the indent back.
        let (text, cursor) = press(
            "a {\n        \n}",
            (12, 12),
            Key::Backspace,
            Modifiers::NONE,
        );
        assert_eq!(text, "a {\n    \n}");
        assert_eq!(cursor, (8, 8));
        let (text, _) = press("a {\n    \n}", (8, 8), Key::Backspace, Modifiers::NONE);
        assert_eq!(text, "a {\n\n}");
        // Out of the indent, Backspace is left to take one character.
        let (text, _) = press("    ab", (6, 6), Key::Backspace, Modifiers::NONE);
        assert_eq!(text, "    ab");
        // Part way to a step, it goes back to the step.
        let (text, _) = press("      x", (6, 6), Key::Backspace, Modifiers::NONE);
        assert_eq!(text, "    x");
    }

    #[test]
    fn tab_and_shift_tab_shift_every_selected_line() {
        let (text, cursor) = press("a\nb\nc", (0, 3), Key::Tab, Modifiers::NONE);
        assert_eq!(text, "    a\n    b\nc");
        assert_eq!(cursor, (0, 11));
        let (text, _) = press("    a\n    b\nc", (0, 11), Key::Tab, Modifiers::SHIFT);
        assert_eq!(text, "a\nb\nc");
    }

    #[test]
    fn ctrl_shift_k_deletes_the_line() {
        let shortcut = Modifiers::COMMAND | Modifiers::SHIFT;
        let (text, cursor) = press("one\ntwo\nthree", (5, 5), Key::K, shortcut);
        assert_eq!(text, "one\nthree");
        assert_eq!(cursor, (4, 4));
        let (text, _) = press("one\ntwo", (6, 6), Key::K, shortcut);
        assert_eq!(text, "one");
    }

    #[test]
    fn enter_keeps_the_indent() {
        let (text, cursor) = press("    if x {", (10, 10), Key::Enter, Modifiers::NONE);
        assert_eq!(text, "    if x {\n        ");
        assert_eq!(cursor, (19, 19));
    }
}
