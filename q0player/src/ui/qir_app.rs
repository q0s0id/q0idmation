//! Standalone QIR application runtime: plays a bundled movie as an app of its
//! own, with zero player UI, zero player settings/icons, and its own dedicated
//! error screen when the bundle or movie cannot start.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::App;
use egui::{
    Align2, Color32, ColorImage, Context, FontId, Key, Modifiers, RichText, TextureHandle,
    TextureOptions, Vec2,
};
use q0qir::{Bundle, EscapeKey, Manifest, StartMode, Unfocused};
use q0s_format::q0lang::runtime::WindowCommand;
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};

use super::perf::{PerfLog, Span};
use super::qir::{QirSession, SaveFile};
use super::render::TextureCache;
use crate::{Player, PlayerFormat, PlayerLoadError, WindowInfo};

const TOUCH: bool = cfg!(target_os = "android");
const PERF_TOAST: Duration = Duration::from_millis(2500);
const ERROR_BG: Color32 = Color32::from_rgb(0x14, 0x15, 0x19);
const ERROR_CARD: Color32 = Color32::from_rgb(0x1C, 0x1E, 0x24);
const ERROR_BORDER: Color32 = Color32::from_rgb(0x2D, 0x31, 0x3B);
const ERROR_WELL: Color32 = Color32::from_rgb(0x11, 0x13, 0x17);
const ERROR_ACCENT: Color32 = Color32::from_rgb(0xE0, 0x52, 0x52);
const ERROR_TEXT: Color32 = Color32::from_rgb(0xEA, 0xEC, 0xF2);
const ERROR_DIM: Color32 = Color32::from_rgb(0x98, 0xA0, 0xB0);

/// Load the movie bytes carried inside a QIR bundle: supports `.q0s` (v1
/// legacy and v2..v42 packed with up to v51 body), `.q1s` (v1 legacy and
/// v2..v51 / v900 packed), and `.q0v` media.
pub fn load_qir_movie(movie: &[u8]) -> Result<Player, PlayerLoadError> {
    if movie.starts_with(b"Q0V\0") {
        return Player::from_q0v_bytes(movie.to_vec());
    }
    if movie.starts_with(b"Q1S\0") {
        if movie.get(4..6) == Some(&1_u16.to_le_bytes()) {
            let project = q0s_format::parse_q1s(movie)?;
            let q0s = q0s_format::q1s_to_q0s_bytes(&project)?;
            return Player::from_bytes(&q0s).map_err(Into::into);
        }
        let project = q0s_format::v2::parse(movie)?;
        return Player::from_project_v2(project).map_err(Into::into);
    }
    Player::from_bytes(movie).map_err(Into::into)
}

/// What the standalone QIR error screen displays when a bundle or movie cannot
/// start. Contains no player branding or fallbacks.
#[derive(Debug, Clone)]
pub struct QirErrorInfo {
    pub app_name: Option<String>,
    pub app_version: Option<String>,
    pub app_author: Option<String>,
    pub icon_png: Option<Vec<u8>>,
    pub headline: String,
    pub summary: String,
    pub details: String,
    pub log_path: Option<PathBuf>,
}

impl QirErrorInfo {
    pub fn from_bundle_error(error: &q0qir::Error) -> Self {
        let summary = match error {
            q0qir::Error::Missing => {
                "No application package was found inside this executable.".to_string()
            }
            q0qir::Error::Truncated => {
                "The application file is incomplete. Download it again or ask its author for a new copy."
                    .to_string()
            }
            q0qir::Error::Damaged => {
                "The application file failed its integrity check and may be corrupted. Download it again."
                    .to_string()
            }
            q0qir::Error::TooNew(_) => {
                "This application was built for a newer runtime version.".to_string()
            }
            q0qir::Error::Manifest(_) => {
                "The application manifest could not be read.".to_string()
            }
            q0qir::Error::Io(_) => {
                "The operating system could not read the application file.".to_string()
            }
        };
        Self {
            app_name: None,
            app_version: None,
            app_author: None,
            icon_png: None,
            headline: "This application could not start".to_string(),
            summary,
            details: error.to_string(),
            log_path: None,
        }
    }

    pub fn from_error_message(message: impl Into<String>) -> Self {
        let details = message.into();
        Self {
            app_name: None,
            app_version: None,
            app_author: None,
            icon_png: None,
            headline: "This application could not start".to_string(),
            summary:
                "The application package could not be loaded. Download it again or ask its author for a new copy."
                    .to_string(),
            details,
            log_path: None,
        }
    }

    pub fn from_movie_error(session: &QirSession, error: &PlayerLoadError) -> Self {
        let app = &session.manifest.app;
        let summary = match error {
            PlayerLoadError::Parse(q0s_format::Error::UnsupportedVersion(_)) => {
                "The embedded movie uses a newer format version than this runtime supports."
                    .to_string()
            }
            PlayerLoadError::TooLarge { .. } => {
                "The embedded movie exceeds the runtime size limit.".to_string()
            }
            _ => "The embedded movie data could not be loaded and may be damaged or unsupported."
                .to_string(),
        };
        let log_path = session
            .manifest
            .diagnostics
            .log_file
            .then(|| session.data_dir.join("log.txt"));
        Self {
            app_name: Some(app.name.clone()),
            app_version: (!app.version.trim().is_empty()).then(|| app.version.clone()),
            app_author: (!app.author.trim().is_empty()).then(|| app.author.clone()),
            icon_png: session.icon_png.clone(),
            headline: format!("Could not start {}", app.name),
            summary,
            details: error.to_string(),
            log_path,
        }
    }

    pub fn window_title(&self) -> String {
        match &self.app_name {
            Some(name) if !name.trim().is_empty() => format!("{name} — Error"),
            _ => "Application Error".to_string(),
        }
    }

    pub fn diagnostic_report(&self) -> String {
        let mut out = String::new();
        if let Some(name) = &self.app_name {
            out.push_str(&format!("Application: {name}"));
            if let Some(version) = &self.app_version {
                out.push_str(&format!(" {version}"));
            }
            out.push('\n');
        }
        if let Some(author) = &self.app_author {
            out.push_str(&format!("Author: {author}\n"));
        }
        out.push_str(&format!("Platform: {}\n", crate::PLATFORM));
        out.push_str(&format!("Summary: {}\n", self.summary));
        out.push_str(&format!("Error: {}\n", self.details));
        if let Some(log) = &self.log_path {
            out.push_str(&format!("Log: {}\n", log.display()));
        }
        out
    }
}

