use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::ptr;

#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use image::AnimationDecoder;

use crate::h264::{
    annex_b_is_idr, coded_dims, pack_h264_alpha_payload, split_annex_b_access_units,
    AnnexBAudReader, H264FrameEncoder,
};
use crate::q0v::{Q0vSpec, Q0vWriter, VideoCodec, FRAME_FLAG_KEYFRAME, MEDIA_TICKS_PER_SECOND};

pub const MAX_Q0V_PAYLOAD_BYTES: usize = 240 * 1024 * 1024;
const MAX_VIDEO_DIMENSION: u32 = 16_384;
const MAX_AUDIO_PCM_BYTES: usize = 240 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Video and animation file extensions supported for conversion into `q0v`.
pub const SUPPORTED_VIDEO_IMPORT_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "webm", "mov", "mkv", "avi", "ogv", "flv", "wmv", "mpg", "mpeg", "ts", "m2ts",
    "3gp", "gif", "apng",
];

/// Audio file extensions supported for import/conversion into `q0v`.
pub const SUPPORTED_AUDIO_IMPORT_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "ogg", "flac", "m4a", "aac", "opus", "aiff", "aif", "wma", "weba", "ac3",
];

/// Optional resize, frame-rate, and trim controls when converting a video to `q0v`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VideoImportOptions {
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub target_fps: Option<u32>,
    pub start_secs: Option<f64>,
    pub end_secs: Option<f64>,
}

/// Metadata returned by a fast `ffprobe` inspection of a video file.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoProbeInfo {
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration_secs: Option<f64>,
    pub estimated_frames: Option<u32>,
    pub has_alpha: bool,
    pub has_audio: bool,
}

impl VideoProbeInfo {
    /// Conservative rough estimate (in bytes) of a `q0v` v3 H.264 (+ optional
    /// H.264 alpha + Ogg/Vorbis audio) container for the given `options`. Used
    /// to decide whether to show import options for very long or 4K clips.
    pub fn estimated_q0v_bytes(&self, options: &VideoImportOptions) -> u64 {
        let (w, h) = self.scaled_dimensions(options);
        let fps = options.target_fps.unwrap_or(self.fps).clamp(1, 240);
        let duration = match (self.duration_secs, options.start_secs, options.end_secs) {
            (Some(total), start, end) => {
                let s = start.unwrap_or(0.0).clamp(0.0, total);
                let e = end.unwrap_or(total).clamp(s, total);
                (e - s).max(0.0)
            }
            (None, Some(s), Some(e)) if e > s => e - s,
            _ => return 0,
        };
        let frames = (duration * f64::from(fps)).ceil().max(1.0) as u64;
        // H.264 Main (GOP=30) averages ~0.003-0.005 bytes/pixel/frame opaque,
        // ~0.005-0.008 bytes/pixel/frame with an alpha plane.
        let pixels = u64::from(w) * u64::from(h);
        let bpp_divisor = if self.has_alpha { 160 } else { 250 };
        let video_bytes = frames.saturating_mul((pixels / bpp_divisor).max(512));
        let audio_bytes = if self.has_audio {
            (duration * 24_000.0) as u64
        } else {
            0
        };
        video_bytes.saturating_add(audio_bytes)
    }

    pub fn scaled_dimensions(&self, options: &VideoImportOptions) -> (u32, u32) {
        let (mut w, mut h) = (self.width.max(1), self.height.max(1));
        let mut scale = 1.0_f64;
        if let Some(max_w) = options.max_width.filter(|&v| v > 0 && v < w) {
            scale = scale.min(f64::from(max_w) / f64::from(w));
        }
        if let Some(max_h) = options.max_height.filter(|&v| v > 0 && v < h) {
            scale = scale.min(f64::from(max_h) / f64::from(h));
        }
        if scale < 1.0 {
            w = (((f64::from(w) * scale).round() as u32) & !1).max(2);
            h = (((f64::from(h) * scale).round() as u32) & !1).max(2);
        }
        (w, h)
    }
}

/// Shared progress & cancellation handle for a background media import.
#[derive(Debug, Default)]
pub struct ImportProgress {
    cancel: AtomicBool,
    frames_done: AtomicU32,
    total_frames_hint: AtomicU32,
    payload_bytes: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportProgressSnapshot {
    pub frames_done: u32,
    pub total_frames_hint: u32,
    pub payload_bytes: u64,
    pub cancelled: bool,
}

impl ImportProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> ImportProgressSnapshot {
        ImportProgressSnapshot {
            frames_done: self.frames_done.load(Ordering::Relaxed),
            total_frames_hint: self.total_frames_hint.load(Ordering::Relaxed),
            payload_bytes: self.payload_bytes.load(Ordering::Relaxed),
            cancelled: self.cancel.load(Ordering::Relaxed),
        }
    }

    fn set_total_hint(&self, frames: u32) {
        self.total_frames_hint.store(frames, Ordering::Relaxed);
    }

    fn record_frame(&self, frames_done: u32, payload_bytes: u64) {
        self.frames_done.store(frames_done, Ordering::Relaxed);
        self.payload_bytes.store(payload_bytes, Ordering::Relaxed);
    }
}

pub fn is_supported_video_extension(extension: &str) -> bool {
    SUPPORTED_VIDEO_IMPORT_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

pub fn is_supported_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_supported_video_extension)
}

pub fn is_supported_audio_extension(extension: &str) -> bool {
    SUPPORTED_AUDIO_IMPORT_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

/// Returns true when `path` is an animated image (`gif`, `apng`, animated `png`,
/// or animated `webp`) that should be converted into an animated `q0v` asset
/// rather than flattened into a single-frame bitmap.
pub fn is_animated_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("gif") || ext.eq_ignore_ascii_case("apng") {
        return true;
    }
    if ext.eq_ignore_ascii_case("png") {
        return is_animated_png_file(path);
    }
    if ext.eq_ignore_ascii_case("webp") {
        return is_animated_webp_file(path);
    }
    false
}

fn is_animated_png_file(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0_u8; 8];
    if file.read_exact(&mut header).is_err() || header != PNG_SIGNATURE {
        return false;
    }
    for _ in 0..32 {
        let mut chunk_header = [0_u8; 8];
        if file.read_exact(&mut chunk_header).is_err() {
            return false;
        }
        let length = u32::from_be_bytes([
            chunk_header[0],
            chunk_header[1],
            chunk_header[2],
            chunk_header[3],
        ]);
        let chunk_type = &chunk_header[4..8];
        if chunk_type == b"acTL" && length >= 8 {
            let mut data = [0_u8; 8];
            if file.read_exact(&mut data).is_ok() {
                let num_frames = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                return num_frames > 1;
            }
            return false;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return false;
        }
        let skip = i64::from(length) + 4;
        if std::io::Seek::seek(&mut file, std::io::SeekFrom::Current(skip)).is_err() {
            return false;
        }
    }
    false
}

fn is_animated_webp_file(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0_u8; 64];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    if n < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return false;
    }
    if n >= 21 && &buf[12..16] == b"VP8X" && (buf[20] & 0x02) != 0 {
        return true;
    }
    buf[12..n].windows(4).any(|w| w == b"ANIM")
}

/// Fast metadata probe for video files (returns `None` if `ffprobe` is not
/// available or the file has no video stream).
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
pub fn probe_video_info(path: &Path) -> Option<VideoProbeInfo> {
    let probed = probe_media_streams(path).ok()?;
    let fps = rounded_fps(probed.fps_num, probed.fps_den).ok()?;
    let estimated_frames = probed
        .duration_secs
        .filter(|&d| d.is_finite() && d > 0.0)
        .map(|d| (d * f64::from(fps)).round().clamp(1.0, u32::MAX as f64) as u32);
    Some(VideoProbeInfo {
        codec_name: probed.codec_name,
        width: probed.width,
        height: probed.height,
        fps,
        duration_secs: probed.duration_secs,
        estimated_frames,
        has_alpha: probed.has_alpha,
        has_audio: probed.audio.is_some(),
    })
}

#[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
pub fn probe_video_info(_path: &Path) -> Option<VideoProbeInfo> {
    None
}

/// Convert any supported video or animated image (`mp4`, `webm`, `mov`, `mkv`,
/// `avi`, `gif`, `apng`, animated `webp`, etc.) into a portable `q0v` container,
/// preserving alpha transparency and embedded audio whenever present.
pub fn transcode_video_to_q0v(path: &Path) -> Result<Vec<u8>, String> {
    let progress = ImportProgress::new();
    transcode_video_to_q0v_with_options(path, VideoImportOptions::default(), &progress)
}

