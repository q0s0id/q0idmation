mod layers;
mod live;
mod objects;
#[cfg(any(feature = "native-ui", feature = "browser-gpu"))]
mod transport;
#[cfg(any(feature = "native-ui", feature = "qir-runtime"))]
pub mod ui;

/// What scripts read as `app.*` and `save.*` (q0.app). A QIR app fills it
/// from its manifest; a movie opened in the player from its file name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppGlobals {
    pub name: String,
    pub id: String,
    pub version: String,
    pub author: String,
    /// Running as an app of its own, built by Q0Build.
    pub packaged: bool,
    pub debug: bool,
    /// The command line after the program, separated by spaces.
    pub args: String,
    pub saves: std::collections::BTreeMap<String, q0s_format::q0lang::runtime::RuntimeValue>,
}

/// `app.platform`.
pub const PLATFORM: &str = if cfg!(target_os = "android") {
    "android"
} else if cfg!(target_arch = "wasm32") {
    "web"
} else if cfg!(windows) {
    "windows"
} else if cfg!(target_os = "macos") {
    "macos"
} else {
    "linux"
};

#[cfg(target_arch = "wasm32")]
pub mod web;

#[cfg(all(target_arch = "wasm32", feature = "browser-gpu"))]
#[path = "ui/render.rs"]
mod browser_render;

pub use layers::WindowInfo;
pub use live::{LiveDraws, ParticleDraw};

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use q0s_format::q0lang::runtime::{
    LayerRef, Runtime, RuntimeAction, RuntimeDiagnostic, RuntimeValue, TimelineTarget,
    WindowCommand,
};
use q0s_format::rig::{RigControlOverride, RigRuntimeOverrides};
use q0s_format::runtime_scene::RuntimeSceneState;
use q0s_format::v2::{Asset, ProjectDependencyKind, ProjectDependencySource, ProjectV2};
use q0s_format::{is_q0s_v2, parse_q0s, parse_q0s_v2, Bitmap, Error, Movie, Placement};
use q0video::q0v::{Q0vFile, Q0vSpec, MAGIC as Q0V_MAGIC};

#[derive(Debug)]
pub enum PlayerLoadError {
    Io(std::io::Error),
    Parse(Error),
    Media(String),
    TooLarge { size: u64, max: u64 },
}

impl std::fmt::Display for PlayerLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "failed to read file: {}", err),
            Self::Parse(err) => write!(f, "failed to parse q0s: {}", err),
            Self::Media(err) => write!(f, "failed to parse q0v: {err}"),
            Self::TooLarge { size, max } => {
                write!(f, "q0s file is too large ({size} bytes; limit is {max})")
            }
        }
    }
}

impl std::error::Error for PlayerLoadError {}

impl From<std::io::Error> for PlayerLoadError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<Error> for PlayerLoadError {
    fn from(value: Error) -> Self {
        Self::Parse(value)
    }
}

/// Internal state kept per-format. v1 walks pre-baked bitmap placements
/// per frame; v2 holds the full vector project and rasterises each frame
/// on demand using the shared software rasteriser.
enum Inner {
    V1 {
        movie: Movie,
        frame_index: usize,
    },
    V2 {
        project: Arc<ProjectV2>,
        entry_q0rg_id: u16,
        frame_count: u16,
        fps: u16,
        frame_index: u16,
    },
    Q0v {
        media: Arc<Q0vFile>,
        frame_index: u32,
    },
}

/// Refuse unexpectedly large movies before allocating a matching buffer.
pub const MAX_Q0S_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const PLAYER_AUDIO_SAMPLE_RATE: u32 = 48_000;
pub(crate) const PLAYER_AUDIO_CHANNELS: u16 = 2;
const MAX_FRAME_SCRIPT_TRANSITIONS: usize = 64;

#[derive(Debug, Clone, Copy, Default)]
struct PlayerInputState {
    left: bool,
    right: bool,
    jump: bool,
    jump_pressed: bool,
    up: bool,
    down: bool,
    action: bool,
    action_pressed: bool,
}

#[derive(Clone)]
pub(crate) struct PlayerAudioClip {
    pub(crate) start_sample_frame: u64,
    pub(crate) end_sample_frame: u64,
    pub(crate) media: Arc<Q0vFile>,
    pub(crate) gain: f32,
    pub(crate) source_offset_samples: u64,
    pub(crate) pan: f32,
    pub(crate) fade_in_ms: u32,
    pub(crate) fade_out_ms: u32,
}

#[derive(Clone)]
pub(crate) struct PlayerAudioTimeline {
    pub(crate) clips: Vec<PlayerAudioClip>,
    pub(crate) total_sample_frames: u64,
    pub(crate) start_sample_frame: u64,
}

pub struct Player {
    inner: Inner,
    q0lang: Option<Runtime>,
    initial_script_diagnostics: Vec<RuntimeDiagnostic>,
    rig_runtime_overrides: RigRuntimeOverrides,
    scene_runtime: RuntimeSceneState,
    synced_instance_positions: HashMap<q0s_format::v2::InstanceKey, (f64, f64)>,
    /// Physics and particles q0lang runs while the movie plays.
    live: live::Live,
    runtime_bounds_cache: Option<(Arc<ProjectV2>, q0s_format::raster::RuntimeBoundsCache)>,
    object_index: Option<(Arc<ProjectV2>, objects::ObjectIndex)>,
    /// Outlines of the movie's artwork, for q0.layer's questions.
    collision: Option<(Arc<ProjectV2>, q0s_format::collide::CollisionCache)>,
    /// Layers that stop an instance: `q0layer.solid! layer, instance`.
    solids: Vec<(LayerRef, String)>,
    /// What scripts asked of the window, for the app to pick up.
    window_requests: Vec<WindowCommand>,
    /// Who the app is and what it saved: `app.*` and `save.*`.
    app: AppGlobals,
    window: WindowInfo,
    /// The movie's scripts read `input.up` or `input.down`: touch screens
    /// show a four-way pad.
    four_way: bool,
    objects: objects::ObjectWorld,
    scene_library: HashMap<String, Arc<ProjectV2>>,
    active_scene_alias: Option<String>,
    document_scene_sequence: Vec<u16>,
    scene_generation: u64,
    /// Bumped whenever the timeline jumps non-sequentially (script `gorun!`/
    /// `gostop!`/`rootrun!`/`rootstop!`, seek, loop wrap, scene switch) so the
    /// audio sink immediately resyncs to the new frame.
    audio_sync_generation: u64,
    input: PlayerInputState,
    audio_timeline: Option<PlayerAudioTimeline>,
    playing: bool,
    loop_enabled: bool,
    accumulator_sec: f32,
    /// Number of dispatched frame-entry events. Used during runtime init to
    /// avoid firing the destination frame twice after an entry-script goto.
    frame_script_entries: u64,
}

/// Which player-format kind a `Player` was loaded from. Public so the UI
/// can show "Vector v2" vs. "Bitmap v1" badges in the file-info panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerFormat {
    BitmapV1,
    VectorV2,
    Q0v,
}

#[derive(Debug, Clone)]
pub struct Q0vAudioData {
    pub channels: u16,
    pub sample_rate: u32,
    pub samples: Vec<f32>,
    pub start_interleaved: usize,
}

fn source_duration_at_player_rate(media: &Q0vFile) -> u64 {
    media
        .audio_samples_per_channel
        .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
        .div_ceil(u64::from(media.spec.audio_sample_rate.max(1)))
}

fn build_q0v_audio_timeline(media: Arc<Q0vFile>) -> Option<PlayerAudioTimeline> {
    if !media.spec.audio || media.spec.audio_channels == 0 || media.spec.audio_sample_rate == 0 {
        return None;
    }
    media.audio_pcm_le_bytes().ok()?;
    let total_sample_frames = u64::from(media.spec.timeline_frames.max(1))
        .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
        .div_ceil(u64::from(media.spec.fps.max(1)))
        .max(1);
    let end_sample_frame = source_duration_at_player_rate(&media).min(total_sample_frames);
    (end_sample_frame > 0).then(|| PlayerAudioTimeline {
        clips: vec![PlayerAudioClip {
            start_sample_frame: 0,
            end_sample_frame,
            media,
            gain: 1.0,
            source_offset_samples: 0,
            pan: 0.0,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }],
        total_sample_frames,
        start_sample_frame: 0,
    })
}

fn build_project_audio_timeline(project: &ProjectV2) -> Option<PlayerAudioTimeline> {
    let q0rg_id = project.meta.entry_q0rg_id;
    let q0rg = project.q0rgs.iter().find(|q0rg| q0rg.q0rg_id == q0rg_id)?;
    let host_fps = u64::from(project.meta.fps.max(1));
    let total_sample_frames = u64::from(q0rg.frame_count.max(1))
        .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
        .div_ceil(host_fps)
        .max(1);
    let mut parsed_by_asset: HashMap<u16, Arc<Q0vFile>> = HashMap::new();
    let mut clips = Vec::new();

    for clip in project
        .audio_clips
        .iter()
        .filter(|clip| clip.q0rg_id == q0rg_id && !clip.muted && clip.gain > 0.0)
    {
        let media = if let Some(media) = parsed_by_asset.get(&clip.asset_id) {
            Arc::clone(media)
        } else {
            let asset = project
                .assets
                .iter()
                .find(|asset| asset.id() == clip.asset_id)?;
            let Asset::Q0v(asset) = asset else {
                continue;
            };
            let parsed = Arc::new(Q0vFile::parse_shared(Arc::clone(&asset.bytes)).ok()?);
            parsed.audio_pcm_le_bytes().ok()?;
            parsed_by_asset.insert(clip.asset_id, Arc::clone(&parsed));
            parsed
        };
        if !media.spec.audio || media.spec.video {
            continue;
        }
        let start_sample_frame = u64::from(clip.start_frame)
            .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
            / host_fps;
        let boundary_frame = q0s_format::v2::audio_clip_end_frame(project, *clip)?;
        let boundary_sample_frame = u64::from(boundary_frame)
            .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
            / host_fps;
        let end_sample_frame = start_sample_frame
            .saturating_add(
                source_duration_at_player_rate(&media).saturating_sub(clip.source_offset_samples),
            )
            .min(boundary_sample_frame)
            .min(total_sample_frames);
        if end_sample_frame > start_sample_frame {
            clips.push(PlayerAudioClip {
                start_sample_frame,
                end_sample_frame,
                media,
                gain: clip.gain.clamp(0.0, 4.0),
                source_offset_samples: clip.source_offset_samples,
                pan: clip.pan,
                fade_in_ms: clip.fade_in_ms,
                fade_out_ms: clip.fade_out_ms,
            });
        }
    }

    (!clips.is_empty()).then_some(PlayerAudioTimeline {
        clips,
        total_sample_frames,
        start_sample_frame: 0,
    })
}

pub(crate) fn sample_audio_timeline(
    timeline: &PlayerAudioTimeline,
    sample_frame: u64,
    output_channel: u16,
) -> f32 {
    let mut mixed = 0.0_f32;
    for clip in &timeline.clips {
        if sample_frame < clip.start_sample_frame || sample_frame >= clip.end_sample_frame {
            continue;
        }
        let media = &clip.media;
        let channels = usize::from(media.spec.audio_channels);
        let source_rate = u64::from(media.spec.audio_sample_rate.max(1));
        if channels == 0 {
            continue;
        }
        let Ok(pcm) = media.audio_pcm_le_bytes() else {
            continue;
        };
        let source_frames = pcm.len() / 2 / channels;
        if source_frames == 0 {
            continue;
        }
        let local_output_frame = sample_frame - clip.start_sample_frame;
        let source_numerator = local_output_frame
            .saturating_add(clip.source_offset_samples)
            .saturating_mul(source_rate);
        let source_index = (source_numerator / u64::from(PLAYER_AUDIO_SAMPLE_RATE)) as usize;
        let next_index = source_index.saturating_add(1).min(source_frames - 1);
        let fraction = (source_numerator % u64::from(PLAYER_AUDIO_SAMPLE_RATE)) as f32
            / PLAYER_AUDIO_SAMPLE_RATE as f32;
        let source_channel = if channels == 1 {
            0
        } else {
            usize::from(output_channel).min(channels - 1)
        };
        let read = |frame: usize| {
            let index = (frame.min(source_frames - 1) * channels + source_channel) * 2;
            i16::from_le_bytes([pcm[index], pcm[index + 1]]) as f32 / 32768.0
        };
        let a = read(source_index);
        let b = read(next_index);
        let settings = q0s_format::v2::AudioClip {
            gain: clip.gain,
            pan: clip.pan,
            fade_in_ms: clip.fade_in_ms,
            fade_out_ms: clip.fade_out_ms,
            ..Default::default()
        };
        let gain = q0s_format::v2::audio_clip_channel_gain(
            settings,
            local_output_frame,
            clip.end_sample_frame - clip.start_sample_frame,
            PLAYER_AUDIO_SAMPLE_RATE,
            output_channel,
        );
        mixed += (a + (b - a) * fraction) * gain;
    }
    mixed.clamp(-1.0, 1.0)
}

/// Whether any script of `project` reads `input.up` or `input.down`.
fn reads_four_way(project: &ProjectV2) -> bool {
    let reads = |source: &str| source.contains("input.up") || source.contains("input.down");
    project.q0rgs.iter().any(|q0rg| reads(&q0rg.script))
        || project
            .runtime
            .frame_scripts
            .iter()
            .any(|script| reads(&script.source))
        || project.runtime.project_graph.nodes.iter().any(|node| {
            node.kind == ProjectDependencyKind::Q0lang
                && matches!(&node.source, ProjectDependencySource::Embedded(bytes)
                    if reads(&String::from_utf8_lossy(bytes)))
        })
}

fn build_bundled_scene_library(
    project: &ProjectV2,
    diagnostics: &mut Vec<RuntimeDiagnostic>,
) -> HashMap<String, Arc<ProjectV2>> {
    let mut scenes = HashMap::new();
    for node in
        project.runtime.project_graph.nodes.iter().filter(|node| {
            node.parent_node_id.is_none() && node.kind == ProjectDependencyKind::Movie
        })
    {
        match &node.source {
            ProjectDependencySource::Embedded(bytes) => match parse_q0s_v2(bytes)
                .and_then(|mut scene| {
                    q0s_format::v2::assign_missing_instance_ids(&mut scene)?;
                    Ok(scene)
                }) {
                Ok(scene) => {
                    scenes.insert(node.alias.clone(), Arc::new(scene));
                }
                Err(error) => diagnostics.push(RuntimeDiagnostic {
                    line: 0,
                    message: format!(
                        "bundled movie dependency `{}` cannot be loaded as a scene: {error}",
                        node.alias
                    ),
                }),
            },
            ProjectDependencySource::External(path) => diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!(
                    "external movie dependency `{}` ({path}) cannot be scene-switched by q0player; export a bundled q0s",
                    node.alias
                ),
            }),
        }
    }
    scenes
}

impl Player {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, PlayerLoadError> {
        let mut file = File::open(path.as_ref())?;
        let size = file.metadata()?.len();
        if size > MAX_Q0S_FILE_BYTES {
            return Err(PlayerLoadError::TooLarge {
                size,
                max: MAX_Q0S_FILE_BYTES,
            });
        }

        let mut bytes = Vec::with_capacity(size as usize);
        file.by_ref()
            .take(MAX_Q0S_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_Q0S_FILE_BYTES {
            return Err(PlayerLoadError::TooLarge {
                size: bytes.len() as u64,
                max: MAX_Q0S_FILE_BYTES,
            });
        }
        if bytes.starts_with(&Q0V_MAGIC) {
            Self::from_q0v_bytes(bytes)
        } else {
            Self::from_bytes(&bytes).map_err(Into::into)
        }
    }

    pub fn from_q0v_bytes(bytes: Vec<u8>) -> Result<Self, PlayerLoadError> {
        let media = Arc::new(Q0vFile::parse(bytes).map_err(PlayerLoadError::Media)?);
        let audio_timeline = build_q0v_audio_timeline(Arc::clone(&media));
        Ok(Self {
            inner: Inner::Q0v {
                media,
                frame_index: 0,
            },
            q0lang: None,
            initial_script_diagnostics: Vec::new(),
            rig_runtime_overrides: RigRuntimeOverrides::new(),
            scene_runtime: RuntimeSceneState::new(),
            synced_instance_positions: HashMap::new(),
            live: Default::default(),
            runtime_bounds_cache: None,
            object_index: None,
            collision: None,
            solids: Vec::new(),
            window_requests: Vec::new(),
            app: AppGlobals::default(),
            window: WindowInfo::default(),
            four_way: false,
            objects: objects::ObjectWorld::default(),
            scene_library: HashMap::new(),
            active_scene_alias: None,
            document_scene_sequence: Vec::new(),
            scene_generation: 0,
            audio_sync_generation: 0,
            input: PlayerInputState::default(),
            audio_timeline,
            playing: true,
            loop_enabled: true,
            accumulator_sec: 0.0,
            frame_script_entries: 0,
        })
    }