/// Window options derived strictly from the QIR manifest and icon (never falls
/// back to q0player's icon or title).
pub fn qir_window_options(
    manifest: &Manifest,
    icon_png: Option<&[u8]>,
    most_samples: u16,
) -> eframe::NativeOptions {
    let window = &manifest.window;
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([window.width as f32, window.height as f32])
        .with_min_inner_size([
            window.min_width.max(64) as f32,
            window.min_height.max(64) as f32,
        ])
        .with_title(manifest.title())
        .with_resizable(window.resizable)
        .with_decorations(window.decorations)
        .with_app_id(manifest.app.id.clone());
    if let Some(icon) = icon_png.and_then(|png| eframe::icon_data::from_png_bytes(png).ok()) {
        viewport = viewport.with_icon(icon);
    }
    viewport = match window.start {
        StartMode::Windowed => viewport,
        StartMode::Maximized => viewport.with_maximized(true),
        StartMode::Fullscreen => viewport.with_fullscreen(true),
    };
    if window.always_on_top {
        viewport = viewport.with_always_on_top();
    }
    let samples = manifest.render.msaa.min(most_samples);
    eframe::NativeOptions {
        viewport,
        multisampling: if samples <= 1 { 0 } else { samples },
        vsync: manifest.render.vsync,
        centered: window.centered,
        persist_window: false,
        ..Default::default()
    }
}

/// Window options for the standalone QIR error screen.
pub fn error_window_options(error: &QirErrorInfo) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([600.0, 380.0])
        .with_min_inner_size([420.0, 280.0])
        .with_title(error.window_title())
        .with_resizable(true);
    if let Some(icon) = error
        .icon_png
        .as_deref()
        .and_then(|png| eframe::icon_data::from_png_bytes(png).ok())
    {
        viewport = viewport.with_icon(icon);
    }
    eframe::NativeOptions {
        viewport,
        multisampling: 0,
        vsync: true,
        centered: true,
        persist_window: false,
        ..Default::default()
    }
}

/// Run a valid QIR bundle in its own standalone runtime window.
pub fn run_bundle(
    bundle: Bundle,
    args: Vec<String>,
    most_samples: u16,
    event_loop_builder: Option<eframe::EventLoopBuilderHook>,
) -> eframe::Result<()> {
    let most = if TOUCH { most_samples } else { 8 };
    let mut options = qir_window_options(&bundle.manifest, bundle.icon_png.as_deref(), most);
    options.event_loop_builder = event_loop_builder;
    let app_id = bundle.manifest.app.id.clone();
    let mut session = QirSession::new(bundle, args);
    if !session.claim_single_instance() {
        session.log("already running; this copy closes");
        return Ok(());
    }
    eframe::run_native(
        &app_id,
        options,
        Box::new(move |cc| Box::new(QirApp::running(session, &cc.egui_ctx))),
    )
}

/// Open the standalone QIR error screen window.
pub fn run_error(
    error: QirErrorInfo,
    event_loop_builder: Option<eframe::EventLoopBuilderHook>,
) -> eframe::Result<()> {
    let mut options = error_window_options(&error);
    options.event_loop_builder = event_loop_builder;
    let title = error.window_title();
    eframe::run_native(
        &title,
        options,
        Box::new(move |_cc| Box::new(QirApp::error(error))),
    )
}

// ---------------------------------------------------------------------------
// Standalone QIR app

pub struct QirApp {
    state: QirState,
}

#[allow(clippy::large_enum_variant)]
enum QirState {
    Running(Box<QirRunning>),
    Error(QirErrorScreen),
}

struct QirErrorScreen {
    info: QirErrorInfo,
    icon_texture: Option<TextureHandle>,
    copied_at: Option<Instant>,
}

struct QirRunning {
    session: QirSession,
    player: Option<Player>,
    saves: SaveFile,
    script_backdrop: Option<q0s_format::q0lang::runtime::Backdrop>,
    timeline_audio: Option<TimelineAudioPlayback>,
    observed_scene_generation: u64,
    last_pointer_stage: Option<(f32, f32, bool)>,
    screen_kept_on: bool,
    touch_pad: TouchPad,
    last_canvas: egui::Rect,
    perf: PerfLog,
    perf_toast: Option<(Instant, String)>,
    v2_textures: TextureCache,
    frame_buf: Vec<u8>,
    frame_tex: Option<TextureHandle>,
    viewport_px: (u32, u32),
    last_tick: Instant,
    script_hotkeys: bool,
    script_window_customized: bool,
}

impl QirApp {
    pub fn running(session: QirSession, ctx: &Context) -> Self {
        let saves = session.saves();
        let script_hotkeys = session.manifest.behaviour.player_hotkeys;
        ctx.set_visuals(egui::Visuals::dark());
        Self {
            state: QirState::Running(Box::new(QirRunning {
                session,
                player: None,
                saves,
                script_backdrop: None,
                timeline_audio: None,
                observed_scene_generation: 0,
                last_pointer_stage: None,
                screen_kept_on: false,
                touch_pad: TouchPad::default(),
                last_canvas: egui::Rect::NOTHING,
                perf: PerfLog::default(),
                perf_toast: None,
                v2_textures: TextureCache::default(),
                frame_buf: Vec::new(),
                frame_tex: None,
                viewport_px: (960, 540),
                last_tick: Instant::now(),
                script_hotkeys,
                script_window_customized: false,
            })),
        }
    }

    pub fn error(info: QirErrorInfo) -> Self {
        Self {
            state: QirState::Error(QirErrorScreen {
                info,
                icon_texture: None,
                copied_at: None,
            }),
        }
    }
}

