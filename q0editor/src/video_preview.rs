//! Bounded look-ahead decoding for native timeline video textures.
//! Workers prepare sRGB-premultiplied `ColorImage`s off the UI thread; GPU
//! uploads stay on the UI thread.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};

use egui::{Color32, ColorImage};
use q0video::h264::{srgb_premul_lut, H264_DECODER_SLOTS};
use q0video::q0v::{Q0vFile, VideoCodec};

const MAX_FRAMES: usize = 16;
const MAX_BYTES: usize = 160 * 1024 * 1024;
type FrameKey = (usize, usize);

/// Convert already sRGB-premultiplied RGBA bytes (`[r, g, b, a]` per pixel)
/// into an `egui::ColorImage` with zero floating-point math.
pub(crate) fn premul_rgba_to_color_image(width: usize, height: usize, premul: &[u8]) -> ColorImage {
    let pixels: Vec<Color32> = premul
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, a]| Color32::from_rgba_premultiplied(r, g, b, a))
        .collect();
    ColorImage {
        size: [width, height],
        pixels,
    }
}

/// Fast bit-exact equivalent of `ColorImage::from_rgba_unmultiplied` using the
/// 64 KiB sRGB premultiply LUT (skips `powf` completely).
#[allow(dead_code)]
pub(crate) fn rgba_to_color_image(width: usize, height: usize, rgba: &[u8]) -> ColorImage {
    let lut = srgb_premul_lut();
    let mut pixels = Vec::with_capacity(width.saturating_mul(height));
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        let color = if a == 0 {
            Color32::TRANSPARENT
        } else if a == 255 {
            Color32::from_rgba_premultiplied(r, g, b, 255)
        } else {
            let row = (a as usize) << 8;
            Color32::from_rgba_premultiplied(
                lut[row | usize::from(r)],
                lut[row | usize::from(g)],
                lut[row | usize::from(b)],
                a,
            )
        };
        pixels.push(color);
    }
    ColorImage {
        size: [width, height],
        pixels,
    }
}

struct DecodeJob {
    media: Arc<Q0vFile>,
    frame: usize,
    active: Weak<AtomicBool>,
    result: mpsc::SyncSender<Option<ColorImage>>,
}

fn run_decode_job(job: DecodeJob) {
    if !job
        .active
        .upgrade()
        .is_some_and(|active| active.load(Ordering::Relaxed))
    {
        return;
    }
    let image = job
        .media
        .decode_frame_premul_rgba(job.frame)
        .ok()
        .map(|premul| {
            premul_rgba_to_color_image(
                job.media.spec.width as usize,
                job.media.spec.height as usize,
                &premul,
            )
        });
    let _ = job.result.try_send(image);
}

/// Multi-worker pool for stateless per-frame codecs (`VideoCodec::Png`).
fn parallel_decode_sender() -> Option<&'static mpsc::SyncSender<DecodeJob>> {
    static SENDER: OnceLock<Option<mpsc::SyncSender<DecodeJob>>> = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<DecodeJob>(MAX_FRAMES * 2);
            let receiver = Arc::new(Mutex::new(receiver));
            let workers = std::thread::available_parallelism()
                .map_or(1, |count| count.get().saturating_sub(1).clamp(1, 4));
            let mut started = 0;
            for worker in 0..workers {
                let receiver = Arc::clone(&receiver);
                if std::thread::Builder::new()
                    .name(format!("q0e-video-decode-{worker}"))
                    .spawn(move || loop {
                        let job = match receiver.lock() {
                            Ok(receiver) => match receiver.recv() {
                                Ok(job) => job,
                                Err(_) => break,
                            },
                            Err(_) => break,
                        };
                        run_decode_job(job);
                    })
                    .is_ok()
                {
                    started += 1;
                }
            }
            (started > 0).then_some(sender)
        })
        .as_ref()
}

