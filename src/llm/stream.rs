//! Live screen-share frame buffer, zero-decode raw frame preparation,
//! zero-model pixel coordinate grid overlay, and fast local frame-diff gating.
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use image::{
    ExtendedColorType, GenericImageView, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use tokio::sync::watch;

use crate::{
    frame::{RawPixelFormat, VideoFrame},
    llm::client::PreparedImage,
};

const SIG_W: usize = 64;
const SIG_H: usize = 36;
const STREAM_JPEG_QUALITY: u8 = 78;

/// Compact 64x36 grayscale luminance signature for zero-model frame-difference gating (<0.2ms).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameSignature {
    luma: [u8; SIG_W * SIG_H],
}

impl FrameSignature {
    /// Compute a 64x36 luma signature directly from an `RgbImage`.
    pub fn from_rgb(img: &RgbImage) -> Self {
        let (w, h) = img.dimensions();
        let raw = img.as_raw();
        let mut luma = [0u8; SIG_W * SIG_H];
        if w == 0 || h == 0 {
            return Self { luma };
        }
        for sy in 0..SIG_H {
            let y = ((sy * h as usize) / SIG_H).min(h as usize - 1);
            let row = y * w as usize * 3;
            for sx in 0..SIG_W {
                let x = ((sx * w as usize) / SIG_W).min(w as usize - 1);
                let idx = row + x * 3;
                // Integer BT.601 luma approximation: (77R + 150G + 29B) >> 8.
                let y_val = ((u32::from(raw[idx]) * 77
                    + u32::from(raw[idx + 1]) * 150
                    + u32::from(raw[idx + 2]) * 29)
                    >> 8) as u8;
                luma[sy * SIG_W + sx] = y_val;
            }
        }
        Self { luma }
    }

    /// Mean absolute difference normalized into `[0.0, 1.0]`.
    pub fn diff_ratio(&self, other: &Self) -> f32 {
        let mut sum: u64 = 0;
        for (a, b) in self.luma.iter().zip(other.luma.iter()) {
            sum += u64::from(a.abs_diff(*b));
        }
        sum as f32 / (self.luma.len() as f32 * 255.0)
    }
}

/// Zero-model local change detector used to skip redundant LLM calls while the screen is static
/// (e.g. during auto-battler combat animations or idle screens).
#[derive(Clone, Debug, Default)]
pub struct FrameDiffDetector {
    last: Option<FrameSignature>,
}

impl FrameDiffDetector {
    pub fn new() -> Self {
        Self { last: None }
    }

    /// Measure difference from the last accepted frame without updating state.
    pub fn peek_diff(&self, current: &FrameSignature) -> f32 {
        match &self.last {
            Some(prev) => prev.diff_ratio(current),
            None => 1.0,
        }
    }

    /// Check whether `current` differs by at least `threshold` from the last committed frame.
    /// Commits `current` as the new baseline when it passes (or when `threshold <= 0.0`).
    pub fn check_and_update(&mut self, current: &FrameSignature, threshold: f32) -> (bool, f32) {
        let diff = self.peek_diff(current);
        if threshold <= 0.0 || self.last.is_none() || diff >= threshold {
            self.last = Some(current.clone());
            (true, diff)
        } else {
            (false, diff)
        }
    }

    /// Force-commit a signature as the new baseline (e.g. after sending a periodic keepalive frame).
    pub fn commit(&mut self, current: FrameSignature) {
        self.last = Some(current);
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// Prepared frame ready for either HTTP vision requests or real-time WebSocket streaming.
#[derive(Clone, Debug)]
pub struct PreparedStreamFrame {
    pub prepared: PreparedImage,
    pub signature: FrameSignature,
}

/// Dual privacy-masked frames produced from a single decoded source video frame:
/// - `annotated`: masked + optional coordinate grid & action markers (for primary vision LLM)
/// - `clean_jpeg`: masked **without** grid/markers (for dedicated Grounder localization)
#[derive(Clone, Debug)]
pub struct PreparedAgentFrames {
    pub annotated: PreparedStreamFrame,
    pub clean_jpeg: Vec<u8>,
}

const PRIVACY_MASK_FILL: [u8; 3] = [18, 22, 30];
const PRIVACY_MASK_BORDER: [u8; 3] = [240, 128, 32];
const PRIVACY_MASK_BORDER_PX: u32 = 2;

#[derive(Clone, Debug)]
struct LiveSlot {
    seq: u64,
    frame: VideoFrame,
    captured_at: Instant,
}

#[derive(Debug, Default)]
struct LiveBufferState {
    latest_seq: u64,
    slot: Option<LiveSlot>,
}

/// Thread-safe single-slot ring buffer fed continuously by `Session::frames()`.
/// Replaces per-step re-capture + JPEG re-decode with zero-copy frame sharing.
#[derive(Debug)]
pub struct LiveFrameBuffer {
    state: Mutex<LiveBufferState>,
    seq_tx: watch::Sender<u64>,
}

impl Default for LiveFrameBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveFrameBuffer {
    pub fn new() -> Self {
        let (seq_tx, _) = watch::channel(0u64);
        Self {
            state: Mutex::new(LiveBufferState::default()),
            seq_tx,
        }
    }

    /// Store the latest live frame pushed from `Session` without blocking the frame pump.
    pub fn push(&self, frame: VideoFrame) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.latest_seq.wrapping_add(1).max(1);
        guard.latest_seq = seq;
        guard.slot = Some(LiveSlot {
            seq,
            frame,
            captured_at: Instant::now(),
        });
        self.seq_tx.send_replace(seq);
        seq
    }

    /// Clear the cached frame (e.g. when capture stalls or display geometry changes) while
    /// keeping `latest_seq` monotonic so subsequent pushes never reset sequence numbers.
    pub fn invalidate(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.slot = None;
        self.seq_tx.send_replace(0);
    }

    /// Subscribe to frame sequence notifications.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.seq_tx.subscribe()
    }

