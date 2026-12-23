//! Platform-independent frame processing pipeline: resize and JPEG encode.
//!
//! The pipeline accepts raw BGRA8/RGBA8 frames with an explicit row stride,
//! packs rows without padding, resizes with `fast_image_resize` (SIMD) and
//! encodes the result with `jpeg-encoder` (BGRA/RGBA + SIMD).

use std::time::Instant;

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};

use crate::error::CaptureError;
use crate::types::{CapturedFrame, FrameFormat, MonitorBounds};

/// Options controlling the resize + JPEG encode pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Maximum output width in pixels; never upscales.
    pub max_width: u32,
    /// JPEG quality in `1..=100`.
    pub jpeg_quality: u8,
}

impl EncodeOptions {
    /// Validate `max_width` and `jpeg_quality`.
    pub fn validate(&self) -> Result<(), CaptureError> {
        if self.max_width == 0 {
            return Err(CaptureError::InvalidArgument(
                "max_width must be greater than 0".to_owned(),
            ));
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            return Err(CaptureError::InvalidArgument(format!(
                "jpeg_quality must be within 1..=100, got {}",
                self.jpeg_quality
            )));
        }
        Ok(())
    }
}

/// A raw pixel frame with an explicit row stride.
///
/// `stride_bytes` is the byte distance between the start of consecutive rows
/// and must be at least `width * 4`. Rows may contain trailing padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub bounds: MonitorBounds,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: usize,
    pub format: FrameFormat,
    pub captured_at_ms: u64,
    pub data: Vec<u8>,
}

/// Result of resizing and JPEG-encoding one raw frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// JPEG frame (`frame.format == FrameFormat::Jpeg`).
    pub frame: CapturedFrame,
    pub source_width: u32,
    pub source_height: u32,
    pub target_width: u32,
    pub target_height: u32,
    /// Time spent inside `fast_image_resize`, in microseconds.
    pub resize_us: u64,
    /// Time spent inside `jpeg-encoder`, in microseconds.
    pub encode_us: u64,
}

/// Compute the output dimensions for a maximum width, preserving aspect ratio
/// and never upscaling.
pub fn compute_target_dimensions(
    src_w: u32,
    src_h: u32,
    max_width: u32,
) -> Result<(u32, u32), CaptureError> {
    if src_w == 0 || src_h == 0 {
        return Err(CaptureError::InvalidArgument(format!(
            "source dimensions must be non-zero, got {src_w}x{src_h}"
        )));
    }
    if max_width == 0 {
        return Err(CaptureError::InvalidArgument(
            "max_width must be greater than 0".to_owned(),
        ));
    }
    if src_w <= max_width {
        return Ok((src_w, src_h));
    }

    let numerator = u64::from(src_h) * u64::from(max_width);
    let denominator = u64::from(src_w);
    let rounded = (numerator + denominator / 2) / denominator;
    let target_h = u32::try_from(rounded.max(1)).map_err(|_| {
        CaptureError::InvalidArgument("computed target height overflows u32".to_owned())
    })?;
    Ok((max_width, target_h))
}

/// Reusable resize + JPEG encode processor.
///
/// The internal resizer and pixel buffers are reused across frames; only the
/// returned JPEG byte buffer is allocated per frame.
pub struct FrameProcessor {
    resizer: Resizer,
    resize_options: ResizeOptions,
    packed_source: Vec<u8>,
    resized_buffer: Vec<u8>,
    jpeg_capacity_hint: usize,
}

impl FrameProcessor {
    /// Create a new processor with the Bilinear resize algorithm.
    pub fn new() -> Self {
        Self {
            resizer: Resizer::new(),
            resize_options: ResizeOptions::new()
                .resize_alg(ResizeAlg::Interpolation(FilterType::Bilinear))
                .use_alpha(false),
            packed_source: Vec::new(),
            resized_buffer: Vec::new(),
            jpeg_capacity_hint: 0,
        }
    }