    /// Auto-detect format: vector v2 (Q0S magic + version 2) takes
    /// precedence; if the magic byte still says Q0S but the version is 1
    /// we fall through to the legacy bitmap loader.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if is_q0s_v2(bytes) {
            let project = parse_q0s_v2(bytes)?;
            Self::from_project_v2(project)
        } else {
            let movie = parse_q0s(bytes)?;
            Ok(Self {
                inner: Inner::V1 {
                    movie,
                    frame_index: 0,
                },
                q0lang: None,
                initial_script_diagnostics: Vec::new(),
                rig_runtime_overrides: RigRuntimeOverrides::new(),
                scene_runtime: RuntimeSceneState::new(),
                synced_instance_positions: HashMap::new(),
                live: Default::default(),
                runtime_bounds_cache: None,
                object_index: None,
                collision: None,
                solids: Vec::new(),
                window_requests: Vec::new(),
                app: AppGlobals::default(),
                window: WindowInfo::default(),
                four_way: false,
                objects: objects::ObjectWorld::default(),
                scene_library: HashMap::new(),
                active_scene_alias: None,
                document_scene_sequence: Vec::new(),
                scene_generation: 0,
                audio_sync_generation: 0,
                input: PlayerInputState::default(),
                audio_timeline: None,
                playing: true,
                loop_enabled: true,
                accumulator_sec: 0.0,
                frame_script_entries: 0,
            })
        }
    }

    /// Build a live player directly from a parsed `ProjectV2` (loaded from
    /// either `.q0s` v2+ or `.q1s` v2+).
    pub fn from_project_v2(mut project: ProjectV2) -> Result<Self, Error> {
        // Placements without an identity would all share one runtime
        // state per timeline, and every nested q0rg would then show the
        // frame of whichever was updated last.
        q0s_format::v2::assign_missing_instance_ids(&mut project)?;
        let entry_q0rg_id = project.meta.entry_q0rg_id;
        let q = project
            .q0rgs
            .iter()
            .find(|q| q.q0rg_id == entry_q0rg_id)
            .ok_or(Error::Validation("entry q0rg missing"))?;
        let frame_count = q.frame_count.max(1);
        let entry_script = q.script.clone();
        let fps = project.meta.fps.max(1);
        let startup_q0lang = project
            .runtime
            .project_graph
            .nodes
            .iter()
            .filter(|node| {
                node.parent_node_id.is_none() && node.kind == ProjectDependencyKind::Q0lang
            })
            .map(|node| (node.node_id, node.alias.clone(), node.source.clone()))
            .collect::<Vec<_>>();
        let audio_timeline = build_project_audio_timeline(&project);
        let mut initial_script_diagnostics = Vec::new();
        let scene_library = build_bundled_scene_library(&project, &mut initial_script_diagnostics);
        let inner = Inner::V2 {
            project: Arc::new(project),
            entry_q0rg_id,
            frame_count,
            fps,
            frame_index: 0,
        };
        let mut player = Self {
            inner,
            q0lang: Some(Runtime::new()),
            initial_script_diagnostics,
            rig_runtime_overrides: RigRuntimeOverrides::new(),
            scene_runtime: RuntimeSceneState::new(),
            synced_instance_positions: HashMap::new(),
            live: Default::default(),
            runtime_bounds_cache: None,
            object_index: None,
            collision: None,
            solids: Vec::new(),
            window_requests: Vec::new(),
            app: AppGlobals::default(),
            window: WindowInfo::default(),
            four_way: false,
            objects: objects::ObjectWorld::default(),
            scene_library,
            active_scene_alias: None,
            document_scene_sequence: Vec::new(),
            scene_generation: 0,
            audio_sync_generation: 0,
            input: PlayerInputState::default(),
            audio_timeline,
            playing: true,
            loop_enabled: true,
            accumulator_sec: 0.0,
            frame_script_entries: 0,
        };
        player.four_way = player.project_v2().is_some_and(reads_four_way)
            || player
                .scene_library
                .values()
                .any(|scene| reads_four_way(scene));
        let mut transition_budget = MAX_FRAME_SCRIPT_TRANSITIONS;
        player.sync_q0lang_host_globals();
        let mut startup_q0lang = startup_q0lang;
        startup_q0lang.sort_by_key(|(node_id, _, _)| *node_id);
        for (_, alias, source) in startup_q0lang {
            match source {
                ProjectDependencySource::Embedded(bytes) => match String::from_utf8(bytes) {
                    Ok(source) => {
                        player.run_q0lang_source_with_budget(&source, &mut transition_budget)
                    }
                    Err(_) => player.initial_script_diagnostics.push(RuntimeDiagnostic {
                        line: 0,
                        message: format!("embedded q0lang dependency `{alias}` is not valid utf-8"),
                    }),
                },
                ProjectDependencySource::External(path) => {
                    player.initial_script_diagnostics.push(RuntimeDiagnostic {
                        line: 0,
                        message: format!(
                            "external q0lang dependency `{alias}` ({path}) is not executed; bundle it into the project"
                        ),
                    });
                }
            }
        }
        let entries_before_init = player.frame_script_entries;
        player.run_q0lang_source_with_budget(&entry_script, &mut transition_budget);
        if player.frame_script_entries == entries_before_init {
            player.run_current_frame_scripts(&mut transition_budget);
        }
        player.update_objects(false);
        Ok(player)
    }

    pub fn format(&self) -> PlayerFormat {
        match self.inner {
            Inner::V1 { .. } => PlayerFormat::BitmapV1,
            Inner::V2 { .. } => PlayerFormat::VectorV2,
            Inner::Q0v { .. } => PlayerFormat::Q0v,
        }
    }

    /// Vector-format access — returns `Some(&ProjectV2)` if this is a v2
    /// player, `None` for v1. UI uses this for vector-aware file info.
    pub fn project_v2(&self) -> Option<&ProjectV2> {
        match &self.inner {
            Inner::V2 { project, .. } => Some(project.as_ref()),
            _ => None,
        }
    }

    pub fn active_scene_alias(&self) -> Option<&str> {
        self.active_scene_alias.as_deref()
    }

    pub fn scene_generation(&self) -> u64 {
        self.scene_generation
    }

    pub fn rig_runtime_overrides(&self) -> &RigRuntimeOverrides {
        &self.rig_runtime_overrides
    }

    pub fn scene_runtime(&self) -> &RuntimeSceneState {
        &self.scene_runtime
    }

    /// Liquids and particles that live physics and emitters draw over the
    /// movie this frame.
    pub fn live_draws(&self) -> LiveDraws {
        match &self.inner {
            Inner::V2 {
                project,
                frame_index,
                ..
            } => self
                .live
                .draws_for_scene(project, *frame_index, &self.scene_runtime),
            _ => LiveDraws::default(),
        }
    }

    /// Whether live physics or particles still move, so the window keeps
    /// drawing even with the timeline paused.
    pub fn has_live_effects(&self) -> bool {
        self.live.is_active()
    }

    /// One movie frame of live physics and particles.
    fn step_live(&mut self) {
        let Inner::V2 {
            project,
            entry_q0rg_id,
            frame_index,
            ..
        } = &self.inner
        else {
            return;
        };
        let (project, q0rg_id, frame) = (Arc::clone(project), *entry_q0rg_id, *frame_index);
        if let Err(message) = self
            .live
            .step(&project, q0rg_id, frame, &mut self.scene_runtime)
        {
            self.initial_script_diagnostics
                .push(RuntimeDiagnostic { line: 0, message });
        }
    }

    fn apply_live_action(&mut self, action: &RuntimeAction) {
        let Inner::V2 {
            project,
            entry_q0rg_id,
            frame_index,
            ..
        } = &self.inner
        else {
            return;
        };
        let (project, q0rg_id, frame) = (Arc::clone(project), *entry_q0rg_id, *frame_index);
        let result = match action {
            RuntimeAction::Physics(command) => {
                self.live
                    .physics(command, &project, q0rg_id, frame, &mut self.scene_runtime)
            }
            RuntimeAction::Particles(command) => {
                self.live
                    .particles(command, &project, q0rg_id, frame, &self.scene_runtime)
            }
            RuntimeAction::Light(command) => {
                live::light(command, &project, q0rg_id, &mut self.scene_runtime)
            }
            _ => Ok(()),
        };
        if let Err(message) = result {
            self.initial_script_diagnostics
                .push(RuntimeDiagnostic { line: 0, message });
        }
    }

    pub fn set_input_state(&mut self, left: bool, right: bool, jump: bool) {
        if jump && !self.input.jump {
            self.input.jump_pressed = true;
        }
        self.input.left = left;
        self.input.right = right;
        self.input.jump = jump;
    }

    /// Up, down and the action key (`input.up`, `input.down`,
    /// `input.action`), beside what `set_input_state` sets.
    pub fn set_more_input(&mut self, up: bool, down: bool, action: bool) {
        if action && !self.input.action {
            self.input.action_pressed = true;
        }
        self.input.up = up;
        self.input.down = down;
        self.input.action = action;
    }

    /// Whether the scripts steer in four directions, so a touch screen
    /// needs up and down buttons too.
    pub fn uses_four_way_input(&self) -> bool {
        self.four_way
    }

    pub fn uses_game_input(&self) -> bool {
        self.q0lang
            .as_ref()
            .is_some_and(|runtime| runtime.imported_libraries.contains("q0.input"))
    }

    /// Whether the movie runs q0lang. Like a Flash game, it then decides
    /// where it goes itself, and the player shows no timeline to seek.
    pub fn is_game(&self) -> bool {
        let Some(project) = self.project_v2() else {
            return false;
        };
        project
            .q0rgs
            .iter()
            .any(|q0rg| !q0rg.script.trim().is_empty())
            || project
                .runtime
                .frame_scripts
                .iter()
                .any(|script| !script.source.trim().is_empty())
            || project
                .runtime
                .project_graph
                .nodes
                .iter()
                .any(|node| node.kind == ProjectDependencyKind::Q0lang)
    }

    pub fn uses_mouse_events(&self) -> bool {
        self.q0lang
            .as_ref()
            .is_some_and(|runtime| runtime.imported_libraries.contains("q0.mouse"))
            || self.has_autonomous_objects()
    }

    pub fn script_value(&self, name: &str) -> Option<&RuntimeValue> {
        self.q0lang.as_ref()?.vars.get(name)
    }

    pub fn listens_for_keys(&self) -> bool {
        self.q0lang.as_ref().is_some_and(|r| {
            r.listeners.contains_key("key.down") || r.listeners.contains_key("key.up")
        })
    }

    pub fn set_modifiers(&mut self, shift: bool, ctrl: bool, alt: bool) {
        if let Some(runtime) = self.q0lang.as_mut() {
            for (key, value) in [
                ("input.shift", shift),
                ("input.ctrl", ctrl),
                ("input.alt", alt),
            ] {
                runtime.vars.insert(key.into(), RuntimeValue::Bool(value));
            }
        }
    }

    pub fn dispatch_key_event(&mut self, key: &str, pressed: bool) {
        let event = if pressed { "key.down" } else { "key.up" };
        if self
            .q0lang
            .as_ref()
            .is_some_and(|r| r.listeners.contains_key(event))
        {
            self.sync_q0lang_host_globals();
            self.dispatch_stage_event(event, &[RuntimeValue::String(key.to_ascii_lowercase())]);
        }
    }

    /// Feed a stage-space pointer event into q0lang. Mouse coordinates are
    /// exposed through `mouse.*` globals; every mouse handler receives one
    /// `target` argument (`"stage"` for the root runtime, object name for
    /// object-local runtimes).
    pub fn dispatch_pointer_event(
        &mut self,
        event: &str,
        x: f32,
        y: f32,
        inside: bool,
        wheel_x: f32,
        wheel_y: f32,
    ) {
        if !matches!(self.inner, Inner::V2 { .. }) {
            return;
        }
        self.sync_q0lang_host_globals();
        let stage_args = [RuntimeValue::String("stage".into())];
        if let Some(runtime) = self.q0lang.as_mut() {
            runtime
                .vars
                .insert("mouse.x".into(), RuntimeValue::Number(f64::from(x)));
            runtime
                .vars
                .insert("mouse.y".into(), RuntimeValue::Number(f64::from(y)));
            runtime
                .vars
                .insert("mouse.inside".into(), RuntimeValue::Bool(inside));
            runtime.vars.insert(
                "mouse.wheel_x".into(),
                RuntimeValue::Number(f64::from(wheel_x)),
            );
            runtime.vars.insert(
                "mouse.wheel_y".into(),
                RuntimeValue::Number(f64::from(wheel_y)),
            );
        }
        self.dispatch_stage_event(event, &stage_args);
        self.dispatch_object_pointer(event, &stage_args);
    }

    fn dispatch_stage_event(&mut self, event: &str, args: &[RuntimeValue]) {
        let report = self.script_parts().map(|(runtime, mut host)| {
            runtime.dispatch_event_with_host(
                event,
                args,
                objects::OBJECT_INSTRUCTION_BUDGET,
                &mut host,
            )
        });
        if let Some(report) = report {
            let available = objects::MAX_RUNTIME_DIAGNOSTICS
                .saturating_sub(self.initial_script_diagnostics.len());
            self.initial_script_diagnostics
                .extend(report.diagnostics.into_iter().take(available));
            self.apply_q0lang_scene_writes();
            let mut transition_budget = MAX_FRAME_SCRIPT_TRANSITIONS;
            self.apply_q0lang_actions_with_budget(&report.actions, &mut transition_budget);
        }
    }

    /// `listen time.tick handler`: the movie's own handlers, once a tick,
    /// whatever frame the timeline shows.
    /// Key presses (`input.jump_pressed`) last until the tick's scripts and
    /// handlers have all run.
    fn dispatch_tick(&mut self, transition_budget: &mut usize) {
        if !self
            .q0lang
            .as_ref()
            .is_some_and(|runtime| runtime.listeners.contains_key("time.tick"))
        {
            self.input.jump_pressed = false;
            self.input.action_pressed = false;
            return;
        }
        self.sync_q0lang_host_globals();
        let args = [RuntimeValue::String("stage".into())];
        let report = self.script_parts().map(|(runtime, mut host)| {
            runtime.dispatch_event_with_host(
                "time.tick",
                &args,
                q0s_format::q0lang::runtime::DEFAULT_INSTRUCTION_BUDGET,
                &mut host,
            )
        });
        if let Some(report) = report {
            let available = objects::MAX_RUNTIME_DIAGNOSTICS
                .saturating_sub(self.initial_script_diagnostics.len());
            self.initial_script_diagnostics
                .extend(report.diagnostics.into_iter().take(available));
            self.apply_q0lang_scene_writes();
            self.sync_q0lang_host_globals();
            self.apply_q0lang_actions_with_budget(&report.actions, transition_budget);
        }
        self.input.jump_pressed = false;
        self.input.action_pressed = false;
    }

    pub fn runtime_instance_metrics(
        &self,
        runtime_name: &str,
    ) -> Option<q0s_format::raster::RuntimeInstanceMetrics> {
        let (project, owner, frame) = match &self.inner {
            Inner::V2 {
                project,
                entry_q0rg_id,
                frame_index,
                ..
            } => (project.as_ref(), *entry_q0rg_id, *frame_index),
            _ => return None,
        };
        let key = project
            .runtime
            .instance_names
            .iter()
            .find_map(|(key, name)| {
                (name == runtime_name && key.q0rg_id == owner).then_some(*key)
            })?;
        q0s_format::raster::runtime_instance_metrics(
            project,
            owner,
            frame,
            key.instance_id,
            &self.scene_runtime,
        )
    }

    /// Diagnostics produced while executing the entry q0lang script.
    /// They are warnings: valid movie content still opens and plays.
    pub fn initial_script_diagnostics(&self) -> &[RuntimeDiagnostic] {
        &self.initial_script_diagnostics
    }

    /// A compact status-line summary suitable for the GUI and bug reports.
    pub fn initial_script_warning(&self) -> Option<String> {
        let first = self.initial_script_diagnostics.first()?;
        let message: String = first.message.chars().take(120).collect();
        let location = if first.line > 0 {
            format!("line {}: ", first.line)
        } else {
            String::new()
        };
        let remaining = self.initial_script_diagnostics.len().saturating_sub(1);
        let suffix = if remaining == 0 {
            String::new()
        } else {
            format!(" (+{remaining} more)")
        };
        Some(format!("script warning: {location}{message}{suffix}"))
    }

    /// Bitmap-format access - `None` for v2. Kept for file-info parity.
    pub fn movie_v1(&self) -> Option<&Movie> {
        match &self.inner {
            Inner::V1 { movie, .. } => Some(movie),
            _ => None,
        }
    }

    pub fn q0v_spec(&self) -> Option<Q0vSpec> {
        match &self.inner {
            Inner::Q0v { media, .. } => Some(media.spec),
            _ => None,
        }
    }

    /// Decode the current q0v frame at its native dimensions. The GUI uploads
    /// this directly and lets the GPU do one linear-filtered aspect-fit; it
    /// must not pre-scale the frame on the CPU and then scale it a second time.
    pub fn q0v_current_frame_rgba(&self) -> Option<(Q0vSpec, Vec<u8>)> {
        let Inner::Q0v { media, frame_index } = &self.inner else {
            return None;
        };
        if !media.spec.video {
            return None;
        }
        let rgba = media.decode_frame_rgba(*frame_index as usize).ok()?;
        Some((media.spec, rgba))
    }

    /// Decode the current q0v frame directly into sRGB-premultiplied RGBA
    /// bytes matching `egui::Color32::from_rgba_unmultiplied` bit-for-bit.
    pub fn q0v_current_frame_premul_rgba(&self) -> Option<(Q0vSpec, Vec<u8>)> {
        let Inner::Q0v { media, frame_index } = &self.inner else {
            return None;
        };
        if !media.spec.video {
            return None;
        }
        let premul = media.decode_frame_premul_rgba(*frame_index as usize).ok()?;
        Some((media.spec, premul))
    }

    pub fn q0v_audio_data(&self) -> Option<Q0vAudioData> {
        let Inner::Q0v { media, frame_index } = &self.inner else {
            return None;
        };
        if !media.spec.audio {
            return None;
        }
        let channels = media.spec.audio_channels;
        let sample_rate = media.spec.audio_sample_rate;
        let pcm = media.audio_pcm_le_bytes().ok()?;
        let start_per_channel = u64::from(*frame_index).saturating_mul(u64::from(sample_rate))
            / u64::from(media.spec.fps.max(1));
        let start_interleaved = start_per_channel
            .saturating_mul(u64::from(channels))
            .min(pcm.len() as u64 / 2) as usize;
        let samples = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|raw| i16::from_le_bytes([raw[0], raw[1]]) as f32 / 32768.0)
            .collect();
        Some(Q0vAudioData {
            channels,
            sample_rate,
            samples,
            start_interleaved,
        })
    }

    pub(crate) fn has_audio_timeline(&self) -> bool {
        self.audio_timeline.is_some()
    }

    pub fn audio_sync_generation(&self) -> u64 {
        self.audio_sync_generation
    }

    pub fn is_hovering_clickable(&self) -> bool {
        self.objects.has_hovered_clickable()
    }

    pub(crate) fn audio_timeline(&self) -> Option<PlayerAudioTimeline> {
        let mut timeline = self.audio_timeline.clone()?;
        timeline.start_sample_frame = (self.current_frame() as u64)
            .saturating_mul(u64::from(PLAYER_AUDIO_SAMPLE_RATE))
            / u64::from(self.fps().max(1));
        timeline.start_sample_frame = timeline
            .start_sample_frame
            .min(timeline.total_sample_frames);
        Some(timeline)
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn set_playing(&mut self, value: bool) {
        self.playing = value;
    }

    pub fn toggle_play_pause(&mut self) {
        self.playing = !self.playing;
    }

    pub fn set_loop_enabled(&mut self, value: bool) {
        self.loop_enabled = value;
    }

    /// Preview document scenes in their authored order. Normal movie playback
    /// retains its existing script-driven scene switching behavior.
    pub fn enable_document_scene_sequence(&mut self) {
        let Some(project) = self.project_v2() else {
            return;
        };
        self.document_scene_sequence = project
            .scenes()
            .into_iter()
            .filter(|scene| project.q0rgs.iter().any(|q| q.q0rg_id == scene.q0rg_id))
            .map(|scene| scene.q0rg_id)
            .collect();
        if let Some(first) = self.document_scene_sequence.first().copied() {
            let current = self.project_v2().map(|project| project.meta.entry_q0rg_id);
            if current != Some(first) {
                self.select_document_scene(first);
            }
        }
    }

    fn select_document_scene(&mut self, root: u16) {
        let Inner::V2 {
            project,
            entry_q0rg_id,
            frame_count,
            frame_index,
            ..
        } = &mut self.inner
        else {
            return;
        };
        let Some(scene) = project.q0rgs.iter().find(|q| q.q0rg_id == root) else {
            return;
        };
        let script = scene.script.clone();
        *frame_count = scene.frame_count.max(1);
        *frame_index = 0;
        *entry_q0rg_id = root;
        // This is the player's private parsed snapshot. The editor's authored
        // project is never changed. Each scene plays with its own camera.
        Arc::make_mut(project).set_entry_scene(root);
        self.audio_timeline = build_project_audio_timeline(project);
        self.scene_runtime = RuntimeSceneState::new();
        self.objects = objects::ObjectWorld::default();
        self.rig_runtime_overrides.clear();
        self.input = PlayerInputState::default();
        self.active_scene_alias = None;
        self.scene_generation = self.scene_generation.wrapping_add(1);
        self.audio_sync_generation = self.audio_sync_generation.wrapping_add(1);
        let mut budget = MAX_FRAME_SCRIPT_TRANSITIONS;
        let entries = self.frame_script_entries;
        self.run_q0lang_source_with_budget(&script, &mut budget);
        if self.frame_script_entries == entries {
            self.run_current_frame_scripts(&mut budget);
        }
        self.update_objects(false);
    }

    pub fn is_loop_enabled(&self) -> bool {
        self.loop_enabled
    }

    pub fn current_frame(&self) -> usize {
        match self.inner {
            Inner::V1 { frame_index, .. } => frame_index,
            Inner::V2 { frame_index, .. } => usize::from(frame_index),
            Inner::Q0v { frame_index, .. } => frame_index as usize,
        }
    }

    pub fn seek_to_frame(&mut self, target_frame: usize) {
        let target = target_frame.min(self.total_frames().saturating_sub(1));
        self.set_frame_raw(target);
        self.audio_sync_generation = self.audio_sync_generation.wrapping_add(1);
        self.accumulator_sec = 0.0;
        if matches!(self.inner, Inner::V2 { .. }) {
            let mut transition_budget = MAX_FRAME_SCRIPT_TRANSITIONS;
            self.run_current_frame_scripts(&mut transition_budget);
            self.update_objects(false);
        }
    }

    fn set_frame_raw(&mut self, target: usize) {
        match &mut self.inner {
            Inner::V1 { frame_index, .. } => *frame_index = target,
            Inner::V2 { frame_index, .. } => *frame_index = target as u16,
            Inner::Q0v { frame_index, .. } => *frame_index = target as u32,
        }
    }

    pub fn total_frames(&self) -> usize {
        match &self.inner {
            Inner::V1 { movie, .. } => usize::from(movie.header.frame_count.max(1)),
            Inner::V2 { frame_count, .. } => usize::from(*frame_count),
            Inner::Q0v { media, .. } => media.spec.timeline_frames.max(1) as usize,
        }
    }

    pub fn fps(&self) -> u16 {
        match &self.inner {
            Inner::V1 { movie, .. } => movie.header.fps.max(1),
            Inner::V2 { fps, .. } => *fps,
            Inner::Q0v { media, .. } => media.spec.fps.clamp(1, u32::from(u16::MAX)) as u16,
        }
    }

    /// How long until the next fixed timeline step is due, or `None` when
    /// playback is idle. Used by the native player to pace repaints to the
    /// movie's frame rate instead of redrawing the same frame at 144+ Hz.
    pub fn time_until_next_frame(&self) -> Option<std::time::Duration> {
        let active = self.playing
            || self.uses_game_input()
            || self.objects.has_active_scripts()
            || self.live.is_active();
        if !active {
            return None;
        }
        let frame_time = 1.0_f32 / self.fps() as f32;
        let remaining = (frame_time - self.accumulator_sec).max(0.0);
        Some(std::time::Duration::from_secs_f32(remaining))
    }

    /// Runs the movie on by `delta_sec`, and says how many of its frames
    /// that took.
    pub fn tick(&mut self, delta_sec: f32) -> usize {
        let interactive_runtime = self.uses_game_input();
        if !self.playing
            && !interactive_runtime
            && !self.objects.has_active_scripts()
            && !self.live.is_active()
        {
            return 0;
        }
        // A suspended window must not replay minutes of scripts in one UI
        // update. NaN/inf deltas are also rejected before the fixed-step loop.
        if !delta_sec.is_finite() {
            return 0;
        }
        let frame_time = 1.0_f32 / self.fps() as f32;
        self.accumulator_sec += delta_sec.clamp(0.0, frame_time * 16.0);
        let mut transition_budget = MAX_FRAME_SCRIPT_TRANSITIONS;
        let mut steps = 0;
        while self.accumulator_sec >= frame_time && steps < 16 {
            steps += 1;
            self.accumulator_sec -= frame_time;
            self.step_live();

            // q0.input marks an interactive runtime. Its fixed-step game clock
            // is independent from timeline transport: pausing/end-of-timeline
            // freezes authored animation, not input/physics. The current frame's
            // script is therefore the game-tick script while that frame is held.
            if interactive_runtime {
                if self.playing && self.total_frames() > 1 {
                    self.advance_timeline_one_frame();
                }
                self.run_current_frame_scripts(&mut transition_budget);
                self.dispatch_tick(&mut transition_budget);
                self.update_objects(true);
                continue;
            }

            if !self.playing {
                self.update_objects(true);
                continue;
            }

            if self.advance_timeline_one_frame() {
                self.run_current_frame_scripts(&mut transition_budget);
                self.dispatch_tick(&mut transition_budget);
                self.update_objects(true);
                if !self.playing {
                    self.accumulator_sec = 0.0;
                    break;
                }
            } else if !self.playing {
                self.update_objects(true);
                self.accumulator_sec = 0.0;
                break;
            }
        }
        if steps == 16 {
            self.accumulator_sec = self.accumulator_sec.min(frame_time);
        }
        steps
    }

    /// Advance authored timeline transport by one fixed frame. Returns true
    /// when a v2 frame was entered and its frame script should run.
    fn advance_timeline_one_frame(&mut self) -> bool {
        let total = self.total_frames();
        if !self.document_scene_sequence.is_empty() && self.current_frame() + 1 >= total {
            let current = self.project_v2().map(|project| project.meta.entry_q0rg_id);
            let index = self
                .document_scene_sequence
                .iter()
                .position(|root| Some(*root) == current)
                .unwrap_or(0);
            let next = self
                .document_scene_sequence
                .get(index + 1)
                .copied()
                .or_else(|| self.loop_enabled.then(|| self.document_scene_sequence[0]));
            if let Some(root) = next {
                self.select_document_scene(root);
                // Scene entry already dispatched its first frame script.
                return false;
            }
            self.playing = false;
            return false;
        }
        let mut hit_end = false;
        let mut entered_v2_frame = false;
        match &mut self.inner {
            Inner::V1 { frame_index, .. } => {
                *frame_index += 1;
                if *frame_index >= total {
                    if self.loop_enabled {
                        *frame_index = 0;
                    } else {
                        *frame_index = total.saturating_sub(1);
                        hit_end = true;
                    }
                }
            }
            Inner::V2 { frame_index, .. } => {
                let next = frame_index.saturating_add(1);
                if usize::from(next) >= total {
                    if self.loop_enabled {
                        *frame_index = 0;
                        self.audio_sync_generation = self.audio_sync_generation.wrapping_add(1);
                        entered_v2_frame = true;
                    } else {
                        *frame_index = total.saturating_sub(1) as u16;
                        hit_end = true;
                    }
                } else {
                    *frame_index = next;
                    entered_v2_frame = true;
                }
            }
            Inner::Q0v { frame_index, .. } => {
                let next = frame_index.saturating_add(1);
                if next as usize >= total {
                    if self.loop_enabled {
                        *frame_index = 0;
                    } else {
                        *frame_index = total.saturating_sub(1) as u32;
                        hit_end = true;
                    }
                } else {
                    *frame_index = next;
                }
            }
        }
        if hit_end {
            self.playing = false;
        }
        entered_v2_frame
    }

    fn run_q0lang_source_with_budget(&mut self, source: &str, transition_budget: &mut usize) {
        self.sync_q0lang_host_globals();
        let report = match self.script_parts() {
            Some((runtime, mut host)) => runtime.execute_source_with_host(
                source,
                q0s_format::q0lang::runtime::DEFAULT_INSTRUCTION_BUDGET,
                &mut host,
            ),
            None => match self.q0lang.as_mut() {
                Some(runtime) => runtime.execute_source(source),
                None => return,
            },
        };
        self.initial_script_diagnostics.extend(report.diagnostics);
        self.apply_q0lang_scene_writes();
        self.sync_q0lang_host_globals();
        self.apply_q0lang_actions_with_budget(&report.actions, transition_budget);
    }

    fn run_current_frame_scripts(&mut self, transition_budget: &mut usize) {
        let (entry_q0rg_id, frame) = match &self.inner {
            Inner::V2 {
                entry_q0rg_id,
                frame_index,
                ..
            } => (*entry_q0rg_id, *frame_index),
            _ => return,
        };
        self.frame_script_entries = self.frame_script_entries.saturating_add(1);
        let mut scripts = self
            .project_v2()
            .into_iter()
            .flat_map(|project| project.runtime.frame_scripts.iter().enumerate())
            .filter(|(_, script)| script.q0rg_id == entry_q0rg_id && script.frame == frame)
            .map(|(insertion_order, script)| {
                (script.layer_id, insertion_order, script.source.clone())
            })
            .collect::<Vec<_>>();
        scripts.sort_by_key(|(layer_id, insertion_order, _)| (*layer_id, *insertion_order));
        for (_, _, source) in scripts {
            self.run_q0lang_source_with_budget(&source, transition_budget);
        }
    }

    fn ensure_runtime_bounds_cache(&mut self) {
        let Inner::V2 { project, .. } = &self.inner else {
            return;
        };
        if self
            .runtime_bounds_cache
            .as_ref()
            .is_none_or(|(source, _)| !Arc::ptr_eq(source, project))
        {
            self.runtime_bounds_cache = Some((
                Arc::clone(project),
                q0s_format::raster::RuntimeBoundsCache::new(project),
            ));
        }
    }

    fn sync_q0lang_host_globals(&mut self) {
        self.ensure_runtime_bounds_cache();
        let (stage_width, stage_height, owner, frame, names) = match &self.inner {
            Inner::V2 {
                project,
                entry_q0rg_id,
                frame_index,
                ..
            } => (
                f64::from(project.meta.stage_width),
                f64::from(project.meta.stage_height),
                *entry_q0rg_id,
                *frame_index,
                project
                    .runtime
                    .instance_names
                    .iter()
                    .filter(|(key, _)| key.q0rg_id == *entry_q0rg_id)
                    .map(|(key, name)| (*key, name.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => return,
        };
        let metrics = names
            .iter()
            .filter_map(|(key, name)| {
                self.project_v2().and_then(|project| {
                    q0s_format::raster::runtime_instance_metrics_with_cache(
                        project,
                        owner,
                        frame,
                        key.instance_id,
                        &self.scene_runtime,
                        &self.runtime_bounds_cache.as_ref()?.1,
                    )
                    .map(|metrics| (*key, name.clone(), metrics))
                })
            })
            .collect::<Vec<_>>();
        self.synced_instance_positions.clear();
        for (key, _, m) in &metrics {
            self.synced_instance_positions
                .insert(*key, (f64::from(m.x), f64::from(m.y)));
        }
        let fixed_dt = 1.0 / f64::from(self.fps().max(1));
        let window = self.window_globals();
        let app = self.app_globals();
        let (current_frame, total_frames) = (self.current_frame(), self.total_frames());
        let Some(runtime) = self.q0lang.as_mut() else {
            return;
        };
        // Flash's names for the root timeline, for converted movies: 1-based.
        runtime.vars.insert(
            "_currentframe".into(),
            RuntimeValue::Number(current_frame as f64 + 1.0),
        );
        runtime.vars.insert(
            "_totalframes".into(),
            RuntimeValue::Number(total_frames as f64),
        );
        for (name, value) in window {
            runtime.vars.insert(name.into(), value);
        }
        for (name, value) in app {
            runtime.vars.insert(name, value);
        }
        runtime
            .vars
            .insert("stage.width".into(), RuntimeValue::Number(stage_width));
        runtime
            .vars
            .insert("stage.height".into(), RuntimeValue::Number(stage_height));
        runtime
            .vars
            .insert("time.dt".into(), RuntimeValue::Number(fixed_dt));
        runtime
            .vars
            .insert("input.left".into(), RuntimeValue::Bool(self.input.left));
        runtime
            .vars
            .insert("input.right".into(), RuntimeValue::Bool(self.input.right));
        runtime
            .vars
            .insert("input.jump".into(), RuntimeValue::Bool(self.input.jump));
        runtime.vars.insert(
            "input.jump_pressed".into(),
            RuntimeValue::Bool(self.input.jump_pressed),
        );
        for (name, value) in [
            ("input.up", self.input.up),
            ("input.down", self.input.down),
            ("input.action", self.input.action),
            ("input.action_pressed", self.input.action_pressed),
        ] {
            runtime.vars.insert(name.into(), RuntimeValue::Bool(value));
        }
        for (_, name, metrics) in metrics {
            for (suffix, value) in [
                ("x", metrics.x),
                ("y", metrics.y),
                ("left", metrics.left),
                ("right", metrics.right),
                ("top", metrics.top),
                ("bottom", metrics.bottom),
                ("width", metrics.width()),
                ("height", metrics.height()),
            ] {
                runtime.vars.insert(
                    format!("{name}.{suffix}"),
                    RuntimeValue::Number(f64::from(value)),
                );
            }
        }
        self.sync_object_playback_globals();
    }

    fn apply_q0lang_scene_writes(&mut self) {
        let names = match &self.inner {
            Inner::V2 {
                project,
                entry_q0rg_id,
                ..
            } => project
                .runtime
                .instance_names
                .iter()
                .filter(|(key, _)| key.q0rg_id == *entry_q0rg_id)
                .map(|(key, name)| (*key, name.clone()))
                .collect::<Vec<_>>(),
            _ => return,
        };
        self.apply_window_writes();
        let Some(runtime) = self.q0lang.as_ref() else {
            return;
        };
        let writes = names
            .into_iter()
            .filter_map(|(key, name)| {
                let x = match runtime.vars.get(&format!("{name}.x")) {
                    Some(RuntimeValue::Number(value)) if value.is_finite() => *value,
                    _ => return None,
                };
                let y = match runtime.vars.get(&format!("{name}.y")) {
                    Some(RuntimeValue::Number(value)) if value.is_finite() => *value,
                    _ => return None,
                };
                if self.synced_instance_positions.get(&key).copied() == Some((x, y)) {
                    return None;
                }
                Some((key, name, x as f32, y as f32))
            })
            .collect::<Vec<_>>();
        for (key, name, x, y) in writes {
            let (x, y) = if self.solids.iter().any(|(_, thing)| *thing == name) {
                self.stop_at_solids(key, &name, x, y)
            } else {
                (x, y)
            };
            self.scene_runtime.set_position(key, x, y);
        }
        self.apply_object_playback_writes();
    }

    fn runtime_transition_to_frame(&mut self, target_frame: usize, transition_budget: &mut usize) {
        if *transition_budget == 0 {
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!(
                    "frame-script transition budget exceeded ({MAX_FRAME_SCRIPT_TRANSITIONS})"
                ),
            });
            return;
        }
        *transition_budget -= 1;
        let target = target_frame.min(self.total_frames().saturating_sub(1));
        self.set_frame_raw(target);
        self.audio_sync_generation = self.audio_sync_generation.wrapping_add(1);
        self.accumulator_sec = 0.0;
        self.run_current_frame_scripts(transition_budget);
    }

    fn apply_q0lang_actions_with_budget(
        &mut self,
        actions: &[RuntimeAction],
        transition_budget: &mut usize,
    ) {
        for action in actions {
            match action {
                RuntimeAction::GoRun(TimelineTarget::Here) => self.playing = true,
                RuntimeAction::GoStop(TimelineTarget::Here) => self.playing = false,
                RuntimeAction::GoRun(target) => {
                    if let Some(frame) = self.resolve_timeline_target(target) {
                        self.playing = true;
                        self.runtime_transition_to_frame(frame, transition_budget);
                    } else {
                        self.report_missing_frame_label(target);
                    }
                }
                RuntimeAction::GoStop(target) => {
                    if let Some(frame) = self.resolve_timeline_target(target) {
                        self.playing = false;
                        self.runtime_transition_to_frame(frame, transition_budget);
                    } else {
                        self.report_missing_frame_label(target);
                    }
                }
                RuntimeAction::ShellCommand { .. } => {}
                RuntimeAction::ScenePose { instance, pose } => {
                    use q0s_format::q0lang::runtime::InstanceRef;
                    use q0s_format::v2::{InstanceKey, Target};
                    let (Some(project), Some(owner)) =
                        (self.project_v2(), self.current_entry_q0rg_id())
                    else {
                        continue;
                    };
                    let id = match instance {
                        InstanceRef::Id(id) => Some(*id),
                        InstanceRef::Name(name) => project
                            .runtime
                            .instance_names
                            .iter()
                            .find(|(key, value)| key.q0rg_id == owner && *value == name)
                            .map(|(key, _)| key.instance_id),
                    };
                    let placement = id.and_then(|id| {
                        project
                            .q0rgs
                            .iter()
                            .find(|q| q.q0rg_id == owner)?
                            .layers
                            .iter()
                            .flat_map(|l| &l.placements)
                            .find(|p| p.instance_id == id)
                    });
                    let Some(p) = placement else {
                        if self.initial_script_diagnostics.len() < objects::MAX_RUNTIME_DIAGNOSTICS
                        {
                            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                                line: 0,
                                message: format!("unknown scene instance {instance:?}"),
                            });
                        }
                        continue;
                    };
                    let key = InstanceKey::new(owner, p.instance_id);
                    let mut pose = *pose;
                    if let (Some(pose), Target::Q0rg(id)) = (&mut pose, p.target) {
                        if let Some(q) = project.q0rgs.iter().find(|q| q.q0rg_id == id) {
                            pose.frame = pose.frame.min(q.frame_count.saturating_sub(1));
                        }
                    }
                    self.scene_runtime.set_pose(key, pose);
                }
                RuntimeAction::SceneSwitch { alias } => {
                    self.switch_to_bundled_scene(alias, transition_budget);
                }
                RuntimeAction::RigSetPosition { control, x, y } => {
                    if let Some(owner) = self.current_entry_q0rg_id() {
                        self.apply_rig_position(owner, control, *x as f32, *y as f32);
                    }
                }
                RuntimeAction::RigSetValue { control, value } => {
                    if let Some(owner) = self.current_entry_q0rg_id() {
                        self.apply_rig_value(owner, control, *value as f32);
                    }
                }
                RuntimeAction::RigReset { control } => {
                    if let Some(owner) = self.current_entry_q0rg_id() {
                        self.reset_rig_control(owner, control);
                    }
                }
                RuntimeAction::RigSetPose { pose, weight } => {
                    if let Some(owner) = self.current_entry_q0rg_id() {
                        self.apply_rig_pose(owner, pose, *weight as f32);
                    }
                }
                RuntimeAction::RigResetPose { pose } => {
                    if let Some(owner) = self.current_entry_q0rg_id() {
                        self.reset_rig_pose(owner, pose);
                    }
                }
                RuntimeAction::Physics(_)
                | RuntimeAction::Particles(_)
                | RuntimeAction::Light(_) => {
                    self.apply_live_action(action);
                }
                RuntimeAction::Layer(command) => self.apply_layer_command(command),
                // `rootrun!`/`rootstop!`: what the main timeline's own
                // `gorun!`/`gostop!` (or `play!`/`stop!`) would do.
                RuntimeAction::Window(WindowCommand::RootTimeline { play, target }) => {
                    let step = if *play {
                        RuntimeAction::GoRun(target.clone())
                    } else {
                        RuntimeAction::GoStop(target.clone())
                    };
                    self.apply_q0lang_actions_with_budget(
                        std::slice::from_ref(&step),
                        transition_budget,
                    );
                }
                RuntimeAction::Window(command) => self.request_window(command.clone()),
            }
        }
    }

    fn current_entry_q0rg_id(&self) -> Option<u16> {
        match &self.inner {
            Inner::V2 { entry_q0rg_id, .. } => Some(*entry_q0rg_id),
            _ => None,
        }
    }

    fn switch_to_bundled_scene(&mut self, alias: &str, transition_budget: &mut usize) {
        if *transition_budget == 0 {
            self.playing = false;
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!(
                    "scene transition budget exceeded ({MAX_FRAME_SCRIPT_TRANSITIONS})"
                ),
            });
            return;
        }
        let Some(project) = self.scene_library.get(alias).cloned() else {
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!("q0scene.switch! could not find bundled movie alias `{alias}`"),
            });
            return;
        };
        let entry_q0rg_id = project.meta.entry_q0rg_id;
        let Some(entry) = project
            .q0rgs
            .iter()
            .find(|q0rg| q0rg.q0rg_id == entry_q0rg_id)
        else {
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!("scene `{alias}` has no entry q0rg {entry_q0rg_id}"),
            });
            return;
        };
        let frame_count = entry.frame_count.max(1);
        let entry_script = entry.script.clone();
        let fps = project.meta.fps.max(1);
        let audio_timeline = build_project_audio_timeline(project.as_ref());

        // Scene entry scripts can switch scenes again, including back to
        // themselves. Share the frame-jump budget across the entire chain.
        *transition_budget -= 1;

        self.inner = Inner::V2 {
            project,
            entry_q0rg_id,
            frame_count,
            fps,
            frame_index: 0,
        };
        self.scene_runtime = RuntimeSceneState::new();
        self.solids.clear();
        self.live.clear();
        self.objects = objects::ObjectWorld::default();
        self.rig_runtime_overrides.clear();
        self.audio_timeline = audio_timeline;
        self.accumulator_sec = 0.0;
        self.active_scene_alias = Some(alias.to_string());
        self.scene_generation = self.scene_generation.wrapping_add(1);
        self.audio_sync_generation = self.audio_sync_generation.wrapping_add(1);

        // Deliberately keep the root Runtime alive. In particular, do not
        // execute this scene's project-graph q0lang dependencies: bundled
        // movies are scene data, while the root q0lang runtime is the game
        // kernel shared across all scenes.
        self.sync_q0lang_host_globals();
        let entries_before_init = self.frame_script_entries;
        self.run_q0lang_source_with_budget(&entry_script, transition_budget);
        if self.frame_script_entries == entries_before_init {
            self.run_current_frame_scripts(transition_budget);
        }
    }

    fn public_rig_control_id(&mut self, q0rg_id: u16, name: &str) -> Option<u16> {
        let control = self
            .project_v2()
            .and_then(|project| q0s_format::rig::rig_for_q0rg(project, q0rg_id))
            .and_then(|rig| rig.controls.iter().find(|control| control.name == name))
            .map(|control| (control.control_id, control.public_in_simple));
        match control {
            Some((id, true)) => Some(id),
            Some((_id, false)) => {
                self.initial_script_diagnostics.push(RuntimeDiagnostic {
                    line: 0,
                    message: format!(
                        "q0.rig control `{name}` is private; enable Visible in Simple to expose it at runtime"
                    ),
                });
                None
            }
            None => {
                self.initial_script_diagnostics.push(RuntimeDiagnostic {
                    line: 0,
                    message: format!("q0.rig control `{name}` was not found on q0rg {q0rg_id}"),
                });
                None
            }
        }
    }

    fn apply_rig_position(&mut self, q0rg_id: u16, name: &str, x: f32, y: f32) {
        let Some(control_id) = self.public_rig_control_id(q0rg_id, name) else {
            return;
        };
        let overrides = self.rig_runtime_overrides.entry(q0rg_id).or_default();
        overrides.retain(|value| {
            !matches!(
                value,
                RigControlOverride::Position { control_id: id, .. } if *id == control_id
            )
        });
        overrides.push(RigControlOverride::Position { control_id, x, y });
    }

    fn apply_rig_value(&mut self, q0rg_id: u16, name: &str, value: f32) {
        let Some(control_id) = self.public_rig_control_id(q0rg_id, name) else {
            return;
        };
        let overrides = self.rig_runtime_overrides.entry(q0rg_id).or_default();
        overrides.retain(|entry| {
            !matches!(
                entry,
                RigControlOverride::Value { control_id: id, .. } if *id == control_id
            )
        });
        overrides.push(RigControlOverride::Value { control_id, value });
    }

    fn reset_rig_control(&mut self, q0rg_id: u16, name: &str) {
        let Some(control_id) = self.public_rig_control_id(q0rg_id, name) else {
            return;
        };
        if let Some(overrides) = self.rig_runtime_overrides.get_mut(&q0rg_id) {
            overrides.retain(|entry| match entry {
                RigControlOverride::Position { control_id: id, .. }
                | RigControlOverride::Value { control_id: id, .. } => *id != control_id,
                RigControlOverride::Pose { .. } => true,
            });
            if overrides.is_empty() {
                self.rig_runtime_overrides.remove(&q0rg_id);
            }
        }
    }

    fn rig_pose_id(&mut self, q0rg_id: u16, name: &str) -> Option<u16> {
        let pose_id = self
            .project_v2()
            .and_then(|project| q0s_format::rig::rig_for_q0rg(project, q0rg_id))
            .and_then(|rig| rig.poses.iter().find(|pose| pose.name == name))
            .map(|pose| pose.pose_id);
        if pose_id.is_none() {
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!("q0.rig pose `{name}` was not found on q0rg {q0rg_id}"),
            });
        }
        pose_id
    }

    fn apply_rig_pose(&mut self, q0rg_id: u16, name: &str, weight: f32) {
        let Some(pose_id) = self.rig_pose_id(q0rg_id, name) else {
            return;
        };
        let overrides = self.rig_runtime_overrides.entry(q0rg_id).or_default();
        overrides.retain(|entry| {
            !matches!(
                entry,
                RigControlOverride::Pose { pose_id: id, .. } if *id == pose_id
            )
        });
        overrides.push(RigControlOverride::Pose {
            pose_id,
            weight: weight.clamp(0.0, 1.0),
        });
    }

    fn reset_rig_pose(&mut self, q0rg_id: u16, name: &str) {
        let Some(pose_id) = self.rig_pose_id(q0rg_id, name) else {
            return;
        };
        if let Some(overrides) = self.rig_runtime_overrides.get_mut(&q0rg_id) {
            overrides.retain(|entry| {
                !matches!(
                    entry,
                    RigControlOverride::Pose { pose_id: id, .. } if *id == pose_id
                )
            });
            if overrides.is_empty() {
                self.rig_runtime_overrides.remove(&q0rg_id);
            }
        }
    }

    fn resolve_timeline_target(&self, target: &TimelineTarget) -> Option<usize> {
        match target {
            TimelineTarget::Frame(frame) => Some(usize::from(*frame)),
            TimelineTarget::Here => Some(self.current_frame()),
            TimelineTarget::Next => Some(self.current_frame() + 1),
            TimelineTarget::Previous => Some(self.current_frame().saturating_sub(1)),
            TimelineTarget::Label(label) => {
                let named = match &self.inner {
                    Inner::V2 {
                        project,
                        entry_q0rg_id,
                        ..
                    } => project
                        .runtime
                        .resolve_frame_label(*entry_q0rg_id, label)
                        .map(usize::from),
                    _ => None,
                };
                named.or_else(|| label.parse::<usize>().ok())
            }
        }
    }

    fn report_missing_frame_label(&mut self, target: &TimelineTarget) {
        if let TimelineTarget::Label(label) = target {
            self.initial_script_diagnostics.push(RuntimeDiagnostic {
                line: 0,
                message: format!("unknown frame label `{label}` in the current symbol"),
            });
        }
    }

    /// Render the current frame at supersample factor 1 (no AA). Kept
    /// for backwards compat — call `render_with_quality` from new UI.
    pub fn render(&self, frame: &mut [u8], viewport_width: u32, viewport_height: u32) {
        self.render_with_quality(frame, viewport_width, viewport_height, 1);
    }

    /// Render with explicit supersample factor `ss` (1, 2, or 4). For
    /// vector v2 movies this drives the rasteriser's AA quality —
    /// `ss=2` is the sane default for live playback. Bitmap v1 ignores
    /// `ss` (the source pixels can't gain detail from upsampling).
    pub fn render_with_quality(
        &self,
        frame: &mut [u8],
        viewport_width: u32,
        viewport_height: u32,
        ss: u8,
    ) {
        match &self.inner {
            Inner::V1 { movie, frame_index } => {
                render_v1(movie, *frame_index, frame, viewport_width, viewport_height)
            }
            Inner::V2 {
                project,
                entry_q0rg_id,
                frame_index,
                ..
            } => {
                let buf = q0s_format::raster::rasterize_q0rg_frame_with_runtime_overrides(
                    project,
                    *entry_q0rg_id,
                    *frame_index,
                    viewport_width,
                    viewport_height,
                    ss.max(1) as u32,
                    [0xFF, 0xFF, 0xFF, 0xFF],
                    &self.rig_runtime_overrides,
                    &self.scene_runtime,
                );
                let n = (viewport_width as usize)
                    .saturating_mul(viewport_height as usize)
                    .saturating_mul(4)
                    .min(frame.len())
                    .min(buf.len());
                frame[..n].copy_from_slice(&buf[..n]);
            }
            Inner::Q0v { media, frame_index } => render_q0v(
                media,
                *frame_index as usize,
                frame,
                viewport_width,
                viewport_height,
            ),
        }
    }
}