    /// Snapshot the most recent frame (`Bytes` clone is O(1) refcount bump).
    pub fn latest(&self) -> Option<(u64, VideoFrame)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.slot.as_ref().map(|s| (s.seq, s.frame.clone()))
    }

    /// Snapshot the most recent frame only when captured within `max_age`.
    pub fn latest_fresh(&self, max_age: std::time::Duration) -> Option<(u64, VideoFrame)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .slot
            .as_ref()
            .filter(|s| s.captured_at.elapsed() <= max_age)
            .map(|s| (s.seq, s.frame.clone()))
    }

    /// Elapsed duration since the currently buffered frame was captured.
    pub fn last_captured_age(&self) -> Option<std::time::Duration> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.slot.as_ref().map(|s| s.captured_at.elapsed())
    }

    /// Wait until a frame newer than `last_seq` arrives or the timeout elapses, then return latest.
    pub async fn wait_next(
        &self,
        last_seq: u64,
        max_wait: std::time::Duration,
    ) -> Option<(u64, VideoFrame)> {
        if let Some((seq, frame)) = self.latest()
            && seq != last_seq
        {
            return Some((seq, frame));
        }
        let mut rx = self.subscribe();
        if let Some((seq, frame)) = self.latest()
            && seq != last_seq
        {
            return Some((seq, frame));
        }
        let _ = tokio::time::timeout(max_wait, rx.wait_for(|&s| s != 0 && s != last_seq)).await;
        self.latest()
    }

    /// Return the current frame immediately if fresh within `max_age`, otherwise wait for a newly
    /// pushed frame until `max_wait` elapses.
    pub async fn wait_fresh(
        &self,
        max_age: std::time::Duration,
        max_wait: std::time::Duration,
    ) -> Option<(u64, VideoFrame)> {
        if let Some(fresh) = self.latest_fresh(max_age) {
            return Some(fresh);
        }
        if max_wait.is_zero() {
            return None;
        }
        let mut rx = self.subscribe();
        drop(rx.borrow_and_update());
        if let Some(fresh) = self.latest_fresh(max_age) {
            return Some(fresh);
        }
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return self.latest_fresh(max_age);
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {
                    drop(rx.borrow_and_update());
                    if let Some(fresh) = self.latest_fresh(max_age) {
                        return Some(fresh);
                    }
                }
                Ok(Err(_)) | Err(_) => return self.latest_fresh(max_age),
            }
        }
    }
}

/// Recent pointer action rendered onto the next frame so vision models can visually verify
/// where the previous click or drag actually landed and self-correct pixel offsets immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionMarker {
    Click {
        x: u32,
        y: u32,
    },
    Drag {
        from_x: u32,
        from_y: u32,
        to_x: u32,
        to_y: u32,
    },
}

/// Extract physical-screen `ActionMarker`s from translated `computer.click` / `computer.drag` commands.
pub fn markers_from_commands(commands: &[serde_json::Value]) -> Vec<ActionMarker> {
    let mut out = Vec::new();
    for cmd in commands {
        match cmd["type"].as_str().unwrap_or_default() {
            "computer.click" => {
                if let (Some(x), Some(y)) = (cmd["x"].as_i64(), cmd["y"].as_i64())
                    && x >= 0
                    && y >= 0
                {
                    out.push(ActionMarker::Click {
                        x: x as u32,
                        y: y as u32,
                    });
                }
            }
            "computer.drag" => {
                let from = cmd.get("from");
                let to = cmd.get("to").unwrap_or(cmd);
                if let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
                    from.and_then(|f| f["x"].as_i64()),
                    from.and_then(|f| f["y"].as_i64()),
                    to["x"].as_i64(),
                    to["y"].as_i64(),
                ) && fx >= 0
                    && fy >= 0
                    && tx >= 0
                    && ty >= 0
                {
                    out.push(ActionMarker::Drag {
                        from_x: fx as u32,
                        from_y: fy as u32,
                        to_x: tx as u32,
                        to_y: ty as u32,
                    });
                }
            }
            _ => {}
        }
    }
    // Keep only the latest 4 markers so the frame never gets cluttered.
    if out.len() > 4 {
        out.drain(..out.len() - 4);
    }
    out
}

/// Mask sensitive rectangles `(x1, y1, x2, y2)` in-place with an opaque dark fill `(18, 22, 30)`
/// and a 2px amber privacy border. Coordinates are clamped safely to image bounds and never panic.
pub fn mask_sensitive_rects(img: &mut RgbImage, rects: &[(u32, u32, u32, u32)]) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || rects.is_empty() {
        return;
    }
    let raw = img.as_mut();
    let stride = w as usize * 3;
    for &(x1, y1, x2, y2) in rects {
        if x2 <= x1 || y2 <= y1 || x1 >= w || y1 >= h {
            continue;
        }
        let left = x1.min(w);
        let top = y1.min(h);
        let right = x2.min(w);
        let bottom = y2.min(h);
        if right <= left || bottom <= top {
            continue;
        }
        let max_x = right - 1;
        let max_y = bottom - 1;
        for y in top..bottom {
            let row_offset = y as usize * stride;
            let on_y_border =
                (y - top) < PRIVACY_MASK_BORDER_PX || (max_y - y) < PRIVACY_MASK_BORDER_PX;
            for x in left..right {
                let on_border = on_y_border
                    || (x - left) < PRIVACY_MASK_BORDER_PX
                    || (max_x - x) < PRIVACY_MASK_BORDER_PX;
                let color = if on_border {
                    PRIVACY_MASK_BORDER
                } else {
                    PRIVACY_MASK_FILL
                };
                let idx = row_offset + x as usize * 3;
                raw[idx] = color[0];
                raw[idx + 1] = color[1];
                raw[idx + 2] = color[2];
            }
        }
    }
}