pub fn transcode_video_to_q0v_with_options(
    path: &Path,
    options: VideoImportOptions,
    progress: &ImportProgress,
) -> Result<Vec<u8>, String> {
    if progress.is_cancelled() {
        return Err("import cancelled".to_string());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();

    let use_pure_rust_anim = options == VideoImportOptions::default();
    if use_pure_rust_anim && ext.eq_ignore_ascii_case("gif") {
        return transcode_gif_to_q0v(path, progress);
    }
    if use_pure_rust_anim
        && (ext.eq_ignore_ascii_case("apng")
            || (ext.eq_ignore_ascii_case("png") && is_animated_png_file(path)))
    {
        return transcode_apng_to_q0v(path, progress);
    }

    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    {
        match transcode_via_ffmpeg(path, options, progress) {
            FfmpegOutcome::Ok(bytes) => Ok(bytes),
            FfmpegOutcome::Error(error) => {
                if progress.is_cancelled() {
                    return Err("import cancelled".to_string());
                }
                #[cfg(windows)]
                if options == VideoImportOptions::default() {
                    if let Ok(bytes) = transcode_via_media_foundation(path, progress) {
                        return Ok(bytes);
                    }
                }
                Err(error)
            }
            FfmpegOutcome::Unavailable => {
                if ext.eq_ignore_ascii_case("gif") {
                    return transcode_gif_to_q0v(path, progress);
                }
                if ext.eq_ignore_ascii_case("apng")
                    || (ext.eq_ignore_ascii_case("png") && is_animated_png_file(path))
                {
                    return transcode_apng_to_q0v(path, progress);
                }
                #[cfg(windows)]
                {
                    transcode_via_media_foundation(path, progress).map_err(|mf_error| {
                        format!(
                            "could not decode .{ext} with Media Foundation ({mf_error}); install `ffmpeg` and `ffprobe` in PATH for full WebM/MOV/MKV/alpha support"
                        )
                    })
                }
                #[cfg(not(windows))]
                {
                    Err(format!(
                        "importing .{ext} requires `ffmpeg` and `ffprobe` in PATH"
                    ))
                }
            }
        }
    }

    #[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
    {
        let _ = (path, options, progress);
        Err(format!(
            "converting .{ext} to q0v is not supported on this platform"
        ))
    }
}

/// Backward-compatible alias for [`transcode_video_to_q0v`].
pub fn transcode_mp4_to_q0v(path: &Path) -> Result<Vec<u8>, String> {
    transcode_video_to_q0v(path)
}

pub type ImportReceiver = std::sync::mpsc::Receiver<Result<Vec<u8>, String>>;

/// Start media-to-q0v conversion on a dedicated worker thread with live
/// progress and cancellation support.
pub fn spawn_video_to_q0v_with_options(
    path: PathBuf,
    options: VideoImportOptions,
) -> Result<(Arc<ImportProgress>, ImportReceiver), String> {
    let progress = ImportProgress::new();
    let worker_progress = Arc::clone(&progress);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("q0video-media-import".to_string())
        .spawn(move || {
            let result = transcode_video_to_q0v_with_options(&path, options, &worker_progress);
            let _ = sender.send(result);
        })
        .map_err(|error| format!("start media import worker: {error}"))?;
    Ok((progress, receiver))
}

/// Start media-to-q0v conversion on a dedicated worker thread.
pub fn spawn_video_to_q0v(
    path: PathBuf,
) -> Result<std::sync::mpsc::Receiver<Result<Vec<u8>, String>>, String> {
    spawn_video_to_q0v_with_options(path, VideoImportOptions::default()).map(|(_, rx)| rx)
}

/// Backward-compatible alias for [`spawn_video_to_q0v`].
pub fn spawn_mp4_to_q0v(
    path: PathBuf,
) -> Result<std::sync::mpsc::Receiver<Result<Vec<u8>, String>>, String> {
    spawn_video_to_q0v(path)
}

// ---------------------------------------------------------------------------
// Fast PNG encoding helper for pure-Rust / Media Foundation import paths

fn encode_frame_png_fast(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;

    let mut png = Vec::new();
    let encoder = PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Sub);
    let opaque = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[3] == u8::MAX);
    let written = if opaque {
        let rgb: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        encoder.write_image(&rgb, width, height, image::ColorType::Rgb8)
    } else {
        encoder.write_image(rgba, width, height, image::ColorType::Rgba8)
    };
    written.map_err(|error| format!("encode q0v frame png: {error}"))?;
    Ok(png)
}

// ---------------------------------------------------------------------------
// Pure-Rust animated GIF & APNG decoders (full RGBA alpha, zero external deps)

fn transcode_gif_to_q0v(path: &Path, progress: &ImportProgress) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read gif file: {error}"))?;
    let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
        .map_err(|error| format!("decode gif header: {error}"))?;
    encode_animated_frames_to_q0v(decoder.into_frames(), "gif", progress)
}

fn transcode_apng_to_q0v(path: &Path, progress: &ImportProgress) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read apng file: {error}"))?;
    let decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes))
        .map_err(|error| format!("decode apng header: {error}"))?;
    if !decoder.is_apng() {
        return Err("png file is not animated (missing acTL chunk)".to_string());
    }
    encode_animated_frames_to_q0v(decoder.apng().into_frames(), "apng", progress)
}

fn encode_animated_frames_to_q0v(
    frames_iter: image::Frames<'_>,
    label: &str,
    progress: &ImportProgress,
) -> Result<Vec<u8>, String> {
    let mut raw_frames: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut width = 0_u32;
    let mut height = 0_u32;
    let mut total_delay_ms = 0_f64;
    let mut current_pts = 0_u64;
    let mut any_alpha = false;

    for frame_result in frames_iter {
        if progress.is_cancelled() {
            return Err("import cancelled".to_string());
        }
        let frame = frame_result.map_err(|error| format!("decode {label} frame: {error}"))?;
        let (delay_num, delay_den) = frame.delay().numer_denom_ms();
        let delay_ms = if delay_num == 0 || delay_den == 0 {
            100.0
        } else {
            f64::from(delay_num) / f64::from(delay_den)
        };
        let buffer = frame.into_buffer();
        let (fw, fh) = buffer.dimensions();
        if fw == 0 || fh == 0 {
            continue;
        }
        if width == 0 {
            if fw > MAX_VIDEO_DIMENSION || fh > MAX_VIDEO_DIMENSION {
                return Err(format!(
                    "{label} dimensions {fw}x{fh} exceed the {MAX_VIDEO_DIMENSION}px limit"
                ));
            }
            width = fw;
            height = fh;
        } else if fw != width || fh != height {
            return Err(format!(
                "{label} frame dimensions changed midstream ({fw}x{fh} vs {width}x{height})"
            ));
        }
        let raw = buffer.into_raw();
        if !any_alpha && raw.as_chunks::<4>().0.iter().any(|px| px[3] != u8::MAX) {
            any_alpha = true;
        }
        raw_frames.push((current_pts, raw));
        let delay_ticks = ((delay_ms / 1000.0) * MEDIA_TICKS_PER_SECOND as f64).round() as u64;
        current_pts = current_pts.saturating_add(delay_ticks.max(1));
        total_delay_ms += delay_ms;
    }

    if raw_frames.is_empty() || width == 0 || height == 0 {
        return Err(format!("{label} contains no decodable frames"));
    }
    let avg_ms = (total_delay_ms / raw_frames.len() as f64).max(1.0);
    let fps = (1000.0 / avg_ms).round().clamp(1.0, 240.0) as u32;
    let timeline_frames = u32::try_from(raw_frames.len())
        .map_err(|_| format!("{label} contains too many frames for q0v"))?;
    progress.set_total_hint(timeline_frames);

    let spec = Q0vSpec {
        width,
        height,
        fps,
        timeline_frames,
        video: true,
        audio: false,
        audio_sample_rate: 0,
        audio_channels: 0,
    };

    // Tiny pixel-art sprites (<64x64) stay lossless PNG (smaller than H.264
    // headers and pixel-exact); larger animations use compact Q0V v3 H.264.
    if width < 64 && height < 64 {
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec)?;
        let mut prev_raw: Option<Vec<u8>> = None;
        let mut total_payload = 0_usize;
        for (idx, (pts, raw)) in raw_frames.into_iter().enumerate() {
            if progress.is_cancelled() {
                return Err("import cancelled".to_string());
            }
            if prev_raw.as_deref() == Some(raw.as_slice()) {
                writer.repeat_video_frame(pts)?;
            } else {
                let encoded = encode_frame_png_fast(&raw, width, height)?;
                total_payload = total_payload
                    .checked_add(encoded.len())
                    .ok_or_else(|| "converted q0v size overflows".to_string())?;
                if total_payload > MAX_Q0V_PAYLOAD_BYTES {
                    return Err(
                        "converted q0v would exceed the 240 MiB project media limit".to_string()
                    );
                }
                writer.write_video_frame(pts, &encoded)?;
                prev_raw = Some(raw);
            }
            progress.record_frame((idx + 1) as u32, total_payload as u64);
        }
        return Ok(writer.finish()?.into_inner());
    }

    let video_codec = if any_alpha {
        VideoCodec::H264Alpha
    } else {
        VideoCodec::H264
    };
    let mut encoder = H264FrameEncoder::new(width, height, fps, any_alpha)?;
    let mut writer = Q0vWriter::new_video(Cursor::new(Vec::new()), spec, video_codec)?;
    let mut prev_raw: Option<Vec<u8>> = None;
    let mut total_payload = 0_usize;
    for (idx, (pts, raw)) in raw_frames.into_iter().enumerate() {
        if progress.is_cancelled() {
            return Err("import cancelled".to_string());
        }
        if prev_raw.as_deref() == Some(raw.as_slice()) {
            writer.repeat_video_frame(pts)?;
        } else {
            let (payload, is_keyframe) = encoder.encode_rgba(&raw)?;
            total_payload = total_payload
                .checked_add(payload.len())
                .ok_or_else(|| "converted q0v size overflows".to_string())?;
            if total_payload > MAX_Q0V_PAYLOAD_BYTES {
                return Err(
                    "converted q0v would exceed the 240 MiB project media limit".to_string()
                );
            }
            let flags = if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 };
            writer.write_video_frame_with_flags(pts, &payload, flags)?;
            prev_raw = Some(raw);
        }
        progress.record_frame((idx + 1) as u32, total_payload as u64);
    }
    Ok(writer.finish()?.into_inner())
}