/// GOP-sharded FIFO worker pool for inter-frame codecs (`VideoCodec::H264` and
/// `VideoCodec::H264Alpha`). Every frame within the same GOP routes to the
/// same worker in ascending order (zero DPB resets), while consecutive GOPs
/// decode concurrently across independent decoder slots (hiding IDR stalls and
/// multiplying 1080p60 throughput).
fn gop_decode_senders() -> &'static [mpsc::SyncSender<DecodeJob>] {
    static SENDERS: OnceLock<Vec<mpsc::SyncSender<DecodeJob>>> = OnceLock::new();
    SENDERS
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
            // Pick a divisor of `H264_DECODER_SLOTS` (4) so each worker owns
            // disjoint decoder slots with zero mutex contention.
            let desired = if cores >= 6 && H264_DECODER_SLOTS >= 4 {
                4
            } else if cores >= 3 && H264_DECODER_SLOTS >= 2 {
                2
            } else {
                1
            };
            let mut senders = Vec::with_capacity(desired);
            for worker in 0..desired {
                let (sender, receiver) = mpsc::sync_channel::<DecodeJob>(32);
                if std::thread::Builder::new()
                    .name(format!("q0e-video-h264-{worker}"))
                    .spawn(move || {
                        while let Ok(job) = receiver.recv() {
                            run_decode_job(job);
                        }
                    })
                    .is_ok()
                {
                    senders.push(sender);
                }
            }
            senders
        })
        .as_slice()
}

struct PendingFrame {
    result: mpsc::Receiver<Option<ColorImage>>,
    active: Arc<AtomicBool>,
    bytes: usize,
    cancel_on_drop: bool,
}

impl Drop for PendingFrame {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.active.store(false, Ordering::Relaxed);
        }
    }
}

struct ReadyFrame {
    image: Option<ColorImage>,
    last_used: u64,
}

/// Latest-wins background scrub state for one video clip.
///
/// While the user drags the timeline playhead, each clip keeps at most one
/// pending target (`desired`) and one completed frame (`latest`). The worker
/// finishes whatever frame it started (preventing starvation during continuous
/// drags), immediately wakes egui via `ctx.request_repaint()`, and then jumps
/// straight to the newest requested frame, skipping all stale intermediates.
#[derive(Default)]
struct ScrubShared {
    desired: Option<(usize, Arc<Q0vFile>, egui::Context)>,
    in_flight: Option<usize>,
    latest: Option<(usize, Option<ColorImage>)>,
    worker_active: bool,
}

fn run_scrub_loop(shared: Arc<Mutex<ScrubShared>>) {
    loop {
        let (frame, media, ctx) = {
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            match guard.desired.take() {
                Some(item) => {
                    guard.in_flight = Some(item.0);
                    item
                }
                None => {
                    guard.in_flight = None;
                    guard.worker_active = false;
                    return;
                }
            }
        };
        let image = media.decode_frame_premul_rgba(frame).ok().map(|premul| {
            premul_rgba_to_color_image(
                media.spec.width as usize,
                media.spec.height as usize,
                &premul,
            )
        });
        {
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            guard.latest = Some((frame, image));
            guard.in_flight = None;
        }
        ctx.request_repaint();
    }
}

/// Dedicated worker pool for timeline video scrubbing so scrub requests never
/// queue behind playback look-ahead jobs and never block the UI thread.
fn scrub_decode_sender() -> Option<&'static mpsc::SyncSender<Arc<Mutex<ScrubShared>>>> {
    static SENDER: OnceLock<Option<mpsc::SyncSender<Arc<Mutex<ScrubShared>>>>> = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<Arc<Mutex<ScrubShared>>>(32);
            let receiver = Arc::new(Mutex::new(receiver));
            let workers = std::thread::available_parallelism()
                .map_or(1, |count| count.get().saturating_sub(1).clamp(1, 2));
            let mut started = 0;
            for worker in 0..workers {
                let receiver = Arc::clone(&receiver);
                if std::thread::Builder::new()
                    .name(format!("q0e-video-scrub-{worker}"))
                    .spawn(move || loop {
                        let shared = match receiver.lock() {
                            Ok(receiver) => match receiver.recv() {
                                Ok(shared) => shared,
                                Err(_) => break,
                            },
                            Err(_) => break,
                        };
                        run_scrub_loop(shared);
                    })
                    .is_ok()
                {
                    started += 1;
                }
            }
            (started > 0).then_some(sender)
        })
        .as_ref()
}

#[derive(Default)]
pub(crate) struct VideoPrefetch {
    pending: HashMap<FrameKey, PendingFrame>,
    ready: HashMap<FrameKey, ReadyFrame>,
    scrub: HashMap<usize, Arc<Mutex<ScrubShared>>>,
    serial: u64,
}

impl VideoPrefetch {
    pub(crate) fn retain_sources(&mut self, ids: &HashSet<usize>) {
        self.pending.retain(|(asset, _), _| ids.contains(asset));
        self.ready.retain(|(asset, _), _| ids.contains(asset));
        self.scrub.retain(|asset, shared| {
            if ids.contains(asset) {
                true
            } else {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.desired = None;
                guard.latest = None;
                false
            }
        });
    }