fn scale_sensitive_rects_to_image(
    rects: &[(u32, u32, u32, u32)],
    scale_x: f64,
    scale_y: f64,
    img_w: u32,
    img_h: u32,
) -> Vec<(u32, u32, u32, u32)> {
    if rects.is_empty() || img_w == 0 || img_h == 0 {
        return Vec::new();
    }
    let sx = if scale_x.is_finite() && scale_x > 0.0 {
        scale_x
    } else {
        1.0
    };
    let sy = if scale_y.is_finite() && scale_y > 0.0 {
        scale_y
    } else {
        1.0
    };
    let mut out = Vec::with_capacity(rects.len());
    for &(x1, y1, x2, y2) in rects {
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        // Outward rounding (floor top-left, ceil bottom-right) ensures sensitive edge pixels
        // never leak when downscaling frames.
        let sx1 = ((f64::from(x1) / sx).floor().max(0.0) as u32).min(img_w);
        let sy1 = ((f64::from(y1) / sy).floor().max(0.0) as u32).min(img_h);
        let mut sx2 = ((f64::from(x2) / sx).ceil().max(0.0) as u32).min(img_w);
        let mut sy2 = ((f64::from(y2) / sy).ceil().max(0.0) as u32).min(img_h);
        if sx2 == sx1 && sx1 < img_w {
            sx2 = sx1 + 1;
        }
        if sy2 == sy1 && sy1 < img_h {
            sy2 = sy1 + 1;
        }
        if sx2 > sx1 && sy2 > sy1 {
            out.push((sx1, sy1, sx2, sy2));
        }
    }
    out
}

fn encode_rgb_jpeg(rgb: &RgbImage) -> Result<Vec<u8>> {
    let (w, h) = rgb.dimensions();
    let mut jpeg = Vec::with_capacity((w as usize * h as usize) / 6);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, STREAM_JPEG_QUALITY);
    encoder
        .encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
        .context("Failed to encode stream JPEG")?;
    Ok(jpeg)
}

/// Parameters controlling privacy masking, scaling, and visual overlays for [`prepare_video_frame_with_privacy`].
#[derive(Clone, Copy, Debug)]
pub struct FramePrepOptions<'a> {
    pub screen_w: u32,
    pub screen_h: u32,
    pub max_width: u32,
    pub draw_grid: bool,
    pub markers: &'a [ActionMarker],
    pub sensitive_rects: &'a [(u32, u32, u32, u32)],
}

/// Convert a live `VideoFrame` into dual privacy-masked frames using a [`FramePrepOptions`] bundle.
pub fn prepare_video_frame_with_options(
    frame: &VideoFrame,
    opts: FramePrepOptions<'_>,
) -> Result<PreparedAgentFrames> {
    let FramePrepOptions {
        screen_w,
        screen_h,
        max_width,
        draw_grid,
        markers,
        sensitive_rects,
    } = opts;
    let has_overlays = draw_grid || !markers.is_empty();
    let has_sensitive = sensitive_rects
        .iter()
        .any(|&(x1, y1, x2, y2)| x2 > x1 && y2 > y1);

    let mut rgb = match frame {
        VideoFrame::Raw {
            format: RawPixelFormat::Rgb24,
            width,
            height,
            data,
        } => RgbImage::from_raw(*width, *height, data.to_vec())
            .context("Invalid RGB24 frame dimensions")?,
        VideoFrame::Raw {
            format: RawPixelFormat::I420,
            width,
            height,
            data,
        } => i420_to_rgb(*width, *height, data)?,
        VideoFrame::Jpeg(bytes) => {
            ensure!(!bytes.is_empty(), "Empty screenshot JPEG");
            let img =
                image::load_from_memory(bytes).context("Failed to decode screenshot JPEG")?;
            let (orig_w, orig_h) = img.dimensions();
            ensure!(orig_w > 0 && orig_h > 0, "Invalid screenshot dimensions");
            let cap_w = max_width.max(320);
            if orig_w <= cap_w && !has_overlays && !has_sensitive {
                let rgb = img.to_rgb8();
                let signature = FrameSignature::from_rgb(&rgb);
                let target_w = if screen_w > 0 { screen_w } else { orig_w };
                let target_h = if screen_h > 0 { screen_h } else { orig_h };
                let jpeg = bytes.to_vec();
                return Ok(PreparedAgentFrames {
                    annotated: PreparedStreamFrame {
                        prepared: PreparedImage {
                            jpeg: jpeg.clone(),
                            sent_width: orig_w,
                            sent_height: orig_h,
                            scale_x: f64::from(target_w) / f64::from(orig_w),
                            scale_y: f64::from(target_h) / f64::from(orig_h),
                        },
                        signature,
                    },
                    clean_jpeg: jpeg,
                });
            }
            img.to_rgb8()
        }
    };

    let (orig_w, orig_h) = rgb.dimensions();
    ensure!(orig_w > 0 && orig_h > 0, "Invalid video frame dimensions");
    let target_screen_w = if screen_w > 0 { screen_w } else { orig_w };
    let target_screen_h = if screen_h > 0 { screen_h } else { orig_h };
    let cap_w = max_width.max(320);

    if orig_w > cap_w {
        let sent_w = cap_w;
        let sent_h = ((u64::from(orig_h) * u64::from(sent_w)) / u64::from(orig_w)).max(1) as u32;
        rgb = image::imageops::resize(&rgb, sent_w, sent_h, FilterType::Triangle);
    }

    let (sent_width, sent_height) = rgb.dimensions();
    let scale_x = f64::from(target_screen_w) / f64::from(sent_width);
    let scale_y = f64::from(target_screen_h) / f64::from(sent_height);

    // Mask sensitive regions immediately after resizing, before signature or any JPEG encoding.
    if has_sensitive {
        let scaled_rects = scale_sensitive_rects_to_image(
            sensitive_rects,
            scale_x,
            scale_y,
            sent_width,
            sent_height,
        );
        mask_sensitive_rects(&mut rgb, &scaled_rects);
    }

    // Compute signature before drawing overlays so static grid/markers never skew diff.
    let signature = FrameSignature::from_rgb(&rgb);
    let clean_jpeg = encode_rgb_jpeg(&rgb)?;

    let annotated_jpeg = if has_overlays {
        if draw_grid {
            overlay_coordinate_grid(&mut rgb);
        }
        if !markers.is_empty() {
            overlay_action_markers(&mut rgb, markers, scale_x, scale_y);
        }
        encode_rgb_jpeg(&rgb)?
    } else {
        clean_jpeg.clone()
    };

    Ok(PreparedAgentFrames {
        annotated: PreparedStreamFrame {
            prepared: PreparedImage {
                jpeg: annotated_jpeg,
                sent_width,
                sent_height,
                scale_x,
                scale_y,
            },
            signature,
        },
        clean_jpeg,
    })
}

