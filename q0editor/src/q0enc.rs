use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use image::{DynamicImage, ImageBuffer, ImageOutputFormat, RgbaImage};
use q0s_format::v2::ProjectV2;

#[cfg(target_os = "android")]
use crate::platform::Mp4Encoder;
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
use q0video::mp4::Mp4Encoder;

const MAX_RENDER_ALLOCATION_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_RENDER_DIMENSION: u32 = 16_384;
pub const MIN_RENDER_SCALE: f32 = 1.0;
pub const MEDIA_TICKS_PER_SECOND: u64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Q0s,
    Mp4,
    Q0v,
    PngSequence,
    Gif,
    Image,
}

impl ExportFormat {
    pub const ALL: [Self; 6] = [
        Self::Q0s,
        Self::Mp4,
        Self::Q0v,
        Self::PngSequence,
        Self::Gif,
        Self::Image,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Q0s => "q0s",
            Self::Mp4 => "mp4",
            Self::Q0v => "q0v",
            Self::PngSequence => "png sequence",
            Self::Gif => "gif",
            Self::Image => "image",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Q0s => "q0s",
            Self::Mp4 => "mp4",
            Self::Q0v => "q0v",
            Self::PngSequence => "",
            Self::Gif => "gif",
            Self::Image => "png",
        }
    }

    pub const fn implemented(self) -> bool {
        true
    }

    pub const fn carries_video(self) -> bool {
        matches!(self, Self::Mp4 | Self::Q0v | Self::Gif)
    }

    pub const fn carries_audio(self) -> bool {
        matches!(self, Self::Mp4 | Self::Q0v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCodec {
    Png,
    Jpeg,
    WebP,
}

impl ImageCodec {
    pub const ALL: [Self; 3] = [Self::Png, Self::Jpeg, Self::WebP];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::WebP => "webp",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }

    pub const fn supports_alpha(self) -> bool {
        !matches!(self, Self::Jpeg)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Q0vStreams {
    pub video: bool,
    pub audio: bool,
}

impl Default for Q0vStreams {
    fn default() -> Self {
        Self {
            video: true,
            audio: true,
        }
    }
}

/// One rational media clock shared by q0v video and its optional audio stream.
/// No float time accumulation is allowed: frame and sample boundaries are
/// always derived from integer indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaClock {
    pub fps: u32,
    pub audio_sample_rate: u32,
}

impl MediaClock {
    pub fn validate(self) -> Result<(), String> {
        if self.fps == 0 {
            return Err("media clock fps must be greater than zero".to_string());
        }
        if self.audio_sample_rate == 0 {
            return Err("audio sample rate must be greater than zero".to_string());
        }
        Ok(())
    }

    pub fn video_frame_ticks(self, frame_index: u64) -> u64 {
        frame_index.saturating_mul(MEDIA_TICKS_PER_SECOND) / u64::from(self.fps.max(1))
    }

    pub fn audio_sample_ticks(self, sample_index: u64) -> u64 {
        sample_index.saturating_mul(MEDIA_TICKS_PER_SECOND)
            / u64::from(self.audio_sample_rate.max(1))
    }

    pub fn audio_samples_for_video_frame(self, frame_index: u64) -> Range<u64> {
        let rate = u64::from(self.audio_sample_rate.max(1));
        let fps = u64::from(self.fps.max(1));
        let start = frame_index.saturating_mul(rate) / fps;
        let end_exclusive = frame_index.saturating_add(1).saturating_mul(rate) / fps;
        start..end_exclusive
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub source_q0rg_id: u16,
    pub entire_timeline: bool,
    pub first_frame: u16,
    pub last_frame: u16,
    pub width: u32,
    pub height: u32,
    pub supersampling: u8,
    pub transparent: bool,
    pub image_codec: ImageCodec,
    pub jpeg_quality: u8,
    pub sequence_prefix: String,
    pub sequence_create_subfolder: bool,
    pub gif_loop: bool,
    pub gif_speed: u8,
    pub mp4_bitrate: u32,
    pub q0v_streams: Q0vStreams,
}

impl ExportOptions {
    pub fn validate(&self, project: &ProjectV2) -> Result<(), String> {
        if self.format == ExportFormat::Q0s && !project.is_scene_root(self.source_q0rg_id) {
            return Err("choose a starting scene from this project".to_string());
        }
        if !project
            .q0rgs
            .iter()
            .any(|q0rg| q0rg.q0rg_id == self.source_q0rg_id)
        {
            return Err("export source q0rg is missing".to_string());
        }
        if self.format == ExportFormat::Q0s {
            return Ok(());
        }
        if self.width == 0 || self.height == 0 {
            return Err("export size must be greater than zero".to_string());
        }
        if !matches!(self.supersampling, 1 | 2 | 4) {
            return Err("supersampling must be 1x, 2x, or 4x".to_string());
        }
        let render_bytes = u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(u64::from(self.supersampling).pow(2)))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "render size overflows the allocation limit".to_string())?;
        if render_bytes > MAX_RENDER_ALLOCATION_BYTES {
            return Err(format!(
                "render buffer would use more than {} mb",
                MAX_RENDER_ALLOCATION_BYTES / (1024 * 1024)
            ));
        }
        if self.first_frame > self.last_frame {
            return Err("first frame must not be after last frame".to_string());
        }
        let source_last = source_last_frame(project, self.source_q0rg_id);
        if !self.entire_timeline && self.last_frame > source_last {
            return Err("export frame range exceeds the source timeline".to_string());
        }
        if self.format == ExportFormat::Q0v && !self.q0v_streams.video && !self.q0v_streams.audio {
            return Err("q0v must contain video, audio, or both".to_string());
        }
        if self.format == ExportFormat::Image
            && self.transparent
            && !self.image_codec.supports_alpha()
        {
            return Err("jpeg does not support transparency".to_string());
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            return Err("jpeg quality must be from 1 to 100".to_string());
        }
        if self.format == ExportFormat::PngSequence {
            validate_sequence_prefix(&self.sequence_prefix)?;
        }
        if self.format == ExportFormat::Gif {
            if self.width > u16::MAX as u32 || self.height > u16::MAX as u32 {
                return Err("gif dimensions must fit into 65535 pixels".to_string());
            }
            if !(1..=30).contains(&self.gif_speed) {
                return Err("gif encoder speed must be from 1 to 30".to_string());
            }
        }
        if self.format == ExportFormat::Mp4 && self.mp4_bitrate < 64_000 {
            return Err("mp4 bitrate is too low".to_string());
        }
        Ok(())
    }

    pub fn frame_range(&self, project: &ProjectV2) -> Result<RangeInclusive<u16>, String> {
        self.validate(project)?;
        if self.format == ExportFormat::Image {
            return Ok(self.first_frame..=self.first_frame);
        }
        if self.entire_timeline {
            Ok(0..=source_last_frame(project, self.source_q0rg_id))
        } else {
            Ok(self.first_frame..=self.last_frame)
        }
    }

    pub fn total_frames(&self, project: &ProjectV2) -> Result<u32, String> {
        let range = self.frame_range(project)?;
        Ok(u32::from(*range.end() - *range.start()) + 1)
    }

    pub fn media_clock(&self, project: &ProjectV2) -> MediaClock {
        MediaClock {
            fps: u32::from(project.meta.fps.max(1)),
            audio_sample_rate: 48_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Running,
    Completed,
    Cancelled,
    Failed(String),
}

impl JobState {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed(_) => "failed",
        }
    }

    pub const fn is_finished(&self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed(_))
    }
}

#[derive(Debug, Clone)]
pub struct ExportJob {
    pub id: u64,
    pub output_path: PathBuf,
    pub options: ExportOptions,
    pub state: JobState,
    pub completed_units: u32,
    pub total_units: u32,
    pub phase: String,
    snapshot: ProjectV2,
    source_project_path: Option<PathBuf>,
}

impl ExportJob {
    pub fn snapshot(&self) -> &ProjectV2 {
        &self.snapshot
    }

    pub fn progress(&self) -> f32 {
        if self.total_units == 0 {
            return 0.0;
        }
        self.completed_units.min(self.total_units) as f32 / self.total_units as f32
    }
}

enum WorkerOutcome {
    Completed,
    Cancelled,
}

enum WorkerEvent {
    Progress {
        id: u64,
        completed: u32,
        total: u32,
        phase: String,
    },
    Finished {
        id: u64,
        result: Result<WorkerOutcome, String>,
    },
}

pub struct Q0EncState {
    pub open: bool,
    pub selected_format: ExportFormat,
    pub source_q0rg_id: u16,
    pub starting_scene_q0rg_id: u16,
    pub entire_timeline: bool,
    pub first_frame: u16,
    pub last_frame: u16,
    pub width: u32,
    pub height: u32,
    pub render_scale: f32,
    pub supersampling: u8,
    pub transparent: bool,
    pub image_codec: ImageCodec,
    pub jpeg_quality: u8,
    pub sequence_prefix: String,
    pub sequence_create_subfolder: bool,
    pub sequence_subfolder: String,
    pub gif_loop: bool,
    pub gif_speed: u8,
    pub mp4_bitrate: u32,
    pub q0v_streams: Q0vStreams,
    pub output_text: String,
    pub last_export_directory: Option<PathBuf>,
    source_project_path: Option<PathBuf>,
    pub queue: Vec<ExportJob>,
    pub queue_running: bool,
    next_job_id: u64,
    active_job_id: Option<u64>,
    active_cancel: Option<Arc<AtomicBool>>,
    event_tx: mpsc::Sender<WorkerEvent>,
    event_rx: mpsc::Receiver<WorkerEvent>,
}

impl Default for Q0EncState {
    fn default() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            open: false,
            selected_format: ExportFormat::Q0s,
            source_q0rg_id: 1,
            starting_scene_q0rg_id: 1,
            entire_timeline: true,
            first_frame: 0,
            last_frame: 0,
            width: u32::from(crate::state::DEFAULT_STAGE_WIDTH),
            height: u32::from(crate::state::DEFAULT_STAGE_HEIGHT),
            render_scale: MIN_RENDER_SCALE,
            supersampling: 2,
            transparent: false,
            image_codec: ImageCodec::Png,
            jpeg_quality: 90,
            sequence_prefix: "frame".to_string(),
            sequence_create_subfolder: true,
            sequence_subfolder: "movie-frames".to_string(),
            gif_loop: true,
            gif_speed: 10,
            mp4_bitrate: 8_000_000,
            q0v_streams: Q0vStreams::default(),
            output_text: "movie.q0s".to_string(),
            last_export_directory: None,
            source_project_path: None,
            queue: Vec::new(),
            queue_running: false,
            next_job_id: 1,
            active_job_id: None,
            active_cancel: None,
            event_tx,
            event_rx,
        }
    }
}