    /// Non-blocking check for a prefetched frame that is already decoded.
    pub(crate) fn take_ready(&mut self, asset: usize, frame: usize) -> Option<Option<ColorImage>> {
        self.ready.remove(&(asset, frame)).map(|ready| ready.image)
    }

    /// Take the most recently completed async scrub frame for `asset`, if any.
    pub(crate) fn take_latest_scrub(
        &mut self,
        asset: usize,
    ) -> Option<(usize, Option<ColorImage>)> {
        let shared = self.scrub.get(&asset)?;
        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
        guard.latest.take()
    }

    /// Schedule a non-blocking latest-wins scrub decode for `frame`, waking
    /// `ctx` as soon as the frame is ready.
    pub(crate) fn request_scrub(
        &mut self,
        asset: usize,
        frame: usize,
        media: &Arc<Q0vFile>,
        ctx: &egui::Context,
    ) {
        let shared = self
            .scrub
            .entry(asset)
            .or_insert_with(|| Arc::new(Mutex::new(ScrubShared::default())));
        let need_dispatch = {
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            if guard.in_flight == Some(frame) {
                guard.desired = None;
                return;
            }
            guard.desired = Some((frame, Arc::clone(media), ctx.clone()));
            if guard.worker_active {
                false
            } else {
                guard.worker_active = true;
                true
            }
        };
        if need_dispatch {
            let sent = scrub_decode_sender()
                .is_some_and(|sender| sender.try_send(Arc::clone(shared)).is_ok());
            if !sent {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.worker_active = false;
            }
        }
    }

    /// Clear any pending scrub target for `asset` (e.g. when playback begins).
    pub(crate) fn cancel_scrub(&mut self, asset: usize) {
        if let Some(shared) = self.scrub.get(&asset) {
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            guard.desired = None;
            guard.latest = None;
        }
    }

    /// Cancel queued prefetch jobs for `asset` outside the active playhead
    /// window `[current_frame, current_frame + ahead]`, so H.264 workers
    /// immediately skip stale frames after seeks or timeline loops.
    pub(crate) fn prune_outside_window(
        &mut self,
        asset: usize,
        current_frame: usize,
        ahead: usize,
    ) {
        let max_frame = current_frame.saturating_add(ahead.saturating_add(2));
        self.pending
            .retain(|&(a, f), _| a != asset || (f >= current_frame && f <= max_frame));
        self.ready
            .retain(|&(a, f), _| a != asset || (f >= current_frame && f <= max_frame));
    }

    pub(crate) fn poll(&mut self) {
        let mut complete = Vec::new();
        self.pending
            .retain(|key, pending| match pending.result.try_recv() {
                Ok(image) => {
                    complete.push((*key, image));
                    false
                }
                Err(mpsc::TryRecvError::Empty) => true,
                Err(mpsc::TryRecvError::Disconnected) => false,
            });
        for (key, image) in complete {
            self.serial = self.serial.wrapping_add(1);
            self.ready.insert(
                key,
                ReadyFrame {
                    image,
                    last_used: self.serial,
                },
            );
        }
    }

    /// Return a prefetched frame if already ready, or if a worker is already
    /// decoding that exact frame, receive its result instead of decoding a
    /// duplicate copy on the UI thread.
    pub(crate) fn take_or_wait(
        &mut self,
        asset: usize,
        frame: usize,
    ) -> Option<Option<ColorImage>> {
        if let Some(ready) = self.ready.remove(&(asset, frame)) {
            return Some(ready.image);
        }
        if let Some(mut pending) = self.pending.remove(&(asset, frame)) {
            // Keep `active == true` while waiting for the in-flight worker.
            pending.cancel_on_drop = false;
            return pending.result.recv().ok();
        }
        None
    }

    fn reserved_bytes(&self) -> usize {
        self.pending
            .values()
            .map(|frame| frame.bytes)
            .sum::<usize>()
            + self
                .ready
                .values()
                .filter_map(|frame| frame.image.as_ref())
                .map(|image| image.pixels.len() * std::mem::size_of::<Color32>())
                .sum::<usize>()
    }