    /// Resize and JPEG-encode `frame` according to `options`.
    pub fn process_to_jpeg(
        &mut self,
        frame: &RawFrame,
        options: EncodeOptions,
    ) -> Result<EncodedFrame, CaptureError> {
        options.validate()?;
        validate_raw_frame(frame)?;

        let (target_w, target_h) =
            compute_target_dimensions(frame.width, frame.height, options.max_width)?;
        let row_bytes = (frame.width as usize)
            .checked_mul(4)
            .ok_or_else(|| CaptureError::InvalidArgument("frame row size overflow".to_owned()))?;

        // Use the source directly when it is already packed, otherwise pack
        // rows into the reusable internal buffer (stripping stride padding).
        let src_is_packed = frame.stride_bytes == row_bytes;
        if !src_is_packed {
            self.packed_source.clear();
            let packed_len = row_bytes
                .checked_mul(frame.height as usize)
                .ok_or_else(|| CaptureError::InvalidArgument("frame size overflow".to_owned()))?;
            let additional = packed_len.saturating_sub(self.packed_source.capacity());
            self.packed_source.reserve(additional);
            for row in 0..frame.height as usize {
                let start = row * frame.stride_bytes;
                let end = start + row_bytes;
                let row_slice = frame.data.get(start..end).ok_or_else(|| {
                    CaptureError::InvalidArgument(format!(
                        "frame row {row} is outside the buffer (start={start}, end={end}, len={})",
                        frame.data.len()
                    ))
                })?;
                self.packed_source.extend_from_slice(row_slice);
            }
        }
        let source_pixels: &[u8] = if src_is_packed {
            frame.data.as_slice()
        } else {
            self.packed_source.as_slice()
        };

        let same_size = target_w == frame.width && target_h == frame.height;
        let (encoded_pixels, resize_us): (&[u8], u64) = if same_size {
            (source_pixels, 0u64)
        } else {
            let dst_len = (target_w as usize)
                .checked_mul(target_h as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| {
                    CaptureError::InvalidArgument("target frame size overflow".to_owned())
                })?;
            self.resized_buffer.resize(dst_len, 0);

            let src_image = fast_image_resize::images::ImageRef::new(
                frame.width,
                frame.height,
                source_pixels,
                PixelType::U8x4,
            )
            .map_err(|error| {
                CaptureError::InvalidArgument(format!("invalid source image buffer: {error}"))
            })?;
            let resize_us = {
                let mut dst_image = Image::from_slice_u8(
                    target_w,
                    target_h,
                    &mut self.resized_buffer[..dst_len],
                    PixelType::U8x4,
                )
                .map_err(|error| {
                    CaptureError::InvalidArgument(format!(
                        "invalid destination image buffer: {error}"
                    ))
                })?;

                let start = Instant::now();
                self.resizer
                    .resize(&src_image, &mut dst_image, Some(&self.resize_options))
                    .map_err(|error| {
                        CaptureError::FrameGrab(format!("SIMD resize failed: {error}"))
                    })?;
                elapsed_us(start)
            };
            (&self.resized_buffer[..dst_len], resize_us)
        };

        let target_w_u16 = u16::try_from(target_w).map_err(|_| {
            CaptureError::InvalidArgument(format!(
                "target width {target_w} exceeds JPEG encoder u16 limit"
            ))
        })?;
        let target_h_u16 = u16::try_from(target_h).map_err(|_| {
            CaptureError::InvalidArgument(format!(
                "target height {target_h} exceeds JPEG encoder u16 limit"
            ))
        })?;
        let color_type = match frame.format {
            FrameFormat::Bgra8 => ColorType::Bgra,
            FrameFormat::Rgba8 => ColorType::Rgba,
            other => {
                return Err(CaptureError::Unsupported(format!(
                    "FrameProcessor only accepts Bgra8/Rgba8 raw frames, got {other:?}"
                )));
            }
        };

        let mut jpeg_buffer = Vec::with_capacity(self.jpeg_capacity_hint);
        let encode_start = Instant::now();
        Encoder::new(&mut jpeg_buffer, options.jpeg_quality)
            .encode(encoded_pixels, target_w_u16, target_h_u16, color_type)
            .map_err(|error| CaptureError::FrameGrab(format!("JPEG encoding failed: {error}")))?;
        let encode_us = elapsed_us(encode_start);
        self.jpeg_capacity_hint = self.jpeg_capacity_hint.max(jpeg_buffer.len());

        Ok(EncodedFrame {
            frame: CapturedFrame {
                bounds: frame.bounds,
                format: FrameFormat::Jpeg,
                captured_at_ms: frame.captured_at_ms,
                data: jpeg_buffer,
            },
            source_width: frame.width,
            source_height: frame.height,
            target_width: target_w,
            target_height: target_h,
            resize_us,
            encode_us,
        })
    }
}