pub fn max_render_scale(project: &ProjectV2) -> f32 {
    let largest_dimension =
        u32::from(project.meta.stage_width.max(project.meta.stage_height)).max(1);
    (MAX_RENDER_DIMENSION as f32 / largest_dimension as f32).max(MIN_RENDER_SCALE)
}

fn sanitize_render_scale(project: &ProjectV2, scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(MIN_RENDER_SCALE, max_render_scale(project))
    } else {
        MIN_RENDER_SCALE
    }
}

fn scaled_render_dimension(base: u16, scale: f32) -> u32 {
    (f64::from(base) * f64::from(scale))
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32
}

impl Q0EncState {
    pub fn apply_persisted_preferences(
        &mut self,
        last_export_directory: Option<PathBuf>,
        sequence_create_subfolder: bool,
    ) {
        self.last_export_directory = last_export_directory;
        self.sequence_create_subfolder = sequence_create_subfolder;
    }

    pub fn remember_directory(&mut self, directory: PathBuf) {
        self.last_export_directory = Some(directory);
    }

    pub fn open_for_project(&mut self, project: &ProjectV2, file_path: Option<&Path>) {
        self.open = true;
        self.source_project_path = file_path.map(Path::to_path_buf);
        self.source_q0rg_id = project.meta.entry_q0rg_id;
        self.starting_scene_q0rg_id = project.meta.entry_q0rg_id;
        self.render_scale = MIN_RENDER_SCALE;
        self.sync_render_dimensions(project);
        self.first_frame = 0;
        self.last_frame = source_last_frame(project, self.source_q0rg_id);
        self.sequence_subfolder = format!("{}-frames", project_stem(file_path));
        self.refresh_output_for_format(file_path);
    }

    pub fn select_format(&mut self, format: ExportFormat, file_path: Option<&Path>) {
        if self.selected_format == format {
            return;
        }
        let previous = self.selected_format;
        self.selected_format = format;
        self.refresh_output_for_format(file_path);
        if format == ExportFormat::Image {
            self.entire_timeline = false;
            self.last_frame = self.first_frame;
        } else if previous == ExportFormat::Image {
            self.entire_timeline = true;
        }
    }

    fn refresh_output_for_format(&mut self, file_path: Option<&Path>) {
        let directory = crate::platform::exports_dir()
            .or_else(|| self.last_export_directory.clone())
            .or_else(|| file_path.and_then(Path::parent).map(Path::to_path_buf))
            .unwrap_or_default();
        if self.selected_format == ExportFormat::PngSequence {
            self.output_text = directory.display().to_string();
            return;
        }
        let suggested = suggested_output_path(file_path, self.selected_format, self.image_codec);
        let name = suggested
            .file_name()
            .map(|name| name.to_owned())
            .unwrap_or_else(|| "movie".into());
        self.output_text = directory.join(name).display().to_string();
    }

    pub fn select_image_codec(&mut self, codec: ImageCodec) {
        self.image_codec = codec;
        if !codec.supports_alpha() {
            self.transparent = false;
        }
        let mut output = PathBuf::from(self.output_text.trim());
        output.set_extension(codec.extension());
        self.output_text = output.display().to_string();
    }

    pub fn set_render_scale(&mut self, project: &ProjectV2, scale: f32) {
        self.render_scale = sanitize_render_scale(project, scale);
        self.sync_render_dimensions(project);
    }

    fn sync_render_dimensions(&mut self, project: &ProjectV2) {
        self.width = scaled_render_dimension(project.meta.stage_width, self.render_scale);
        self.height = scaled_render_dimension(project.meta.stage_height, self.render_scale);
    }

    pub fn reconcile_with_project(&mut self, project: &ProjectV2) {
        if !project.is_scene_root(self.starting_scene_q0rg_id) {
            self.starting_scene_q0rg_id = project.meta.entry_q0rg_id;
        }
        if !project
            .q0rgs
            .iter()
            .any(|q0rg| q0rg.q0rg_id == self.source_q0rg_id)
        {
            self.source_q0rg_id = project.meta.entry_q0rg_id;
        }
        let last = source_last_frame(project, self.source_q0rg_id);
        self.first_frame = self.first_frame.min(last);
        self.last_frame = self.last_frame.min(last).max(self.first_frame);
        if self.selected_format == ExportFormat::Image {
            self.last_frame = self.first_frame;
        }
        self.render_scale = sanitize_render_scale(project, self.render_scale);
        self.sync_render_dimensions(project);
        self.supersampling = match self.supersampling {
            1 | 2 | 4 => self.supersampling,
            _ => 2,
        };
        self.jpeg_quality = self.jpeg_quality.clamp(1, 100);
        self.gif_speed = self.gif_speed.clamp(1, 30);
        self.mp4_bitrate = self.mp4_bitrate.max(64_000);
    }

    pub fn current_options(&self) -> ExportOptions {
        ExportOptions {
            format: self.selected_format,
            source_q0rg_id: if self.selected_format == ExportFormat::Q0s {
                self.starting_scene_q0rg_id
            } else {
                self.source_q0rg_id
            },
            entire_timeline: self.entire_timeline,
            first_frame: self.first_frame,
            last_frame: self.last_frame,
            width: self.width,
            height: self.height,
            supersampling: self.supersampling,
            transparent: self.transparent,
            image_codec: self.image_codec,
            jpeg_quality: self.jpeg_quality,
            sequence_prefix: self.sequence_prefix.clone(),
            // Frames copied out of the app go as one folder.
            sequence_create_subfolder: self.sequence_create_subfolder
                || crate::platform::EXPORTS_IN_APP,
            gif_loop: self.gif_loop,
            gif_speed: self.gif_speed,
            mp4_bitrate: self.mp4_bitrate,
            q0v_streams: self.q0v_streams,
        }
    }

    pub fn current_validation(&self, project: &ProjectV2) -> Result<(), String> {
        if !self.selected_format.implemented() {
            return Err(format!(
                "{} encoder belongs to the final q0enc phase",
                self.selected_format.label()
            ));
        }
        self.current_options().validate(project)?;
        if self.output_text.trim().is_empty() {
            return Err("choose an output path".to_string());
        }
        if self.selected_format == ExportFormat::PngSequence && self.sequence_create_subfolder {
            validate_sequence_subfolder(&self.sequence_subfolder)?;
        }
        Ok(())
    }

    pub fn enqueue(&mut self, project: &ProjectV2) -> Result<u64, String> {
        self.current_validation(project)?;
        let mut output_path = PathBuf::from(self.output_text.trim());
        if self.selected_format == ExportFormat::PngSequence {
            if self.sequence_create_subfolder || crate::platform::EXPORTS_IN_APP {
                output_path = output_path.join(self.sequence_subfolder.trim());
            }
            if crate::platform::EXPORTS_IN_APP && output_path.is_dir() {
                // The frames of an earlier export, already copied out or given up.
                std::fs::remove_dir_all(&output_path)
                    .map_err(|error| format!("clear the previous frames: {error}"))?;
            }
        } else {
            let expected_extension = match self.selected_format {
                ExportFormat::Image => self.image_codec.extension(),
                other => other.extension(),
            };
            if !expected_extension.is_empty() {
                output_path.set_extension(expected_extension);
            }
        }
        let options = self.current_options();
        let total_units = if options.format == ExportFormat::Q0s {
            1
        } else {
            options.total_frames(project)?
        };
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let mut snapshot = project.clone();
        if options.format == ExportFormat::Q0s
            && options.source_q0rg_id != snapshot.meta.entry_q0rg_id
        {
            // Each scene keeps its own 2D camera when another one starts the
            // movie. 3D camera setups already carry their own timeline ids.
            snapshot.set_entry_scene(options.source_q0rg_id);
        }
        self.queue.push(ExportJob {
            id,
            output_path,
            options,
            state: JobState::Pending,
            completed_units: 0,
            total_units,
            phase: "waiting".to_string(),
            snapshot,
            source_project_path: self.source_project_path.clone(),
        });
        Ok(id)
    }

    pub fn start_queue(&mut self) {
        if self
            .queue
            .iter()
            .any(|job| matches!(job.state, JobState::Pending))
        {
            self.queue_running = true;
            self.spawn_next_if_idle();
        }
    }

    pub fn has_active_job(&self) -> bool {
        self.active_job_id.is_some()
    }