    pub(crate) fn request(&mut self, asset: usize, frame: usize, media: &Arc<Q0vFile>) {
        let key = (asset, frame);
        if self.pending.contains_key(&key) || self.ready.contains_key(&key) {
            return;
        }
        let Some(bytes) = u64::from(media.spec.width)
            .checked_mul(u64::from(media.spec.height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        let Ok(bytes) = usize::try_from(bytes) else {
            return;
        };
        if bytes > MAX_BYTES {
            return;
        }
        while self.pending.len() + self.ready.len() >= MAX_FRAMES
            || self.reserved_bytes().saturating_add(bytes) > MAX_BYTES
        {
            let Some(oldest) = self
                .ready
                .iter()
                .min_by_key(|(_, frame)| frame.last_used)
                .map(|(key, _)| *key)
            else {
                return;
            };
            self.ready.remove(&oldest);
        }
        let sender = match media.video_codec() {
            VideoCodec::Png => parallel_decode_sender(),
            VideoCodec::H264 | VideoCodec::H264Alpha => {
                let senders = gop_decode_senders();
                if senders.is_empty() {
                    None
                } else {
                    Some(&senders[media.gop_index(frame) % senders.len()])
                }
            }
        };
        let Some(sender) = sender else {
            return;
        };
        let (result, receiver) = mpsc::sync_channel(1);
        let active = Arc::new(AtomicBool::new(true));
        let job = DecodeJob {
            media: Arc::clone(media),
            frame,
            active: Arc::downgrade(&active),
            result,
        };
        if sender.try_send(job).is_ok() {
            self.pending.insert(
                key,
                PendingFrame {
                    result: receiver,
                    active,
                    bytes,
                    cancel_on_drop: true,
                },
            );
        }
    }

    /// The horizon is bounded by decoded bytes as well as frame count.
    /// For inter-frame H.264 clips, looking ahead up to 12 frames reaches into
    /// the next GOP so IDR keyframes decode concurrently on a second worker
    /// before the playhead arrives.
    pub(crate) fn look_ahead(media: &Q0vFile) -> usize {
        let Some(bytes) = u64::from(media.spec.width)
            .checked_mul(u64::from(media.spec.height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return 0;
        };
        let memory_frames = (MAX_BYTES as u64).checked_div(bytes).unwrap_or(0);
        let max_horizon = match media.video_codec() {
            VideoCodec::Png => 6,
            VideoCodec::H264 | VideoCodec::H264Alpha => 12,
        };
        memory_frames.min(max_horizon).min(MAX_FRAMES as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_premul_lut_is_bit_exact_with_egui_color32() {
        let lut = srgb_premul_lut();
        for a in 0..=255u8 {
            let row = (a as usize) << 8;
            for c in 0..=255u8 {
                let expected = Color32::from_rgba_unmultiplied(c, c, c, a);
                assert_eq!(
                    lut[row | usize::from(c)],
                    expected.r(),
                    "mismatch at c={c}, a={a}"
                );
            }
        }
    }

    #[test]
    fn scrub_worker_decodes_latest_frame_and_requests_repaint() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = q0video::q0v::Q0vSpec {
                width: 16,
                height: 16,
                fps: 30,
                timeline_frames: 4,
                video: true,
                audio: false,
                audio_sample_rate: 0,
                audio_channels: 0,
            };
            let mut writer = q0video::q0v::Q0vWriter::new(&mut cursor, spec).expect("writer");
            for i in 0..4u8 {
                let mut rgba = vec![0u8; 16 * 16 * 4];
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[0] = 40 + i * 50;
                    px[1] = 20;
                    px[2] = 10;
                    px[3] = 255;
                }
                let png = q0video::q0v::encode_frame_png(&rgba, 16, 16).expect("encode png");
                writer
                    .write_video_frame(u64::from(i), &png)
                    .expect("write frame");
            }
            writer.finish().expect("finish q0v");
        }
        let encoded = cursor.into_inner();
        let media = Arc::new(Q0vFile::parse_shared(Arc::from(encoded)).expect("parse test q0v"));

        let ctx = egui::Context::default();
        let repainted = Arc::new(AtomicBool::new(false));
        let repainted_cb = Arc::clone(&repainted);
        ctx.set_request_repaint_callback(move |_| {
            repainted_cb.store(true, Ordering::Relaxed);
        });

        let mut prefetch = VideoPrefetch::default();
        let source = 42usize;
        prefetch.request_scrub(source, 3, &media, &ctx);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut received = None;
        while std::time::Instant::now() < deadline {
            if let Some(result) = prefetch.take_latest_scrub(source) {
                let done = result.0 == 3;
                received = Some(result);
                if done {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (decoded_frame, image) = received.expect("scrub worker should deliver frame");
        assert_eq!(decoded_frame, 3);
        let image = image.expect("decoded ColorImage");
        assert_eq!(image.size, [16, 16]);
        assert_eq!(image.pixels[0].r(), 40 + 3 * 50);
        assert!(
            repainted.load(Ordering::Relaxed),
            "scrub worker must request repaint on completion"
        );
    }
}