/// Convert a live `VideoFrame` into dual privacy-masked frames:
/// 1. `clean_jpeg` (sensitive rects masked, no grid / no markers — for Grounder)
/// 2. `annotated` (sensitive rects masked + optional grid & markers — for primary vision LLM)
///
/// Sensitive rectangles are given in `(screen_w x screen_h)` coordinates and scaled onto the
/// output frame before computing `FrameSignature` or encoding either JPEG, guaranteeing neither
/// model ever sees unmasked password pixels.
pub fn prepare_video_frame_with_privacy(
    frame: &VideoFrame,
    screen_w: u32,
    screen_h: u32,
    max_width: u32,
    draw_grid: bool,
    markers: &[ActionMarker],
    sensitive_rects: &[(u32, u32, u32, u32)],
) -> Result<PreparedAgentFrames> {
    prepare_video_frame_with_options(
        frame,
        FramePrepOptions {
            screen_w,
            screen_h,
            max_width,
            draw_grid,
            markers,
            sensitive_rects,
        },
    )
}

/// Asynchronous wrapper around [`prepare_video_frame_with_options`] that offloads CPU-intensive
/// decoding, resizing, privacy masking, and JPEG encoding onto `tokio::task::spawn_blocking`.
pub async fn prepare_video_frame_with_privacy_async(
    frame: &VideoFrame,
    screen_w: u32,
    screen_h: u32,
    max_width: u32,
    draw_grid: bool,
    markers: &[ActionMarker],
    sensitive_rects: &[(u32, u32, u32, u32)],
) -> Result<PreparedAgentFrames> {
    let frame = frame.clone();
    let markers = markers.to_vec();
    let sensitive_rects = sensitive_rects.to_vec();
    tokio::task::spawn_blocking(move || {
        prepare_video_frame_with_options(
            &frame,
            FramePrepOptions {
                screen_w,
                screen_h,
                max_width,
                draw_grid,
                markers: &markers,
                sensitive_rects: &sensitive_rects,
            },
        )
    })
    .await
    .context("Privacy frame preparation task failed")?
}

/// Convert a live `VideoFrame` (raw RGB24/I420 or JPEG) into a scaled JPEG + luma signature,
/// optionally overlaying a lightweight pixel coordinate grid.
///
/// Raw frames bypass JPEG decoding entirely, cutting per-step CPU latency significantly.
pub fn prepare_video_frame_for_llm(
    frame: &VideoFrame,
    screen_w: u32,
    screen_h: u32,
    max_width: u32,
    draw_grid: bool,
) -> Result<PreparedStreamFrame> {
    prepare_video_frame_with_markers(frame, screen_w, screen_h, max_width, draw_grid, &[])
}

/// Variant of [`prepare_video_frame_for_llm`] that also renders optional [`ActionMarker`]s
/// (previous click crosshairs / drag vectors) onto the sent image *after* computing the clean
/// diff signature, enabling instant visual self-correction without skewing frame-diff detection.
pub fn prepare_video_frame_with_markers(
    frame: &VideoFrame,
    screen_w: u32,
    screen_h: u32,
    max_width: u32,
    draw_grid: bool,
    markers: &[ActionMarker],
) -> Result<PreparedStreamFrame> {
    let has_overlays = draw_grid || !markers.is_empty();
    let mut rgb = match frame {
        VideoFrame::Raw {
            format: RawPixelFormat::Rgb24,
            width,
            height,
            data,
        } => RgbImage::from_raw(*width, *height, data.to_vec())
            .context("Invalid RGB24 frame dimensions")?,
        VideoFrame::Raw {
            format: RawPixelFormat::I420,
            width,
            height,
            data,
        } => i420_to_rgb(*width, *height, data)?,
        VideoFrame::Jpeg(bytes) => {
            ensure!(!bytes.is_empty(), "Empty screenshot JPEG");
            let img =
                image::load_from_memory(bytes).context("Failed to decode screenshot JPEG")?;
            let (orig_w, orig_h) = img.dimensions();
            ensure!(orig_w > 0 && orig_h > 0, "Invalid screenshot dimensions");
            let cap_w = max_width.max(320);
            if orig_w <= cap_w && !has_overlays {
                let rgb = img.to_rgb8();
                let signature = FrameSignature::from_rgb(&rgb);
                let target_w = if screen_w > 0 { screen_w } else { orig_w };
                let target_h = if screen_h > 0 { screen_h } else { orig_h };
                return Ok(PreparedStreamFrame {
                    prepared: PreparedImage {
                        jpeg: bytes.to_vec(),
                        sent_width: orig_w,
                        sent_height: orig_h,
                        scale_x: f64::from(target_w) / f64::from(orig_w),
                        scale_y: f64::from(target_h) / f64::from(orig_h),
                    },
                    signature,
                });
            }
            img.to_rgb8()
        }
    };

    let (orig_w, orig_h) = rgb.dimensions();
    ensure!(orig_w > 0 && orig_h > 0, "Invalid video frame dimensions");
    let target_screen_w = if screen_w > 0 { screen_w } else { orig_w };
    let target_screen_h = if screen_h > 0 { screen_h } else { orig_h };
    let cap_w = max_width.max(320);

    if orig_w > cap_w {
        let sent_w = cap_w;
        let sent_h = ((u64::from(orig_h) * u64::from(sent_w)) / u64::from(orig_w)).max(1) as u32;
        rgb = image::imageops::resize(&rgb, sent_w, sent_h, FilterType::Triangle);
    }

    // Compute signature before drawing overlays so static grid/markers never skew diff.
    let signature = FrameSignature::from_rgb(&rgb);
    let (sent_width, sent_height) = rgb.dimensions();
    let scale_x = f64::from(target_screen_w) / f64::from(sent_width);
    let scale_y = f64::from(target_screen_h) / f64::from(sent_height);

    if draw_grid {
        overlay_coordinate_grid(&mut rgb);
    }
    if !markers.is_empty() {
        overlay_action_markers(&mut rgb, markers, scale_x, scale_y);
    }

    let jpeg = encode_rgb_jpeg(&rgb)?;

    Ok(PreparedStreamFrame {
        prepared: PreparedImage {
            jpeg,
            sent_width,
            sent_height,
            scale_x,
            scale_y,
        },
        signature,
    })
}

