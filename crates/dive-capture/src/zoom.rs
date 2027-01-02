//! High-resolution region zoom and pure-Rust Set-of-Marks (SoM) annotation.
//!
//! Crops a physical desktop region out of a raw BGRA/RGBA frame, converts it
//! to tightly packed RGB, optionally upscales small regions (up to 2x) and
//! encodes a JPEG with crisp box outlines and bitmap-number labels drawn
//! directly on the scaled pixels.

use std::fmt;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};

use crate::error::CaptureError;
use crate::pipeline::RawFrame;
use crate::types::{FrameFormat, MonitorBounds};

/// Minimum width/height of the clamped crop intersection.
pub const MIN_ZOOM_CROP_SIDE: u32 = 8;

/// One Set-of-Marks annotation box in physical desktop pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SomMark {
    /// 1-based human/VLM-readable mark index (e.g. 1..=99).
    pub id: usize,
    /// Control bounding box in physical desktop coordinates.
    pub bounds: MonitorBounds,
}

/// Options controlling region zoom, upscaling and JPEG output quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomEncodeOptions {
    /// Maximum width or height of the output JPEG (default 1024).
    pub max_edge: u32,
    /// Upscale small regions up to 2x (bounded by `max_edge`) so 8-12px
    /// icons/color swatches become crisp for VLM inspection (default true).
    pub upscale_small_regions: bool,
    /// JPEG quality 1..=100 (default 85).
    pub jpeg_quality: u8,
}

impl Default for ZoomEncodeOptions {
    fn default() -> Self {
        Self {
            max_edge: 1024,
            upscale_small_regions: true,
            jpeg_quality: 85,
        }
    }
}

/// Encoded high-resolution zoomed region with optional Set-of-Marks overlays.
#[derive(Clone, PartialEq, Eq)]
pub struct ZoomedRegionFrame {
    pub jpeg_bytes: Vec<u8>,
    /// Actual clamped physical crop rectangle on the desktop.
    pub crop_bounds: MonitorBounds,
    /// Output JPEG dimensions in pixels.
    pub output_width: u32,
    pub output_height: u32,
    /// How many SoM marks intersected the crop and were rendered.
    pub rendered_marks: usize,
}

impl fmt::Debug for ZoomedRegionFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZoomedRegionFrame")
            .field("jpeg_bytes_len", &self.jpeg_bytes.len())
            .field("crop_bounds", &self.crop_bounds)
            .field("output_width", &self.output_width)
            .field("output_height", &self.output_height)
            .field("rendered_marks", &self.rendered_marks)
            .finish()
    }
}

/// Crop `requested_region` out of `frame`, upscale when helpful, draw SoM
/// marks and JPEG-encode the result.
///
/// `requested_region` and every [`SomMark`] are expressed in physical desktop
/// pixels relative to `monitor` (negative origins on secondary monitors are
/// supported). The crop is the intersection of the requested region with both
/// the monitor bounds and the frame pixel extent.
pub fn crop_and_annotate_region(
    frame: &RawFrame,
    monitor: MonitorBounds,
    requested_region: MonitorBounds,
    marks: &[SomMark],
    options: ZoomEncodeOptions,
) -> Result<ZoomedRegionFrame, CaptureError> {
    validate_frame(frame)?;
    if options.max_edge == 0 {
        return Err(CaptureError::InvalidArgument(
            "zoom max_edge must be greater than 0".to_owned(),
        ));
    }
    if monitor.width == 0 || monitor.height == 0 {
        return Err(CaptureError::InvalidArgument(
            "monitor bounds must have non-zero width and height".to_owned(),
        ));
    }

    let crop_bounds = resolve_crop_bounds(frame, monitor, requested_region)?;
    let rgb = copy_crop_rgb(frame, monitor, crop_bounds)?;
    let (output_width, output_height) =
        compute_output_dimensions(crop_bounds.width, crop_bounds.height, options)?;
    let mut output_rgb = if output_width == crop_bounds.width && output_height == crop_bounds.height
    {
        rgb
    } else {
        resize_rgb(
            &rgb,
            crop_bounds.width,
            crop_bounds.height,
            output_width,
            output_height,
        )?
    };
    let rendered_marks = render_som_marks(
        &mut output_rgb,
        output_width,
        output_height,
        crop_bounds,
        marks,
    );
    let jpeg_bytes = encode_rgb_jpeg(
        &output_rgb,
        output_width,
        output_height,
        options.jpeg_quality,
    )?;
    Ok(ZoomedRegionFrame {
        jpeg_bytes,
        crop_bounds,
        output_width,
        output_height,
        rendered_marks,
    })
}