fn render_q0v(
    media: &Q0vFile,
    frame_index: usize,
    frame: &mut [u8],
    viewport_width: u32,
    viewport_height: u32,
) {
    for pixel in frame.as_chunks_mut::<4>().0.iter_mut() {
        pixel.copy_from_slice(&[255, 255, 255, 255]);
    }
    if !media.spec.video || viewport_width == 0 || viewport_height == 0 {
        return;
    }
    let Ok(source) = media.decode_frame_rgba(frame_index) else {
        return;
    };
    let source_width = media.spec.width.max(1) as usize;
    let source_height = media.spec.height.max(1) as usize;
    let destination_width = viewport_width as usize;
    let destination_height = viewport_height as usize;
    for y in 0..destination_height {
        let source_y = y.saturating_mul(source_height) / destination_height.max(1);
        for x in 0..destination_width {
            let source_x = x.saturating_mul(source_width) / destination_width.max(1);
            let source_index = (source_y * source_width + source_x) * 4;
            let destination_index = (y * destination_width + x) * 4;
            if source_index + 4 <= source.len() && destination_index + 4 <= frame.len() {
                frame[destination_index..destination_index + 4]
                    .copy_from_slice(&source[source_index..source_index + 4]);
            }
        }
    }
}

fn render_v1(
    movie: &Movie,
    frame_index: usize,
    frame: &mut [u8],
    viewport_width: u32,
    viewport_height: u32,
) {
    let color = &movie.background;
    for px in frame.as_chunks_mut::<4>().0.iter_mut() {
        px[0] = color.r;
        px[1] = color.g;
        px[2] = color.b;
        px[3] = color.a;
    }
    let placements = movie
        .placements_by_frame
        .get(frame_index)
        .map(|it| it.as_slice())
        .unwrap_or(&[]);
    for placement in placements {
        let Some(bitmap) = movie.bitmaps.get(&placement.bitmap_id) else {
            continue;
        };
        blit_bitmap(frame, viewport_width, viewport_height, bitmap, placement);
    }
}

