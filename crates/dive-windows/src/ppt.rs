//! Platform-independent PowerPoint live-editing contracts and color helpers.
//!
//! The Windows PowerPoint COM (`PowerPoint.Application`) implementation lives
//! in `win32::ppt`; this module owns the serializable object-tree snapshots,
//! declarative edit operation requests and strict OLE `COLORREF` conversions
//! so they can be tested on any platform.

use serde::{Deserialize, Serialize};

use crate::error::WindowsError;

/// Maximum number of edit operations accepted in one PowerPoint edit request.
pub const PPT_MAX_EDIT_OPS: usize = 30;
/// Maximum number of gradient stops accepted in one gradient specification.
pub const PPT_MAX_GRADIENT_STOPS: usize = 6;
/// Minimum number of gradient stops required in one gradient specification.
pub const PPT_MIN_GRADIENT_STOPS: usize = 2;
/// Maximum number of characters retained for a shape's text preview.
pub const PPT_SHAPE_TEXT_MAX_CHARS: usize = 1000;

/// Snapshot of the currently targeted PowerPoint slide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptSlideSnapshot {
    pub presentation_name: String,
    pub slide_count: u32,
    /// 1-based slide index of the inspected slide.
    pub slide_index: u32,
    pub slide_width_pt: f64,
    pub slide_height_pt: f64,
    /// `"solid"`, `"gradient"`, `"picture"`, `"master_default"` or `"other"`.
    pub background_fill_type: String,
    pub background_color_hex: Option<String>,
    pub shapes: Vec<PptShapeInfo>,
}

/// Stable metadata for one shape on a slide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptShapeInfo {
    /// PowerPoint COM `Shape.Id`, stable within the presentation.
    pub shape_id: i32,
    pub name: String,
    /// `"placeholder"`, `"textbox"`, `"autoshape"`, `"picture"`, `"table"`,
    /// `"group"` or `"other"`.
    pub shape_type: String,
    pub left_pt: f64,
    pub top_pt: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    pub text: Option<String>,
    pub font_name: Option<String>,
    pub font_size_pt: Option<f64>,
    pub font_bold: Option<bool>,
    pub font_color_hex: Option<String>,
    pub fill_visible: Option<bool>,
    pub fill_color_hex: Option<String>,
}

/// Declarative edit request targeting one slide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptEditRequest {
    /// 1-based slide index; `None` targets the active slide.
    pub slide_index: Option<u32>,
    /// Launch a visible empty presentation when PowerPoint is not running.
    #[serde(default = "default_auto_launch")]
    pub auto_launch: bool,
    /// Operations executed in order (at most [`PPT_MAX_EDIT_OPS`]).
    pub operations: Vec<PptEditOp>,
}

const fn default_auto_launch() -> bool {
    true
}

impl Default for PptEditRequest {
    fn default() -> Self {
        Self {
            slide_index: None,
            auto_launch: true,
            operations: Vec::new(),
        }
    }
}

/// Gradient style for slide background fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PptGradientStyle {
    Linear,
    Radial,
}

/// One color stop in a gradient fill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptGradientStop {
    /// Position in `0.0..=1.0`.
    pub position: f64,
    /// `#RRGGBB` / `RRGGBB` / `#RGB`.
    pub color_hex: String,
}

/// Gradient background specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptGradientSpec {
    pub style: PptGradientStyle,
    pub angle_deg: Option<f64>,
    pub stops: Vec<PptGradientStop>,
}

/// Paragraph alignment for shape text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PptTextAlign {
    Left,
    Center,
    Right,
    Justify,
}

/// Auto-shape kinds supported by declarative edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PptShapeKind {
    Rectangle,
    RoundedRectangle,
    Oval,
    Line,
    RightArrow,
    Chevron,
}

/// Z-order command for a shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PptZOrder {
    BringToFront,
    SendToBack,
}

/// Slide layout for newly inserted slides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PptSlideLayout {
    Blank,
    Title,
    TitleContent,
}