impl App for QirApp {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        let transition_error = match &mut self.state {
            QirState::Running(running) => running.update(ctx, frame),
            QirState::Error(screen) => {
                screen.update(ctx);
                None
            }
        };
        if let Some(info) = transition_error {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(info.window_title()));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            ctx.set_cursor_icon(egui::CursorIcon::Default);
            self.state = QirState::Error(QirErrorScreen {
                info,
                icon_texture: None,
                copied_at: None,
            });
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// Error screen rendering

impl QirErrorScreen {
    fn update(&mut self, ctx: &Context) {
        ctx.set_visuals(egui::Visuals::dark());
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            close_app(ctx);
            return;
        }
        #[cfg(target_os = "android")]
        {
            q0android::set_waker(ctx);
            for event in q0android::take_events() {
                if matches!(event, q0android::Event::Back) {
                    q0android::leave();
                    return;
                }
            }
        }
        if self.icon_texture.is_none() {
            if let Some(icon) = self
                .info
                .icon_png
                .as_deref()
                .and_then(|png| eframe::icon_data::from_png_bytes(png).ok())
            {
                let image = ColorImage::from_rgba_unmultiplied(
                    [icon.width as usize, icon.height as usize],
                    &icon.rgba,
                );
                self.icon_texture =
                    Some(ctx.load_texture("qir-error-icon", image, TextureOptions::LINEAR));
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(ERROR_BG))
            .show(ctx, |ui| {
                let available = ui.available_size();
                let card_width = (available.x - 40.0).clamp(280.0, 560.0);
                let top_space = ((available.y - 310.0) * 0.42).max(18.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(top_space);
                    egui::Frame::none()
                        .fill(ERROR_CARD)
                        .stroke(egui::Stroke::new(1.0_f32, ERROR_BORDER))
                        .rounding(8.0)
                        .inner_margin(egui::Margin::same(22.0))
                        .show(ui, |ui| {
                            ui.set_width(card_width - 44.0);
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                // Header row: badge/icon + title + optional app version
                                ui.horizontal(|ui| {
                                    let (badge_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(44.0, 44.0),
                                        egui::Sense::hover(),
                                    );
                                    if let Some(tex) = &self.icon_texture {
                                        ui.painter().image(
                                            tex.id(),
                                            badge_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            Color32::WHITE,
                                        );
                                        let dot = egui::pos2(
                                            badge_rect.right() - 7.0,
                                            badge_rect.bottom() - 7.0,
                                        );
                                        ui.painter().circle_filled(dot, 8.5, ERROR_ACCENT);
                                        ui.painter().text(
                                            dot,
                                            Align2::CENTER_CENTER,
                                            "!",
                                            FontId::proportional(11.0),
                                            Color32::WHITE,
                                        );
                                    } else {
                                        ui.painter().circle_filled(
                                            badge_rect.center(),
                                            20.0,
                                            Color32::from_rgba_unmultiplied(0xE0, 0x52, 0x52, 36),
                                        );
                                        ui.painter().circle_stroke(
                                            badge_rect.center(),
                                            20.0,
                                            egui::Stroke::new(1.8_f32, ERROR_ACCENT),
                                        );
                                        ui.painter().text(
                                            badge_rect.center(),
                                            Align2::CENTER_CENTER,
                                            "!",
                                            FontId::proportional(22.0),
                                            ERROR_ACCENT,
                                        );
                                    }
                                    ui.add_space(10.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(&self.info.headline)
                                                .size(18.0)
                                                .strong()
                                                .color(ERROR_TEXT),
                                        );
                                        let mut meta_parts = Vec::new();
                                        if let Some(version) = &self.info.app_version {
                                            meta_parts.push(format!("v{version}"));
                                        }
                                        if let Some(author) = &self.info.app_author {
                                            meta_parts.push(author.clone());
                                        }
                                        if !meta_parts.is_empty() {
                                            ui.label(
                                                RichText::new(meta_parts.join(" · "))
                                                    .size(12.0)
                                                    .color(ERROR_DIM),
                                            );
                                        }
                                    });
                                });

                                ui.add_space(12.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&self.info.summary)
                                            .size(13.5)
                                            .color(ERROR_TEXT),
                                    )
                                    .wrap(true),
                                );

                                ui.add_space(14.0);
                                ui.label(
                                    RichText::new("DETAILS")
                                        .size(10.5)
                                        .strong()
                                        .color(ERROR_DIM),
                                );
                                ui.add_space(4.0);
                                egui::Frame::none()
                                    .fill(ERROR_WELL)
                                    .stroke(egui::Stroke::new(1.0_f32, ERROR_BORDER))
                                    .rounding(5.0)
                                    .inner_margin(egui::Margin::same(10.0))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        egui::ScrollArea::vertical()
                                            .max_height(110.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&self.info.details)
                                                            .monospace()
                                                            .size(12.0)
                                                            .color(Color32::from_rgb(
                                                                0xF2, 0xB8, 0xB5,
                                                            )),
                                                    )
                                                    .wrap(true),
                                                );
                                                if let Some(log) = &self.info.log_path {
                                                    ui.add_space(6.0);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "Log file: {}",
                                                                log.display()
                                                            ))
                                                            .monospace()
                                                            .size(11.0)
                                                            .color(ERROR_DIM),
                                                        )
                                                        .wrap(true),
                                                    );
                                                }
                                            });
                                    });

                                ui.add_space(16.0);
                                ui.horizontal(|ui| {
                                    let copied = self
                                        .copied_at
                                        .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                                    let copy_label = if copied { "Copied" } else { "Copy details" };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(copy_label).color(ERROR_TEXT),
                                            )
                                            .min_size(egui::vec2(104.0, 30.0)),
                                        )
                                        .clicked()
                                    {
                                        ctx.output_mut(|out| {
                                            out.copied_text = self.info.diagnostic_report();
                                        });
                                        self.copied_at = Some(Instant::now());
                                    }
                                    if copied {
                                        ctx.request_repaint_after(Duration::from_millis(250));
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Close")
                                                            .strong()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(ERROR_ACCENT)
                                                    .min_size(egui::vec2(88.0, 30.0)),
                                                )
                                                .clicked()
                                            {
                                                close_app(ctx);
                                            }
                                        },
                                    );
                                });
                            });
                        });
                });
            });
    }
}

