//! Fast thumbnail frame-difference detection for Smart FPS scheduling.

use crate::error::CaptureError;
use crate::pipeline::RawFrame;
use crate::types::FrameFormat;

/// Uniform thumbnail width sampled from raw frames.
pub const THUMBNAIL_WIDTH: usize = 64;
/// Uniform thumbnail height sampled from raw frames.
pub const THUMBNAIL_HEIGHT: usize = 36;

/// Compact luminance thumbnail sampled directly from a raw screen frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameThumbnail {
    pub width: usize,
    pub height: usize,
    pub luma: Vec<u8>,
}

impl FrameThumbnail {
    /// Sample a `64x36` luminance grid directly from `frame.data` without
    /// copying or resizing the full frame.
    pub fn from_raw_frame(frame: &RawFrame) -> Result<Self, CaptureError> {
        if frame.width == 0 || frame.height == 0 {
            return Err(CaptureError::InvalidArgument(format!(
                "raw frame dimensions must be non-zero, got {}x{}",
                frame.width, frame.height
            )));
        }
        let bgr = match frame.format {
            FrameFormat::Bgra8 => true,
            FrameFormat::Rgba8 => false,
            other => {
                return Err(CaptureError::InvalidArgument(format!(
                    "thumbnail sampling requires Bgra8 or Rgba8, got {other:?}"
                )))
            }
        };
        let width = usize::try_from(frame.width)
            .map_err(|_| CaptureError::InvalidArgument("frame width exceeds usize".to_owned()))?;
        let height = usize::try_from(frame.height)
            .map_err(|_| CaptureError::InvalidArgument("frame height exceeds usize".to_owned()))?;
        let row_bytes = width.checked_mul(4).ok_or_else(|| {
            CaptureError::InvalidArgument("frame row byte size overflow".to_owned())
        })?;
        if frame.stride_bytes < row_bytes {
            return Err(CaptureError::InvalidArgument(format!(
                "stride_bytes {} is smaller than row size {row_bytes}",
                frame.stride_bytes
            )));
        }
        let min_bytes = frame.stride_bytes.checked_mul(height).ok_or_else(|| {
            CaptureError::InvalidArgument("frame buffer size overflow".to_owned())
        })?;
        if frame.data.len() < min_bytes {
            return Err(CaptureError::InvalidArgument(format!(
                "frame buffer too small: {} bytes < required {min_bytes}",
                frame.data.len()
            )));
        }

        let mut luma = Vec::with_capacity(THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT);
        for ty in 0..THUMBNAIL_HEIGHT {
            let sy = (ty * height) / THUMBNAIL_HEIGHT;
            let row_offset = sy * frame.stride_bytes;
            for tx in 0..THUMBNAIL_WIDTH {
                let sx = (tx * width) / THUMBNAIL_WIDTH;
                let index = row_offset + sx * 4;
                let (r, g, b) = if bgr {
                    (
                        frame.data[index + 2],
                        frame.data[index + 1],
                        frame.data[index],
                    )
                } else {
                    (
                        frame.data[index],
                        frame.data[index + 1],
                        frame.data[index + 2],
                    )
                };
                let value = ((u32::from(r) * 77) + (u32::from(g) * 150) + (u32::from(b) * 29)) >> 8;
                luma.push(value as u8);
            }
        }
        Ok(Self {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            luma,
        })
    }
}

/// Thresholds controlling frame-difference classification.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiffConfig {
    pub pixel_delta_threshold: u8,
    pub changed_ratio_threshold: f64,
}

impl Default for FrameDiffConfig {
    fn default() -> Self {
        Self {
            pixel_delta_threshold: 12,
            changed_ratio_threshold: 0.015,
        }
    }
}

/// Result of comparing two thumbnails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiffResult {
    pub changed_ratio: f64,
    pub changed_pixels: usize,
    pub mean_abs_diff: f64,
    pub is_changed: bool,
}