/// One atomic PowerPoint edit operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PptEditOp {
    SetBackground {
        color_hex: Option<String>,
        gradient: Option<PptGradientSpec>,
    },
    UpdateShape {
        shape_id: Option<i32>,
        shape_name: Option<String>,
        text: Option<String>,
        font_name: Option<String>,
        font_size_pt: Option<f64>,
        bold: Option<bool>,
        italic: Option<bool>,
        font_color_hex: Option<String>,
        align: Option<PptTextAlign>,
        left_pt: Option<f64>,
        top_pt: Option<f64>,
        width_pt: Option<f64>,
        height_pt: Option<f64>,
        /// Hex color or `"none"` to clear/hide the fill.
        fill_color_hex: Option<String>,
        fill_transparency: Option<f64>,
        /// Hex color or `"none"` to hide the border.
        line_color_hex: Option<String>,
        line_weight_pt: Option<f64>,
        shadow: Option<bool>,
        z_order: Option<PptZOrder>,
    },
    AddTextbox {
        text: String,
        left_pt: f64,
        top_pt: f64,
        width_pt: f64,
        height_pt: f64,
        font_name: Option<String>,
        font_size_pt: Option<f64>,
        bold: Option<bool>,
        italic: Option<bool>,
        font_color_hex: Option<String>,
        align: Option<PptTextAlign>,
        fill_color_hex: Option<String>,
        fill_transparency: Option<f64>,
        line_color_hex: Option<String>,
        line_weight_pt: Option<f64>,
        z_order: Option<PptZOrder>,
    },
    AddShape {
        kind: PptShapeKind,
        left_pt: f64,
        top_pt: f64,
        width_pt: f64,
        height_pt: f64,
        text: Option<String>,
        font_name: Option<String>,
        font_size_pt: Option<f64>,
        bold: Option<bool>,
        #[serde(default)]
        italic: Option<bool>,
        font_color_hex: Option<String>,
        align: Option<PptTextAlign>,
        fill_color_hex: Option<String>,
        fill_transparency: Option<f64>,
        line_color_hex: Option<String>,
        line_weight_pt: Option<f64>,
        shadow: Option<bool>,
        z_order: Option<PptZOrder>,
    },
    AddImage {
        path: String,
        left_pt: f64,
        top_pt: f64,
        width_pt: Option<f64>,
        height_pt: Option<f64>,
        z_order: Option<PptZOrder>,
    },
    DeleteShape {
        shape_id: Option<i32>,
        shape_name: Option<String>,
    },
    AddSlide {
        layout: Option<PptSlideLayout>,
        select: bool,
    },
    SelectSlide {
        slide_index: u32,
    },
}