fn validate_frame(frame: &RawFrame) -> Result<(), CaptureError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(CaptureError::InvalidArgument(format!(
            "raw frame dimensions must be non-zero, got {}x{}",
            frame.width, frame.height
        )));
    }
    if !matches!(frame.format, FrameFormat::Bgra8 | FrameFormat::Rgba8) {
        return Err(CaptureError::Unsupported(format!(
            "zoom requires a Bgra8 or Rgba8 raw frame, got {:?}",
            frame.format
        )));
    }
    let row_bytes = usize::try_from(frame.width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or_else(|| CaptureError::InvalidArgument("frame row size overflow".to_owned()))?;
    if frame.stride_bytes < row_bytes {
        return Err(CaptureError::InvalidArgument(format!(
            "stride_bytes {} is smaller than width * 4 ({row_bytes})",
            frame.stride_bytes
        )));
    }
    let height = usize::try_from(frame.height)
        .map_err(|_| CaptureError::InvalidArgument("frame height out of range".to_owned()))?;
    let required = frame
        .stride_bytes
        .checked_mul(height)
        .ok_or_else(|| CaptureError::InvalidArgument("frame buffer size overflow".to_owned()))?;
    if frame.data.len() < required {
        return Err(CaptureError::InvalidArgument(format!(
            "frame buffer too short: need at least {required} bytes, got {}",
            frame.data.len()
        )));
    }
    Ok(())
}

fn resolve_crop_bounds(
    frame: &RawFrame,
    monitor: MonitorBounds,
    requested: MonitorBounds,
) -> Result<MonitorBounds, CaptureError> {
    if requested.width == 0 || requested.height == 0 {
        return Err(CaptureError::InvalidArgument(format!(
            "requested zoom region must be non-zero, got {}x{}",
            requested.width, requested.height
        )));
    }
    let req_x0 = i64::from(requested.origin_x);
    let req_y0 = i64::from(requested.origin_y);
    let req_x1 = req_x0.saturating_add(i64::from(requested.width));
    let req_y1 = req_y0.saturating_add(i64::from(requested.height));

    let monitor_x0 = i64::from(monitor.origin_x);
    let monitor_y0 = i64::from(monitor.origin_y);
    let monitor_x1 = monitor_x0.saturating_add(i64::from(monitor.width));
    let monitor_y1 = monitor_y0.saturating_add(i64::from(monitor.height));
    // Pixel extent of the raw frame (frame pixel (0,0) maps to monitor origin).
    let frame_x1 = monitor_x0.saturating_add(i64::from(frame.width));
    let frame_y1 = monitor_y0.saturating_add(i64::from(frame.height));

    let x0 = req_x0.max(monitor_x0);
    let y0 = req_y0.max(monitor_y0);
    let x1 = req_x1.min(monitor_x1).min(frame_x1);
    let y1 = req_y1.min(monitor_y1).min(frame_y1);
    if x1 <= x0 || y1 <= y0 {
        return Err(CaptureError::InvalidArgument(format!(
            "requested zoom region ({},{} {}x{}) does not intersect the monitor/frame",
            requested.origin_x, requested.origin_y, requested.width, requested.height
        )));
    }
    let width = u32::try_from(x1 - x0)
        .map_err(|_| CaptureError::InvalidArgument("crop width out of range".to_owned()))?;
    let height = u32::try_from(y1 - y0)
        .map_err(|_| CaptureError::InvalidArgument("crop height out of range".to_owned()))?;
    if width < MIN_ZOOM_CROP_SIDE || height < MIN_ZOOM_CROP_SIDE {
        return Err(CaptureError::InvalidArgument(format!(
            "zoom crop intersection must be at least {MIN_ZOOM_CROP_SIDE}x{MIN_ZOOM_CROP_SIDE} pixels, got {width}x{height}"
        )));
    }
    let origin_x = i32::try_from(x0)
        .map_err(|_| CaptureError::InvalidArgument("crop origin_x out of range".to_owned()))?;
    let origin_y = i32::try_from(y0)
        .map_err(|_| CaptureError::InvalidArgument("crop origin_y out of range".to_owned()))?;
    Ok(MonitorBounds {
        origin_x,
        origin_y,
        width,
        height,
    })
}

fn copy_crop_rgb(
    frame: &RawFrame,
    monitor: MonitorBounds,
    crop: MonitorBounds,
) -> Result<Vec<u8>, CaptureError> {
    let pixel_x0 = i64::from(crop.origin_x)
        .checked_sub(i64::from(monitor.origin_x))
        .ok_or_else(|| CaptureError::InvalidArgument("crop pixel origin underflow".to_owned()))?;
    let pixel_y0 = i64::from(crop.origin_y)
        .checked_sub(i64::from(monitor.origin_y))
        .ok_or_else(|| CaptureError::InvalidArgument("crop pixel origin underflow".to_owned()))?;
    let pixel_x1 = pixel_x0
        .checked_add(i64::from(crop.width))
        .ok_or_else(|| CaptureError::InvalidArgument("crop pixel extent overflow".to_owned()))?;
    let pixel_y1 = pixel_y0
        .checked_add(i64::from(crop.height))
        .ok_or_else(|| CaptureError::InvalidArgument("crop pixel extent overflow".to_owned()))?;
    if pixel_x0 < 0
        || pixel_y0 < 0
        || pixel_x1 > i64::from(frame.width)
        || pixel_y1 > i64::from(frame.height)
    {
        return Err(CaptureError::InvalidArgument(
            "clamped crop lies outside the frame pixel extent".to_owned(),
        ));
    }
    let start_x = usize::try_from(pixel_x0)
        .map_err(|_| CaptureError::InvalidArgument("crop x out of range".to_owned()))?;
    let start_y = usize::try_from(pixel_y0)
        .map_err(|_| CaptureError::InvalidArgument("crop y out of range".to_owned()))?;
    let width = usize::try_from(crop.width)
        .map_err(|_| CaptureError::InvalidArgument("crop width out of range".to_owned()))?;
    let height = usize::try_from(crop.height)
        .map_err(|_| CaptureError::InvalidArgument("crop height out of range".to_owned()))?;
    let total_bytes = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| CaptureError::InvalidArgument("zoom RGB buffer size overflow".to_owned()))?;
    let mut rgb = vec![0u8; total_bytes];
    let swap_red_blue = frame.format == FrameFormat::Bgra8;
    for row in 0..height {
        let source_row = (start_y + row)
            .checked_mul(frame.stride_bytes)
            .ok_or_else(|| {
                CaptureError::InvalidArgument("source row offset overflow".to_owned())
            })?;
        for column in 0..width {
            let source_offset = source_row
                .checked_add((start_x + column).checked_mul(4).ok_or_else(|| {
                    CaptureError::InvalidArgument("source column offset overflow".to_owned())
                })?)
                .ok_or_else(|| {
                    CaptureError::InvalidArgument("source pixel offset overflow".to_owned())
                })?;
            let pixel = frame
                .data
                .get(source_offset..source_offset.saturating_add(4))
                .ok_or_else(|| {
                    CaptureError::InvalidArgument(format!(
                        "source pixel at offset {source_offset} lies outside the frame buffer"
                    ))
                })?;
            let destination = (row * width + column) * 3;
            let (red, green, blue) = if swap_red_blue {
                (pixel[2], pixel[1], pixel[0])
            } else {
                (pixel[0], pixel[1], pixel[2])
            };
            if let Some(target) = rgb.get_mut(destination..destination + 3) {
                target[0] = red;
                target[1] = green;
                target[2] = blue;
            }
        }
    }
    Ok(rgb)
}