fn blit_bitmap(
    frame: &mut [u8],
    viewport_width: u32,
    viewport_height: u32,
    bitmap: &Bitmap,
    placement: &Placement,
) {
    let dst_w = (bitmap.width as f32 * placement.scale_x).max(1.0) as i32;
    let dst_h = (bitmap.height as f32 * placement.scale_y).max(1.0) as i32;

    for dy in 0..dst_h {
        let y = placement.y as i32 + dy;
        if y < 0 || y >= viewport_height as i32 {
            continue;
        }
        let src_y = ((dy as f32 / placement.scale_y) as u32).min(bitmap.height as u32 - 1);

        for dx in 0..dst_w {
            let x = placement.x as i32 + dx;
            if x < 0 || x >= viewport_width as i32 {
                continue;
            }
            let src_x = ((dx as f32 / placement.scale_x) as u32).min(bitmap.width as u32 - 1);

            let src_idx = ((src_y * bitmap.width as u32 + src_x) * 4) as usize;
            let dst_idx = ((y as u32 * viewport_width + x as u32) * 4) as usize;

            // Source-over alpha composition: dst = src*a + dst*(1-a).
            // Without this, fully-transparent source pixels would erase the
            // background; previously the player did a raw copy_from_slice and
            // every sprite punched a rectangular hole through the stage.
            let sr = bitmap.rgba[src_idx];
            let sg = bitmap.rgba[src_idx + 1];
            let sb = bitmap.rgba[src_idx + 2];
            let sa = bitmap.rgba[src_idx + 3];
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                frame[dst_idx..dst_idx + 4].copy_from_slice(&[sr, sg, sb, sa]);
                continue;
            }
            let alpha = sa as u32;
            let inv = 255 - alpha;
            let dr = frame[dst_idx] as u32;
            let dg = frame[dst_idx + 1] as u32;
            let db = frame[dst_idx + 2] as u32;
            let da = frame[dst_idx + 3] as u32;
            frame[dst_idx] = ((sr as u32 * alpha + dr * inv) / 255) as u8;
            frame[dst_idx + 1] = ((sg as u32 * alpha + dg * inv) / 255) as u8;
            frame[dst_idx + 2] = ((sb as u32 * alpha + db * inv) / 255) as u8;
            frame[dst_idx + 3] = (da + (255 - da) * alpha / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        sample_audio_timeline, Player, PlayerFormat, PlayerLoadError, WindowInfo,
        MAX_Q0S_FILE_BYTES, PLAYER_AUDIO_SAMPLE_RATE,
    };
    use image::ImageEncoder;
    use q0s_format::q0lang::runtime::{RuntimeValue, WindowCommand};
    use q0video::q0v::{Q0vSpec, Q0vWriter, MEDIA_TICKS_PER_SECOND};
    use std::io::Cursor;

    static NEXT_TEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(rgba, width, height, image::ColorType::Rgba8)
            .expect("encode fixture png");
        bytes
    }

    fn png_pixel(rgba: [u8; 4]) -> Vec<u8> {
        png_rgba(1, 1, &rgba)
    }

    fn q0v_fixture() -> Vec<u8> {
        let spec = Q0vSpec {
            width: 1,
            height: 1,
            fps: 2,
            timeline_frames: 2,
            video: true,
            audio: true,
            audio_sample_rate: 4,
            audio_channels: 1,
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).expect("q0v writer");
        writer
            .write_video_frame(0, &png_pixel([255, 0, 0, 255]))
            .expect("red frame");
        writer
            .write_video_frame(MEDIA_TICKS_PER_SECOND / 2, &png_pixel([0, 255, 0, 255]))
            .expect("green frame");
        writer
            .write_audio_pcm_i16(&[0, 8192, 16384, 32767])
            .expect("fixture pcm");
        writer.finish().expect("finish q0v").into_inner()
    }

    fn q0s_v2_with_entry_script(script: &str, frame_count: u16) -> Vec<u8> {
        use q0s_format::v2::{Layer, ProjectMeta, ProjectV2, Q0rg};

        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "script-test".to_string(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: std::collections::HashMap::new(),
            asset_appearances: std::collections::HashMap::new(),
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count,
                script: script.to_string(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "layer 1".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: Vec::new(),
                }],
            }],
        };
        q0s_format::write_q0s_v2(&project).expect("write q0s v2")
    }

    #[test]
    fn nested_q0rgs_play_by_their_own_playback_even_without_instance_ids() {
        use q0s_format::v2::{
            InstanceKey, Layer, Placement, Q0rg, Q0rgPlayback, Q0rgPlaybackMode, Target,
            Transform2D, Tween,
        };

        // Symbols placed with no instance id, as some files have them: a
        // five-frame one that plays once, a three-frame loop, and two loops
        // with scripts, which run as objects of their own.
        let bytes = q0s_v2_with_entry_script("", 10);
        let mut project = q0s_format::parse_q0s_v2(&bytes).expect("fixture");
        for (id, frames, script) in [
            (2_u16, 5_u16, ""),
            (3, 3, ""),
            (
                4,
                3,
                "count = 1
",
            ),
            (
                5,
                4,
                "count = 1
",
            ),
        ] {
            project.q0rgs.push(Q0rg {
                q0rg_id: id,
                name: format!("symbol {id}"),
                frame_count: frames,
                script: script.to_string(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: Vec::new(),
                }],
            });
        }
        let placed = |id: u16, mode: Q0rgPlaybackMode| Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Q0rg(id),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: q0s_format::v2::PlacementFx {
                q0rg_playback: Q0rgPlayback {
                    mode,
                    placement_relative: true,
                    ..Q0rgPlayback::default()
                },
                ..Default::default()
            },
        };
        let stage = &mut project.q0rgs[0].layers[0];
        stage.explicit_keyframes = vec![0];
        stage.placements.push(placed(2, Q0rgPlaybackMode::PlayOnce));
        stage.placements.push(placed(3, Q0rgPlaybackMode::Loop));
        stage.placements.push(placed(4, Q0rgPlaybackMode::Loop));
        stage.placements.push(placed(5, Q0rgPlaybackMode::Loop));
        let bytes = q0s_format::write_q0s_v2(&project).expect("write");

        let mut player = Player::from_bytes(&bytes).expect("load");
        if !player.is_playing() {
            player.toggle_play_pause();
        }
        for _ in 0..7 {
            player.tick(1.0 / f32::from(player.fps()) + 0.0001);
        }
        assert_eq!(player.current_frame(), 7);
        let project = player.project_v2().expect("v2");
        let stage = &project.q0rgs[0].layers[0];
        // The frame the renderer draws: runtime state where an object has
        // some, the placement's playback otherwise.
        let shown = |index: usize| {
            let placement = &stage.placements[index];
            let Target::Q0rg(symbol) = placement.target else {
                unreachable!("symbols only")
            };
            let authored = q0s_format::v2::resolve_q0rg_playback_frame(
                project,
                symbol,
                7,
                placement.frame,
                placement.fx.q0rg_playback,
            );
            let key = InstanceKey::new(1, placement.instance_id);
            player.scene_runtime().child_context(key, authored).0
        };
        let mut ids: Vec<u32> = stage.placements.iter().map(|p| p.instance_id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4, "every placement has its own identity");
        assert_eq!(shown(0), 4, "played once and held its last frame");
        assert_eq!(shown(1), 1, "looped: 7 frames into a 3-frame loop");
        assert_eq!(shown(2), 1, "a scripted 3-frame loop runs on its own");
        assert_eq!(shown(3), 3, "and a scripted 4-frame one beside it");
    }

    #[test]
    fn an_exported_movie_runs_its_live_physics_from_a_script() {
        use q0s_format::physics::{PhysicsBody, PhysicsScene};
        use q0s_format::v2::{InstanceKey, Placement, Target, Transform2D, Tween};

        let bytes = q0s_v2_with_entry_script("import q0.physics\nq0physics.start!\n", 48);
        let mut project = q0s_format::parse_q0s_v2(&bytes).expect("fixture");
        project
            .assets
            .push(q0s_format::v2::Asset::Vector(q0s_format::v2::VectorAsset {
                asset_id: 1,
                paths: Vec::new(),
                fill: None,
                stroke: None,
            }));
        project.q0rgs[0].layers[0].explicit_keyframes = vec![0];
        project.q0rgs[0].layers[0].placements.push(Placement {
            pivot: None,
            instance_id: 4,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: 32.0,
                ty: 8.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        });
        let mut scene = PhysicsScene::new(1);
        scene.live = true;
        project.runtime.physics.scenes.push(scene);
        let mut body = PhysicsBody::new(1, 4);
        body.bounds = Some([-4.0, -4.0, 4.0, 4.0]);
        project.runtime.physics.bodies.push(body);
        let bytes = q0s_format::write_q0s_v2(&project).expect("write live movie");

        let mut player = Player::from_bytes(&bytes).expect("load live movie");
        player.set_playing(false);
        assert!(
            player.has_live_effects(),
            "the entry script started the world"
        );
        player.tick(0.5);
        let key = InstanceKey::new(1, 4);
        let moved = player
            .scene_runtime()
            .effective_transform(key, Transform2D::IDENTITY);
        assert!(
            moved.ty > 8.0,
            "it falls even with the timeline paused: {moved:?}"
        );
    }

    fn q0s_v2_with_frame_scripts(frame_count: u16, scripts: &[(u16, u16, &str)]) -> Vec<u8> {
        q0s_v2_with_entry_and_frame_scripts("", frame_count, scripts)
    }

    fn q0s_v2_with_entry_and_frame_scripts(
        entry_script: &str,
        frame_count: u16,
        scripts: &[(u16, u16, &str)],
    ) -> Vec<u8> {
        use q0s_format::v2::{FrameScript, Layer, ProjectMeta, ProjectV2, Q0rg};

        let max_layer = scripts
            .iter()
            .map(|(_, layer, _)| *layer)
            .max()
            .unwrap_or(1);
        let layers = (1..=max_layer)
            .map(|layer_id| Layer {
                layer_id,
                timeline_frame_count: None,
                name: format!("layer {layer_id}"),
                explicit_keyframes: Vec::new(),
                placements: Vec::new(),
            })
            .collect();
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "frame-script-test".to_string(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count,
                script: entry_script.to_string(),
                layers,
            }],
        };
        project.runtime.frame_scripts = scripts
            .iter()
            .map(|(frame, layer_id, source)| FrameScript {
                q0rg_id: 1,
                layer_id: *layer_id,
                frame: *frame,
                source: (*source).to_string(),
            })
            .collect();
        q0s_format::write_q0s_v2(&project).expect("write frame-script q0s")
    }

    fn runtime_var(player: &Player, name: &str) -> Option<String> {
        player
            .q0lang
            .as_ref()
            .and_then(|runtime| runtime.vars.get(name))
            .map(|value| value.display_lossy())
    }

    pub(super) fn q0s_v2_game_fixture(module_source: &str) -> Vec<u8> {
        use q0s_format::v2::{
            Anchor, Asset, FrameScript, InstanceKey, Layer, Path, Placement, ProjectDependencyKind,
            ProjectDependencyNode, ProjectDependencySource, ProjectMeta, ProjectV2, Q0rg, Rgba,
            Target, Transform2D, Tween, Vec2, VectorAsset,
        };
        let square = Asset::Vector(VectorAsset {
            asset_id: 1,
            paths: vec![Path {
                closed: true,
                anchors: vec![
                    Anchor {
                        point: Vec2::new(0.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(10.0, 0.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(10.0, 10.0),
                        in_handle: None,
                        out_handle: None,
                    },
                    Anchor {
                        point: Vec2::new(0.0, 10.0),
                        in_handle: None,
                        out_handle: None,
                    },
                ],
            }],
            fill: Some(Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            }),
            stroke: None,
        });
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "embedded-game".into(),
                fps: 24,
                stage_width: 100,
                stage_height: 100,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![square],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![
                Q0rg {
                    q0rg_id: 1,
                    name: "Stage".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 1,
                        timeline_frame_count: None,
                        name: "player".into(),
                        explicit_keyframes: vec![0],
                        placements: vec![Placement {
                            pivot: None,
                            instance_id: 11,
                            frame: 0,
                            target: Target::Q0rg(2),
                            transform: Transform2D {
                                tx: 20.0,
                                ty: 70.0,
                                ..Transform2D::IDENTITY
                            },
                            tween: Tween::None,
                            fx: Default::default(),
                        }],
                    }],
                },
                Q0rg {
                    q0rg_id: 2,
                    name: "PlayerSymbol".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![Layer {
                        layer_id: 2,
                        timeline_frame_count: None,
                        name: "body".into(),
                        explicit_keyframes: vec![0],
                        placements: vec![Placement {
                            pivot: None,
                            instance_id: 22,
                            frame: 0,
                            target: Target::Asset(1),
                            transform: Transform2D::IDENTITY,
                            tween: Tween::None,
                            fx: Default::default(),
                        }],
                    }],
                },
            ],
        };
        project
            .runtime
            .instance_names
            .insert(InstanceKey::new(1, 11), "player".to_string());
        project
            .runtime
            .project_graph
            .nodes
            .push(ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "game".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::Embedded(module_source.as_bytes().to_vec()),
            });
        project.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 1,
            frame: 0,
            source: "vy = update(vy)\n".into(),
        });
        q0s_format::write_q0s_v2(&project).expect("write embedded game fixture")
    }

    const GAME_CONTROLLER: &str = r#"import q0.input