    pub fn is_cancelling(&self) -> bool {
        self.active_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    pub fn cancel_job(&mut self, id: u64) {
        if let Some(job) = self.queue.iter_mut().find(|job| job.id == id) {
            match job.state {
                JobState::Pending => {
                    job.state = JobState::Cancelled;
                    job.phase = "cancelled before start".to_string();
                }
                JobState::Running if self.active_job_id == Some(id) => {
                    if let Some(cancel) = &self.active_cancel {
                        cancel.store(true, Ordering::Release);
                        job.phase = "cancelling".to_string();
                    }
                }
                _ => {}
            }
        }
        if !self
            .queue
            .iter()
            .any(|job| matches!(job.state, JobState::Pending | JobState::Running))
        {
            self.queue_running = false;
        }
    }

    pub fn clear_finished(&mut self) {
        self.queue.retain(|job| !job.state.is_finished());
    }

    pub fn poll_events(&mut self) -> Vec<String> {
        let events: Vec<WorkerEvent> = self.event_rx.try_iter().collect();
        let mut statuses = Vec::new();
        for event in events {
            match event {
                WorkerEvent::Progress {
                    id,
                    completed,
                    total,
                    phase,
                } => {
                    if let Some(job) = self.queue.iter_mut().find(|job| job.id == id) {
                        job.completed_units = completed.min(total);
                        job.total_units = total.max(1);
                        job.phase = phase;
                    }
                }
                WorkerEvent::Finished { id, result } => {
                    let Some(job) = self.queue.iter_mut().find(|job| job.id == id) else {
                        continue;
                    };
                    let format = job.options.format;
                    let path = job.output_path.clone();
                    match result {
                        Ok(WorkerOutcome::Completed) => {
                            job.state = JobState::Completed;
                            job.completed_units = job.total_units;
                            job.phase = "completed".to_string();
                            let delivered = if format == ExportFormat::PngSequence
                                && crate::platform::EXPORTS_IN_APP
                            {
                                sequence_zip_path(&path)
                            } else {
                                path.clone()
                            };
                            crate::platform::export_finished(&delivered);
                            statuses.push(format!(
                                "q0enc exported {}: {}",
                                format.label(),
                                delivered.display()
                            ));
                        }
                        Ok(WorkerOutcome::Cancelled) => {
                            job.state = JobState::Cancelled;
                            job.phase = "cancelled".to_string();
                            statuses.push(format!("q0enc cancelled {} job #{id}", format.label()));
                        }
                        Err(error) => {
                            job.state = JobState::Failed(error.clone());
                            job.phase = "failed".to_string();
                            statuses
                                .push(format!("q0enc {} export failed: {error}", format.label()));
                        }
                    }
                    self.active_job_id = None;
                    self.active_cancel = None;
                }
            }
        }

        if self.queue_running {
            self.spawn_next_if_idle();
        }
        if self.active_job_id.is_none()
            && !self
                .queue
                .iter()
                .any(|job| matches!(job.state, JobState::Pending))
        {
            self.queue_running = false;
        }
        statuses
    }

    fn spawn_next_if_idle(&mut self) {
        if self.active_job_id.is_some() || !self.queue_running {
            return;
        }
        let Some(index) = self
            .queue
            .iter()
            .position(|job| matches!(job.state, JobState::Pending))
        else {
            self.queue_running = false;
            return;
        };

        self.queue[index].state = JobState::Running;
        self.queue[index].phase = "preparing".to_string();
        let job = self.queue[index].clone();
        let id = job.id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_job_id = Some(id);
        self.active_cancel = Some(cancel.clone());
        let sender = self.event_tx.clone();
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute_job(&job, &cancel, |completed, total, phase| {
                    let _ = progress_sender.send(WorkerEvent::Progress {
                        id,
                        completed,
                        total,
                        phase: phase.to_string(),
                    });
                })
            }))
            .unwrap_or_else(|_| Err("encoder worker panicked".to_string()));
            let _ = sender.send(WorkerEvent::Finished { id, result });
        });
    }
}

fn execute_job(
    job: &ExportJob,
    cancel: &AtomicBool,
    progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    match job.options.format {
        ExportFormat::Q0s => export_q0s(job, cancel, progress),
        ExportFormat::Mp4 => export_mp4(job, cancel, progress),
        ExportFormat::Q0v => export_q0v(job, cancel, progress),
        ExportFormat::PngSequence => export_png_sequence(job, cancel, progress),
        ExportFormat::Gif => export_gif(job, cancel, progress),
        ExportFormat::Image => export_image(job, cancel, progress),
    }
}

fn export_q0s(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    progress(0, 1, "bundling runtime project dependencies");
    let bundled = crate::export::export_with_embedded_dependencies(
        job.snapshot(),
        job.source_project_path.as_deref(),
    )?;
    let bytes = bundled.bytes;
    let parsed = q0s_format::parse_q0s_v2(&bytes)
        .map_err(|error| format!("parse-back before write: {error}"))?;
    if !q0s_format::v2::wire_equivalent(&parsed, &bundled.project) {
        return Err("parse-back before write changed the bundled canonical project".to_string());
    }
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    crate::file_io::write_bytes_atomic(&job.output_path, &bytes)
        .map_err(|error| format!("write: {error}"))?;
    let reread = std::fs::read(&job.output_path).map_err(|error| format!("reread: {error}"))?;
    let reparsed = q0s_format::parse_q0s_v2(&reread)
        .map_err(|error| format!("parse-back after write: {error}"))?;
    if !q0s_format::v2::wire_equivalent(&reparsed, &bundled.project) {
        return Err("written q0s does not match the bundled canonical export snapshot".to_string());
    }
    progress(1, 1, "runtime build verified");
    Ok(WorkerOutcome::Completed)
}

fn export_image(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    progress(0, 1, "rendering frame");
    let frame = *job.options.frame_range(job.snapshot())?.start();
    let rgba = render_frame(job.snapshot(), &job.options, frame);
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    progress(0, 1, "encoding image");
    let bytes = encode_image(
        &rgba,
        job.options.width,
        job.options.height,
        job.options.image_codec,
        job.options.jpeg_quality,
    )?;
    verify_encoded_image(&bytes, job.options.width, job.options.height)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    crate::file_io::write_bytes_atomic(&job.output_path, &bytes)
        .map_err(|error| format!("write image: {error}"))?;
    progress(1, 1, "image verified");
    Ok(WorkerOutcome::Completed)
}

