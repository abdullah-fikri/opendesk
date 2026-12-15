//! Host-side frame selection and encoding: decides per capture tick whether to send nothing, a legacy
//! full JPEG, a key frame or a dirty-region delta, and at which JPEG quality.

use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use crate::codec::JpegEncoder;
use crate::codec::delta::{build_atlas, key_header, pack_atlas};
use crate::codec::frame::{
    FLAG_IDR, FLAG_LOSSLESS, FrameHeader, KIND_DELTA, KIND_H264, LOSSLESS_PATCH, MoveRect, Patch, mixed_payload,
};
use crate::codec::h264::{EncoderTuning, GpuSource, GpuTexture, H264Encoder};
use crate::codec::lossless;

/// What `H264Encoder::encode` / `take_ready` return, with the backend's error dropped (any error means the same).
type H264Result = Result<Option<(Vec<u8>, bool)>, ()>;
use crate::diff::{BlockDiff, Rect, merge_blocks};

/// 32px blocks: small enough that a caret or glyph costs ~1 KB, large enough to keep the rect list short.
pub const BLOCK: i32 = 32;
/// Idle ticks at 60 FPS between keepalives (the old pipeline resent a full JPEG; deltas send a 20-byte header).
const KEEPALIVE_TICKS: u32 = 30;
/// Idle ticks at 60 FPS after motion before blurry (low-quality) regions are resent sharp.
const SETTLE_TICKS: u32 = 2;
/// Consecutive motion ticks before switching to H.264 (one big update is often just a window opening).
const H264_ENTER_STREAK: u32 = 3;
/// A JPEG delta this large counts as motion: several times the size of an H.264 frame at our bitrates.
const H264_MOTION_BYTES: usize = 12_000;
/// Consecutive light-change ticks in H.264 before going back to sharp JPEG regions (e.g. typing after a scroll).
const H264_EXIT_LIGHT: u32 = 20;

/// When H.264 is used (viewer advertised `video-h264`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Mode {
    /// Never use H.264.
    Off,
    /// Only during sustained heavy motion; text-like updates stay on sharp JPEG regions.
    Auto,
    /// Every changed frame (benchmarking); still ends motion with a sharp JPEG key frame.
    Always,
}

/// Whether an idle H.264 stream switches to H.264 on this tick. `Auto` waits for sustained motion; above
/// 60 FPS on a hardware encoder (`high_fps`) any change bigger than typing switches at once, because JPEG
/// regions cost too much CPU at that rate. Typing stays on sharp JPEG regions: entering H.264 costs an IDR
/// frame and leaving it a full JPEG key frame.
fn enters_h264(mode: H264Mode, high_fps: bool, changed: bool, light: bool, motion_streak: u32) -> bool {
    changed
        && match mode {
            H264Mode::Off => false,
            H264Mode::Always => true,
            H264Mode::Auto => motion_streak >= H264_ENTER_STREAK || (high_fps && !light),
        }
}

/// Typing-sized change: under ~3% of the blocks and not a heavy frame.
fn is_light(heavy: bool, dirty_blocks: usize, total_blocks: usize) -> bool {
    !heavy && dirty_blocks * 33 < total_blocks.max(1)
}

/// `ticks_at_60` idle ticks at `fps`, so settle and keepalive keep their wall-clock time above 60 FPS. At 60
/// and below the tick counts stay as they were.
fn scaled_ticks(ticks_at_60: u32, fps: u32) -> u32 {
    ticks_at_60 * fps.max(60) / 60
}

/// What the encoder sent for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SentKind {
    /// Nothing (the frame did not change).
    #[default]
    None,
    /// Full JPEG (viewer without `video-delta`).
    Legacy,
    /// Framed key frame.
    Key,
    /// Framed delta.
    Delta,
    /// H.264 access unit.
    H264,
}

/// Figures about the last encoded frame, for logs and benchmarks.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameStats {
    /// What was sent.
    pub kind: SentKind,
    /// Message size in bytes.
    pub bytes: usize,
    /// Encoding time in microseconds, including `convert_us`.
    pub encode_us: u64,
    /// Part of `encode_us` spent preparing pixels before any codec runs: applying the OS-reported moves and
    /// comparing blocks against the previous frame. Colour conversion inside the H.264 encoder counts as codec time.
    pub convert_us: u64,
    /// Changed 32 px blocks.
    pub dirty_blocks: usize,
    /// JPEG quality used.
    pub quality: u32,
}

/// One captured frame: top-down BGRX pixels plus optional OS-provided change information.
pub struct FrameInput<'a> {
    /// BGRX pixels of the captured frame.
    pub pixels: &'a [u32],
    /// Row stride in pixels.
    pub stride: usize,
    /// Regions the OS reports as changed (DXGI); None means "unknown, compare everything".
    pub dirty_hint: Option<&'a [Rect]>,
    /// Framebuffer moves the OS reports (DXGI), applied before dirty regions.
    pub moves: &'a [MoveRect],
}