fn compute_output_dimensions(
    crop_w: u32,
    crop_h: u32,
    options: ZoomEncodeOptions,
) -> Result<(u32, u32), CaptureError> {
    if crop_w == 0 || crop_h == 0 {
        return Err(CaptureError::InvalidArgument(
            "crop dimensions must be non-zero".to_owned(),
        ));
    }
    let max_dim = crop_w.max(crop_h);
    let (output_w, output_h) = if max_dim > options.max_edge {
        scaled_dimensions(crop_w, crop_h, max_dim, options.max_edge)
    } else if options.upscale_small_regions && max_dim < 640 {
        let target_max = max_dim.saturating_mul(2).min(options.max_edge);
        if target_max > max_dim {
            scaled_dimensions(crop_w, crop_h, max_dim, target_max)
        } else {
            (crop_w, crop_h)
        }
    } else {
        (crop_w, crop_h)
    };
    if output_w == 0 || output_h == 0 {
        return Err(CaptureError::InvalidArgument(
            "zoom output dimensions must be non-zero".to_owned(),
        ));
    }
    if output_w > u32::from(u16::MAX) || output_h > u32::from(u16::MAX) {
        return Err(CaptureError::InvalidArgument(format!(
            "zoom output {output_w}x{output_h} exceeds the JPEG u16 dimension limit"
        )));
    }
    Ok((output_w, output_h))
}

fn scaled_dimensions(src_w: u32, src_h: u32, src_max: u32, target_max: u32) -> (u32, u32) {
    let scale = f64::from(target_max) / f64::from(src_max);
    let clamp_axis = |value: u32| -> u32 {
        let scaled = (f64::from(value) * scale).round();
        if !scaled.is_finite() || scaled < 1.0 {
            1
        } else if scaled > f64::from(target_max) {
            target_max.max(1)
        } else {
            scaled as u32
        }
    };
    (clamp_axis(src_w), clamp_axis(src_h))
}

fn resize_rgb(
    source: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, CaptureError> {
    let width = usize::try_from(dst_w).map_err(|_| {
        CaptureError::InvalidArgument("zoom destination width too large".to_owned())
    })?;
    let height = usize::try_from(dst_h).map_err(|_| {
        CaptureError::InvalidArgument("zoom destination height too large".to_owned())
    })?;
    let dst_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| {
            CaptureError::InvalidArgument("zoom destination size overflow".to_owned())
        })?;
    let mut destination = vec![0u8; dst_len];

    let source_image = ImageRef::new(src_w, src_h, source, PixelType::U8x3)
        .map_err(|error| CaptureError::InvalidArgument(format!("invalid zoom source: {error}")))?;
    let mut destination_image =
        Image::from_slice_u8(dst_w, dst_h, &mut destination, PixelType::U8x3).map_err(|error| {
            CaptureError::InvalidArgument(format!("invalid zoom destination: {error}"))
        })?;
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom))
        .use_alpha(false);
    resizer
        .resize(&source_image, &mut destination_image, Some(&options))
        .map_err(|error| CaptureError::FrameGrab(format!("zoom resize failed: {error}")))?;
    Ok(destination)
}

const SOM_PALETTE: [[u8; 3]; 5] = [
    [255, 45, 45],
    [0, 210, 240],
    [255, 210, 0],
    [40, 230, 110],
    [245, 70, 230],
];

const SOM_BORDER_THICKNESS: i32 = 2;
const SOM_LABEL_PADDING: i32 = 2;
const SOM_DIGIT_SCALE: i32 = 2;
const SOM_DIGIT_WIDTH: i32 = 5 * SOM_DIGIT_SCALE;
const SOM_DIGIT_HEIGHT: i32 = 7 * SOM_DIGIT_SCALE;
const SOM_DIGIT_GAP: i32 = 2;

