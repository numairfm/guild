use std::sync::atomic::{AtomicU64, Ordering};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageBuffer, Rgb, Rgba};

static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_frame_id() -> u64 {
    NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RawFrame {
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, DiffError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(DiffError::DimensionOverflow)?;
        if rgba.len() != expected {
            return Err(DiffError::BufferLengthMismatch {
                expected,
                actual: rgba.len(),
            });
        }
        Ok(Self {
            frame_id: next_frame_id(),
            width,
            height,
            rgba,
        })
    }

    pub fn solid_rgba(width: u32, height: u32, color: [u8; 4]) -> Self {
        let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for _ in 0..((width as usize) * (height as usize)) {
            rgba.extend_from_slice(&color);
        }
        Self {
            frame_id: next_frame_id(),
            width,
            height,
            rgba,
        }
    }
}

/// Screen-space bounds of a cropped native-resolution region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomContext {
    pub origin_x: u32,
    pub origin_y: u32,
    pub crop_width: u32,
    pub crop_height: u32,
}

/// Crops `frame` at native resolution, clamping to frame bounds and enforcing `min_size`.
pub fn crop_frame(
    frame: &RawFrame,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    min_size: u32,
) -> Result<(RawFrame, ZoomContext), DiffError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(DiffError::EmptyFrame);
    }
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(DiffError::DimensionOverflow)?;
    if frame.rgba.len() != expected {
        return Err(DiffError::BufferLengthMismatch {
            expected,
            actual: frame.rgba.len(),
        });
    }

    let clamp_span = |a: u32, b: u32, limit: u32| -> (u32, u32) {
        let mut lo = a.min(b).min(limit.saturating_sub(1));
        let mut hi = a.max(b).min(limit);
        if hi <= lo {
            hi = (lo + 1).min(limit);
        }
        let target_min = min_size.max(1).min(limit);
        let cur = hi - lo;
        if cur < target_min {
            let need = target_min - cur;
            let grow_left = need / 2;
            lo = lo.saturating_sub(grow_left);
            hi = (lo + target_min).min(limit);
            lo = hi.saturating_sub(target_min);
        }
        (lo, hi)
    };

    let (lx, hx) = clamp_span(x1, x2, frame.width);
    let (ly, hy) = clamp_span(y1, y2, frame.height);
    let crop_w = hx - lx;
    let crop_h = hy - ly;
    let mut out = Vec::with_capacity((crop_w as usize) * (crop_h as usize) * 4);
    let src_stride = (frame.width as usize) * 4;
    let row_bytes = (crop_w as usize) * 4;
    let x_off = (lx as usize) * 4;
    for row in ly..hy {
        let start = (row as usize) * src_stride + x_off;
        out.extend_from_slice(&frame.rgba[start..start + row_bytes]);
    }
    let cropped = RawFrame::from_rgba(crop_w, crop_h, out)?;
    let ctx = ZoomContext {
        origin_x: lx,
        origin_y: ly,
        crop_width: crop_w,
        crop_height: crop_h,
    };
    Ok((cropped, ctx))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiffConfig {
    pub sample_stride: usize,
    pub pixel_delta_threshold: u8,
    pub changed_ratio_threshold: f32,
}