impl PptEditOp {
    /// Stable snake_case operation label used in edit reports.
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::SetBackground { .. } => "set_background",
            Self::UpdateShape { .. } => "update_shape",
            Self::AddTextbox { .. } => "add_textbox",
            Self::AddShape { .. } => "add_shape",
            Self::AddImage { .. } => "add_image",
            Self::DeleteShape { .. } => "delete_shape",
            Self::AddSlide { .. } => "add_slide",
            Self::SelectSlide { .. } => "select_slide",
        }
    }

    /// Validate arguments before touching live COM state.
    pub fn validate(&self) -> Result<(), WindowsError> {
        match self {
            Self::SetBackground {
                color_hex,
                gradient,
            } => {
                match (color_hex, gradient) {
                    (None, None) => {
                        return Err(invalid_input(
                            "SetBackground requires color_hex or gradient",
                        ));
                    }
                    (Some(_), Some(_)) => {
                        return Err(invalid_input(
                            "SetBackground requires exactly one of color_hex or gradient",
                        ));
                    }
                    _ => {}
                }
                if let Some(color) = color_hex {
                    parse_hex_to_ole_color(color)?;
                }
                if let Some(gradient) = gradient {
                    validate_gradient(gradient)?;
                }
                Ok(())
            }
            Self::UpdateShape {
                shape_id,
                shape_name,
                text,
                font_name,
                font_size_pt,
                bold,
                italic,
                font_color_hex,
                align,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                fill_color_hex,
                fill_transparency,
                line_color_hex,
                line_weight_pt,
                shadow,
                z_order,
            } => {
                validate_shape_selector(*shape_id, shape_name.as_deref())?;
                let has_update = text.is_some()
                    || font_name.is_some()
                    || font_size_pt.is_some()
                    || bold.is_some()
                    || italic.is_some()
                    || font_color_hex.is_some()
                    || align.is_some()
                    || left_pt.is_some()
                    || top_pt.is_some()
                    || width_pt.is_some()
                    || height_pt.is_some()
                    || fill_color_hex.is_some()
                    || fill_transparency.is_some()
                    || line_color_hex.is_some()
                    || line_weight_pt.is_some()
                    || shadow.is_some()
                    || z_order.is_some();
                if !has_update {
                    return Err(invalid_input(
                        "UpdateShape requires at least one field to update",
                    ));
                }
                if let Some(size) = font_size_pt {
                    validate_positive_finite("font_size_pt", *size)?;
                }
                if let Some(color) = font_color_hex {
                    parse_hex_to_ole_color(color)?;
                }
                for (label, value) in [
                    ("left_pt", left_pt),
                    ("top_pt", top_pt),
                    ("width_pt", width_pt),
                    ("height_pt", height_pt),
                ] {
                    if let Some(value) = value {
                        validate_finite(label, *value)?;
                    }
                }
                if let Some(value) = width_pt {
                    if *value < 0.0 {
                        return Err(invalid_input("width_pt must not be negative"));
                    }
                }
                if let Some(value) = height_pt {
                    if *value < 0.0 {
                        return Err(invalid_input("height_pt must not be negative"));
                    }
                }
                if let Some(color) = fill_color_hex {
                    validate_paint_color(color)?;
                }
                if let Some(transparency) = fill_transparency {
                    validate_unit_interval("fill_transparency", *transparency)?;
                }
                if let Some(color) = line_color_hex {
                    validate_paint_color(color)?;
                }
                if let Some(weight) = line_weight_pt {
                    if !weight.is_finite() || *weight < 0.0 {
                        return Err(invalid_input(
                            "line_weight_pt must be a finite non-negative number",
                        ));
                    }
                }
                Ok(())
            }
            Self::AddTextbox {
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                font_size_pt,
                font_color_hex,
                fill_color_hex,
                fill_transparency,
                line_color_hex,
                line_weight_pt,
                ..
            } => {
                validate_geometry(*left_pt, *top_pt, *width_pt, *height_pt, true)?;
                validate_text_style_inputs(
                    *font_size_pt,
                    font_color_hex.as_deref(),
                    fill_color_hex.as_deref(),
                    *fill_transparency,
                    line_color_hex.as_deref(),
                    *line_weight_pt,
                )
            }
            Self::AddShape {
                kind,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                font_size_pt,
                font_color_hex,
                fill_color_hex,
                fill_transparency,
                line_color_hex,
                line_weight_pt,
                ..
            } => {
                validate_geometry(
                    *left_pt,
                    *top_pt,
                    *width_pt,
                    *height_pt,
                    *kind != PptShapeKind::Line,
                )?;
                validate_text_style_inputs(
                    *font_size_pt,
                    font_color_hex.as_deref(),
                    fill_color_hex.as_deref(),
                    *fill_transparency,
                    line_color_hex.as_deref(),
                    *line_weight_pt,
                )
            }
            Self::AddImage {
                path,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                ..
            } => {
                if path.trim().is_empty() {
                    return Err(invalid_input("AddImage requires a non-empty path"));
                }
                validate_finite("left_pt", *left_pt)?;
                validate_finite("top_pt", *top_pt)?;
                if let Some(width) = width_pt {
                    validate_positive_finite("width_pt", *width)?;
                }
                if let Some(height) = height_pt {
                    validate_positive_finite("height_pt", *height)?;
                }
                Ok(())
            }
            Self::DeleteShape {
                shape_id,
                shape_name,
            } => validate_shape_selector(*shape_id, shape_name.as_deref()),
            Self::AddSlide { .. } => Ok(()),
            Self::SelectSlide { slide_index } => {
                if *slide_index == 0 {
                    return Err(invalid_input("slide_index must be 1-based and non-zero"));
                }
                Ok(())
            }
        }
    }
}

impl PptEditRequest {
    /// Validate overall request limits and every operation.
    pub fn validate(&self) -> Result<(), WindowsError> {
        if let Some(index) = self.slide_index {
            if index == 0 {
                return Err(invalid_input("slide_index must be 1-based and non-zero"));
            }
        }
        if self.operations.is_empty() {
            return Err(invalid_input(
                "PowerPoint edit requests require at least one operation",
            ));
        }
        if self.operations.len() > PPT_MAX_EDIT_OPS {
            return Err(invalid_input(format!(
                "too many PowerPoint edit operations: {} (max {PPT_MAX_EDIT_OPS})",
                self.operations.len()
            )));
        }
        for operation in &self.operations {
            operation.validate()?;
        }
        Ok(())
    }
}

