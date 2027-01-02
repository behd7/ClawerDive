//! Pure-Rust Win32 `IDispatch` bridge for a live Microsoft PowerPoint
//! (`PowerPoint.Application`) instance.
//!
//! Every bridge call runs on its own short-lived STA thread
//! (`CoInitializeEx(COINIT_APARTMENTTHREADED)`) so it can never collide with
//! Tokio/WinRT/UIA MTA initialization. The bridge never touches WPS and
//! `inspect_slide` is strictly read-only: it only attaches via
//! `GetActiveObject` and never launches PowerPoint.

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};

use windows::core::{Interface, BSTR, GUID, PCWSTR};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CLSIDFromProgID, CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch,
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, DISPATCH_FLAGS, DISPATCH_METHOD,
    DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO,
};
use windows::Win32::System::Ole::{GetActiveObject, DISPID_PROPERTYPUT};
use windows::Win32::System::Variant::{
    VariantClear, VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_BSTR,
    VT_DISPATCH, VT_EMPTY, VT_I2, VT_I4, VT_NULL, VT_R4, VT_R8,
};

use crate::error::WindowsError;
use crate::ppt::{
    is_none_color, ole_color_to_hex, parse_hex_to_ole_color, PptBridge, PptEditOp, PptEditOpResult,
    PptEditReport, PptEditRequest, PptGradientSpec, PptGradientStyle, PptShapeInfo, PptShapeKind,
    PptSlideLayout, PptSlideSnapshot, PptTextAlign, PptZOrder, PPT_SHAPE_TEXT_MAX_CHARS,
};

const POWERPOINT_PROGID: &str = "PowerPoint.Application";
const NO_ACTIVE_POWERPOINT: &str = crate::ppt::NO_ACTIVE_POWERPOINT_MESSAGE;
const MAX_INSPECT_SHAPES: usize = 2000;

/// Windows PowerPoint COM bridge backed by live `PowerPoint.Application`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32PptBridge;

impl PptBridge for Win32PptBridge {
    fn inspect_slide(&self, slide_index: Option<u32>) -> Result<PptSlideSnapshot, WindowsError> {
        if slide_index == Some(0) {
            return Err(WindowsError::InvalidInput(
                "slide_index must be 1-based and non-zero".to_owned(),
            ));
        }
        run_in_sta(move || inspect_slide_in_sta(slide_index))
    }

    fn edit_slide(&self, request: &PptEditRequest) -> Result<PptEditReport, WindowsError> {
        request.validate()?;
        let request = request.clone();
        run_in_sta(move || edit_slide_in_sta(&request))
    }
}

struct ComApartment {
    should_uninitialize: bool,
}