impl Default for FrameDiffConfig {
    fn default() -> Self {
        Self {
            sample_stride: 4,
            pixel_delta_threshold: 8,
            changed_ratio_threshold: 0.0003,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DiffError {
    #[error("frame dimensions overflowed buffer size")]
    DimensionOverflow,
    #[error("RGBA buffer length mismatch: expected {expected}, got {actual}")]
    BufferLengthMismatch { expected: usize, actual: usize },
    #[error("frame dimensions must be non-zero")]
    EmptyFrame,
    #[error("JPEG encoding failed: {0}")]
    Encode(String),
}

fn validate_frame_rgba(frame: &RawFrame) -> Result<(), DiffError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(DiffError::EmptyFrame);
    }
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(DiffError::DimensionOverflow)?;
    if frame.rgba.len() != expected {
        return Err(DiffError::BufferLengthMismatch {
            expected,
            actual: frame.rgba.len(),
        });
    }
    Ok(())
}

/// Encodes a cropped region as JPEG, upscaling small crops up to `max_upscale`x
/// (capped by `max_width_px`) so tiny text and icons remain readable.
pub fn encode_crop_frame(
    frame: &RawFrame,
    max_width_px: u32,
    jpeg_quality: u8,
    max_upscale: u32,
) -> Result<EncodedFrame, DiffError> {
    validate_frame_rgba(frame)?;

    let max_dim = frame.width.max(frame.height);
    let upscale = if max_width_px > 0 && max_dim < max_width_px && max_upscale > 1 {
        let fit = (max_width_px as f64 / max_dim as f64).floor() as u32;
        fit.clamp(1, max_upscale)
    } else {
        1
    };

    if upscale <= 1 {
        return encode_frame(frame, max_width_px, jpeg_quality);
    }

    let target_w = frame.width.saturating_mul(upscale);
    let target_h = frame.height.saturating_mul(upscale);
    let rgba_img =
        ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(frame.width, frame.height, frame.rgba.clone())
            .ok_or(DiffError::DimensionOverflow)?;
    let resized = image::imageops::resize(&rgba_img, target_w, target_h, FilterType::CatmullRom);
    let mut rgb = Vec::with_capacity((target_w as usize) * (target_h as usize) * 3);
    for px in resized.pixels() {
        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
    }
    let rgb_img = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(target_w, target_h, rgb)
        .ok_or(DiffError::DimensionOverflow)?;

    let mut jpeg_bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, jpeg_quality.clamp(1, 100));
    encoder
        .encode(
            rgb_img.as_raw(),
            target_w,
            target_h,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|err| DiffError::Encode(err.to_string()))?;

    Ok(EncodedFrame {
        jpeg_bytes,
        width: target_w,
        height: target_h,
    })
}

pub fn encode_frame(
    frame: &RawFrame,
    max_width_px: u32,
    jpeg_quality: u8,
) -> Result<EncodedFrame, DiffError> {
    validate_frame_rgba(frame)?;

    let rgba_img: ImageBuffer<Rgba<u8>, _> =
        ImageBuffer::from_raw(frame.width, frame.height, frame.rgba.as_slice())
            .ok_or(DiffError::DimensionOverflow)?;

    let (target_w, target_h) = if max_width_px > 0 && frame.width > max_width_px {
        let scale = max_width_px as f64 / frame.width as f64;
        let h = ((frame.height as f64 * scale).round() as u32).max(1);
        (max_width_px, h)
    } else {
        (frame.width, frame.height)
    };

    let rgb_img: ImageBuffer<Rgb<u8>, Vec<u8>> = if (target_w, target_h) != (frame.width, frame.height) {
        let resized = image::imageops::resize(&rgba_img, target_w, target_h, FilterType::Triangle);
        let mut rgb = Vec::with_capacity((target_w as usize) * (target_h as usize) * 3);
        for px in resized.pixels() {
            rgb.extend_from_slice(&[px[0], px[1], px[2]]);
        }
        ImageBuffer::from_raw(target_w, target_h, rgb).ok_or(DiffError::DimensionOverflow)?
    } else {
        let mut rgb = Vec::with_capacity((frame.width as usize) * (frame.height as usize) * 3);
        for chunk in frame.rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[chunk[0], chunk[1], chunk[2]]);
        }
        ImageBuffer::from_raw(frame.width, frame.height, rgb).ok_or(DiffError::DimensionOverflow)?
    };

    let mut jpeg_bytes = Vec::new();
    let quality = jpeg_quality.clamp(1, 100);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
    encoder
        .encode(
            rgb_img.as_raw(),
            target_w,
            target_h,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|err| DiffError::Encode(err.to_string()))?;

    Ok(EncodedFrame {
        jpeg_bytes,
        width: target_w,
        height: target_h,
    })
}