/// Chooses and encodes what to send for each captured frame (see the module docs).
pub struct StreamEncoder {
    /// Frame width.
    pub width: i32,
    /// Frame height.
    pub height: i32,
    /// Viewer understands framed key/delta messages (`video-delta`).
    pub delta: bool,
    base_quality: u32,
    /// Extra quality reduction (0..=30) chosen from network backpressure.
    congestion_drop: u32,
    jpeg: JpegEncoder,
    diff: BlockDiff,
    /// Blocks last sent at reduced quality, resent sharp once motion settles.
    lowq: Vec<bool>,
    needs_key: bool,
    seq: u32,
    idle_ticks: u32,
    /// Statistics of the last encoded frame.
    pub last: FrameStats,
    h264_mode: H264Mode,
    h264: Option<H264Encoder>,
    /// Encoder being created on a helper thread (hardware MFT init can take a few hundred ms).
    h264_pending: Option<Receiver<Option<H264Encoder>>>,
    h264_failed: bool,
    in_h264: bool,
    /// Consecutive ticks with large changes (big JPEG deltas or heavy block counts).
    motion_streak: u32,
    light_streak: u32,
    congestion: f32,
    /// Name of the H.264 encoder in use, for logs.
    pub h264_name: Option<String>,
    /// The H.264 encoder picked up last was a hardware one (kept while it is rebuilt).
    h264_hw: bool,
    /// Frame rate the H.264 encoder is configured for (the capture loop's target).
    fps: u32,
    /// Above 60 FPS on a hardware encoder, `Auto` switches to H.264 for any non-typing change
    /// (`OPENDESK_H264_HIGH_FPS=0` keeps the 60 FPS rule).
    high_fps_policy: bool,
    /// Multiplies the H.264 target bitrate (the viewer's performance preset: 0.5, 1 or 2).
    bitrate_factor: f32,
    /// The viewer prefers H.264 during motion: on a hardware encoder `Auto` follows the high-frame-rate rule at
    /// any rate (see [`enters_h264`]).
    prefer_h264: bool,
    /// The viewer takes lossless text/UI tiles (`tile-lossless`).
    lossless: bool,
    /// Blocks the viewer has only as JPEG since the last key frame; with `lossless`, text/UI among them are
    /// resent pixel-exact once the screen is still (the refine pass).
    refine: Vec<bool>,
    /// Zero-copy H.264: the capture device the encoder reads textures from (see [`Self::set_gpu_source`]).
    gpu_source: Option<GpuSource>,
    /// This tick's desktop image on the GPU (see [`Self::set_gpu_frame`]).
    gpu_frame: Option<GpuTexture>,
    /// A frame without pixels needed them (a JPEG key frame ends H.264): see [`Self::take_want_pixels`].
    want_pixels: bool,
    /// Frames without pixels were encoded: the block comparison's reference is old.
    diff_stale: bool,
    /// Smoothed delta-encode time in microseconds, used to decide whether the hardware can keep scrolling sharp
    /// via `MoveRect` + lossless tiles within the live frame-rate budget instead of switching to 4:2:0 H.264.
    delta_encode_us: u64,
}

impl StreamEncoder {
    /// An encoder for `width` x `height` frames at `base_quality`; `delta` enables framed key/delta output.
    pub fn new(width: i32, height: i32, base_quality: u32, delta: bool) -> Self {
        let diff = BlockDiff::new(width, height, BLOCK);
        let blocks = diff.grid_w * diff.grid_h;
        Self {
            width,
            height,
            delta,
            base_quality,
            congestion_drop: 0,
            jpeg: JpegEncoder::new(base_quality),
            diff,
            lowq: vec![false; blocks],
            needs_key: true,
            seq: 0,
            idle_ticks: 0,
            last: FrameStats::default(),
            h264_mode: H264Mode::Off,
            h264: None,
            h264_pending: None,
            h264_failed: false,
            in_h264: false,
            motion_streak: 0,
            light_streak: 0,
            congestion: 0.0,
            h264_name: None,
            h264_hw: false,
            fps: 60,
            high_fps_policy: std::env::var("OPENDESK_H264_HIGH_FPS").map(|v| v != "0").unwrap_or(true),
            bitrate_factor: 1.0,
            prefer_h264: false,
            lossless: false,
            refine: vec![false; blocks],
            gpu_source: None,
            gpu_frame: None,
            want_pixels: false,
            diff_stale: false,
            delta_encode_us: 0,
        }
    }

    /// Zero-copy H.264 from `source` (the capture device; native size only). The encoder is rebuilt to read
    /// textures given with [`Self::set_gpu_frame`]; without a hardware encoder that takes them, the ordinary
    /// encoder is used. None returns to system-memory frames.
    pub fn set_gpu_source(&mut self, source: Option<GpuSource>) {
        let had = self.gpu_source.is_some();
        self.gpu_source = source;
        if had || self.gpu_source.is_some() {
            self.rebuild_h264();
        }
    }