/// Draw crisp orange-red crosshairs (for clicks) and vector lines (for drags) on the sent frame
/// so the LLM can verify its own previous coordinates visually.
pub fn overlay_action_markers(
    rgb: &mut RgbImage,
    markers: &[ActionMarker],
    scale_x: f64,
    scale_y: f64,
) {
    let (w, h) = rgb.dimensions();
    if w < 16 || h < 16 {
        return;
    }
    let sx = if scale_x.is_finite() && scale_x > 0.0 { scale_x } else { 1.0 };
    let sy = if scale_y.is_finite() && scale_y > 0.0 { scale_y } else { 1.0 };
    let raw = rgb.as_mut();
    let red = [255u8, 64u8, 48u8];
    let yellow = [255u8, 220u8, 40u8];

    let map_pt = |px: u32, py: u32| -> (i32, i32) {
        let x = ((f64::from(px) / sx).round() as i32).clamp(0, w as i32 - 1);
        let y = ((f64::from(py) / sy).round() as i32).clamp(0, h as i32 - 1);
        (x, y)
    };

    for marker in markers {
        match *marker {
            ActionMarker::Click { x, y } => {
                let (cx, cy) = map_pt(x, y);
                draw_crosshair(raw, w, h, cx, cy, 12, red);
                draw_ring(raw, w, h, cx, cy, 9, yellow);
            }
            ActionMarker::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                let (x0, y0) = map_pt(from_x, from_y);
                let (x1, y1) = map_pt(to_x, to_y);
                draw_line(raw, w, h, (x0, y0), (x1, y1), yellow);
                draw_ring(raw, w, h, x0, y0, 7, yellow);
                draw_crosshair(raw, w, h, x1, y1, 11, red);
            }
        }
    }
}

fn draw_crosshair(raw: &mut [u8], w: u32, h: u32, cx: i32, cy: i32, r: i32, color: [u8; 3]) {
    for d in -r..=r {
        for thick in -1..=1 {
            let hx = cx + d;
            let hy = cy + thick;
            if hx >= 0 && hx < w as i32 && hy >= 0 && hy < h as i32 {
                blend_pixel(raw, w, hx as u32, hy as u32, color, 225);
            }
            let vx = cx + thick;
            let vy = cy + d;
            if vx >= 0 && vx < w as i32 && vy >= 0 && vy < h as i32 {
                blend_pixel(raw, w, vx as u32, vy as u32, color, 225);
            }
        }
    }
}

fn draw_ring(raw: &mut [u8], w: u32, h: u32, cx: i32, cy: i32, r: i32, color: [u8; 3]) {
    let r_min = (r - 1) * (r - 1);
    let r_max = (r + 1) * (r + 1);
    for dy in -r - 1..=r + 1 {
        for dx in -r - 1..=r + 1 {
            let dist2 = dx * dx + dy * dy;
            if dist2 >= r_min && dist2 <= r_max {
                let px = cx + dx;
                let py = cy + dy;
                if px >= 0 && px < w as i32 && py >= 0 && py < h as i32 {
                    blend_pixel(raw, w, px as u32, py as u32, color, 210);
                }
            }
        }
    }
}

fn draw_line(raw: &mut [u8], w: u32, h: u32, from: (i32, i32), to: (i32, i32), color: [u8; 3]) {
    let (x0, y0) = from;
    let (x1, y1) = to;
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let px = (x0 as f32 + (x1 - x0) as f32 * t).round() as i32;
        let py = (y0 as f32 + (y1 - y0) as f32 * t).round() as i32;
        for oy in -1..=1 {
            for ox in -1..=1 {
                let x = px + ox;
                let y = py + oy;
                if x >= 0 && x < w as i32 && y >= 0 && y < h as i32 {
                    blend_pixel(raw, w, x as u32, y as u32, color, 200);
                }
            }
        }
    }
}