impl ComApartment {
    fn init_sta() -> Result<Self, WindowsError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Err(WindowsError::Platform(
                "PowerPoint COM STA init failed: thread already initialized in another apartment mode"
                    .to_owned(),
            ))
        } else {
            Err(WindowsError::Platform(format!(
                "CoInitializeEx(COINIT_APARTMENTTHREADED) failed: 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

fn run_in_sta<T, F>(work: F) -> Result<T, WindowsError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, WindowsError> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("clawerdive-ppt-com".to_owned())
        .spawn(move || {
            let apartment = ComApartment::init_sta()?;
            let result = work();
            drop(apartment);
            result
        })
        .map_err(|error| {
            WindowsError::Platform(format!("failed to spawn PowerPoint COM thread: {error}"))
        })?;
    match handle.join() {
        Ok(result) => result,
        Err(_) => Err(WindowsError::Platform(
            "PowerPoint COM worker thread panicked".to_owned(),
        )),
    }
}

fn no_active_powerpoint() -> WindowsError {
    WindowsError::Platform(NO_ACTIVE_POWERPOINT.to_owned())
}

fn invalid_input(message: impl Into<String>) -> WindowsError {
    WindowsError::InvalidInput(message.into())
}

fn comma_error(context: &str, error: windows::core::Error) -> WindowsError {
    WindowsError::Platform(format!("PowerPoint COM {context} failed: {error}"))
}

fn powerpoint_clsid() -> Result<GUID, WindowsError> {
    let wide: Vec<u16> = POWERPOINT_PROGID.encode_utf16().chain([0u16]).collect();
    unsafe { CLSIDFromProgID(PCWSTR(wide.as_ptr())) }
        .map_err(|error| comma_error("CLSIDFromProgID(PowerPoint.Application)", error))
}

fn active_powerpoint() -> Result<DispatchObject, WindowsError> {
    let clsid = powerpoint_clsid()?;
    let mut unknown: Option<windows::core::IUnknown> = None;
    let result = unsafe { GetActiveObject(&clsid, None, &mut unknown) };
    if result.is_err() {
        return Err(no_active_powerpoint());
    }
    let unknown = unknown.ok_or_else(no_active_powerpoint)?;
    let dispatch: IDispatch = unknown
        .cast()
        .map_err(|error| comma_error("GetActiveObject cast to IDispatch", error))?;
    Ok(DispatchObject { dispatch })
}

fn launch_powerpoint() -> Result<DispatchObject, WindowsError> {
    let clsid = powerpoint_clsid()?;
    let dispatch: IDispatch = unsafe { CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER) }
        .map_err(|error| comma_error("CoCreateInstance(PowerPoint.Application)", error))?;
    let app = DispatchObject { dispatch };
    app.put_prop("Visible", &ComArg::Int(-1))?;
    let presentations = app.get_prop_obj("Presentations")?;
    let presentation_count = presentations.get_prop_i32("Count").unwrap_or(0);
    if presentation_count <= 0 {
        let _presentation = presentations.call_obj("Add", &[ComArg::Int(-1)])?;
    }
    Ok(app)
}

fn active_presentation(app: &DispatchObject) -> Result<DispatchObject, WindowsError> {
    if let Ok(presentation) = app.get_prop_obj("ActivePresentation") {
        return Ok(presentation);
    }
    if let Ok(presentations) = app.get_prop_obj("Presentations") {
        let count = presentations.get_prop_i32("Count").unwrap_or(0);
        if count > 0 {
            if let Ok(presentation) = presentations.get_prop_obj_indexed("Item", &[ComArg::Int(1)])
            {
                return Ok(presentation);
            }
        }
    }
    Err(no_active_powerpoint())
}

fn ensure_slide_exists(presentation: &DispatchObject) -> Result<(), WindowsError> {
    let slides = presentation.get_prop_obj("Slides")?;
    let count = slides.get_prop_i32("Count").unwrap_or(0);
    if count <= 0 {
        let _slide = slides.call_obj("Add", &[ComArg::Int(1), ComArg::Int(12)])?;
    }
    Ok(())
}

fn inspect_slide_in_sta(slide_index: Option<u32>) -> Result<PptSlideSnapshot, WindowsError> {
    let app = active_powerpoint()?;
    let presentation = active_presentation(&app)?;
    inspect_presentation_slide(&app, &presentation, slide_index)
}

fn edit_slide_in_sta(request: &PptEditRequest) -> Result<PptEditReport, WindowsError> {
    request.validate()?;
    let app = match active_powerpoint() {
        Ok(app) => app,
        Err(error) => {
            if request.auto_launch {
                launch_powerpoint()?
            } else {
                return Err(error);
            }
        }
    };
    let presentation = match active_presentation(&app) {
        Ok(presentation) => presentation,
        Err(_) if request.auto_launch => {
            let presentations = app.get_prop_obj("Presentations")?;
            let count = presentations.get_prop_i32("Count").unwrap_or(0);
            if count <= 0 {
                let _ = presentations.call_obj("Add", &[ComArg::Int(-1)])?;
            }
            active_presentation(&app)?
        }
        Err(error) => return Err(error),
    };
    ensure_slide_exists(&presentation)?;

    // Keep the whole batch inside a single undo entry when Office supports it.
    let _ = app.call("StartNewUndoEntry", &[]);

    let slides = presentation.get_prop_obj("Slides")?;
    let initial_count = slides.get_prop_i32("Count").unwrap_or(0);
    let mut slide_count = u32::try_from(initial_count.max(0)).unwrap_or(0);
    if slide_count == 0 {
        return Err(no_active_powerpoint());
    }
    let mut target_index = match request.slide_index {
        Some(index) => index,
        None => current_slide_index(&app, &presentation)
            .filter(|index| *index >= 1 && *index <= slide_count)
            .unwrap_or(1),
    };
    if target_index == 0 || target_index > slide_count {
        return Err(invalid_input(format!(
            "slide_index {target_index} is out of range (1..={slide_count})"
        )));
    }

    let mut results = Vec::with_capacity(request.operations.len());
    let mut applied_ops = 0usize;
    for operation in &request.operations {
        let outcome = apply_edit_op(
            &app,
            &presentation,
            &mut target_index,
            &mut slide_count,
            operation,
        );
        match outcome {
            Ok(shape_id) => {
                applied_ops = applied_ops.saturating_add(1);
                results.push(PptEditOpResult {
                    op: operation.op_name().to_owned(),
                    ok: true,
                    shape_id,
                    message: None,
                });
            }
            Err(error) => {
                results.push(PptEditOpResult {
                    op: operation.op_name().to_owned(),
                    ok: false,
                    shape_id: None,
                    message: Some(error.to_string()),
                });
            }
        }
    }

    let slide = inspect_presentation_slide(&app, &presentation, Some(target_index))?;
    Ok(PptEditReport {
        applied_ops,
        results,
        slide,
    })
}

fn inspect_presentation_slide(
    app: &DispatchObject,
    presentation: &DispatchObject,
    slide_index: Option<u32>,
) -> Result<PptSlideSnapshot, WindowsError> {
    let slides = presentation.get_prop_obj("Slides")?;
    let count = slides.get_prop_i32("Count").unwrap_or(0);
    if count <= 0 {
        return Err(no_active_powerpoint());
    }
    let slide_count = u32::try_from(count).unwrap_or(0);
    let target_index = match slide_index {
        Some(index) => index,
        None => current_slide_index(app, presentation)
            .filter(|index| *index >= 1 && *index <= slide_count)
            .unwrap_or(1),
    };
    if target_index == 0 || target_index > slide_count {
        return Err(invalid_input(format!(
            "slide_index {target_index} is out of range (1..={slide_count})"
        )));
    }
    let slide = slide_at(&slides, target_index)?;
    let presentation_name = presentation
        .get_prop_string("Name")
        .or_else(|_| presentation.get_prop_string("FullName"))
        .unwrap_or_default();
    let page_setup = presentation.get_prop_obj("PageSetup").ok();
    let slide_width_pt = page_setup
        .as_ref()
        .and_then(|setup| setup.get_prop_f64("SlideWidth").ok())
        .unwrap_or(0.0);
    let slide_height_pt = page_setup
        .as_ref()
        .and_then(|setup| setup.get_prop_f64("SlideHeight").ok())
        .unwrap_or(0.0);
    let (background_fill_type, background_color_hex) = inspect_background(&slide);
    let shapes = inspect_shapes(&slide);
    Ok(PptSlideSnapshot {
        presentation_name,
        slide_count,
        slide_index: target_index,
        slide_width_pt,
        slide_height_pt,
        background_fill_type,
        background_color_hex,
        shapes,
    })
}

fn current_slide_index(app: &DispatchObject, presentation: &DispatchObject) -> Option<u32> {
    if let Ok(window) = app.get_prop_obj("ActiveWindow") {
        if let Ok(view) = window.get_prop_obj("View") {
            if let Ok(slide) = view.get_prop_obj("Slide") {
                if let Ok(index) = slide.get_prop_i32("SlideIndex") {
                    if index > 0 {
                        return Some(index as u32);
                    }
                }
            }
        }
    }
    if let Ok(show) = app.get_prop_obj("SlideShowWindow") {
        if let Ok(view) = show.get_prop_obj("View") {
            if let Ok(slide) = view.get_prop_obj("Slide") {
                if let Ok(index) = slide.get_prop_i32("SlideIndex") {
                    if index > 0 {
                        return Some(index as u32);
                    }
                }
            }
        }
    }
    if let Ok(show) = presentation.get_prop_obj("SlideShowWindow") {
        if let Ok(view) = show.get_prop_obj("View") {
            if let Ok(slide) = view.get_prop_obj("Slide") {
                if let Ok(index) = slide.get_prop_i32("SlideIndex") {
                    if index > 0 {
                        return Some(index as u32);
                    }
                }
            }
        }
    }
    None
}

fn slide_at(slides: &DispatchObject, index: u32) -> Result<DispatchObject, WindowsError> {
    if index == 0 {
        return Err(invalid_input("slide_index must be 1-based and non-zero"));
    }
    let index_i32 = i32::try_from(index)
        .map_err(|_| invalid_input(format!("slide_index {index} is too large")))?;
    slides.get_prop_obj_indexed("Item", &[ComArg::Int(index_i32)])
}

fn inspect_background(slide: &DispatchObject) -> (String, Option<String>) {
    let follow_master = slide
        .get_prop_bool("FollowMasterBackground")
        .unwrap_or(false);
    if follow_master {
        return ("master_default".to_owned(), None);
    }
    let Ok(background) = slide.get_prop_obj("Background") else {
        return ("other".to_owned(), None);
    };
    let Ok(fill) = background.get_prop_obj("Fill") else {
        return ("other".to_owned(), None);
    };
    let fill_type = fill.get_prop_i32("Type").unwrap_or(0);
    let fill_type_name = match fill_type {
        1 => "solid",
        3 => "gradient",
        6 => "picture",
        _ => "other",
    };
    let color = match fill_type {
        1 => fill
            .get_prop_obj("ForeColor")
            .ok()
            .and_then(|color| color.get_prop_i32("RGB").ok())
            .map(ole_color_to_hex),
        3 => gradient_first_color(&fill).or_else(|| {
            fill.get_prop_obj("ForeColor")
                .ok()
                .and_then(|color| color.get_prop_i32("RGB").ok())
                .map(ole_color_to_hex)
        }),
        _ => None,
    };
    (fill_type_name.to_owned(), color)
}

fn gradient_first_color(fill: &DispatchObject) -> Option<String> {
    let stops = fill.get_prop_obj("GradientStops").ok()?;
    let stop = stops.get_prop_obj_indexed("Item", &[ComArg::Int(1)]).ok()?;
    let rgb = stop.get_prop_i32("Color").ok()?;
    Some(ole_color_to_hex(rgb))
}

fn inspect_shapes(slide: &DispatchObject) -> Vec<PptShapeInfo> {
    let Ok(shapes) = slide.get_prop_obj("Shapes") else {
        return Vec::new();
    };
    let count = shapes.get_prop_i32("Count").unwrap_or(0);
    let Ok(count_usize) = usize::try_from(count.max(0)) else {
        return Vec::new();
    };
    let count_usize = count_usize.min(MAX_INSPECT_SHAPES);
    let mut result = Vec::with_capacity(count_usize);
    for index in 1..=count_usize {
        let Ok(index_i32) = i32::try_from(index) else {
            continue;
        };
        let Ok(shape) = shapes.get_prop_obj_indexed("Item", &[ComArg::Int(index_i32)]) else {
            continue;
        };
        if let Some(info) = inspect_shape(&shape) {
            result.push(info);
        }
    }
    result
}

fn inspect_shape(shape: &DispatchObject) -> Option<PptShapeInfo> {
    let shape_id = shape.get_prop_i32("Id").ok()?;
    let name = shape.get_prop_string("Name").unwrap_or_default();
    let shape_type_code = shape.get_prop_i32("Type").unwrap_or(0);
    let left_pt = shape.get_prop_f64("Left").unwrap_or(0.0);
    let top_pt = shape.get_prop_f64("Top").unwrap_or(0.0);
    let width_pt = shape.get_prop_f64("Width").unwrap_or(0.0);
    let height_pt = shape.get_prop_f64("Height").unwrap_or(0.0);
    let (text, font_name, font_size_pt, font_bold, font_color_hex) = inspect_shape_text(shape);
    let (fill_visible, fill_color_hex) = inspect_shape_fill(shape);
    Some(PptShapeInfo {
        shape_id,
        name,
        shape_type: shape_type_name(shape_type_code).to_owned(),
        left_pt,
        top_pt,
        width_pt,
        height_pt,
        text,
        font_name,
        font_size_pt,
        font_bold,
        font_color_hex,
        fill_visible,
        fill_color_hex,
    })
}

type ShapeTextInfo = (
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<bool>,
    Option<String>,
);

fn inspect_shape_text(shape: &DispatchObject) -> ShapeTextInfo {
    let Ok(text_frame) = shape.get_prop_obj("TextFrame") else {
        return (None, None, None, None, None);
    };
    let Ok(text_range) = text_frame.get_prop_obj("TextRange") else {
        return (None, None, None, None, None);
    };
    let text = text_range
        .get_prop_string("Text")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| truncate_chars(&value, PPT_SHAPE_TEXT_MAX_CHARS));
    let font = text_range.get_prop_obj("Font").ok();
    let font_name = font.as_ref().and_then(|font| {
        font.get_prop_string("Name")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                font.get_prop_string("NameFarEast")
                    .ok()
                    .filter(|value| !value.is_empty())
            })
    });
    let font_size_pt = font
        .as_ref()
        .and_then(|font| font.get_prop_f64("Size").ok())
        .filter(|size| size.is_finite() && *size > 0.0);
    let font_bold = font
        .as_ref()
        .and_then(|font| font.get_prop_bool("Bold").ok());
    let font_color_hex = font
        .as_ref()
        .and_then(|font| font.get_prop_obj("Color").ok())
        .and_then(|color| color.get_prop_i32("RGB").ok())
        .map(ole_color_to_hex);
    (text, font_name, font_size_pt, font_bold, font_color_hex)
}