/// Computes the fraction of sampled pixels that changed between `prev` and `next`
/// inside `rect` (frame pixel coordinates, clipped to frame bounds).
///
/// Uses `sample_stride = 1` automatically for small regions (`<= 1024` pixels) so
/// `changed_pct` stays accurate instead of sampling only 0 to 3 diagonal pixels.
/// Returns `0.0` when the clipped region is empty (never `NaN`), and `1.0` when
/// frames differ in dimensions or have invalid buffer lengths.
pub fn frame_diff_ratio_in_rect(
    prev: &RawFrame,
    next: &RawFrame,
    rect: crate::coords::RectPx,
    cfg: &FrameDiffConfig,
) -> f32 {
    if prev.width != next.width || prev.height != next.height {
        return 1.0;
    }
    if prev.width == 0 || prev.height == 0 {
        return 0.0;
    }
    let width = prev.width as usize;
    let height = prev.height as usize;
    let Some(expected_len) = width.checked_mul(height).and_then(|px| px.checked_mul(4)) else {
        return 1.0;
    };
    if prev.rgba.len() != expected_len || next.rgba.len() != expected_len {
        return 1.0;
    }
    if rect.width <= 0 || rect.height <= 0 {
        return 0.0;
    }
    let x0 = rect.x.max(0) as usize;
    let y0 = rect.y.max(0) as usize;
    let x1 = (rect.x.saturating_add(rect.width).max(0) as usize).min(width);
    let y1 = (rect.y.saturating_add(rect.height).max(0) as usize).min(height);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }

    let area = (x1 - x0).saturating_mul(y1 - y0);
    let stride = if area <= 1024 {
        1
    } else {
        cfg.sample_stride.max(1)
    };
    let mut sampled = 0usize;
    let mut changed = 0usize;

    for y in y0..y1 {
        let row_start = y * width;
        let offset = (y - y0) % stride;
        let mut x = x0 + offset;
        while x < x1 {
            let off = (row_start + x) * 4;
            let dr = prev.rgba[off].abs_diff(next.rgba[off]);
            let dg = prev.rgba[off + 1].abs_diff(next.rgba[off + 1]);
            let db = prev.rgba[off + 2].abs_diff(next.rgba[off + 2]);
            if dr.max(dg).max(db) > cfg.pixel_delta_threshold {
                changed += 1;
            }
            sampled += 1;
            x = match x.checked_add(stride) {
                Some(next) => next,
                None => break,
            };
        }
    }

    if sampled == 0 {
        0.0
    } else {
        changed as f32 / sampled as f32
    }
}

pub fn frame_diff_ratio(prev: &RawFrame, next: &RawFrame, cfg: &FrameDiffConfig) -> f32 {
    if prev.width > i32::MAX as u32 || prev.height > i32::MAX as u32 {
        return 1.0;
    }
    let full = crate::coords::RectPx {
        x: 0,
        y: 0,
        width: prev.width as i32,
        height: prev.height as i32,
    };
    frame_diff_ratio_in_rect(prev, next, full, cfg)
}