// ---------------------------------------------------------------------------
// FFmpeg + FFprobe universal media decoder (Windows, Linux, macOS)

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
enum FfmpegOutcome {
    Ok(Vec<u8>),
    Unavailable,
    Error(String),
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn configure_subprocess(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
struct ProbedMedia {
    codec_name: String,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    duration_secs: Option<f64>,
    has_alpha: bool,
    audio: Option<ProbedAudio>,
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
#[derive(Clone, Copy)]
struct ProbedAudio {
    sample_rate: u32,
    channels: u16,
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn parse_fraction(value: &str) -> Option<(u32, u32)> {
    let mut parts = value.trim().split('/');
    let num: u32 = parts.next()?.trim().parse().ok()?;
    let den: u32 = parts.next().unwrap_or("1").trim().parse().ok()?;
    (num > 0 && den > 0).then_some((num, den))
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn parse_duration_tag(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if let Ok(seconds) = trimmed.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.0).then_some(seconds);
    }
    // Matroska `TAG:DURATION=HH:MM:SS.nnnnnnnnn`
    let mut parts = trimmed.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    let total = hours * 3600.0 + minutes * 60.0 + seconds;
    (total.is_finite() && total > 0.0).then_some(total)
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn probe_media_streams(path: &Path) -> Result<ProbedMedia, FfmpegOutcome> {
    let mut cmd = std::process::Command::new("ffprobe");
    configure_subprocess(&mut cmd);
    let output = cmd
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,pix_fmt,duration,sample_rate,channels:stream_tags=alpha_mode,DURATION:format=duration",
            "-of",
            "default=noprint_wrappers=0",
        ])
        .arg(path)
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FfmpegOutcome::Unavailable
            } else {
                FfmpegOutcome::Error(format!("run ffprobe: {error}"))
            }
        })?;
    if !output.status.success() {
        return Err(FfmpegOutcome::Error(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);

    #[derive(Default)]
    struct StreamAcc {
        codec_type: String,
        codec_name: String,
        width: u32,
        height: u32,
        avg_rate: Option<(u32, u32)>,
        r_rate: Option<(u32, u32)>,
        pix_fmt: String,
        alpha_tag: bool,
        duration: Option<f64>,
        sample_rate: u32,
        channels: u16,
    }

    let mut streams: Vec<StreamAcc> = Vec::new();
    let mut current: Option<StreamAcc> = None;
    let mut in_format = false;
    let mut format_duration: Option<f64> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        match line {
            "[STREAM]" => {
                current = Some(StreamAcc::default());
                in_format = false;
                continue;
            }
            "[/STREAM]" => {
                if let Some(s) = current.take() {
                    streams.push(s);
                }
                continue;
            }
            "[FORMAT]" => {
                in_format = true;
                continue;
            }
            "[/FORMAT]" => {
                in_format = false;
                continue;
            }
            _ => {}
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if in_format {
            if key == "duration" {
                format_duration = format_duration.or_else(|| parse_duration_tag(value));
            }
            continue;
        }
        let Some(s) = current.as_mut() else {
            continue;
        };
        match key {
            "codec_type" => s.codec_type = value.trim().to_ascii_lowercase(),
            "codec_name" => s.codec_name = value.trim().to_ascii_lowercase(),
            "width" => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    s.width = v;
                }
            }
            "height" => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    s.height = v;
                }
            }
            "avg_frame_rate" => s.avg_rate = parse_fraction(value),
            "r_frame_rate" => s.r_rate = parse_fraction(value),
            "pix_fmt" => s.pix_fmt = value.trim().to_ascii_lowercase(),
            "TAG:alpha_mode" => s.alpha_tag = value.trim() == "1",
            "duration" | "TAG:DURATION" => {
                s.duration = s.duration.or_else(|| parse_duration_tag(value));
            }
            "sample_rate" => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    s.sample_rate = v;
                }
            }
            "channels" => {
                if let Ok(v) = value.trim().parse::<u16>() {
                    s.channels = v;
                }
            }
            _ => {}
        }
    }

    let video = streams
        .iter()
        .find(|s| s.codec_type == "video" && s.width > 0 && s.height > 0)
        .ok_or_else(|| {
            FfmpegOutcome::Error("media file has no decodable video stream".to_string())
        })?;
    if video.width > MAX_VIDEO_DIMENSION || video.height > MAX_VIDEO_DIMENSION {
        return Err(FfmpegOutcome::Error(format!(
            "video dimensions {}x{} exceed the {MAX_VIDEO_DIMENSION}px limit",
            video.width, video.height
        )));
    }
    let is_reasonable = |(n, d): (u32, u32)| {
        let fps = f64::from(n) / f64::from(d);
        (0.5..=240.0).contains(&fps)
    };
    let (fps_num, fps_den) = video
        .avg_rate
        .filter(|&r| is_reasonable(r))
        .or_else(|| video.r_rate.filter(|&r| is_reasonable(r)))
        .unwrap_or((30, 1));

    let has_alpha = video.alpha_tag
        || video.pix_fmt.contains("rgba")
        || video.pix_fmt.contains("argb")
        || video.pix_fmt.contains("bgra")
        || video.pix_fmt.contains("abgr")
        || video.pix_fmt.contains("yuva")
        || video.pix_fmt.contains("gbrap")
        || video.pix_fmt.contains("ya8")
        || video.pix_fmt.contains("ya16");

    let audio = streams
        .iter()
        .find(|s| s.codec_type == "audio" && s.sample_rate > 0 && s.channels > 0)
        .map(|a| ProbedAudio {
            sample_rate: a.sample_rate.clamp(8_000, 192_000),
            channels: a.channels.clamp(1, 2),
        });

    Ok(ProbedMedia {
        codec_name: video.codec_name.clone(),
        width: video.width,
        height: video.height,
        fps_num,
        fps_den,
        duration_secs: format_duration.or(video.duration),
        has_alpha,
        audio,
    })
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn probe_audio_stream(path: &Path) -> Option<ProbedAudio> {
    let mut cmd = std::process::Command::new("ffprobe");
    configure_subprocess(&mut cmd);
    let output = cmd
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=sample_rate,channels",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sample_rate = 0_u32;
    let mut channels = 0_u16;
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "sample_rate" => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    sample_rate = v;
                }
            }
            "channels" => {
                if let Ok(v) = value.trim().parse::<u16>() {
                    channels = v;
                }
            }
            _ => {}
        }
    }
    (sample_rate > 0 && channels > 0).then_some(ProbedAudio {
        sample_rate: sample_rate.clamp(8_000, 192_000),
        channels: channels.clamp(1, 2),
    })
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
struct TempFileGuard(PathBuf);

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
impl TempFileGuard {
    fn unique(stem: &str, ext: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("{stem}-{}-{seq}-{nonce}.{ext}", std::process::id()));
        Self(path)
    }
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
struct EncodedH264Video {
    width: u32,
    height: u32,
    codec: VideoCodec,
    frames: Vec<(Vec<u8>, u32)>,
}