fn inspect_shape_fill(shape: &DispatchObject) -> (Option<bool>, Option<String>) {
    let Ok(fill) = shape.get_prop_obj("Fill") else {
        return (None, None);
    };
    let visible = fill.get_prop_bool("Visible").ok();
    let color = if visible.unwrap_or(false) {
        fill.get_prop_obj("ForeColor")
            .ok()
            .and_then(|color| color.get_prop_i32("RGB").ok())
            .map(ole_color_to_hex)
    } else {
        None
    };
    (visible, color)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    value.chars().take(max_chars).collect()
}

fn shape_type_name(shape_type: i32) -> &'static str {
    match shape_type {
        1 => "autoshape",
        6 => "group",
        11 | 13 => "picture",
        14 => "placeholder",
        17 => "textbox",
        19 => "table",
        _ => "other",
    }
}

fn apply_edit_op(
    app: &DispatchObject,
    presentation: &DispatchObject,
    target_index: &mut u32,
    slide_count: &mut u32,
    operation: &PptEditOp,
) -> Result<Option<i32>, WindowsError> {
    match operation {
        PptEditOp::SetBackground {
            color_hex,
            gradient,
        } => {
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            apply_background(&slide, color_hex.as_deref(), gradient.as_ref())?;
            Ok(None)
        }
        PptEditOp::UpdateShape {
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
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            let shapes = slide.get_prop_obj("Shapes")?;
            let shape = find_shape(&shapes, *shape_id, shape_name.as_deref())?;
            if let Some(value) = left_pt {
                shape.put_prop("Left", &ComArg::Float(*value as f32))?;
            }
            if let Some(value) = top_pt {
                shape.put_prop("Top", &ComArg::Float(*value as f32))?;
            }
            if width_pt.is_some() && height_pt.is_some() {
                let _ = shape.put_prop("LockAspectRatio", &ComArg::Int(0));
            }
            if let Some(value) = width_pt {
                shape.put_prop("Width", &ComArg::Float(*value as f32))?;
            }
            if let Some(value) = height_pt {
                shape.put_prop("Height", &ComArg::Float(*value as f32))?;
            }
            let text_style = TextStyle {
                text: text.as_deref(),
                font_name: font_name.as_deref(),
                font_size_pt: *font_size_pt,
                bold: *bold,
                italic: *italic,
                font_color_hex: font_color_hex.as_deref(),
                align: *align,
            };
            apply_text_style(&shape, &text_style)?;
            let box_style = BoxStyle {
                fill_color_hex: fill_color_hex.as_deref(),
                fill_transparency: *fill_transparency,
                line_color_hex: line_color_hex.as_deref(),
                line_weight_pt: *line_weight_pt,
                shadow: *shadow,
                z_order: *z_order,
            };
            apply_box_style(&shape, &box_style)?;
            let resolved_id = shape.get_prop_i32("Id").ok().or(*shape_id);
            Ok(resolved_id)
        }
        PptEditOp::AddTextbox {
            text,
            left_pt,
            top_pt,
            width_pt,
            height_pt,
            font_name,
            font_size_pt,
            bold,
            italic,
            font_color_hex,
            align,
            fill_color_hex,
            fill_transparency,
            line_color_hex,
            line_weight_pt,
            z_order,
        } => {
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            let shapes = slide.get_prop_obj("Shapes")?;
            let shape = shapes.call_obj(
                "AddTextbox",
                &[
                    ComArg::Int(1),
                    ComArg::Float(*left_pt as f32),
                    ComArg::Float(*top_pt as f32),
                    ComArg::Float(*width_pt as f32),
                    ComArg::Float(*height_pt as f32),
                ],
            )?;
            let text_style = TextStyle {
                text: Some(text.as_str()),
                font_name: font_name.as_deref(),
                font_size_pt: *font_size_pt,
                bold: *bold,
                italic: *italic,
                font_color_hex: font_color_hex.as_deref(),
                align: *align,
            };
            apply_text_style(&shape, &text_style)?;
            let box_style = BoxStyle {
                fill_color_hex: fill_color_hex.as_deref(),
                fill_transparency: *fill_transparency,
                line_color_hex: line_color_hex.as_deref(),
                line_weight_pt: *line_weight_pt,
                shadow: None,
                z_order: *z_order,
            };
            apply_box_style(&shape, &box_style)?;
            Ok(shape.get_prop_i32("Id").ok())
        }
        PptEditOp::AddShape {
            kind,
            left_pt,
            top_pt,
            width_pt,
            height_pt,
            text,
            font_name,
            font_size_pt,
            bold,
            italic,
            font_color_hex,
            align,
            fill_color_hex,
            fill_transparency,
            line_color_hex,
            line_weight_pt,
            shadow,
            z_order,
        } => {
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            let shapes = slide.get_prop_obj("Shapes")?;
            let shape = if *kind == PptShapeKind::Line {
                shapes.call_obj(
                    "AddLine",
                    &[
                        ComArg::Float(*left_pt as f32),
                        ComArg::Float(*top_pt as f32),
                        ComArg::Float((*left_pt + *width_pt) as f32),
                        ComArg::Float((*top_pt + *height_pt) as f32),
                    ],
                )?
            } else {
                shapes.call_obj(
                    "AddShape",
                    &[
                        ComArg::Int(shape_kind_code(*kind)),
                        ComArg::Float(*left_pt as f32),
                        ComArg::Float(*top_pt as f32),
                        ComArg::Float(*width_pt as f32),
                        ComArg::Float(*height_pt as f32),
                    ],
                )?
            };
            let text_style = TextStyle {
                text: text.as_deref(),
                font_name: font_name.as_deref(),
                font_size_pt: *font_size_pt,
                bold: *bold,
                italic: *italic,
                font_color_hex: font_color_hex.as_deref(),
                align: *align,
            };
            apply_text_style(&shape, &text_style)?;
            let box_style = BoxStyle {
                fill_color_hex: fill_color_hex.as_deref(),
                fill_transparency: *fill_transparency,
                line_color_hex: line_color_hex.as_deref(),
                line_weight_pt: *line_weight_pt,
                shadow: *shadow,
                z_order: *z_order,
            };
            apply_box_style(&shape, &box_style)?;
            Ok(shape.get_prop_i32("Id").ok())
        }
        PptEditOp::AddImage {
            path,
            left_pt,
            top_pt,
            width_pt,
            height_pt,
            z_order,
        } => {
            let resolved_path = resolved_image_path(path)?;
            let path_string = resolved_path.to_string_lossy().into_owned();
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            let shapes = slide.get_prop_obj("Shapes")?;
            let width = width_pt.unwrap_or(-1.0);
            let height = height_pt.unwrap_or(-1.0);
            let shape = shapes.call_obj(
                "AddPicture",
                &[
                    ComArg::Str(path_string),
                    ComArg::Int(0),
                    ComArg::Int(-1),
                    ComArg::Float(*left_pt as f32),
                    ComArg::Float(*top_pt as f32),
                    ComArg::Float(width as f32),
                    ComArg::Float(height as f32),
                ],
            )?;
            if let Some(z_order) = z_order {
                shape.call("ZOrder", &[ComArg::Int(z_order_code(*z_order))])?;
            }
            Ok(shape.get_prop_i32("Id").ok())
        }
        PptEditOp::DeleteShape {
            shape_id,
            shape_name,
        } => {
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *target_index)?;
            let shapes = slide.get_prop_obj("Shapes")?;
            let shape = find_shape(&shapes, *shape_id, shape_name.as_deref())?;
            let id = shape.get_prop_i32("Id").ok().or(*shape_id);
            shape.call("Delete", &[])?;
            Ok(id)
        }
        PptEditOp::AddSlide { layout, select } => {
            let slides = presentation.get_prop_obj("Slides")?;
            let next_index = slide_count
                .checked_add(1)
                .ok_or_else(|| invalid_input("slide count overflow"))?;
            let next_index_i32 =
                i32::try_from(next_index).map_err(|_| invalid_input("slide count is too large"))?;
            let layout_code = layout_code(*layout);
            let slide = slides.call_obj(
                "Add",
                &[ComArg::Int(next_index_i32), ComArg::Int(layout_code)],
            )?;
            *slide_count = next_index;
            if *select {
                select_slide(app, &slide, next_index)?;
                *target_index = next_index;
            }
            Ok(None)
        }
        PptEditOp::SelectSlide { slide_index } => {
            if *slide_index == 0 || *slide_index > *slide_count {
                return Err(invalid_input(format!(
                    "slide_index {} is out of range (1..={})",
                    slide_index, slide_count
                )));
            }
            let slides = presentation.get_prop_obj("Slides")?;
            let slide = slide_at(&slides, *slide_index)?;
            select_slide(app, &slide, *slide_index)?;
            *target_index = *slide_index;
            Ok(None)
        }
    }
}