    /// The desktop image of the coming `encode` on the GPU (with a GPU source).
    pub fn set_gpu_frame(&mut self, frame: Option<GpuTexture>) {
        self.gpu_frame = frame;
    }

    /// True while frames need not reach system memory: H.264 runs on the zero-copy encoder. The capturer can
    /// then skip its readback and pass `encode` a frame with empty `pixels` (dirty rectangles still set).
    pub fn gpu_frames_only(&self) -> bool {
        self.in_h264 && !self.needs_key && self.gpu_frame.is_some() && self.h264.as_ref().is_some_and(|e| e.is_gpu())
    }

    /// True once after a frame without pixels needed them: read the frame back and call
    /// [`Self::encode_with_pixels`] in the same tick.
    pub fn take_want_pixels(&mut self) -> bool {
        std::mem::take(&mut self.want_pixels)
    }

    /// Finishes a tick whose frame needed pixels: a sharp key frame from the full image.
    pub fn encode_with_pixels(&mut self, f: &FrameInput) -> Option<Vec<u8>> {
        let t0 = Instant::now();
        self.diff.reset();
        let _ = self.diff.diff(f.pixels, f.stride, None);
        self.diff_stale = false;
        self.idle_ticks = 0;
        let out = self.send_key(f, false);
        self.last.encode_us += t0.elapsed().as_micros() as u64;
        self.last.bytes = out.as_ref().map_or(0, |b| b.len());
        out
    }

    /// Changed blocks according to the OS's dirty rectangles (frames without pixels): (changed, total).
    fn hinted_blocks(&self, hint: Option<&[Rect]>) -> (usize, usize) {
        let (gw, gh) = (self.diff.grid_w, self.diff.grid_h);
        let total = (gw * gh).max(1);
        let Some(rects) = hint else { return (total, total) };
        let mut grid = vec![false; gw * gh];
        for r in rects {
            let (x0, y0) = ((r.x.max(0) / BLOCK) as usize, (r.y.max(0) / BLOCK) as usize);
            let x1 = (((r.x + r.width).min(self.width) + BLOCK - 1) / BLOCK) as usize;
            let y1 = (((r.y + r.height).min(self.height) + BLOCK - 1) / BLOCK) as usize;
            for y in y0..y1.min(gh) {
                grid[y * gw + x0.min(gw)..y * gw + x1.min(gw)].fill(true);
            }
        }
        (grid.iter().filter(|&&b| b).count(), total)
    }

    /// Allows H.264 for motion. Needs delta framing and even dimensions (NV12).
    pub fn set_h264(&mut self, mode: H264Mode) {
        self.h264_mode = if self.delta && self.width % 2 == 0 && self.height % 2 == 0 { mode } else { H264Mode::Off };
        if self.h264_mode != H264Mode::Off && self.h264.is_none() && self.h264_pending.is_none() && !self.h264_failed {
            // Prepare the encoder off the capture thread so the first motion burst does not stall.
            let (tx, rx) = mpsc::channel();
            let (w, h, fps, bps) = (self.width as u32, self.height as u32, self.fps, self.h264_bitrate());
            let tuning = EncoderTuning::for_preset(fps, self.bitrate_factor);
            let allow_hw = std::env::var("OPENDESK_H264_HW").map(|v| v != "0").unwrap_or(true);
            let gpu = self.gpu_source.clone().filter(|_| allow_hw);
            std::thread::spawn(move || {
                let zero_copy = gpu.and_then(|g| g.encoder_tuned(w, h, fps, bps, tuning));
                let _ = tx.send(zero_copy.or_else(|| H264Encoder::new_tuned(w, h, fps, bps, allow_hw, tuning).ok()));
            });
            self.h264_pending = Some(rx);
        }
    }

    /// Blocks until the background H.264 encoder is ready (or failed). For tests and benchmarks.
    pub fn wait_h264_ready(&mut self) -> bool {
        if let Some(rx) = self.h264_pending.take() {
            match rx.recv() {
                Ok(Some(e)) => {
                    self.h264_name = Some(e.name.clone());
                    self.h264_hw = e.hardware;
                    self.h264 = Some(e);
                }
                _ => self.h264_failed = true,
            }
        }
        self.h264.is_some()
    }

