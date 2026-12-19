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

#[derive(Clone, Debug)]
struct LiveSlot {
    seq: u64,
    frame: VideoFrame,
    #[allow(dead_code)]
    captured_at: Instant,
}

/// Thread-safe single-slot ring buffer fed continuously by `Session::frames()`.
/// Replaces per-step re-capture + JPEG re-decode with zero-copy frame sharing.
#[derive(Debug)]
pub struct LiveFrameBuffer {
    slot: Mutex<Option<LiveSlot>>,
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
            slot: Mutex::new(None),
            seq_tx,
        }
    }

    /// Store the latest live frame pushed from `Session` without blocking the frame pump.
    pub fn push(&self, frame: VideoFrame) -> u64 {
        let next_seq = {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            let seq = guard.as_ref().map_or(1, |s| s.seq.wrapping_add(1).max(1));
            *guard = Some(LiveSlot {
                seq,
                frame,
                captured_at: Instant::now(),
            });
            seq
        };
        self.seq_tx.send_replace(next_seq);
        next_seq
    }

    /// Subscribe to frame sequence notifications.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.seq_tx.subscribe()
    }

    /// Snapshot the most recent frame (`Bytes` clone is O(1) refcount bump).
    pub fn latest(&self) -> Option<(u64, VideoFrame)> {
        let guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|s| (s.seq, s.frame.clone()))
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
        let _ = tokio::time::timeout(max_wait, rx.wait_for(|&s| s != 0 && s != last_seq)).await;
        self.latest()
    }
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
            if orig_w <= cap_w && !draw_grid {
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

    // Compute signature before drawing coordinate grid so static grid lines don't skew diff.
    let signature = FrameSignature::from_rgb(&rgb);

    if draw_grid {
        overlay_coordinate_grid(&mut rgb);
    }

    let (sent_width, sent_height) = rgb.dimensions();
    let mut jpeg = Vec::with_capacity((sent_width as usize * sent_height as usize) / 6);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, STREAM_JPEG_QUALITY);
    encoder
        .encode(
            rgb.as_raw(),
            sent_width,
            sent_height,
            ExtendedColorType::Rgb8,
        )
        .context("Failed to encode stream JPEG")?;

    Ok(PreparedStreamFrame {
        prepared: PreparedImage {
            jpeg,
            sent_width,
            sent_height,
            scale_x: f64::from(target_screen_w) / f64::from(sent_width),
            scale_y: f64::from(target_screen_h) / f64::from(sent_height),
        },
        signature,
    })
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
}
