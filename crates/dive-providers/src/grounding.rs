use crate::error::ProviderError;

/// A point in the provider's normalized coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedPoint {
    /// Horizontal coordinate in `[0, coord_scale]`.
    pub x: f64,
    /// Vertical coordinate in `[0, coord_scale]`.
    pub y: f64,
}

/// Input for a visual grounding request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroundingRequest {
    /// Width of the supplied image in physical pixels.
    pub image_width: u32,
    /// Height of the supplied image in physical pixels.
    pub image_height: u32,
    /// Natural-language description of the UI target.
    pub target_description: String,
    /// Optional foreground window context.
    pub window_context: Option<String>,
}

/// Result of a visual grounding request.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundingResult {
    /// Normalized target point in `[0, coord_scale]`.
    pub point: NormalizedPoint,
    /// Normalization range used by the provider (typically `1000.0`).
    pub coord_scale: f64,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Optional raw text returned by the model.
    pub raw_text: Option<String>,
}

/// Locates a described UI target inside a screenshot.
///
/// Phase 2 implements this trait for OpenAI-compatible grounding models.
pub trait GroundingProvider {
    /// Provider instance name from configuration.
    fn provider_name(&self) -> &str;

    /// Locate the requested target in the supplied image.
    fn ground(&self, request: &GroundingRequest) -> Result<GroundingResult, ProviderError>;
}