impl Default for FrameProcessor {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_raw_frame(frame: &RawFrame) -> Result<(), CaptureError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(CaptureError::InvalidArgument(format!(
            "raw frame dimensions must be non-zero, got {}x{}",
            frame.width, frame.height
        )));
    }
    if !matches!(frame.format, FrameFormat::Bgra8 | FrameFormat::Rgba8) {
        return Err(CaptureError::Unsupported(format!(
            "raw frame format must be Bgra8 or Rgba8, got {:?}",
            frame.format
        )));
    }
    let row_bytes = (frame.width as usize)
        .checked_mul(4)
        .ok_or_else(|| CaptureError::InvalidArgument("frame row size overflow".to_owned()))?;
    if frame.stride_bytes < row_bytes {
        return Err(CaptureError::InvalidArgument(format!(
            "stride_bytes {} is smaller than width * 4 ({row_bytes})",
            frame.stride_bytes
        )));
    }
    let required = frame
        .stride_bytes
        .checked_mul(frame.height as usize)
        .ok_or_else(|| CaptureError::InvalidArgument("frame buffer size overflow".to_owned()))?;
    if frame.data.len() < required {
        return Err(CaptureError::InvalidArgument(format!(
            "frame buffer too short: need at least {required} bytes (height {} * stride {}), got {}",
            frame.height,
            frame.stride_bytes,
            frame.data.len()
        )));
    }
    Ok(())
}