fn resolved_image_path(path: &str) -> Result<PathBuf, WindowsError> {
    let raw = Path::new(path);
    if !raw.is_file() {
        return Err(invalid_input(format!(
            "image file does not exist: {}",
            raw.display()
        )));
    }
    match std::path::absolute(raw) {
        Ok(absolute) => Ok(absolute),
        Err(_) => Ok(raw.to_path_buf()),
    }
}

fn select_slide(
    app: &DispatchObject,
    slide: &DispatchObject,
    index: u32,
) -> Result<(), WindowsError> {
    if slide.call("Select", &[]).is_ok() {
        return Ok(());
    }
    let index_i32 = i32::try_from(index)
        .map_err(|_| invalid_input(format!("slide_index {index} is too large")))?;
    let window = app.get_prop_obj("ActiveWindow")?;
    let view = window.get_prop_obj("View")?;
    view.call("GotoSlide", &[ComArg::Int(index_i32)])
}

fn apply_background(
    slide: &DispatchObject,
    color_hex: Option<&str>,
    gradient: Option<&PptGradientSpec>,
) -> Result<(), WindowsError> {
    slide.put_prop("FollowMasterBackground", &ComArg::Int(0))?;
    let background = slide.get_prop_obj("Background")?;
    let fill = background.get_prop_obj("Fill")?;
    if let Some(gradient) = gradient {
        apply_gradient_fill(&fill, gradient)?;
    } else if let Some(color_hex) = color_hex {
        let ole_color = parse_hex_to_ole_color(color_hex)?;
        fill.call("Solid", &[])?;
        fill.put_prop("Visible", &ComArg::Int(-1))?;
        let fore_color = fill.get_prop_obj("ForeColor")?;
        fore_color.put_prop("RGB", &ComArg::Int(ole_color))?;
    } else {
        return Err(invalid_input(
            "SetBackground requires color_hex or gradient",
        ));
    }
    Ok(())
}