fn close_app(ctx: &Context) {
    #[cfg(target_os = "android")]
    {
        let _ = ctx;
        q0android::leave();
    }
    #[cfg(not(target_os = "android"))]
    {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

// ---------------------------------------------------------------------------
// Running QIR app

impl QirRunning {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) -> Option<QirErrorInfo> {
        let playing_before = self
            .player
            .as_ref()
            .is_some_and(|p| p.is_playing() || p.has_live_effects());
        self.perf.begin(frame.info().cpu_usage, playing_before);

        if let Some(movie) = self.session.take_movie() {
            if let Err(error) = self.open_movie(ctx, &movie) {
                return Some(error);
            }
        }

        self.qir_frame(ctx);
        #[cfg(target_os = "android")]
        {
            q0android::set_waker(ctx);
            for event in q0android::take_events() {
                if matches!(event, q0android::Event::Back) {
                    if self.session.manifest.behaviour.escape == EscapeKey::Quit {
                        q0android::leave();
                    }
                }
            }
        }

        let game_input_active = self.player.as_ref().is_some_and(Player::uses_game_input);
        if game_input_active {
            let mut keys = take_game_input(ctx);
            if TOUCH {
                let four_way = self
                    .player
                    .as_ref()
                    .is_some_and(Player::uses_four_way_input);
                keys = keys.or(self.touch_pad.held(ctx, self.last_canvas, four_way));
            }
            if let Some(player) = self.player.as_mut() {
                player.set_input_state(keys.left, keys.right, keys.jump);
                player.set_more_input(keys.up, keys.down, keys.action);
            }
        }

        self.handle_keys(ctx);

        let was_playing = self
            .player
            .as_ref()
            .is_some_and(|p| p.is_playing() || p.has_live_effects());
        self.share_window(ctx);
        let steps = self.maybe_advance();
        let keep_awake = was_playing || game_input_active;
        if keep_awake != self.screen_kept_on {
            self.screen_kept_on = keep_awake;
            #[cfg(target_os = "android")]
            q0android::keep_screen_on(keep_awake);
        }
        if was_playing || game_input_active {
            ctx.request_repaint();
        }

        self.sync_scene_resources_if_needed();
        self.viewport(ctx);
        self.perf_toast(ctx);
        self.apply_window_requests(ctx);

        let movie_frame = self.player.as_ref().map_or(0, Player::current_frame);
        self.perf.finish(movie_frame, steps);
        None
    }

    #[allow(clippy::result_large_err)]
    fn open_movie(&mut self, ctx: &Context, movie: &[u8]) -> Result<(), QirErrorInfo> {
        let manifest = self.session.manifest.clone();
        match load_qir_movie(movie) {
            Ok(mut player) => {
                player.set_loop_enabled(manifest.behaviour.loop_playback);
                if manifest.behaviour.all_scenes {
                    player.enable_document_scene_sequence();
                }
                let script_warning = player.initial_script_warning();
                let scene_generation = player.scene_generation();
                self.script_backdrop = None;
                self.script_hotkeys = manifest.behaviour.player_hotkeys;
                self.perf.reset();
                if manifest.splash.enabled {
                    player.set_playing(false);
                    self.session.splash_hold = true;
                }
                self.player = Some(player);
                self.observed_scene_generation = scene_generation;
                self.last_pointer_stage = None;
                let audio_warning = self.sync_timeline_audio().err();
                self.frame_tex = None;
                self.v2_textures.invalidate();
                self.last_tick = Instant::now();
                self.attach_app_globals();
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(manifest.title().to_string()));
                for warning in script_warning.into_iter().chain(audio_warning) {
                    self.session.log(&warning);
                    if manifest.diagnostics.error_dialog {
                        show_app_warning(&manifest.app.name, &warning);
                    }
                }
                Ok(())
            }
            Err(error) => {
                self.session
                    .log(&format!("{} could not start: {error}", manifest.app.name));
                Err(QirErrorInfo::from_movie_error(&self.session, &error))
            }
        }
    }

    fn attach_app_globals(&mut self) {
        let app = crate::AppGlobals {
            name: self.session.manifest.app.name.clone(),
            id: self.session.manifest.app.id.clone(),
            version: self.session.manifest.app.version.clone(),
            author: self.session.manifest.app.author.clone(),
            packaged: true,
            debug: self.session.manifest.diagnostics.debug,
            args: self.session.args.join(" "),
            saves: self.saves.values.clone(),
        };
        if let Some(player) = self.player.as_mut() {
            player.set_app(app);
        }
    }

    fn qir_frame(&mut self, ctx: &Context) {
        self.session.skip_splash_on_input(ctx);
        self.session.draw_splash(ctx);
        if self.session.splash_hold && self.session.splash_revealing() {
            self.session.splash_hold = false;
            if let Some(player) = self.player.as_mut() {
                player.set_playing(true);
            }
            self.set_timeline_audio_playing(true);
            self.last_tick = Instant::now();
        }
        self.session.apply_cursor(ctx);
        if self.session.manifest.behaviour.fullscreen_key
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F11))
        {
            let fullscreen = ctx.input(|input| input.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        if self.session.manifest.behaviour.unfocused == Unfocused::Pause {
            let focused = ctx.input(|input| input.focused);
            match (focused, self.session.paused_for_focus) {
                (false, None) => {
                    let was_playing = self.player.as_ref().is_some_and(Player::is_playing);
                    self.session.paused_for_focus = Some(was_playing);
                    if let Some(player) = self.player.as_mut() {
                        player.set_playing(false);
                    }
                    self.set_timeline_audio_playing(false);
                }
                (true, Some(was_playing)) => {
                    self.session.paused_for_focus = None;
                    if was_playing {
                        if let Some(player) = self.player.as_mut() {
                            player.set_playing(true);
                        }
                        self.set_timeline_audio_playing(true);
                        self.last_tick = Instant::now();
                    }
                }
                _ => {}
            }
        }
    }

    fn handle_keys(&mut self, ctx: &Context) {
        let escape = self.session.manifest.behaviour.escape;
        if escape != EscapeKey::Movie
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            if escape == EscapeKey::Quit {
                close_app(ctx);
            } else if ctx.input(|input| input.viewport().fullscreen.unwrap_or(false)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
        }
        if self.script_hotkeys
            && !ctx.wants_keyboard_input()
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F4))
        {
            self.copy_performance_log(ctx);
        }
    }

    fn maybe_advance(&mut self) -> usize {
        let Some(player) = self.player.as_mut() else {
            return 0;
        };
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().min(0.25);
        self.last_tick = now;
        let steps = player.tick(dt);
        self.perf.record(Span::Tick, now.elapsed());
        steps
    }

    fn sync_scene_resources_if_needed(&mut self) {
        let Some(player) = self.player.as_ref() else {
            self.observed_scene_generation = 0;
            return;
        };
        let generation = player.scene_generation();
        if generation == self.observed_scene_generation {
            return;
        }
        self.observed_scene_generation = generation;
        self.frame_tex = None;
        self.v2_textures.invalidate();
        if let Err(error) = self.sync_timeline_audio() {
            self.session.log(&format!("scene audio warning: {error}"));
        }
    }

    fn sync_timeline_audio(&mut self) -> Result<(), String> {
        let has_audio = self.player.as_ref().is_some_and(Player::has_audio_timeline);
        if !has_audio {
            self.timeline_audio = None;
            return Ok(());
        }
        if self.timeline_audio.is_none() {
            self.timeline_audio = Some(TimelineAudioPlayback::new()?);
        }
        let player = self.player.as_ref().expect("audio player loaded");
        self.timeline_audio
            .as_mut()
            .expect("audio output initialized")
            .sync(player)
    }

    fn set_timeline_audio_playing(&self, playing: bool) {
        if let Some(audio) = self.timeline_audio.as_ref() {
            audio.set_playing(playing);
        }
    }

    fn share_window(&mut self, ctx: &Context) {
        let Some(player) = self.player.as_mut() else {
            return;
        };
        let info = ctx.input(|input| {
            let viewport = input.viewport();
            let inner = viewport
                .inner_rect
                .or(viewport.outer_rect)
                .unwrap_or_else(|| input.screen_rect());
            let outer = viewport.outer_rect.unwrap_or(inner);
            let monitor = viewport.monitor_size.unwrap_or_else(|| inner.size());
            let fullscreen = viewport.fullscreen.unwrap_or(false);
            WindowInfo {
                x: outer.min.x,
                y: outer.min.y,
                width: inner.width(),
                height: inner.height(),
                screen_width: monitor.x,
                screen_height: monitor.y,
                fullscreen,
                ui: false,
            }
        });
        player.set_window_info(info);
    }

    fn apply_window_requests(&mut self, ctx: &Context) {
        let Some(player) = self.player.as_mut() else {
            return;
        };
        let requests = player.take_window_requests();
        let fullscreen_now = ctx.input(|input| input.viewport().fullscreen.unwrap_or(false));
        let free = !TOUCH && !fullscreen_now;
        for request in requests {
            match request {
                WindowCommand::Fullscreen(on) => {
                    #[cfg(target_os = "android")]
                    q0android::immersive(on);
                    #[cfg(not(target_os = "android"))]
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
                }
                WindowCommand::Ui(_) => {}
                WindowCommand::Hotkeys(on) => self.script_hotkeys = on,
                WindowCommand::OnTop(on) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if on {
                        egui::WindowLevel::AlwaysOnTop
                    } else {
                        egui::WindowLevel::Normal
                    }));
                }
                WindowCommand::Move { x, y } if free => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        x as f32, y as f32,
                    )));
                }
                WindowCommand::Size { width, height } if free => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                        (width as f32).max(64.0),
                        (height as f32).max(48.0),
                    )));
                }
                WindowCommand::Center if free => {
                    let place = ctx.input(|input| {
                        let viewport = input.viewport();
                        let outer = viewport.outer_rect?;
                        let monitor = viewport.monitor_size?;
                        Some(((monitor - outer.size()) / 2.0).to_pos2())
                    });
                    if let Some(place) = place {
                        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(place));
                    }
                }
                WindowCommand::Move { .. } | WindowCommand::Size { .. } | WindowCommand::Center => {
                }
                WindowCommand::Title(title) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
                }
                WindowCommand::Decorations(on) if !TOUCH => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(on));
                    self.script_window_customized = true;
                }
                WindowCommand::Icon(source) if !TOUCH => {
                    let icon = match source.as_deref() {
                        Some(source) => {
                            movie_window_icon(self.player.as_ref().unwrap(), source).map(Some)
                        }
                        None => Ok(self.session.window_icon()),
                    };
                    match icon {
                        Ok(Some(icon)) => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(
                                std::sync::Arc::new(icon),
                            )));
                            self.script_window_customized = true;
                        }
                        Ok(None) => {}
                        Err(error) => self.session.log(&error),
                    }
                }
                WindowCommand::Decorations(_) | WindowCommand::Icon(_) => {}
                WindowCommand::Minimize => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                WindowCommand::PerformanceLog => self.copy_performance_log(ctx),
                WindowCommand::Quit => close_app(ctx),
                WindowCommand::AppSave { key, value } => {
                    if let Err(error) = self.saves.set(key, value) {
                        self.session.log(&format!("could not save: {error}"));
                    }
                }
                WindowCommand::AppForget(key) => {
                    if let Err(error) = self.saves.forget(key.as_deref()) {
                        self.session
                            .log(&format!("could not forget a save: {error}"));
                    }
                }
                WindowCommand::AppOpen(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
                WindowCommand::AppLog(line) => self.session.log(&line),
                WindowCommand::RootTimeline { .. } => {}
                WindowCommand::Background(choice) => {
                    self.script_backdrop = match choice {
                        q0s_format::q0lang::runtime::Backdrop::Default => None,
                        chosen => Some(chosen),
                    };
                }
            }
        }
    }

    fn backdrop(&self) -> Color32 {
        use q0s_format::q0lang::runtime::Backdrop as Chosen;
        let stage = || {
            self.player
                .as_ref()
                .and_then(Player::project_v2)
                .map(|project| {
                    let color = project.meta.background_color;
                    Color32::from_rgb(color.r, color.g, color.b)
                })
        };
        match self.script_backdrop {
            Some(Chosen::Color([r, g, b])) => return Color32::from_rgb(r, g, b),
            Some(Chosen::Stage) => {
                if let Some(color) = stage() {
                    return color;
                }
            }
            Some(Chosen::Default) | None => {}
        }
        match self.session.manifest.window.background {
            q0qir::Backdrop::Black => Color32::BLACK,
            q0qir::Backdrop::Custom([r, g, b]) => Color32::from_rgb(r, g, b),
            q0qir::Backdrop::Stage => stage().unwrap_or(Color32::BLACK),
        }
    }

    fn dispatch_stage_pointer(&mut self, ctx: &Context, canvas_rect: egui::Rect) {
        let Some(player) = self.player.as_mut() else {
            self.last_pointer_stage = None;
            return;
        };
        if !player.uses_mouse_events() || player.format() != PlayerFormat::VectorV2 {
            super::dispatch_keyboard(player, ctx);
            self.last_pointer_stage = None;
            return;
        }
        let Some(project) = player.project_v2() else {
            return;
        };
        let stage_w = project.meta.stage_width.max(1) as f32;
        let stage_h = project.meta.stage_height.max(1) as f32;
        let scale = (canvas_rect.width() / stage_w)
            .min(canvas_rect.height() / stage_h)
            .max(0.001);
        let drawn = egui::vec2(stage_w * scale, stage_h * scale);
        let stage_rect = egui::Rect::from_center_size(canvas_rect.center(), drawn);
        let (pointer_pos, delta, pressed, released, clicked, double_clicked, scroll) =
            ctx.input(|input| {
                (
                    input.pointer.latest_pos(),
                    input.pointer.delta(),
                    input.pointer.primary_pressed(),
                    input.pointer.primary_released(),
                    input.pointer.primary_clicked(),
                    input
                        .pointer
                        .button_double_clicked(egui::PointerButton::Primary),
                    input.raw_scroll_delta,
                )
            });
        let (x, y, inside) = if let Some(pos) = pointer_pos {
            (
                ((pos.x - stage_rect.left()) / scale).clamp(0.0, stage_w),
                ((pos.y - stage_rect.top()) / scale).clamp(0.0, stage_h),
                stage_rect.contains(pos),
            )
        } else {
            let (x, y, _) = self.last_pointer_stage.unwrap_or((0.0, 0.0, false));
            (x, y, false)
        };
        let now = (x, y, inside);
        if self.last_pointer_stage != Some(now) || delta != egui::Vec2::ZERO {
            let modifiers = ctx.input(|i| i.modifiers);
            player.set_modifiers(modifiers.shift, modifiers.ctrl, modifiers.alt);
            player.dispatch_pointer_event("mouse.move", x, y, inside, 0.0, 0.0);
        }
        super::dispatch_keyboard(player, ctx);
        if pressed && inside {
            player.dispatch_pointer_event("mouse.down", x, y, true, 0.0, 0.0);
        }
        if released {
            player.dispatch_pointer_event("mouse.up", x, y, inside, 0.0, 0.0);
        }
        if clicked && inside {
            player.dispatch_pointer_event("mouse.click", x, y, true, 0.0, 0.0);
        }
        if inside && ctx.input(|i| i.pointer.secondary_clicked()) {
            player.dispatch_pointer_event("mouse.right", x, y, true, 0.0, 0.0);
        }
        if double_clicked && inside {
            player.dispatch_pointer_event("mouse.double", x, y, true, 0.0, 0.0);
        }
        if inside && scroll != egui::Vec2::ZERO {
            player.dispatch_pointer_event("mouse.wheel", x, y, true, scroll.x, scroll.y);
        }
        if inside
            && matches!(
                player.script_value("mouse.hide_cursor"),
                Some(q0s_format::q0lang::runtime::RuntimeValue::Bool(true))
            )
        {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        self.last_pointer_stage = Some(now);
    }

    fn refresh_texture(&mut self, ctx: &Context) {
        let Some(player) = self.player.as_ref() else {
            return;
        };
        let image = if player.format() == PlayerFormat::Q0v {
            let Some((spec, premul)) = player.q0v_current_frame_premul_rgba() else {
                return;
            };
            super::render::premul_rgba_to_color_image(
                spec.width.max(1) as usize,
                spec.height.max(1) as usize,
                &premul,
            )
        } else {
            let (w, h) = (self.viewport_px.0.max(1), self.viewport_px.1.max(1));
            let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            if self.frame_buf.len() != needed {
                self.frame_buf = vec![0; needed];
            } else {
                self.frame_buf.fill(0);
            }
            player.render_with_quality(&mut self.frame_buf, w, h, 1);
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &self.frame_buf)
        };
        let opts = TextureOptions::LINEAR;
        match self.frame_tex.as_mut() {
            Some(handle) => handle.set(image, opts),
            None => {
                let handle = ctx.load_texture("qir_frame", image, opts);
                self.frame_tex = Some(handle);
            }
        }
    }

    fn viewport(&mut self, ctx: &Context) {
        let backdrop = self.backdrop();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(backdrop))
            .show(ctx, |ui| {
                let canvas_rect = ui.max_rect();
                let painter = ui.painter_at(canvas_rect);
                self.dispatch_stage_pointer(ctx, canvas_rect);
                self.last_canvas = canvas_rect;

                let format = self.player.as_ref().map(Player::format);
                match format {
                    Some(PlayerFormat::VectorV2) => {
                        if let Some(player) = self.player.as_ref() {
                            if let Some(project) = player.project_v2() {
                                let q0rg_id = project.meta.entry_q0rg_id;
                                let frame = player.current_frame() as u16;
                                let scene_started = Instant::now();
                                crate::ui::render::paint_v2_frame_with_runtime_overrides(
                                    &painter,
                                    ctx,
                                    project,
                                    q0rg_id,
                                    frame,
                                    canvas_rect,
                                    &mut self.v2_textures,
                                    false,
                                    player.rig_runtime_overrides(),
                                    player.scene_runtime(),
                                );
                                self.perf.record(Span::Scene, scene_started.elapsed());
                                let live_started = Instant::now();
                                let live = player.live_draws();
                                if !live.is_empty() {
                                    crate::ui::render::paint_live_draws(
                                        &painter,
                                        ctx,
                                        project,
                                        canvas_rect,
                                        &mut self.v2_textures,
                                        &live,
                                        player.rig_runtime_overrides(),
                                        player.scene_runtime(),
                                    );
                                }
                                self.perf.record(Span::Live, live_started.elapsed());
                            }
                        }
                    }
                    Some(PlayerFormat::BitmapV1 | PlayerFormat::Q0v) => {
                        let content_aspect = self
                            .player
                            .as_ref()
                            .and_then(|p| p.q0v_spec())
                            .filter(|s| s.video && s.height > 0)
                            .map(|s| s.width as f32 / s.height as f32)
                            .unwrap_or_else(|| {
                                let w = self.session.manifest.window.width.max(1) as f32;
                                let h = self.session.manifest.window.height.max(1) as f32;
                                w / h
                            });
                        let rect = aspect_fit_rect(canvas_rect, content_aspect);
                        if format == Some(PlayerFormat::BitmapV1) {
                            let pp = ctx.pixels_per_point();
                            let phys_w = ((rect.width() * pp).round() as u32).clamp(16, 4096);
                            let phys_h = ((rect.height() * pp).round() as u32).clamp(16, 4096);
                            if self.viewport_px != (phys_w, phys_h) {
                                self.viewport_px = (phys_w, phys_h);
                                self.frame_tex = None;
                            }
                        }
                        let texture_started = Instant::now();
                        self.refresh_texture(ctx);
                        self.perf.record(Span::Texture, texture_started.elapsed());
                        if let Some(tex) = self.frame_tex.as_ref() {
                            painter.image(
                                tex.id(),
                                rect,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                Color32::WHITE,
                            );
                        }
                    }
                    None => {}
                }

                let game_input = self.player.as_ref().is_some_and(Player::uses_game_input);
                if TOUCH && game_input {
                    let four_way = self
                        .player
                        .as_ref()
                        .is_some_and(Player::uses_four_way_input);
                    self.touch_pad.paint(&painter, canvas_rect, four_way);
                }
            });
    }

    fn copy_performance_log(&mut self, ctx: &Context) {
        let mut header = format!(
            "app={} {}\n",
            self.session.manifest.app.name, self.session.manifest.app.version
        );
        if let Some(player) = self.player.as_ref() {
            header.push_str(&format!(
                "format={:?} frames={} fps={} at_frame={} playing={} loop={}\n",
                player.format(),
                player.total_frames(),
                player.fps(),
                player.current_frame() + 1,
                player.is_playing(),
                player.is_loop_enabled(),
            ));
        }
        let screen = ctx.screen_rect();
        header.push_str(&format!(
            "window={:.0}x{:.0} canvas={:.0}x{:.0} pixels_per_point={:.2}\n",
            screen.width(),
            screen.height(),
            self.last_canvas.width(),
            self.last_canvas.height(),
            ctx.pixels_per_point(),
        ));
        header.push_str(&format!("caches {}\n", self.v2_textures.summary()));

        let title = format!("{} performance log", self.session.manifest.app.name);
        let report = self.perf.report_titled(&title, &header);
        ctx.output_mut(|output| output.copied_text = report.clone());
        let saved = save_app_performance_log(
            &self.session.data_dir,
            &self.session.manifest.app.id,
            &report,
        );
        match saved {
            Ok(path) => self
                .session
                .log(&format!("performance log saved to {}", path.display())),
            Err(error) => self
                .session
                .log(&format!("performance log save failed: {error}")),
        }
        self.perf_toast = Some((Instant::now(), "Performance log copied".to_string()));
    }

    fn perf_toast(&mut self, ctx: &Context) {
        let Some((at, text)) = self.perf_toast.as_ref() else {
            return;
        };
        let age = at.elapsed();
        if age >= PERF_TOAST {
            self.perf_toast = None;
            return;
        }
        egui::Area::new(egui::Id::new("qir_perf_toast"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 18.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(text.as_str());
                });
            });
        ctx.request_repaint_after(PERF_TOAST - age);
    }
}