fn elapsed_us(start: Instant) -> u64 {
    let micros = start.elapsed().as_micros();
    u64::try_from(micros).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MonitorBounds;

    fn bounds() -> MonitorBounds {
        MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }
    }

    fn make_raw_frame(width: u32, height: u32, stride: usize, format: FrameFormat) -> RawFrame {
        let mut data = vec![0u8; stride * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let offset = y * stride + x * 4;
                // BGRA/RGBA gradient plus opaque alpha.
                data[offset] = (x % 256) as u8;
                data[offset + 1] = (y % 256) as u8;
                data[offset + 2] = ((x + y) % 256) as u8;
                data[offset + 3] = 255;
            }
        }
        RawFrame {
            bounds: MonitorBounds {
                width,
                height,
                ..bounds()
            },
            width,
            height,
            stride_bytes: stride,
            format,
            captured_at_ms: 1234,
            data,
        }
    }
    fn assert_jpeg_markers(data: &[u8]) {
        assert!(data.len() >= 4, "JPEG should not be empty");
        assert_eq!(&data[..2], &[0xFF, 0xD8], "JPEG must start with SOI");
        assert_eq!(
            &data[data.len() - 2..],
            &[0xFF, 0xD9],
            "JPEG must end with EOI"
        );
    }

    #[test]
    fn computes_target_dimensions() {
        assert_eq!(
            compute_target_dimensions(1920, 1080, 1280).expect("should compute"),
            (1280, 720)
        );
        assert_eq!(
            compute_target_dimensions(3840, 2160, 1280).expect("should compute"),
            (1280, 720)
        );
        assert_eq!(
            compute_target_dimensions(2560, 1440, 1920).expect("should compute"),
            (1920, 1080)
        );
        // Never upscale.
        assert_eq!(
            compute_target_dimensions(1280, 720, 1920).expect("should compute"),
            (1280, 720)
        );
        assert_eq!(
            compute_target_dimensions(1920, 1080, 1920).expect("should compute"),
            (1920, 1080)
        );
        // Odd ratios round to nearest, minimum 1.
        assert_eq!(
            compute_target_dimensions(3000, 2, 1).expect("should compute"),
            (1, 1)
        );
    }

    #[test]
    fn rejects_zero_dimensions_and_zero_max_width() {
        assert!(matches!(
            compute_target_dimensions(0, 1080, 1280),
            Err(CaptureError::InvalidArgument(_))
        ));
        assert!(matches!(
            compute_target_dimensions(1920, 0, 1280),
            Err(CaptureError::InvalidArgument(_))
        ));
        assert!(matches!(
            compute_target_dimensions(1920, 1080, 0),
            Err(CaptureError::InvalidArgument(_))
        ));
    }

    #[test]
    fn processes_padded_bgra_1080p_frame_to_jpeg() {
        let mut processor = FrameProcessor::new();
        let stride = 1920 * 4 + 64;
        let frame = make_raw_frame(1920, 1080, stride, FrameFormat::Bgra8);
        let encoded = processor
            .process_to_jpeg(
                &frame,
                EncodeOptions {
                    max_width: 1280,
                    jpeg_quality: 70,
                },
            )
            .expect("BGRA frame should encode");

        assert_eq!(encoded.source_width, 1920);
        assert_eq!(encoded.source_height, 1080);
        assert_eq!(encoded.target_width, 1280);
        assert_eq!(encoded.target_height, 720);
        assert_eq!(encoded.frame.format, FrameFormat::Jpeg);
        assert_eq!(encoded.frame.bounds, frame.bounds);
        assert_eq!(encoded.frame.captured_at_ms, 1234);
        assert_jpeg_markers(&encoded.frame.data);
        assert!(!encoded.frame.data.is_empty());
    }

    #[test]
    fn processes_rgba_frame_with_padding() {
        let mut processor = FrameProcessor::new();
        let stride = 320 * 4 + 32;
        let frame = make_raw_frame(320, 200, stride, FrameFormat::Rgba8);
        let encoded = processor
            .process_to_jpeg(
                &frame,
                EncodeOptions {
                    max_width: 160,
                    jpeg_quality: 85,
                },
            )
            .expect("RGBA frame should encode");

        assert_eq!(encoded.target_width, 160);
        assert_eq!(encoded.target_height, 100);
        assert_eq!(encoded.frame.format, FrameFormat::Jpeg);
        assert_jpeg_markers(&encoded.frame.data);
    }

    #[test]
    fn refuses_to_upscale_and_keeps_source_size() {
        let mut processor = FrameProcessor::new();
        let frame = make_raw_frame(64, 48, 64 * 4, FrameFormat::Bgra8);
        let encoded = processor
            .process_to_jpeg(
                &frame,
                EncodeOptions {
                    max_width: 128,
                    jpeg_quality: 70,
                },
            )
            .expect("frame should encode");
        assert_eq!(encoded.target_width, 64);
        assert_eq!(encoded.target_height, 48);
        assert_eq!(encoded.resize_us, 0);
        assert_jpeg_markers(&encoded.frame.data);
    }

    #[test]
    fn rejects_invalid_options_and_frames() {
        let mut processor = FrameProcessor::new();
        let frame = make_raw_frame(64, 48, 64 * 4, FrameFormat::Bgra8);

        let invalid_quality = [0u8, 101];
        for jpeg_quality in invalid_quality {
            let error = processor
                .process_to_jpeg(
                    &frame,
                    EncodeOptions {
                        max_width: 64,
                        jpeg_quality,
                    },
                )
                .expect_err("invalid quality must be rejected");
            assert!(matches!(error, CaptureError::InvalidArgument(_)));
        }

        let error = processor
            .process_to_jpeg(
                &frame,
                EncodeOptions {
                    max_width: 0,
                    jpeg_quality: 70,
                },
            )
            .expect_err("invalid max_width must be rejected");
        assert!(matches!(error, CaptureError::InvalidArgument(_)));

        let mut short_frame = frame.clone();
        short_frame.data.truncate(short_frame.data.len() - 1);
        let error = processor
            .process_to_jpeg(
                &short_frame,
                EncodeOptions {
                    max_width: 64,
                    jpeg_quality: 70,
                },
            )
            .expect_err("short buffer must be rejected");
        assert!(matches!(error, CaptureError::InvalidArgument(_)));

        let mut bad_stride = frame.clone();
        bad_stride.stride_bytes = 10;
        let error = processor
            .process_to_jpeg(
                &bad_stride,
                EncodeOptions {
                    max_width: 64,
                    jpeg_quality: 70,
                },
            )
            .expect_err("small stride must be rejected");
        assert!(matches!(error, CaptureError::InvalidArgument(_)));

        let mut jpeg_input = frame.clone();
        jpeg_input.format = FrameFormat::Jpeg;
        let error = processor
            .process_to_jpeg(
                &jpeg_input,
                EncodeOptions {
                    max_width: 64,
                    jpeg_quality: 70,
                },
            )
            .expect_err("JPEG input must be rejected");
        assert!(matches!(error, CaptureError::Unsupported(_)));
    }
}