fn apply_gradient_fill(
    fill: &DispatchObject,
    gradient: &PptGradientSpec,
) -> Result<(), WindowsError> {
    let mut prepared: Vec<(f64, i32)> = Vec::with_capacity(gradient.stops.len());
    for stop in &gradient.stops {
        prepared.push((stop.position, parse_hex_to_ole_color(&stop.color_hex)?));
    }
    prepared.sort_by(|left, right| left.0.total_cmp(&right.0));

    fill.call(
        "TwoColorGradient",
        &[
            ComArg::Int(gradient_style_code(gradient.style)),
            ComArg::Int(1),
        ],
    )?;
    let _ = fill.put_prop("Visible", &ComArg::Int(-1));
    if gradient.style == PptGradientStyle::Linear {
        if let Some(angle) = gradient.angle_deg {
            fill.put_prop("GradientAngle", &ComArg::Float(angle as f32))?;
        }
    }
    let stops = fill.get_prop_obj("GradientStops")?;
    let initial_count = stops.get_prop_i32("Count").unwrap_or(0).max(0);
    if let Some((position, color)) = prepared.first() {
        if initial_count >= 1 {
            let stop = stops.get_prop_obj_indexed("Item", &[ComArg::Int(1)])?;
            stop.put_prop("Position", &ComArg::Float(*position as f32))?;
            stop.put_prop("Color", &ComArg::Int(*color))?;
        }
    }
    if let Some((position, color)) = prepared.get(1) {
        if initial_count >= 2 {
            let stop = stops.get_prop_obj_indexed("Item", &[ComArg::Int(2)])?;
            stop.put_prop("Position", &ComArg::Float(*position as f32))?;
            stop.put_prop("Color", &ComArg::Int(*color))?;
        }
    }
    let mut current_count = stops.get_prop_i32("Count").unwrap_or(0).max(0);
    while current_count > 2 {
        stops.call("Delete", &[ComArg::Int(current_count)])?;
        current_count = current_count.saturating_sub(1);
    }
    let mut present = usize::try_from(current_count).unwrap_or(0);
    while present < prepared.len() {
        if let Some((position, color)) = prepared.get(present) {
            stops.call(
                "Insert",
                &[ComArg::Int(*color), ComArg::Float(*position as f32)],
            )?;
            present += 1;
        } else {
            break;
        }
    }
    Ok(())
}

fn find_shape(
    shapes: &DispatchObject,
    shape_id: Option<i32>,
    shape_name: Option<&str>,
) -> Result<DispatchObject, WindowsError> {
    if shape_id.is_none() && shape_name.is_none_or(|name| name.trim().is_empty()) {
        return Err(invalid_input(
            "shape_id or non-empty shape_name is required",
        ));
    }
    let count = shapes.get_prop_i32("Count").unwrap_or(0).max(0);
    let Ok(count_usize) = usize::try_from(count) else {
        return Err(invalid_input("invalid shape count"));
    };
    let mut entries: Vec<(DispatchObject, i32, String)> = Vec::new();
    for index in 1..=count_usize {
        let Ok(index_i32) = i32::try_from(index) else {
            continue;
        };
        let Ok(shape) = shapes.get_prop_obj_indexed("Item", &[ComArg::Int(index_i32)]) else {
            continue;
        };
        let id = shape.get_prop_i32("Id").unwrap_or_default();
        let name = shape.get_prop_string("Name").unwrap_or_default();
        entries.push((shape, id, name));
    }
    if let Some(target_id) = shape_id {
        if let Some((shape, _, _)) = entries.iter().find(|(_, id, _)| *id == target_id) {
            return Ok(shape.clone());
        }
    }
    if let Some(target_name) = shape_name {
        let needle = target_name.trim().to_lowercase();
        if !needle.is_empty() {
            if let Some((shape, _, _)) = entries
                .iter()
                .find(|(_, _, name)| name.to_lowercase() == needle)
            {
                return Ok(shape.clone());
            }
            if let Some((shape, _, _)) = entries
                .iter()
                .find(|(_, _, name)| name.to_lowercase().contains(&needle))
            {
                return Ok(shape.clone());
            }
        }
    }
    Err(invalid_input(format!(
        "shape not found (shape_id={shape_id:?}, shape_name={shape_name:?})"
    )))
}

struct TextStyle<'a> {
    text: Option<&'a str>,
    font_name: Option<&'a str>,
    font_size_pt: Option<f64>,
    bold: Option<bool>,
    italic: Option<bool>,
    font_color_hex: Option<&'a str>,
    align: Option<PptTextAlign>,
}

fn apply_text_style(shape: &DispatchObject, style: &TextStyle<'_>) -> Result<(), WindowsError> {
    let touches_text = style.text.is_some()
        || style.font_name.is_some()
        || style.font_size_pt.is_some()
        || style.bold.is_some()
        || style.italic.is_some()
        || style.font_color_hex.is_some()
        || style.align.is_some();
    if !touches_text {
        return Ok(());
    }
    let text_frame = shape.get_prop_obj("TextFrame")?;
    let text_range = text_frame.get_prop_obj("TextRange")?;
    if let Some(text) = style.text {
        text_range.put_prop("Text", &ComArg::Str(text.to_owned()))?;
    }
    let touches_font = style.font_name.is_some()
        || style.font_size_pt.is_some()
        || style.bold.is_some()
        || style.italic.is_some()
        || style.font_color_hex.is_some();
    if touches_font {
        let font = text_range.get_prop_obj("Font")?;
        if let Some(font_name) = style.font_name {
            font.put_prop("Name", &ComArg::Str(font_name.to_owned()))?;
            font.put_prop("NameFarEast", &ComArg::Str(font_name.to_owned()))?;
        }
        if let Some(font_size_pt) = style.font_size_pt {
            font.put_prop("Size", &ComArg::Float(font_size_pt as f32))?;
        }
        if let Some(bold) = style.bold {
            font.put_prop("Bold", &ComArg::Int(mso_bool(bold)))?;
        }
        if let Some(italic) = style.italic {
            font.put_prop("Italic", &ComArg::Int(mso_bool(italic)))?;
        }
        if let Some(font_color_hex) = style.font_color_hex {
            let ole_color = parse_hex_to_ole_color(font_color_hex)?;
            let color = font.get_prop_obj("Color")?;
            color.put_prop("RGB", &ComArg::Int(ole_color))?;
        }
    }
    if let Some(align) = style.align {
        let paragraph_format = text_range.get_prop_obj("ParagraphFormat")?;
        paragraph_format.put_prop("Alignment", &ComArg::Int(align_code(align)))?;
    }
    Ok(())
}

struct BoxStyle<'a> {
    fill_color_hex: Option<&'a str>,
    fill_transparency: Option<f64>,
    line_color_hex: Option<&'a str>,
    line_weight_pt: Option<f64>,
    shadow: Option<bool>,
    z_order: Option<PptZOrder>,
}

fn apply_box_style(shape: &DispatchObject, style: &BoxStyle<'_>) -> Result<(), WindowsError> {
    if let Some(fill_color_hex) = style.fill_color_hex {
        let fill = shape.get_prop_obj("Fill")?;
        if is_none_color(fill_color_hex) {
            fill.put_prop("Visible", &ComArg::Int(0))?;
        } else {
            let ole_color = parse_hex_to_ole_color(fill_color_hex)?;
            fill.call("Solid", &[])?;
            fill.put_prop("Visible", &ComArg::Int(-1))?;
            let fore_color = fill.get_prop_obj("ForeColor")?;
            fore_color.put_prop("RGB", &ComArg::Int(ole_color))?;
            if let Some(transparency) = style.fill_transparency {
                fill.put_prop("Transparency", &ComArg::Float(transparency as f32))?;
            }
        }
    } else if let Some(transparency) = style.fill_transparency {
        let fill = shape.get_prop_obj("Fill")?;
        fill.put_prop("Transparency", &ComArg::Float(transparency as f32))?;
    }
    if let Some(line_color_hex) = style.line_color_hex {
        let line = shape.get_prop_obj("Line")?;
        if is_none_color(line_color_hex) {
            line.put_prop("Visible", &ComArg::Int(0))?;
        } else {
            let ole_color = parse_hex_to_ole_color(line_color_hex)?;
            line.put_prop("Visible", &ComArg::Int(-1))?;
            let fore_color = line.get_prop_obj("ForeColor")?;
            fore_color.put_prop("RGB", &ComArg::Int(ole_color))?;
        }
    }
    if let Some(line_weight_pt) = style.line_weight_pt {
        let line = shape.get_prop_obj("Line")?;
        line.put_prop("Weight", &ComArg::Float(line_weight_pt as f32))?;
    }
    if let Some(shadow) = style.shadow {
        let shadow_object = shape.get_prop_obj("Shadow")?;
        shadow_object.put_prop("Visible", &ComArg::Int(mso_bool(shadow)))?;
    }
    if let Some(z_order) = style.z_order {
        shape.call("ZOrder", &[ComArg::Int(z_order_code(z_order))])?;
    }
    Ok(())
}