pub fn frames_changed(prev: &RawFrame, next: &RawFrame, cfg: &FrameDiffConfig) -> bool {
    frame_diff_ratio(prev, next, cfg) >= cfg.changed_ratio_threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_frame_stamps_monotonic_frame_id_and_crop_preserves_source_mapping() {
        let f1 = RawFrame::solid_rgba(200, 100, [10, 20, 30, 255]);
        let f2 = RawFrame::solid_rgba(200, 100, [40, 50, 60, 255]);
        assert!(f1.frame_id > 0);
        assert!(f2.frame_id > f1.frame_id);

        let (cropped, zctx) = crop_frame(&f2, 50, 20, 90, 60, 16).expect("crop frame");
        assert!(cropped.frame_id > f2.frame_id);
        assert_eq!((zctx.origin_x, zctx.origin_y), (50, 20));
        assert_eq!((zctx.crop_width, zctx.crop_height), (40, 40));

        // Tiny box expands to min_size and clamps cleanly to frame edge.
        let (clamped, z_edge) = crop_frame(&f2, 198, 99, 250, 150, 16).expect("clamp crop");
        assert_eq!((clamped.width, clamped.height), (16, 16));
        assert_eq!((z_edge.origin_x, z_edge.origin_y), (184, 84));
    }

    #[test]
    fn encode_frame_downscales_and_produces_jpeg_bytes() {
        let frame = RawFrame::solid_rgba(1920, 1080, [40, 120, 200, 255]);
        let encoded = encode_frame(&frame, 1280, 75).expect("encode frame");
        assert_eq!(encoded.width, 1280);
        assert_eq!(encoded.height, 720);
        // JPEG SOI marker.
        assert_eq!(&encoded.jpeg_bytes[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn encode_crop_frame_upscales_small_crop_and_caps_at_max_width() {
        let small = RawFrame::solid_rgba(200, 150, [20, 80, 160, 255]);
        let enc = encode_crop_frame(&small, 1280, 80, 3).expect("upscale crop");
        assert_eq!((enc.width, enc.height), (600, 450));
        assert_eq!(&enc.jpeg_bytes[..2], &[0xFF, 0xD8]);

        let med = RawFrame::solid_rgba(800, 600, [20, 80, 160, 255]);
        let enc_med = encode_crop_frame(&med, 1280, 80, 3).expect("no upscale");
        assert_eq!((enc_med.width, enc_med.height), (800, 600));
    }

    #[test]
    fn encode_frame_does_not_upscale_smaller_frame() {
        let frame = RawFrame::solid_rgba(640, 360, [10, 20, 30, 255]);
        let encoded = encode_frame(&frame, 1280, 75).expect("encode small frame");
        assert_eq!((encoded.width, encoded.height), (640, 360));
    }

    #[test]
    fn default_diff_config_detects_short_typing_and_ignores_blinking_caret() {
        let cfg = FrameDiffConfig::default();
        assert_eq!(cfg.sample_stride, 4);
        assert_eq!(cfg.changed_ratio_threshold, 0.0003);

        let base = RawFrame::solid_rgba(1920, 1080, [255, 255, 255, 255]);

        // Tiny blinking caret: 2x20 = 40 pixels (~0.0019% of 1080p).
        let mut with_caret = base.clone();
        for y in 66..86 {
            for x in 288..290 {
                let off = (y * 1920 + x) * 4;
                with_caret.rgba[off] = 0;
                with_caret.rgba[off + 1] = 0;
                with_caret.rgba[off + 2] = 0;
            }
        }
        assert!(frame_diff_ratio(&base, &with_caret, &cfg) < cfg.changed_ratio_threshold);
        assert!(!frames_changed(&base, &with_caret, &cfg));

        // Short phrase of typed text: ~1,000 changed pixels (~0.048% of 1080p) inside a 200x16 box.
        let mut with_text = base.clone();
        for y in 70..86 {
            for x in 220..420 {
                if (x + y) % 3 == 0 {
                    let off = (y * 1920 + x) * 4;
                    with_text.rgba[off] = 20;
                    with_text.rgba[off + 1] = 20;
                    with_text.rgba[off + 2] = 20;
                }
            }
        }
        assert!(frame_diff_ratio(&base, &with_text, &cfg) >= cfg.changed_ratio_threshold);
        assert!(frames_changed(&base, &with_text, &cfg));
    }

    #[test]
    fn frames_changed_detects_delta_and_ignores_tiny_noise() {
        let cfg = FrameDiffConfig {
            sample_stride: 4,
            pixel_delta_threshold: 8,
            changed_ratio_threshold: 0.05,
        };
        let base = RawFrame::solid_rgba(40, 40, [100, 100, 100, 255]);
        assert!(!frames_changed(&base, &base, &cfg));

        let subtle_noise = RawFrame::solid_rgba(40, 40, [104, 100, 96, 255]);
        assert!(!frames_changed(&base, &subtle_noise, &cfg));

        let mut changed = base.clone();
        // Mutate the top 20% of pixels cleanly above threshold.
        for off in (0..(changed.rgba.len() / 5)).step_by(4) {
            changed.rgba[off] = 220;
        }
        assert!(frames_changed(&base, &changed, &cfg));
    }

    #[test]
    fn frame_diff_ratio_detects_vertical_line_on_column_1_at_width_divisible_by_4() {
        let width = 16usize;
        let height = 16usize;
        let a = RawFrame {
            frame_id: 1,
            width: width as u32,
            height: height as u32,
            rgba: vec![0; width * height * 4],
        };
        let mut b = a.clone();
        b.frame_id = 2;
        for y in 0..height {
            let off = (y * width + 1) * 4;
            b.rgba[off] = 255;
            b.rgba[off + 1] = 255;
            b.rgba[off + 2] = 255;
            b.rgba[off + 3] = 255;
        }
        let cfg = FrameDiffConfig {
            sample_stride: 4,
            pixel_delta_threshold: 8,
            ..FrameDiffConfig::default()
        };
        assert!(
            frame_diff_ratio(&a, &b, &cfg) > 0.0,
            "column 1 must be sampled when width is divisible by sample_stride"
        );
    }

    #[test]
    fn frame_diff_ratio_handles_truncated_rgba_and_zero_dimensions_without_panic_or_nan() {
        let cfg = FrameDiffConfig::default();

        let trunc_a = RawFrame {
            frame_id: 1,
            width: 4,
            height: 4,
            rgba: vec![0; 16],
        };
        let trunc_b = trunc_a.clone();
        assert_eq!(frame_diff_ratio(&trunc_a, &trunc_b, &cfg), 1.0);

        let zero_w = RawFrame {
            frame_id: 1,
            width: 0,
            height: 4,
            rgba: vec![0; 4],
        };
        let r1 = frame_diff_ratio(&zero_w, &zero_w, &cfg);
        assert!(!r1.is_nan());
        assert_eq!(r1, 0.0);

        let zero_h = RawFrame {
            frame_id: 1,
            width: 4,
            height: 0,
            rgba: vec![0; 4],
        };
        let r2 = frame_diff_ratio(&zero_h, &zero_h, &cfg);
        assert!(!r2.is_nan());
        assert_eq!(r2, 0.0);

        let max_stride = FrameDiffConfig {
            sample_stride: usize::MAX,
            ..FrameDiffConfig::default()
        };
        let a = RawFrame::solid_rgba(4, 4, [0, 0, 0, 255]);
        assert_eq!(frame_diff_ratio(&a, &a, &max_stride), 0.0);
    }

    #[test]
    fn frame_diff_ratio_in_rect_isolates_region_uses_stride_one_on_small_rects_and_clips() {
        use crate::coords::RectPx;
        let cfg = FrameDiffConfig::default();
        let a = RawFrame::solid_rgba(200, 100, [10, 10, 10, 255]);
        let mut b = a.clone();
        let off = (10 * 200 + 10) * 4;
        b.rgba[off..off + 3].copy_from_slice(&[250, 250, 250]);

        let r_hit = frame_diff_ratio_in_rect(
            &a,
            &b,
            RectPx {
                x: 10,
                y: 10,
                width: 2,
                height: 2,
            },
            &cfg,
        );
        assert!((r_hit - 0.25).abs() < f32::EPSILON);

        let r_miss = frame_diff_ratio_in_rect(
            &a,
            &b,
            RectPx {
                x: 50,
                y: 50,
                width: 40,
                height: 40,
            },
            &cfg,
        );
        assert_eq!(r_miss, 0.0);

        let r_oob = frame_diff_ratio_in_rect(
            &a,
            &b,
            RectPx {
                x: 500,
                y: 500,
                width: 20,
                height: 20,
            },
            &cfg,
        );
        assert_eq!(r_oob, 0.0);
        let r_empty = frame_diff_ratio_in_rect(
            &a,
            &b,
            RectPx {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            },
            &cfg,
        );
        assert_eq!(r_empty, 0.0);
    }
}