/// Overlay a subtle semi-transparent pixel coordinate grid (every 100px) with top & left ruler
/// labels so any vision LLM can read exact `(x, y)` coordinates directly from game/canvas frames.
pub fn overlay_coordinate_grid(rgb: &mut RgbImage) {
    let (w, h) = rgb.dimensions();
    if w < 160 || h < 120 {
        return;
    }
    let step: u32 = if w >= 800 { 100 } else { 80 };
    let line_color = [0u8, 230u8, 255u8];
    let raw = rgb.as_mut();

    // Draw vertical grid lines.
    let mut x = step;
    while x < w {
        for y in 0..h {
            blend_pixel(raw, w, x, y, line_color, 72);
        }
        x += step;
    }

    // Draw horizontal grid lines.
    let mut y = step;
    while y < h {
        for px in 0..w {
            blend_pixel(raw, w, px, y, line_color, 72);
        }
        y += step;
    }

    // Draw crisp X labels along the top edge.
    let mut x = step;
    while x + 26 < w {
        draw_label_box(raw, w, h, x + 2, 2, &x.to_string());
        x += step;
    }

    // Draw crisp Y labels along the left edge.
    let mut y = step;
    while y + 12 < h {
        draw_label_box(raw, w, h, 2, y + 2, &y.to_string());
        y += step;
    }
}

#[inline]
fn blend_pixel(raw: &mut [u8], width: u32, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    let idx = (y as usize * width as usize + x as usize) * 3;
    let a = u16::from(alpha);
    let inv = 255 - a;
    raw[idx] = ((u16::from(raw[idx]) * inv + u16::from(color[0]) * a) / 255) as u8;
    raw[idx + 1] = ((u16::from(raw[idx + 1]) * inv + u16::from(color[1]) * a) / 255) as u8;
    raw[idx + 2] = ((u16::from(raw[idx + 2]) * inv + u16::from(color[2]) * a) / 255) as u8;
}

fn draw_label_box(raw: &mut [u8], width: u32, height: u32, x0: u32, y0: u32, digits: &str) {
    let chars = digits.len() as u32;
    let box_w = chars * 4 + 3;
    let box_h = 9;
    let x_end = (x0 + box_w).min(width);
    let y_end = (y0 + box_h).min(height);
    for y in y0..y_end {
        for x in x0..x_end {
            blend_pixel(raw, width, x, y, [10, 14, 20], 195);
        }
    }
    let mut cx = x0 + 2;
    for b in digits.bytes() {
        let glyph = digit_3x5(b);
        for (row_idx, row_bits) in glyph.iter().enumerate() {
            let py = y0 + 2 + row_idx as u32;
            if py >= height {
                continue;
            }
            for col in 0..3u32 {
                if (row_bits & (1 << (2 - col))) != 0 {
                    let px = cx + col;
                    if px < width {
                        blend_pixel(raw, width, px, py, [150, 245, 255], 245);
                    }
                }
            }
        }
        cx += 4;
    }
}

/// Compact 3x5 bitmap glyphs for ASCII digits `'0'..='9'`.
fn digit_3x5(b: u8) -> [u8; 5] {
    match b {
        b'0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        b'1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        b'2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        b'3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        b'4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        b'5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        b'6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        b'7' => [0b111, 0b001, 0b001, 0b010, 0b010],
        b'8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        b'9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        _ => [0; 5],
    }
}