/// Result of one edit operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptEditOpResult {
    pub op: String,
    pub ok: bool,
    pub shape_id: Option<i32>,
    pub message: Option<String>,
}

/// Result of an applied edit batch plus the refreshed slide snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PptEditReport {
    pub applied_ops: usize,
    pub results: Vec<PptEditOpResult>,
    pub slide: PptSlideSnapshot,
}

fn invalid_input(message: impl Into<String>) -> WindowsError {
    WindowsError::InvalidInput(message.into())
}

fn validate_finite(label: &str, value: f64) -> Result<(), WindowsError> {
    if !value.is_finite() {
        return Err(invalid_input(format!("{label} must be finite")));
    }
    Ok(())
}

fn validate_positive_finite(label: &str, value: f64) -> Result<(), WindowsError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(invalid_input(format!(
            "{label} must be a finite positive number"
        )));
    }
    Ok(())
}

fn validate_unit_interval(label: &str, value: f64) -> Result<(), WindowsError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(invalid_input(format!(
            "{label} must be a finite number between 0.0 and 1.0"
        )));
    }
    Ok(())
}

fn validate_geometry(
    left_pt: f64,
    top_pt: f64,
    width_pt: f64,
    height_pt: f64,
    require_positive_size: bool,
) -> Result<(), WindowsError> {
    validate_finite("left_pt", left_pt)?;
    validate_finite("top_pt", top_pt)?;
    validate_finite("width_pt", width_pt)?;
    validate_finite("height_pt", height_pt)?;
    if require_positive_size && (width_pt <= 0.0 || height_pt <= 0.0) {
        return Err(invalid_input(
            "width_pt and height_pt must be positive for this shape",
        ));
    }
    Ok(())
}

fn validate_paint_color(color: &str) -> Result<(), WindowsError> {
    if is_none_color(color) {
        return Ok(());
    }
    parse_hex_to_ole_color(color).map(|_| ())
}

fn validate_text_style_inputs(
    font_size_pt: Option<f64>,
    font_color_hex: Option<&str>,
    fill_color_hex: Option<&str>,
    fill_transparency: Option<f64>,
    line_color_hex: Option<&str>,
    line_weight_pt: Option<f64>,
) -> Result<(), WindowsError> {
    if let Some(size) = font_size_pt {
        validate_positive_finite("font_size_pt", size)?;
    }
    if let Some(color) = font_color_hex {
        parse_hex_to_ole_color(color)?;
    }
    if let Some(color) = fill_color_hex {
        validate_paint_color(color)?;
    }
    if let Some(transparency) = fill_transparency {
        validate_unit_interval("fill_transparency", transparency)?;
    }
    if let Some(color) = line_color_hex {
        validate_paint_color(color)?;
    }
    if let Some(weight) = line_weight_pt {
        if !weight.is_finite() || weight < 0.0 {
            return Err(invalid_input(
                "line_weight_pt must be a finite non-negative number",
            ));
        }
    }
    Ok(())
}

fn validate_shape_selector(
    shape_id: Option<i32>,
    shape_name: Option<&str>,
) -> Result<(), WindowsError> {
    let has_name = shape_name.is_some_and(|name| !name.trim().is_empty());
    if shape_id.is_none() && !has_name {
        return Err(invalid_input(
            "shape_id or non-empty shape_name is required",
        ));
    }
    Ok(())
}

fn validate_gradient(gradient: &PptGradientSpec) -> Result<(), WindowsError> {
    if !(PPT_MIN_GRADIENT_STOPS..=PPT_MAX_GRADIENT_STOPS).contains(&gradient.stops.len()) {
        return Err(invalid_input(format!(
            "gradient stops must contain between {PPT_MIN_GRADIENT_STOPS} and {PPT_MAX_GRADIENT_STOPS} entries"
        )));
    }
    if let Some(angle) = gradient.angle_deg {
        validate_finite("gradient angle_deg", angle)?;
    }
    for stop in &gradient.stops {
        validate_unit_interval("gradient stop position", stop.position)?;
        parse_hex_to_ole_color(&stop.color_hex)?;
    }
    Ok(())
}

/// Whether a paint color token is the special `"none"` marker.
pub fn is_none_color(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("none")
}