fn save_app_performance_log(
    data_dir: &Path,
    app_id: &str,
    report: &str,
) -> std::io::Result<PathBuf> {
    let folder = data_dir.join("performance-logs");
    std::fs::create_dir_all(&folder)?;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let safe_id = q0qir::file_safe(app_id);
    let path = folder.join(format!("{safe_id}-performance-{seconds}.txt"));
    std::fs::write(&path, report)?;
    Ok(path)
}

fn aspect_fit_rect(container: egui::Rect, content_aspect: f32) -> egui::Rect {
    let available = container.size().max(Vec2::splat(1.0));
    let content_aspect = content_aspect.max(1.0e-6);
    let canvas_aspect = available.x / available.y;
    let drawn = if canvas_aspect > content_aspect {
        Vec2::new(available.y * content_aspect, available.y)
    } else {
        Vec2::new(available.x, available.x / content_aspect)
    };
    egui::Rect::from_center_size(container.center(), drawn)
}

fn show_app_warning(app: &str, message: &str) {
    #[cfg(not(target_os = "android"))]
    {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(app)
            .set_description(message)
            .show();
    }
    #[cfg(target_os = "android")]
    {
        let _ = (app, message);
    }
}

fn movie_window_icon(player: &Player, source: &str) -> Result<egui::IconData, String> {
    let project = player
        .project_v2()
        .ok_or("window icon requires a vector project library bitmap")?;
    let id = project
        .asset_names
        .iter()
        .find_map(|(id, name)| (name == source).then_some(*id))
        .or_else(|| source.parse::<u16>().ok())
        .ok_or_else(|| format!("window icon: bitmap `{source}` not found"))?;
    let bitmap = project
        .assets
        .iter()
        .find_map(|asset| match asset {
            q0s_format::v2::Asset::Bitmap(bitmap) if bitmap.asset_id == id => Some(bitmap),
            _ => None,
        })
        .ok_or_else(|| format!("window icon: `{source}` must be a library bitmap"))?;
    let (w, h) = (u32::from(bitmap.width), u32::from(bitmap.height));
    if w == 0 || h == 0 {
        return Err("window icon is empty".into());
    }
    let scale = (256.0 / w.max(h) as f32).min(1.0);
    let (width, height) = (
        (w as f32 * scale).round().max(1.0) as u32,
        (h as f32 * scale).round().max(1.0) as u32,
    );
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let offset = ((y * h / height * w + x * w / width) * 4) as usize;
            rgba.extend_from_slice(&bitmap.rgba[offset..offset + 4]);
        }
    }
    Ok(egui::IconData {
        rgba,
        width,
        height,
    })
}