fn i420_to_rgb(width: u32, height: u32, data: &[u8]) -> Result<RgbImage> {
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    let uv_w = w / 2;
    let uv_len = uv_w * (h / 2);
    ensure!(
        data.len() >= y_len + uv_len * 2,
        "I420 buffer too small for {width}x{height}"
    );
    let y_plane = &data[..y_len];
    let u_plane = &data[y_len..y_len + uv_len];
    let v_plane = &data[y_len + uv_len..y_len + uv_len * 2];

    let mut out = vec![0u8; y_len * 3];
    for row in 0..h {
        let uv_row = (row / 2) * uv_w;
        let y_row = row * w;
        for col in 0..w {
            let y = i32::from(y_plane[y_row + col]);
            let u = i32::from(u_plane[uv_row + col / 2]) - 128;
            let v = i32::from(v_plane[uv_row + col / 2]) - 128;
            let r = (y + ((359 * v) >> 8)).clamp(0, 255) as u8;
            let g = (y - ((88 * u + 183 * v) >> 8)).clamp(0, 255) as u8;
            let b = (y + ((454 * u) >> 8)).clamp(0, 255) as u8;
            let idx = (y_row + col) * 3;
            out[idx] = r;
            out[idx + 1] = g;
            out[idx + 2] = b;
        }
    }
    RgbImage::from_raw(width, height, out).context("Failed to construct RGB image from I420")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn raw_rgb24_frame_prepares_without_jpeg_decode_and_overlays_grid() {
        let img = RgbImage::from_pixel(1920, 1080, Rgb([30, 40, 50]));
        let frame = VideoFrame::from_rgb_image(img).unwrap();

        let plain = prepare_video_frame_for_llm(&frame, 1920, 1080, 960, false).unwrap();
        assert_eq!(plain.prepared.sent_width, 960);
        assert_eq!(plain.prepared.sent_height, 540);
        assert!((plain.prepared.scale_x - 2.0).abs() < 1e-6);
        assert!((plain.prepared.scale_y - 2.0).abs() < 1e-6);

        let gridded = prepare_video_frame_for_llm(&frame, 1920, 1080, 960, true).unwrap();
        assert_eq!(gridded.prepared.sent_width, 960);
        // Signature is computed before drawing grid so both match identically.
        assert_eq!(plain.signature.diff_ratio(&gridded.signature), 0.0);
        // Grid overlay changes the encoded JPEG bytes.
        assert_ne!(plain.prepared.jpeg, gridded.prepared.jpeg);
    }

    #[test]
    fn frame_diff_detector_gates_static_frames_and_passes_changes() {
        let img_a = RgbImage::from_pixel(320, 180, Rgb([20, 20, 20]));
        let img_b = RgbImage::from_pixel(320, 180, Rgb([21, 20, 20]));
        let img_c = RgbImage::from_pixel(320, 180, Rgb([200, 180, 160]));

        let sig_a = FrameSignature::from_rgb(&img_a);
        let sig_b = FrameSignature::from_rgb(&img_b);
        let sig_c = FrameSignature::from_rgb(&img_c);

        let mut det = FrameDiffDetector::new();
        assert!(det.check_and_update(&sig_a, 0.02).0);
        let (changed_b, diff_b) = det.check_and_update(&sig_b, 0.02);
        assert!(!changed_b, "tiny change should be gated: {diff_b}");
        let (changed_c, diff_c) = det.check_and_update(&sig_c, 0.02);
        assert!(changed_c && diff_c > 0.5, "large scene change must trigger");
    }

    #[test]
    fn action_markers_render_without_skewing_clean_diff_signature() {
        let img = RgbImage::from_pixel(640, 360, Rgb([25, 35, 45]));
        let frame = VideoFrame::from_rgb_image(img).unwrap();
        let markers = markers_from_commands(&[
            serde_json::json!({"type": "computer.click", "x": 320, "y": 180}),
            serde_json::json!({"type": "computer.drag", "from": {"x": 100, "y": 300}, "to": {"x": 400, "y": 200}}),
        ]);
        assert_eq!(markers.len(), 2);

        let clean = prepare_video_frame_for_llm(&frame, 640, 360, 640, false).unwrap();
        let marked =
            prepare_video_frame_with_markers(&frame, 640, 360, 640, false, &markers).unwrap();
        assert_eq!(clean.signature.diff_ratio(&marked.signature), 0.0);
        assert_ne!(clean.prepared.jpeg, marked.prepared.jpeg);
    }

    #[test]
    fn live_frame_buffer_tracks_latest_sequence() {
        let buf = LiveFrameBuffer::new();
        assert!(buf.latest().is_none());

        let f1 = VideoFrame::jpeg(vec![1, 2, 3]);
        let s1 = buf.push(f1.clone());
        assert_eq!(s1, 1);
        assert_eq!(buf.latest().unwrap().0, 1);

        let f2 = VideoFrame::jpeg(vec![4, 5, 6]);
        let s2 = buf.push(f2);
        assert_eq!(s2, 2);
        assert_eq!(buf.latest().unwrap().0, 2);
    }

    #[tokio::test]
    async fn live_frame_buffer_invalidate_clears_slot_and_preserves_monotonic_seq() {
        use std::sync::Arc;
        use std::time::Duration;

        let buf = Arc::new(LiveFrameBuffer::new());
        assert!(buf.last_captured_age().is_none());
        assert!(buf.latest_fresh(Duration::from_secs(1)).is_none());

        let s1 = buf.push(VideoFrame::jpeg(vec![1, 2, 3]));
        assert_eq!(s1, 1);
        assert!(buf.last_captured_age().is_some());

        let mut rx = buf.subscribe();
        drop(rx.borrow_and_update());

        buf.invalidate();
        assert!(buf.latest().is_none());
        assert!(buf.latest_fresh(Duration::from_secs(60)).is_none());
        assert!(buf.last_captured_age().is_none());
        assert!(rx.has_changed().unwrap());

        let s2 = buf.push(VideoFrame::jpeg(vec![4, 5, 6]));
        assert_eq!(s2, 2);
        assert_eq!(buf.latest().unwrap().0, 2);

        // `wait_next` must ignore the invalidate notification and wake on the next monotonic push.
        let producer = Arc::clone(&buf);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            producer.invalidate();
            tokio::time::sleep(Duration::from_millis(15)).await;
            producer.push(VideoFrame::jpeg(vec![7, 8, 9]))
        });
        let next = buf.wait_next(s2, Duration::from_millis(500)).await;
        let pushed_seq = task.await.unwrap();
        assert_eq!(pushed_seq, 3);
        assert_eq!(next.unwrap().0, 3);
    }

    #[test]
    fn live_frame_buffer_latest_fresh_and_last_captured_age_reject_stale_frames() {
        use std::time::Duration;

        let buf = LiveFrameBuffer::new();
        assert!(buf.last_captured_age().is_none());

        let seq = buf.push(VideoFrame::jpeg(vec![9, 9, 9]));
        assert_eq!(seq, 1);
        assert_eq!(buf.latest_fresh(Duration::from_secs(5)).unwrap().0, 1);
        assert!(buf.last_captured_age().unwrap() < Duration::from_secs(1));

        std::thread::sleep(Duration::from_millis(30));

        assert!(buf.last_captured_age().unwrap() >= Duration::from_millis(20));
        assert!(buf.latest_fresh(Duration::from_millis(5)).is_none());
        assert_eq!(buf.latest().unwrap().0, 1);
        assert_eq!(buf.latest_fresh(Duration::from_secs(5)).unwrap().0, 1);
    }

    #[tokio::test]
    async fn live_frame_buffer_wait_fresh_returns_fresh_waits_for_push_and_times_out() {
        use std::sync::Arc;
        use std::time::Duration;

        let buf = Arc::new(LiveFrameBuffer::new());
        // Empty buffer times out cleanly.
        assert!(
            buf.wait_fresh(Duration::from_secs(1), Duration::from_millis(20))
                .await
                .is_none()
        );

        // Fresh frame returns immediately without waiting.
        let s1 = buf.push(VideoFrame::jpeg(vec![10, 11]));
        assert_eq!(s1, 1);
        let immediate = buf
            .wait_fresh(Duration::from_secs(5), Duration::from_millis(200))
            .await;
        assert_eq!(immediate.unwrap().0, 1);

        // Age frame past `max_age`, verify `wait_fresh` ignores invalidate and wakes on a new frame.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let max_age = Duration::from_millis(50);
        assert!(buf.latest_fresh(max_age).is_none());
        assert!(buf.wait_fresh(max_age, Duration::ZERO).await.is_none());

        let producer = Arc::clone(&buf);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            producer.invalidate();
            tokio::time::sleep(Duration::from_millis(15)).await;
            producer.push(VideoFrame::jpeg(vec![12, 13]))
        });
        let waited = buf.wait_fresh(max_age, Duration::from_millis(500)).await;
        let s2 = task.await.unwrap();
        assert_eq!(s2, 2);
        assert_eq!(waited.unwrap().0, 2);

        // Stale frame with no producer update returns None after `max_wait`.
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(
            buf.wait_fresh(Duration::from_millis(40), Duration::from_millis(20))
                .await
                .is_none()
        );
    }

    #[test]
    fn mask_sensitive_rects_fills_mask_and_border_and_clamps_out_of_bounds() {
        let mut img = RgbImage::from_pixel(400, 300, Rgb([250, 250, 250]));
        mask_sensitive_rects(
            &mut img,
            &[
                (50, 40, 150, 100),   // 常规密码区
                (380, 280, 600, 500), // 越过右下角边界
                (100, 100, 100, 120), // 零宽无效矩形
                (200, 200, 150, 180), // 倒置无效矩形
                (900, 900, 950, 950), // 完全位于图外
            ],
        );

        // 密码区中心填充为遮罩色 (18, 22, 30)
        assert_eq!(img.get_pixel(100, 70).0, PRIVACY_MASK_FILL);
        // 2px 琥珀隐私边框
        assert_eq!(img.get_pixel(50, 40).0, PRIVACY_MASK_BORDER);
        assert_eq!(img.get_pixel(51, 41).0, PRIVACY_MASK_BORDER);
        assert_eq!(img.get_pixel(149, 99).0, PRIVACY_MASK_BORDER);
        // 非敏感区保持原像素
        assert_eq!(img.get_pixel(10, 10).0, [250, 250, 250]);
        // 越界矩形在图内的部分也被正确遮罩且不 panic
        assert_eq!(img.get_pixel(390, 290).0, PRIVACY_MASK_FILL);
        assert_eq!(img.get_pixel(399, 299).0, PRIVACY_MASK_BORDER);
    }

    #[test]
    fn prepare_video_frame_with_privacy_masks_both_annotated_and_clean_jpeg() {
        let img = RgbImage::from_pixel(1920, 1080, Rgb([245, 245, 245]));
        let frame = VideoFrame::from_rgb_image(img).unwrap();
        let markers = [ActionMarker::Click { x: 200, y: 200 }];
        // screen_w x screen_h = 1920x1080，缩放 2x 到 960x540 -> 图像内区域 (200..400, 150..250)
        let sensitive = [(400, 300, 800, 500)];

        let out = prepare_video_frame_with_privacy(
            &frame,
            1920,
            1080,
            960,
            true,
            &markers,
            &sensitive,
        )
        .unwrap();

        assert_eq!(out.annotated.prepared.sent_width, 960);
        assert_eq!(out.annotated.prepared.sent_height, 540);
        assert_ne!(
            out.annotated.prepared.jpeg, out.clean_jpeg,
            "annotated JPEG should include grid/markers while clean_jpeg omits them"
        );

        let decoded_annotated = image::load_from_memory(&out.annotated.prepared.jpeg)
            .unwrap()
            .to_rgb8();
        let decoded_clean = image::load_from_memory(&out.clean_jpeg).unwrap().to_rgb8();

        assert_eq!(decoded_annotated.dimensions(), (960, 540));
        assert_eq!(decoded_clean.dimensions(), (960, 540));

        // 主模型图与 Grounder 图在敏感区内部 (250, 175)（远离 100px 网格线）均必须被涂黑（容忍 JPEG 有损压缩偏差）
        let p_ann = decoded_annotated.get_pixel(250, 175).0;
        let p_clean = decoded_clean.get_pixel(250, 175).0;
        assert!(
            p_ann[0] < 45 && p_ann[1] < 45 && p_ann[2] < 55,
            "annotated masked pixel not dark: {p_ann:?}"
        );
        assert!(
            p_clean[0] < 45 && p_clean[1] < 45 && p_clean[2] < 55,
            "clean_jpeg masked pixel not dark: {p_clean:?}"
        );

        // clean_jpeg 中非敏感区域应保持原始高亮背景
        let p_bg = decoded_clean.get_pixel(50, 50).0;
        assert!(
            p_bg[0] > 220 && p_bg[1] > 220 && p_bg[2] > 220,
            "clean_jpeg background unexpectedly altered: {p_bg:?}"
        );
    }

    #[tokio::test]
    async fn prepare_video_frame_with_privacy_async_masks_jpeg_fastpath() {
        // 即使输入已经是满足 max_width 且无 overlay 的 JPEG，存在 sensitive_rects 时也必须重新解码涂黑。
        let img = RgbImage::from_pixel(640, 360, Rgb([240, 240, 240]));
        let raw_jpeg = encode_rgb_jpeg(&img).unwrap();
        let frame = VideoFrame::jpeg(raw_jpeg.clone());
        let sensitive = [(100, 80, 300, 180)];

        let out = prepare_video_frame_with_privacy_async(
            &frame,
            640,
            360,
            640,
            false,
            &[],
            &sensitive,
        )
        .await
        .unwrap();

        assert_ne!(out.clean_jpeg, raw_jpeg);
        let decoded = image::load_from_memory(&out.clean_jpeg).unwrap().to_rgb8();
        let p = decoded.get_pixel(200, 130).0;
        assert!(
            p[0] < 45 && p[1] < 45 && p[2] < 55,
            "async JPEG privacy mask failed: {p:?}"
        );
    }
}