/// Parse `#RRGGBB` / `RRGGBB` / `#RGB` into an OLE `COLORREF`.
///
/// OLE `COLORREF` is `0x00BBGGRR` (red in the low byte), deliberately the
/// reverse of HTML `#RRGGBB`; e.g. `#6E1111` becomes `0x0011116E`.
pub fn parse_hex_to_ole_color(hex: &str) -> Result<i32, WindowsError> {
    let trimmed = hex.trim();
    let body = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !body.is_ascii() {
        return Err(invalid_input(format!(
            "invalid hex color `{hex}`: expected ASCII #RRGGBB, RRGGBB or #RGB"
        )));
    }
    let (r, g, b) = match body.len() {
        6 => {
            let r = parse_hex_byte(&body[0..2])?;
            let g = parse_hex_byte(&body[2..4])?;
            let b = parse_hex_byte(&body[4..6])?;
            (r, g, b)
        }
        3 => {
            let r = parse_hex_nibble_byte(&body[0..1])?;
            let g = parse_hex_nibble_byte(&body[1..2])?;
            let b = parse_hex_nibble_byte(&body[2..3])?;
            (r, g, b)
        }
        _ => {
            return Err(invalid_input(format!(
                "invalid hex color `{hex}`: expected #RRGGBB, RRGGBB or #RGB"
            )))
        }
    };
    Ok(i32::from(r) | (i32::from(g) << 8) | (i32::from(b) << 16))
}

fn parse_hex_byte(part: &str) -> Result<u8, WindowsError> {
    u8::from_str_radix(part, 16)
        .map_err(|_| invalid_input(format!("invalid hex color component `{part}`")))
}

fn parse_hex_nibble_byte(part: &str) -> Result<u8, WindowsError> {
    let nibble = u8::from_str_radix(part, 16)
        .map_err(|_| invalid_input(format!("invalid hex color shortcut `{part}`")))?;
    Ok((nibble << 4) | nibble)
}

/// Canonical message returned when PowerPoint is not running or has no active
/// presentation.
pub(crate) const NO_ACTIVE_POWERPOINT_MESSAGE: &str =
    "PowerPoint is not running or has no active presentation";

/// Whether a PowerPoint error means the Live COM bridge is unavailable
/// (unsupported platform, PowerPoint not running/no active presentation, or
/// COM class/server construction failure) rather than a runtime COM failure.
pub fn is_ppt_unavailable_error(error: &WindowsError) -> bool {
    match error {
        WindowsError::Unsupported(_) => true,
        WindowsError::Platform(message) => {
            message.contains(NO_ACTIVE_POWERPOINT_MESSAGE)
                || message.contains("CLSIDFromProgID")
                || message.contains("CoCreateInstance")
        }
        _ => false,
    }
}