/// Compare two same-sized thumbnails and classify whether the frame changed.
pub fn compute_frame_diff(
    prev: &FrameThumbnail,
    curr: &FrameThumbnail,
    config: FrameDiffConfig,
) -> Result<FrameDiffResult, CaptureError> {
    if prev.width == 0 || prev.height == 0 || prev.width != curr.width || prev.height != curr.height
    {
        return Err(CaptureError::InvalidArgument(format!(
            "thumbnail dimensions mismatch: {}x{} vs {}x{}",
            prev.width, prev.height, curr.width, curr.height
        )));
    }
    let expected = prev
        .width
        .checked_mul(prev.height)
        .ok_or_else(|| CaptureError::InvalidArgument("thumbnail dimensions overflow".to_owned()))?;
    if prev.luma.len() != expected || curr.luma.len() != expected {
        return Err(CaptureError::InvalidArgument(format!(
            "thumbnail luma length mismatch: expected {expected}, got {} and {}",
            prev.luma.len(),
            curr.luma.len()
        )));
    }
    let mut changed_total = 0usize;
    let mut abs_sum = 0u64;
    for (left, right) in prev.luma.iter().zip(curr.luma.iter()) {
        let diff = left.abs_diff(*right);
        abs_sum += u64::from(diff);
        if diff >= config.pixel_delta_threshold {
            changed_total += 1;
        }
    }
    let count = expected as f64;
    let changed_ratio = changed_total as f64 / count;
    let mean_abs_diff = abs_sum as f64 / count;
    Ok(FrameDiffResult {
        changed_ratio,
        changed_pixels: changed_total,
        mean_abs_diff,
        is_changed: changed_ratio >= config.changed_ratio_threshold,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MonitorBounds;
    use std::time::Instant;

    fn bounds() -> MonitorBounds {
        MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 100,
            height: 100,
        }
    }

    fn solid_frame(
        width: u32,
        height: u32,
        format: FrameFormat,
        stride_bytes: usize,
        bgra: [u8; 3],
    ) -> RawFrame {
        let mut data = vec![0u8; stride_bytes * height as usize];
        let row_bytes = width as usize * 4;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let index = y * stride_bytes + x * 4;
                if format == FrameFormat::Bgra8 {
                    data[index] = bgra[0];
                    data[index + 1] = bgra[1];
                    data[index + 2] = bgra[2];
                } else {
                    data[index] = bgra[2];
                    data[index + 1] = bgra[1];
                    data[index + 2] = bgra[0];
                }
                data[index + 3] = 255;
            }
            // Fill padding bytes with a distinct value to prove stride handling.
            for byte in &mut data[y * stride_bytes + row_bytes..(y + 1) * stride_bytes] {
                *byte = 0xAA;
            }
        }
        RawFrame {
            bounds: bounds(),
            width,
            height,
            stride_bytes,
            format,
            captured_at_ms: 0,
            data,
        }
    }

    #[test]
    fn samples_bgra_and_rgba_with_padded_stride() {
        let bgra = solid_frame(32, 18, FrameFormat::Bgra8, 32 * 4 + 16, [10, 20, 30]);
        let rgba = solid_frame(32, 18, FrameFormat::Rgba8, 32 * 4 + 12, [10, 20, 30]);
        let bgra_thumb = FrameThumbnail::from_raw_frame(&bgra).expect("bgra thumb");
        let rgba_thumb = FrameThumbnail::from_raw_frame(&rgba).expect("rgba thumb");
        assert_eq!(bgra_thumb.width, THUMBNAIL_WIDTH);
        assert_eq!(bgra_thumb.height, THUMBNAIL_HEIGHT);
        assert_eq!(bgra_thumb.luma.len(), THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT);
        assert_eq!(bgra_thumb.luma, rgba_thumb.luma);
        let expected = ((30u32 * 77 + 20 * 150 + 10 * 29) >> 8) as u8;
        assert!(bgra_thumb.luma.iter().all(|value| *value == expected));
    }

    #[test]
    fn rejects_invalid_frame_inputs() {
        let mut zero_width = solid_frame(8, 8, FrameFormat::Bgra8, 32, [0, 0, 0]);
        zero_width.width = 0;
        assert!(FrameThumbnail::from_raw_frame(&zero_width).is_err());

        let jpeg = RawFrame {
            bounds: bounds(),
            width: 8,
            height: 8,
            stride_bytes: 32,
            format: FrameFormat::Jpeg,
            captured_at_ms: 0,
            data: vec![0; 32 * 8],
        };
        assert!(FrameThumbnail::from_raw_frame(&jpeg).is_err());

        let mut bad_stride = solid_frame(8, 8, FrameFormat::Bgra8, 32, [0, 0, 0]);
        bad_stride.stride_bytes = 16;
        assert!(FrameThumbnail::from_raw_frame(&bad_stride).is_err());

        let mut short_data = solid_frame(8, 8, FrameFormat::Rgba8, 32, [0, 0, 0]);
        short_data.data.truncate(32 * 7);
        assert!(FrameThumbnail::from_raw_frame(&short_data).is_err());
    }

    #[test]
    fn identical_frames_have_zero_difference() {
        let frame = solid_frame(64, 36, FrameFormat::Bgra8, 64 * 4, [20, 40, 60]);
        let thumb = FrameThumbnail::from_raw_frame(&frame).expect("thumb");
        let result = compute_frame_diff(&thumb, &thumb, FrameDiffConfig::default()).expect("diff");
        assert_eq!(result.changed_ratio, 0.0);
        assert_eq!(result.mean_abs_diff, 0.0);
        assert!(!result.is_changed);
    }

    #[test]
    fn local_region_change_triggers_change() {
        let mut frame = solid_frame(128, 72, FrameFormat::Bgra8, 128 * 4, [10, 10, 10]);
        let before = FrameThumbnail::from_raw_frame(&frame).expect("before thumb");
        for y in 20..60 {
            for x in 30..90 {
                let index = y * frame.stride_bytes + x * 4;
                frame.data[index] = 240;
                frame.data[index + 1] = 240;
                frame.data[index + 2] = 240;
            }
        }
        let after = FrameThumbnail::from_raw_frame(&frame).expect("after thumb");
        let result = compute_frame_diff(&before, &after, FrameDiffConfig::default()).expect("diff");
        assert!(result.changed_ratio > 0.0);
        assert!(result.changed_pixels > 0);
        assert!(result.is_changed);
    }

    #[test]
    fn tiny_noise_below_pixel_delta_threshold_is_ignored() {
        let base = solid_frame(64, 36, FrameFormat::Rgba8, 64 * 4, [100, 100, 100]);
        let mut noisy = base.clone();
        for pixel in noisy.data.as_chunks_mut::<4>().0 {
            pixel[0] = pixel[0].saturating_add(5);
            pixel[1] = pixel[1].saturating_add(5);
            pixel[2] = pixel[2].saturating_add(5);
        }
        let before = FrameThumbnail::from_raw_frame(&base).expect("before");
        let after = FrameThumbnail::from_raw_frame(&noisy).expect("after");
        let result = compute_frame_diff(&before, &after, FrameDiffConfig::default()).expect("diff");
        assert_eq!(result.changed_ratio, 0.0);
        assert!(!result.is_changed);
        assert!(result.mean_abs_diff < f64::from(FrameDiffConfig::default().pixel_delta_threshold));
    }

    #[test]
    fn rejects_mismatched_thumbnail_dimensions_or_luma() {
        let frame_a = solid_frame(64, 36, FrameFormat::Bgra8, 64 * 4, [0, 0, 0]);
        let frame_b = solid_frame(64, 36, FrameFormat::Bgra8, 64 * 4, [0, 0, 0]);
        let thumb_a = FrameThumbnail::from_raw_frame(&frame_a).expect("thumb a");
        let mut thumb_b = FrameThumbnail::from_raw_frame(&frame_b).expect("thumb b");
        thumb_b.width += 1;
        assert!(compute_frame_diff(&thumb_a, &thumb_b, FrameDiffConfig::default()).is_err());
        let mut thumb_c = FrameThumbnail::from_raw_frame(&frame_b).expect("thumb c");
        thumb_c.luma.pop();
        assert!(compute_frame_diff(&thumb_a, &thumb_c, FrameDiffConfig::default()).is_err());
    }

    #[test]
    fn large_2560x1600_sampling_and_diff_is_fast() {
        let width = 2560u32;
        let height = 1600u32;
        let stride = width as usize * 4;
        let mut data = vec![0u8; stride * height as usize];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = ((index / 4) % 251) as u8;
        }
        let first = RawFrame {
            bounds: MonitorBounds {
                origin_x: 0,
                origin_y: 0,
                width,
                height,
            },
            width,
            height,
            stride_bytes: stride,
            format: FrameFormat::Bgra8,
            captured_at_ms: 1,
            data: data.clone(),
        };
        let second = RawFrame {
            captured_at_ms: 2,
            data,
            ..first.clone()
        };
        let started = Instant::now();
        let thumb_a = FrameThumbnail::from_raw_frame(&first).expect("thumb a");
        let thumb_b = FrameThumbnail::from_raw_frame(&second).expect("thumb b");
        let result =
            compute_frame_diff(&thumb_a, &thumb_b, FrameDiffConfig::default()).expect("diff");
        let elapsed = started.elapsed();
        assert!(!result.is_changed);
        assert!(
            elapsed < std::time::Duration::from_millis(20),
            "thumbnail sample+diff took {elapsed:?}"
        );
    }
}