// ---------------------------------------------------------------------------
// Audio playback

#[derive(Clone)]
struct AudioTimelineSource {
    timeline: crate::PlayerAudioTimeline,
    sample_frame: u64,
    channel: u16,
}

impl AudioTimelineSource {
    fn new(timeline: crate::PlayerAudioTimeline) -> Self {
        let sample_frame = timeline.start_sample_frame;
        Self {
            timeline,
            sample_frame,
            channel: 0,
        }
    }
}

impl Iterator for AudioTimelineSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.sample_frame >= self.timeline.total_sample_frames {
            return None;
        }
        let sample = crate::sample_audio_timeline(&self.timeline, self.sample_frame, self.channel);
        self.channel += 1;
        if self.channel >= crate::PLAYER_AUDIO_CHANNELS {
            self.channel = 0;
            self.sample_frame += 1;
        }
        Some(sample)
    }
}

impl Source for AudioTimelineSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        crate::PLAYER_AUDIO_CHANNELS
    }

    fn sample_rate(&self) -> u32 {
        crate::PLAYER_AUDIO_SAMPLE_RATE
    }

    fn total_duration(&self) -> Option<Duration> {
        let remaining = self
            .timeline
            .total_sample_frames
            .saturating_sub(self.sample_frame);
        Some(Duration::from_secs_f64(
            remaining as f64 / f64::from(crate::PLAYER_AUDIO_SAMPLE_RATE),
        ))
    }
}