/// Encode video directly via FFmpeg's `libx264` into Q0V v3 H.264 (or H.264 +
/// H.264 alpha) Access Units. Color streams live over `pipe:1` with Access Unit
/// Delimiters (`aud=1`) for real-time progress and instant cancellation.
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn extract_video_h264_ffmpeg(
    path: &Path,
    video: &ProbedMedia,
    options: VideoImportOptions,
    input_decoder: Option<&str>,
    progress: &ImportProgress,
) -> Result<EncodedH264Video, FfmpegOutcome> {
    use std::process::Stdio;

    let (out_width, out_height) = VideoProbeInfo {
        codec_name: video.codec_name.clone(),
        width: video.width,
        height: video.height,
        fps: rounded_fps(video.fps_num, video.fps_den).unwrap_or(30),
        duration_secs: video.duration_secs,
        estimated_frames: None,
        has_alpha: video.has_alpha,
        has_audio: video.audio.is_some(),
    }
    .scaled_dimensions(&options);
    let (cw, ch) = coded_dims(out_width, out_height);
    let use_alpha = video.has_alpha;

    let mut prefix_filters = Vec::new();
    if out_width != video.width || out_height != video.height {
        prefix_filters.push(format!("scale={out_width}:{out_height}:flags=lanczos"));
    }
    if cw as u32 != out_width || ch as u32 != out_height {
        if use_alpha {
            prefix_filters.push(format!("format=rgba,pad={cw}:{ch}:0:0:color=black@0"));
        } else {
            prefix_filters.push(format!("pad={cw}:{ch}:0:0:color=black"));
        }
    }
    let prefix = if prefix_filters.is_empty() {
        String::new()
    } else {
        format!("{},", prefix_filters.join(","))
    };

    let alpha_guard = use_alpha.then(|| TempFileGuard::unique("q0v-alpha-h264", "h264"));

    let mut cmd = std::process::Command::new("ffmpeg");
    configure_subprocess(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "0"]);
    // FFmpeg's built-in native `vp8`/`vp9` decoders silently discard the alpha
    // channel (`BlockAdditional` / `yuva420p`). Selecting `libvpx`/`libvpx-vp9`
    // BEFORE `-i` unlocks full RGBA alpha decoding for WebM.
    if let Some(decoder) = input_decoder {
        cmd.args(["-c:v", decoder]);
    }
    if let Some(start) = options.start_secs.filter(|&s| s.is_finite() && s > 0.0) {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(path);
    if let Some(end) = options.end_secs.filter(|&e| e.is_finite() && e > 0.0) {
        let start = options.start_secs.unwrap_or(0.0).max(0.0);
        if end > start {
            cmd.args(["-t", &format!("{:.3}", end - start)]);
        }
    }

    let target_fps = options
        .target_fps
        .filter(|&f| f > 0)
        .map(|f| f.clamp(1, 240));
    // Constrained Baseline (CAVLC) + 15-frame GOP: ~23% faster pure-Rust
    // decode and 2x faster random-access scrubbing than Main/GOP=30.
    let common_x264 = [
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-profile:v",
        "baseline",
        "-bf",
        "0",
        "-g",
        "15",
        "-keyint_min",
        "15",
        "-sc_threshold",
        "0",
        "-x264-params",
        "repeat-headers=1:aud=1",
        "-threads",
        "0",
    ];

    if let Some(alpha_tmp) = alpha_guard.as_ref() {
        let graph = format!(
            "[0:v:0]{prefix}format=rgba,split=2[rgb][a];\
             [rgb]scale=out_color_matrix=bt601:out_range=full,format=yuvj420p[y_rgb];\
             [a]alphaextract,scale=in_range=full:out_range=full,format=yuvj420p[y_a]"
        );
        cmd.args(["-filter_complex", &graph]);
        // Output 0: color H.264 stream on stdout for live progress & cancellation.
        cmd.args(["-map", "[y_rgb]", "-an", "-sn", "-dn"]);
        if let Some(fps) = target_fps {
            cmd.args(["-r", &fps.to_string()]);
        }
        cmd.args(common_x264)
            .args(["-crf", "22", "-f", "h264", "pipe:1"]);
        // Output 1: full-range grayscale alpha H.264 stream to temp file.
        cmd.args(["-map", "[y_a]", "-an", "-sn", "-dn"]);
        if let Some(fps) = target_fps {
            cmd.args(["-r", &fps.to_string()]);
        }
        cmd.args(common_x264)
            .args(["-crf", "20", "-f", "h264", "-y"])
            .arg(&alpha_tmp.0);
    } else {
        cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn"]);
        if let Some(fps) = target_fps {
            cmd.args(["-r", &fps.to_string()]);
        }
        let vf = format!("{prefix}scale=out_color_matrix=bt601:out_range=full,format=yuvj420p");
        cmd.args(["-vf", &vf])
            .args(common_x264)
            .args(["-crf", "22", "-f", "h264", "pipe:1"]);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            FfmpegOutcome::Unavailable
        } else {
            FfmpegOutcome::Error(format!("start ffmpeg: {error}"))
        }
    })?;

    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| FfmpegOutcome::Error("ffmpeg stdout unavailable".to_string()))?;
    let mut reader = AnnexBAudReader::new(BufReader::with_capacity(256 * 1024, stdout));
    let mut color_aus: Vec<Vec<u8>> = Vec::new();
    let mut total_payload = 0_usize;
    let mut read_error: Option<String> = None;

    loop {
        if progress.is_cancelled() {
            read_error = Some("import cancelled".to_string());
            break;
        }
        match reader.read_next_au() {
            Ok(Some(au)) => {
                total_payload = match total_payload.checked_add(au.len()) {
                    Some(sum) => sum,
                    None => {
                        read_error = Some("converted q0v size overflows".to_string());
                        break;
                    }
                };
                if total_payload > MAX_Q0V_PAYLOAD_BYTES {
                    read_error = Some(
                        "converted q0v exceeded the 240 MiB limit — try lower resolution, lower FPS, or trimming the clip"
                            .to_string(),
                    );
                    break;
                }
                color_aus.push(au);
                progress.record_frame(color_aus.len() as u32, total_payload as u64);
            }
            Ok(None) => break,
            Err(err) => {
                read_error = Some(format!("read ffmpeg h264 stream: {err}"));
                break;
            }
        }
    }

    if read_error.is_some() || progress.is_cancelled() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|error| FfmpegOutcome::Error(format!("wait for ffmpeg: {error}")))?;
    let stderr_text = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    if progress.is_cancelled() {
        return Err(FfmpegOutcome::Error("import cancelled".to_string()));
    }
    if let Some(err) = read_error {
        return Err(FfmpegOutcome::Error(err));
    }
    if !status.success() {
        let detail = stderr_text.trim();
        return Err(FfmpegOutcome::Error(if detail.is_empty() {
            format!("ffmpeg video encode failed with status {status}")
        } else {
            format!("ffmpeg video encode failed: {detail}")
        }));
    }
    if color_aus.is_empty() {
        return Err(FfmpegOutcome::Error(
            "media file contained no decodable video frames".to_string(),
        ));
    }

    if let Some(alpha_tmp) = alpha_guard.as_ref() {
        let alpha_bytes = std::fs::read(&alpha_tmp.0)
            .map_err(|err| FfmpegOutcome::Error(format!("read ffmpeg alpha stream: {err}")))?;
        let alpha_aus = split_annex_b_access_units(&alpha_bytes);
        if alpha_aus.len() != color_aus.len() {
            return Err(FfmpegOutcome::Error(format!(
                "ffmpeg alpha frame count ({}) disagreed with color frame count ({})",
                alpha_aus.len(),
                color_aus.len()
            )));
        }
        let mut combined_total = 0_usize;
        let mut frames = Vec::with_capacity(color_aus.len());
        for (idx, (color_au, alpha_au)) in color_aus.iter().zip(alpha_aus.iter()).enumerate() {
            let packed =
                pack_h264_alpha_payload(color_au, alpha_au).map_err(FfmpegOutcome::Error)?;
            combined_total = combined_total
                .checked_add(packed.len())
                .ok_or_else(|| FfmpegOutcome::Error("converted q0v size overflows".to_string()))?;
            if combined_total > MAX_Q0V_PAYLOAD_BYTES {
                return Err(FfmpegOutcome::Error(
                    "converted q0v exceeded the 240 MiB limit — try lower resolution, lower FPS, or trimming the clip"
                        .to_string(),
                ));
            }
            let is_idr = idx == 0 || annex_b_is_idr(color_au);
            let flags = if is_idr { FRAME_FLAG_KEYFRAME } else { 0 };
            frames.push((packed, flags));
        }
        progress.record_frame(frames.len() as u32, combined_total as u64);
        Ok(EncodedH264Video {
            width: out_width,
            height: out_height,
            codec: VideoCodec::H264Alpha,
            frames,
        })
    } else {
        let frames = color_aus
            .into_iter()
            .enumerate()
            .map(|(idx, au)| {
                let is_idr = idx == 0 || annex_b_is_idr(&au);
                let flags = if is_idr { FRAME_FLAG_KEYFRAME } else { 0 };
                (au, flags)
            })
            .collect();
        Ok(EncodedH264Video {
            width: out_width,
            height: out_height,
            codec: VideoCodec::H264,
            frames,
        })
    }
}

/// Fallback when FFmpeg is installed without `libx264`: pipe decoded raw RGBA
/// frames from FFmpeg and encode them with our built-in pure-Rust H.264 encoder.
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn extract_video_raw_to_rust_h264_ffmpeg(
    path: &Path,
    video: &ProbedMedia,
    options: VideoImportOptions,
    input_decoder: Option<&str>,
    fps: u32,
    progress: &ImportProgress,
) -> Result<EncodedH264Video, FfmpegOutcome> {
    use std::process::Stdio;

    let (out_width, out_height) = VideoProbeInfo {
        codec_name: video.codec_name.clone(),
        width: video.width,
        height: video.height,
        fps,
        duration_secs: video.duration_secs,
        estimated_frames: None,
        has_alpha: video.has_alpha,
        has_audio: video.audio.is_some(),
    }
    .scaled_dimensions(&options);
    let frame_bytes = (out_width as usize)
        .checked_mul(out_height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| FfmpegOutcome::Error("video frame size overflows".to_string()))?;

    let mut cmd = std::process::Command::new("ffmpeg");
    configure_subprocess(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "0"]);
    if let Some(decoder) = input_decoder {
        cmd.args(["-c:v", decoder]);
    }
    if let Some(start) = options.start_secs.filter(|&s| s.is_finite() && s > 0.0) {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(path);
    if let Some(end) = options.end_secs.filter(|&e| e.is_finite() && e > 0.0) {
        let start = options.start_secs.unwrap_or(0.0).max(0.0);
        if end > start {
            cmd.args(["-t", &format!("{:.3}", end - start)]);
        }
    }
    cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn"]);
    if let Some(target_fps) = options.target_fps.filter(|&f| f > 0) {
        cmd.args(["-r", &target_fps.clamp(1, 240).to_string()]);
    }
    if out_width != video.width || out_height != video.height {
        cmd.args([
            "-vf",
            &format!("scale={out_width}:{out_height}:flags=lanczos"),
        ]);
    }
    cmd.args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            FfmpegOutcome::Unavailable
        } else {
            FfmpegOutcome::Error(format!("start ffmpeg: {error}"))
        }
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| FfmpegOutcome::Error("ffmpeg stdout unavailable".to_string()))?;
    let mut reader = BufReader::with_capacity(512 * 1024, stdout);
    let mut encoder = H264FrameEncoder::new(out_width, out_height, fps, video.has_alpha)
        .map_err(FfmpegOutcome::Error)?;
    let mut frame_buf = vec![0_u8; frame_bytes];
    let mut frames = Vec::new();
    let mut total_payload = 0_usize;
    let mut read_error: Option<String> = None;

    loop {
        if progress.is_cancelled() {
            read_error = Some("import cancelled".to_string());
            break;
        }
        match read_exact_or_eof(&mut reader, &mut frame_buf) {
            Ok(false) => break,
            Ok(true) => match encoder.encode_rgba(&frame_buf) {
                Ok((payload, is_keyframe)) => {
                    total_payload = match total_payload.checked_add(payload.len()) {
                        Some(sum) => sum,
                        None => {
                            read_error = Some("converted q0v size overflows".to_string());
                            break;
                        }
                    };
                    if total_payload > MAX_Q0V_PAYLOAD_BYTES {
                        read_error = Some(
                            "converted q0v exceeded the 240 MiB limit — try lower resolution, lower FPS, or trimming the clip"
                                .to_string(),
                        );
                        break;
                    }
                    let flags = if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 };
                    frames.push((payload, flags));
                    progress.record_frame(frames.len() as u32, total_payload as u64);
                }
                Err(err) => {
                    read_error = Some(err);
                    break;
                }
            },
            Err(err) => {
                read_error = Some(format!("read ffmpeg raw frame: {err}"));
                break;
            }
        }
    }

    if read_error.is_some() || progress.is_cancelled() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|error| FfmpegOutcome::Error(format!("wait for ffmpeg: {error}")))?;
    if progress.is_cancelled() {
        return Err(FfmpegOutcome::Error("import cancelled".to_string()));
    }
    if let Some(err) = read_error {
        return Err(FfmpegOutcome::Error(err));
    }
    if !status.success() || frames.is_empty() {
        return Err(FfmpegOutcome::Error(
            "media file contained no decodable video frames".to_string(),
        ));
    }
    Ok(EncodedH264Video {
        width: out_width,
        height: out_height,
        codec: if video.has_alpha {
            VideoCodec::H264Alpha
        } else {
            VideoCodec::H264
        },
        frames,
    })
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
enum ExtractedAudio {
    OggVorbis {
        bytes: Vec<u8>,
        sample_rate: u32,
        channels: u16,
        samples_per_channel: u64,
    },
    Pcm {
        samples: Vec<i16>,
        sample_rate: u32,
        channels: u16,
    },
}