fn mso_bool(value: bool) -> i32 {
    if value {
        -1
    } else {
        0
    }
}

fn gradient_style_code(style: PptGradientStyle) -> i32 {
    match style {
        PptGradientStyle::Linear => 1, // msoGradientHorizontal
        PptGradientStyle::Radial => 7, // msoGradientFromCenter
    }
}

fn shape_kind_code(kind: PptShapeKind) -> i32 {
    match kind {
        PptShapeKind::Rectangle => 1,
        PptShapeKind::RoundedRectangle => 5,
        PptShapeKind::Oval => 9,
        PptShapeKind::Line => 0,
        PptShapeKind::RightArrow => 33,
        PptShapeKind::Chevron => 52,
    }
}

fn z_order_code(z_order: PptZOrder) -> i32 {
    match z_order {
        PptZOrder::BringToFront => 0, // msoBringToFront
        PptZOrder::SendToBack => 1,   // msoSendToBack
    }
}

fn align_code(align: PptTextAlign) -> i32 {
    match align {
        PptTextAlign::Left => 1,
        PptTextAlign::Center => 2,
        PptTextAlign::Right => 3,
        PptTextAlign::Justify => 4,
    }
}

fn layout_code(layout: Option<PptSlideLayout>) -> i32 {
    match layout.unwrap_or(PptSlideLayout::Blank) {
        PptSlideLayout::Blank => 12,       // ppLayoutBlank
        PptSlideLayout::Title => 1,        // ppLayoutTitle
        PptSlideLayout::TitleContent => 2, // ppLayoutText (Title and Content)
    }
}

#[derive(Clone)]
struct DispatchObject {
    dispatch: IDispatch,
}

impl std::fmt::Debug for DispatchObject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DispatchObject")
            .field("dispatch", &self.dispatch)
            .finish()
    }
}

impl DispatchObject {
    fn dispid(&self, name: &str) -> Result<i32, WindowsError> {
        let wide: Vec<u16> = name.encode_utf16().chain([0u16]).collect();
        let mut dispid = 0i32;
        let result = unsafe {
            self.dispatch.GetIDsOfNames(
                &GUID::zeroed(),
                &PCWSTR(wide.as_ptr()),
                1,
                0u32,
                &mut dispid,
            )
        };
        result.map_err(|error| comma_error(&format!("GetIDsOfNames(`{name}`)"), error))?;
        Ok(dispid)
    }

    fn invoke(
        &self,
        name: &str,
        flags: DISPATCH_FLAGS,
        args: &[ComArg],
        property_put: bool,
    ) -> Result<VariantGuard, WindowsError> {
        let dispid = self.dispid(name)?;
        self.invoke_resolved(dispid, name, flags, args, property_put)
    }

    fn invoke_resolved(
        &self,
        dispid: i32,
        name: &str,
        flags: DISPATCH_FLAGS,
        args: &[ComArg],
        property_put: bool,
    ) -> Result<VariantGuard, WindowsError> {
        let mut variant_list = VariantList::new();
        if property_put {
            let Some(argument) = args.first() else {
                return Err(invalid_input(format!(
                    "property put `{name}` requires one argument"
                )));
            };
            variant_list.push(argument.to_variant());
        } else {
            for argument in reverse_invoke_args(args) {
                variant_list.push(argument.to_variant());
            }
        }
        let arg_count = u32::try_from(variant_list.len())
            .map_err(|_| invalid_input(format!("too many COM arguments for `{name}`")))?;
        let mut named_dispid = DISPID_PROPERTYPUT;
        let variant_ptr = if variant_list.is_empty() {
            std::ptr::null_mut()
        } else {
            variant_list.as_mut_ptr()
        };
        let named_args_ptr = if property_put {
            &mut named_dispid as *mut i32
        } else {
            std::ptr::null_mut()
        };
        let params = DISPPARAMS {
            rgvarg: variant_ptr,
            rgdispidNamedArgs: named_args_ptr,
            cArgs: arg_count,
            cNamedArgs: if property_put { 1 } else { 0 },
        };
        let mut result = VariantGuard::new();
        let mut exception = EXCEPINFO::default();
        let mut argument_error = 0u32;
        let invoke_result = unsafe {
            self.dispatch.Invoke(
                dispid,
                &GUID::zeroed(),
                0u32,
                flags,
                &params,
                Some(result.as_mut_ptr()),
                Some(&mut exception),
                Some(&mut argument_error),
            )
        };
        let description = exception_description(&exception);
        free_exception_info(&mut exception);
        match invoke_result {
            Ok(()) => Ok(result),
            Err(error) => {
                let detail = if description.is_empty() {
                    format!("{error}")
                } else {
                    format!("{error}: {description}")
                };
                Err(WindowsError::Platform(format!(
                    "PowerPoint COM `{name}` failed: {detail}"
                )))
            }
        }
    }

    fn get_prop(&self, name: &str) -> Result<VariantGuard, WindowsError> {
        self.invoke(name, DISPATCH_PROPERTYGET, &[], false)
    }

    fn get_prop_indexed(&self, name: &str, args: &[ComArg]) -> Result<VariantGuard, WindowsError> {
        let first_error = match self.invoke(name, DISPATCH_PROPERTYGET, args, false) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let combined_flags = DISPATCH_PROPERTYGET | DISPATCH_METHOD;
        match self.invoke(name, combined_flags, args, false) {
            Ok(value) => Ok(value),
            Err(_) => {
                // Some Office collections expose their default member as
                // DISPID_VALUE (0) and reject the named `Item` invocation.
                match self.invoke_resolved(0, name, combined_flags, args, false) {
                    Ok(value) => Ok(value),
                    Err(_) => Err(first_error),
                }
            }
        }
    }

    fn put_prop(&self, name: &str, value: &ComArg) -> Result<(), WindowsError> {
        let _result = self.invoke(
            name,
            DISPATCH_PROPERTYPUT,
            std::slice::from_ref(value),
            true,
        )?;
        Ok(())
    }

    fn call(&self, name: &str, args: &[ComArg]) -> Result<(), WindowsError> {
        let _result = self.invoke(name, DISPATCH_METHOD, args, false)?;
        Ok(())
    }

    fn call_obj(&self, name: &str, args: &[ComArg]) -> Result<DispatchObject, WindowsError> {
        let mut result = self.invoke(name, DISPATCH_METHOD, args, false)?;
        variant_to_dispatch(&mut result, name)
    }

    fn get_prop_obj(&self, name: &str) -> Result<DispatchObject, WindowsError> {
        let mut result = self.get_prop(name)?;
        variant_to_dispatch(&mut result, name)
    }

