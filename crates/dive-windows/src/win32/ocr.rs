//! `Windows.Media.Ocr` implementation of the platform-neutral OCR contract.
//!
//! The engine is created once per provider (preferring `zh-Hans-CN`, which
//! recognizes mixed Chinese/English text) and can be called from any worker
//! thread: each call ensures the calling thread has a COM apartment
//! (`COINIT_MULTITHREADED`) without failing on threads already initialized as
//! STA/MTA.

use std::cell::Cell;
use std::time::Instant;

use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::coords::MonitorRect;
use crate::error::WindowsError;
use crate::ocr::{normalize_cjk_text, OcrImageRef, OcrLine, OcrPageResult, OcrProvider, OcrWord};

/// Preferred OCR recognizer language (Simplified Chinese + Latin script).
pub const PREFERRED_OCR_LANGUAGE_TAG: &str = "zh-Hans-CN";

/// Fallback max image dimension when the engine does not report one.
const FALLBACK_MAX_IMAGE_DIMENSION: u32 = 4096;

thread_local! {
    static COM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

/// Ensure the calling thread has a COM/WinRT apartment.
///
/// The initialization is intentionally kept for the lifetime of the thread
/// and never balanced with `CoUninitialize`: tearing the apartment down would
/// invalidate WinRT objects (such as a cached `OcrEngine`) created during the
/// previous apartment epoch, and Windows releases the apartment on thread
/// exit anyway. Threads that are already in an STA are accepted as-is because
/// `OcrEngine` and `SoftwareBitmap` are agile.
fn ensure_thread_com_initialized() -> Result<(), WindowsError> {
    COM_INITIALIZED.with(|initialized| {
        if initialized.get() {
            return Ok(());
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() || hr == RPC_E_CHANGED_MODE {
            initialized.set(true);
            Ok(())
        } else {
            Err(WindowsError::Platform(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: {}",
                hr.message()
            )))
        }
    })
}

/// Windows 10/11 built-in OCR engine (`Windows.Media.Ocr`).
pub struct Win32OcrProvider {
    engine: OcrEngine,
    language_tag: String,
    max_dimension: u32,
}

impl Win32OcrProvider {
    /// Create the OCR engine, preferring `zh-Hans-CN` and falling back to the
    /// user profile languages.
    pub fn new() -> Result<Self, WindowsError> {
        ensure_thread_com_initialized()?;
        let preferred_tag = HSTRING::from(PREFERRED_OCR_LANGUAGE_TAG);
        let preferred_engine = Language::CreateLanguage(&preferred_tag)
            .ok()
            .filter(|language| OcrEngine::IsLanguageSupported(language).unwrap_or(false))
            .and_then(|language| OcrEngine::TryCreateFromLanguage(&language).ok());
        let engine = match preferred_engine {
            Some(engine) => engine,
            None => OcrEngine::TryCreateFromUserProfileLanguages().map_err(|error| {
                WindowsError::Unsupported(format!(
                    "no Windows.Media.Ocr recognizer language is available (install a language OCR pack): {error}"
                ))
            })?,
        };
        let language_tag = engine
            .RecognizerLanguage()
            .and_then(|language| language.LanguageTag())
            .map(|tag| tag.to_string_lossy())
            .ok()
            .filter(|tag| !tag.trim().is_empty())
            .unwrap_or_else(|| PREFERRED_OCR_LANGUAGE_TAG.to_owned());
        let max_dimension = OcrEngine::MaxImageDimension()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(FALLBACK_MAX_IMAGE_DIMENSION);
        Ok(Self {
            engine,
            language_tag,
            max_dimension,
        })
    }

    /// Recognizer max image dimension (both width and height).
    pub fn max_dimension(&self) -> u32 {
        self.max_dimension
    }
}

struct PreparedImage {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    scale_x: f64,
    scale_y: f64,
}

fn ocr_platform_error(context: &str, error: &windows::core::Error) -> WindowsError {
    WindowsError::Platform(format!("OCR {context} failed: {error}"))
}

fn validate_image(image: OcrImageRef<'_>) -> Result<(), WindowsError> {
    if image.width == 0 || image.height == 0 {
        return Err(WindowsError::InvalidInput(
            "OCR image width and height must be greater than 0".to_owned(),
        ));
    }
    let expected = usize::try_from(image.width)
        .ok()
        .and_then(|width| {
            usize::try_from(image.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| WindowsError::InvalidInput("OCR image dimensions overflow".to_owned()))?;
    if image.bgra.len() != expected {
        return Err(WindowsError::InvalidInput(format!(
            "OCR image buffer length {} does not match {}x{}x4 = {expected}",
            image.bgra.len(),
            image.width,
            image.height
        )));
    }
    Ok(())
}

fn prepare_pixels(
    image: OcrImageRef<'_>,
    max_dimension: u32,
) -> Result<PreparedImage, WindowsError> {
    let max_dimension = max_dimension.max(1);
    if image.width <= max_dimension && image.height <= max_dimension {
        return Ok(PreparedImage {
            pixels: image.bgra.to_vec(),
            width: image.width,
            height: image.height,
            scale_x: 1.0,
            scale_y: 1.0,
        });
    }
    let longest = image.width.max(image.height);
    let ratio = f64::from(max_dimension) / f64::from(longest);
    let target_width = ((f64::from(image.width) * ratio).floor() as u32)
        .clamp(1, max_dimension)
        .min(image.width);
    let target_height = ((f64::from(image.height) * ratio).floor() as u32)
        .clamp(1, max_dimension)
        .min(image.height);
    let target_len = usize::try_from(target_width)
        .ok()
        .and_then(|width| {
            usize::try_from(target_height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| WindowsError::InvalidInput("OCR downscale size overflow".to_owned()))?;
    let mut pixels = vec![0u8; target_len];
    for ty in 0..target_height {
        let sy = (((f64::from(ty) + 0.5) * f64::from(image.height) / f64::from(target_height))
            .floor() as u32)
            .min(image.height - 1);
        for tx in 0..target_width {
            let sx = (((f64::from(tx) + 0.5) * f64::from(image.width) / f64::from(target_width))
                .floor() as u32)
                .min(image.width - 1);
            let source = (usize::try_from(sy).unwrap_or(0)
                * usize::try_from(image.width).unwrap_or(0)
                + usize::try_from(sx).unwrap_or(0))
                * 4;
            let target = (usize::try_from(ty).unwrap_or(0)
                * usize::try_from(target_width).unwrap_or(0)
                + usize::try_from(tx).unwrap_or(0))
                * 4;
            if let (Some(source), Some(target)) = (
                image.bgra.get(source..source + 4),
                pixels.get_mut(target..target + 4),
            ) {
                target.copy_from_slice(source);
            }
        }
    }
    Ok(PreparedImage {
        pixels,
        width: target_width,
        height: target_height,
        scale_x: f64::from(image.width) / f64::from(target_width),
        scale_y: f64::from(image.height) / f64::from(target_height),
    })
}

fn rect_to_monitor(
    rect: windows::Foundation::Rect,
    origin_x: i32,
    origin_y: i32,
    scale_x: f64,
    scale_y: f64,
) -> MonitorRect {
    let left = (f64::from(rect.X) * scale_x).max(0.0);
    let top = (f64::from(rect.Y) * scale_y).max(0.0);
    let width = (f64::from(rect.Width) * scale_x).max(0.0);
    let height = (f64::from(rect.Height) * scale_y).max(0.0);
    let to_i32 = |value: f64| -> i32 {
        let rounded = value.round();
        if !rounded.is_finite() {
            return 0;
        }
        rounded.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    };
    let to_u32 = |value: f64| -> u32 {
        let rounded = value.round();
        if !rounded.is_finite() {
            return 0;
        }
        rounded.clamp(0.0, f64::from(u32::MAX)) as u32
    };
    MonitorRect {
        origin_x: origin_x.saturating_add(to_i32(left)),
        origin_y: origin_y.saturating_add(to_i32(top)),
        width: to_u32(width),
        height: to_u32(height),
    }
}

fn union_word_bounds(words: &[OcrWord]) -> Option<MonitorRect> {
    let first = words.first()?;
    let mut min_x = i64::from(first.bounds.origin_x);
    let mut min_y = i64::from(first.bounds.origin_y);
    let mut max_x = min_x + i64::from(first.bounds.width);
    let mut max_y = min_y + i64::from(first.bounds.height);
    for word in &words[1..] {
        let left = i64::from(word.bounds.origin_x);
        let top = i64::from(word.bounds.origin_y);
        min_x = min_x.min(left);
        min_y = min_y.min(top);
        max_x = max_x.max(left + i64::from(word.bounds.width));
        max_y = max_y.max(top + i64::from(word.bounds.height));
    }
    let clamp_i32 = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let clamp_u32 = |value: i64| value.clamp(0, i64::from(u32::MAX)) as u32;
    Some(MonitorRect {
        origin_x: clamp_i32(min_x),
        origin_y: clamp_i32(min_y),
        width: clamp_u32(max_x.saturating_sub(min_x)),
        height: clamp_u32(max_y.saturating_sub(min_y)),
    })
}

fn extract_lines(
    result: &OcrResult,
    image: OcrImageRef<'_>,
    scale_x: f64,
    scale_y: f64,
) -> Result<Vec<OcrLine>, WindowsError> {
    let lines_view = result
        .Lines()
        .map_err(|error| ocr_platform_error("read lines", &error))?;
    let line_count = lines_view
        .Size()
        .map_err(|error| ocr_platform_error("read line count", &error))?;
    let mut lines = Vec::with_capacity(usize::try_from(line_count).unwrap_or(0));
    for line_index in 0..line_count {
        let line = lines_view
            .GetAt(line_index)
            .map_err(|error| ocr_platform_error("read line", &error))?;
        let words_view = line
            .Words()
            .map_err(|error| ocr_platform_error("read words", &error))?;
        let word_count = words_view
            .Size()
            .map_err(|error| ocr_platform_error("read word count", &error))?;
        let mut words = Vec::with_capacity(usize::try_from(word_count).unwrap_or(0));
        for word_index in 0..word_count {
            let word = words_view
                .GetAt(word_index)
                .map_err(|error| ocr_platform_error("read word", &error))?;
            let rect = word
                .BoundingRect()
                .map_err(|error| ocr_platform_error("read word bounds", &error))?;
            let text = word
                .Text()
                .map(|value| value.to_string_lossy())
                .unwrap_or_default();
            let bounds = rect_to_monitor(rect, image.origin_x, image.origin_y, scale_x, scale_y);
            words.push(OcrWord { text, bounds });
        }
        let raw_text = line
            .Text()
            .map(|value| value.to_string_lossy())
            .unwrap_or_default();
        let text = if raw_text.trim().is_empty() {
            let joined = words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            normalize_cjk_text(&joined)
        } else {
            normalize_cjk_text(&raw_text)
        };
        let bounds = union_word_bounds(&words).unwrap_or(MonitorRect {
            origin_x: image.origin_x,
            origin_y: image.origin_y,
            width: 0,
            height: 0,
        });
        lines.push(OcrLine {
            text,
            words,
            bounds,
        });
    }
    Ok(lines)
}

impl OcrProvider for Win32OcrProvider {
    fn recognize_bgra(&self, image: OcrImageRef<'_>) -> Result<OcrPageResult, WindowsError> {
        ensure_thread_com_initialized()?;
        validate_image(image)?;
        let started = Instant::now();
        let prepared = prepare_pixels(image, self.max_dimension)?;
        let width = i32::try_from(prepared.width)
            .map_err(|_| WindowsError::InvalidInput("OCR image width exceeds i32".to_owned()))?;
        let height = i32::try_from(prepared.height)
            .map_err(|_| WindowsError::InvalidInput("OCR image height exceeds i32".to_owned()))?;
        let writer = DataWriter::new()
            .map_err(|error| ocr_platform_error("create pixel buffer writer", &error))?;
        writer
            .WriteBytes(&prepared.pixels)
            .map_err(|error| ocr_platform_error("write pixel buffer", &error))?;
        let buffer = writer
            .DetachBuffer()
            .map_err(|error| ocr_platform_error("detach pixel buffer", &error))?;
        let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            width,
            height,
            BitmapAlphaMode::Ignore,
        )
        .map_err(|error| ocr_platform_error("create SoftwareBitmap", &error))?;
        let operation = self
            .engine
            .RecognizeAsync(&bitmap)
            .map_err(|error| ocr_platform_error("RecognizeAsync", &error))?;
        let result = operation
            .join()
            .map_err(|error| ocr_platform_error("RecognizeAsync join", &error))?;
        let lines = extract_lines(&result, image, prepared.scale_x, prepared.scale_y)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(OcrPageResult {
            language: self.language_tag.clone(),
            lines,
            elapsed_ms,
        })
    }

    fn language_tag(&self) -> &str {
        &self.language_tag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_rejects_invalid_image_buffers_before_touching_winrt() {
        let provider = Win32OcrProvider::new().expect("OCR engine should initialize on Windows");
        let empty = OcrImageRef {
            width: 0,
            height: 0,
            origin_x: 0,
            origin_y: 0,
            bgra: &[],
        };
        assert!(matches!(
            provider.recognize_bgra(empty),
            Err(WindowsError::InvalidInput(_))
        ));
        let short = OcrImageRef {
            width: 4,
            height: 4,
            origin_x: 0,
            origin_y: 0,
            bgra: &[0u8; 8],
        };
        assert!(matches!(
            provider.recognize_bgra(short),
            Err(WindowsError::InvalidInput(_))
        ));
    }

    #[test]
    fn rect_to_monitor_scales_and_applies_origin() {
        let rect = windows::Foundation::Rect {
            X: 10.0,
            Y: 20.0,
            Width: 30.0,
            Height: 40.0,
        };
        let scaled = rect_to_monitor(rect, -1920, 100, 2.0, 0.5);
        assert_eq!(scaled.origin_x, -1900);
        assert_eq!(scaled.origin_y, 110);
        assert_eq!(scaled.width, 60);
        assert_eq!(scaled.height, 20);
        let negative = windows::Foundation::Rect {
            X: -5.0,
            Y: -5.0,
            Width: -1.0,
            Height: -1.0,
        };
        let clamped = rect_to_monitor(negative, 10, 20, 1.0, 1.0);
        assert_eq!(
            clamped,
            MonitorRect {
                origin_x: 10,
                origin_y: 20,
                width: 0,
                height: 0
            }
        );
    }

    #[test]
    fn prepare_pixels_downscales_oversized_images_inside_max_dimension() {
        let width = 64u32;
        let height = 32u32;
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        // Mark the source pixel that center-sampling maps to the top-left
        // output pixel (sx = floor(0.5 * 64 / 32) = 1, sy = 1).
        let marker = (64 + 1) * 4;
        bgra[marker] = 0x11;
        bgra[marker + 1] = 0x22;
        bgra[marker + 2] = 0x33;
        bgra[marker + 3] = 0x44;
        let image = OcrImageRef {
            width,
            height,
            origin_x: 0,
            origin_y: 0,
            bgra: &bgra,
        };
        let prepared = prepare_pixels(image, 32).expect("downscale succeeds");
        assert_eq!(prepared.width, 32);
        assert_eq!(prepared.height, 16);
        assert_eq!(prepared.pixels.len(), 32 * 16 * 4);
        assert_eq!(&prepared.pixels[0..4], &[0x11, 0x22, 0x33, 0x44]);
        assert!((prepared.scale_x - 2.0).abs() < 1e-9);
        assert!((prepared.scale_y - 2.0).abs() < 1e-9);

        let untouched = prepare_pixels(image, 4096).expect("no downscale needed");
        assert_eq!(untouched.width, width);
        assert_eq!(untouched.height, height);
        assert_eq!(untouched.pixels, bgra);
        assert!((untouched.scale_x - 1.0).abs() < 1e-9);
    }

    /// Draw a line of text into a top-down 32-bit BGRA DIB using GDI.
    fn draw_text_bitmap(text: &str) -> (Vec<u8>, u32, u32) {
        use std::mem::size_of;

        use windows::core::w;
        use windows::Win32::Foundation::{COLORREF, RECT};
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
            GetDC, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor,
            ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS,
            DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_LEFT, DT_NOCLIP, DT_SINGLELINE,
            DT_TOP, FF_DONTCARE, FW_BOLD, OUT_DEFAULT_PRECIS, TRANSPARENT,
        };

        let width: i32 = 720;
        let height: i32 = 200;
        let pixel_bytes = usize::try_from(width * height * 4).expect("bitmap size fits usize");
        unsafe {
            let screen_dc = GetDC(None);
            assert!(!screen_dc.is_invalid(), "GetDC failed");
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            assert!(!mem_dc.is_invalid(), "CreateCompatibleDC failed");
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection failed");
            assert!(!bits.is_null(), "DIB bits must not be null");
            core::ptr::write_bytes(bits as *mut u8, 0xFF, pixel_bytes);
            let old_bitmap = SelectObject(mem_dc, bitmap.into());
            let font = CreateFontW(
                -72,
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                u32::from(DEFAULT_PITCH.0) | u32::from(FF_DONTCARE.0),
                w!("Microsoft YaHei"),
            );
            let old_font = if font.is_invalid() {
                None
            } else {
                Some(SelectObject(mem_dc, font.into()))
            };
            let _ = SetBkMode(mem_dc, TRANSPARENT);
            let _ = SetBkColor(mem_dc, COLORREF(0x00FF_FFFF));
            let _ = SetTextColor(mem_dc, COLORREF(0x0000_0000));
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            let mut rect = RECT {
                left: 24,
                top: 40,
                right: width - 10,
                bottom: height - 10,
            };
            let drawn = DrawTextW(
                mem_dc,
                &mut wide,
                &mut rect,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOCLIP,
            );
            assert!(drawn > 0, "DrawTextW failed");
            let pixels = core::slice::from_raw_parts(bits as *const u8, pixel_bytes).to_vec();
            if let Some(old_font) = old_font {
                SelectObject(mem_dc, old_font);
            }
            let _ = DeleteObject(font.into());
            SelectObject(mem_dc, old_bitmap);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            (pixels, width as u32, height as u32)
        }
    }

    #[test]
    fn win32_ocr_provider_initializes_and_recognizes_synthetic_buffer() {
        let provider = Win32OcrProvider::new().expect("OCR engine should initialize on Windows");
        assert!(!provider.language_tag().is_empty());
        assert!(provider.max_dimension() >= 1000);

        let (pixels, width, height) = draw_text_bitmap("天道超 Hello 123");
        let image = OcrImageRef {
            width,
            height,
            origin_x: 100,
            origin_y: 50,
            bgra: &pixels,
        };
        let page = provider
            .recognize_bgra(image)
            .expect("OCR should succeed on the synthetic bitmap");
        assert!(!page.lines.is_empty(), "expected at least one OCR line");
        let joined: String = page
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        println!(
            "OCR language={} elapsed_ms={:.1} lines={:?}",
            page.language, page.elapsed_ms, joined
        );
        assert!(
            page.elapsed_ms >= 0.0 && page.elapsed_ms < 5000.0,
            "implausible OCR elapsed_ms {}",
            page.elapsed_ms
        );

        // Physical coordinates must include the supplied origin.
        for line in &page.lines {
            assert!(line.bounds.origin_x >= 100, "line bounds must be offset");
            assert!(line.bounds.origin_y >= 50, "line bounds must be offset");
            for word in &line.words {
                assert!(!word.text.is_empty());
                assert!(word.bounds.origin_x >= 100);
                assert!(word.bounds.origin_y >= 50);
            }
        }
        assert!(page
            .lines
            .iter()
            .any(|line| line.bounds.width > 0 && line.bounds.height > 0));

        let lower = joined.to_lowercase();
        assert!(
            lower.contains("hello") || lower.contains("123"),
            "expected Latin digits/words to be recognized, got {joined:?}"
        );
        if page.language.to_lowercase().starts_with("zh") {
            assert!(
                joined.contains("天道超") || joined.contains("天道") || joined.contains("道超"),
                "expected Chinese text to be recognized with language {}, got {joined:?}",
                page.language
            );
        }

        // The matcher must locate the Chinese phrase with precise word bounds.
        if let Some(matched) = crate::ocr::match_ocr_target(&page, "天道超", None) {
            assert!(matched.confidence >= crate::ocr::DEFAULT_OCR_CONFIDENCE_THRESHOLD);
            assert!(matched.point.x >= 100 && matched.point.y >= 50);
            println!(
                "matched {:?} kind={:?} conf={:.3} point=({}, {}) bounds={:?}",
                matched.matched_text,
                matched.kind,
                matched.confidence,
                matched.point.x,
                matched.point.y,
                matched.bounds
            );
        } else if page.language.to_lowercase().starts_with("zh") {
            panic!("Chinese line did not match via match_ocr_target: {joined:?}");
        }
    }
}