    /// Picks up the encoder prepared by `set_h264` once it is ready.
    fn poll_h264(&mut self) {
        if let Some(rx) = &self.h264_pending {
            match rx.try_recv() {
                Ok(Some(e)) => {
                    self.h264_name = Some(e.name.clone());
                    self.h264_hw = e.hardware;
                    self.h264 = Some(e);
                    self.h264_pending = None;
                }
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.h264_failed = true;
                    self.h264_pending = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    /// CBR target: ~2 bits per pixel per second at 60 FPS (3.7 Mbps at 1728x1080), scaled by sqrt(fps / 60)
    /// (consecutive frames differ less at higher rates) and by the preset's factor, and lowered under congestion.
    fn h264_bitrate(&self) -> u32 {
        let base = (self.width as f64 * self.height as f64 * 2.0).clamp(1_500_000.0, 24_000_000.0);
        let rate = (self.fps as f64 / 60.0).sqrt();
        let drop = if self.bitrate_factor >= 2.0 { 0.55 } else { 0.70 };
        (base * rate * self.bitrate_factor as f64 * (1.0 - drop * self.congestion as f64)).round() as u32
    }

    /// The viewer's performance preset: `bitrate_factor` scales the H.264 target and encoder tuning,
    /// `prefer_h264` lets motion switch to H.264 early on a hardware encoder.
    pub fn set_preset(&mut self, bitrate_factor: f32, prefer_h264: bool) {
        let next = bitrate_factor.clamp(0.25, 4.0);
        let old_tuning = EncoderTuning::for_preset(self.fps, self.bitrate_factor);
        let new_tuning = EncoderTuning::for_preset(self.fps, next);
        self.bitrate_factor = next;
        self.prefer_h264 = prefer_h264;
        if old_tuning != new_tuning && (self.h264.is_some() || self.h264_pending.is_some()) {
            self.rebuild_h264();
        }
    }

    /// True when the frame is a scroll covered mostly by OS `MoveRect` copies and hardware delta encoding fits
    /// comfortably inside the live frame-rate budget (at any refresh rate, 60..240 Hz). Keeping these frames on
    /// Delta + `MoveRect` + lossless tiles avoids unnecessary 4:2:0 H.264 blur while scrolling text or UI.
    fn is_scroll_sharp(&self, f: &FrameInput, n_dirty: usize, total: usize) -> bool {
        if f.moves.is_empty() || n_dirty * 100 >= total.max(1) * 35 {
            return false;
        }
        let budget_us = 1_000_000u64 / u64::from(self.fps.max(1));
        self.delta_encode_us <= budget_us * 40 / 100
    }

    /// True while H.264 runs on a hardware encoder (also while that encoder is being rebuilt).
    pub fn h264_hardware(&self) -> bool {
        self.h264_hw && !self.h264_failed
    }

    /// True while `Auto` follows the high-frame-rate rule (see [`enters_h264`]).
    fn high_fps(&self) -> bool {
        self.high_fps_policy && self.fps > 60 && self.h264_hardware()
    }

    /// True while motion enters H.264 at once: the high-frame-rate rule, or a viewer that prefers H.264 on a
    /// hardware encoder (a software encoder would cost more CPU than the JPEG regions it replaces).
    /// `OPENDESK_H264_HIGH_FPS=0` turns both off.
    fn eager_h264(&self) -> bool {
        self.high_fps() || (self.high_fps_policy && self.prefer_h264 && self.h264_hardware())
    }

    /// Sends text and UI blocks pixel-exact (`tile-lossless` viewers only; `OPENDESK_LOSSLESS_TILES=0` turns it
    /// off).
    pub fn set_lossless(&mut self, on: bool) {
        self.lossless = on && std::env::var("OPENDESK_LOSSLESS_TILES").map_or(true, |v| v != "0");
    }

    /// Frame rate of the capture loop; a change rebuilds the H.264 encoder for the new rate.
    pub fn set_fps(&mut self, fps: u32) {
        if fps != self.fps {
            self.fps = fps;
            self.rebuild_h264();
        }
    }

    /// Drops the H.264 encoder and prepares a new one for the current size and rate.
    fn rebuild_h264(&mut self) {
        self.h264 = None;
        self.h264_pending = None;
        self.in_h264 = false;
        self.set_h264(self.h264_mode);
    }

    /// New capture geometry or quality (monitor / resolution switch): restart with a key frame.
    pub fn reconfigure(&mut self, width: i32, height: i32, base_quality: u32) {
        if width != self.width || height != self.height {
            self.width = width;
            self.height = height;
            self.diff = BlockDiff::new(width, height, BLOCK);
            self.lowq = vec![false; self.diff.grid_w * self.diff.grid_h];
            self.refine = vec![false; self.lowq.len()];
            // The encoder is bound to the old size.
            self.rebuild_h264();
        }
        self.base_quality = base_quality;
        self.request_key();
    }

    /// Next tick sends a full frame (viewer lost a delta, desktop switched, new session).
    pub fn request_key(&mut self) {
        self.needs_key = true;
        self.diff.reset();
    }

    /// 0 = link keeps up, 1 = fully congested. Lowers JPEG quality like AnyDesk's adaptive quality.
    pub fn set_congestion(&mut self, level: f32) {
        self.congestion = level.clamp(0.0, 1.0);
        self.congestion_drop = (self.congestion * 30.0) as u32;
    }

    fn quality(&self, heavy: bool) -> u32 {
        let q = self.base_quality.saturating_sub(self.congestion_drop);
        if heavy { q.saturating_sub(18).max(40) } else { q.max(40) }
    }

    /// Processes one captured frame. Returns the message to send, if any.
    pub fn encode(&mut self, f: &FrameInput) -> Option<Vec<u8>> {
        if f.pixels.is_empty() {
            return self.encode_gpu_only(f);
        }
        let t0 = Instant::now();
        self.last = FrameStats::default();
        if self.delta {
            for m in f.moves {
                self.diff.apply_move(
                    m.src_x as i32,
                    m.src_y as i32,
                    m.dst_x as i32,
                    m.dst_y as i32,
                    m.w as i32,
                    m.h as i32,
                );
            }
        }
        let force_key = self.needs_key;
        let whole = force_key || std::mem::take(&mut self.diff_stale);
        let dirty = self.diff.diff(f.pixels, f.stride, if whole { None } else { f.dirty_hint });
        let total = dirty.len().max(1);
        let n_dirty = dirty.iter().filter(|&&d| d).count();
        self.last.convert_us = t0.elapsed().as_micros() as u64;
        let changed = n_dirty > 0 || (self.delta && !f.moves.is_empty());
        let heavy = n_dirty * 4 > total;
        self.last.dirty_blocks = n_dirty;

        let out = if !self.delta {
            self.encode_legacy(f, changed, heavy)
        } else if let Some(out) =
            self.encode_h264_path(f, changed, heavy, force_key, self.is_scroll_sharp(f, n_dirty, total))
        {
            out
        } else if force_key {
            self.needs_key = false;
            self.idle_ticks = 0;
            self.send_key(f, false)
        } else if changed {
            self.idle_ticks = 0;
            if n_dirty * 2 > total {
                // Mostly changed: one plain JPEG beats an atlas of almost everything.
                self.send_key(f, heavy)
            } else {
                let q = self.quality(heavy);
                let blurry = q < self.quality(false);
                for (lq, &d) in self.lowq.iter_mut().zip(&dirty) {
                    if d {
                        *lq = blurry;
                    }
                }
                self.send_delta(f, &dirty, q)
            }
        } else {
            self.idle_ticks += 1;
            let n_low = self.lowq.iter().filter(|&&d| d).count();
            let settled = self.idle_ticks >= scaled_ticks(SETTLE_TICKS, self.fps);
            if n_low > 0 && settled {
                if n_low * 2 > total {
                    self.send_key(f, false)
                } else {
                    let blocks = std::mem::replace(&mut self.lowq, vec![false; total]);
                    let q = self.quality(false);
                    self.send_delta(f, &blocks, q)
                }
            } else if settled && self.refine.iter().any(|&r| r) {
                // Refine pass: text and UI the viewer has only as JPEG become pixel-exact; photos stay JPEG.
                let blocks = std::mem::replace(&mut self.refine, vec![false; total]);
                let (_, flat) = self.split_flat(f, &blocks);
                if flat.iter().any(|&b| b) { self.send_delta(f, &flat, self.quality(false)) } else { None }
            } else if self.idle_ticks >= scaled_ticks(KEEPALIVE_TICKS, self.fps) {
                self.idle_ticks = 0;
                self.send_delta(f, &[], self.base_quality)
            } else {
                None
            }
        };
        self.finish_tick(t0, out, changed, heavy)
    }

    /// Stats and the motion streak after a tick.
    fn finish_tick(&mut self, t0: Instant, out: Option<Vec<u8>>, changed: bool, heavy: bool) -> Option<Vec<u8>> {
        self.last.encode_us = t0.elapsed().as_micros() as u64;
        self.last.bytes = out.as_ref().map_or(0, |b| b.len());
        if self.last.kind == SentKind::Delta {
            self.delta_encode_us = if self.delta_encode_us == 0 {
                self.last.encode_us
            } else {
                (self.delta_encode_us * 3 + self.last.encode_us) / 4
            };
        }
        let motion = heavy || (self.last.kind == SentKind::Delta && self.last.bytes > H264_MOTION_BYTES);
        self.motion_streak = if motion {
            self.motion_streak + 1
        } else if changed {
            self.motion_streak
        } else {
            0
        };
        out
    }

    /// A frame that exists only on the GPU (see [`Self::gpu_frames_only`]): H.264 goes on from the OS's dirty
    /// rectangles; anything that needs pixels sets `want_pixels`.
    fn encode_gpu_only(&mut self, f: &FrameInput) -> Option<Vec<u8>> {
        let t0 = Instant::now();
        self.last = FrameStats::default();
        self.diff_stale = true;
        let (n_dirty, total) = self.hinted_blocks(f.dirty_hint);
        self.last.convert_us = t0.elapsed().as_micros() as u64;
        self.last.dirty_blocks = n_dirty;
        let changed = n_dirty > 0 || !f.moves.is_empty();
        let heavy = n_dirty * 4 > total;
        let out = match self.encode_h264_path(f, changed, heavy, self.needs_key, false) {
            Some(out) => out,
            None => {
                self.want_pixels = true;
                None
            }
        };
        self.finish_tick(t0, out, changed, heavy)
    }

    /// H.264 state machine. Returns None when the JPEG paths should handle this tick.
    fn encode_h264_path(
        &mut self,
        f: &FrameInput,
        changed: bool,
        heavy: bool,
        force_key: bool,
        scroll_sharp: bool,
    ) -> Option<Option<Vec<u8>>> {
        if self.h264_mode == H264Mode::Off || self.h264_failed {
            return None;
        }
        self.poll_h264();
        let light = is_light(heavy, self.last.dirty_blocks, self.lowq.len()) || scroll_sharp;
        if !self.in_h264 {
            let enter =
                !scroll_sharp && enters_h264(self.h264_mode, self.eager_h264(), changed, light, self.motion_streak);
            // Until the encoder is ready, motion keeps going out as JPEG deltas.
            let enc = self.h264.as_mut().filter(|_| enter)?;
            enc.discard_pending();
            enc.force_keyframe();
            self.in_h264 = true;
            self.light_streak = 0;
            self.needs_key = false;
            self.idle_ticks = 0;
            return Some(self.send_h264(f));
        }
        if !changed {
            self.idle_ticks += 1;
            // Motion over: one sharp JPEG key frame replaces the H.264 picture, then regions as usual.
            if self.idle_ticks >= scaled_ticks(SETTLE_TICKS, self.fps) {
                self.in_h264 = false;
                return Some(self.send_key(f, false));
            }
            // Pipelined: the burst's last frame finishes while the screen is still.
            let ready = self.h264.as_mut().map(|e| e.take_ready().map_err(drop));
            return Some(ready.and_then(|r| self.h264_out(f, r)));
        }
        self.idle_ticks = 0;
        // Typing-sized changes are better served by sharp JPEG regions.
        self.light_streak = if light { self.light_streak + 1 } else { 0 };
        if self.h264_mode == H264Mode::Auto && self.light_streak >= H264_EXIT_LIGHT {
            self.in_h264 = false;
            return Some(self.send_key(f, false));
        }
        if force_key {
            self.needs_key = false;
            if let Some(e) = self.h264.as_mut() {
                e.force_keyframe();
            }
        }
        Some(self.send_h264(f))
    }

    fn send_h264(&mut self, f: &FrameInput) -> Option<Vec<u8>> {
        let (target, pipelined) = (self.h264_bitrate(), self.high_fps());
        let enc = self.h264.as_mut()?;
        if (enc.bitrate() as f64 - target as f64).abs() > target as f64 * 0.1 {
            enc.set_bitrate(target);
        }
        enc.set_pipelined(pipelined);
        let result = if enc.is_gpu() {
            // Zero-copy: the texture straight from the capturer; a missing one is a broken pipeline.
            match &self.gpu_frame {
                Some(tex) => enc.encode_texture(tex).map_err(drop),
                None => Err(()),
            }
        } else if f.pixels.is_empty() {
            Err(())
        } else {
            enc.encode(f.pixels, f.stride).map_err(drop)
        };
        self.h264_out(f, result)
    }

    /// Frames an access unit from the encoder; an encoder error falls back to JPEG for good.
    fn h264_out(&mut self, f: &FrameInput, result: H264Result) -> Option<Vec<u8>> {
        match result {
            Ok(Some((au, idr))) => {
                self.seq = self.seq.wrapping_add(1);
                self.last.kind = SentKind::H264;
                let header = FrameHeader {
                    kind: KIND_H264,
                    flags: if idr { FLAG_IDR } else { 0 },
                    seq: self.seq,
                    width: self.width as u16,
                    height: self.height as u16,
                    moves: Vec::new(),
                    patches: Vec::new(),
                };
                // Whatever the viewer shows now is H.264 quality; the settle key frame restores sharpness.
                self.lowq.fill(true);
                Some(header.encode(&au))
            }
            Ok(None) => None,
            Err(_) => {
                // Broken encoder (device lost, driver reset): stay on JPEG for the rest of the session.
                self.h264 = None;
                self.h264_failed = true;
                self.in_h264 = false;
                self.send_key(f, false)
            }
        }
    }

    /// The original pipeline: the whole frame as one JPEG whenever anything changed, a sharp refresh after
    /// motion settles, and a full keepalive every 30 idle ticks.
    fn encode_legacy(&mut self, f: &FrameInput, changed: bool, heavy: bool) -> Option<Vec<u8>> {
        let any_low = self.lowq.first().copied().unwrap_or(false);
        let settle = !changed && any_low && self.idle_ticks == SETTLE_TICKS;
        if !(changed || settle || self.idle_ticks >= KEEPALIVE_TICKS || self.needs_key) {
            self.idle_ticks += 1;
            return None;
        }
        self.needs_key = false;
        if changed || self.idle_ticks >= KEEPALIVE_TICKS {
            self.idle_ticks = 0;
        } else {
            self.idle_ticks += 1;
        }
        let q = self.quality(heavy);
        let blurry = q < self.quality(false);
        if let Some(first) = self.lowq.first_mut() {
            *first = blurry;
        }
        self.jpeg.set_quality(q);
        self.last.kind = SentKind::Legacy;
        self.last.quality = q;
        self.jpeg.encode_bgra(f.pixels, self.width, self.height, f.stride)
    }

    fn send_key(&mut self, f: &FrameInput, heavy: bool) -> Option<Vec<u8>> {
        if f.pixels.is_empty() {
            self.want_pixels = true;
            return None;
        }
        let q = self.quality(heavy);
        self.jpeg.set_quality(q);
        let jpeg = self.jpeg.encode_bgra(f.pixels, self.width, self.height, f.stride)?;
        self.needs_key = false;
        let blurry = q < self.quality(false);
        self.lowq.fill(blurry);
        self.refine.fill(self.lossless && self.delta);
        self.seq = self.seq.wrapping_add(1);
        self.last.kind = SentKind::Key;
        self.last.quality = q;
        Some(key_header(self.seq, self.width, self.height).encode(&jpeg))
    }

    fn send_delta(&mut self, f: &FrameInput, blocks: &[bool], q: u32) -> Option<Vec<u8>> {
        if f.pixels.is_empty() {
            self.want_pixels = true;
            return None;
        }
        // At full quality, text and UI blocks go pixel-exact; reduced quality (motion, congestion) stays JPEG.
        let (blocks, flat) = if self.lossless && self.delta && q >= self.quality(false) {
            self.split_flat(f, blocks)
        } else {
            (blocks.to_vec(), Vec::new())
        };
        let full = q >= self.quality(false);
        for (r, (&j, &l)) in self.refine.iter_mut().zip(blocks.iter().zip(flat.iter())) {
            // A block resent at full quality is final (exact, or a photo); a blurry one waits for `lowq` first.
            if l || (j && full) {
                *r = false;
            }
        }
        let rects = merge_blocks(&blocks, self.diff.grid_w, BLOCK, self.width, self.height);
        let (aw, ah, mut patches) = pack_atlas(&rects, self.width);
        let mut payload = if patches.is_empty() {
            Vec::new()
        } else {
            let atlas = build_atlas(f.pixels, f.stride, &patches, aw, ah);
            self.jpeg.set_quality(q);
            match self.jpeg.encode_bgra(&atlas, aw, ah, aw as usize) {
                Some(j) => j,
                None => {
                    // The viewer would miss these regions; resend everything next tick instead.
                    self.request_key();
                    return None;
                }
            }
        };
        let mut flags = 0;
        if flat.iter().any(|&b| b) {
            let rects = merge_blocks(&flat, self.diff.grid_w, BLOCK, self.width, self.height);
            let (lw, lh, lpatches) = pack_atlas(&rects, self.width);
            if lw as u16 >= LOSSLESS_PATCH {
                self.request_key();
                return None;
            }
            let atlas = build_atlas(f.pixels, f.stride, &lpatches, lw, lh);
            payload = mixed_payload(&payload, &lossless::encode(&atlas, lw as usize, lh as usize));
            patches.extend(lpatches.into_iter().map(|p| Patch { atlas_x: p.atlas_x | LOSSLESS_PATCH, ..p }));
            flags = FLAG_LOSSLESS;
        }
        self.seq = self.seq.wrapping_add(1);
        self.last.kind = SentKind::Delta;
        self.last.quality = q;
        let header = FrameHeader {
            kind: KIND_DELTA,
            flags,
            seq: self.seq,
            width: self.width as u16,
            height: self.height as u16,
            moves: if self.delta { f.moves.to_vec() } else { Vec::new() },
            patches,
        };
        Some(header.encode(&payload))
    }

    /// Splits `blocks` into `(JPEG blocks, lossless blocks)`: a block with few colours (text, UI) goes lossless.
    fn split_flat(&self, f: &FrameInput, blocks: &[bool]) -> (Vec<bool>, Vec<bool>) {
        let (gw, b) = (self.diff.grid_w, BLOCK as usize);
        let (w, h) = (self.width as usize, self.height as usize);
        let mut jpeg = blocks.to_vec();
        let mut flat = vec![false; blocks.len()];
        for (i, _) in blocks.iter().enumerate().filter(|(_, d)| **d) {
            let (x, y) = ((i % gw) * b, (i / gw) * b);
            if x < w && y < h && lossless::is_flat(f.pixels, f.stride, x, y, b.min(w - x), b.min(h - y)) {
                jpeg[i] = false;
                flat[i] = true;
            }
        }
        (jpeg, flat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_time_is_part_of_the_encode_time() {
        let mut enc = StreamEncoder::new(64, 64, 80, true);
        let pixels = vec![0x00FF_8040u32; 64 * 64];
        let frame = FrameInput { pixels: &pixels, stride: 64, dirty_hint: None, moves: &[] };
        assert!(enc.encode(&frame).is_some(), "the first frame is a key frame");
        assert!(enc.last.convert_us <= enc.last.encode_us);
    }

    #[test]
    fn h264_bitrate_scales_with_sqrt_of_fps() {
        let mut enc = StreamEncoder::new(1728, 1080, 80, true);
        assert_eq!(enc.h264_bitrate(), 3_732_480, "60 FPS keeps the old target");
        enc.set_fps(240);
        assert_eq!(enc.h264_bitrate(), 7_464_960);
        enc.set_congestion(1.0);
        assert_eq!(enc.h264_bitrate(), 2_239_488);
    }

    #[test]
    fn preset_scales_the_bitrate_and_congestion_still_lowers_it() {
        let mut enc = StreamEncoder::new(1728, 1080, 80, true);
        enc.set_preset(0.5, false);
        assert_eq!(enc.h264_bitrate(), 1_866_240);
        enc.set_preset(2.0, true);
        assert_eq!(enc.h264_bitrate(), 7_464_960);
        enc.set_congestion(1.0);
        assert_eq!(enc.h264_bitrate(), 3_359_232);
    }

    #[test]
    fn encoder_tuning_scales_vbv_dynamically_with_fps() {
        assert_eq!(EncoderTuning::for_preset(60, 3.0), EncoderTuning { quality_vs_speed: 67, vbv_frames: 6 });
        assert_eq!(EncoderTuning::for_preset(144, 3.0), EncoderTuning { quality_vs_speed: 67, vbv_frames: 14 });
        assert_eq!(EncoderTuning::for_preset(240, 3.0), EncoderTuning { quality_vs_speed: 67, vbv_frames: 20 });
        assert_eq!(EncoderTuning::for_preset(120, 1.0), EncoderTuning { quality_vs_speed: 50, vbv_frames: 9 });
        assert_eq!(EncoderTuning::for_preset(60, 0.5), EncoderTuning { quality_vs_speed: 33, vbv_frames: 3 });
    }

    #[test]
    fn scroll_sharp_respects_dynamic_frame_budget() {
        let mut enc = StreamEncoder::new(1920, 1080, 85, true);
        let mv = [MoveRect { src_x: 0, src_y: 40, dst_x: 0, dst_y: 0, w: 1920, h: 1040 }];
        let frame = FrameInput { pixels: &[], stride: 1920, dirty_hint: None, moves: &mv };
        // At 144 Hz (6944 us budget, 40% = 2777 us): fast delta stays sharp, slow delta falls back to H.264.
        enc.fps = 144;
        enc.delta_encode_us = 1500;
        assert!(enc.is_scroll_sharp(&frame, 100, 2000));
        enc.delta_encode_us = 4000;
        assert!(!enc.is_scroll_sharp(&frame, 100, 2000));
    }

    #[test]
    fn preferring_h264_needs_a_hardware_encoder() {
        let mut enc = StreamEncoder::new(64, 64, 80, true);
        enc.high_fps_policy = true;
        enc.set_preset(2.0, true);
        assert!(!enc.eager_h264(), "software encoder: the 60 FPS rule stays");
        enc.h264_hw = true;
        assert!(enc.eager_h264(), "hardware encoder at 60 FPS");
        enc.set_preset(1.0, false);
        assert!(!enc.eager_h264());
        enc.high_fps_policy = false;
        enc.set_preset(2.0, true);
        assert!(!enc.eager_h264(), "OPENDESK_H264_HIGH_FPS=0 turns it off too");
    }

    #[test]
    fn high_fps_enters_h264_on_any_change_but_typing() {
        use H264Mode::*;
        // 60 FPS rule: sustained motion only.
        assert!(!enters_h264(Auto, false, true, false, 1));
        assert!(enters_h264(Auto, false, true, false, H264_ENTER_STREAK));
        // Above 60 on hardware: the first non-typing change, but never typing or an unchanged frame.
        assert!(enters_h264(Auto, true, true, false, 0));
        assert!(!enters_h264(Auto, true, true, true, 0));
        assert!(!enters_h264(Auto, true, false, false, 9));
        // Off and Always keep their meaning.
        assert!(!enters_h264(Off, true, true, false, 9));
        assert!(enters_h264(Always, false, true, true, 0));
        assert!(is_light(false, 10, 1000) && !is_light(false, 40, 1000) && !is_light(true, 1, 1000));
    }

    #[test]
    fn idle_ticks_keep_their_time_above_60_fps() {
        assert_eq!((scaled_ticks(SETTLE_TICKS, 30), scaled_ticks(SETTLE_TICKS, 60)), (2, 2));
        assert_eq!((scaled_ticks(SETTLE_TICKS, 144), scaled_ticks(KEEPALIVE_TICKS, 144)), (4, 72));
        assert_eq!(scaled_ticks(KEEPALIVE_TICKS, 240), 120);
    }

    #[test]
    fn high_fps_rule_needs_a_hardware_encoder_above_60() {
        let mut enc = StreamEncoder::new(64, 64, 80, true);
        enc.high_fps_policy = true;
        enc.set_fps(144);
        assert!(!enc.high_fps(), "no hardware encoder yet");
        enc.h264_hw = true;
        assert!(enc.high_fps());
        enc.fps = 60;
        assert!(!enc.high_fps());
    }
}