/// Encode video audio track to compact Ogg/Vorbis (`AudioCodec::Source`, ~10x
/// smaller than PCM) verified through `symphonia` so playback is guaranteed
/// identical across all targets.
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn extract_audio_ogg_ffmpeg(
    path: &Path,
    audio: &ProbedAudio,
    options: VideoImportOptions,
    progress: Option<&ImportProgress>,
) -> Option<ExtractedAudio> {
    use std::process::Stdio;

    if progress.is_some_and(ImportProgress::is_cancelled) {
        return None;
    }
    let mut cmd = std::process::Command::new("ffmpeg");
    configure_subprocess(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if let Some(start) = options.start_secs.filter(|&s| s.is_finite() && s > 0.0) {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(path);
    if let Some(end) = options.end_secs.filter(|&e| e.is_finite() && e > 0.0) {
        let start = options.start_secs.unwrap_or(0.0).max(0.0);
        if end > start {
            cmd.args(["-t", &format!("{:.3}", end - start)]);
        }
    }
    let mut child = cmd
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-c:a",
            "libvorbis",
            "-q:a",
            "5",
            "-ar",
            &audio.sample_rate.to_string(),
            "-ac",
            &audio.channels.to_string(),
            "-f",
            "ogg",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut ogg = Vec::new();
    let mut chunk = [0_u8; 32 * 1024];
    loop {
        if progress.is_some_and(ImportProgress::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if ogg.len().saturating_add(n) > MAX_Q0V_PAYLOAD_BYTES {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                ogg.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let status = child.wait().ok()?;
    if !status.success() || ogg.is_empty() {
        return None;
    }
    let decoded = crate::audio::decode_source(&ogg).ok()?;
    let samples_per_channel = decoded.samples_per_channel();
    if samples_per_channel == 0 {
        return None;
    }
    Some(ExtractedAudio::OggVorbis {
        bytes: ogg,
        sample_rate: decoded.sample_rate,
        channels: decoded.channels,
        samples_per_channel,
    })
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated frame from ffmpeg",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn extract_audio_pcm_ffmpeg(
    path: &Path,
    audio: &ProbedAudio,
    options: VideoImportOptions,
    progress: Option<&ImportProgress>,
) -> Option<Vec<i16>> {
    use std::process::Stdio;

    if progress.is_some_and(ImportProgress::is_cancelled) {
        return None;
    }
    let mut cmd = std::process::Command::new("ffmpeg");
    configure_subprocess(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if let Some(start) = options.start_secs.filter(|&s| s.is_finite() && s > 0.0) {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(path);
    if let Some(end) = options.end_secs.filter(|&e| e.is_finite() && e > 0.0) {
        let start = options.start_secs.unwrap_or(0.0).max(0.0);
        if end > start {
            cmd.args(["-t", &format!("{:.3}", end - start)]);
        }
    }
    let mut child = cmd
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-acodec",
            "pcm_s16le",
            "-ar",
            &audio.sample_rate.to_string(),
            "-ac",
            &audio.channels.to_string(),
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 32 * 1024];
    loop {
        if progress.is_some_and(ImportProgress::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_AUDIO_PCM_BYTES {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let status = child.wait().ok()?;
    if !status.success() || raw.is_empty() {
        return None;
    }
    let frame_bytes = usize::from(audio.channels) * 2;
    let aligned_len = raw.len() - (raw.len() % frame_bytes);
    if aligned_len == 0 {
        return None;
    }
    let samples: Vec<i16> = raw[..aligned_len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    Some(samples)
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn transcode_via_ffmpeg(
    path: &Path,
    options: VideoImportOptions,
    progress: &ImportProgress,
) -> FfmpegOutcome {
    let video = match probe_media_streams(path) {
        Ok(video) => video,
        Err(outcome) => return outcome,
    };
    let (eff_fps_num, eff_fps_den) = match options.target_fps.filter(|&f| f > 0) {
        Some(fps) => (fps.clamp(1, 240), 1),
        None => (video.fps_num, video.fps_den),
    };
    let fps = match rounded_fps(eff_fps_num, eff_fps_den) {
        Ok(fps) => fps,
        Err(err) => return FfmpegOutcome::Error(err),
    };
    if let Some(duration) = video.duration_secs {
        let start = options.start_secs.unwrap_or(0.0).clamp(0.0, duration);
        let end = options.end_secs.unwrap_or(duration).clamp(start, duration);
        let hint = ((end - start).max(0.0) * f64::from(fps))
            .round()
            .clamp(1.0, u32::MAX as f64) as u32;
        progress.set_total_hint(hint);
    }

    let preferred_decoder = match video.codec_name.as_str() {
        "vp9" => Some("libvpx-vp9"),
        "vp8" => Some("libvpx"),
        _ => None,
    };

    let encoded =
        match extract_video_h264_ffmpeg(path, &video, options, preferred_decoder, progress) {
            Ok(result) => result,
            Err(FfmpegOutcome::Unavailable) => return FfmpegOutcome::Unavailable,
            Err(FfmpegOutcome::Error(first_err)) => {
                if progress.is_cancelled() {
                    return FfmpegOutcome::Error("import cancelled".to_string());
                }
                let retry_default = if preferred_decoder.is_some() {
                    extract_video_h264_ffmpeg(path, &video, options, None, progress)
                } else {
                    Err(FfmpegOutcome::Error(first_err.clone()))
                };
                match retry_default {
                    Ok(result) => result,
                    Err(FfmpegOutcome::Unavailable) => return FfmpegOutcome::Unavailable,
                    Err(FfmpegOutcome::Error(_)) => {
                        if progress.is_cancelled() {
                            return FfmpegOutcome::Error("import cancelled".to_string());
                        }
                        // Fallback for stripped FFmpeg builds lacking `libx264`:
                        // decode raw RGBA via FFmpeg and encode in pure Rust.
                        match extract_video_raw_to_rust_h264_ffmpeg(
                            path,
                            &video,
                            options,
                            preferred_decoder,
                            fps,
                            progress,
                        ) {
                            Ok(result) => result,
                            Err(outcome) => return outcome,
                        }
                    }
                    Err(FfmpegOutcome::Ok(_)) => unreachable!(),
                }
            }
            Err(FfmpegOutcome::Ok(_)) => unreachable!(),
        };

    if progress.is_cancelled() {
        return FfmpegOutcome::Error("import cancelled".to_string());
    }

    let timeline_frames = match u32::try_from(encoded.frames.len()) {
        Ok(n) => n,
        Err(_) => {
            return FfmpegOutcome::Error("video contains too many frames for q0v".to_string())
        }
    };

    let audio_track = video.audio.and_then(|audio| {
        extract_audio_ogg_ffmpeg(path, &audio, options, Some(progress)).or_else(|| {
            extract_audio_pcm_ffmpeg(path, &audio, options, Some(progress)).map(|samples| {
                ExtractedAudio::Pcm {
                    samples,
                    sample_rate: audio.sample_rate,
                    channels: audio.channels,
                }
            })
        })
    });
    if progress.is_cancelled() {
        return FfmpegOutcome::Error("import cancelled".to_string());
    }
    let has_audio = audio_track.is_some();
    let (audio_sample_rate, audio_channels) = match audio_track.as_ref() {
        Some(ExtractedAudio::OggVorbis {
            sample_rate,
            channels,
            ..
        })
        | Some(ExtractedAudio::Pcm {
            sample_rate,
            channels,
            ..
        }) => (*sample_rate, *channels),
        None => (0, 0),
    };

    let spec = Q0vSpec {
        width: encoded.width,
        height: encoded.height,
        fps,
        timeline_frames,
        video: true,
        audio: has_audio,
        audio_sample_rate,
        audio_channels,
    };
    let mut writer = match Q0vWriter::new_video(Cursor::new(Vec::new()), spec, encoded.codec) {
        Ok(writer) => writer,
        Err(err) => return FfmpegOutcome::Error(err),
    };

    for (index, (payload, flags)) in encoded.frames.iter().enumerate() {
        let timestamp = (index as u64)
            .saturating_mul(MEDIA_TICKS_PER_SECOND)
            .saturating_mul(u64::from(eff_fps_den))
            / u64::from(eff_fps_num.max(1));
        if let Err(err) = writer.write_video_frame_with_flags(timestamp, payload, *flags) {
            return FfmpegOutcome::Error(err);
        }
    }
    match audio_track {
        Some(ExtractedAudio::OggVorbis {
            bytes,
            samples_per_channel,
            ..
        }) => {
            if let Err(err) = writer.write_audio_encoded(&bytes, samples_per_channel) {
                return FfmpegOutcome::Error(err);
            }
        }
        Some(ExtractedAudio::Pcm { samples, .. }) => {
            if let Err(err) = writer.write_audio_pcm_i16(&samples) {
                return FfmpegOutcome::Error(err);
            }
        }
        None => {}
    }
    match writer.finish() {
        Ok(cursor) => {
            let bytes = cursor.into_inner();
            if bytes.len() > MAX_Q0V_PAYLOAD_BYTES {
                FfmpegOutcome::Error(
                    "converted q0v exceeded the 240 MiB limit — try lower resolution, lower FPS, or trimming the clip"
                        .to_string(),
                )
            } else {
                FfmpegOutcome::Ok(bytes)
            }
        }
        Err(err) => FfmpegOutcome::Error(err),
    }
}

/// Decode an audio file using `ffmpeg` (for formats not handled natively by
/// `symphonia`, such as `m4a`, `aac`, `opus`, `aiff`, `wma`, `weba`, `ac3`).
#[cfg(any(windows, all(unix, not(target_os = "android"))))]
pub fn decode_audio_via_ffmpeg(path: &Path) -> Result<crate::audio::DecodedAudio, String> {
    let audio = probe_audio_stream(path).ok_or_else(|| {
        "could not probe audio stream (ensure `ffmpeg` and `ffprobe` are in PATH)".to_string()
    })?;
    let pcm = extract_audio_pcm_ffmpeg(path, &audio, VideoImportOptions::default(), None)
        .ok_or_else(|| "ffmpeg failed to decode audio stream".to_string())?;
    let mut pcm_le_bytes = Vec::with_capacity(pcm.len() * 2);
    for sample in pcm {
        pcm_le_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(crate::audio::DecodedAudio {
        sample_rate: audio.sample_rate,
        channels: audio.channels,
        pcm_le_bytes,
    })
}

#[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
pub fn decode_audio_via_ffmpeg(_path: &Path) -> Result<crate::audio::DecodedAudio, String> {
    Err("ffmpeg audio decoding is not supported on this platform".to_string())
}

// ---------------------------------------------------------------------------
// Windows Media Foundation fallback (zero external dependencies)

#[cfg(windows)]
fn transcode_via_media_foundation(
    path: &Path,
    progress: &ImportProgress,
) -> Result<Vec<u8>, String> {
    let session = MediaFoundationSession::start()?;
    let reader = create_video_reader(path)?;
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    let preserve_alpha = configure_mf_video_output(&reader, stream)?;

    let current_type = unsafe { reader.GetCurrentMediaType(stream) }
        .map_err(|error| format!("query decoded video format: {error}"))?;
    let (width, height) = unpack_ratio(
        unsafe { current_type.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|error| format!("query decoded video dimensions: {error}"))?,
    );
    if width == 0 || height == 0 {
        return Err("decoded video dimensions are zero".to_string());
    }
    let (fps_numerator, fps_denominator) = unsafe { current_type.GetUINT64(&MF_MT_FRAME_RATE) }
        .map(unpack_ratio)
        .unwrap_or((30, 1));
    let fps = rounded_fps(fps_numerator, fps_denominator)?;
    let stride = unsafe { current_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|value| value as i32)
        .unwrap_or_else(|_| width.saturating_mul(4) as i32);

    let mut encoder = H264FrameEncoder::new(width, height, fps, preserve_alpha)?;
    let mut decoded_frames = Vec::<DecodedFrame>::new();
    let mut total_payload_bytes = 0_usize;
    loop {
        if progress.is_cancelled() {
            return Err("import cancelled".to_string());
        }
        let mut flags = 0_u32;
        let mut timestamp = 0_i64;
        let mut sample = None;
        unsafe {
            reader
                .ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .map_err(|error| format!("decode video sample: {error}"))?;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(sample) = sample else {
            continue;
        };
        let rgba = sample_to_rgba(&sample, width, height, stride, preserve_alpha)?;
        let (payload, is_keyframe) = encoder.encode_rgba(&rgba)?;
        total_payload_bytes = total_payload_bytes
            .checked_add(payload.len())
            .ok_or_else(|| "converted q0v size overflows".to_string())?;
        if total_payload_bytes > MAX_Q0V_PAYLOAD_BYTES {
            return Err(
                "converted q0v exceeded the 240 MiB limit — try lower resolution, lower FPS, or trimming the clip"
                    .to_string(),
            );
        }
        let frame_flags = if is_keyframe || decoded_frames.is_empty() {
            FRAME_FLAG_KEYFRAME
        } else {
            0
        };
        decoded_frames.push(DecodedFrame {
            timestamp,
            payload,
            flags: frame_flags,
        });
        progress.record_frame(decoded_frames.len() as u32, total_payload_bytes as u64);
    }
    drop(reader);
    drop(session);

    if decoded_frames.is_empty() {
        return Err("video contains no decodable video frames".to_string());
    }
    let timeline_frames = u32::try_from(decoded_frames.len())
        .map_err(|_| "video contains too many frames for q0v".to_string())?;
    let spec = Q0vSpec {
        width,
        height,
        fps,
        timeline_frames,
        video: true,
        audio: false,
        audio_sample_rate: 0,
        audio_channels: 0,
    };
    let first_timestamp = decoded_frames
        .first()
        .map(|frame| frame.timestamp.max(0) as u64)
        .unwrap_or(0);
    let video_codec = if preserve_alpha {
        VideoCodec::H264Alpha
    } else {
        VideoCodec::H264
    };
    let mut writer = Q0vWriter::new_video(Cursor::new(Vec::new()), spec, video_codec)?;
    for frame in decoded_frames {
        let timestamp = frame.timestamp.max(0) as u64;
        writer.write_video_frame_with_flags(
            timestamp.saturating_sub(first_timestamp),
            &frame.payload,
            frame.flags,
        )?;
    }
    Ok(writer.finish()?.into_inner())
}

#[cfg(windows)]
fn configure_mf_video_output(reader: &IMFSourceReader, stream: u32) -> Result<bool, String> {
    for (subtype, has_alpha) in [(MFVideoFormat_ARGB32, true), (MFVideoFormat_RGB32, false)] {
        let output_type = unsafe { MFCreateMediaType() }
            .map_err(|error| format!("create video decode media type: {error}"))?;
        let ok = unsafe {
            output_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .is_ok()
                && output_type.SetGUID(&MF_MT_SUBTYPE, &subtype).is_ok()
                && reader
                    .SetCurrentMediaType(stream, None, &output_type)
                    .is_ok()
        };
        if ok {
            return Ok(has_alpha);
        }
    }
    Err("connect Media Foundation decoder to RGB32/ARGB32".to_string())
}

#[cfg(windows)]
struct DecodedFrame {
    timestamp: i64,
    payload: Vec<u8>,
    flags: u32,
}

#[cfg(windows)]
struct MediaFoundationSession {
    com_initialized: bool,
    mf_started: bool,
}

#[cfg(windows)]
impl MediaFoundationSession {
    fn start() -> Result<Self, String> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|error| format!("initialize com for video import: {error}"))?;
            let mut session = Self {
                com_initialized: true,
                mf_started: false,
            };
            MFStartup(MF_VERSION, MFSTARTUP_FULL)
                .map_err(|error| format!("start media foundation for video import: {error}"))?;
            session.mf_started = true;
            Ok(session)
        }
    }
}

#[cfg(windows)]
impl Drop for MediaFoundationSession {
    fn drop(&mut self) {
        unsafe {
            if self.mf_started {
                let _ = MFShutdown();
            }
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
fn create_video_reader(path: &Path) -> Result<IMFSourceReader, String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 2) }
        .map_err(|error| format!("create video reader attributes: {error}"))?;
    let attributes =
        attributes.ok_or_else(|| "media foundation returned no reader attributes".to_string())?;
    unsafe {
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|error| format!("enable video processing: {error}"))?;
        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attributes)
            .map_err(|error| format!("open video for decoding: {error}"))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|error| format!("disable unused video streams: {error}"))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|error| format!("select video stream: {error}"))?;
        Ok(reader)
    }
}

#[cfg(windows)]
fn sample_to_rgba(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    preserve_alpha: bool,
) -> Result<Vec<u8>, String> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|error| format!("flatten decoded video sample: {error}"))?;
    let mut pointer = ptr::null_mut();
    let mut current_length = 0_u32;
    unsafe {
        buffer
            .Lock(&mut pointer, None, Some(&mut current_length))
            .map_err(|error| format!("lock decoded video sample: {error}"))?;
    }
    let result = (|| {
        let row_bytes = usize::try_from(width)
            .ok()
            .and_then(|width| width.checked_mul(4))
            .ok_or_else(|| "decoded video row size overflows".to_string())?;
        let source_stride = stride.unsigned_abs() as usize;
        if source_stride < row_bytes {
            return Err("decoded video stride is smaller than one rgb32 row".to_string());
        }
        let required = source_stride
            .checked_mul(height as usize)
            .ok_or_else(|| "decoded video sample size overflows".to_string())?;
        if (current_length as usize) < required || pointer.is_null() {
            return Err("decoded video sample is truncated".to_string());
        }
        let source = unsafe { std::slice::from_raw_parts(pointer, current_length as usize) };
        let mut rgba = vec![0_u8; row_bytes * height as usize];
        let mut any_nonzero_alpha = false;
        for y in 0..height as usize {
            let source_row = &source[y * source_stride..y * source_stride + row_bytes];
            let destination_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
            for (source_pixel, destination_pixel) in source_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(destination_row.as_chunks_mut::<4>().0.iter_mut())
            {
                destination_pixel[0] = source_pixel[2];
                destination_pixel[1] = source_pixel[1];
                destination_pixel[2] = source_pixel[0];
                let a = if preserve_alpha { source_pixel[3] } else { 255 };
                if a != 0 {
                    any_nonzero_alpha = true;
                }
                destination_pixel[3] = a;
            }
        }
        if preserve_alpha && !any_nonzero_alpha {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        Ok(rgba)
    })();
    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

#[cfg(windows)]
fn unpack_ratio(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
fn rounded_fps(numerator: u32, denominator: u32) -> Result<u32, String> {
    if numerator == 0 || denominator == 0 {
        return Err("decoded video frame rate is invalid".to_string());
    }
    let rounded = (u64::from(numerator) + u64::from(denominator) / 2) / u64::from(denominator);
    u32::try_from(rounded.clamp(1, 240))
        .map_err(|_| "decoded video frame rate does not fit q0v".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_path(stem: &str, ext: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("{stem}-{}-{nonce}.{ext}", std::process::id()))
    }

    fn ffmpeg_available() -> bool {
        let mut cmd = std::process::Command::new("ffmpeg");
        configure_subprocess(&mut cmd);
        cmd.arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn gif_import_preserves_alpha_and_frames_without_ffmpeg() {
        let path = unique_temp_path("q0video-alpha-gif", "gif");
        {
            let file = std::fs::File::create(&path).expect("create gif");
            let mut encoder = image::codecs::gif::GifEncoder::new(file);
            let mut f0 = image::RgbaImage::new(8, 8);
            let mut f1 = image::RgbaImage::new(8, 8);
            for y in 0..8 {
                for x in 0..8 {
                    f0.put_pixel(
                        x,
                        y,
                        if x < 4 {
                            image::Rgba([0, 0, 0, 0])
                        } else {
                            image::Rgba([255, 0, 0, 255])
                        },
                    );
                    f1.put_pixel(
                        x,
                        y,
                        if x < 4 {
                            image::Rgba([0, 0, 0, 0])
                        } else {
                            image::Rgba([0, 255, 0, 255])
                        },
                    );
                }
            }
            encoder
                .encode_frame(image::Frame::from_parts(
                    f0,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(50, 1),
                ))
                .expect("gif frame 0");
            encoder
                .encode_frame(image::Frame::from_parts(
                    f1,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(50, 1),
                ))
                .expect("gif frame 1");
        }

        let bytes = transcode_video_to_q0v(&path).expect("transcode gif");
        let media = crate::q0v::Q0vFile::parse(bytes).expect("parse gif q0v");
        assert_eq!(media.spec.width, 8);
        assert_eq!(media.spec.height, 8);
        assert_eq!(media.spec.timeline_frames, 2);
        let decoded0 = media.decode_frame_rgba(0).expect("decode gif frame 0");
        assert_eq!(decoded0[3], 0, "left pixel should stay transparent");
        let right = &decoded0[(6 * 4)..(6 * 4 + 4)];
        assert_eq!(right[3], 255, "right pixel should stay opaque");
        assert!(
            right[0] > 200 && right[1] < 50,
            "right pixel red: {right:?}"
        );

        let _ = std::fs::remove_file(path);
    }

    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    #[test]
    fn webm_vp9_and_vp8_and_mov_import_preserve_alpha_channel() {
        if !ffmpeg_available() {
            return;
        }
        let dir = unique_temp_path("q0video-alpha-src", "dir");
        std::fs::create_dir_all(&dir).expect("src dir");
        for idx in 1..=2 {
            let mut img = image::RgbaImage::new(32, 32);
            for y in 0..32 {
                for x in 0..32 {
                    let px = if y < 16 && x < 16 {
                        image::Rgba([0, 0, 0, 0])
                    } else if y < 16 {
                        image::Rgba([240, 30, 30, 128])
                    } else {
                        image::Rgba([20, 40, 240, 255])
                    };
                    img.put_pixel(x, y, px);
                }
            }
            img.save(dir.join(format!("f{idx:02}.png")))
                .expect("save src png");
        }

        let cases: &[(&str, &[&str])] = &[
            (
                "webm",
                &[
                    "-c:v",
                    "libvpx-vp9",
                    "-pix_fmt",
                    "yuva420p",
                    "-auto-alt-ref",
                    "0",
                    "-lossless",
                    "1",
                ],
            ),
            (
                "webm",
                &[
                    "-c:v",
                    "libvpx",
                    "-pix_fmt",
                    "yuva420p",
                    "-auto-alt-ref",
                    "0",
                    "-b:v",
                    "500k",
                ],
            ),
            ("mov", &["-c:v", "qtrle", "-pix_fmt", "argb"]),
            ("apng", &["-c:v", "apng", "-pix_fmt", "rgba", "-f", "apng"]),
        ];

        for (case_idx, (ext, codec_args)) in cases.iter().enumerate() {
            let out = dir.join(format!("clip_{case_idx}.{ext}"));
            let mut cmd = std::process::Command::new("ffmpeg");
            configure_subprocess(&mut cmd);
            let status = cmd
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-framerate",
                    "24",
                    "-i",
                ])
                .arg(dir.join("f%02d.png"))
                .args(*codec_args)
                .arg(&out)
                .status()
                .expect("run ffmpeg to build fixture");
            assert!(
                status.success(),
                "ffmpeg failed building {ext} case {case_idx}"
            );

            let bytes = transcode_video_to_q0v(&out)
                .unwrap_or_else(|err| panic!("transcode {ext} case {case_idx} failed: {err}"));
            let media = crate::q0v::Q0vFile::parse(bytes).expect("parse q0v");
            assert_eq!(media.spec.width, 32, "{ext} case {case_idx}");
            assert_eq!(media.spec.height, 32, "{ext} case {case_idx}");
            assert_eq!(media.spec.timeline_frames, 2, "{ext} case {case_idx}");

            let decoded = media.decode_frame_rgba(0).expect("decode frame 0");
            let px = |x: usize, y: usize| -> [u8; 4] {
                let i = (y * 32 + x) * 4;
                [decoded[i], decoded[i + 1], decoded[i + 2], decoded[i + 3]]
            };
            let transparent = px(4, 4);
            let semi = px(24, 4);
            let opaque_blue = px(16, 24);
            assert!(
                transparent[3] <= 5,
                "{ext} case {case_idx}: top-left must stay transparent, got {transparent:?}"
            );
            assert!(
                (90..=165).contains(&semi[3]),
                "{ext} case {case_idx}: top-right must stay semi-transparent, got {semi:?}"
            );
            assert!(
                opaque_blue[3] >= 250 && opaque_blue[2] > opaque_blue[0],
                "{ext} case {case_idx}: bottom must stay opaque blue, got {opaque_blue:?}"
            );
        }

        // Verify scaling + trim options + cancellation work cleanly on WebM alpha.
        let vp9_path = dir.join("clip_0.webm");
        let info = probe_video_info(&vp9_path).expect("probe vp9 webm");
        assert!(info.has_alpha, "probe must detect VP9 alpha_mode=1");
        let progress = ImportProgress::new();
        let scaled = transcode_video_to_q0v_with_options(
            &vp9_path,
            VideoImportOptions {
                max_width: Some(16),
                max_height: Some(16),
                target_fps: Some(12),
                ..Default::default()
            },
            &progress,
        )
        .expect("scaled webm");
        let scaled_media = crate::q0v::Q0vFile::parse(scaled).expect("parse scaled q0v");
        assert_eq!(scaled_media.spec.width, 16);
        assert_eq!(scaled_media.spec.height, 16);
        assert_eq!(scaled_media.spec.fps, 12);
        assert!(progress.snapshot().frames_done >= 1);

        let cancelled = ImportProgress::new();
        cancelled.cancel();
        let err = transcode_video_to_q0v_with_options(
            &vp9_path,
            VideoImportOptions::default(),
            &cancelled,
        )
        .expect_err("cancelled import must stop");
        assert!(err.contains("cancelled"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    #[test]
    fn webm_vp9_alpha_with_audio_and_animated_webp_and_opus_work() {
        if !ffmpeg_available() {
            return;
        }
        let dir = unique_temp_path("q0video-av-webp", "dir");
        std::fs::create_dir_all(&dir).expect("src dir");
        for idx in 1..=3 {
            let mut img = image::RgbaImage::new(32, 32);
            for y in 0..32 {
                for x in 0..32 {
                    let px = if x < 16 {
                        image::Rgba([0, 0, 0, 0])
                    } else {
                        match idx {
                            1 => image::Rgba([40, 220, 60, 255]),
                            2 => image::Rgba([220, 50, 40, 255]),
                            _ => image::Rgba([40, 60, 220, 255]),
                        }
                    };
                    img.put_pixel(x, y, px);
                }
            }
            img.save(dir.join(format!("f{idx:02}.png")))
                .expect("save src png");
        }

        let webm_av = dir.join("alpha_with_sound.webm");
        let mut cmd = std::process::Command::new("ffmpeg");
        configure_subprocess(&mut cmd);
        let status = cmd
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-framerate",
                "24",
                "-i",
            ])
            .arg(dir.join("f%02d.png"))
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.25",
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuva420p",
                "-auto-alt-ref",
                "0",
                "-c:a",
                "libopus",
                "-shortest",
            ])
            .arg(&webm_av)
            .status()
            .expect("build alpha+audio webm");
        assert!(status.success(), "ffmpeg failed building alpha+audio webm");

        let bytes = transcode_video_to_q0v(&webm_av).expect("transcode alpha+audio webm");
        let media = crate::q0v::Q0vFile::parse(bytes).expect("parse alpha+audio q0v");
        assert!(media.spec.video, "video stream present");
        assert!(media.spec.audio, "audio stream preserved from webm");
        assert!(media.audio_samples_per_channel > 0, "decoded audio samples");
        let frame0 = media.decode_frame_rgba(0).expect("decode webm frame 0");
        assert!(frame0[3] <= 5, "left half transparent: {:?}", &frame0[0..4]);
        let right = &frame0[(24 * 4)..(24 * 4 + 4)];
        assert!(
            right[3] >= 250 && right[1] > 150,
            "right half opaque green: {right:?}"
        );

        let anim_webp = dir.join("anim.webp");
        let mut cmd = std::process::Command::new("ffmpeg");
        configure_subprocess(&mut cmd);
        let status = cmd
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-framerate",
                "12",
                "-i",
            ])
            .arg(dir.join("f%02d.png"))
            .args(["-c:v", "libwebp_anim", "-pix_fmt", "yuva420p", "-loop", "0"])
            .arg(&anim_webp)
            .status()
            .expect("build animated webp");
        assert!(status.success(), "ffmpeg failed building animated webp");
        assert!(is_animated_image_path(&anim_webp), "animated webp detected");
        let webp_bytes = transcode_video_to_q0v(&anim_webp).expect("transcode animated webp");
        let webp_media = crate::q0v::Q0vFile::parse(webp_bytes).expect("parse webp q0v");
        assert!(
            webp_media.spec.timeline_frames >= 3,
            "animated webp should produce multiple frames, got {}",
            webp_media.spec.timeline_frames
        );
        let webp_f0 = webp_media
            .decode_frame_rgba(0)
            .expect("decode webp frame 0");
        assert!(webp_f0[3] <= 5, "animated webp left transparent");

        let static_webp = dir.join("static.webp");
        let mut cmd = std::process::Command::new("ffmpeg");
        configure_subprocess(&mut cmd);
        let status = cmd
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(dir.join("f01.png"))
            .args(["-c:v", "libwebp"])
            .arg(&static_webp)
            .status()
            .expect("build static webp");
        assert!(status.success());
        assert!(
            !is_animated_image_path(&static_webp),
            "static webp stays bitmap"
        );

        let m4a_path = dir.join("tone.m4a");
        let mut cmd = std::process::Command::new("ffmpeg");
        configure_subprocess(&mut cmd);
        let status = cmd
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.2",
                "-c:a",
                "aac",
            ])
            .arg(&m4a_path)
            .status()
            .expect("build m4a");
        assert!(status.success());
        let decoded_audio = decode_audio_via_ffmpeg(&m4a_path).expect("decode m4a");
        assert!(decoded_audio.sample_rate > 0 && decoded_audio.channels > 0);
        assert!(decoded_audio.samples_per_channel() > 1000);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn media_foundation_mp4_import_preserves_color_and_orientation() {
        use crate::mp4::{Mp4Encoder, Mp4Spec};

        let path = unique_temp_path("q0video импорт с пробелом", "mp4");
        let mut encoder = Mp4Encoder::create(
            &path,
            Mp4Spec {
                width: 64,
                height: 64,
                fps: 24,
                bitrate: 500_000,
            },
        )
        .expect("create fixture mp4");
        let mut frame = vec![0_u8; 64 * 64 * 4];
        for y in 0..64 {
            for x in 0..64 {
                let index = (y * 64 + x) * 4;
                frame[index..index + 4].copy_from_slice(if y < 32 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }
        encoder.write_rgba_frame(&frame).expect("fixture frame");
        encoder.finish().expect("finish fixture mp4");

        let progress = ImportProgress::new();
        for bytes in [
            transcode_mp4_to_q0v(&path).expect("transcode fixture mp4"),
            transcode_via_media_foundation(&path, &progress).expect("MF fallback fixture mp4"),
        ] {
            let media = crate::q0v::Q0vFile::parse(bytes).expect("parse imported q0v");
            let decoded = media.decode_frame_rgba(0).expect("decode imported frame");
            let top = &decoded[0..4];
            let bottom = &decoded[((63 * 64) * 4)..((63 * 64) * 4 + 4)];
            assert!(top[0] > top[2], "top row should stay red: {top:?}");
            assert!(
                bottom[2] > bottom[0],
                "bottom row should stay blue: {bottom:?}"
            );
        }
        std::fs::remove_file(path).expect("cleanup fixture mp4");
    }

    #[cfg(windows)]
    #[test]
    fn mp4_worker_uses_mta_even_when_the_caller_is_sta() {
        use crate::mp4::{Mp4Encoder, Mp4Spec};

        let path = unique_temp_path("q0video-sta-caller", "mp4");
        let mut encoder = Mp4Encoder::create(
            &path,
            Mp4Spec {
                width: 64,
                height: 64,
                fps: 24,
                bitrate: 500_000,
            },
        )
        .expect("create STA fixture mp4");
        encoder
            .write_rgba_frame(&[32, 64, 192, 255].repeat(64 * 64))
            .expect("write STA fixture frame");
        encoder.finish().expect("finish STA fixture mp4");

        let worker_path = path.clone();
        let bytes = std::thread::spawn(move || {
            unsafe {
                windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                )
                .ok()
                .expect("initialize dedicated STA caller");
            }
            let receiver = spawn_mp4_to_q0v(worker_path).expect("spawn MTA import worker");
            let result = receiver
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("receive worker result");
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
            result
        })
        .join()
        .expect("join STA caller")
        .expect("transcode from STA caller");

        let media = crate::q0v::Q0vFile::parse(bytes).expect("parse worker q0v");
        assert_eq!(media.spec.timeline_frames, 1);
        std::fs::remove_file(path).expect("cleanup STA fixture mp4");
    }

    #[test]
    #[ignore]
    fn bench_video_to_q0v_from_env() {
        let Some(path) = std::env::var_os("Q0V_BENCH_INPUT") else {
            return;
        };
        let path = PathBuf::from(path);
        let t0 = std::time::Instant::now();
        let bytes = transcode_video_to_q0v(&path).expect("transcode benchmark video");
        let encode_secs = t0.elapsed().as_secs_f64();
        let size_mib = bytes.len() as f64 / (1024.0 * 1024.0);

        let media = crate::q0v::Q0vFile::parse(bytes).expect("parse benchmark q0v");
        let t_seq = std::time::Instant::now();
        let seq_count = media.frames.len().min(60);
        let mut last_rgba = Vec::new();
        for i in 0..seq_count {
            last_rgba = media.decode_frame_rgba(i).expect("decode sequential frame");
        }
        let seq_ms = t_seq.elapsed().as_secs_f64() * 1000.0 / seq_count as f64;

        let seek_target = media.frames.len() / 2;
        let t_seek = std::time::Instant::now();
        let seek_rgba = media
            .decode_frame_rgba(seek_target)
            .expect("decode seek frame");
        let seek_ms = t_seek.elapsed().as_secs_f64() * 1000.0;

        let mut transparent_px = 0usize;
        let mut opaque_px = 0usize;
        for px in seek_rgba.as_chunks::<4>().0 {
            if px[3] == 0 {
                transparent_px += 1;
            } else if px[3] == 255 {
                opaque_px += 1;
            }
        }
        eprintln!(
            "Q0V v3 BENCH: {}x{} @ {}fps, {} frames, codec={:?} | size={size_mib:.2} MiB | import={encode_secs:.2}s | seq_decode={seq_ms:.2} ms/frame | seek_decode(#{seek_target})={seek_ms:.1} ms | last_len={} | transparent_px={transparent_px} opaque_px={opaque_px}",
            media.spec.width,
            media.spec.height,
            media.spec.fps,
            media.frames.len(),
            media.video_codec(),
            last_rgba.len(),
        );
    }
}
