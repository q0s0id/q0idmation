use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, OnceLock};

use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};

use crate::h264::{premultiply_srgb_rgba, H264DecoderCache, H264_DECODER_SLOTS};

pub const MAGIC: [u8; 4] = *b"Q0V\0";
pub const VERSION: u16 = 3;
pub const MEDIA_TICKS_PER_SECOND: u64 = 10_000_000;
const HEADER_SIZE: u64 = 80;
const INDEX_ENTRY_SIZE: u64 = 24;
const FLAG_VIDEO: u16 = 1;
const FLAG_AUDIO: u16 = 2;

/// Frame index flag: this frame is an independent IDR keyframe (carries SPS+PPS).
pub const FRAME_FLAG_KEYFRAME: u32 = 1;
/// Frame index flag: this frame repeats the previous reconstructed picture
/// without storing or decoding another bitstream access unit.
pub const FRAME_FLAG_REPEAT: u32 = 2;
const KNOWN_FRAME_FLAGS: u32 = FRAME_FLAG_KEYFRAME | FRAME_FLAG_REPEAT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// Lossless PNG per frame (v1/v2 legacy & explicit lossless).
    Png = 0,
    /// Inter-frame H.264 Annex-B (opaque BT.601 full-range YUV420, no B-frames).
    H264 = 1,
    /// Inter-frame H.264 color + companion grayscale H.264 alpha per frame.
    H264Alpha = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Pcm16 = 0,
    DeflatePcm16 = 1,
    Source = 2,
}

fn audio_codec(bytes: &[u8]) -> Result<AudioCodec, String> {
    let version = read_u16(bytes, 4)?;
    let codec = read_u32(bytes, 36)?;
    match (version, codec) {
        (1..=3, 0) => Ok(AudioCodec::Pcm16),
        (2 | 3, 1) => Ok(AudioCodec::DeflatePcm16),
        (2 | 3, 2) => Ok(AudioCodec::Source),
        _ => Err("unsupported q0v audio codec".into()),
    }
}