/// 5x7 bitmap digits `0..=9`, one row per entry (5 columns, MSB left).
const SOM_DIGIT_FONT: [[[u8; 5]; 7]; 10] = [
    [
        [0, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [0, 1, 1, 1, 0],
    ],
    [
        [0, 0, 1, 0, 0],
        [0, 1, 1, 0, 0],
        [0, 0, 1, 0, 0],
        [0, 0, 1, 0, 0],
        [0, 0, 1, 0, 0],
        [0, 0, 1, 0, 0],
        [0, 1, 1, 1, 0],
    ],
    [
        [0, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 1, 0],
        [0, 0, 1, 0, 0],
        [0, 1, 0, 0, 0],
        [1, 1, 1, 1, 1],
    ],
    [
        [1, 1, 1, 1, 0],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 0, 1],
        [0, 1, 1, 1, 0],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 0, 1],
        [1, 1, 1, 1, 0],
    ],
    [
        [0, 0, 0, 1, 0],
        [0, 0, 1, 1, 0],
        [0, 1, 0, 1, 0],
        [1, 0, 0, 1, 0],
        [1, 1, 1, 1, 1],
        [0, 0, 0, 1, 0],
        [0, 0, 0, 1, 0],
    ],
    [
        [1, 1, 1, 1, 1],
        [1, 0, 0, 0, 0],
        [1, 0, 0, 0, 0],
        [1, 1, 1, 1, 0],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 0, 1],
        [1, 1, 1, 1, 0],
    ],
    [
        [0, 0, 1, 1, 0],
        [0, 1, 0, 0, 0],
        [1, 0, 0, 0, 0],
        [1, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [0, 1, 1, 1, 0],
    ],
    [
        [1, 1, 1, 1, 1],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 1, 0],
        [0, 0, 1, 0, 0],
        [0, 1, 0, 0, 0],
        [0, 1, 0, 0, 0],
        [0, 1, 0, 0, 0],
    ],
    [
        [0, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [0, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [0, 1, 1, 1, 0],
    ],
    [
        [0, 1, 1, 1, 0],
        [1, 0, 0, 0, 1],
        [1, 0, 0, 0, 1],
        [0, 1, 1, 1, 1],
        [0, 0, 0, 0, 1],
        [0, 0, 0, 1, 0],
        [0, 1, 1, 0, 0],
    ],
];

fn render_som_marks(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    crop_bounds: MonitorBounds,
    marks: &[SomMark],
) -> usize {
    let crop_x0 = i64::from(crop_bounds.origin_x);
    let crop_y0 = i64::from(crop_bounds.origin_y);
    let crop_x1 = crop_x0.saturating_add(i64::from(crop_bounds.width));
    let crop_y1 = crop_y0.saturating_add(i64::from(crop_bounds.height));
    if crop_x1 <= crop_x0 || crop_y1 <= crop_y0 {
        return 0;
    }
    let width_i = i32::try_from(width).unwrap_or(i32::MAX);
    let height_i = i32::try_from(height).unwrap_or(i32::MAX);
    let mut rendered = 0usize;
    for mark in marks {
        let mark_x0 = i64::from(mark.bounds.origin_x);
        let mark_y0 = i64::from(mark.bounds.origin_y);
        let mark_x1 = mark_x0.saturating_add(i64::from(mark.bounds.width));
        let mark_y1 = mark_y0.saturating_add(i64::from(mark.bounds.height));
        let intersect_x0 = mark_x0.max(crop_x0);
        let intersect_y0 = mark_y0.max(crop_y0);
        let intersect_x1 = mark_x1.min(crop_x1);
        let intersect_y1 = mark_y1.min(crop_y1);
        if intersect_x1 <= intersect_x0 || intersect_y1 <= intersect_y0 {
            continue;
        }
        let map_axis = |coordinate: i64, origin: i64, extent: u32, output: i32| -> i32 {
            let relative = coordinate.saturating_sub(origin) as f64;
            let mapped = relative * f64::from(output) / f64::from(extent.max(1));
            if !mapped.is_finite() || mapped <= 0.0 {
                0
            } else if mapped >= f64::from(output) {
                output
            } else {
                mapped.round() as i32
            }
        };
        let x0 = map_axis(mark_x0, crop_x0, crop_bounds.width, width_i);
        let y0 = map_axis(mark_y0, crop_y0, crop_bounds.height, height_i);
        let x1 = map_axis(mark_x1, crop_x0, crop_bounds.width, width_i).max(x0 + 1);
        let y1 = map_axis(mark_y1, crop_y0, crop_bounds.height, height_i).max(y0 + 1);
        let x0 = x0.clamp(0, width_i.saturating_sub(1));
        let y0 = y0.clamp(0, height_i.saturating_sub(1));
        let x1 = x1.clamp(x0 + 1, width_i.max(1));
        let y1 = y1.clamp(y0 + 1, height_i.max(1));
        let color = SOM_PALETTE[rendered % SOM_PALETTE.len()];

        draw_mark_label(rgb, width, height, x0, y0, mark.id, color);
        stroke_rect(rgb, width, height, x0, y0, x1, y1, color);
        rendered += 1;
    }
    rendered
}

fn draw_mark_label(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    box_x0: i32,
    box_y0: i32,
    id: usize,
    color: [u8; 3],
) {
    let digits: Vec<u8> = id
        .to_string()
        .bytes()
        .map(|byte| byte.saturating_sub(b'0'))
        .filter(|digit| *digit <= 9)
        .collect();
    if digits.is_empty() {
        return;
    }
    let digit_count = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let label_width = digit_count
        .saturating_mul(SOM_DIGIT_WIDTH)
        .saturating_add(digit_count.saturating_sub(1).saturating_mul(SOM_DIGIT_GAP))
        .saturating_add(SOM_LABEL_PADDING * 2);
    let label_height = SOM_DIGIT_HEIGHT.saturating_add(SOM_LABEL_PADDING * 2);
    let image_width = i32::try_from(width).unwrap_or(i32::MAX);
    let image_height = i32::try_from(height).unwrap_or(i32::MAX);
    let mut label_x = box_x0;
    let mut label_y = if box_y0 >= label_height {
        box_y0 - label_height
    } else {
        box_y0
    };
    if label_x.saturating_add(label_width) > image_width {
        label_x = image_width.saturating_sub(label_width).max(0);
    }
    if label_y.saturating_add(label_height) > image_height {
        label_y = image_height.saturating_sub(label_height).max(0);
    }
    label_x = label_x.max(0);
    label_y = label_y.max(0);
    let background = [color[0] / 4 + 12, color[1] / 4 + 12, color[2] / 4 + 12];
    fill_rect(
        rgb,
        width,
        height,
        label_x,
        label_y,
        label_x.saturating_add(label_width),
        label_y.saturating_add(label_height),
        background,
    );
    for (index, digit) in digits.iter().enumerate() {
        let glyph = SOM_DIGIT_FONT[usize::from(*digit)];
        let digit_index = i32::try_from(index).unwrap_or(i32::MAX);
        let digit_x0 = label_x
            .saturating_add(SOM_LABEL_PADDING)
            .saturating_add(digit_index.saturating_mul(SOM_DIGIT_WIDTH + SOM_DIGIT_GAP));
        let digit_y0 = label_y.saturating_add(SOM_LABEL_PADDING);
        for (row, row_bits) in glyph.iter().enumerate() {
            for (column, bit) in row_bits.iter().enumerate() {
                if *bit == 0 {
                    continue;
                }
                let pixel_x =
                    digit_x0.saturating_add(i32::try_from(column).unwrap_or(0) * SOM_DIGIT_SCALE);
                let pixel_y =
                    digit_y0.saturating_add(i32::try_from(row).unwrap_or(0) * SOM_DIGIT_SCALE);
                fill_rect(
                    rgb,
                    width,
                    height,
                    pixel_x,
                    pixel_y,
                    pixel_x.saturating_add(SOM_DIGIT_SCALE),
                    pixel_y.saturating_add(SOM_DIGIT_SCALE),
                    [255, 255, 255],
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rect(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 3],
) {
    let thickness = SOM_BORDER_THICKNESS;
    let right = x1.min(i32::try_from(width).unwrap_or(i32::MAX));
    let bottom = y1.min(i32::try_from(height).unwrap_or(i32::MAX));
    let top_end = y0.saturating_add(thickness).min(bottom);
    fill_rect(rgb, width, height, x0, y0, right, top_end, color);
    let bottom_start = bottom.saturating_sub(thickness).max(y0);
    fill_rect(rgb, width, height, x0, bottom_start, right, bottom, color);
    let left_end = x0.saturating_add(thickness).min(right);
    fill_rect(rgb, width, height, x0, y0, left_end, bottom, color);
    let right_start = right.saturating_sub(thickness).max(x0);
    fill_rect(rgb, width, height, right_start, y0, right, bottom, color);
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 3],
) {
    let Ok(image_width) = i32::try_from(width) else {
        return;
    };
    let Ok(image_height) = i32::try_from(height) else {
        return;
    };
    let left = x0.clamp(0, image_width);
    let right = x1.clamp(0, image_width);
    let top = y0.clamp(0, image_height);
    let bottom = y1.clamp(0, image_height);
    if instructions_empty(left, top, right, bottom) {
        return;
    }
    let Ok(row_stride) = usize::try_from(width)
        .ok()
        .and_then(|value| value.checked_mul(3))
        .ok_or(())
    else {
        return;
    };
    let Ok(start_y) = usize::try_from(top) else {
        return;
    };
    let Ok(end_y) = usize::try_from(bottom) else {
        return;
    };
    let Ok(start_x) = usize::try_from(left) else {
        return;
    };
    let Ok(end_x) = usize::try_from(right) else {
        return;
    };
    for y in start_y..end_y {
        let Some(row_start) = y.checked_mul(row_stride) else {
            return;
        };
        let Some(first) = row_start.checked_add(start_x.saturating_mul(3)) else {
            return;
        };
        let Some(last) = row_start.checked_add(end_x.saturating_mul(3)) else {
            return;
        };
        let Some(row) = rgb.get_mut(first..last) else {
            continue;
        };
        let (pixels, _) = row.as_chunks_mut::<3>();
        for pixel in pixels {
            *pixel = color;
        }
    }
}

fn instructions_empty(left: i32, top: i32, right: i32, bottom: i32) -> bool {
    right <= left || bottom <= top
}

fn encode_rgb_jpeg(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, CaptureError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|value| value.checked_mul(usize::try_from(height).ok()?))
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| {
            CaptureError::InvalidArgument("zoom JPEG buffer size overflow".to_owned())
        })?;
    if rgb.len() != expected {
        return Err(CaptureError::InvalidArgument(format!(
            "zoom RGB buffer has {} bytes, expected {expected}",
            rgb.len()
        )));
    }
    let width_u16 = u16::try_from(width).map_err(|_| {
        CaptureError::InvalidArgument(format!("zoom width {width} exceeds JPEG u16 limit"))
    })?;
    let height_u16 = u16::try_from(height).map_err(|_| {
        CaptureError::InvalidArgument(format!("zoom height {height} exceeds JPEG u16 limit"))
    })?;
    let clamped_quality = quality.clamp(40, 95);
    let mut jpeg_bytes = Vec::new();
    Encoder::new(&mut jpeg_bytes, clamped_quality)
        .encode(rgb, width_u16, height_u16, ColorType::Rgb)
        .map_err(|error| CaptureError::FrameGrab(format!("zoom JPEG encoding failed: {error}")))?;
    Ok(jpeg_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(width: u32, height: u32) -> MonitorBounds {
        MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width,
            height,
        }
    }

    fn bounds(origin_x: i32, origin_y: i32, width: u32, height: u32) -> MonitorBounds {
        MonitorBounds {
            origin_x,
            origin_y,
            width,
            height,
        }
    }

    fn raw_frame(
        monitor_bounds: MonitorBounds,
        width: u32,
        height: u32,
        stride: usize,
        format: FrameFormat,
    ) -> RawFrame {
        let mut data = vec![0u8; stride.saturating_mul(height as usize)];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let offset = y * stride + x * 4;
                let r = ((x * 3) % 256) as u8;
                let g = ((y * 5) % 256) as u8;
                let b = ((x + y) % 256) as u8;
                if format == FrameFormat::Bgra8 {
                    data[offset] = b;
                    data[offset + 1] = g;
                    data[offset + 2] = r;
                } else {
                    data[offset] = r;
                    data[offset + 1] = g;
                    data[offset + 2] = b;
                }
                data[offset + 3] = 255;
            }
        }
        RawFrame {
            bounds: monitor_bounds,
            width,
            height,
            stride_bytes: stride,
            format,
            captured_at_ms: 42,
            data,
        }
    }

    fn jpeg_dimensions(jpeg: &[u8]) -> Option<(u16, u16)> {
        if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
            return None;
        }
        let mut offset = 2usize;
        while offset + 1 < jpeg.len() {
            if jpeg[offset] != 0xFF {
                offset += 1;
                continue;
            }
            let marker = jpeg[offset + 1];
            offset += 2;
            if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if offset + 2 > jpeg.len() {
                return None;
            }
            let length = usize::from(u16::from_be_bytes([jpeg[offset], jpeg[offset + 1]]));
            if length < 2 || offset + length > jpeg.len() {
                return None;
            }
            if (0xC0..=0xC3).contains(&marker) && length >= 7 {
                let height = u16::from_be_bytes([jpeg[offset + 3], jpeg[offset + 4]]);
                let width = u16::from_be_bytes([jpeg[offset + 5], jpeg[offset + 6]]);
                return Some((width, height));
            }
            offset += length;
        }
        None
    }

    fn assert_valid_jpeg(jpeg: &[u8]) {
        assert!(jpeg.len() > 4);
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn crops_and_upscales_small_region_by_two() {
        let frame = raw_frame(monitor(320, 200), 320, 200, 320 * 4, FrameFormat::Bgra8);
        let encoded = crop_and_annotate_region(
            &frame,
            monitor(320, 200),
            bounds(40, 30, 100, 50),
            &[],
            ZoomEncodeOptions::default(),
        )
        .expect("zoom should succeed");
        assert_eq!(encoded.crop_bounds, bounds(40, 30, 100, 50));
        assert_eq!(encoded.output_width, 200);
        assert_eq!(encoded.output_height, 100);
        assert_eq!(encoded.rendered_marks, 0);
        assert_valid_jpeg(&encoded.jpeg_bytes);
        assert_eq!(jpeg_dimensions(&encoded.jpeg_bytes), Some((200, 100)));

        // Disabling upscaling keeps the crop dimensions.
        let encoded_no_upscale = crop_and_annotate_region(
            &frame,
            monitor(320, 200),
            bounds(40, 30, 100, 50),
            &[],
            ZoomEncodeOptions {
                upscale_small_regions: false,
                ..ZoomEncodeOptions::default()
            },
        )
        .expect("no-upscale zoom should succeed");
        assert_eq!(encoded_no_upscale.output_width, 100);
        assert_eq!(encoded_no_upscale.output_height, 50);
        assert_eq!(
            jpeg_dimensions(&encoded_no_upscale.jpeg_bytes),
            Some((100, 50))
        );
    }

    #[test]
    fn downscales_large_region_to_max_edge() {
        let frame = raw_frame(
            monitor(1600, 1000),
            1600,
            1000,
            1600 * 4,
            FrameFormat::Bgra8,
        );
        let encoded = crop_and_annotate_region(
            &frame,
            monitor(1600, 1000),
            bounds(100, 50, 1200, 800),
            &[],
            ZoomEncodeOptions {
                max_edge: 1024,
                upscale_small_regions: true,
                jpeg_quality: 85,
            },
        )
        .expect("large region should downscale");
        assert_eq!(encoded.crop_bounds, bounds(100, 50, 1200, 800));
        assert_eq!(encoded.output_width, 1024);
        assert_eq!(encoded.output_height, 683);
        assert_eq!(jpeg_dimensions(&encoded.jpeg_bytes), Some((1024, 683)));
        assert_valid_jpeg(&encoded.jpeg_bytes);
    }

    #[test]
    fn negative_origin_monitor_clamps_and_maps_coordinates() {
        let monitor_bounds = bounds(-1920, -200, 1920, 1080);
        let frame = raw_frame(monitor_bounds, 1920, 1080, 1920 * 4, FrameFormat::Bgra8);
        // Requested region extends above/right of the monitor and is clamped.
        let encoded = crop_and_annotate_region(
            &frame,
            monitor_bounds,
            bounds(-1800, -260, 220, 160),
            &[SomMark {
                id: 7,
                bounds: bounds(-1700, -150, 80, 40),
            }],
            ZoomEncodeOptions {
                upscale_small_regions: false,
                ..ZoomEncodeOptions::default()
            },
        )
        .expect("negative origin crop should succeed");
        assert_eq!(encoded.crop_bounds, bounds(-1800, -200, 220, 100));
        assert_eq!(encoded.output_width, 220);
        assert_eq!(encoded.output_height, 100);
        assert_eq!(encoded.rendered_marks, 1);
        assert_eq!(jpeg_dimensions(&encoded.jpeg_bytes), Some((220, 100)));

        // A mark completely outside the clamped crop is not rendered.
        let outside = crop_and_annotate_region(
            &frame,
            monitor_bounds,
            bounds(-200, 0, 150, 100),
            &[SomMark {
                id: 1,
                bounds: bounds(-800, 0, 50, 50),
            }],
            ZoomEncodeOptions::default(),
        )
        .expect("crop inside monitor should succeed");
        assert_eq!(outside.crop_bounds, bounds(-200, 0, 150, 100));
        assert_eq!(outside.rendered_marks, 0);
    }

    #[test]
    fn som_borders_and_digit_labels_change_pixels_and_encode_valid_jpeg() {
        let width = 200u32;
        let height = 120u32;
        let mut rgb = vec![0u8; (width * height * 3) as usize];
        let crop = bounds(0, 0, 200, 120);
        let marks = [
            SomMark {
                id: 1,
                bounds: bounds(20, 30, 60, 40),
            },
            SomMark {
                id: 12,
                bounds: bounds(120, 60, 40, 36),
            },
            SomMark {
                id: 99,
                bounds: bounds(400, 400, 20, 20),
            },
        ];
        let rendered = render_som_marks(&mut rgb, width, height, crop, &marks);
        assert_eq!(rendered, 2);
        let pixel = |x: usize, y: usize| -> [u8; 3] {
            let offset = (y * width as usize + x) * 3;
            [rgb[offset], rgb[offset + 1], rgb[offset + 2]]
        };
        // Mark 1 uses palette color 0 on its 2px border.
        assert_eq!(pixel(20, 30), SOM_PALETTE[0]);
        assert_eq!(pixel(21, 55), SOM_PALETTE[0]);
        // Mark 12 uses palette color 1 and has digit label pixels.
        assert_eq!(pixel(120, 60), SOM_PALETTE[1]);
        let label_has_white = (0..70).any(|x| (0..30).any(|y| pixel(x, y) == [255, 255, 255]));
        assert!(label_has_white, "digit label should draw white pixels");
        let label_has_dark = (0..70)
            .any(|x| (0..30).any(|y| pixel(x, y) != [0, 0, 0] && pixel(x, y) != SOM_PALETTE[0]));
        assert!(label_has_dark, "label background should be painted");

        let jpeg = encode_rgb_jpeg(&rgb, width, height, 85).expect("jpeg encode");
        assert_valid_jpeg(&jpeg);
        assert_eq!(jpeg_dimensions(&jpeg), Some((200, 120)));

        // Quality is clamped into the documented 40..=95 range.
        let low = encode_rgb_jpeg(&rgb, width, height, 1).expect("low quality");
        let high = encode_rgb_jpeg(&rgb, width, height, 100).expect("high quality");
        assert_valid_jpeg(&low);
        assert_valid_jpeg(&high);
    }

    #[test]
    fn small_mark_labels_stay_inside_the_image() {
        let width = 60u32;
        let height = 40u32;
        let mut rgb = vec![0u8; (width * height * 3) as usize];
        let marks = [
            SomMark {
                id: 8,
                bounds: bounds(0, 0, 18, 18),
            },
            SomMark {
                id: 123,
                bounds: bounds(42, 22, 18, 18),
            },
        ];
        let rendered = render_som_marks(&mut rgb, width, height, bounds(0, 0, 60, 40), &marks);
        assert_eq!(rendered, 2);
        assert!(rgb.as_chunks::<3>().0.contains(&[255, 255, 255]));
    }

    #[test]
    fn invalid_inputs_return_errors_without_panicking() {
        let frame = raw_frame(monitor(64, 64), 64, 64, 64 * 4, FrameFormat::Bgra8);
        // Zero-sized request.
        assert!(matches!(
            crop_and_annotate_region(
                &frame,
                monitor(64, 64),
                bounds(0, 0, 0, 10),
                &[],
                ZoomEncodeOptions::default()
            ),
            Err(CaptureError::InvalidArgument(_))
        ));
        // Completely outside the monitor.
        assert!(matches!(
            crop_and_annotate_region(
                &frame,
                monitor(64, 64),
                bounds(200, 200, 50, 50),
                &[],
                ZoomEncodeOptions::default()
            ),
            Err(CaptureError::InvalidArgument(_))
        ));
        // Intersection smaller than the minimum side (8px).
        assert!(matches!(
            crop_and_annotate_region(
                &frame,
                monitor(64, 64),
                bounds(60, 60, 40, 40),
                &[],
                ZoomEncodeOptions::default()
            ),
            Err(CaptureError::InvalidArgument(_))
        ));
        // Zero max_edge.
        assert!(matches!(
            crop_and_annotate_region(
                &frame,
                monitor(64, 64),
                bounds(0, 0, 32, 32),
                &[],
                ZoomEncodeOptions {
                    max_edge: 0,
                    ..ZoomEncodeOptions::default()
                }
            ),
            Err(CaptureError::InvalidArgument(_))
        ));
        // Wrong frame format.
        let jpeg_frame = RawFrame {
            format: FrameFormat::Jpeg,
            ..raw_frame(monitor(64, 64), 64, 64, 64 * 4, FrameFormat::Bgra8)
        };
        assert!(matches!(
            crop_and_annotate_region(
                &jpeg_frame,
                monitor(64, 64),
                bounds(0, 0, 32, 32),
                &[],
                ZoomEncodeOptions::default()
            ),
            Err(CaptureError::Unsupported(_))
        ));
        // Truncated buffer / bad stride / zero dimensions.
        let mut truncated = raw_frame(monitor(64, 64), 64, 64, 64 * 4, FrameFormat::Bgra8);
        truncated.data.truncate(100);
        assert!(crop_and_annotate_region(
            &truncated,
            monitor(64, 64),
            bounds(0, 0, 32, 32),
            &[],
            ZoomEncodeOptions::default()
        )
        .is_err());
        let mut bad_stride = raw_frame(monitor(64, 64), 64, 64, 64 * 4, FrameFormat::Bgra8);
        bad_stride.stride_bytes = 64;
        assert!(crop_and_annotate_region(
            &bad_stride,
            monitor(64, 64),
            bounds(0, 0, 32, 32),
            &[],
            ZoomEncodeOptions::default()
        )
        .is_err());
        let empty = raw_frame(monitor(0, 0), 0, 0, 0, FrameFormat::Bgra8);
        assert!(crop_and_annotate_region(
            &empty,
            monitor(0, 0),
            bounds(0, 0, 32, 32),
            &[],
            ZoomEncodeOptions::default()
        )
        .is_err());
    }

    #[test]
    fn respects_padded_stride_and_rgba_frames() {
        let stride = 100 * 4 + 52;
        let frame = raw_frame(monitor(100, 80), 100, 80, stride, FrameFormat::Rgba8);
        let encoded = crop_and_annotate_region(
            &frame,
            monitor(100, 80),
            bounds(0, 0, 32, 24),
            &[],
            ZoomEncodeOptions {
                upscale_small_regions: false,
                ..ZoomEncodeOptions::default()
            },
        )
        .expect("padded RGBA frame should crop");
        assert_eq!(encoded.crop_bounds, bounds(0, 0, 32, 24));
        assert_eq!(encoded.output_width, 32);
        assert_eq!(encoded.output_height, 24);
        assert_eq!(jpeg_dimensions(&encoded.jpeg_bytes), Some((32, 24)));
    }

    #[test]
    fn full_hd_monitor_smoke_crop_600x900_with_forty_marks() {
        let monitor_bounds = monitor(2560, 1600);
        let frame = raw_frame(monitor_bounds, 2560, 1600, 2560 * 4, FrameFormat::Bgra8);
        let crop = bounds(800, 300, 600, 900);
        let marks: Vec<SomMark> = (0..40)
            .map(|index| SomMark {
                id: index + 1,
                bounds: bounds(
                    820 + (index as i32 % 8) * 70,
                    330 + (index as i32 / 8) * 170,
                    48,
                    36,
                ),
            })
            .collect();
        let encoded = crop_and_annotate_region(
            &frame,
            monitor_bounds,
            crop,
            &marks,
            ZoomEncodeOptions::default(),
        )
        .expect("smoke crop should encode");
        assert_eq!(encoded.crop_bounds, crop);
        assert_eq!(encoded.output_width, 600);
        assert_eq!(encoded.output_height, 900);
        assert_eq!(encoded.rendered_marks, 40);
        assert_valid_jpeg(&encoded.jpeg_bytes);
        assert_eq!(jpeg_dimensions(&encoded.jpeg_bytes), Some((600, 900)));
        assert!(encoded.jpeg_bytes.len() > 1024);
        let debug = format!("{encoded:?}");
        assert!(debug.contains("jpeg_bytes_len"));
        assert!(!debug.contains("\\u{0}"));
    }
}