struct TimelineAudioPlayback {
    _stream: OutputStream,
    handle: OutputStreamHandle,
    sink: Option<Sink>,
}

impl TimelineAudioPlayback {
    fn new() -> Result<Self, String> {
        let (stream, handle) = OutputStream::try_default()
            .map_err(|error| format!("open default audio output: {error}"))?;
        Ok(Self {
            _stream: stream,
            handle,
            sink: None,
        })
    }

    fn sync(&mut self, player: &Player) -> Result<(), String> {
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
        let Some(audio) = player.audio_timeline() else {
            return Ok(());
        };
        let sink = Sink::try_new(&self.handle)
            .map_err(|error| format!("create timeline audio sink: {error}"))?;
        if audio.start_sample_frame < audio.total_sample_frames {
            sink.append(AudioTimelineSource::new(audio.clone()));
        }
        if player.is_loop_enabled() && audio.total_sample_frames > 0 {
            let mut loop_audio = audio;
            loop_audio.start_sample_frame = 0;
            sink.append(AudioTimelineSource::new(loop_audio).repeat_infinite());
        }
        if !player.is_playing() {
            sink.pause();
        }
        self.sink = Some(sink);
        Ok(())
    }

    fn set_playing(&self, playing: bool) {
        let Some(sink) = self.sink.as_ref() else {
            return;
        };
        if playing {
            sink.play();
        } else {
            sink.pause();
        }
    }
}

// ---------------------------------------------------------------------------
// Input & touch pad

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct GameKeys {
    left: bool,
    right: bool,
    jump: bool,
    up: bool,
    down: bool,
    action: bool,
}

impl GameKeys {
    fn or(self, other: Self) -> Self {
        Self {
            left: self.left || other.left,
            right: self.right || other.right,
            jump: self.jump || other.jump,
            up: self.up || other.up,
            down: self.down || other.down,
            action: self.action || other.action,
        }
    }
}

fn take_game_input(ctx: &Context) -> GameKeys {
    ctx.input(|input| {
        let up = input.key_down(Key::W) || input.key_down(Key::ArrowUp);
        GameKeys {
            left: input.key_down(Key::A) || input.key_down(Key::ArrowLeft),
            right: input.key_down(Key::D) || input.key_down(Key::ArrowRight),
            jump: up || input.key_down(Key::Space),
            up,
            down: input.key_down(Key::S) || input.key_down(Key::ArrowDown),
            action: input.key_down(Key::Z) || input.key_down(Key::Enter),
        }
    })
}

#[derive(Default)]
struct TouchPad {
    fingers: std::collections::HashMap<u64, egui::Pos2>,
}