fn export_gif(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    let range = job.options.frame_range(job.snapshot())?;
    let total = job.options.total_frames(job.snapshot())?;
    ensure_parent(&job.output_path)?;
    let (staging, mut file) = crate::file_io::create_staging_file(&job.output_path)
        .map_err(|error| format!("create gif staging file: {error}"))?;
    let result = (|| {
        let width =
            u16::try_from(job.options.width).map_err(|_| "gif width exceeds 65535".to_string())?;
        let height = u16::try_from(job.options.height)
            .map_err(|_| "gif height exceeds 65535".to_string())?;
        {
            let mut encoder = gif::Encoder::new(&mut file, width, height, &[])
                .map_err(|error| format!("create gif encoder: {error}"))?;
            if job.options.gif_loop {
                encoder
                    .set_repeat(gif::Repeat::Infinite)
                    .map_err(|error| format!("set gif loop: {error}"))?;
            }
            let fps = u32::from(job.snapshot().meta.fps.max(1));
            for (offset, frame_number) in range.enumerate() {
                if cancel.load(Ordering::Acquire) {
                    return Ok(WorkerOutcome::Cancelled);
                }
                progress(offset as u32, total, "quantizing gif frames");
                let mut rgba = render_frame(job.snapshot(), &job.options, frame_number);
                let mut frame = gif::Frame::from_rgba_speed(
                    width,
                    height,
                    &mut rgba,
                    i32::from(job.options.gif_speed),
                );
                frame.delay = gif_delay_centiseconds(offset as u64, fps);
                encoder
                    .write_frame(&frame)
                    .map_err(|error| format!("write gif frame: {error}"))?;
                progress(offset as u32 + 1, total, "writing gif frames");
            }
        }
        file.flush()
            .map_err(|error| format!("flush gif staging file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync gif staging file: {error}"))?;
        drop(file);
        verify_gif(&staging, job.options.width, job.options.height, total)?;
        if cancel.load(Ordering::Acquire) {
            return Ok(WorkerOutcome::Cancelled);
        }
        crate::file_io::replace_staged_file(&staging, &job.output_path)
            .map_err(|error| format!("publish gif: {error}"))?;
        Ok(WorkerOutcome::Completed)
    })();
    if !matches!(result, Ok(WorkerOutcome::Completed)) {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

fn export_q0v(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    let range = job.options.frame_range(job.snapshot())?;
    let total = job.options.total_frames(job.snapshot())?;
    ensure_parent(&job.output_path)?;
    let (staging, file) = crate::file_io::create_staging_file(&job.output_path)
        .map_err(|error| format!("create q0v staging file: {error}"))?;
    let result = (|| {
        let spec = q0video::q0v::Q0vSpec {
            width: if job.options.q0v_streams.video {
                job.options.width
            } else {
                0
            },
            height: if job.options.q0v_streams.video {
                job.options.height
            } else {
                0
            },
            fps: u32::from(job.snapshot().meta.fps.max(1)),
            timeline_frames: total,
            video: job.options.q0v_streams.video,
            audio: job.options.q0v_streams.audio,
            // A file without audio records no audio format, and the
            // parse-back check below compares against what was recorded.
            audio_sample_rate: if job.options.q0v_streams.audio {
                48_000
            } else {
                0
            },
            audio_channels: if job.options.q0v_streams.audio { 2 } else { 0 },
        };
        let video_codec = if !spec.video {
            q0video::q0v::VideoCodec::Png
        } else if job.options.transparent {
            q0video::q0v::VideoCodec::H264Alpha
        } else {
            q0video::q0v::VideoCodec::H264
        };
        let mut writer = q0video::q0v::Q0vWriter::new_video(file, spec, video_codec)?;
        if spec.video {
            let mut encoder = q0video::h264::H264FrameEncoder::new(
                job.options.width,
                job.options.height,
                spec.fps,
                job.options.transparent,
            )?;
            // Held drawings render the same frame again; those skip encoding.
            let mut previous: Option<Vec<u8>> = None;
            for (offset, frame_number) in range.clone().enumerate() {
                if cancel.load(Ordering::Acquire) {
                    return Ok(WorkerOutcome::Cancelled);
                }
                progress(offset as u32, total, "encoding q0v video frames");
                let rgba = render_frame(job.snapshot(), &job.options, frame_number);
                let pts =
                    (offset as u64).saturating_mul(MEDIA_TICKS_PER_SECOND) / u64::from(spec.fps);
                if previous.as_ref() == Some(&rgba) {
                    writer.repeat_video_frame(pts)?;
                } else {
                    let (payload, is_keyframe) = encoder.encode_rgba(&rgba)?;
                    let flags = if is_keyframe || offset == 0 {
                        q0video::q0v::FRAME_FLAG_KEYFRAME
                    } else {
                        0
                    };
                    writer.write_video_frame_with_flags(pts, &payload, flags)?;
                    previous = Some(rgba);
                }
                progress(offset as u32 + 1, total, "writing q0v video frames");
            }
        }
        if spec.audio {
            if cancel.load(Ordering::Acquire) {
                return Ok(WorkerOutcome::Cancelled);
            }
            progress(
                if spec.video { total } else { 0 },
                total,
                "compressing q0v audio",
            );
            let source_start = u64::from(*range.start()) * 48_000 / u64::from(spec.fps);
            let samples = spec.expected_audio_samples_per_channel();
            let mut written = 0_u64;
            while written < samples {
                if cancel.load(Ordering::Acquire) {
                    return Ok(WorkerOutcome::Cancelled);
                }
                let frames = (samples - written).min(12_000) as usize;
                let mixed = crate::audio::mix_timeline_audio_chunk(
                    job.snapshot(),
                    job.options.source_q0rg_id,
                    source_start + written,
                    frames,
                )
                .unwrap_or_else(|| vec![0.0; frames * 2]);
                let pcm = mixed
                    .into_iter()
                    .map(|sample| {
                        (sample * 32767.0)
                            .round()
                            .clamp(i16::MIN as f32, i16::MAX as f32) as i16
                    })
                    .collect::<Vec<_>>();
                writer.write_audio_pcm_i16(&pcm)?;
                written += frames as u64;
            }
        }
        let mut file = writer.finish()?;
        file.flush()
            .map_err(|error| format!("flush q0v staging file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync q0v staging file: {error}"))?;
        drop(file);
        let parsed = q0video::q0v::Q0vFile::parse(
            std::fs::read(&staging).map_err(|error| format!("reread q0v: {error}"))?,
        )?;
        if parsed.spec != spec {
            return Err("q0v parse-back changed the stream specification".to_string());
        }
        if spec.video {
            parsed.decode_frame_rgba(0)?;
            parsed.decode_frame_rgba(total.saturating_sub(1) as usize)?;
        }
        if spec.audio
            && parsed.audio_samples_per_channel != spec.expected_audio_samples_per_channel()
        {
            return Err("q0v audio duration changed during parse-back".to_string());
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(WorkerOutcome::Cancelled);
        }
        crate::file_io::replace_staged_file(&staging, &job.output_path)
            .map_err(|error| format!("publish q0v: {error}"))?;
        progress(total, total, "q0v verified");
        Ok(WorkerOutcome::Completed)
    })();
    if !matches!(result, Ok(WorkerOutcome::Completed)) {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

#[cfg(any(windows, unix))]
fn mp4_render_workers(options: &ExportOptions, total: u32) -> usize {
    let pixels = u64::from(h264_encoded_dimension(options.width))
        * u64::from(h264_encoded_dimension(options.height));
    // Account for a supersampled stage plus an isolation surface, RGBA,
    // NV12 and one look-ahead NV12 buffer per worker. Larger exports still
    // use fewer workers, whichever limit (memory or CPU) they reach first.
    let working_bytes = pixels * (8 * u64::from(options.supersampling).pow(2) + 8);
    let memory_workers = (768 * 1024 * 1024 / working_bytes.max(1)).max(1) as usize;
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .saturating_sub(1)
        .clamp(1, 8)
        .min(memory_workers)
        .min(total.max(1) as usize)
}

/// Prepare independent frames concurrently, consume in timeline order.
/// Each worker can prepare the frame after its queued result while the
/// encoder waits for an earlier frame. A slow frame cannot cause an unbounded
/// backlog, and dropping all receivers releases workers on cancellation or error.
#[cfg(test)]
fn ordered_render_frames<T: Send>(
    range: RangeInclusive<u16>,
    workers: usize,
    cancel: &AtomicBool,
    render: impl Fn(u16) -> Result<T, String> + Sync,
    consume: impl FnMut(u32, T) -> Result<(), String>,
) -> Result<WorkerOutcome, String> {
    ordered_render_frames_chunked(range, workers, 1, cancel, render, consume)
}

/// Chunked variant of `ordered_render_frames`: assigns contiguous `chunk_frames`
/// blocks per worker (e.g. one H.264 GOP = 15 frames) with a matching per-worker
/// channel capacity so inter-frame Q0V decoding stays strictly sequential inside
/// each worker (zero duplicate GOP decodes) while all workers stay busy.
#[cfg(any(windows, unix, test))]
fn ordered_render_frames_chunked<T: Send>(
    range: RangeInclusive<u16>,
    workers: usize,
    chunk_frames: usize,
    cancel: &AtomicBool,
    render: impl Fn(u16) -> Result<T, String> + Sync,
    mut consume: impl FnMut(u32, T) -> Result<(), String>,
) -> Result<WorkerOutcome, String> {
    let chunk_frames = chunk_frames.max(1);
    let stopped = AtomicBool::new(false);
    let first = u32::from(*range.start());
    let count = range.count();
    let num_chunks = count.div_ceil(chunk_frames).max(1);
    let workers = workers.max(1).min(num_chunks);
    std::thread::scope(|scope| {
        let mut receivers = Vec::with_capacity(workers);
        for worker in 0..workers {
            let (sender, receiver) = mpsc::sync_channel(chunk_frames);
            receivers.push(receiver);
            let (render, stopped) = (&render, &stopped);
            scope.spawn(move || {
                for chunk in (worker..num_chunks).step_by(workers) {
                    let start = chunk * chunk_frames;
                    let end = (start + chunk_frames).min(count);
                    for offset in start..end {
                        if cancel.load(Ordering::Acquire) || stopped.load(Ordering::Acquire) {
                            return;
                        }
                        let frame = (first + offset as u32) as u16;
                        let rendered =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                render(frame)
                            }))
                            .unwrap_or_else(|_| Err("frame renderer panicked".to_string()));
                        let failed = rendered.is_err();
                        if sender.send(rendered).is_err() || failed {
                            return;
                        }
                    }
                }
            });
        }
        let result = (|| {
            for offset in 0..count {
                let worker = (offset / chunk_frames) % workers;
                let received = loop {
                    if cancel.load(Ordering::Acquire) {
                        return Ok(WorkerOutcome::Cancelled);
                    }
                    match receivers[worker].recv_timeout(std::time::Duration::from_millis(50)) {
                        Ok(item) => break Ok(item),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break Err(()),
                    }
                };
                if cancel.load(Ordering::Acquire) {
                    return Ok(WorkerOutcome::Cancelled);
                }
                let frame = received.map_err(|()| "frame renderer disconnected".to_string())??;
                consume(offset as u32, frame)?;
            }
            Ok(WorkerOutcome::Completed)
        })();
        stopped.store(true, Ordering::Release);
        drop(receivers);
        result
    })
}

#[cfg(any(windows, unix))]
fn mp4_chunk_frames(project: &ProjectV2, options: &ExportOptions, workers: usize) -> usize {
    let has_q0v_video = project.assets.iter().any(|asset| match asset {
        q0s_format::v2::Asset::Q0v(video) => {
            q0video::q0v::probe_header(&video.bytes).is_ok_and(|header| header.spec.video)
        }
        _ => false,
    });
    if !has_q0v_video || workers <= 1 {
        return 1;
    }
    let pixels = u64::from(h264_encoded_dimension(options.width))
        * u64::from(h264_encoded_dimension(options.height));
    let nv12_bytes = (pixels * 3 / 2).max(1);
    let max_chunks_in_ram = (320 * 1024 * 1024 / (nv12_bytes * workers as u64)).max(1) as usize;
    (q0video::h264::DEFAULT_GOP_SIZE as usize).min(max_chunks_in_ram)
}

#[cfg(any(windows, unix))]
fn export_mp4(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    let range = job.options.frame_range(job.snapshot())?;
    let total = job.options.total_frames(job.snapshot())?;
    if cancel.load(Ordering::Acquire) {
        return Ok(WorkerOutcome::Cancelled);
    }
    ensure_parent(&job.output_path)?;
    let staging = media_staging_path(&job.output_path, job.id, "mp4");
    if staging.exists() {
        std::fs::remove_file(&staging)
            .map_err(|error| format!("remove stale mp4 staging file: {error}"))?;
    }
    let result = (|| {
        let encoded_width = h264_encoded_dimension(job.options.width);
        let encoded_height = h264_encoded_dimension(job.options.height);
        let spec = q0video::mp4::Mp4Spec {
            width: encoded_width,
            height: encoded_height,
            fps: u32::from(job.snapshot().meta.fps.max(1)),
            bitrate: job.options.mp4_bitrate,
        };
        #[cfg(not(target_os = "android"))]
        let has_audio =
            crate::audio::has_audible_timeline_audio(job.snapshot(), job.options.source_q0rg_id);
        #[cfg(not(target_os = "android"))]
        if has_audio {
            crate::audio::validate_audible_timeline_audio(
                job.snapshot(),
                job.options.source_q0rg_id,
            )?;
        }
        #[cfg(not(target_os = "android"))]
        let mut encoder = Mp4Encoder::create_with_audio(
            &staging,
            spec,
            has_audio.then(q0video::mp4::Mp4AudioSpec::default),
        )?;
        #[cfg(target_os = "android")]
        let mut encoder = Mp4Encoder::create(&staging, spec)?;
        #[cfg(not(target_os = "android"))]
        let source_start = u64::from(*range.start())
            * u64::from(crate::audio::EDITOR_AUDIO_SAMPLE_RATE)
            / u64::from(spec.fps);
        #[cfg(not(target_os = "android"))]
        let mut audio_written = 0_u64;
        progress(0, total, "rendering and encoding h.264 frames");
        let project = job.snapshot();
        let rasterizer = q0s_format::raster::FrameRasterizer::new(project);
        let bg = project.meta.background_color;
        let workers = mp4_render_workers(&job.options, total);
        let chunk_frames = mp4_chunk_frames(project, &job.options, workers);
        let outcome = ordered_render_frames_chunked(
            range,
            workers,
            chunk_frames,
            cancel,
            |frame_number| {
                let rgba = rasterizer.render_scaled(
                    job.options.source_q0rg_id,
                    frame_number,
                    job.options.width,
                    job.options.height,
                    u32::from(job.options.supersampling),
                    [bg.r, bg.g, bg.b, 255],
                );
                let encoded = pad_rgba_to_even(
                    &rgba,
                    job.options.width,
                    job.options.height,
                    encoded_width,
                    encoded_height,
                );
                q0video::mp4::rgba_to_nv12(&encoded, encoded_width, encoded_height)
            },
            |offset, nv12| {
                encoder.write_nv12_frame(&nv12)?;
                #[cfg(not(target_os = "android"))]
                if has_audio {
                    let audio_end = (u64::from(offset + 1)
                        * u64::from(crate::audio::EDITOR_AUDIO_SAMPLE_RATE))
                    .div_ceil(u64::from(spec.fps));
                    let frames = (audio_end - audio_written) as usize;
                    let mixed = crate::audio::mix_timeline_audio_chunk(
                        job.snapshot(),
                        job.options.source_q0rg_id,
                        source_start + audio_written,
                        frames,
                    )
                    .unwrap_or_else(|| {
                        vec![0.0; frames * usize::from(crate::audio::EDITOR_AUDIO_CHANNELS)]
                    });
                    let pcm: Vec<i16> = mixed
                        .iter()
                        .map(|sample| {
                            (sample * 32768.0)
                                .round()
                                .clamp(i16::MIN as f32, i16::MAX as f32)
                                as i16
                        })
                        .collect();
                    encoder.write_audio_pcm_i16(&pcm)?;
                    audio_written = audio_end;
                }
                progress(offset + 1, total, "rendering and encoding h.264 frames");
                Ok(())
            },
        )?;
        if matches!(outcome, WorkerOutcome::Cancelled) {
            return Ok(outcome);
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(WorkerOutcome::Cancelled);
        }
        progress(total, total, "finalizing mp4");
        encoder.finish()?;
        sync_existing_file(&staging)?;
        verify_mp4(&staging)?;
        crate::file_io::replace_staged_file(&staging, &job.output_path)
            .map_err(|error| format!("publish mp4: {error}"))?;
        Ok(WorkerOutcome::Completed)
    })();
    if !matches!(result, Ok(WorkerOutcome::Completed)) {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

#[cfg(not(any(windows, unix)))]
fn export_mp4(
    _job: &ExportJob,
    _cancel: &AtomicBool,
    _progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    Err("mp4 export is not supported on this platform".to_string())
}

fn export_png_sequence(
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u32, u32, &str),
) -> Result<WorkerOutcome, String> {
    let range = job.options.frame_range(job.snapshot())?;
    let total = job.options.total_frames(job.snapshot())?;
    if job.options.sequence_create_subfolder && job.output_path.exists() {
        return Err(format!(
            "output subfolder already exists: {}",
            job.output_path.display()
        ));
    }
    if job.output_path.exists() && !job.output_path.is_dir() {
        return Err(format!(
            "png sequence destination is not a folder: {}",
            job.output_path.display()
        ));
    }
    ensure_parent(&job.output_path)?;
    let digits = decimal_digits(u32::from(*range.end()) + 1).max(4);
    let frames: Vec<u16> = range.collect();
    let filenames: Vec<String> = frames
        .iter()
        .map(|frame| {
            format!(
                "{}_{:0width$}.png",
                job.options.sequence_prefix,
                u32::from(*frame) + 1,
                width = digits as usize
            )
        })
        .collect();
    if !job.options.sequence_create_subfolder {
        reject_sequence_name_conflicts(&job.output_path, &filenames)?;
    }

    let staging = sequence_staging_path(&job.output_path, job.id);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .map_err(|error| format!("remove stale staging folder: {error}"))?;
    }
    std::fs::create_dir(&staging).map_err(|error| format!("create staging folder: {error}"))?;

    let result = (|| {
        for (offset, (frame, filename)) in frames.iter().zip(&filenames).enumerate() {
            if cancel.load(Ordering::Acquire) {
                return Ok(WorkerOutcome::Cancelled);
            }
            let completed = offset as u32;
            progress(completed, total, "rendering png frames");
            let rgba = render_frame(job.snapshot(), &job.options, *frame);
            if cancel.load(Ordering::Acquire) {
                return Ok(WorkerOutcome::Cancelled);
            }
            let bytes = encode_image(
                &rgba,
                job.options.width,
                job.options.height,
                ImageCodec::Png,
                100,
            )?;
            verify_encoded_image(&bytes, job.options.width, job.options.height)?;
            crate::file_io::write_bytes_atomic(&staging.join(filename), &bytes)
                .map_err(|error| format!("write png frame: {error}"))?;
            progress(completed + 1, total, "writing png frames");
        }
        Ok(WorkerOutcome::Completed)
    })();

    match result {
        Ok(WorkerOutcome::Completed) if job.options.sequence_create_subfolder => {
            match std::fs::rename(&staging, &job.output_path) {
                // A phone saves one file far more reliably than a folder:
                // Android's folder picker refuses Download and the storage
                // root, and copies hundreds of files one by one. The frames
                // leave the app as one zip that unpacks into the folder.
                Ok(()) if crate::platform::EXPORTS_IN_APP => {
                    progress(total, total, "packing the frames into one zip");
                    let packed = pack_sequence_zip(&job.output_path, &filenames);
                    let _ = std::fs::remove_dir_all(&job.output_path);
                    packed.map(|()| WorkerOutcome::Completed)
                }
                Ok(()) => Ok(WorkerOutcome::Completed),
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&staging);
                    Err(format!("publish sequence subfolder: {error}"))
                }
            }
        }
        Ok(WorkerOutcome::Completed) => {
            let publish = publish_sequence_into_folder(&staging, &job.output_path, &filenames);
            let _ = std::fs::remove_dir_all(&staging);
            publish.map(|()| WorkerOutcome::Completed)
        }
        Ok(WorkerOutcome::Cancelled) => {
            let _ = std::fs::remove_dir_all(&staging);
            Ok(WorkerOutcome::Cancelled)
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(error)
        }
    }
}

