//! Vendor-neutral asynchronous visual grounding provider contract.
//!
//! Grounding providers locate a UI target described in natural language
//! inside a high-resolution screenshot and return normalized coordinates
//! plus an optional bounding box.

use std::fmt;

use crate::error::ProviderError;
use crate::realtime::{BoxFuture, TokenUsage};

/// A point in the provider's normalized coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedPoint {
    /// Horizontal coordinate in `[0, coord_scale]`.
    pub x: f64,
    /// Vertical coordinate in `[0, coord_scale]`.
    pub y: f64,
}

/// Bounding box in the provider's normalized coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundingBBox {
    /// Left edge in `[0, coord_scale]`.
    pub x_min: f64,
    /// Top edge in `[0, coord_scale]`.
    pub y_min: f64,
    /// Right edge in `[0, coord_scale]`.
    pub x_max: f64,
    /// Bottom edge in `[0, coord_scale]`.
    pub y_max: f64,
}

impl GroundingBBox {
    /// Center of the box, suitable as a clickable target point.
    pub fn center(&self) -> NormalizedPoint {
        NormalizedPoint {
            x: (self.x_min + self.x_max) / 2.0,
            y: (self.y_min + self.y_max) / 2.0,
        }
    }
}

/// Input for a visual grounding request.
///
/// The JPEG payload is never printed: the manual `Debug` implementation
/// only reports its byte length.
#[derive(Clone, PartialEq, Eq)]
pub struct GroundingRequest {
    /// High-resolution source screenshot as JPEG bytes.
    pub image_jpeg: Vec<u8>,
    /// Width of the supplied image in physical pixels.
    pub image_width: u32,
    /// Height of the supplied image in physical pixels.
    pub image_height: u32,
    /// Natural-language description of the UI target.
    pub target_description: String,
    /// Optional foreground window context.
    pub window_context: Option<String>,
}

impl fmt::Debug for GroundingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroundingRequest")
            .field("image_jpeg_bytes", &self.image_jpeg.len())
            .field("image_width", &self.image_width)
            .field("image_height", &self.image_height)
            .field("target_description", &self.target_description)
            .field("window_context", &self.window_context)
            .finish()
    }
}

/// Result of a visual grounding request.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundingResult {
    /// Normalized target point in `[0, coord_scale]`.
    pub point: NormalizedPoint,
    /// Optional normalized bounding box around the target.
    pub bbox: Option<GroundingBBox>,
    /// Normalization range used by the provider (typically `1000.0`).
    pub coord_scale: f64,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Optional raw text returned by the model.
    pub raw_text: Option<String>,
    /// Token usage reported for the request, when available.
    pub usage: Option<TokenUsage>,
}

/// Locates a described UI target inside a screenshot.
///
/// The contract mirrors [`crate::realtime::RealtimeProvider`]: providers
/// must be sendable and shareable, and return boxed futures so the trait
/// stays object-safe without proc macros.
pub trait GroundingProvider: Send + Sync {
    /// Provider instance name from configuration.
    fn provider_name(&self) -> &str;

    /// Model identifier configured for this provider.
    fn model_name(&self) -> &str;

    /// Locate the requested target in the supplied image.
    fn ground<'a>(
        &'a self,
        request: &'a GroundingRequest,
    ) -> BoxFuture<'a, Result<GroundingResult, ProviderError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_debug_hides_jpeg_bytes() {
        let request = GroundingRequest {
            image_jpeg: vec![0xFF, 0xD8, 0x11, 0x22, 0xFF, 0xD9],
            image_width: 1920,
            image_height: 1080,
            target_description: "关闭按钮".to_owned(),
            window_context: Some("设置 - Chrome".to_owned()),
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("image_jpeg_bytes: 6"));
        assert!(!debug.contains("255, 216"));
        assert!(debug.contains("target_description"));
        assert!(debug.contains("window_context"));
    }

    #[test]
    fn bbox_center_is_midpoint() {
        let bbox = GroundingBBox {
            x_min: 100.0,
            y_min: 80.0,
            x_max: 300.0,
            y_max: 260.0,
        };
        assert_eq!(bbox.center(), NormalizedPoint { x: 200.0, y: 170.0 });
    }
}