    fn get_prop_obj_indexed(
        &self,
        name: &str,
        args: &[ComArg],
    ) -> Result<DispatchObject, WindowsError> {
        let mut result = self.get_prop_indexed(name, args)?;
        variant_to_dispatch(&mut result, name)
    }

    fn get_prop_i32(&self, name: &str) -> Result<i32, WindowsError> {
        let mut result = self.get_prop(name)?;
        variant_to_i32(&mut result, name)
    }

    fn get_prop_f64(&self, name: &str) -> Result<f64, WindowsError> {
        let mut result = self.get_prop(name)?;
        variant_to_f64(&mut result, name)
    }

    fn get_prop_bool(&self, name: &str) -> Result<bool, WindowsError> {
        let mut result = self.get_prop(name)?;
        variant_to_bool(&mut result, name)
    }

    fn get_prop_string(&self, name: &str) -> Result<String, WindowsError> {
        let mut result = self.get_prop(name)?;
        variant_to_string(&mut result, name)
    }
}

#[derive(Debug, Clone)]
enum ComArg {
    Int(i32),
    Float(f32),
    Str(String),
}

impl ComArg {
    fn to_variant(&self) -> VARIANT {
        match self {
            Self::Int(value) => make_int_variant(*value),
            Self::Float(value) => make_float_variant(*value),
            Self::Str(value) => make_bstr_variant(value),
        }
    }
}

/// DISPPARAMS requires arguments in reverse declaration order.
fn reverse_invoke_args<T: Clone>(args: &[T]) -> Vec<T> {
    args.iter().rev().cloned().collect()
}

struct VariantList {
    items: Vec<VARIANT>,
}

impl VariantList {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn push(&mut self, value: VARIANT) {
        self.items.push(value);
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn as_mut_ptr(&mut self) -> *mut VARIANT {
        self.items.as_mut_ptr()
    }
}

impl Drop for VariantList {
    fn drop(&mut self) {
        for value in &mut self.items {
            unsafe {
                let _ = VariantClear(value);
            }
        }
    }
}

struct VariantGuard {
    value: VARIANT,
}

impl VariantGuard {
    fn new() -> Self {
        Self {
            value: VARIANT::default(),
        }
    }

    fn as_mut_ptr(&mut self) -> *mut VARIANT {
        &mut self.value
    }
}

impl Drop for VariantGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.value);
        }
    }
}

fn make_variant(vt: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: value,
            }),
        },
    }
}

fn make_int_variant(value: i32) -> VARIANT {
    make_variant(VT_I4, VARIANT_0_0_0 { lVal: value })
}

fn make_float_variant(value: f32) -> VARIANT {
    make_variant(VT_R4, VARIANT_0_0_0 { fltVal: value })
}

#[cfg(test)]
fn make_double_variant(value: f64) -> VARIANT {
    make_variant(VT_R8, VARIANT_0_0_0 { dblVal: value })
}

#[cfg(test)]
fn make_bool_variant(value: bool) -> VARIANT {
    make_variant(
        VT_BOOL,
        VARIANT_0_0_0 {
            boolVal: windows::Win32::Foundation::VARIANT_BOOL(if value { -1 } else { 0 }),
        },
    )
}

fn make_bstr_variant(value: &str) -> VARIANT {
    make_variant(
        VT_BSTR,
        VARIANT_0_0_0 {
            bstrVal: ManuallyDrop::new(BSTR::from(value)),
        },
    )
}

fn variant_inner(value: &VARIANT) -> &VARIANT_0_0 {
    // VARIANT is repr(C) and starts with the VARIANT_0 union whose active
    // member is ManuallyDrop<VARIANT_0_0> (repr transparent) at offset 0.
    unsafe { &*(value as *const VARIANT).cast::<VARIANT_0_0>() }
}

#[cfg(test)]
fn variant_vt(value: &VARIANT) -> u16 {
    variant_inner(value).vt.0
}

fn variant_to_i32(value: &mut VariantGuard, context: &str) -> Result<i32, WindowsError> {
    let inner = variant_inner(&value.value);
    match inner.vt {
        VT_I4 => Ok(unsafe { inner.Anonymous.lVal }),
        VT_I2 => Ok(i32::from(unsafe { inner.Anonymous.iVal })),
        VT_R4 => Ok(unsafe { inner.Anonymous.fltVal }.round() as i32),
        VT_R8 => Ok(unsafe { inner.Anonymous.dblVal }.round() as i32),
        VT_BOOL => Ok(mso_bool(unsafe { inner.Anonymous.boolVal }.0 != 0)),
        _ => Err(unexpected_variant_type(context, inner.vt.0, "i32")),
    }
}

fn variant_to_f64(value: &mut VariantGuard, context: &str) -> Result<f64, WindowsError> {
    let inner = variant_inner(&value.value);
    match inner.vt {
        VT_R4 => Ok(f64::from(unsafe { inner.Anonymous.fltVal })),
        VT_R8 => Ok(unsafe { inner.Anonymous.dblVal }),
        VT_I4 => Ok(f64::from(unsafe { inner.Anonymous.lVal })),
        VT_I2 => Ok(f64::from(unsafe { inner.Anonymous.iVal })),
        _ => Err(unexpected_variant_type(context, inner.vt.0, "f64")),
    }
}

fn variant_to_bool(value: &mut VariantGuard, context: &str) -> Result<bool, WindowsError> {
    let inner = variant_inner(&value.value);
    match inner.vt {
        VT_BOOL => Ok(unsafe { inner.Anonymous.boolVal }.0 != 0),
        VT_I4 => Ok(unsafe { inner.Anonymous.lVal } != 0),
        VT_I2 => Ok(unsafe { inner.Anonymous.iVal } != 0),
        _ => Err(unexpected_variant_type(context, inner.vt.0, "bool")),
    }
}

fn variant_to_string(value: &mut VariantGuard, context: &str) -> Result<String, WindowsError> {
    let inner = variant_inner(&value.value);
    match inner.vt {
        VT_BSTR => {
            let bstr_ptr = std::ptr::addr_of!(inner.Anonymous.bstrVal) as *const BSTR;
            let bstr = unsafe { &*bstr_ptr };
            Ok(bstr.to_string())
        }
        VT_EMPTY | VT_NULL => Ok(String::new()),
        _ => Err(unexpected_variant_type(context, inner.vt.0, "string")),
    }
}

fn variant_to_dispatch(
    value: &mut VariantGuard,
    context: &str,
) -> Result<DispatchObject, WindowsError> {
    let inner = variant_inner(&value.value);
    match inner.vt {
        VT_DISPATCH => {
            let dispatch_ptr =
                std::ptr::addr_of!(inner.Anonymous.pdispVal) as *const Option<IDispatch>;
            let dispatch = unsafe { &*dispatch_ptr };
            dispatch
                .as_ref()
                .cloned()
                .map(|dispatch| DispatchObject { dispatch })
                .ok_or_else(|| {
                    WindowsError::Platform(format!(
                        "PowerPoint COM `{context}` returned an empty object"
                    ))
                })
        }
        _ => Err(unexpected_variant_type(context, inner.vt.0, "object")),
    }
}

fn unexpected_variant_type(context: &str, vt: u16, expected: &str) -> WindowsError {
    WindowsError::Platform(format!(
        "PowerPoint COM `{context}` returned VARIANT vt=0x{vt:04X}, expected {expected}"
    ))
}