fn render_frame(project: &ProjectV2, options: &ExportOptions, frame: u16) -> Vec<u8> {
    let transparent = options.transparent
        && match options.format {
            ExportFormat::PngSequence | ExportFormat::Gif | ExportFormat::Q0v => true,
            ExportFormat::Image => options.image_codec.supports_alpha(),
            _ => false,
        };
    let background = if transparent {
        [0, 0, 0, 0]
    } else {
        let bg = project.meta.background_color;
        [bg.r, bg.g, bg.b, 255]
    };
    q0s_format::raster::rasterize_q0rg_frame_scaled(
        project,
        options.source_q0rg_id,
        frame,
        options.width,
        options.height,
        u32::from(options.supersampling),
        background,
    )
}

fn encode_image(
    rgba: &[u8],
    width: u32,
    height: u32,
    codec: ImageCodec,
    jpeg_quality: u8,
) -> Result<Vec<u8>, String> {
    let image: RgbaImage = ImageBuffer::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "rgba buffer length does not match output dimensions".to_string())?;
    let dynamic = DynamicImage::ImageRgba8(image);
    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    match codec {
        ImageCodec::Png => dynamic
            .write_to(&mut cursor, ImageOutputFormat::Png)
            .map_err(|error| format!("encode png: {error}"))?,
        ImageCodec::Jpeg => DynamicImage::ImageRgb8(dynamic.to_rgb8())
            .write_to(
                &mut cursor,
                ImageOutputFormat::Jpeg(jpeg_quality.clamp(1, 100)),
            )
            .map_err(|error| format!("encode jpeg: {error}"))?,
        ImageCodec::WebP => dynamic
            .write_to(&mut cursor, ImageOutputFormat::WebP)
            .map_err(|error| format!("encode webp: {error}"))?,
    }
    Ok(bytes)
}

fn verify_encoded_image(bytes: &[u8], width: u32, height: u32) -> Result<(), String> {
    let decoded =
        image::load_from_memory(bytes).map_err(|error| format!("decode-back: {error}"))?;
    if decoded.width() != width || decoded.height() != height {
        return Err(format!(
            "decode-back dimensions changed from {width}x{height} to {}x{}",
            decoded.width(),
            decoded.height()
        ));
    }
    Ok(())
}

fn verify_gif(path: &Path, width: u32, height: u32, expected_frames: u32) -> Result<(), String> {
    let file = File::open(path).map_err(|error| format!("open gif for verification: {error}"))?;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options
        .read_info(file)
        .map_err(|error| format!("decode gif header: {error}"))?;
    if u32::from(decoder.width()) != width || u32::from(decoder.height()) != height {
        return Err("gif decode-back dimensions changed".to_string());
    }
    let mut frames = 0_u32;
    while decoder
        .read_next_frame()
        .map_err(|error| format!("decode gif frame: {error}"))?
        .is_some()
    {
        frames = frames.saturating_add(1);
    }
    if frames != expected_frames {
        return Err(format!(
            "gif decode-back frame count changed from {expected_frames} to {frames}"
        ));
    }
    Ok(())
}

fn gif_delay_centiseconds(frame_index: u64, fps: u32) -> u16 {
    let fps = u64::from(fps.max(1));
    let start = frame_index.saturating_mul(100) / fps;
    let end = frame_index.saturating_add(1).saturating_mul(100) / fps;
    end.saturating_sub(start).max(1).min(u64::from(u16::MAX)) as u16
}

pub const fn h264_encoded_dimension(value: u32) -> u32 {
    let even = if value.is_multiple_of(2) {
        value
    } else {
        value.saturating_add(1)
    };
    if even < 64 {
        64
    } else {
        even
    }
}

fn pad_rgba_to_even(
    rgba: &[u8],
    width: u32,
    height: u32,
    encoded_width: u32,
    encoded_height: u32,
) -> std::borrow::Cow<'_, [u8]> {
    if width == encoded_width && height == encoded_height {
        return std::borrow::Cow::Borrowed(rgba);
    }
    let mut output = vec![255_u8; encoded_width as usize * encoded_height as usize * 4];
    for y in 0..height as usize {
        let source_start = y * width as usize * 4;
        let target_start = y * encoded_width as usize * 4;
        output[target_start..target_start + width as usize * 4]
            .copy_from_slice(&rgba[source_start..source_start + width as usize * 4]);
    }
    std::borrow::Cow::Owned(output)
}

fn sync_existing_file(path: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("open staged file for sync: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("sync staged file: {error}"))
}

fn verify_mp4(path: &Path) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("stat mp4: {error}"))?;
    if metadata.len() < 32 {
        return Err("the encoder produced an unexpectedly small mp4".to_string());
    }
    let mut file =
        File::open(path).map_err(|error| format!("open mp4 for verification: {error}"))?;
    let mut header = [0_u8; 64];
    let read = file
        .read(&mut header)
        .map_err(|error| format!("read mp4 header: {error}"))?;
    if !header[..read].windows(4).any(|window| window == b"ftyp") {
        return Err("mp4 does not contain an ftyp box near the beginning".to_string());
    }
    Ok(())
}

fn reject_sequence_name_conflicts(folder: &Path, filenames: &[String]) -> Result<(), String> {
    if !folder.exists() {
        return Ok(());
    }
    for filename in filenames {
        let target = folder.join(filename);
        if target.exists() {
            return Err(format!(
                "png sequence would overwrite an existing file: {}",
                target.display()
            ));
        }
    }
    Ok(())
}

fn publish_sequence_into_folder(
    staging: &Path,
    folder: &Path,
    filenames: &[String],
) -> Result<(), String> {
    let folder_existed = folder.exists();
    std::fs::create_dir_all(folder)
        .map_err(|error| format!("create png sequence folder: {error}"))?;
    reject_sequence_name_conflicts(folder, filenames)?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for filename in filenames {
        let source = staging.join(filename);
        let target = folder.join(filename);
        if let Err(error) = std::fs::rename(&source, &target) {
            for (published, original) in moved.into_iter().rev() {
                let _ = std::fs::rename(published, original);
            }
            if !folder_existed {
                let _ = std::fs::remove_dir(folder);
            }
            return Err(format!("publish png sequence frame: {error}"));
        }
        moved.push((target, source));
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create output directory: {error}"))?;
    }
    Ok(())
}