import q0.scene
import q0.time
speed = 240
gravity = 1440
jump_speed = -480
vy = 0
pb func update current_vy {
  dt = time.dt
  dx = 0
  if input.left and not input.right {
    dx = -speed * dt
  }
  if input.right and not input.left {
    dx = speed * dt
  }
  grounded = player.bottom >= stage.height - 0.5
  if input.jump_pressed and grounded {
    current_vy = jump_speed
  }
  current_vy = current_vy + gravity * dt
  dy = current_vy * dt
  if player.left + dx < 0 {
    dx = -player.left
  }
  if player.right + dx > stage.width {
    dx = stage.width - player.right
  }
  if player.top + dy < 0 {
    dy = -player.top
    if current_vy < 0 {
      current_vy = 0
    }
  }
  if player.bottom + dy >= stage.height {
    dy = stage.height - player.bottom
    if current_vy > 0 {
      current_vy = 0
    }
  }
  player.x = player.x + dx
  player.y = player.y + dy
  return current_vy
}
"#;

    fn q0s_v2_with_timeline_audio(muted: bool) -> Vec<u8> {
        use q0s_format::v2::{Asset, AudioClip, Layer, ProjectMeta, ProjectV2, Q0rg, Q0vAsset};

        let spec = Q0vSpec {
            width: 0,
            height: 0,
            fps: 48_000,
            timeline_frames: 2,
            video: false,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).expect("audio q0v writer");
        writer
            .write_audio_pcm_i16(&[16_384, -16_384, 8192, -8192])
            .expect("audio q0v pcm");
        let audio_bytes = writer.finish().expect("finish audio q0v").into_inner();
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "timeline-audio".to_string(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![Asset::Q0v(Q0vAsset {
                asset_id: 77,
                bytes: (audio_bytes).into(),
            })],
            asset_names: std::collections::HashMap::new(),
            asset_appearances: std::collections::HashMap::new(),
            layer_metadata: std::collections::HashMap::new(),
            audio_clips: vec![AudioClip {
                q0rg_id: 1,
                layer_id: 1,
                start_frame: 1,
                asset_id: 77,
                gain: 0.5,
                muted,
                ..Default::default()
            }],
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".to_string(),
                frame_count: 4,
                script: String::new(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "audio".to_string(),
                    explicit_keyframes: Vec::new(),
                    placements: Vec::new(),
                }],
            }],
        };
        q0s_format::write_q0s_v2(&project).expect("write timeline audio q0s")
    }

    #[test]
    fn q0v_native_frame_keeps_the_full_source_dimensions_and_pixels() {
        let spec = Q0vSpec {
            width: 2,
            height: 1,
            fps: 1,
            timeline_frames: 1,
            video: true,
            audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).expect("q0v writer");
        writer
            .write_video_frame(0, &png_rgba(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]))
            .expect("two-pixel frame");
        let bytes = writer.finish().expect("finish q0v").into_inner();
        let player = Player::from_q0v_bytes(bytes).expect("load q0v");

        let (decoded_spec, rgba) = player.q0v_current_frame_rgba().expect("native q0v frame");
        assert_eq!((decoded_spec.width, decoded_spec.height), (2, 1));
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn q0v_player_seeks_video_and_audio_on_one_clock() {
        let mut player = Player::from_q0v_bytes(q0v_fixture()).expect("load q0v fixture");
        assert_eq!(player.format(), PlayerFormat::Q0v);
        assert_eq!(player.total_frames(), 2);
        assert_eq!(player.fps(), 2);

        let audio = player.q0v_audio_data().expect("q0v audio");
        assert_eq!(audio.start_interleaved, 0);
        assert_eq!(audio.samples.len(), 4);

        let (spec, native) = player.q0v_current_frame_rgba().expect("native q0v frame");
        assert_eq!((spec.width, spec.height), (1, 1));
        assert_eq!(native, vec![255, 0, 0, 255]);

        let mut frame = vec![0_u8; 4];
        player.render(&mut frame, 1, 1);
        assert_eq!(frame, vec![255, 0, 0, 255]);

        player.seek_to_frame(1);
        let audio = player.q0v_audio_data().expect("seeked q0v audio");
        assert_eq!(audio.start_interleaved, 2);
        player.render(&mut frame, 1, 1);
        assert_eq!(frame, vec![0, 255, 0, 255]);

        player.seek_to_frame(0);
        player.tick(0.5);
        assert_eq!(player.current_frame(), 1);
        player.tick(0.5);
        assert_eq!(
            player.current_frame(),
            0,
            "video and audio loop at the same duration"
        );
    }

    #[test]
    fn q0s_timeline_audio_respects_clip_start_gain_and_seek() {
        let bytes = q0s_v2_with_timeline_audio(false);
        let mut player = Player::from_bytes(&bytes).expect("load q0s timeline audio");
        assert_eq!(player.format(), PlayerFormat::VectorV2);
        assert!(player.has_audio_timeline());

        let timeline = player.audio_timeline().expect("q0s audio timeline");
        let clip_start = u64::from(PLAYER_AUDIO_SAMPLE_RATE) / 24;
        assert_eq!(timeline.start_sample_frame, 0);
        assert_eq!(sample_audio_timeline(&timeline, clip_start - 1, 0), 0.0);
        assert!((sample_audio_timeline(&timeline, clip_start, 0) - 0.25).abs() < 0.001);
        assert!((sample_audio_timeline(&timeline, clip_start, 1) + 0.25).abs() < 0.001);
        assert!((sample_audio_timeline(&timeline, clip_start + 1, 0) - 0.125).abs() < 0.001);

        player.seek_to_frame(1);
        let seeked = player.audio_timeline().expect("seeked q0s audio timeline");
        assert_eq!(seeked.start_sample_frame, clip_start);
        assert!(
            (sample_audio_timeline(&seeked, seeked.start_sample_frame, 0) - 0.25).abs() < 0.001
        );
    }

    #[test]
    fn muted_q0s_timeline_audio_does_not_create_playback_source() {
        let bytes = q0s_v2_with_timeline_audio(true);
        let player = Player::from_bytes(&bytes).expect("load muted q0s timeline audio");
        assert!(!player.has_audio_timeline());
        assert!(player.audio_timeline().is_none());
    }

    #[test]
    fn compressed_q0v_and_embedded_audio_play_and_seek() {
        let source = include_bytes!("../../q0video/tests/fixtures/tone.mp3");
        let decoded = q0video::audio::decode_source(source).unwrap();
        let samples = decoded.samples_per_channel();
        let spec = Q0vSpec {
            width: 0,
            height: 0,
            fps: decoded.sample_rate,
            timeline_frames: samples as u32,
            video: false,
            audio: true,
            audio_sample_rate: decoded.sample_rate,
            audio_channels: decoded.channels,
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).unwrap();
        writer.write_audio_encoded(source, samples).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let mut player = Player::from_q0v_bytes(bytes.clone()).unwrap();
        let audio = player.q0v_audio_data().unwrap();
        assert_eq!(audio.samples.len(), samples as usize);
        assert!(audio.samples.iter().any(|sample| sample.abs() > 0.05));
        player.seek_to_frame(4410);
        let audio = player.q0v_audio_data().unwrap();
        assert_eq!(audio.start_interleaved, 4410);

        let mut project = q0s_format::parse_q0s_v2(&q0s_v2_with_timeline_audio(false)).unwrap();
        let q0s_format::v2::Asset::Q0v(media) = &mut project.assets[0] else {
            panic!("audio fixture")
        };
        media.bytes = bytes.into();
        let project_bytes = q0s_format::write_q0s_v2(&project).unwrap();
        let player = Player::from_bytes(&project_bytes).unwrap();
        let timeline = player.audio_timeline().unwrap();
        assert_eq!(sample_audio_timeline(&timeline, 1999, 0), 0.0);
        assert!((2000..14000).any(|frame| sample_audio_timeline(&timeline, frame, 0).abs() > 0.02));
    }

    #[test]
    fn q0v_file_magic_is_auto_detected_by_from_file() {
        let directory = std::env::temp_dir().join(format!(
            "q0player-q0v-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("create q0v test directory");
        let path = directory.join("fixture.q0v");
        std::fs::write(&path, q0v_fixture()).expect("write q0v fixture");
        let player = Player::from_file(&path).expect("auto-detect q0v");
        assert_eq!(player.format(), PlayerFormat::Q0v);
        std::fs::remove_dir_all(directory).expect("cleanup q0v fixture");
    }

    #[test]
    fn player_stops_at_last_frame_when_loop_is_disabled() {
        let bytes = include_bytes!("../../q0s-format/testdata/one_sprite.q0s");
        let mut player = Player::from_bytes(bytes).expect("must parse");
        player.set_loop_enabled(false);
        player.set_playing(true);
        player.tick(1.0);
        assert_eq!(player.current_frame(), player.total_frames() - 1);
        assert!(!player.is_playing());
    }

    fn q0s_v2_with_rig_script(script: &str, public: bool) -> Vec<u8> {
        use q0s_format::transform::Affine;
        use q0s_format::v2::{
            Anchor, Asset, Layer, Path, Placement as VPlacement, ProjectMeta, ProjectV2, Q0rg,
            Rgba, RigAsset, RigBinding, RigControl, RigControlKind, RigNode, Target, Transform2D,
            Tween, Vec2, VectorAsset,
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "rig-runtime".into(),
                fps: 24,
                stage_width: 32,
                stage_height: 16,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                Asset::Vector(VectorAsset {
                    asset_id: 1,
                    paths: vec![Path {
                        closed: true,
                        anchors: vec![
                            Anchor {
                                point: Vec2::new(0.0, 0.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(4.0, 0.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(4.0, 4.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(0.0, 4.0),
                                in_handle: None,
                                out_handle: None,
                            },
                        ],
                    }],
                    fill: Some(Rgba {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 255,
                    }),
                    stroke: None,
                }),
                Asset::Rig(RigAsset {
                    asset_id: 2,
                    owner_q0rg_id: 1,
                    nodes: vec![RigNode {
                        node_id: 1,
                        name: "root".into(),
                        parent: None,
                        rest: Transform2D::IDENTITY,
                        length: 4.0,
                        binding: Some(RigBinding {
                            instance_id: 1,
                            bind_offset: Affine::IDENTITY,
                        }),
                    }],
                    controls: vec![RigControl {
                        control_id: 1,
                        name: "look".into(),
                        kind: RigControlKind::Position2D,
                        target_node: Some(1),
                        rest_x: 2.0,
                        rest_y: 4.0,
                        rest_value: 0.0,
                        min_value: -100.0,
                        max_value: 100.0,
                        public_in_simple: public,
                    }],
                    constraints: Vec::new(),
                    channels: Vec::new(),
                    drivers: Vec::new(),
                    poses: Vec::new(),
                    deformers: Vec::new(),
                    pose_drivers: Vec::new(),
                    mirror_pairs: Vec::new(),
                    variants: Vec::new(),
                }),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: script.into(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![VPlacement {
                        pivot: None,
                        instance_id: 1,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D::IDENTITY,
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };
        q0s_format::write_q0s_v2(&project).expect("write rig-runtime q0s")
    }

    fn non_white_x_bounds(rgba: &[u8], width: usize) -> Option<(usize, usize)> {
        let mut min_x = usize::MAX;
        let mut max_x = 0usize;
        let mut found = false;
        for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if pixel[0..3] != [255, 255, 255] {
                let x = index % width;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                found = true;
            }
        }
        found.then_some((min_x, max_x))
    }

    #[test]
    fn q0player_rigged_frame_matches_shared_q0s_raster_exactly() {
        let bytes = q0s_v2_with_rig_script("", true);
        let project = q0s_format::parse_q0s_v2(&bytes).expect("parse exported rig project");
        let player = Player::from_bytes(&bytes).expect("load rigged player movie");
        let mut actual = vec![0_u8; 32 * 16 * 4];
        player.render_with_quality(&mut actual, 32, 16, 1);
        let expected = q0s_format::raster::rasterize_q0rg_frame(
            &project,
            project.meta.entry_q0rg_id,
            0,
            32,
            16,
            1,
            [255, 255, 255, 255],
        );
        assert_eq!(actual, expected, "q0player diverged from shared rig raster");
    }

    #[test]
    fn q0lang_rig_position_reaches_player_runtime_and_moves_pixels() {
        let baseline_bytes = q0s_v2_with_rig_script("", true);
        let scripted_bytes =
            q0s_v2_with_rig_script("import q0.rig\nq0rig.position! \"look\", 20, 4\n", true);
        let baseline = Player::from_bytes(&baseline_bytes).expect("baseline player");
        let scripted = Player::from_bytes(&scripted_bytes).expect("scripted player");

        let mut base_pixels = vec![0_u8; 32 * 16 * 4];
        let mut scripted_pixels = vec![0_u8; 32 * 16 * 4];
        baseline.render_with_quality(&mut base_pixels, 32, 16, 1);
        scripted.render_with_quality(&mut scripted_pixels, 32, 16, 1);
        let base_bounds = non_white_x_bounds(&base_pixels, 32).expect("baseline painted pixels");
        let scripted_bounds =
            non_white_x_bounds(&scripted_pixels, 32).expect("scripted painted pixels");
        assert!(base_bounds.1 < 10, "baseline bounds={base_bounds:?}");
        assert!(
            scripted_bounds.0 >= 19,
            "scripted bounds={scripted_bounds:?}"
        );
        assert_ne!(base_pixels, scripted_pixels);
        assert!(matches!(
            scripted.rig_runtime_overrides().get(&1).and_then(|values| values.first()),
            Some(q0s_format::rig::RigControlOverride::Position { control_id: 1, x, y })
                if (*x - 20.0).abs() < 1.0e-6 && (*y - 4.0).abs() < 1.0e-6
        ));
    }

    #[test]
    fn q0lang_rig_reset_removes_runtime_override() {
        let bytes = q0s_v2_with_rig_script(
            "q0rig.position! \"look\", 20, 4\nq0rig.reset! \"look\"\n",
            true,
        );
        let player = Player::from_bytes(&bytes).expect("player");
        assert!(player.rig_runtime_overrides().get(&1).is_none());
        let mut pixels = vec![0_u8; 32 * 16 * 4];
        player.render_with_quality(&mut pixels, 32, 16, 1);
        let bounds = non_white_x_bounds(&pixels, 32).expect("painted pixels");
        assert!(
            bounds.1 < 10,
            "reset must restore authored pose; bounds={bounds:?}"
        );
    }

    #[test]
    fn q0lang_cannot_drive_private_rig_control() {
        let bytes = q0s_v2_with_rig_script("q0rig.position! \"look\", 20, 4\n", false);
        let player = Player::from_bytes(&bytes).expect("private control still loads movie");
        assert!(player.rig_runtime_overrides().is_empty());
        assert!(player
            .initial_script_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.message.contains("private")));
    }

    #[test]
    fn frame_zero_script_runs_once_after_runtime_init() {
        let bytes = q0s_v2_with_frame_scripts(3, &[(0, 1, "init = 7\n")]);
        let player = Player::from_bytes(&bytes).expect("load frame-script player");
        assert_eq!(player.current_frame(), 0);
        assert_eq!(runtime_var(&player, "init").as_deref(), Some("7"));
        assert_eq!(player.frame_script_entries, 1);
    }

    #[test]
    fn bundled_scene_switch_preserves_one_game_kernel_across_projects() {
        use q0s_format::v2::{
            FrameScript, Layer, ProjectDependencyKind, ProjectDependencyNode,
            ProjectDependencySource, ProjectMeta, ProjectV2, Q0rg,
        };

        let scene_layer = || Layer {
            layer_id: 1,
            timeline_frame_count: None,
            name: "logic".into(),
            explicit_keyframes: vec![0],
            placements: Vec::new(),
        };
        let mut child = ProjectV2 {
            meta: ProjectMeta {
                name: "room two".into(),
                fps: 24,
                stage_width: 80,
                stage_height: 64,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![scene_layer()],
            }],
        };
        child.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 1,
            frame: 0,
            source: "kernel = update(kernel)\n".into(),
        });
        // This would destroy the persistent state if a scene switch restarted
        // the child movie's q0lang graph as a second game kernel.
        child
            .runtime
            .project_graph
            .nodes
            .push(ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "wrong_kernel".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::Embedded(b"kernel = 0\n".to_vec()),
            });
        let child_bytes = q0s_format::write_q0s_v2(&child).expect("serialize child scene");

        let mut root = ProjectV2 {
            meta: ProjectMeta {
                name: "root game".into(),
                fps: 24,
                stage_width: 64,
                stage_height: 64,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: Vec::new(),
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: String::new(),
                layers: vec![scene_layer()],
            }],
        };
        root.runtime.project_graph.nodes.extend([
            ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "game".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::Embedded(
                    b"import q0.scene\nkernel = 40\npb func update x {\n  return x + 1\n}\n"
                        .to_vec(),
                ),
            },
            ProjectDependencyNode {
                node_id: 2,
                parent_node_id: None,
                alias: "room2".into(),
                kind: ProjectDependencyKind::Movie,
                source: ProjectDependencySource::Embedded(child_bytes),
            },
        ]);
        root.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 1,
            frame: 0,
            source: "kernel = update(kernel)\nq0scene.switch! \"room2\"\n".into(),
        });

        let bytes = q0s_format::write_q0s_v2(&root).expect("serialize root game");
        let mut player = Player::from_bytes(&bytes).expect("load bundled game");
        assert_eq!(player.active_scene_alias(), Some("room2"));
        assert_eq!(player.scene_generation(), 1);
        assert_eq!(
            player.project_v2().expect("active v2").meta.name,
            "room two"
        );
        assert_eq!(
            player.q0lang.as_ref().expect("game kernel").vars["kernel"],
            q0s_format::q0lang::runtime::RuntimeValue::Number(42.0),
            "root frame increments to 41, child frame increments the SAME runtime to 42; child kernel=0 must not run"
        );

        player.tick(1.0 / 24.0);
        assert_eq!(
            player.q0lang.as_ref().expect("game kernel").vars["kernel"],
            q0s_format::q0lang::runtime::RuntimeValue::Number(43.0),
            "the child scene keeps calling the function defined only by the root kernel"
        );
    }

    #[test]
    fn entry_function_bytecode_is_callable_from_later_frame_script() {
        let bytes = q0s_v2_with_entry_and_frame_scripts(
            "pb func plus_one x {\n  return x + 1\n}\n",
            3,
            &[(1, 1, "result = plus_one(9)\n")],
        );
        let mut player = Player::from_bytes(&bytes).expect("load qvm function player");
        assert!(runtime_var(&player, "result").is_none());
        player.tick(1.0 / 24.0);
        assert_eq!(player.current_frame(), 1);
        assert_eq!(runtime_var(&player, "result").as_deref(), Some("10"));
        assert!(player.initial_script_diagnostics().is_empty());
    }

    #[test]
    fn stage_pose_picks_the_mirrored_frame_and_handles_secondary_input() {
        use q0s_format::v2::{Asset, BitmapAsset, InstanceKey, Target};
        let mut project = q0s_format::parse_q0s_v2(&q0s_v2_game_fixture("")).unwrap();
        project.runtime.frame_scripts.clear();
        project.runtime.project_graph.nodes.clear();
        project.assets.push(Asset::Bitmap(BitmapAsset {
            asset_id: 2,
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0].into(),
        }));
        let child = &mut project.q0rgs[1];
        child.frame_count = 2;
        let mut bitmap = child.layers[0].placements[0].clone();
        bitmap.instance_id = 23;
        bitmap.frame = 1;
        bitmap.target = Target::Asset(2);
        child.layers[0].placements.push(bitmap);
        let mut other = project.q0rgs[0].layers[0].placements[0].clone();
        other.instance_id = 12;
        project.q0rgs[0].layers[0].placements.push(other);
        project.q0rgs[0].script = r#"import q0.input