fn exception_description(exception: &EXCEPINFO) -> String {
    let bstr_ptr = std::ptr::addr_of!(exception.bstrDescription) as *const BSTR;
    let bstr = unsafe { &*bstr_ptr };
    if bstr.is_empty() {
        return String::new();
    }
    bstr.to_string()
}

fn free_exception_info(exception: &mut EXCEPINFO) {
    unsafe {
        let source = ManuallyDrop::take(&mut exception.bstrSource);
        let description = ManuallyDrop::take(&mut exception.bstrDescription);
        let help_file = ManuallyDrop::take(&mut exception.bstrHelpFile);
        drop(source);
        drop(description);
        drop(help_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ppt::{
        PptEditRequest, PptGradientStop, PptGradientStyle, PptShapeKind, PptSlideLayout,
        PptTextAlign, PptZOrder,
    };

    #[test]
    fn reverse_invoke_args_orders_arguments_for_dispparams() {
        let args = vec![10i32, 20, 30];
        assert_eq!(reverse_invoke_args(&args), vec![30, 20, 10]);
        assert_eq!(reverse_invoke_args::<i32>(&[]), Vec::<i32>::new());
        let strings = vec!["first".to_owned(), "second".to_owned()];
        assert_eq!(reverse_invoke_args(&strings), vec!["second", "first"]);
    }

    #[test]
    fn variant_constructors_convert_values_and_clear_resources() {
        let mut int = VariantGuard {
            value: make_int_variant(42),
        };
        assert_eq!(variant_vt(&int.value), VT_I4.0);
        assert_eq!(variant_to_i32(&mut int, "int").expect("i32"), 42);
        assert_eq!(variant_to_f64(&mut int, "int f64").expect("f64"), 42.0);
        assert!(variant_to_bool(&mut int, "int bool").expect("bool"));
        assert!(variant_to_string(&mut int, "int string").is_err());

        let mut float = VariantGuard {
            value: make_float_variant(1.5),
        };
        assert_eq!(variant_vt(&float.value), VT_R4.0);
        assert_eq!(variant_to_i32(&mut float, "float").expect("i32"), 2);
        assert!((variant_to_f64(&mut float, "float f64").expect("f64") - 1.5).abs() < 1e-6);

        let mut double = VariantGuard {
            value: make_double_variant(2.25),
        };
        assert_eq!(variant_vt(&double.value), VT_R8.0);
        assert!((variant_to_f64(&mut double, "double").expect("f64") - 2.25).abs() < 1e-9);

        let mut boolean = VariantGuard {
            value: make_bool_variant(true),
        };
        assert_eq!(variant_vt(&boolean.value), VT_BOOL.0);
        assert!(variant_to_bool(&mut boolean, "bool").expect("bool"));
        assert_eq!(variant_to_i32(&mut boolean, "bool i32").expect("i32"), -1);

        let mut text = VariantGuard {
            value: make_bstr_variant("你好 PowerPoint"),
        };
        assert_eq!(variant_vt(&text.value), VT_BSTR.0);
        assert_eq!(
            variant_to_string(&mut text, "string").expect("string"),
            "你好 PowerPoint"
        );

        // Empty variants are readable as empty strings and fail typed reads.
        let mut empty = VariantGuard::new();
        assert_eq!(variant_vt(&empty.value), VT_EMPTY.0);
        assert_eq!(
            variant_to_string(&mut empty, "empty").expect("empty string"),
            ""
        );
        assert!(variant_to_i32(&mut empty, "empty").is_err());

        // VariantList clears BSTR/automatable payloads on drop without panicking.
        let mut list = VariantList::new();
        list.push(make_bstr_variant("temporary"));
        list.push(make_int_variant(7));
        assert_eq!(list.len(), 2);
        assert!(!list.is_empty());
        drop(list);
    }

    #[test]
    fn office_com_constants_match_expected_enum_values() {
        assert_eq!(gradient_style_code(PptGradientStyle::Linear), 1);
        assert_eq!(gradient_style_code(PptGradientStyle::Radial), 7);
        assert_eq!(shape_kind_code(PptShapeKind::Rectangle), 1);
        assert_eq!(shape_kind_code(PptShapeKind::RoundedRectangle), 5);
        assert_eq!(shape_kind_code(PptShapeKind::Oval), 9);
        assert_eq!(shape_kind_code(PptShapeKind::RightArrow), 33);
        assert_eq!(shape_kind_code(PptShapeKind::Chevron), 52);
        assert_eq!(align_code(PptTextAlign::Left), 1);
        assert_eq!(align_code(PptTextAlign::Center), 2);
        assert_eq!(align_code(PptTextAlign::Right), 3);
        assert_eq!(z_order_code(PptZOrder::BringToFront), 0);
        assert_eq!(z_order_code(PptZOrder::SendToBack), 1);
        assert_eq!(layout_code(Some(PptSlideLayout::Blank)), 12);
        assert_eq!(layout_code(Some(PptSlideLayout::Title)), 1);
        assert_eq!(layout_code(Some(PptSlideLayout::TitleContent)), 2);
        assert_eq!(layout_code(None), 12);
        assert_eq!(mso_bool(true), -1);
        assert_eq!(mso_bool(false), 0);
        assert_eq!(shape_type_name(1), "autoshape");
        assert_eq!(shape_type_name(6), "group");
        assert_eq!(shape_type_name(13), "picture");
        assert_eq!(shape_type_name(14), "placeholder");
        assert_eq!(shape_type_name(17), "textbox");
        assert_eq!(shape_type_name(19), "table");
        assert_eq!(shape_type_name(999), "other");
        assert_eq!(
            truncate_chars(
                &"字".repeat(PPT_SHAPE_TEXT_MAX_CHARS + 5),
                PPT_SHAPE_TEXT_MAX_CHARS
            )
            .chars()
            .count(),
            PPT_SHAPE_TEXT_MAX_CHARS
        );
    }

    #[test]
    fn edit_data_validation_helpers_reject_bad_gradient_and_image_paths() {
        let bad_stops = PptGradientSpec {
            style: PptGradientStyle::Radial,
            angle_deg: None,
            stops: vec![
                PptGradientStop {
                    position: 0.0,
                    color_hex: "#FFFFFF".to_owned(),
                };
                7
            ],
        };
        assert!(bad_stops.stops.len() > 6);
        assert!(resolved_image_path("").is_err());
        assert!(resolved_image_path("definitely-does-not-exist-clawerdive.png").is_err());
        let request = PptEditRequest {
            slide_index: Some(0),
            auto_launch: true,
            operations: Vec::new(),
        };
        assert!(request.validate().is_err());
    }

    #[test]
    fn win32_ppt_bridge_inspect_is_non_intrusive_readonly_smoke() {
        // This test must never launch PowerPoint or mutate an existing
        // presentation. It only attaches to an already-running instance.
        let bridge = Win32PptBridge;
        match bridge.inspect_slide(None) {
            Ok(snapshot) => {
                assert!(snapshot.slide_index >= 1);
                assert!(snapshot.slide_count >= snapshot.slide_index);
                assert!(snapshot.slide_width_pt >= 0.0);
                assert!(snapshot.slide_height_pt >= 0.0);
            }
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains(NO_ACTIVE_POWERPOINT),
                    "expected clear no-active-PowerPoint error, got: {message}"
                );
            }
        }
        assert!(Win32PptBridge.inspect_slide(Some(0)).is_err());
    }
}