fn media_staging_path(target: &Path, job_id: u64, extension: &str) -> PathBuf {
    let name = target
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("media");
    target
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!(
            ".{name}.q0enc-{}-{job_id}.tmp.{extension}",
            std::process::id()
        ))
}

/// The zip a PNG sequence in `folder` is packed into: beside it, named after it.
pub(crate) fn sequence_zip_path(folder: &Path) -> PathBuf {
    let name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "frames".to_string());
    folder.with_file_name(format!("{name}.zip"))
}

/// Packs the frames `filenames` of `folder` into [`sequence_zip_path`], under
/// a folder of the same name. PNGs are compressed already, so they are stored.
fn pack_sequence_zip(folder: &Path, filenames: &[String]) -> Result<(), String> {
    let zip_path = sequence_zip_path(folder);
    let folder_name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "frames".to_string());
    let file = File::create(&zip_path).map_err(|error| format!("create the zip: {error}"))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let options = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let result = (|| {
        for filename in filenames {
            let bytes = std::fs::read(folder.join(filename))
                .map_err(|error| format!("read {filename}: {error}"))?;
            zip.start_file(format!("{folder_name}/{filename}"), options)
                .map_err(|error| format!("pack {filename}: {error}"))?;
            zip.write_all(&bytes)
                .map_err(|error| format!("pack {filename}: {error}"))?;
        }
        zip.finish()
            .and_then(|mut writer| writer.flush().map_err(Into::into))
            .map_err(|error| format!("finish the zip: {error}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&zip_path);
    }
    result
}

fn sequence_staging_path(target: &Path, job_id: u64) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("frames");
    target
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!(".{name}.q0enc-{}-{job_id}.tmp", std::process::id()))
}