impl TouchPad {
    const SIZE: f32 = 76.0;
    const MARGIN: f32 = 18.0;

    fn buttons(canvas: egui::Rect, four_way: bool) -> Vec<(egui::Rect, egui::Vec2)> {
        let size = egui::vec2(Self::SIZE, Self::SIZE);
        let top = canvas.bottom() - Self::MARGIN - Self::SIZE;
        let jump = egui::Rect::from_min_size(
            egui::pos2(canvas.right() - Self::MARGIN - Self::SIZE, top),
            size,
        );
        if four_way {
            let cell = Self::SIZE * 0.78;
            let middle = egui::pos2(
                canvas.left() + Self::MARGIN + cell * 1.5,
                canvas.bottom() - Self::MARGIN - cell * 1.5,
            );
            let at = |dx: f32, dy: f32| {
                egui::Rect::from_center_size(
                    middle + egui::vec2(dx * cell, dy * cell),
                    egui::vec2(cell - 6.0, cell - 6.0),
                )
            };
            return vec![
                (at(-1.0, 0.0), egui::vec2(-1.0, 0.0)),
                (at(1.0, 0.0), egui::vec2(1.0, 0.0)),
                (jump, egui::vec2(0.0, -1.0)),
                (at(0.0, -1.0), egui::vec2(0.0, -1.0)),
                (at(0.0, 1.0), egui::vec2(0.0, 1.0)),
            ];
        }
        let left = egui::Rect::from_min_size(egui::pos2(canvas.left() + Self::MARGIN, top), size);
        let right = left.translate(egui::vec2(Self::SIZE + 12.0, 0.0));
        vec![
            (left, egui::vec2(-1.0, 0.0)),
            (right, egui::vec2(1.0, 0.0)),
            (jump, egui::vec2(0.0, -1.0)),
        ]
    }

    fn held(&mut self, ctx: &Context, canvas: egui::Rect, four_way: bool) -> GameKeys {
        ctx.input(|input| {
            for event in &input.events {
                if let egui::Event::Touch { id, phase, pos, .. } = event {
                    match phase {
                        egui::TouchPhase::Start | egui::TouchPhase::Move => {
                            self.fingers.insert(id.0, *pos);
                        }
                        egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                            self.fingers.remove(&id.0);
                        }
                    }
                }
            }
        });
        let held = Self::buttons(canvas, four_way)
            .into_iter()
            .map(|(rect, _)| self.fingers.values().any(|pos| rect.contains(*pos)))
            .collect::<Vec<_>>();
        let at = |index: usize| held.get(index).copied().unwrap_or(false);
        GameKeys {
            left: at(0),
            right: at(1),
            jump: at(2),
            action: at(2),
            up: at(3),
            down: at(4),
        }
    }

    fn paint(&self, painter: &egui::Painter, canvas: egui::Rect, four_way: bool) {
        for (rect, direction) in Self::buttons(canvas, four_way) {
            let down = self.fingers.values().any(|pos| rect.contains(*pos));
            painter.rect_filled(
                rect,
                14.0,
                Color32::from_white_alpha(if down { 90 } else { 36 }),
            );
            let center = rect.center();
            let side = egui::vec2(-direction.y, direction.x);
            let tip = center + direction * 16.0;
            let back = center - direction * 12.0;
            painter.add(egui::Shape::convex_polygon(
                vec![tip, back + side * 16.0, back - side * 16.0],
                Color32::from_white_alpha(200),
                egui::Stroke::NONE,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use q0s_format::v2;

    fn sample_v51_project() -> v2::ProjectV2 {
        let mut raster = q0s_format::pixels::RasterAsset::new(1);
        raster.put(
            q0s_format::pixels::PixelRect::new(0, 0, 4, 4),
            &[255; 4 * 4 * 4],
        );
        v2::ProjectV2 {
            meta: v2::ProjectMeta {
                name: "QirTest".into(),
                fps: 24,
                stage_width: 320,
                stage_height: 180,
                background_color: v2::Rgba {
                    r: 10,
                    g: 20,
                    b: 30,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![v2::Asset::Raster(raster)],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: [(
                v2::LayerKey::new(1, 1),
                v2::LayerMetadata {
                    raster: true,
                    fx: v2::LayerFx {
                        outline: Some(v2::Outline2d {
                            width: 1.5,
                            color: v2::Rgba {
                                r: 0,
                                g: 0,
                                b: 0,
                                a: 255,
                            },
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![v2::Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![v2::Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "Raster".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![v2::Placement {
                        pivot: None,
                        instance_id: 1,
                        frame: 0,
                        target: v2::Target::Asset(1),
                        transform: v2::Transform2D::IDENTITY,
                        tween: v2::Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        }
    }

    #[test]
    fn qir_loader_accepts_latest_v51_packed_q0s_and_q1s() {
        let project = sample_v51_project();
        let q0s = q0s_format::write_q0s_v2(&project).expect("write q0s");
        let player_q0s = load_qir_movie(&q0s).expect("load q0s v42 body v51");
        assert_eq!(player_q0s.format(), PlayerFormat::VectorV2);

        let q1s = v2::write_packed(&project).expect("write q1s");
        let player_q1s = load_qir_movie(&q1s).expect("load q1s v900 body v51");
        assert_eq!(player_q1s.format(), PlayerFormat::VectorV2);
    }

    #[test]
    fn qir_window_options_never_fall_back_to_player_icon() {
        let manifest = Manifest::default();
        let options = qir_window_options(&manifest, None, 4);
        assert!(options.viewport.icon.is_none());
    }

    #[test]
    fn qir_error_screen_contains_no_player_references() {
        let err = QirErrorInfo::from_bundle_error(&q0qir::Error::Damaged);
        assert!(!err.window_title().to_lowercase().contains("q0player"));
        assert!(!err.headline.to_lowercase().contains("q0player"));
        assert!(!err.summary.to_lowercase().contains("q0player"));
        assert!(!err.diagnostic_report().to_lowercase().contains("q0player"));
    }

    #[test]
    fn invalid_movie_transitions_qir_app_into_its_own_error_screen() {
        let mut manifest = Manifest::default();
        manifest.app.name = "Broken Game".into();
        let bundle = Bundle {
            manifest,
            icon_png: None,
            movie: b"not a valid movie".to_vec(),
        };
        let session = QirSession::new(bundle, Vec::new());
        let ctx = Context::default();
        let mut app = QirApp::running(session, &ctx);
        let QirState::Running(ref mut running) = app.state else {
            panic!("expected running state");
        };
        let movie = running.session.take_movie().expect("movie present");
        let err = running.open_movie(&ctx, &movie).unwrap_err();
        assert_eq!(err.app_name.as_deref(), Some("Broken Game"));
        assert!(err.headline.contains("Broken Game"));
        assert!(!err.diagnostic_report().to_lowercase().contains("q0player"));
    }
}