fn video_codec(bytes: &[u8]) -> Result<VideoCodec, String> {
    let version = read_u16(bytes, 4)?;
    let codec = read_u32(bytes, 72)?;
    match (version, codec) {
        (1..=3, 0) => Ok(VideoCodec::Png),
        (3, 1) => Ok(VideoCodec::H264),
        (3, 2) => Ok(VideoCodec::H264Alpha),
        _ => Err("unsupported q0v video codec".into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Q0vSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub timeline_frames: u32,
    pub video: bool,
    pub audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
}

impl Q0vSpec {
    pub fn validate(self) -> Result<(), String> {
        if !self.video && !self.audio {
            return Err("q0v must contain video, audio, or both".to_string());
        }
        if self.fps == 0 || self.timeline_frames == 0 {
            return Err("q0v timeline must have a positive fps and length".to_string());
        }
        if self.video && (self.width == 0 || self.height == 0) {
            return Err("q0v video dimensions must be positive".to_string());
        }
        if self.audio && (self.audio_sample_rate == 0 || self.audio_channels == 0) {
            return Err("q0v audio format must be positive".to_string());
        }
        Ok(())
    }

    pub fn duration_ticks(self) -> u64 {
        u64::from(self.timeline_frames).saturating_mul(MEDIA_TICKS_PER_SECOND)
            / u64::from(self.fps.max(1))
    }

    pub fn expected_audio_samples_per_channel(self) -> u64 {
        u64::from(self.timeline_frames)
            .saturating_mul(u64::from(self.audio_sample_rate))
            .div_ceil(u64::from(self.fps.max(1)))
    }

    /// Resolve a q0v video frame from elapsed host-timeline frames. The media
    /// starts at placement time, preserves its own fps, and holds its final
    /// frame after the clip ends. Looping is an explicit future clip property,
    /// never an accidental renderer default.
    pub fn video_frame_for_host_frame(
        self,
        elapsed_host_frames: u32,
        host_fps: u32,
    ) -> Option<usize> {
        if !self.video || self.timeline_frames == 0 || host_fps == 0 {
            return None;
        }
        let source = u64::from(elapsed_host_frames).saturating_mul(u64::from(self.fps))
            / u64::from(host_fps);
        Some(source.min(u64::from(self.timeline_frames - 1)) as usize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Q0vHeader {
    pub spec: Q0vSpec,
    pub audio_samples_per_channel: u64,
}

/// Read only the fixed q0v header. This deliberately avoids cloning or scanning
/// media payloads and is intended for editor hot paths such as library labels
/// and timeline layout. Full file validation still belongs to `Q0vFile::parse`.
pub fn probe_header(bytes: &[u8]) -> Result<Q0vHeader, String> {
    if bytes.len() < HEADER_SIZE as usize {
        return Err("q0v is truncated before its header".to_string());
    }
    if bytes[0..4] != MAGIC {
        return Err("q0v magic is invalid".to_string());
    }
    let version = read_u16(bytes, 4)?;
    if !(1..=VERSION).contains(&version) {
        return Err(format!("unsupported q0v version {version}"));
    }
    let flags = read_u16(bytes, 6)?;
    if flags & !(FLAG_VIDEO | FLAG_AUDIO) != 0 {
        return Err("q0v contains unknown stream flags".to_string());
    }
    let video = flags & FLAG_VIDEO != 0;
    let audio = flags & FLAG_AUDIO != 0;
    let spec = Q0vSpec {
        width: read_u32(bytes, 8)?,
        height: read_u32(bytes, 12)?,
        fps: read_u32(bytes, 16)?,
        timeline_frames: read_u32(bytes, 20)?,
        video,
        audio,
        audio_sample_rate: read_u32(bytes, 28)?,
        audio_channels: read_u16(bytes, 32)?,
    };
    spec.validate()?;
    let codec = audio_codec(bytes)?;
    if !audio && codec != AudioCodec::Pcm16 {
        return Err("q0v has an audio codec without audio".into());
    }
    let v_codec = video_codec(bytes)?;
    if !video && v_codec != VideoCodec::Png {
        return Err("q0v has a video codec without video".into());
    }
    let audio_bits = read_u16(bytes, 34)?;
    if audio && audio_bits != 16 {
        return Err("q0v audio must be signed 16-bit PCM".to_string());
    }
    if !audio && audio_bits != 0 {
        return Err("q0v has audio sample bits without audio".to_string());
    }
    let header_size = read_u32(bytes, 68)?;
    if header_size != HEADER_SIZE as u32 {
        return Err("q0v header size is invalid".to_string());
    }
    Ok(Q0vHeader {
        spec,
        audio_samples_per_channel: read_u64(bytes, 40)?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameIndex {
    pub pts_ticks: u64,
    pub offset: u64,
    pub length: u32,
    pub flags: u32,
}

/// Encodes one video frame for q0v as small as PNG gets while keeping every
/// pixel: the strongest compression, a filter chosen per row, and no alpha
/// channel when every pixel is opaque. Decoding gives back the same RGBA.
pub fn encode_frame_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;

    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(rgba.len()) {
        return Err("q0v frame buffer does not match its dimensions".to_string());
    }
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Best, FilterType::Adaptive);
    let written = if rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[3] == u8::MAX)
    {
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

/// Identifies a frame payload by its length and two independent 64-bit
/// hashes, so a false match is beyond any practical chance.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PayloadKey {
    length: usize,
    fnv: u64,
    sip: u64,
}

impl PayloadKey {
    fn of(payload: &[u8]) -> Self {
        let mut fnv = 0xcbf2_9ce4_8422_2325_u64;
        for byte in payload {
            fnv = (fnv ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        let mut sip = std::collections::hash_map::DefaultHasher::new();
        payload.hash(&mut sip);
        Self {
            length: payload.len(),
            fnv,
            sip: sip.finish(),
        }
    }
}

pub struct Q0vWriter<W: Write + Seek> {
    writer: W,
    spec: Q0vSpec,
    frames: Vec<FrameIndex>,
    /// Payloads already in the file (used for PNG deduplication).
    stored: HashMap<PayloadKey, (u64, u32)>,
    audio_offset: Option<u64>,
    audio_samples_per_channel: u64,
    audio_codec: AudioCodec,
    video_codec: VideoCodec,
    finished: bool,
}

impl<W: Write + Seek> Q0vWriter<W> {
    pub fn new(mut writer: W, spec: Q0vSpec) -> Result<Self, String> {
        spec.validate()?;
        writer
            .write_all(&vec![0_u8; HEADER_SIZE as usize])
            .map_err(|error| format!("write q0v header placeholder: {error}"))?;
        Ok(Self {
            writer,
            spec,
            frames: Vec::with_capacity(if spec.video {
                spec.timeline_frames as usize
            } else {
                0
            }),
            stored: HashMap::new(),
            audio_offset: None,
            audio_samples_per_channel: 0,
            audio_codec: AudioCodec::Pcm16,
            video_codec: VideoCodec::Png,
            finished: false,
        })
    }

    /// Lossless, independently compressed PCM blocks. Legacy `new` still writes v1.
    pub fn new_compressed(writer: W, spec: Q0vSpec) -> Result<Self, String> {
        let mut writer = Self::new(writer, spec)?;
        if spec.audio {
            writer.audio_codec = AudioCodec::DeflatePcm16;
        }
        Ok(writer)
    }

    /// Create a `q0v` writer with an explicit video codec (`H264`, `H264Alpha`,
    /// or `Png`) and compressed audio when an audio stream is present.
    pub fn new_video(writer: W, spec: Q0vSpec, video_codec: VideoCodec) -> Result<Self, String> {
        let mut writer = Self::new_compressed(writer, spec)?;
        if spec.video {
            writer.video_codec = video_codec;
        } else if video_codec != VideoCodec::Png {
            return Err("cannot set non-default video codec without a video stream".into());
        }
        Ok(writer)
    }

    /// Store the original MP3, Ogg/Vorbis or FLAC bitstream without transcoding.
    pub fn write_audio_encoded(
        &mut self,
        encoded: &[u8],
        samples_per_channel: u64,
    ) -> Result<(), String> {
        if !self.spec.audio
            || self.audio_offset.is_some()
            || encoded.is_empty()
            || samples_per_channel == 0
        {
            return Err("q0v encoded audio must be the only audio payload".into());
        }
        self.audio_offset = Some(
            self.writer
                .stream_position()
                .map_err(|error| error.to_string())?,
        );
        self.audio_codec = AudioCodec::Source;
        self.writer
            .write_all(encoded)
            .map_err(|error| format!("write q0v encoded audio: {error}"))?;
        self.audio_samples_per_channel = samples_per_channel;
        Ok(())
    }

    fn check_video_frame(&self) -> Result<(), String> {
        if !self.spec.video {
            return Err("q0v has no video stream".to_string());
        }
        if self.audio_offset.is_some() {
            return Err("q0v video frames must be written before audio".to_string());
        }
        if self.frames.len() >= self.spec.timeline_frames as usize {
            return Err("q0v received more video frames than its timeline length".to_string());
        }
        Ok(())
    }

    /// Adds a frame identical to the previous one without encoding it again.
    pub fn repeat_video_frame(&mut self, pts_ticks: u64) -> Result<(), String> {
        self.check_video_frame()?;
        let previous = self
            .frames
            .last()
            .ok_or_else(|| "q0v has no frame to repeat".to_string())?;
        if self.video_codec == VideoCodec::Png {
            let (offset, length) = (previous.offset, previous.length);
            self.frames.push(FrameIndex {
                pts_ticks,
                offset,
                length,
                flags: 0,
            });
        } else {
            let offset = previous.offset;
            self.frames.push(FrameIndex {
                pts_ticks,
                offset,
                length: 0,
                flags: FRAME_FLAG_REPEAT,
            });
        }
        Ok(())
    }

    pub fn write_video_frame(&mut self, pts_ticks: u64, payload: &[u8]) -> Result<(), String> {
        let flags = if self.video_codec != VideoCodec::Png && self.frames.is_empty() {
            FRAME_FLAG_KEYFRAME
        } else {
            0
        };
        self.write_video_frame_with_flags(pts_ticks, payload, flags)
    }

    pub fn write_video_frame_with_flags(
        &mut self,
        pts_ticks: u64,
        payload: &[u8],
        flags: u32,
    ) -> Result<(), String> {
        self.check_video_frame()?;
        if flags & !KNOWN_FRAME_FLAGS != 0 {
            return Err("q0v frame has unknown flags".to_string());
        }
        if payload.len() > u32::MAX as usize {
            return Err("q0v frame payload is too large".to_string());
        }
        if self.video_codec == VideoCodec::Png {
            let key = PayloadKey::of(payload);
            if let Some(&(offset, length)) = self.stored.get(&key) {
                self.frames.push(FrameIndex {
                    pts_ticks,
                    offset,
                    length,
                    flags,
                });
                return Ok(());
            }
            let offset = self
                .writer
                .stream_position()
                .map_err(|error| format!("query q0v frame offset: {error}"))?;
            self.writer
                .write_all(payload)
                .map_err(|error| format!("write q0v frame: {error}"))?;
            self.frames.push(FrameIndex {
                pts_ticks,
                offset,
                length: payload.len() as u32,
                flags,
            });
            self.stored.insert(key, (offset, payload.len() as u32));
            return Ok(());
        }

        if self.frames.is_empty() && (flags & FRAME_FLAG_KEYFRAME == 0) {
            return Err("first q0v H.264 video frame must be a keyframe".to_string());
        }
        if flags & FRAME_FLAG_REPEAT != 0 {
            return self.repeat_video_frame(pts_ticks);
        }
        let offset = self
            .writer
            .stream_position()
            .map_err(|error| format!("query q0v frame offset: {error}"))?;
        self.writer
            .write_all(payload)
            .map_err(|error| format!("write q0v frame: {error}"))?;
        self.frames.push(FrameIndex {
            pts_ticks,
            offset,
            length: payload.len() as u32,
            flags,
        });
        Ok(())
    }

    pub fn write_audio_pcm_i16(&mut self, interleaved: &[i16]) -> Result<(), String> {
        if !self.spec.audio {
            return Err("q0v has no audio stream".to_string());
        }
        if self.audio_codec == AudioCodec::Source {
            return Err("cannot append PCM to encoded q0v audio".into());
        }
        let channels = usize::from(self.spec.audio_channels);
        if !interleaved.len().is_multiple_of(channels) {
            return Err("q0v audio buffer is not aligned to whole channel frames".to_string());
        }
        if self.audio_offset.is_none() {
            self.audio_offset = Some(
                self.writer
                    .stream_position()
                    .map_err(|error| format!("query q0v audio offset: {error}"))?,
            );
        }
        for chunk in interleaved.chunks(4096 * channels) {
            let bytes: Vec<u8> = chunk
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect();
            if self.audio_codec == AudioCodec::DeflatePcm16 {
                let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
                encoder
                    .write_all(&bytes)
                    .map_err(|error| format!("compress q0v audio: {error}"))?;
                let compressed = encoder
                    .finish()
                    .map_err(|error| format!("finish q0v audio block: {error}"))?;
                write_u32(&mut self.writer, bytes.len() as u32)?;
                write_u32(&mut self.writer, compressed.len() as u32)?;
                self.writer
                    .write_all(&compressed)
                    .map_err(|error| format!("write q0v audio block: {error}"))?;
            } else {
                self.writer
                    .write_all(&bytes)
                    .map_err(|error| format!("write q0v audio: {error}"))?;
            }
        }
        self.audio_samples_per_channel = self
            .audio_samples_per_channel
            .saturating_add((interleaved.len() / channels) as u64);
        Ok(())
    }

    pub fn write_silence(&mut self, samples_per_channel: u64) -> Result<(), String> {
        if !self.spec.audio {
            return Err("q0v has no audio stream".to_string());
        }
        const CHUNK_FRAMES: usize = 4096;
        let channels = usize::from(self.spec.audio_channels);
        let chunk = vec![0_i16; CHUNK_FRAMES * channels];
        let mut remaining = samples_per_channel;
        while remaining > 0 {
            let frames = remaining.min(CHUNK_FRAMES as u64) as usize;
            self.write_audio_pcm_i16(&chunk[..frames * channels])?;
            remaining -= frames as u64;
        }
        if samples_per_channel == 0 && self.audio_offset.is_none() {
            self.audio_offset = Some(
                self.writer
                    .stream_position()
                    .map_err(|error| format!("query empty q0v audio offset: {error}"))?,
            );
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<W, String> {
        if self.finished {
            return Err("q0v writer was already finished".to_string());
        }
        if self.spec.video && self.frames.len() != self.spec.timeline_frames as usize {
            return Err(format!(
                "q0v expected {} video frames but received {}",
                self.spec.timeline_frames,
                self.frames.len()
            ));
        }
        if self.spec.audio && self.audio_offset.is_none() {
            self.write_silence(0)?;
        }
        let index_offset = self
            .writer
            .stream_position()
            .map_err(|error| format!("query q0v index offset: {error}"))?;
        for frame in &self.frames {
            write_u64(&mut self.writer, frame.pts_ticks)?;
            write_u64(&mut self.writer, frame.offset)?;
            write_u32(&mut self.writer, frame.length)?;
            write_u32(&mut self.writer, frame.flags)?;
        }
        let end = self
            .writer
            .stream_position()
            .map_err(|error| format!("query q0v end: {error}"))?;
        self.writer
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("seek q0v header: {error}"))?;
        self.writer
            .write_all(&MAGIC)
            .map_err(|error| format!("write q0v magic: {error}"))?;
        let header_version = if self.video_codec != VideoCodec::Png {
            VERSION
        } else if self.audio_codec == AudioCodec::Pcm16 {
            1
        } else {
            2
        };
        write_u16(&mut self.writer, header_version)?;
        let flags = if self.spec.video { FLAG_VIDEO } else { 0 }
            | if self.spec.audio { FLAG_AUDIO } else { 0 };
        write_u16(&mut self.writer, flags)?;
        write_u32(&mut self.writer, self.spec.width)?;
        write_u32(&mut self.writer, self.spec.height)?;
        write_u32(&mut self.writer, self.spec.fps)?;
        write_u32(&mut self.writer, self.spec.timeline_frames)?;
        write_u32(&mut self.writer, self.frames.len() as u32)?;
        write_u32(
            &mut self.writer,
            if self.spec.audio {
                self.spec.audio_sample_rate
            } else {
                0
            },
        )?;
        write_u16(
            &mut self.writer,
            if self.spec.audio {
                self.spec.audio_channels
            } else {
                0
            },
        )?;
        write_u16(&mut self.writer, if self.spec.audio { 16 } else { 0 })?;
        write_u32(&mut self.writer, self.audio_codec as u32)?;
        write_u64(&mut self.writer, self.audio_samples_per_channel)?;
        write_u64(&mut self.writer, self.audio_offset.unwrap_or(0))?;
        write_u64(&mut self.writer, index_offset)?;
        write_u32(&mut self.writer, self.frames.len() as u32)?;
        write_u32(&mut self.writer, HEADER_SIZE as u32)?;
        write_u32(&mut self.writer, self.video_codec as u32)?;
        write_u32(&mut self.writer, 0)?;
        self.writer
            .seek(SeekFrom::Start(end))
            .map_err(|error| format!("restore q0v end: {error}"))?;
        self.writer
            .flush()
            .map_err(|error| format!("flush q0v: {error}"))?;
        self.finished = true;
        Ok(self.writer)
    }
}

#[derive(Debug)]
struct ParsedQ0vLayout {
    spec: Q0vSpec,
    frames: Vec<FrameIndex>,
    audio_samples_per_channel: u64,
    audio_offset: usize,
    audio_length: usize,
    audio_codec: AudioCodec,
    video_codec: VideoCodec,
}

fn parse_layout(bytes: &[u8]) -> Result<ParsedQ0vLayout, String> {
    if bytes.len() < HEADER_SIZE as usize {
        return Err("q0v is truncated before its header".to_string());
    }
    if bytes[0..4] != MAGIC {
        return Err("q0v magic is invalid".to_string());
    }
    let version = read_u16(bytes, 4)?;
    if !(1..=VERSION).contains(&version) {
        return Err(format!("unsupported q0v version {version}"));
    }
    let flags = read_u16(bytes, 6)?;
    if flags & !(FLAG_VIDEO | FLAG_AUDIO) != 0 {
        return Err("q0v contains unknown stream flags".to_string());
    }
    let video = flags & FLAG_VIDEO != 0;
    let audio = flags & FLAG_AUDIO != 0;
    let spec = Q0vSpec {
        width: read_u32(bytes, 8)?,
        height: read_u32(bytes, 12)?,
        fps: read_u32(bytes, 16)?,
        timeline_frames: read_u32(bytes, 20)?,
        video,
        audio,
        audio_sample_rate: read_u32(bytes, 28)?,
        audio_channels: read_u16(bytes, 32)?,
    };
    spec.validate()?;
    let codec = audio_codec(bytes)?;
    let v_codec = video_codec(bytes)?;
    if !video && v_codec != VideoCodec::Png {
        return Err("q0v has a video codec without a video stream".to_string());
    }
    let video_frames = read_u32(bytes, 24)?;
    let audio_bits = read_u16(bytes, 34)?;
    if audio && audio_bits != 16 {
        return Err("q0v audio must be signed 16-bit pcm".to_string());
    }
    if !audio
        && (spec.audio_sample_rate != 0
            || spec.audio_channels != 0
            || audio_bits != 0
            || codec != AudioCodec::Pcm16)
    {
        return Err("q0v has audio metadata without an audio stream".to_string());
    }
    let audio_samples_per_channel = read_u64(bytes, 40)?;
    let audio_offset = read_u64(bytes, 48)?;
    let index_offset = read_u64(bytes, 56)?;
    let index_entries = read_u32(bytes, 64)?;
    let header_size = read_u32(bytes, 68)?;
    if header_size != HEADER_SIZE as u32 {
        return Err("q0v header size is invalid".to_string());
    }
    if index_entries != video_frames {
        return Err("q0v video frame count and index count disagree".to_string());
    }
    if video && video_frames != spec.timeline_frames {
        return Err("q0v video stream does not cover the full timeline".to_string());
    }
    if !video && video_frames != 0 {
        return Err("q0v has indexed frames without a video stream".to_string());
    }
    let index_end = index_offset
        .checked_add(u64::from(index_entries).saturating_mul(INDEX_ENTRY_SIZE))
        .ok_or_else(|| "q0v index overflows the file".to_string())?;
    if index_offset < HEADER_SIZE || index_end != bytes.len() as u64 {
        return Err("q0v index bounds or trailing bytes are invalid".to_string());
    }
    let audio_length = if audio {
        let pcm_length = audio_samples_per_channel
            .checked_mul(u64::from(spec.audio_channels))
            .and_then(|samples| samples.checked_mul(2))
            .ok_or_else(|| "q0v audio length overflows".to_string())?;
        if audio_offset < HEADER_SIZE || audio_offset > index_offset {
            return Err("q0v audio payload bounds are invalid".to_string());
        }
        let length = index_offset - audio_offset;
        if codec == AudioCodec::Pcm16 && length != pcm_length {
            return Err("q0v PCM payload length is invalid".into());
        }
        if codec != AudioCodec::Pcm16 && pcm_length > crate::audio::MAX_DECODED_AUDIO_BYTES as u64 {
            return Err("decoded q0v audio exceeds the 240 MiB media limit".into());
        }
        if codec == AudioCodec::DeflatePcm16 {
            validate_audio_blocks(
                &bytes[audio_offset as usize..index_offset as usize],
                pcm_length,
                spec.audio_channels,
            )?;
        } else if codec == AudioCodec::Source && length == 0 {
            return Err("q0v encoded audio is empty".into());
        }
        length
    } else {
        if audio_offset != 0 || audio_samples_per_channel != 0 {
            return Err("q0v has audio payload metadata without audio".to_string());
        }
        0
    };

    let mut frames: Vec<FrameIndex> = Vec::with_capacity(index_entries as usize);
    for index in 0..index_entries {
        let base = index_offset as usize + index as usize * INDEX_ENTRY_SIZE as usize;
        let frame_flags = read_u32(bytes, base + 20)?;
        if frame_flags & !KNOWN_FRAME_FLAGS != 0 {
            return Err("q0v frame index contains unknown flags".to_string());
        }
        let frame = FrameIndex {
            pts_ticks: read_u64(bytes, base)?,
            offset: read_u64(bytes, base + 8)?,
            length: read_u32(bytes, base + 16)?,
            flags: frame_flags,
        };
        if index == 0 && v_codec != VideoCodec::Png && (frame.flags & FRAME_FLAG_KEYFRAME == 0) {
            return Err("first q0v H.264 video frame must be a keyframe".to_string());
        }
        if index == 0 && (frame.flags & FRAME_FLAG_REPEAT != 0) {
            return Err("first q0v video frame cannot be a repeat frame".to_string());
        }
        let end = frame
            .offset
            .checked_add(u64::from(frame.length))
            .ok_or_else(|| "q0v frame payload overflows".to_string())?;
        let payload_limit = if audio { audio_offset } else { index_offset };
        if frame.offset < HEADER_SIZE || end > payload_limit {
            return Err("q0v frame payload bounds are invalid".to_string());
        }
        if let Some(previous) = frames.last() {
            if frame.pts_ticks < previous.pts_ticks {
                return Err("q0v frame timestamps are not monotonic".to_string());
            }
        }
        frames.push(frame);
    }
    Ok(ParsedQ0vLayout {
        spec,
        frames,
        audio_samples_per_channel,
        audio_offset: audio_offset as usize,
        audio_length: audio_length as usize,
        audio_codec: codec,
        video_codec: v_codec,
    })
}

/// Validate the complete q0v container without taking ownership of or copying
/// its media payload. This is intentionally as strict as `Q0vFile::parse`.
pub fn validate_bytes(bytes: &[u8]) -> Result<(), String> {
    parse_layout(bytes).map(|_| ())
}

#[derive(Debug, Clone)]
enum PcmBytes<'a> {
    Borrowed(&'a [u8]),
    Decoded(Arc<Vec<u8>>),
}

#[derive(Debug, Clone)]
pub struct Q0vAudioView<'a> {
    pub spec: Q0vSpec,
    pub samples_per_channel: u64,
    pcm_le_bytes: PcmBytes<'a>,
}

impl<'a> Q0vAudioView<'a> {
    pub fn pcm_le_bytes(&self) -> &[u8] {
        match &self.pcm_le_bytes {
            PcmBytes::Borrowed(bytes) => bytes,
            PcmBytes::Decoded(bytes) => bytes,
        }
    }

    pub fn decoded_pcm(&self) -> Option<Arc<Vec<u8>>> {
        match &self.pcm_le_bytes {
            PcmBytes::Borrowed(_) => None,
            PcmBytes::Decoded(bytes) => Some(Arc::clone(bytes)),
        }
    }
}

/// Borrow the validated PCM payload directly from an existing q0v byte slice.
/// Audio-only projects use this for waveform work without duplicating the song.
pub fn audio_view(bytes: &[u8]) -> Result<Q0vAudioView<'_>, String> {
    let layout = parse_layout(bytes)?;
    if !layout.spec.audio {
        return Err("q0v has no audio stream".to_string());
    }
    let end = layout
        .audio_offset
        .checked_add(layout.audio_length)
        .ok_or_else(|| "q0v audio payload overflows usize".to_string())?;
    Ok(Q0vAudioView {
        spec: layout.spec,
        samples_per_channel: layout.audio_samples_per_channel,
        pcm_le_bytes: if layout.audio_codec == AudioCodec::Pcm16 {
            PcmBytes::Borrowed(&bytes[layout.audio_offset..end])
        } else {
            PcmBytes::Decoded(Arc::new(decode_audio_payload(bytes, &layout)?))
        },
    })
}

type AudioCache = HashMap<usize, (std::sync::Weak<Vec<u8>>, Arc<Vec<u8>>)>;
thread_local! {
    static AUDIO_CACHE: std::cell::RefCell<AudioCache> = std::cell::RefCell::new(HashMap::new());
}

/// Decode an immutable asset once on the calling worker; discard it when the
/// source is no longer owned by a project. Repeated mixer chunks share the PCM.
pub fn audio_view_shared(bytes: &Arc<Vec<u8>>) -> Result<Q0vAudioView<'_>, String> {
    let layout = parse_layout(bytes)?;
    if !layout.spec.audio {
        return Err("q0v has no audio stream".into());
    }
    if layout.audio_codec == AudioCodec::Pcm16 {
        return audio_view(bytes);
    }
    let key = Arc::as_ptr(bytes) as usize;
    let cached = AUDIO_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|_, (source, _)| source.strong_count() > 0);
        cache.get(&key).map(|(_, pcm)| Arc::clone(pcm))
    });
    let pcm = match cached {
        Some(pcm) => pcm,
        None => {
            let pcm = Arc::new(decode_audio_payload(bytes, &layout)?);
            AUDIO_CACHE.with(|cache| {
                cache
                    .borrow_mut()
                    .insert(key, (Arc::downgrade(bytes), Arc::clone(&pcm)));
            });
            pcm
        }
    };
    Ok(Q0vAudioView {
        spec: layout.spec,
        samples_per_channel: layout.audio_samples_per_channel,
        pcm_le_bytes: PcmBytes::Decoded(pcm),
    })
}

fn validate_audio_blocks(mut payload: &[u8], expected: u64, channels: u16) -> Result<(), String> {
    let mut total = 0_u64;
    while !payload.is_empty() {
        let decoded = read_u32(payload, 0)? as usize;
        let compressed = read_u32(payload, 4)? as usize;
        if decoded == 0
            || decoded > 4096 * usize::from(channels) * 2
            || !decoded.is_multiple_of(usize::from(channels) * 2)
            || compressed == 0
        {
            return Err("invalid q0v compressed audio block".into());
        }
        payload = payload
            .get(8..)
            .and_then(|data| data.get(compressed..))
            .ok_or("truncated q0v audio block")?;
        total = total
            .checked_add(decoded as u64)
            .ok_or("q0v audio size overflows")?;
        if total > expected {
            return Err("q0v audio blocks exceed the declared duration".into());
        }
    }
    if total != expected {
        return Err("q0v audio blocks do not cover the declared duration".into());
    }
    Ok(())
}

fn decode_audio_payload(bytes: &[u8], layout: &ParsedQ0vLayout) -> Result<Vec<u8>, String> {
    let mut payload = &bytes[layout.audio_offset..layout.audio_offset + layout.audio_length];
    let expected =
        layout.audio_samples_per_channel as usize * usize::from(layout.spec.audio_channels) * 2;
    if layout.audio_codec == AudioCodec::Source {
        let decoded = crate::audio::decode_source(payload)?;
        if decoded.sample_rate != layout.spec.audio_sample_rate
            || decoded.channels != layout.spec.audio_channels
            || decoded.pcm_le_bytes.len() != expected
        {
            return Err("embedded audio format or duration disagrees with q0v header".into());
        }
        return Ok(decoded.pcm_le_bytes);
    }
    let mut pcm = Vec::with_capacity(expected);
    while !payload.is_empty() {
        let decoded = read_u32(payload, 0)? as usize;
        let compressed = read_u32(payload, 4)? as usize;
        let block = &payload[8..8 + compressed];
        let before = pcm.len();
        let mut decoder = ZlibDecoder::new(block).take(decoded as u64 + 1);
        decoder
            .read_to_end(&mut pcm)
            .map_err(|error| format!("decompress q0v audio: {error}"))?;
        if pcm.len() - before != decoded {
            return Err("q0v audio block decoded to the wrong size".into());
        }
        payload = &payload[8 + compressed..];
    }
    Ok(pcm)
}

#[derive(Debug, Clone)]
pub struct Q0vFile {
    bytes: Arc<Vec<u8>>,
    pub spec: Q0vSpec,
    pub frames: Vec<FrameIndex>,
    pub audio_samples_per_channel: u64,
    audio_offset: usize,
    audio_length: usize,
    audio_codec: AudioCodec,
    video_codec: VideoCodec,
    decoded_audio: Arc<OnceLock<Result<Vec<u8>, String>>>,
    gop_starts: Arc<Vec<usize>>,
    h264_decoders: Arc<[Mutex<H264DecoderCache>; H264_DECODER_SLOTS]>,
}

impl Q0vFile {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        Self::parse_shared(Arc::new(bytes))
    }

    /// Index immutable embedded media without copying its complete payload.
    pub fn parse_shared(bytes: Arc<Vec<u8>>) -> Result<Self, String> {
        let layout = parse_layout(&bytes)?;
        let gop_starts = if layout.video_codec != VideoCodec::Png {
            let mut starts: Vec<usize> = layout
                .frames
                .iter()
                .enumerate()
                .filter_map(|(i, f)| (f.flags & FRAME_FLAG_KEYFRAME != 0).then_some(i))
                .collect();
            if starts.is_empty() && !layout.frames.is_empty() {
                starts.push(0);
            }
            starts
        } else {
            Vec::new()
        };
        Ok(Self {
            bytes,
            spec: layout.spec,
            frames: layout.frames,
            audio_samples_per_channel: layout.audio_samples_per_channel,
            audio_offset: layout.audio_offset,
            audio_length: layout.audio_length,
            audio_codec: layout.audio_codec,
            video_codec: layout.video_codec,
            decoded_audio: Arc::new(OnceLock::new()),
            gop_starts: Arc::new(gop_starts),
            h264_decoders: Arc::new(std::array::from_fn(|_| {
                Mutex::new(H264DecoderCache::default())
            })),
        })
    }

    pub fn video_codec(&self) -> VideoCodec {
        self.video_codec
    }

    /// Monotonic GOP index for `frame_index`. Frames with the same GOP index
    /// share an inter-frame H.264 DPB and should be decoded in ascending order
    /// on the same worker; frames with different GOP indices are independent
    /// and decode concurrently on separate decoder slots without lock contention.
    pub fn gop_index(&self, frame_index: usize) -> usize {
        if self.video_codec == VideoCodec::Png || self.gop_starts.is_empty() {
            return frame_index;
        }
        self.gop_starts
            .partition_point(|&kf| kf <= frame_index)
            .saturating_sub(1)
    }

    /// Raw stored payload bytes for frame `index` (regardless of codec).
    pub fn frame_payload(&self, index: usize) -> Option<&[u8]> {
        let frame = self.frames.get(index)?;
        let start = frame.offset as usize;
        let end = start.checked_add(frame.length as usize)?;
        self.bytes.get(start..end)
    }

    /// Returns the raw PNG slice for `VideoCodec::Png` frames (`None` for H.264 frames).
    pub fn frame_png(&self, index: usize) -> Option<&[u8]> {
        if self.video_codec != VideoCodec::Png {
            return None;
        }
        self.frame_payload(index)
    }

    /// Returns a PNG representation of frame `index`: zero-copy clone for PNG
    /// containers, or decoded and re-encoded to PNG for H.264 containers.
    pub fn encode_frame_as_png(&self, index: usize) -> Result<Vec<u8>, String> {
        if let Some(png) = self.frame_png(index) {
            return Ok(png.to_vec());
        }
        let rgba = self.decode_frame_rgba(index)?;
        encode_frame_png(&rgba, self.spec.width, self.spec.height)
    }

    pub fn decode_frame_rgba(&self, index: usize) -> Result<Vec<u8>, String> {
        match self.video_codec {
            VideoCodec::Png => {
                let payload = self
                    .frame_png(index)
                    .ok_or_else(|| "q0v frame index is out of range".to_string())?;
                let decoded = image::load_from_memory_with_format(payload, image::ImageFormat::Png)
                    .map_err(|error| format!("decode q0v frame png: {error}"))?
                    .into_rgba8();
                if decoded.dimensions() != (self.spec.width, self.spec.height) {
                    return Err("q0v frame dimensions disagree with the container".to_string());
                }
                Ok(decoded.into_raw())
            }
            VideoCodec::H264 | VideoCodec::H264Alpha => {
                let slot = self.gop_index(index) % H264_DECODER_SLOTS;
                let mut cache = self.h264_decoders[slot]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.decode_frame(
                    &self.bytes,
                    &self.frames,
                    index,
                    self.spec.width,
                    self.spec.height,
                    self.video_codec == VideoCodec::H264Alpha,
                )
            }
        }
    }

    /// Decode frame `index` directly into sRGB-premultiplied RGBA bytes
    /// matching `egui::Color32::from_rgba_unmultiplied` bit-for-bit.
    /// For H.264+Alpha clips this fuses YUV->RGB and LUT premultiplication in
    /// one pass and skips transparent blocks, avoiding a separate 8 MiB pass.
    pub fn decode_frame_premul_rgba(&self, index: usize) -> Result<Vec<u8>, String> {
        match self.video_codec {
            VideoCodec::Png => {
                let mut rgba = self.decode_frame_rgba(index)?;
                premultiply_srgb_rgba(&mut rgba);
                Ok(rgba)
            }
            VideoCodec::H264 | VideoCodec::H264Alpha => {
                let slot = self.gop_index(index) % H264_DECODER_SLOTS;
                let mut cache = self.h264_decoders[slot]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.decode_frame_premul(
                    &self.bytes,
                    &self.frames,
                    index,
                    self.spec.width,
                    self.spec.height,
                    self.video_codec == VideoCodec::H264Alpha,
                )
            }
        }
    }

    pub fn audio_pcm_le_bytes(&self) -> Result<&[u8], String> {
        if !self.spec.audio {
            return Ok(&[]);
        }
        if self.audio_codec == AudioCodec::Pcm16 {
            return Ok(&self.bytes[self.audio_offset..self.audio_offset + self.audio_length]);
        }
        self.decoded_audio
            .get_or_init(|| {
                let layout = parse_layout(&self.bytes)?;
                decode_audio_payload(&self.bytes, &layout)
            })
            .as_ref()
            .map(Vec::as_slice)
            .map_err(Clone::clone)
    }

    pub fn audio_codec(&self) -> AudioCodec {
        self.audio_codec
    }
}

fn write_u16(writer: &mut impl Write, value: u16) -> Result<(), String> {
    writer
        .write_all(&value.to_le_bytes())
        .map_err(|error| format!("write q0v u16: {error}"))
}
fn write_u32(writer: &mut impl Write, value: u32) -> Result<(), String> {
    writer
        .write_all(&value.to_le_bytes())
        .map_err(|error| format!("write q0v u32: {error}"))
}
fn write_u64(writer: &mut impl Write, value: u64) -> Result<(), String> {
    writer
        .write_all(&value.to_le_bytes())
        .map_err(|error| format!("write q0v u64: {error}"))
}
fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let raw = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| "q0v is truncated".to_string())?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let raw = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| "q0v is truncated".to_string())?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, String> {
    let raw = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| "q0v is truncated".to_string())?;
    Ok(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_audio_blocks_shrink_and_restore_exactly_and_reject_corruption() {
        let samples: Vec<i16> = (0..48_000)
            .flat_map(|index| {
                let value = ((index % 73) as i16 - 36) * 300;
                [value, -value]
            })
            .collect();
        let spec = Q0vSpec {
            width: 0,
            height: 0,
            fps: 24,
            timeline_frames: 24,
            video: false,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let mut writer = Q0vWriter::new_compressed(std::io::Cursor::new(Vec::new()), spec).unwrap();
        for chunk in samples.chunks(12_000 * 2) {
            writer.write_audio_pcm_i16(chunk).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        assert!(bytes.len() < samples.len() / 4);
        let parsed = Q0vFile::parse(bytes.clone()).unwrap();
        assert_eq!(parsed.audio_codec(), AudioCodec::DeflatePcm16);
        let restored: Vec<i16> = parsed
            .audio_pcm_le_bytes()
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|raw| i16::from_le_bytes([raw[0], raw[1]]))
            .collect();
        assert_eq!(restored, samples);
        let mut truncated = bytes.clone();
        truncated[84..88].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(validate_bytes(&truncated).is_err());
        let mut corrupt = bytes;
        corrupt[88] ^= 0xff;
        let parsed = Q0vFile::parse(corrupt).unwrap();
        assert!(parsed.audio_pcm_le_bytes().is_err());
    }

    #[test]
    fn encoded_audio_restores_original_samples_and_rejects_wrong_duration() {
        for source in [
            include_bytes!("../tests/fixtures/tone.mp3").as_slice(),
            include_bytes!("../tests/fixtures/tone.ogg").as_slice(),
            include_bytes!("../tests/fixtures/tone.flac").as_slice(),
        ] {
            let decoded = crate::audio::decode_source(source).unwrap();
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
            let mut writer = Q0vWriter::new(std::io::Cursor::new(Vec::new()), spec).unwrap();
            writer.write_audio_encoded(source, samples).unwrap();
            assert!(writer.write_audio_pcm_i16(&[0]).is_err());
            let bytes = writer.finish().unwrap().into_inner();
            assert_eq!(bytes.len(), source.len() + HEADER_SIZE as usize);
            let view = audio_view(&bytes).unwrap();
            assert_eq!(view.pcm_le_bytes(), decoded.pcm_le_bytes);
            let parsed = Q0vFile::parse(bytes.clone()).unwrap();
            assert_eq!(parsed.audio_pcm_le_bytes().unwrap(), decoded.pcm_le_bytes);
            let mut wrong = bytes;
            wrong[40..48].copy_from_slice(&(samples + 1).to_le_bytes());
            let parsed = Q0vFile::parse(wrong).unwrap();
            assert!(parsed.audio_pcm_le_bytes().is_err());
        }
    }
    use image::ImageEncoder;
    use std::io::Cursor;

    fn png(color: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&color, 1, 1, image::ColorType::Rgba8)
            .expect("encode png");
        bytes
    }

    #[test]
    fn q0v_round_trips_video_and_audio_with_random_access() {
        let spec = Q0vSpec {
            width: 1,
            height: 1,
            fps: 24,
            timeline_frames: 2,
            video: true,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).expect("writer");
        writer.write_video_frame(0, &png([255, 0, 0, 255])).unwrap();
        writer
            .write_video_frame(MEDIA_TICKS_PER_SECOND / 24, &png([0, 255, 0, 255]))
            .unwrap();
        writer.write_audio_pcm_i16(&[1, -1, 2, -2]).unwrap();
        let cursor = writer.finish().expect("finish");
        let bytes = cursor.into_inner();
        validate_bytes(&bytes).expect("borrowed validation");
        let audio = audio_view(&bytes).expect("borrowed audio view");
        assert_eq!(audio.spec, spec);
        assert_eq!(audio.samples_per_channel, 2);
        assert_eq!(audio.pcm_le_bytes(), &[1, 0, 255, 255, 2, 0, 254, 255]);
        let parsed = Q0vFile::parse(bytes).expect("parse");
        assert_eq!(parsed.spec, spec);
        assert_eq!(parsed.frames.len(), 2);
        assert_eq!(parsed.decode_frame_rgba(1).unwrap(), vec![0, 255, 0, 255]);
        assert_eq!(
            parsed.audio_pcm_le_bytes().unwrap(),
            &[1, 0, 255, 255, 2, 0, 254, 255]
        );
    }

    #[test]
    fn repeated_frames_share_one_payload_and_still_seek() {
        let spec = Q0vSpec {
            width: 1,
            height: 1,
            fps: 24,
            timeline_frames: 4,
            video: true,
            audio: false,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let tick = MEDIA_TICKS_PER_SECOND / 24;
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).unwrap();
        writer.write_video_frame(0, &png([255, 0, 0, 255])).unwrap();
        writer
            .write_video_frame(tick, &png([0, 255, 0, 255]))
            .unwrap();
        // A cycle back to the first image, then a hold.
        writer
            .write_video_frame(2 * tick, &png([255, 0, 0, 255]))
            .unwrap();
        writer.repeat_video_frame(3 * tick).unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        let parsed = Q0vFile::parse(bytes).expect("parse");
        let offsets: Vec<u64> = parsed.frames.iter().map(|frame| frame.offset).collect();
        assert_eq!(offsets[0], offsets[2], "the cycle reuses the first payload");
        assert_eq!(offsets[2], offsets[3], "the hold reuses it as well");
        assert_ne!(offsets[0], offsets[1]);
        assert_eq!(parsed.decode_frame_rgba(3).unwrap(), vec![255, 0, 0, 255]);
        assert_eq!(parsed.decode_frame_rgba(1).unwrap(), vec![0, 255, 0, 255]);
    }

    #[test]
    fn frame_png_is_lossless_and_drops_alpha_only_when_opaque() {
        // PNG keeps its colour type in the IHDR chunk: 2 is RGB, 6 is RGBA.
        let colour_type = |png: &[u8]| png[25];
        let opaque = [10, 20, 30, 255, 40, 50, 60, 255];
        let encoded = encode_frame_png(&opaque, 2, 1).unwrap();
        assert_eq!(colour_type(&encoded), 2);
        let decoded = image::load_from_memory(&encoded).unwrap().into_rgba8();
        assert_eq!(decoded.into_raw(), opaque);

        let translucent = [10, 20, 30, 255, 40, 50, 60, 128];
        let encoded = encode_frame_png(&translucent, 2, 1).unwrap();
        assert_eq!(colour_type(&encoded), 6);
        let decoded = image::load_from_memory(&encoded).unwrap().into_rgba8();
        assert_eq!(decoded.into_raw(), translucent);

        assert!(encode_frame_png(&opaque, 3, 1).is_err());
    }

    #[test]
    fn q0v_rejects_trailing_bytes_and_empty_stream_sets() {
        let invalid = Q0vSpec {
            width: 1,
            height: 1,
            fps: 24,
            timeline_frames: 1,
            video: false,
            audio: false,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        assert!(invalid.validate().is_err());

        let spec = Q0vSpec {
            video: true,
            audio: false,
            ..invalid
        };
        let mut writer = Q0vWriter::new(Cursor::new(Vec::new()), spec).unwrap();
        writer.write_video_frame(0, &png([0, 0, 0, 255])).unwrap();
        let mut bytes = writer.finish().unwrap().into_inner();
        bytes.push(9);
        assert!(validate_bytes(&bytes).is_err());
        assert!(Q0vFile::parse(bytes).is_err());
    }

    #[test]
    fn video_frame_mapping_uses_host_fps_without_fixed_step_drift() {
        let spec = Q0vSpec {
            width: 1,
            height: 1,
            fps: 30,
            timeline_frames: 3,
            video: true,
            audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
        };
        assert_eq!(spec.video_frame_for_host_frame(0, 60), Some(0));
        assert_eq!(spec.video_frame_for_host_frame(1, 60), Some(0));
        assert_eq!(spec.video_frame_for_host_frame(2, 60), Some(1));
        assert_eq!(spec.video_frame_for_host_frame(5, 60), Some(2));
        assert_eq!(spec.video_frame_for_host_frame(600, 60), Some(2));
    }

    #[test]
    fn header_probe_reads_stream_metadata_without_owning_payload() {
        let spec = Q0vSpec {
            width: 0,
            height: 0,
            fps: 48_000,
            timeline_frames: 4,
            video: false,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        let mut writer = Q0vWriter::new(std::io::Cursor::new(Vec::new()), spec).unwrap();
        writer
            .write_audio_pcm_i16(&[1, -1, 2, -2, 3, -3, 4, -4])
            .unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let header = probe_header(&bytes).unwrap();
        assert_eq!(header.spec, spec);
        assert_eq!(header.audio_samples_per_channel, 4);
    }

    #[test]
    fn audio_duration_uses_the_same_rational_timeline_clock() {
        let spec = Q0vSpec {
            width: 0,
            height: 0,
            fps: 30,
            timeline_frames: 61,
            video: false,
            audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        };
        assert_eq!(spec.expected_audio_samples_per_channel(), 97_600);
        assert_eq!(spec.duration_ticks(), 20_333_333);
    }

    #[test]
    fn h264_v3_roundtrip_supports_alpha_repeats_odd_dims_and_random_seeking() {
        use crate::h264::H264FrameEncoder;
        use std::io::Cursor;

        // Odd dimensions exercise edge padding & exact crop-back on decode.
        let (width, height) = (37_u32, 29_u32);
        let total_frames = 35_u32; // crosses GOP boundary at frame 30
        let spec = Q0vSpec {
            width,
            height,
            fps: 30,
            timeline_frames: total_frames,
            video: true,
            audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
        };
        let mut enc = H264FrameEncoder::new(width, height, spec.fps, true).unwrap();
        let mut writer =
            Q0vWriter::new_video(Cursor::new(Vec::new()), spec, VideoCodec::H264Alpha).unwrap();

        let make_frame = |idx: u32| -> Vec<u8> {
            let mut rgba = vec![0_u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let off = ((y * width + x) * 4) as usize;
                    if x < width / 2 {
                        // Left half: opaque moving gradient
                        rgba[off] = ((x * 5 + idx * 7) % 256) as u8;
                        rgba[off + 1] = ((y * 7 + idx * 3) % 256) as u8;
                        rgba[off + 2] = 180;
                        rgba[off + 3] = 255;
                    } else {
                        // Right half: fully transparent
                        rgba[off] = 0;
                        rgba[off + 1] = 0;
                        rgba[off + 2] = 0;
                        rgba[off + 3] = 0;
                    }
                }
            }
            rgba
        };

        for idx in 0..total_frames {
            let pts = u64::from(idx) * MEDIA_TICKS_PER_SECOND / 30;
            if idx == 5 || idx == 6 {
                writer.repeat_video_frame(pts).unwrap();
                continue;
            }
            let rgba = make_frame(idx);
            let (payload, is_keyframe) = enc.encode_rgba(&rgba).unwrap();
            let flags = if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 };
            writer
                .write_video_frame_with_flags(pts, &payload, flags)
                .unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        assert_eq!(read_u16(&bytes, 4).unwrap(), 3);
        let parsed = Q0vFile::parse(bytes).unwrap();
        assert_eq!(parsed.video_codec(), VideoCodec::H264Alpha);
        assert!(parsed.frame_png(0).is_none());

        // Check sequential decode, repeat frames, cross-GOP seek, and backward seek.
        for &target in &[0, 4, 5, 6, 34, 15, 31, 0] {
            let decoded = parsed.decode_frame_rgba(target).unwrap();
            assert_eq!(decoded.len(), (width * height * 4) as usize);
            // Left interior pixel should be opaque.
            let left_off = ((14 * width + 6) * 4) as usize;
            assert!(
                decoded[left_off + 3] >= 240,
                "frame {target} left alpha should be opaque, got {}",
                decoded[left_off + 3]
            );
            // Right interior pixel should be cleanly transparent.
            let right_off = ((14 * width + (width - 4)) * 4) as usize;
            assert_eq!(
                decoded[right_off + 3],
                0,
                "frame {target} right alpha should be transparent"
            );
        }

        // Repeat frames 5 and 6 must match frame 4 identically.
        assert_eq!(
            parsed.decode_frame_rgba(4).unwrap(),
            parsed.decode_frame_rgba(5).unwrap()
        );
        assert_eq!(
            parsed.decode_frame_rgba(4).unwrap(),
            parsed.decode_frame_rgba(6).unwrap()
        );

        // PNG extraction helper still works on H.264 frames (for canripper).
        let png = parsed.encode_frame_as_png(0).unwrap();
        assert!(png.starts_with(&[137, 80, 78, 71]));
    }
}