import q0.mouse
import q0.scene
q0scene.pose! "player", 40, 20, -10, 10, 0, 1, 1
q0scene.pose! 12, 55, 40, 1, 1, 0, 0, 1
pb func right target {
  game.hit = q0scene.hit(11, mouse.x, mouse.y)
}
pb func pressed key {
  game.key = key
  if input.ctrl {
    q0scene.hide! 11
  }
}
listen mouse.right right
listen key.down pressed"#
            .into();
        let mut player = Player::from_project_v2(project).unwrap();
        player.tick(1.0 / 24.0);
        let mut pixels = vec![0; 100 * 100 * 4];
        player.render_with_quality(&mut pixels, 100, 100, 1);
        let pixel = |x: usize, y: usize| (x + y * 100) * 4;
        assert_eq!(pixels[pixel(35, 25) + 1], 0);
        assert_eq!(pixels[pixel(25, 25) + 1], 255);
        assert_eq!(pixels[pixel(60, 45)], 0);
        for (x, expected) in [(25., false), (35., true)] {
            player.dispatch_pointer_event("mouse.right", x, 25., true, 0., 0.);
            assert_eq!(
                player.script_value("game.hit"),
                Some(&RuntimeValue::Bool(expected))
            );
        }
        player.set_modifiers(false, true, false);
        player.dispatch_key_event("F2", true);
        assert_eq!(runtime_var(&player, "game.key").as_deref(), Some("f2"));
        assert_eq!(
            player
                .scene_runtime()
                .instance_alpha(InstanceKey::new(1, 11)),
            0.
        );
        player.render_with_quality(&mut pixels, 100, 100, 1);
        assert_eq!(pixels[pixel(35, 25) + 1], 255);
        assert_eq!(pixels[pixel(60, 45)], 0);
        assert!(player.initial_script_diagnostics().is_empty());
    }

    #[test]
    fn interactive_one_frame_runtime_ticks_without_play_or_loop() {
        let bytes = q0s_v2_game_fixture(GAME_CONTROLLER);
        let mut player = Player::from_bytes(&bytes).expect("load embedded game");
        player.set_loop_enabled(false);
        player.set_playing(false);
        let before = player
            .runtime_instance_metrics("player")
            .expect("before metrics");

        player.set_input_state(false, true, false);
        player.tick(1.0 / 24.0);
        let after = player
            .runtime_instance_metrics("player")
            .expect("after metrics");

        assert_eq!(
            player.current_frame(),
            0,
            "game clock must not invent timeline frames"
        );
        assert!(!player.is_playing(), "timeline transport stays paused");
        assert!(
            after.x > before.x + 1.0,
            "input must run while transport is paused: before={before:?} after={after:?}"
        );
    }

    #[test]
    fn interactive_one_frame_runtime_does_not_stop_at_timeline_end() {
        let bytes = q0s_v2_game_fixture(GAME_CONTROLLER);
        let mut player = Player::from_bytes(&bytes).expect("load embedded game");
        player.set_loop_enabled(false);
        player.set_playing(true);
        player.set_input_state(false, true, false);

        player.tick(3.0 / 24.0);

        assert!(
            player.is_playing(),
            "one-frame game has no authored frame to advance past"
        );
        assert_eq!(player.current_frame(), 0);
        assert!(
            player
                .runtime_instance_metrics("player")
                .expect("metrics")
                .x
                > 20.0,
            "game runtime must keep ticking on frame zero"
        );
    }

    #[test]
    fn embedded_q0lang_game_moves_jumps_and_clamps_named_instance_to_stage() {
        let bytes = q0s_v2_game_fixture(GAME_CONTROLLER);
        let mut player = Player::from_bytes(&bytes).expect("load embedded game");
        assert!(player.uses_game_input());
        assert!(
            player.initial_script_diagnostics().is_empty(),
            "{:?}",
            player.initial_script_diagnostics()
        );
        let authored_x = player.project_v2().unwrap().q0rgs[0].layers[0].placements[0]
            .transform
            .tx;
        assert_eq!(authored_x, 20.0);

        // Gravity settles the symbol exactly on the stage floor.
        player.set_input_state(false, false, false);
        player.tick(20.0 / 24.0);
        let floor = player
            .runtime_instance_metrics("player")
            .expect("floor metrics");
        assert!((floor.bottom - 100.0).abs() < 0.01, "{floor:?}");

        // Right and left movement clamp the visible body, not merely its transform origin.
        player.set_input_state(false, true, false);
        player.tick(40.0 / 24.0);
        let right = player
            .runtime_instance_metrics("player")
            .expect("right wall metrics");
        assert!((right.right - 100.0).abs() < 0.01, "{right:?}");
        assert!(right.left >= -0.01, "{right:?}");

        let mut right_pixels = vec![0; 100 * 100 * 4];
        player.render_with_quality(&mut right_pixels, 100, 100, 1);

        player.set_input_state(true, false, false);
        player.tick(40.0 / 24.0);
        let left = player
            .runtime_instance_metrics("player")
            .expect("left wall metrics");
        assert!(left.left.abs() < 0.01, "{left:?}");
        assert!(left.right <= 100.01, "{left:?}");

        let mut left_pixels = vec![0; 100 * 100 * 4];
        player.render_with_quality(&mut left_pixels, 100, 100, 1);
        assert_ne!(
            right_pixels, left_pixels,
            "runtime transform must reach raster output"
        );

        // One rising jump edge launches upward; holding jump does not retrigger in mid-air.
        player.set_input_state(false, false, false);
        player.tick(1.0 / 24.0);
        let grounded = player
            .runtime_instance_metrics("player")
            .expect("grounded metrics");
        assert!((grounded.bottom - 100.0).abs() < 0.01);
        player.set_input_state(false, false, true);
        player.tick(1.0 / 24.0);
        let airborne = player
            .runtime_instance_metrics("player")
            .expect("airborne metrics");
        assert!(airborne.bottom < grounded.bottom - 1.0, "{airborne:?}");
        player.tick(30.0 / 24.0);
        let landed = player
            .runtime_instance_metrics("player")
            .expect("landed metrics");
        assert!((landed.bottom - 100.0).abs() < 0.01, "{landed:?}");

        // Runtime motion is an overlay: the authored movie is untouched.
        assert_eq!(
            player.project_v2().unwrap().q0rgs[0].layers[0].placements[0]
                .transform
                .tx,
            authored_x
        );
    }

    #[test]
    fn frame_script_fires_when_playback_enters_frame() {
        let bytes = q0s_v2_with_frame_scripts(3, &[(1, 1, "entered = 1\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        assert!(runtime_var(&player, "entered").is_none());
        player.tick(1.0 / 24.0);
        assert_eq!(player.current_frame(), 1);
        assert_eq!(runtime_var(&player, "entered").as_deref(), Some("1"));
    }

    #[test]
    fn loop_reenters_frame_zero_and_refires_its_script() {
        let bytes = q0s_v2_with_frame_scripts(2, &[(0, 1, "broken signal\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        let initial = player.initial_script_diagnostics().len();
        assert!(
            initial > 0,
            "frame zero diagnostic proves initial execution"
        );
        player.tick(2.0 / 24.0);
        assert_eq!(player.current_frame(), 0);
        assert!(
            player.initial_script_diagnostics().len() > initial,
            "loop entry must execute frame zero again"
        );
    }

    #[test]
    fn runtime_goto_runs_destination_but_skips_intermediate_frame_scripts() {
        let bytes = q0s_v2_with_frame_scripts(
            5,
            &[
                (1, 1, "gorun! 3\n"),
                (2, 1, "middle = 1\n"),
                (3, 1, "destination = 1\n"),
            ],
        );
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        player.seek_to_frame(1);
        assert_eq!(player.current_frame(), 3);
        assert!(runtime_var(&player, "middle").is_none());
        assert_eq!(runtime_var(&player, "destination").as_deref(), Some("1"));
    }

    #[test]
    fn backward_runtime_goto_runs_destination_frame_script() {
        let bytes = q0s_v2_with_frame_scripts(5, &[(1, 1, "back = 1\n"), (3, 1, "gostop! 1\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        player.seek_to_frame(3);
        assert_eq!(player.current_frame(), 1);
        assert_eq!(runtime_var(&player, "back").as_deref(), Some("1"));
        assert!(!player.is_playing());
    }

    #[test]
    fn same_frame_scripts_run_in_deterministic_layer_order() {
        let bytes = q0s_v2_with_frame_scripts(3, &[(1, 2, "order = 2\n"), (1, 1, "order = 1\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        player.seek_to_frame(1);
        assert_eq!(runtime_var(&player, "order").as_deref(), Some("2"));
    }

    #[test]
    fn self_jump_is_stopped_by_frame_transition_budget() {
        let bytes = q0s_v2_with_frame_scripts(3, &[(1, 1, "gorun! 1\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load frame-script player");
        player.seek_to_frame(1);
        assert_eq!(player.current_frame(), 1);
        assert!(player
            .initial_script_diagnostics()
            .iter()
            .any(|diagnostic| { diagnostic.message.contains("transition budget exceeded") }));
    }

    #[test]
    fn recursive_scene_entry_is_stopped_by_shared_transition_budget() {
        let bytes = q0s_v2_with_entry_script("", 2);
        let mut player = Player::from_bytes(&bytes).expect("load player");
        let mut scene = player.project_v2().expect("project").clone();
        scene.q0rgs[0].script = "q0scene.switch! \"loop\"\n".into();
        player
            .scene_library
            .insert("loop".into(), std::sync::Arc::new(scene));
        let mut budget = 4;
        player.switch_to_bundled_scene("loop", &mut budget);
        assert_eq!(budget, 0);
        assert_eq!(player.scene_generation(), 4);
        assert!(!player.is_playing());
        assert!(player
            .initial_script_diagnostics()
            .iter()
            .any(|diagnostic| {
                diagnostic
                    .message
                    .contains("scene transition budget exceeded")
            }));
    }

    #[test]
    fn scene_switch_and_frame_jump_consume_the_same_budget() {
        let bytes = q0s_v2_with_entry_script("", 2);
        let mut player = Player::from_bytes(&bytes).expect("load player");
        let mut scene = player.project_v2().expect("project").clone();
        scene.q0rgs[0].script = "gostop! 1\n".into();
        player
            .scene_library
            .insert("next".into(), std::sync::Arc::new(scene));
        let mut budget = 1;
        player.switch_to_bundled_scene("next", &mut budget);
        assert_eq!(budget, 0);
        assert_eq!(player.current_frame(), 0);
        assert_eq!(player.scene_generation(), 1);
        assert!(player
            .initial_script_diagnostics()
            .iter()
            .any(|diagnostic| {
                diagnostic
                    .message
                    .contains("frame-script transition budget exceeded")
            }));
    }

    #[test]
    fn v2_entry_q0lang_gostop_runs_on_load() {
        let bytes = q0s_v2_with_entry_script("gostop! 2\n", 4);
        let player = Player::from_bytes(&bytes).expect("must parse");

        assert_eq!(player.current_frame(), 2);
        assert!(!player.is_playing());
    }

    #[test]
    fn v2_entry_q0lang_gorun_runs_on_load() {
        let bytes = q0s_v2_with_entry_script("gorun! 3\n", 5);
        let player = Player::from_bytes(&bytes).expect("must parse");

        assert_eq!(player.current_frame(), 3);
        assert!(player.is_playing());
    }

    #[test]
    fn named_timeline_targets_survive_export_and_enter_destination_code() {
        let bytes = q0s_v2_with_entry_script("gostop! \"intro\"\n", 5);
        let mut project = q0s_format::parse_q0s_v2(&bytes).unwrap();
        project
            .runtime
            .frame_labels
            .insert(q0s_format::v2::FrameLabelKey::new(1, 3), "intro".into());
        project
            .runtime
            .frame_scripts
            .push(q0s_format::v2::FrameScript {
                q0rg_id: 1,
                layer_id: 1,
                frame: 3,
                source: "arrived = 42".into(),
            });
        let bytes = q0s_format::write_q0s_v2(&project).unwrap();
        let player = Player::from_bytes(&bytes).unwrap();
        assert_eq!(player.current_frame(), 3);
        assert!(!player.is_playing());
        assert!(player.initial_script_diagnostics().is_empty());
        assert_eq!(
            player.q0lang.as_ref().unwrap().vars["arrived"],
            RuntimeValue::Number(42.0)
        );
    }

    #[test]
    fn missing_frame_labels_report_a_diagnostic_without_changing_playback() {
        let bytes = q0s_v2_with_entry_script("gostop! 1\ngorun! \"missing\"\n", 5);
        let player = Player::from_bytes(&bytes).unwrap();
        assert_eq!(player.current_frame(), 1);
        assert!(!player.is_playing());
        assert!(player
            .initial_script_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unknown frame label `missing`")));
    }

    #[test]
    fn named_numeric_labels_take_precedence_over_legacy_numeric_strings() {
        let bytes = q0s_v2_with_entry_script("gostop! \"2\"\n", 5);
        assert_eq!(Player::from_bytes(&bytes).unwrap().current_frame(), 2);
        let mut project = q0s_format::parse_q0s_v2(&bytes).unwrap();
        project
            .runtime
            .frame_labels
            .insert(q0s_format::v2::FrameLabelKey::new(1, 4), "2".into());
        assert_eq!(
            Player::from_bytes(&q0s_format::write_q0s_v2(&project).unwrap())
                .unwrap()
                .current_frame(),
            4
        );
    }

    #[test]
    fn entry_script_diagnostics_are_preserved_as_non_fatal_warnings() {
        let bytes = q0s_v2_with_entry_script("gostop 2\n", 4);
        let player = Player::from_bytes(&bytes).expect("movie still opens");

        assert!(!player.initial_script_diagnostics().is_empty());
        let warning = player.initial_script_warning().expect("warning summary");
        assert!(warning.contains("line 1"));
        assert!(warning.contains("must end with"));
    }

    #[test]
    fn oversized_file_is_rejected_before_reading_it() {
        let directory = std::env::temp_dir().join(format!(
            "q0player-large-file-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("create test directory");
        let path = directory.join("oversized.q0s");
        let file = std::fs::File::create(&path).expect("create sparse test file");
        file.set_len(MAX_Q0S_FILE_BYTES + 1)
            .expect("extend test file");
        drop(file);

        let error = match Player::from_file(&path) {
            Ok(_) => panic!("oversized file must be rejected"),
            Err(error) => error,
        };

        assert!(matches!(
            error,
            PlayerLoadError::TooLarge {
                size,
                max: MAX_Q0S_FILE_BYTES
            } if size == MAX_Q0S_FILE_BYTES + 1
        ));
        std::fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn direct_seek_supports_backwards_frames() {
        let bytes = q0s_v2_with_entry_script("", 5);
        let mut player = Player::from_bytes(&bytes).expect("must parse");

        player.seek_to_frame(4);
        assert_eq!(player.current_frame(), 4);
        player.seek_to_frame(1);
        assert_eq!(player.current_frame(), 1);
    }

    #[test]
    fn render_writes_bitmap_pixels() {
        let bytes = include_bytes!("../../q0s-format/testdata/one_sprite.q0s");
        let player = Player::from_bytes(bytes).expect("must parse");
        let width = 64_u32;
        let height = 64_u32;
        let mut frame = vec![0_u8; (width * height * 4) as usize];
        player.render(&mut frame, width, height);

        let idx = ((24 * width + 32) * 4) as usize;
        assert_eq!(&frame[idx..idx + 4], &[255, 0, 0, 255]);
    }

    /// Regression: previously `blit_bitmap` did a straight `copy_from_slice`,
    /// so an entirely transparent sprite still erased the background to all
    /// zeros. After the source-over fix, transparent source pixels MUST leave
    /// the destination intact.
    #[test]
    fn transparent_sprite_pixel_preserves_background() {
        use q0s_format::{Background, Bitmap, Header, Movie, Placement, SUPPORTED_VERSION};
        use std::collections::HashMap;

        let bitmap = Bitmap {
            id: 1,
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 0], // fully transparent red
        };
        let mut bitmaps = HashMap::new();
        bitmaps.insert(1, bitmap);

        let movie = Movie {
            header: Header {
                version: SUPPORTED_VERSION,
                fps: 24,
                frame_count: 1,
            },
            background: Background {
                r: 50,
                g: 60,
                b: 70,
                a: 255,
            },
            bitmaps,
            placements_by_frame: vec![vec![Placement {
                frame: 0,
                bitmap_id: 1,
                x: 0,
                y: 0,
                scale_x: 1.0,
                scale_y: 1.0,
            }]],
        };
        let mut player = Player::from_bytes(&q0s_format::write_q0s(&movie).expect("write"))
            .expect("parse roundtrip");
        player.set_playing(false);
        let mut frame = vec![0_u8; 4];
        player.render(&mut frame, 1, 1);
        // Background should be intact — alpha-zero source pixel must NOT punch through.
        assert_eq!(frame, vec![50, 60, 70, 255]);
    }

    fn q0s_v2_with_bend_script(script: &str) -> Vec<u8> {
        use q0s_format::transform::Affine;
        use q0s_format::v2::{
            Anchor, Asset, Layer, Path, Placement as VPlacement, ProjectMeta, ProjectV2, Q0rg,
            Rgba, RigAsset, RigControl, RigControlKind, RigDeformer, Target, Transform2D, Tween,
            Vec2, VectorAsset,
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "bend-runtime".into(),
                fps: 24,
                stage_width: 32,
                stage_height: 20,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                Asset::Vector(VectorAsset {
                    asset_id: 1,
                    paths: vec![Path {
                        closed: true,
                        anchors: vec![
                            Anchor {
                                point: Vec2::new(0.0, -2.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(16.0, -2.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(16.0, 2.0),
                                in_handle: None,
                                out_handle: None,
                            },
                            Anchor {
                                point: Vec2::new(0.0, 2.0),
                                in_handle: None,
                                out_handle: None,
                            },
                        ],
                    }],
                    fill: Some(Rgba {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 255,
                    }),
                    stroke: None,
                }),
                Asset::Rig(RigAsset {
                    asset_id: 2,
                    owner_q0rg_id: 1,
                    nodes: Vec::new(),
                    controls: vec![
                        RigControl {
                            control_id: 1,
                            name: "start".into(),
                            kind: RigControlKind::Position2D,
                            target_node: None,
                            rest_x: 4.0,
                            rest_y: 10.0,
                            rest_value: 0.0,
                            min_value: -100.0,
                            max_value: 100.0,
                            public_in_simple: true,
                        },
                        RigControl {
                            control_id: 2,
                            name: "bend".into(),
                            kind: RigControlKind::Position2D,
                            target_node: None,
                            rest_x: 12.0,
                            rest_y: 10.0,
                            rest_value: 0.0,
                            min_value: -100.0,
                            max_value: 100.0,
                            public_in_simple: true,
                        },
                        RigControl {
                            control_id: 3,
                            name: "end".into(),
                            kind: RigControlKind::Position2D,
                            target_node: None,
                            rest_x: 20.0,
                            rest_y: 10.0,
                            rest_value: 0.0,
                            min_value: -100.0,
                            max_value: 100.0,
                            public_in_simple: true,
                        },
                    ],
                    constraints: Vec::new(),
                    channels: Vec::new(),
                    drivers: Vec::new(),
                    poses: Vec::new(),
                    deformers: vec![RigDeformer::Bend {
                        deformer_id: 1,
                        instance_id: 7,
                        asset_id: 1,
                        bind_transform: Affine {
                            tx: 4.0,
                            ty: 10.0,
                            ..Affine::IDENTITY
                        },
                        axis_start: Vec2::new(0.0, 0.0),
                        axis_end: Vec2::new(16.0, 0.0),
                        start_control: 1,
                        middle_control: 2,
                        end_control: 3,
                    }],
                    pose_drivers: Vec::new(),
                    mirror_pairs: Vec::new(),
                    variants: Vec::new(),
                }),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: script.into(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![VPlacement {
                        pivot: None,
                        instance_id: 7,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D {
                            tx: 4.0,
                            ty: 10.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };
        q0s_format::write_q0s_v2(&project).expect("write bend-runtime q0s")
    }

    #[test]
    fn q0player_deformer_uses_shared_raster_and_q0lang_runtime_override() {
        let baseline_bytes = q0s_v2_with_bend_script("");
        let scripted_bytes =
            q0s_v2_with_bend_script("import q0.rig\nq0rig.position! \"bend\", 12, 4\n");
        let baseline_project =
            q0s_format::parse_q0s_v2(&baseline_bytes).expect("parse baseline bend");
        let baseline = Player::from_bytes(&baseline_bytes).expect("baseline bend player");
        let scripted = Player::from_bytes(&scripted_bytes).expect("scripted bend player");
        let mut baseline_pixels = vec![0_u8; 32 * 20 * 4];
        let mut scripted_pixels = vec![0_u8; 32 * 20 * 4];
        baseline.render_with_quality(&mut baseline_pixels, 32, 20, 1);
        scripted.render_with_quality(&mut scripted_pixels, 32, 20, 1);
        let expected = q0s_format::raster::rasterize_q0rg_frame(
            &baseline_project,
            1,
            0,
            32,
            20,
            1,
            [255, 255, 255, 255],
        );
        assert_eq!(
            baseline_pixels, expected,
            "player baseline diverged from shared deformer raster"
        );
        assert_ne!(
            baseline_pixels, scripted_pixels,
            "runtime bend control did not deform player pixels"
        );
        let scripted_dark_y = scripted_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter_map(|(index, pixel)| (pixel[0..3] != [255, 255, 255]).then_some(index / 32))
            .min()
            .expect("scripted bend painted pixels");
        let baseline_dark_y = baseline_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter_map(|(index, pixel)| (pixel[0..3] != [255, 255, 255]).then_some(index / 32))
            .min()
            .expect("baseline bend painted pixels");
        assert!(scripted_dark_y < baseline_dark_y, "bend did not move silhouette upward: baseline={baseline_dark_y}, scripted={scripted_dark_y}");
    }

    fn q0s_v2_with_variant_script(script: &str) -> Vec<u8> {
        use q0s_format::v2::{
            Anchor, Asset, Layer, Path, Placement as VPlacement, ProjectMeta, ProjectV2, Q0rg,
            Rgba, RigAsset, RigControl, RigControlKind, RigPosePreset, RigPoseValue,
            RigPropertyRef, RigVariantChoice, RigVariantSet, Target, Transform2D, Tween, Vec2,
            VectorAsset,
        };
        let shape = |asset_id: u16, color: Rgba| {
            Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![Path {
                    closed: true,
                    anchors: vec![
                        Anchor {
                            point: Vec2::new(0.0, 0.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(12.0, 0.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(12.0, 8.0),
                            in_handle: None,
                            out_handle: None,
                        },
                        Anchor {
                            point: Vec2::new(0.0, 8.0),
                            in_handle: None,
                            out_handle: None,
                        },
                    ],
                }],
                fill: Some(color),
                stroke: None,
            })
        };
        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "variant-runtime".into(),
                fps: 24,
                stage_width: 24,
                stage_height: 16,
                background_color: q0s_format::v2::Rgba {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                shape(
                    1,
                    Rgba {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                ),
                shape(
                    2,
                    Rgba {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                ),
                Asset::Rig(RigAsset {
                    asset_id: 3,
                    owner_q0rg_id: 1,
                    nodes: Vec::new(),
                    controls: vec![RigControl {
                        control_id: 1,
                        name: "mouth".into(),
                        kind: RigControlKind::Slider,
                        target_node: None,
                        rest_x: 0.0,
                        rest_y: 0.0,
                        rest_value: 0.0,
                        min_value: 0.0,
                        max_value: 1.0,
                        public_in_simple: true,
                    }],
                    constraints: Vec::new(),
                    channels: Vec::new(),
                    drivers: Vec::new(),
                    poses: vec![RigPosePreset {
                        pose_id: 1,
                        name: "red pose".into(),
                        values: vec![RigPoseValue {
                            property: RigPropertyRef::ControlValue(1),
                            value: 1.0,
                        }],
                    }],
                    deformers: Vec::new(),
                    pose_drivers: Vec::new(),
                    mirror_pairs: Vec::new(),
                    variants: vec![RigVariantSet {
                        variant_id: 1,
                        name: "mouths".into(),
                        instance_id: 7,
                        source_control: 1,
                        choices: vec![
                            RigVariantChoice {
                                name: "black".into(),
                                target: Target::Asset(1),
                            },
                            RigVariantChoice {
                                name: "red".into(),
                                target: Target::Asset(2),
                            },
                        ],
                    }],
                }),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![Q0rg {
                q0rg_id: 1,
                name: "Stage".into(),
                frame_count: 1,
                script: script.into(),
                layers: vec![Layer {
                    layer_id: 1,
                    timeline_frame_count: None,
                    name: "art".into(),
                    explicit_keyframes: vec![0],
                    placements: vec![VPlacement {
                        pivot: None,
                        instance_id: 7,
                        frame: 0,
                        target: Target::Asset(1),
                        transform: Transform2D {
                            tx: 5.0,
                            ty: 4.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: Default::default(),
                    }],
                }],
            }],
        };
        q0s_format::write_q0s_v2(&project).expect("write variant-runtime q0s")
    }

    #[test]
    fn q0player_pose_apply_and_reset_are_ephemeral() {
        let bytes = q0s_v2_with_variant_script("");
        let baseline = Player::from_bytes(&bytes).expect("baseline pose player");
        let mut posed = Player::from_bytes(&bytes).expect("posed player");
        posed.apply_rig_pose(1, "red pose", 1.0);
        let mut reset = Player::from_bytes(&bytes).expect("reset pose player");
        reset.apply_rig_pose(1, "red pose", 1.0);
        reset.reset_rig_pose(1, "red pose");
        let mut baseline_pixels = vec![0_u8; 24 * 16 * 4];
        let mut posed_pixels = vec![0_u8; 24 * 16 * 4];
        let mut reset_pixels = vec![0_u8; 24 * 16 * 4];
        baseline.render_with_quality(&mut baseline_pixels, 24, 16, 1);
        posed.render_with_quality(&mut posed_pixels, 24, 16, 1);
        reset.render_with_quality(&mut reset_pixels, 24, 16, 1);
        assert_ne!(baseline_pixels, posed_pixels);
        assert_eq!(baseline_pixels, reset_pixels);
        assert!(posed_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0..3] == [255, 0, 0]));
    }

    #[test]
    fn q0player_variant_switches_same_stable_instance_from_q0lang_value() {
        let baseline_bytes = q0s_v2_with_variant_script("");
        let scripted_bytes =
            q0s_v2_with_variant_script("import q0.rig\nq0rig.value! \"mouth\", 1\n");
        let baseline = Player::from_bytes(&baseline_bytes).expect("baseline variant player");
        let scripted = Player::from_bytes(&scripted_bytes).expect("scripted variant player");
        let mut baseline_pixels = vec![0_u8; 24 * 16 * 4];
        let mut scripted_pixels = vec![0_u8; 24 * 16 * 4];
        baseline.render_with_quality(&mut baseline_pixels, 24, 16, 1);
        scripted.render_with_quality(&mut scripted_pixels, 24, 16, 1);
        assert_ne!(
            baseline_pixels, scripted_pixels,
            "variant control did not switch rendered target"
        );
        assert!(baseline_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0..3] == [0, 0, 0]));
        assert!(scripted_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0..3] == [255, 0, 0]));
    }

    /// A box drawn as a line, a bone, and a soul symbol inside the box:
    /// layers "walls", "bones" and "soul", bottom to top.
    fn q0s_v2_bullet_box_fixture(setup: &str, tick: &str) -> Vec<u8> {
        use q0s_format::geom::{CapShape, JoinShape};
        use q0s_format::v2::{
            Anchor, Asset, FrameScript, InstanceKey, Layer, Path, Placement, ProjectDependencyKind,
            ProjectDependencyNode, ProjectDependencySource, ProjectMeta, ProjectV2, Q0rg, Rgba,
            Stroke, Target, Transform2D, Tween, Vec2, VectorAsset,
        };
        let rect = |width: f32, height: f32| Path {
            closed: true,
            anchors: [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)]
                .into_iter()
                .map(|(x, y)| Anchor {
                    point: Vec2::new(x, y),
                    in_handle: None,
                    out_handle: None,
                })
                .collect(),
        };
        let ink = Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 255,
        };
        let vector = |asset_id, path, fill, stroke| {
            Asset::Vector(VectorAsset {
                asset_id,
                paths: vec![path],
                fill,
                stroke,
            })
        };
        let place = |instance_id, target, tx, ty| Placement {
            pivot: None,
            instance_id,
            frame: 0,
            target,
            transform: Transform2D {
                tx,
                ty,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        };
        let layer = |layer_id, name: &str, placement| Layer {
            layer_id,
            timeline_frame_count: None,
            name: name.into(),
            explicit_keyframes: vec![0],
            placements: vec![placement],
        };
        let mut project = ProjectV2 {
            meta: ProjectMeta {
                name: "bullet-box".into(),
                fps: 30,
                stage_width: 200,
                stage_height: 200,
                background_color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                vector(1, rect(10.0, 10.0), Some(ink), None),
                vector(
                    2,
                    rect(100.0, 100.0),
                    None,
                    Some(Stroke {
                        color: ink,
                        width: 4.0,
                        cap: CapShape::Round,
                        join: JoinShape::Miter,
                    }),
                ),
                vector(3, rect(10.0, 40.0), Some(ink), None),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![
                Q0rg {
                    q0rg_id: 1,
                    name: "Stage".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![
                        layer(1, "walls", place(1, Target::Asset(2), 50.0, 50.0)),
                        layer(2, "bones", place(2, Target::Asset(3), 120.0, 60.0)),
                        layer(3, "soul", place(11, Target::Q0rg(2), 95.0, 95.0)),
                    ],
                },
                Q0rg {
                    q0rg_id: 2,
                    name: "Soul".into(),
                    frame_count: 1,
                    script: String::new(),
                    layers: vec![layer(4, "heart", place(22, Target::Asset(1), 0.0, 0.0))],
                },
            ],
        };
        project
            .runtime
            .instance_names
            .insert(InstanceKey::new(1, 11), "soul".to_string());
        project
            .runtime
            .project_graph
            .nodes
            .push(ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "fight".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::Embedded(setup.as_bytes().to_vec()),
            });
        project.runtime.frame_scripts.push(FrameScript {
            q0rg_id: 1,
            layer_id: 3,
            frame: 0,
            source: tick.into(),
        });
        q0s_format::write_q0s_v2(&project).expect("write bullet box fixture")
    }

    #[test]
    fn layer_questions_see_drawn_shapes_and_where_the_script_moved_things() {
        let setup = r#"import q0.layer
start_bones = q0layer.touches("bones", "soul")
on_line = q0layer.hit("walls", 51, 100)
in_box = q0layer.hit("walls", 100, 100)
on_bone = q0layer.hit("bones", 125, 70)
near_bone = q0layer.circle("bones", 108, 70, 3)
box_bone = q0layer.box("bones", 0, 65, 121, 2)
what = q0layer.which("bones", "soul")
soul.x = 118
moved_bones = q0layer.touches("bones", "soul")
moved_what = q0layer.which("bones", "soul")
top_row = q0layer.count(1)
walls_row = q0layer.hit(3, 51, 100)
"#;
        let bytes = q0s_v2_bullet_box_fixture(setup, "");
        let player = Player::from_bytes(&bytes).expect("load bullet box");
        assert!(
            player.initial_script_diagnostics().is_empty(),
            "{:?}",
            player.initial_script_diagnostics()
        );
        for (name, expected) in [
            ("start_bones", "false"),
            ("on_line", "true"),
            ("in_box", "false"),
            ("on_bone", "true"),
            ("near_bone", "false"),
            ("box_bone", "true"),
            ("what", "null"),
            ("moved_bones", "true"),
            ("moved_what", "drawing"),
            ("top_row", "1"),
            ("walls_row", "true"),
        ] {
            assert_eq!(
                runtime_var(&player, name).as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn a_solid_layer_stops_an_instance_at_its_line() {
        let setup = "import q0.input\nimport q0.layer\nq0layer.solid! \"walls\", \"soul\"\n";
        let tick = "soul.x = soul.x + 100\n";
        let bytes = q0s_v2_bullet_box_fixture(setup, tick);
        let mut player = Player::from_bytes(&bytes).expect("load bullet box");
        player.set_playing(false);
        player.tick(1.0 / 30.0);
        let soul = player.runtime_instance_metrics("soul").expect("soul");
        // The box's line is 4 wide around x = 150: the soul stops at 148.
        assert!(
            soul.right <= 148.5 && soul.right > 146.0,
            "soul went to {soul:?}"
        );
        // Without the wall it would have gone through.
        let free = q0s_v2_bullet_box_fixture("import q0.input\n", tick);
        let mut free = Player::from_bytes(&free).expect("load free box");
        free.tick(1.0 / 30.0);
        assert!(free.runtime_instance_metrics("soul").expect("soul").left > 150.0);
    }

    #[test]
    fn scripts_hide_move_and_fade_whole_layers() {
        let setup = r#"import q0.layer
q0layer.hide! "bones"
hidden_seen = q0layer.visible("bones")
soul.x = 118
hidden_hit = q0layer.touches("bones", "soul")
"#;
        let bytes = q0s_v2_bullet_box_fixture(setup, "");
        let player = Player::from_bytes(&bytes).expect("load bullet box");
        // Commands land after the script that gave them.
        assert_eq!(runtime_var(&player, "hidden_seen").as_deref(), Some("true"));
        assert_eq!(runtime_var(&player, "hidden_hit").as_deref(), Some("true"));
        let layers = player.scene_runtime();
        let look = layers.layer_look(player.project_v2().unwrap(), 1, 2);
        assert!(!look.visible);

        let tick = r#"if not moved {
  q0layer.move! "bones", -100, 0
  q0layer.alpha! "walls", 0.5
  moved = true
} else {
  bone_hit = q0layer.hit("bones", 25, 70)
  old_hit = q0layer.hit("bones", 125, 70)
}
"#;
        let bytes = q0s_v2_bullet_box_fixture("import q0.input\nmoved = false\n", tick);
        let mut player = Player::from_bytes(&bytes).expect("load bullet box");
        player.tick(1.0 / 30.0);
        assert_eq!(runtime_var(&player, "bone_hit").as_deref(), Some("true"));
        assert_eq!(runtime_var(&player, "old_hit").as_deref(), Some("false"));
        let project = player.project_v2().unwrap();
        let walls = player.scene_runtime().layer_look(project, 1, 1);
        assert_eq!(walls.alpha, 0.5);
        let mut pixels = vec![0_u8; 200 * 200 * 4];
        player.render_with_quality(&mut pixels, 200, 200, 1);
        // Red ink on white: the green channel says how much ink is there.
        let at = |x: usize, y: usize| pixels[(y * 200 + x) * 4 + 1];
        assert!(at(25, 80) < 50, "the bone moved left");
        assert!(at(125, 80) > 200, "nothing stays where it was");
        let line = at(50, 120);
        assert!(
            (90..170).contains(&line),
            "the walls are half see-through: {line}"
        );
    }

    #[test]
    fn the_q0app_example_in_the_docs_parses() {
        let docs = include_str!("../../docs/q0lang/builtins.md");
        let start = docs.find("## q0.app").expect("q0.app section");
        // Line endings differ between checkouts (autocrlf), so the fence's
        // line ends wherever its newline is.
        let example = docs[start..]
            .split("```q0lang")
            .nth(1)
            .and_then(|rest| rest.split_once('\n'))
            .and_then(|(_, rest)| rest.split("```").next())
            .expect("an example");
        let program = q0s_format::q0lang::parser::parse(example);
        assert!(program.diagnostics.is_empty(), "{:?}", program.diagnostics);
    }

    #[test]
    fn scripts_save_log_and_open_links_through_q0app() {
        let bytes = q0s_v2_with_entry_script(
            r#"import q0.app
q0app.save! "best", 42
q0app.log! "saved", 42
q0app.open! "https://q0id.com"
q0app.open! "file:///etc/passwd"
"#,
            1,
        );
        let mut player = Player::from_bytes(&bytes).expect("app script");
        let requests = player.take_window_requests();
        assert!(requests.contains(&WindowCommand::AppSave {
            key: "best".into(),
            value: RuntimeValue::Number(42.0),
        }));
        assert!(requests.contains(&WindowCommand::AppLog("saved 42".into())));
        assert!(requests.contains(&WindowCommand::AppOpen("https://q0id.com".into())));
        assert!(
            !requests.iter().any(
                |request| matches!(request, WindowCommand::AppOpen(url) if url.starts_with("file:"))
            ),
            "only web pages open"
        );
        player.tick(1.0 / 30.0);
        assert_eq!(runtime_var(&player, "save.best").as_deref(), Some("42"));
        assert_eq!(
            runtime_var(&player, "app.platform").as_deref(),
            Some(crate::PLATFORM)
        );
        assert_eq!(
            runtime_var(&player, "app.packaged").as_deref(),
            Some("false")
        );
    }

    #[test]
    fn scripts_choose_what_fills_the_window_around_the_movie() {
        use q0s_format::q0lang::runtime::Backdrop;
        let bytes = q0s_v2_with_entry_script(
            r##"import q0.window
q0window.background! "#102030"
q0window.background! "stage"
q0window.background! 255, 0, 8
q0window.background! null
q0window.background! "nonsense"
q0window.background! 300, 0, 0
"##,
            1,
        );
        let mut player = Player::from_bytes(&bytes).expect("background script");
        let backgrounds: Vec<_> = player
            .take_window_requests()
            .into_iter()
            .filter_map(|request| match request {
                WindowCommand::Background(choice) => Some(choice),
                _ => None,
            })
            .collect();
        assert_eq!(
            backgrounds,
            [
                Backdrop::Color([0x10, 0x20, 0x30]),
                Backdrop::Stage,
                Backdrop::Color([255, 0, 8]),
                Backdrop::Default,
            ],
            "bad colours are reported, not applied"
        );
    }

    #[test]
    fn scripts_change_window_icon_and_system_frame() {
        let bytes = q0s_v2_with_entry_script(
            r#"import q0.window
q0window.icon! "app_icon"
q0window.decorations! false
q0window.titlebar! true
q0window.icon! null
"#,
            1,
        );
        let mut player = Player::from_bytes(&bytes).expect("window script");
        assert_eq!(
            player.take_window_requests(),
            vec![
                WindowCommand::Icon(Some("app_icon".into())),
                WindowCommand::Decorations(false),
                WindowCommand::Decorations(true),
                WindowCommand::Icon(None),
            ]
        );
    }

    #[test]
    fn scripts_ask_the_window_to_move_size_and_hide_the_player() {
        let setup = r#"import q0.window
q0window.ui! false
q0window.hotkeys! "off"
q0window.size! 640, 480
seen_width = window.width
window.x = window.x + 30
"#;
        let bytes = q0s_v2_bullet_box_fixture(setup, "");
        let mut player = Player::from_bytes(&bytes).expect("load bullet box");
        let requests = player.take_window_requests();
        assert_eq!(
            requests,
            vec![
                WindowCommand::Move { x: 30.0, y: 0.0 },
                WindowCommand::Ui(false),
                WindowCommand::Hotkeys(false),
                WindowCommand::Size {
                    width: 640.0,
                    height: 480.0
                },
            ]
        );
        assert_eq!(runtime_var(&player, "seen_width").as_deref(), Some("0"));
        assert!(player.take_window_requests().is_empty());
        player.set_window_info(WindowInfo {
            x: 100.0,
            y: 50.0,
            width: 640.0,
            height: 480.0,
            screen_width: 1920.0,
            screen_height: 1080.0,
            fullscreen: false,
            ui: false,
        });
        player.dispatch_pointer_event("mouse.move", 0.0, 0.0, true, 0.0, 0.0);
        assert_eq!(
            runtime_var(&player, "screen.width").as_deref(),
            Some("1920")
        );
        assert!(player.take_window_requests().is_empty());
    }

    #[test]
    fn tick_handlers_run_every_frame_while_the_timeline_plays() {
        // Dotted names are shared, so a function can count with them.
        let setup = "import q0.time\ng.ticks = 0\npb func count target {\n  g.ticks = g.ticks + 1\n}\nlisten time.tick count\n";
        let bytes =
            q0s_v2_with_entry_and_frame_scripts(setup, 10, &[(3, 1, "at_three = g.ticks\n")]);
        let mut player = Player::from_bytes(&bytes).expect("load");
        assert_eq!(runtime_var(&player, "g.ticks").as_deref(), Some("0"));
        for _ in 0..5 {
            player.tick(1.0 / 24.0);
        }
        assert_eq!(runtime_var(&player, "g.ticks").as_deref(), Some("5"));
        // Frame code of a frame runs before that frame's tick.
        assert_eq!(runtime_var(&player, "at_three").as_deref(), Some("2"));
        player.set_playing(false);
        player.tick(1.0 / 24.0);
        assert_eq!(
            runtime_var(&player, "g.ticks").as_deref(),
            Some("5"),
            "a paused movie rests"
        );
    }

    #[test]
    fn script_jumps_bump_audio_sync_generation_and_overlapping_clips_load() {
        let bytes = q0s_v2_with_entry_and_frame_scripts(
            "",
            10,
            &[
                (2, 1, "import q0.timeline\ngorun! 5\n"),
                (6, 1, "import q0.timeline\nstop!\n"),
            ],
        );
        let mut player = Player::from_bytes(&bytes).expect("load");
        let gen0 = player.audio_sync_generation();
        player.tick(1.0 / 24.0); // frame 1
        assert_eq!(player.current_frame(), 1);
        assert_eq!(player.audio_sync_generation(), gen0);
        player.tick(1.0 / 24.0); // frame 2 -> gorun! 5
        assert_eq!(player.current_frame(), 5);
        assert!(player.is_playing());
        assert!(
            player.audio_sync_generation() > gen0,
            "script frame jump must bump audio_sync_generation"
        );
        player.tick(1.0 / 24.0); // frame 6 -> stop!
        assert_eq!(player.current_frame(), 6);
        assert!(!player.is_playing());

        // Overlapping audio clips on one layer must load and mix cleanly in q0s.
        let mut project =
            q0s_format::parse_q0s_v2(&q0s_v2_with_timeline_audio(false)).expect("parse fixture");
        let second = project.audio_clips[0];
        project.audio_clips.push(second);
        let q0s = q0s_format::write_q0s_v2(&project).expect("write overlapping q0s");
        let player = Player::from_bytes(&q0s).expect("load overlapping audio q0s");
        let timeline = player.audio_timeline().expect("overlapping audio timeline");
        assert_eq!(timeline.clips.len(), 2);
        let clip_start = u64::from(PLAYER_AUDIO_SAMPLE_RATE) / 24;
        assert!(
            (sample_audio_timeline(&timeline, clip_start, 0) - 0.5).abs() < 0.01,
            "two identical overlapping 0.25 clips should mix to 0.5"
        );
    }

    /// Run with Q0PLAYER_TEST_Q0S=path/to/madness4.q0s cargo test -p q0player --lib madness_combat_4_preloader_and_play_button_work -- --ignored --nocapture
    #[test]
    #[ignore]
    fn madness_combat_4_preloader_and_play_button_work() {
        let Ok(path) = std::env::var("Q0PLAYER_TEST_Q0S") else {
            return;
        };
        let mut player = Player::from_file(std::path::Path::new(&path)).expect("load madness 4");
        assert!(player.has_audio_timeline(), "must have timeline audio");
        assert!(player.is_playing());
        let dt = 1.0 / player.fps() as f32;
        let gen0 = player.audio_sync_generation();
        // Run frames 0..70 (frame 62 jumps to frame 65, Sprite 42 stops on frame 65!).
        for _ in 0..80 {
            player.tick(dt);
        }
        println!(
            "after preloader: frame={}, playing={}, audio_gen={}->{}, diags={:?}",
            player.current_frame(),
            player.is_playing(),
            gen0,
            player.audio_sync_generation(),
            player.initial_script_diagnostics()
        );
        assert_eq!(
            player.current_frame(),
            65,
            "preloader must land on Play screen frame 65"
        );
        assert!(
            !player.is_playing(),
            "Sprite 42 must pause main timeline on frame 65"
        );
        assert!(
            player.audio_sync_generation() > gen0,
            "frame 62 -> 65 jump must bump audio sync"
        );
        assert!(
            player.initial_script_diagnostics().is_empty(),
            "unexpected script diagnostics: {:?}",
            player.initial_script_diagnostics()
        );
        assert!(
            player.uses_mouse_events(),
            "Play button must enable mouse events"
        );

        // Find the Play button on stage by scanning a coarse grid for hover!
        let (stage_w, stage_h) = {
            let p = player.project_v2().unwrap();
            (p.meta.stage_width as f32, p.meta.stage_height as f32)
        };
        let mut found = None;
        'scan: for gy in 1..20 {
            for gx in 1..20 {
                let x = stage_w * gx as f32 / 20.0;
                let y = stage_h * gy as f32 / 20.0;
                player.dispatch_pointer_event("mouse.move", x, y, true, 0.0, 0.0);
                if player.is_hovering_clickable() {
                    found = Some((x, y));
                    break 'scan;
                }
            }
        }
        let (bx, by) = found.expect("must find clickable Play button on frame 65");
        println!("found Play button at ({bx:.1}, {by:.1})");
        player.dispatch_pointer_event("mouse.down", bx, by, true, 0.0, 0.0);
        player.dispatch_pointer_event("mouse.up", bx, by, true, 0.0, 0.0);
        player.dispatch_pointer_event("mouse.click", bx, by, true, 0.0, 0.0);
        assert!(
            player.is_playing(),
            "clicking Play button must resume playback"
        );
        for _ in 0..20 {
            player.tick(dt);
        }
        println!(
            "after clicking Play + 20 ticks: frame={}, playing={}, diags={:?}",
            player.current_frame(),
            player.is_playing(),
            player.initial_script_diagnostics()
        );
        assert!(
            player.current_frame() >= 80,
            "movie must continue past frame 65 into the cartoon, got frame {}",
            player.current_frame()
        );
        assert!(player.is_playing());
        assert!(player.initial_script_diagnostics().is_empty());
    }

    /// Run with Q0PLAYER_TEST_Q0S=path/to/mc10.q0s cargo test --release -p q0player --lib madness_combat_10_preloader_vcam_and_perf -- --ignored --nocapture
    #[test]
    #[ignore]
    fn madness_combat_10_preloader_vcam_and_perf() {
        let Ok(path) = std::env::var("Q0PLAYER_TEST_Q0S") else {
            return;
        };
        let t_load = std::time::Instant::now();
        let mut player = Player::from_file(std::path::Path::new(&path)).expect("load mc10");
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
        let (stage_w, stage_h, cam_enabled, cam_keys, main_layers) = {
            let p = player.project_v2().unwrap();
            (
                p.meta.stage_width as f32,
                p.meta.stage_height as f32,
                p.runtime.camera.enabled,
                p.runtime.camera.keys.len(),
                p.q0rgs[0].layers.len(),
            )
        };
        println!(
            "MC10 loaded in {load_ms:.1}ms: main_layers={main_layers}, cam_enabled={cam_enabled}, cam_keys={cam_keys}, frame={}, playing={}, diags={:?}",
            player.current_frame(),
            player.is_playing(),
            player.initial_script_diagnostics()
        );
        // Verify the Newgrounds PLAY button is visibly rendered at (416, 324) on frame 0
        // (i.e. not clipped away by a later-frame clip_depth reusing depth 7).
        {
            let p = player.project_v2().unwrap();
            let rgba = q0s_format::raster::rasterize_q0rg_frame_with_runtime_state(
                p,
                p.meta.entry_q0rg_id,
                0,
                640,
                360,
                1,
                [0, 0, 0, 255],
                player.rig_runtime_overrides(),
                player.scene_runtime(),
            );
            let mut play_bright_pixels = 0usize;
            for y in 310..345 {
                for x in 385..470 {
                    let i = (y * 640 + x) * 4;
                    if rgba[i] > 120 && rgba[i] > rgba[i + 2].saturating_add(40)
                        || (rgba[i] > 200 && rgba[i + 1] > 200 && rgba[i + 2] > 200)
                    {
                        play_bright_pixels += 1;
                    }
                }
            }
            assert!(
                play_bright_pixels > 400,
                "Newgrounds PLAY button must be visible on frame 0 (found only {play_bright_pixels} pixels)"
            );
        }
        assert!(
            cam_enabled && cam_keys > 10,
            "V-Cam should produce native CameraTrack keys"
        );
        assert_eq!(
            player.current_frame(),
            0,
            "APIConnector should hold on frame 0"
        );
        assert!(
            !player.is_playing(),
            "APIConnector should pause root until Play is clicked"
        );
        assert!(
            player.initial_script_diagnostics().is_empty(),
            "unexpected script diagnostics: {:?}",
            player.initial_script_diagnostics()
        );
        assert!(
            player.uses_mouse_events(),
            "Play button must enable mouse events"
        );

        // Scan the stage for clickable buttons and click the Play button (skipping URL link buttons).
        let mut clicked_play = None;
        'scan: for gy in 1..20 {
            for gx in 1..20 {
                let x = stage_w * gx as f32 / 20.0;
                let y = stage_h * gy as f32 / 20.0;
                player.dispatch_pointer_event("mouse.move", x, y, true, 0.0, 0.0);
                if player.is_hovering_clickable() {
                    player.dispatch_pointer_event("mouse.down", x, y, true, 0.0, 0.0);
                    player.dispatch_pointer_event("mouse.up", x, y, true, 0.0, 0.0);
                    player.dispatch_pointer_event("mouse.click", x, y, true, 0.0, 0.0);
                    if player.is_playing() {
                        clicked_play = Some((x, y));
                        break 'scan;
                    }
                }
            }
        }
        let (bx, by) =
            clicked_play.expect("must find and click Play button on MC10 preloader frame 0");
        println!("clicked MC10 Play button at ({bx:.1}, {by:.1})");
        assert!(player.is_playing(), "clicking Play must start MC10");

        let dt = 1.0 / player.fps() as f32;
        let t_tick = std::time::Instant::now();
        for _ in 0..300 {
            player.tick(dt);
        }
        let tick_ms = t_tick.elapsed().as_secs_f64() * 1000.0;
        println!(
            "300 ticks: total={tick_ms:.2}ms ({:.3}ms/tick), now frame={}, playing={}, active_objs={}, live_q0rgs={}, live_main_layers={}, diags={:?}",
            tick_ms / 300.0,
            player.current_frame(),
            player.is_playing(),
            player.objects.debug_count(),
            player.object_index.as_ref().map_or(0, |(_, idx)| idx.debug_live_count()),
            player.object_index.as_ref().map_or(0, |(_, idx)| idx.debug_live_layers_for(player.project_v2().unwrap().meta.entry_q0rg_id)),
            player.initial_script_diagnostics()
        );
        assert!(player.current_frame() >= 250);
        assert!(player.initial_script_diagnostics().is_empty());
        let scene_dbg = format!("{:?}", player.scene_runtime());
        assert!(
            scene_dbg.contains("placement_transforms: {}"),
            "untouched animated buttons/clips must NOT be frozen in placement_transforms: {scene_dbg}"
        );

        // Benchmark vector rendering across 100 frames spread through MC10!
        let ctx = egui::Context::default();
        let mut textures = crate::ui::render::TextureCache::default();
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let mut frame_times: Vec<(u16, f64)> = Vec::new();
        let mut total_ms = 0.0_f64;
        let samples = 100usize;
        for i in 0..samples {
            let f = ((i * 110) % 11300) as u16;
            let project = player.project_v2().unwrap();
            let q0rg_id = project.meta.entry_q0rg_id;
            let t0 = std::time::Instant::now();
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let painter = ui.painter_at(rect);
                    crate::ui::render::paint_v2_frame_with_runtime_overrides(
                        &painter,
                        ctx,
                        project,
                        q0rg_id,
                        f,
                        rect,
                        &mut textures,
                        false,
                        player.rig_runtime_overrides(),
                        player.scene_runtime(),
                    );
                });
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            total_ms += ms;
            frame_times.push((f, ms));
        }
        frame_times.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (worst_frame, worst_ms) = frame_times[0];
        let median_ms = frame_times[frame_times.len() / 2].1;
        println!(
            "MC10 player render COLD ({samples} frames): avg={:.2}ms/frame, median={median_ms:.2}ms, worst={worst_ms:.2}ms at frame {worst_frame}, top5={:?}, inst_names={}, fx_tex_count={}, masked_frames={}",
            total_ms / samples as f64,
            &frame_times[..5],
            player.project_v2().unwrap().runtime.instance_names.len(),
            textures.debug_fx_and_mask_counts().0,
            textures.debug_fx_and_mask_counts().1,
        );
        // Second pass (warm caches) on the same 100 spread frames:
        let mut warm_times: Vec<(u16, f64, f64, usize)> = Vec::new();
        let mut warm_total_ms = 0.0_f64;
        let mut warm_paint_ms = 0.0_f64;
        for i in 0..samples {
            let f = ((i * 110) % 11300) as u16;
            let project = player.project_v2().unwrap();
            let q0rg_id = project.meta.entry_q0rg_id;
            let mut paint_ms = 0.0_f64;
            let t0 = std::time::Instant::now();
            let out = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let painter = ui.painter_at(rect);
                    let tp = std::time::Instant::now();
                    crate::ui::render::paint_v2_frame_with_runtime_overrides(
                        &painter,
                        ctx,
                        project,
                        q0rg_id,
                        f,
                        rect,
                        &mut textures,
                        false,
                        player.rig_runtime_overrides(),
                        player.scene_runtime(),
                    );
                    paint_ms = tp.elapsed().as_secs_f64() * 1000.0;
                });
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            warm_total_ms += ms;
            warm_paint_ms += paint_ms;
            warm_times.push((f, ms, paint_ms, out.shapes.len()));
        }
        warm_times.sort_by(|a, b| b.1.total_cmp(&a.1));
        println!(
            "MC10 player render WARM ({samples} frames): total_avg={:.2}ms (paint_avg={:.2}ms), median_total={:.2}ms (paint={:.2}ms), worst={:.2}ms (paint={:.2}ms, shapes={}) at frame {}, cache=({})",
            warm_total_ms / samples as f64,
            warm_paint_ms / samples as f64,
            warm_times[warm_times.len() / 2].1,
            warm_times[warm_times.len() / 2].2,
            warm_times[0].1,
            warm_times[0].2,
            warm_times[0].3,
            warm_times[0].0,
            textures.summary(),
        );
    }

    #[test]
    fn bitmap_button_hits_only_nonzero_alpha_pixels_and_ignores_q0rg_opacity() {
        use q0s_format::v2::{
            Anchor, Asset, BitmapAsset, Layer, Path, Placement, PlacementFx, ProjectMeta,
            ProjectV2, Q0rg, Rgba, Target, Transform2D, Tween, Vec2, VectorAsset,
        };

        // 20x20 bitmap:
        // - top-left  (0..10, 0..10): alpha == 0 (completely transparent)
        // - top-right (10..20, 0..10): alpha == 1 (barely visible)
        // - bottom    (0..20, 10..20): alpha == 255 (opaque)
        let mut rgba = vec![0_u8; 20 * 20 * 4];
        for y in 0..20 {
            for x in 0..20 {
                let off = (y * 20 + x) * 4;
                if y >= 10 {
                    rgba[off..off + 4].copy_from_slice(&[255, 0, 0, 255]);
                } else if x >= 10 {
                    rgba[off..off + 4].copy_from_slice(&[0, 255, 0, 1]);
                }
            }
        }

        let rect_vector = VectorAsset {
            asset_id: 2,
            fill: Some(Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            }),
            stroke: None,
            paths: vec![Path {
                closed: true,
                anchors: [(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]
                    .into_iter()
                    .map(|(x, y)| Anchor {
                        point: Vec2::new(x, y),
                        in_handle: None,
                        out_handle: None,
                    })
                    .collect(),
            }],
        };

        let btn_script = "\
import q0.mouse
import q0.object
g.hits = 0
pb func on_click t {
    g.hits = g.hits + 1
}
listen mouse.click on_click
"
        .to_string();

        let bitmap_btn_q0rg = Q0rg {
            q0rg_id: 2,
            name: "BitmapBtn".into(),
            frame_count: 1,
            script: btn_script.clone(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Art".into(),
                explicit_keyframes: vec![0],
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 1,
                    frame: 0,
                    target: Target::Asset(1),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: PlacementFx::default(),
                }],
            }],
        };

        let invisible_vec_btn_q0rg = Q0rg {
            q0rg_id: 3,
            name: "InvisibleHitboxBtn".into(),
            frame_count: 1,
            script: btn_script,
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Hitbox".into(),
                explicit_keyframes: vec![0],
                placements: vec![Placement {
                    pivot: None,
                    instance_id: 1,
                    frame: 0,
                    target: Target::Asset(2),
                    transform: Transform2D::IDENTITY,
                    tween: Tween::None,
                    fx: PlacementFx::default(),
                }],
            }],
        };

        let stage = Q0rg {
            q0rg_id: 1,
            name: "Main".into(),
            frame_count: 1,
            script: String::new(),
            layers: vec![Layer {
                layer_id: 1,
                timeline_frame_count: None,
                name: "Buttons".into(),
                explicit_keyframes: vec![0],
                placements: vec![
                    // Visible bitmap button at (10, 10)
                    Placement {
                        pivot: None,
                        instance_id: 10,
                        frame: 0,
                        target: Target::Q0rg(2),
                        transform: Transform2D {
                            tx: 10.0,
                            ty: 10.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: PlacementFx::default(),
                    },
                    // Fully invisible (opacity = 0) bitmap button at (50, 10)
                    Placement {
                        pivot: None,
                        instance_id: 11,
                        frame: 0,
                        target: Target::Q0rg(2),
                        transform: Transform2D {
                            tx: 50.0,
                            ty: 10.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: PlacementFx {
                            opacity: 0.0,
                            ..PlacementFx::default()
                        },
                    },
                    // Fully invisible (opacity = 0) vector hitbox button at (90, 10)
                    Placement {
                        pivot: None,
                        instance_id: 12,
                        frame: 0,
                        target: Target::Q0rg(3),
                        transform: Transform2D {
                            tx: 90.0,
                            ty: 10.0,
                            ..Transform2D::IDENTITY
                        },
                        tween: Tween::None,
                        fx: PlacementFx {
                            opacity: 0.0,
                            ..PlacementFx::default()
                        },
                    },
                ],
            }],
        };

        let project = ProjectV2 {
            meta: ProjectMeta {
                name: "bitmap-hit-test".into(),
                stage_width: 200,
                stage_height: 100,
                fps: 24,
                background_color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                entry_q0rg_id: 1,
            },
            assets: vec![
                Asset::Bitmap(BitmapAsset {
                    asset_id: 1,
                    width: 20,
                    height: 20,
                    rgba: rgba.into(),
                }),
                Asset::Vector(rect_vector),
            ],
            asset_names: Default::default(),
            asset_appearances: Default::default(),
            layer_metadata: Default::default(),
            audio_clips: Vec::new(),
            runtime: Default::default(),
            q0rgs: vec![stage, bitmap_btn_q0rg, invisible_vec_btn_q0rg],
        };

        let bytes = q0s_format::write_q0s_v2(&project).expect("encode project");
        let mut player = Player::from_bytes(&bytes).expect("load player");

        let click_at = |player: &mut Player, x: f32, y: f32| {
            player.dispatch_pointer_event("mouse.move", x, y, true, 0.0, 0.0);
            let hovered = player.is_hovering_clickable();
            player.dispatch_pointer_event("mouse.down", x, y, true, 0.0, 0.0);
            player.dispatch_pointer_event("mouse.up", x, y, true, 0.0, 0.0);
            player.dispatch_pointer_event("mouse.click", x, y, true, 0.0, 0.0);
            hovered
        };

        // 1) Visible bitmap button at (10..30, 10..30):
        // Transparent pixel (13, 13) -> local (3, 3), alpha == 0 -> NO hover, NO click!
        assert!(
            !click_at(&mut player, 13.0, 13.0),
            "alpha=0 bitmap pixel must not hover"
        );
        // Barely-visible pixel (25, 15) -> local (15, 5), alpha == 1 -> HOVER & CLICK!
        assert!(
            click_at(&mut player, 25.0, 15.0),
            "alpha=1 bitmap pixel must hover"
        );
        // Opaque pixel (20, 25) -> local (10, 15), alpha == 255 -> HOVER & CLICK!
        assert!(
            click_at(&mut player, 20.0, 25.0),
            "alpha=255 bitmap pixel must hover"
        );

        let btn10 = player
            .objects
            .runtime_at(&[q0s_format::v2::InstanceKey::new(1, 10)])
            .expect("btn10 runtime");
        assert_eq!(
            btn10.vars.get("g.hits"),
            Some(&q0s_format::q0lang::runtime::RuntimeValue::Number(2.0)),
            "only alpha > 0 clicks should count on bitmap button"
        );

        // 2) Invisible q0rg (opacity=0) bitmap button at (50..70, 10..30):
        // Transparent bitmap pixel -> NO hover; opaque bitmap pixel -> HOVER & CLICK!
        assert!(
            !click_at(&mut player, 53.0, 13.0),
            "alpha=0 pixel still ignored on opacity=0 q0rg"
        );
        assert!(
            click_at(&mut player, 60.0, 25.0),
            "opacity=0 q0rg with alpha>0 bitmap pixel must still hit"
        );
        let btn11 = player
            .objects
            .runtime_at(&[q0s_format::v2::InstanceKey::new(1, 11)])
            .expect("btn11 runtime");
        assert_eq!(
            btn11.vars.get("g.hits"),
            Some(&q0s_format::q0lang::runtime::RuntimeValue::Number(1.0)),
        );

        // 3) Invisible q0rg (opacity=0) vector hitbox button at (90..110, 10..30):
        assert!(
            click_at(&mut player, 100.0, 20.0),
            "opacity=0 q0rg vector hitbox must still hit"
        );
        let btn12 = player
            .objects
            .runtime_at(&[q0s_format::v2::InstanceKey::new(1, 12)])
            .expect("btn12 runtime");
        assert_eq!(
            btn12.vars.get("g.hits"),
            Some(&q0s_format::q0lang::runtime::RuntimeValue::Number(1.0)),
        );
    }
}