fn decimal_digits(mut value: u32) -> u32 {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn validate_sequence_prefix(prefix: &str) -> Result<(), String> {
    validate_windows_file_component(prefix, "png sequence prefix")
}

fn validate_sequence_subfolder(name: &str) -> Result<(), String> {
    validate_windows_file_component(name, "png sequence subfolder")
}

fn validate_windows_file_component(value: &str, label: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if value == "." || value == ".." {
        return Err(format!("{label} cannot be a relative path marker"));
    }
    if value.chars().any(|character| {
        matches!(
            character,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        )
    }) {
        return Err(format!("{label} contains a path character"));
    }
    Ok(())
}

pub fn source_last_frame(project: &ProjectV2, q0rg_id: u16) -> u16 {
    project
        .q0rgs
        .iter()
        .find(|q0rg| q0rg.q0rg_id == q0rg_id)
        .map(|q0rg| q0rg.frame_count.max(1).saturating_sub(1))
        .unwrap_or(0)
}

fn project_stem(file_path: Option<&Path>) -> String {
    file_path
        .and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("movie")
        .to_string()
}

pub fn suggested_output_path(
    file_path: Option<&Path>,
    format: ExportFormat,
    image_codec: ImageCodec,
) -> PathBuf {
    let stem = project_stem(file_path);
    let name = match format {
        ExportFormat::PngSequence => format!("{stem}-frames"),
        ExportFormat::Image => format!("{stem}.{}", image_codec.extension()),
        other => format!("{stem}.{}", other.extension()),
    };
    file_path
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(""))
        .join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use q0s_format::v2::{
        Asset, BitmapAsset, Placement, ProjectDependencyKind, ProjectDependencyNode,
        ProjectDependencySource, Target, Transform2D, Tween,
    };

    fn unique_output(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("q0enc-{label}-{}-{nonce}", std::process::id()))
    }

    fn visual_project(frame_count: u16) -> ProjectV2 {
        let mut project = crate::state::default_project();
        project.meta.stage_width = 1;
        project.meta.stage_height = 1;
        project.q0rgs[0].frame_count = frame_count;
        project.assets.push(Asset::Bitmap(BitmapAsset {
            asset_id: 1,
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255].into(),
        }));
        project.q0rgs[0].layers[0].push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame: 0,
            target: Target::Asset(1),
            transform: Transform2D::IDENTITY,
            tween: Tween::None,
            fx: Default::default(),
        });
        project
    }

    fn wait_for_queue(state: &mut Q0EncState) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut statuses = Vec::new();
        while state.queue_running || state.has_active_job() {
            statuses.extend(state.poll_events());
            assert!(
                std::time::Instant::now() < deadline,
                "q0enc worker timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        statuses.extend(state.poll_events());
        statuses
    }

    #[test]
    fn parallel_frames_preserve_order_and_bound_render_ahead() {
        use std::sync::atomic::AtomicUsize;
        let cancel = AtomicBool::new(false);
        let started = AtomicUsize::new(0);
        let mut seen = Vec::new();
        let workers = 4;
        let outcome = ordered_render_frames(
            25..=48,
            workers,
            &cancel,
            |frame| {
                started.fetch_add(1, Ordering::SeqCst);
                if frame == 25 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(frame)
            },
            |offset, frame| {
                assert_eq!(frame, 25 + offset as u16);
                // Each worker has one queued frame and one in preparation.
                let consumed = offset as usize + 1;
                assert!(started.load(Ordering::SeqCst) <= consumed + workers * 2);
                seen.push(frame);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(outcome, WorkerOutcome::Completed));
        assert_eq!(seen, (25..=48).collect::<Vec<_>>());
    }

    #[test]
    fn parallel_frames_release_waiting_workers_on_cancel_and_error() {
        for stop in ["cancel", "render", "encode", "panic"] {
            let cancel = AtomicBool::new(false);
            let mut seen = Vec::new();
            let result = ordered_render_frames(
                0..=30,
                4,
                &cancel,
                |frame| {
                    if frame == 3 && stop == "render" {
                        return Err("render failed".into());
                    }
                    assert!(!(frame == 3 && stop == "panic"), "simulated renderer panic");
                    Ok(frame)
                },
                |_, frame| {
                    seen.push(frame);
                    if frame == 2 && stop == "cancel" {
                        cancel.store(true, Ordering::Release);
                    }
                    if frame == 2 && stop == "encode" {
                        return Err("encode failed".into());
                    }
                    Ok(())
                },
            );
            if stop == "cancel" {
                assert!(matches!(result, Ok(WorkerOutcome::Cancelled)));
            } else {
                assert!(result.is_err());
            }
            assert_eq!(seen, vec![0, 1, 2]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cancelled_mp4_preserves_destination_and_removes_staging() {
        let project = visual_project(12);
        let output = unique_output("cancel-movie").with_extension("mp4");
        std::fs::write(&output, b"existing movie").unwrap();
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Mp4, None);
        state.width = 64;
        state.height = 64;
        state.output_text = output.display().to_string();
        state.enqueue(&project).unwrap();
        let cancel = AtomicBool::new(false);
        let job = &state.queue[0];
        let outcome = export_mp4(job, &cancel, |completed, _, _| {
            if completed == 2 {
                cancel.store(true, Ordering::Release);
            }
        })
        .unwrap();
        assert!(matches!(outcome, WorkerOutcome::Cancelled));
        assert_eq!(std::fs::read(&output).unwrap(), b"existing movie");
        assert!(!media_staging_path(&output, job.id, "mp4").exists());
        std::fs::remove_file(output).unwrap();
    }

    #[test]
    fn q0enc_defaults_match_the_new_project_stage() {
        let project = crate::state::default_project();
        let state = Q0EncState::default();
        assert_eq!(state.width, u32::from(project.meta.stage_width));
        assert_eq!(state.height, u32::from(project.meta.stage_height));
        assert_eq!(state.render_scale, 1.0);
    }

    #[test]
    fn upscale_factor_drives_pixel_export_dimensions() {
        let mut project = crate::state::default_project();
        project.meta.stage_width = 640;
        project.meta.stage_height = 360;
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);

        state.set_render_scale(&project, 2.5);
        assert_eq!(state.render_scale, 2.5);
        assert_eq!((state.width, state.height), (1600, 900));

        for format in [
            ExportFormat::Mp4,
            ExportFormat::Q0v,
            ExportFormat::PngSequence,
            ExportFormat::Gif,
            ExportFormat::Image,
        ] {
            state.selected_format = format;
            let options = state.current_options();
            assert_eq!((options.width, options.height), (1600, 900));
        }
    }

    #[test]
    fn q0s_validation_does_not_require_pixel_dimensions() {
        let project = crate::state::default_project();
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.selected_format = ExportFormat::Q0s;
        state.width = 0;
        state.height = 0;
        assert!(state.current_options().validate(&project).is_ok());
    }

    #[test]
    fn q0v_is_a_synchronised_video_and_audio_container() {
        assert!(ExportFormat::Q0v.carries_video());
        assert!(ExportFormat::Q0v.carries_audio());
        assert_eq!(
            Q0vStreams::default(),
            Q0vStreams {
                video: true,
                audio: true
            }
        );

        let clock = MediaClock {
            fps: 24,
            audio_sample_rate: 48_000,
        };
        assert_eq!(clock.video_frame_ticks(240), 10 * MEDIA_TICKS_PER_SECOND);
        assert_eq!(
            clock.audio_sample_ticks(480_000),
            10 * MEDIA_TICKS_PER_SECOND
        );
        assert_eq!(clock.audio_samples_for_video_frame(0), 0..2000);
        assert_eq!(clock.audio_samples_for_video_frame(23), 46_000..48_000);
    }

    #[test]
    fn q0v_rejects_an_empty_container() {
        let project = crate::state::default_project();
        let options = ExportOptions {
            format: ExportFormat::Q0v,
            source_q0rg_id: 1,
            entire_timeline: true,
            first_frame: 0,
            last_frame: 23,
            width: 640,
            height: 360,
            supersampling: 2,
            transparent: false,
            image_codec: ImageCodec::Png,
            jpeg_quality: 90,
            sequence_prefix: "frame".into(),
            sequence_create_subfolder: true,
            gif_loop: true,
            gif_speed: 10,
            mp4_bitrate: 8_000_000,
            q0v_streams: Q0vStreams {
                video: false,
                audio: false,
            },
        };
        assert_eq!(
            options.validate(&project).unwrap_err(),
            "q0v must contain video, audio, or both"
        );
    }

    #[test]
    fn queue_waits_for_an_explicit_start() {
        let project = crate::state::default_project();
        let output = unique_output("wait.q0s");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue");

        assert!(state.poll_events().is_empty());
        assert!(!output.exists());
        state.cancel_job(1);
    }

    #[test]
    fn q0s_job_uses_an_immutable_snapshot_and_round_trips() {
        let mut project = crate::state::default_project();
        project.meta.name = "snapshot before edits".to_string();
        let output = unique_output("СЃРЅРёРјРѕРє").with_extension("q0s");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue");

        project.meta.name = "changed after enqueue".to_string();
        state.start_queue();
        let statuses = wait_for_queue(&mut state);
        assert!(statuses
            .iter()
            .any(|status| status.contains("q0enc exported q0s")));
        let parsed = q0s_format::parse_q0s_v2(&std::fs::read(&output).expect("read q0s"))
            .expect("parse q0s");
        assert_eq!(parsed.meta.name, "snapshot before edits");
        assert!(matches!(state.queue[0].state, JobState::Completed));
        std::fs::remove_file(output).expect("cleanup q0s");
    }

    #[test]
    fn q0s_starts_at_the_selected_scene_from_the_queued_snapshot() {
        let ctx = egui::Context::default();
        let mut app = crate::app::EditorApp::default();
        app.handle(&ctx, crate::app::Action::AddScene);
        let source = app.session.current_q0rg_id;
        let project = &mut app.state.project;
        project.q0rgs[0].frame_count = 8;
        project.q0rgs[1].frame_count = 1;
        project.runtime.camera.enabled = true;
        let old_camera = project.default_camera_state();
        project.runtime.camera.insert_key(6, old_camera);
        project
            .runtime
            .scene3d
            .setup_mut(source, project.meta.stage_width, project.meta.stage_height)
            .camera
            .enabled = true;
        let output = unique_output("starting-scene").with_extension("q0s");

        app.handle(&ctx, crate::app::Action::OpenQ0Enc);
        assert_eq!(app.q0enc.starting_scene_q0rg_id, source);
        let project = &app.state.project;
        let state = &mut app.q0enc;
        state.output_text = output.display().to_string();
        state.enqueue(project).expect("queue the second scene");
        state.starting_scene_q0rg_id = project.meta.entry_q0rg_id;
        state.start_queue();
        let statuses = wait_for_queue(state);
        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "{statuses:?}"
        );
        let parsed = q0s_format::parse_q0s_v2(&std::fs::read(&output).expect("read exported q0s"))
            .expect("parse exported q0s");
        assert_eq!(parsed.meta.entry_q0rg_id, source);
        assert_eq!(parsed.scenes(), project.scenes());
        assert_eq!(parsed.runtime.scene3d, project.runtime.scene3d);
        assert_eq!(parsed.runtime.camera, Default::default());
        assert_eq!(project.meta.entry_q0rg_id, 1);
        assert!(project.runtime.camera.has_keyframe(6));
        std::fs::remove_file(output).expect("cleanup q0s");
    }

    #[test]
    fn q0s_job_accepts_equivalent_noncanonical_editor_order() {
        let mut project = visual_project(8);
        project.assets.push(Asset::Bitmap(BitmapAsset {
            asset_id: 2,
            width: 1,
            height: 1,
            rgba: vec![0, 255, 0, 255].into(),
        }));
        project.assets.swap(0, 1);
        let layer = &mut project.q0rgs[0].layers[0];
        layer.push_placement(Placement {
            pivot: None,
            instance_id: 0,
            frame: 6,
            target: Target::Asset(1),
            transform: Transform2D {
                tx: 6.0,
                ..Transform2D::IDENTITY
            },
            tween: Tween::None,
            fx: Default::default(),
        });
        layer.placements.swap(0, 1);
        layer.explicit_keyframes = vec![5, 2];

        let output = unique_output("noncanonical-order").with_extension("q0s");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue q0s");
        state.start_queue();
        let statuses = wait_for_queue(&mut state);

        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "queue state: {:?}; statuses: {statuses:?}",
            state.queue[0].state
        );
        let parsed = q0s_format::parse_q0s_v2(&std::fs::read(&output).expect("read q0s"))
            .expect("parse q0s");
        assert_eq!(
            parsed.assets.iter().map(Asset::id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            parsed.q0rgs[0].layers[0]
                .placements
                .iter()
                .map(|placement| placement.frame)
                .collect::<Vec<_>>(),
            vec![0, 6]
        );
        assert_eq!(parsed.q0rgs[0].layers[0].explicit_keyframes, vec![2, 5]);
        std::fs::remove_file(output).expect("cleanup q0s");
    }

    #[test]
    fn q0s_queue_embeds_external_q0lang_relative_to_source_project() {
        let mut project = visual_project(1);
        project
            .runtime
            .project_graph
            .nodes
            .push(ProjectDependencyNode {
                node_id: 1,
                parent_node_id: None,
                alias: "game".into(),
                kind: ProjectDependencyKind::Q0lang,
                source: ProjectDependencySource::External("game.q0l".into()),
            });
        let dir = unique_output("q0lang-bundle-dir");
        std::fs::create_dir_all(&dir).expect("create q0lang bundle dir");
        let project_path = dir.join("movie.q1s");
        let source_path = dir.join("game.q0l");
        let output = dir.join("movie.q0s");
        let source = "import q0.time\npb func tick x {\n  return x + 1\n}\n";
        std::fs::write(&source_path, source).expect("write external q0l");

        let mut state = Q0EncState::default();
        state.open_for_project(&project, Some(&project_path));
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue bundled q0s");
        state.start_queue();
        let statuses = wait_for_queue(&mut state);
        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "queue state: {:?}; statuses: {statuses:?}",
            state.queue[0].state
        );

        std::fs::remove_file(&source_path).expect("remove q0l after queue export");
        let parsed = q0s_format::parse_q0s_v2(&std::fs::read(&output).expect("read bundled q0s"))
            .expect("parse bundled q0s");
        assert!(matches!(
            &parsed.runtime.project_graph.nodes[0].source,
            ProjectDependencySource::Embedded(bytes) if bytes == source.as_bytes()
        ));
        std::fs::remove_dir_all(&dir).expect("cleanup bundle dir");
    }

    #[test]
    fn image_job_renders_scaled_frame_and_decode_checks_it() {
        let project = visual_project(1);
        let output = unique_output("still").with_extension("png");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Image, None);
        state.width = 4;
        state.height = 3;
        state.supersampling = 1;
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue image");
        state.start_queue();
        wait_for_queue(&mut state);

        let decoded = image::open(&output).expect("open image").to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 3));
        assert_eq!(decoded.get_pixel(3, 2).0, [255, 0, 0, 255]);
        std::fs::remove_file(output).expect("cleanup image");
    }

    #[test]
    fn png_sequence_is_published_as_one_complete_subfolder() {
        let project = visual_project(2);
        let selected_folder = unique_output("frames-base");
        let output = selected_folder.join("shot-frames");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::PngSequence, None);
        state.width = 2;
        state.height = 2;
        state.supersampling = 1;
        state.sequence_create_subfolder = true;
        state.sequence_subfolder = "shot-frames".into();
        state.output_text = selected_folder.display().to_string();
        state.enqueue(&project).expect("enqueue sequence");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(output.join("frame_0001.png").is_file());
        assert!(output.join("frame_0002.png").is_file());
        assert_eq!(
            std::fs::read_dir(&output).expect("read sequence").count(),
            2
        );
        std::fs::remove_dir_all(selected_folder).expect("cleanup sequence");
    }

    #[test]
    fn existing_sequence_subfolder_is_preserved_on_failure() {
        let project = visual_project(1);
        let selected_folder = unique_output("existing-base");
        let output = selected_folder.join("existing-frames");
        std::fs::create_dir_all(&output).expect("create existing output");
        std::fs::write(output.join("keep.txt"), b"original").expect("seed output");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::PngSequence, None);
        state.sequence_create_subfolder = true;
        state.sequence_subfolder = "existing-frames".into();
        state.output_text = selected_folder.display().to_string();
        state.enqueue(&project).expect("enqueue sequence");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(matches!(state.queue[0].state, JobState::Failed(_)));
        assert_eq!(
            std::fs::read(output.join("keep.txt")).expect("preserved file"),
            b"original"
        );
        std::fs::remove_dir_all(selected_folder).expect("cleanup existing output");
    }

    #[test]
    fn every_still_codec_encodes_and_decodes_at_the_requested_size() {
        let rgba = [255, 20, 10, 128].repeat(6);
        for codec in ImageCodec::ALL {
            let bytes = encode_image(&rgba, 3, 2, codec, 87).expect("encode still codec");
            verify_encoded_image(&bytes, 3, 2).expect("decode still codec");
        }
    }

    #[test]
    fn transparent_still_keeps_a_real_alpha_channel() {
        let mut project = crate::state::default_project();
        project.meta.stage_width = 1;
        project.meta.stage_height = 1;
        project.q0rgs[0].frame_count = 1;
        let output = unique_output("transparent").with_extension("png");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Image, None);
        state.width = 1;
        state.height = 1;
        state.supersampling = 2;
        state.transparent = true;
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue transparent still");
        state.start_queue();
        wait_for_queue(&mut state);

        let decoded = image::open(&output)
            .expect("open transparent still")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [0, 0, 0, 0]);
        std::fs::remove_file(output).expect("cleanup transparent still");
    }

    #[test]
    fn opaque_still_uses_document_background_color() {
        let mut project = crate::state::default_project();
        project.meta.stage_width = 1;
        project.meta.stage_height = 1;
        project.meta.background_color = q0s_format::v2::Rgba {
            r: 18,
            g: 52,
            b: 86,
            a: 255,
        };
        project.q0rgs[0].frame_count = 1;
        let output = unique_output("document-background").with_extension("png");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Image, None);
        state.width = 1;
        state.height = 1;
        state.supersampling = 1;
        state.transparent = false;
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue opaque still");
        state.start_queue();
        wait_for_queue(&mut state);

        let decoded = image::open(&output).expect("open opaque still").to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [18, 52, 86, 255]);
        std::fs::remove_file(output).expect("cleanup opaque still");
    }
    #[test]
    fn cancelled_sequence_removes_its_private_staging_folder() {
        let project = visual_project(3);
        let output = unique_output("cancelled-frames");
        let options = ExportOptions {
            format: ExportFormat::PngSequence,
            source_q0rg_id: 1,
            entire_timeline: true,
            first_frame: 0,
            last_frame: 2,
            width: 2,
            height: 2,
            supersampling: 1,
            transparent: false,
            image_codec: ImageCodec::Png,
            jpeg_quality: 90,
            sequence_prefix: "frame".into(),
            sequence_create_subfolder: true,
            gif_loop: true,
            gif_speed: 10,
            mp4_bitrate: 8_000_000,
            q0v_streams: Q0vStreams::default(),
        };
        let job = ExportJob {
            id: 91,
            output_path: output.clone(),
            options,
            state: JobState::Running,
            completed_units: 0,
            total_units: 3,
            phase: "testing".into(),
            snapshot: project,
            source_project_path: None,
        };
        let cancel = AtomicBool::new(true);
        let outcome = execute_job(&job, &cancel, |_, _, _| {}).expect("cancel outcome");
        assert!(matches!(outcome, WorkerOutcome::Cancelled));
        assert!(!output.exists());
        assert!(!sequence_staging_path(&output, job.id).exists());
    }

    #[test]
    fn png_sequences_pack_into_one_zip_of_their_folder() {
        let root = std::env::temp_dir().join(format!("q0enc-zip-{}", std::process::id()));
        let folder = root.join("walk-frames");
        std::fs::create_dir_all(&folder).unwrap();
        let names = ["walk_0001.png".to_string(), "walk_0002.png".to_string()];
        for (index, name) in names.iter().enumerate() {
            std::fs::write(folder.join(name), [index as u8; 3]).unwrap();
        }
        pack_sequence_zip(&folder, &names).unwrap();
        let zip_path = sequence_zip_path(&folder);
        assert_eq!(zip_path, root.join("walk-frames.zip"));
        let mut archive = zip::ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        assert_eq!(archive.len(), 2);
        for (index, name) in names.iter().enumerate() {
            let mut entry = archive.by_index(index).unwrap();
            assert_eq!(entry.name(), format!("walk-frames/{name}"));
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, vec![index as u8; 3]);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn png_sequence_can_publish_directly_into_a_selected_folder() {
        let project = visual_project(2);
        let folder = unique_output("direct-frames");
        std::fs::create_dir(&folder).expect("create selected folder");
        std::fs::write(folder.join("keep.txt"), b"keep").expect("seed unrelated file");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::PngSequence, None);
        state.width = 2;
        state.height = 2;
        state.supersampling = 1;
        state.sequence_create_subfolder = false;
        state.output_text = folder.display().to_string();
        state.enqueue(&project).expect("enqueue direct sequence");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(matches!(state.queue[0].state, JobState::Completed));
        assert_eq!(std::fs::read(folder.join("keep.txt")).unwrap(), b"keep");
        assert!(folder.join("frame_0001.png").is_file());
        assert!(folder.join("frame_0002.png").is_file());
        std::fs::remove_dir_all(folder).expect("cleanup direct sequence");
    }

    #[test]
    fn gif_job_round_trips_all_frames() {
        let project = visual_project(2);
        let output = unique_output("animation").with_extension("gif");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Gif, None);
        state.width = 2;
        state.height = 2;
        state.supersampling = 1;
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue gif");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(matches!(state.queue[0].state, JobState::Completed));
        verify_gif(&output, 2, 2, 2).expect("verify exported gif");
        std::fs::remove_file(output).expect("cleanup gif");
    }

    #[test]
    fn q0v_job_without_audio_completes() {
        let project = visual_project(2);
        let output = unique_output("silent").with_extension("q0v");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Q0v, None);
        state.width = 2;
        state.height = 2;
        state.supersampling = 1;
        state.q0v_streams = Q0vStreams {
            video: true,
            audio: false,
        };
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue q0v");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "{:?}",
            state.queue[0].state
        );
        let parsed = q0video::q0v::Q0vFile::parse(std::fs::read(&output).unwrap())
            .expect("parse exported q0v");
        assert!(parsed.spec.video && !parsed.spec.audio);
        assert_eq!(parsed.frames.len(), 2);
        std::fs::remove_file(output).expect("cleanup q0v");
    }

    #[test]
    fn q0v_job_contains_seekable_video_and_duration_correct_pcm() {
        let project = visual_project(2);
        let output = unique_output("media").with_extension("q0v");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Q0v, None);
        state.width = 2;
        state.height = 2;
        state.supersampling = 1;
        state.q0v_streams = Q0vStreams {
            video: true,
            audio: true,
        };
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue q0v");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(matches!(state.queue[0].state, JobState::Completed));
        let parsed = q0video::q0v::Q0vFile::parse(std::fs::read(&output).unwrap())
            .expect("parse exported q0v");
        assert!(parsed.spec.video && parsed.spec.audio);
        assert_eq!(parsed.frames.len(), 2);
        assert_eq!(
            parsed.frames[0].offset, parsed.frames[1].offset,
            "the held frame is stored once"
        );
        assert_eq!(
            parsed.audio_samples_per_channel,
            parsed.spec.expected_audio_samples_per_channel()
        );
        assert_eq!(parsed.decode_frame_rgba(1).unwrap().len(), 2 * 2 * 4);
        std::fs::remove_file(output).expect("cleanup q0v");
    }

    #[cfg(windows)]
    #[test]
    fn mp4_job_uses_media_foundation_and_pads_odd_dimensions() {
        let project = visual_project(2);
        let output = unique_output("movie").with_extension("mp4");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Mp4, None);
        state.width = 1;
        state.height = 1;
        state.supersampling = 1;
        state.mp4_bitrate = 500_000;
        state.output_text = output.display().to_string();
        state.enqueue(&project).expect("enqueue mp4");
        state.start_queue();
        wait_for_queue(&mut state);

        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "{:?}",
            state.queue[0].state
        );
        verify_mp4(&output).expect("verify exported mp4");
        let bytes = std::fs::read(&output).unwrap();
        assert!(!bytes.windows(4).any(|data| data == b"mp4a"));
        std::fs::remove_file(output).expect("cleanup mp4");
    }

    #[cfg(windows)]
    #[test]
    fn mp4_job_exports_compressed_timeline_audio_and_omits_muted_audio() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../q0video/tests/fixtures/tone.mp3");
        let bytes = crate::audio::transcode_audio_to_q0v(&source).unwrap();
        for muted in [false, true] {
            let mut project = visual_project(24);
            project
                .assets
                .push(q0s_format::v2::Asset::Q0v(q0s_format::v2::Q0vAsset {
                    asset_id: 77,
                    bytes: bytes.clone().into(),
                }));
            project.audio_clips.push(q0s_format::v2::AudioClip {
                q0rg_id: 1,
                layer_id: 1,
                asset_id: 77,
                start_frame: 6,
                gain: 0.5,
                muted,
                ..Default::default()
            });
            let output = unique_output(if muted { "muted-audio" } else { "aac-audio" })
                .with_extension("mp4");
            let mut state = Q0EncState::default();
            state.open_for_project(&project, None);
            state.select_format(ExportFormat::Mp4, None);
            state.width = 64;
            state.height = 64;
            state.supersampling = 1;
            state.entire_timeline = false;
            state.first_frame = 6;
            state.last_frame = 17;
            state.output_text = output.display().to_string();
            state.enqueue(&project).unwrap();
            state.start_queue();
            wait_for_queue(&mut state);
            assert!(
                matches!(state.queue[0].state, JobState::Completed),
                "{:?}",
                state.queue[0].state
            );
            let bytes = std::fs::read(&output).unwrap();
            assert_eq!(bytes.windows(4).any(|data| data == b"mp4a"), !muted);
            std::fs::remove_file(output).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn mp4_job_exports_silence_before_delayed_timeline_audio_clip() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../q0video/tests/fixtures/tone.mp3");
        let bytes = crate::audio::transcode_audio_to_q0v(&source).unwrap();
        let mut project = visual_project(24);
        project
            .assets
            .push(q0s_format::v2::Asset::Q0v(q0s_format::v2::Q0vAsset {
                asset_id: 77,
                bytes: bytes.into(),
            }));
        // Audio starts at frame 15 while export starts at frame 0 (like guide.q1s).
        project.audio_clips.push(q0s_format::v2::AudioClip {
            q0rg_id: 1,
            layer_id: 1,
            asset_id: 77,
            start_frame: 15,
            gain: 1.0,
            muted: false,
            ..Default::default()
        });
        let output = unique_output("delayed-aac-audio").with_extension("mp4");
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Mp4, None);
        state.width = 64;
        state.height = 64;
        state.supersampling = 1;
        state.entire_timeline = true;
        state.output_text = output.display().to_string();
        state.enqueue(&project).unwrap();
        state.start_queue();
        wait_for_queue(&mut state);
        assert!(
            matches!(state.queue[0].state, JobState::Completed),
            "{:?}",
            state.queue[0].state
        );
        let mp4 = std::fs::read(&output).unwrap();
        assert!(mp4.windows(4).any(|data| data == b"mp4a"));
        std::fs::remove_file(output).unwrap();
    }

    #[test]
    fn image_codec_forces_the_matching_output_extension() {
        let project = visual_project(1);
        let mut state = Q0EncState::default();
        state.open_for_project(&project, None);
        state.select_format(ExportFormat::Image, None);
        state.select_image_codec(ImageCodec::WebP);
        state.output_text = unique_output("wrong-extension")
            .with_extension("png")
            .display()
            .to_string();
        state.enqueue(&project).expect("enqueue webp");
        assert_eq!(
            state.queue[0]
                .output_path
                .extension()
                .and_then(|extension| extension.to_str()),
            Some("webp")
        );
        state.cancel_job(state.queue[0].id);
    }

    #[test]
    fn suggested_path_keeps_the_project_directory_and_name() {
        let path = Path::new("folder with spaces/РіРµСЂРѕР№.q1s");
        assert_eq!(
            suggested_output_path(Some(path), ExportFormat::Q0s, ImageCodec::Png),
            PathBuf::from("folder with spaces/РіРµСЂРѕР№.q0s")
        );
        assert_eq!(
            suggested_output_path(Some(path), ExportFormat::Mp4, ImageCodec::Png),
            PathBuf::from("folder with spaces/РіРµСЂРѕР№.mp4")
        );
        assert_eq!(
            suggested_output_path(Some(path), ExportFormat::PngSequence, ImageCodec::Png),
            PathBuf::from("folder with spaces/РіРµСЂРѕР№-frames")
        );
    }
}