/// Convert an OLE `COLORREF` (`0x00BBGGRR`) into uppercase `#RRGGBB`.
pub fn ole_color_to_hex(ole: i32) -> String {
    let r = (ole & 0xFF) as u8;
    let g = ((ole >> 8) & 0xFF) as u8;
    let b = ((ole >> 16) & 0xFF) as u8;
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// Platform-independent live PowerPoint bridge.
pub trait PptBridge: Send + Sync {
    /// Read-only inspection of one slide (or the active slide when `None`).
    fn inspect_slide(&self, slide_index: Option<u32>) -> Result<PptSlideSnapshot, WindowsError>;

    /// Apply declarative edit operations and return per-step results plus the
    /// refreshed slide snapshot.
    fn edit_slide(&self, request: &PptEditRequest) -> Result<PptEditReport, WindowsError>;
}

/// Placeholder bridge used on non-Windows platforms or when COM is absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedPptBridge;

impl PptBridge for UnsupportedPptBridge {
    fn inspect_slide(&self, _slide_index: Option<u32>) -> Result<PptSlideSnapshot, WindowsError> {
        Err(WindowsError::Unsupported(
            "PowerPoint COM bridge is only supported on Windows".to_owned(),
        ))
    }

    fn edit_slide(&self, _request: &PptEditRequest) -> Result<PptEditReport, WindowsError> {
        Err(WindowsError::Unsupported(
            "PowerPoint COM bridge is only supported on Windows".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_to_ole_color_is_bgr_not_rgb() {
        // #6E1111 -> OLE COLORREF 0x0011116E (R low byte, B high byte).
        assert_eq!(
            parse_hex_to_ole_color("#6E1111").expect("parse"),
            0x0011_116E
        );
        assert_eq!(
            parse_hex_to_ole_color("6E1111").expect("parse"),
            0x0011_116E
        );
        assert_eq!(
            parse_hex_to_ole_color("#FFFFFF").expect("parse"),
            0x00FF_FFFF
        );
        assert_eq!(parse_hex_to_ole_color("#000000").expect("parse"), 0);
        assert_eq!(
            parse_hex_to_ole_color("#123456").expect("parse"),
            0x0056_3412
        );
    }

    #[test]
    fn parse_hex_supports_shorthand_and_rejects_invalid_values() {
        assert_eq!(parse_hex_to_ole_color("#F0A").expect("parse"), 0x00AA_00FF);
        assert_eq!(parse_hex_to_ole_color("AbC").expect("parse"), 0x00CC_BBAA);
        for invalid in [
            "", "#", "#12", "#1234", "#12345", "#1234567", "#GGGGGG", "none",
        ] {
            let error = parse_hex_to_ole_color(invalid).expect_err("must reject invalid hex");
            assert!(
                matches!(error, WindowsError::InvalidInput(_)),
                "invalid `{invalid}` should be InvalidInput, got {error:?}"
            );
        }
    }

    #[test]
    fn parse_hex_rejects_non_ascii_without_panicking() {
        for invalid in [
            "红",
            "红色",
            "＃１２３",
            "🎨",
            "#红",
            "#红色",
            "红12",
            "１２３",
        ] {
            let error = parse_hex_to_ole_color(invalid).expect_err("non-ASCII must be rejected");
            assert!(
                matches!(error, WindowsError::InvalidInput(_)),
                "non-ASCII `{invalid}` should be InvalidInput, got {error:?}"
            );
        }
    }

    #[test]
    fn ppt_unavailable_error_classification_covers_attach_failures() {
        assert!(is_ppt_unavailable_error(&WindowsError::Unsupported(
            "unsupported".to_owned()
        )));
        assert!(is_ppt_unavailable_error(&WindowsError::Platform(
            NO_ACTIVE_POWERPOINT_MESSAGE.to_owned()
        )));
        assert!(is_ppt_unavailable_error(&WindowsError::Platform(
            "PowerPoint COM CLSIDFromProgID(PowerPoint.Application) failed: 0x800401F3".to_owned()
        )));
        assert!(is_ppt_unavailable_error(&WindowsError::Platform(
            "PowerPoint COM CoCreateInstance(PowerPoint.Application) failed: 0x80080005".to_owned()
        )));
        assert!(!is_ppt_unavailable_error(&WindowsError::Platform(
            "PowerPoint COM `Item` failed: member not found".to_owned()
        )));
        assert!(!is_ppt_unavailable_error(&WindowsError::InvalidInput(
            "bad color".to_owned()
        )));
    }

    #[test]
    fn ole_color_to_hex_roundtrips_parse() {
        for hex in ["#000000", "#FFFFFF", "#6E1111", "#123456", "#A1B2C3"] {
            let ole = parse_hex_to_ole_color(hex).expect("parse");
            assert_eq!(ole_color_to_hex(ole), hex);
        }
        assert_eq!(ole_color_to_hex(0x0011_116E), "#6E1111");
        assert_eq!(ole_color_to_hex(-1), "#FFFFFF");
        assert!(is_none_color("none"));
        assert!(is_none_color(" NONE "));
        assert!(!is_none_color("none1"));
    }

    fn sample_shape() -> PptShapeInfo {
        PptShapeInfo {
            shape_id: 4,
            name: "Title 1".to_owned(),
            shape_type: "textbox".to_owned(),
            left_pt: 72.0,
            top_pt: 48.0,
            width_pt: 800.0,
            height_pt: 120.0,
            text: Some("ClawerDive".to_owned()),
            font_name: Some("Microsoft YaHei".to_owned()),
            font_size_pt: Some(36.0),
            font_bold: Some(true),
            font_color_hex: Some("#FFD166".to_owned()),
            fill_visible: Some(false),
            fill_color_hex: None,
        }
    }

    fn sample_snapshot() -> PptSlideSnapshot {
        PptSlideSnapshot {
            presentation_name: "Demo.pptx".to_owned(),
            slide_count: 3,
            slide_index: 2,
            slide_width_pt: 960.0,
            slide_height_pt: 540.0,
            background_fill_type: "gradient".to_owned(),
            background_color_hex: Some("#6E1111".to_owned()),
            shapes: vec![sample_shape()],
        }
    }

    #[test]
    fn slide_snapshot_serializes_and_deserializes_roundtrip() {
        let snapshot = sample_snapshot();
        let json = serde_json::to_string(&snapshot).expect("serialize snapshot");
        assert!(json.contains("\"presentation_name\":\"Demo.pptx\""));
        assert!(json.contains("\"shape_type\":\"textbox\""));
        let restored: PptSlideSnapshot = serde_json::from_str(&json).expect("deserialize snapshot");
        assert_eq!(restored, snapshot);
    }

    #[test]
    fn edit_request_defaults_and_roundtrips_serialization() {
        let default_request = PptEditRequest::default();
        assert!(default_request.auto_launch);
        assert!(default_request.slide_index.is_none());
        assert!(default_request.operations.is_empty());

        let request = PptEditRequest {
            slide_index: Some(1),
            auto_launch: true,
            operations: vec![
                PptEditOp::SetBackground {
                    color_hex: None,
                    gradient: Some(PptGradientSpec {
                        style: PptGradientStyle::Linear,
                        angle_deg: Some(45.0),
                        stops: vec![
                            PptGradientStop {
                                position: 0.0,
                                color_hex: "#6E1111".to_owned(),
                            },
                            PptGradientStop {
                                position: 1.0,
                                color_hex: "#FFD166".to_owned(),
                            },
                        ],
                    }),
                },
                PptEditOp::AddTextbox {
                    text: "Title".to_owned(),
                    left_pt: 80.0,
                    top_pt: 60.0,
                    width_pt: 600.0,
                    height_pt: 100.0,
                    font_name: Some("Microsoft YaHei".to_owned()),
                    font_size_pt: Some(40.0),
                    bold: Some(true),
                    italic: None,
                    font_color_hex: Some("#FFFFFF".to_owned()),
                    align: Some(PptTextAlign::Center),
                    fill_color_hex: Some("none".to_owned()),
                    fill_transparency: None,
                    line_color_hex: Some("none".to_owned()),
                    line_weight_pt: None,
                    z_order: Some(PptZOrder::BringToFront),
                },
                PptEditOp::AddShape {
                    kind: PptShapeKind::RoundedRectangle,
                    left_pt: 20.0,
                    top_pt: 20.0,
                    width_pt: 100.0,
                    height_pt: 60.0,
                    text: None,
                    font_name: None,
                    font_size_pt: None,
                    bold: None,
                    italic: Some(true),
                    font_color_hex: None,
                    align: None,
                    fill_color_hex: Some("#6E1111".to_owned()),
                    fill_transparency: Some(0.2),
                    line_color_hex: None,
                    line_weight_pt: Some(1.5),
                    shadow: Some(false),
                    z_order: None,
                },
                PptEditOp::AddSlide {
                    layout: Some(PptSlideLayout::Blank),
                    select: true,
                },
            ],
        };
        let json = serde_json::to_string(&request).expect("serialize request");
        let restored: PptEditRequest = serde_json::from_str(&json).expect("deserialize request");
        assert_eq!(restored, request);
        // auto_launch defaults to true when omitted from JSON.
        let minimal: PptEditRequest =
            serde_json::from_str(r#"{"slide_index":null,"operations":[]}"#).expect("minimal");
        assert!(minimal.auto_launch);
        request.validate().expect("sample request valid");
    }

    #[test]
    fn edit_request_validation_rejects_limits_and_bad_inputs() {
        let too_many = PptEditRequest {
            operations: vec![PptEditOp::SelectSlide { slide_index: 1 }; PPT_MAX_EDIT_OPS + 1],
            ..PptEditRequest::default()
        };
        assert!(too_many.validate().is_err());

        let bad_gradient = PptEditOp::SetBackground {
            color_hex: None,
            gradient: Some(PptGradientSpec {
                style: PptGradientStyle::Radial,
                angle_deg: None,
                stops: vec![PptGradientStop {
                    position: 0.0,
                    color_hex: "#FFFFFF".to_owned(),
                }],
            }),
        };
        assert!(bad_gradient.validate().is_err());

        let bad_color = PptEditOp::AddTextbox {
            text: "x".to_owned(),
            left_pt: 0.0,
            top_pt: 0.0,
            width_pt: 10.0,
            height_pt: 10.0,
            font_name: None,
            font_size_pt: None,
            bold: None,
            italic: None,
            font_color_hex: None,
            align: None,
            fill_color_hex: Some("#12".to_owned()),
            fill_transparency: None,
            line_color_hex: None,
            line_weight_pt: None,
            z_order: None,
        };
        assert!(bad_color.validate().is_err());

        let zero_slide = PptEditOp::SelectSlide { slide_index: 0 };
        assert!(zero_slide.validate().is_err());

        let missing_selector = PptEditOp::DeleteShape {
            shape_id: None,
            shape_name: None,
        };
        assert!(missing_selector.validate().is_err());

        let empty_request = PptEditRequest {
            operations: Vec::new(),
            ..PptEditRequest::default()
        };
        assert!(empty_request.validate().is_err());

        let both_background = PptEditOp::SetBackground {
            color_hex: Some("#6E1111".to_owned()),
            gradient: Some(PptGradientSpec {
                style: PptGradientStyle::Linear,
                angle_deg: None,
                stops: vec![
                    PptGradientStop {
                        position: 0.0,
                        color_hex: "#6E1111".to_owned(),
                    },
                    PptGradientStop {
                        position: 1.0,
                        color_hex: "#FFD166".to_owned(),
                    },
                ],
            }),
        };
        assert!(both_background.validate().is_err());

        let no_update_shape = PptEditOp::UpdateShape {
            shape_id: Some(2),
            shape_name: None,
            text: None,
            font_name: None,
            font_size_pt: None,
            bold: None,
            italic: None,
            font_color_hex: None,
            align: None,
            left_pt: None,
            top_pt: None,
            width_pt: None,
            height_pt: None,
            fill_color_hex: None,
            fill_transparency: None,
            line_color_hex: None,
            line_weight_pt: None,
            shadow: None,
            z_order: None,
        };
        assert!(no_update_shape.validate().is_err());

        for (width_pt, height_pt) in [(Some(-1.0), None), (None, Some(-0.1))] {
            let negative_dimension = PptEditOp::UpdateShape {
                shape_id: Some(2),
                shape_name: None,
                text: None,
                font_name: None,
                font_size_pt: None,
                bold: None,
                italic: None,
                font_color_hex: None,
                align: None,
                left_pt: None,
                top_pt: None,
                width_pt,
                height_pt,
                fill_color_hex: None,
                fill_transparency: None,
                line_color_hex: None,
                line_weight_pt: None,
                shadow: None,
                z_order: None,
            };
            assert!(negative_dimension.validate().is_err());
        }

        let add_shape_italic = PptEditOp::AddShape {
            kind: PptShapeKind::RoundedRectangle,
            left_pt: 0.0,
            top_pt: 0.0,
            width_pt: 10.0,
            height_pt: 10.0,
            text: Some("x".to_owned()),
            font_name: None,
            font_size_pt: None,
            bold: None,
            italic: Some(true),
            font_color_hex: None,
            align: None,
            fill_color_hex: None,
            fill_transparency: None,
            line_color_hex: None,
            line_weight_pt: None,
            shadow: None,
            z_order: None,
        };
        add_shape_italic
            .validate()
            .expect("italic is valid on AddShape");

        let transparency_out_of_range = PptEditOp::UpdateShape {
            shape_id: Some(2),
            shape_name: None,
            text: None,
            font_name: None,
            font_size_pt: None,
            bold: None,
            italic: None,
            font_color_hex: None,
            align: None,
            left_pt: None,
            top_pt: None,
            width_pt: None,
            height_pt: None,
            fill_color_hex: None,
            fill_transparency: Some(1.5),
            line_color_hex: None,
            line_weight_pt: None,
            shadow: None,
            z_order: None,
        };
        assert!(transparency_out_of_range.validate().is_err());
    }

    #[test]
    fn unsupported_ppt_bridge_returns_unsupported_errors() {
        let bridge: &dyn PptBridge = &UnsupportedPptBridge;
        let inspect_error = bridge
            .inspect_slide(Some(1))
            .expect_err("unsupported inspect must error");
        assert!(matches!(inspect_error, WindowsError::Unsupported(_)));
        let edit_error = bridge
            .edit_slide(&PptEditRequest::default())
            .expect_err("unsupported edit must error");
        assert!(matches!(edit_error, WindowsError::Unsupported(_)));
        assert_eq!(PPT_MAX_EDIT_OPS, 30);
    }
}
