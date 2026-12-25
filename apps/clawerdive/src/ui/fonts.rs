//! Windows CJK system-font loading for egui.
//!
//! Chinese glyphs are not included in egui's default Latin font, so the
//! system Microsoft YaHei / SimHei / SimSun font is appended as a fallback
//! chain for both proportional and monospace UI text.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

const CJK_FONT_KEY: &str = "clawerdive_cjk_fallback";

/// Candidate Windows system CJK fonts in priority order.
pub fn default_cjk_font_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from(r"C:\Windows\Fonts\msyh.ttc"),
        PathBuf::from(r"C:\Windows\Fonts\msyhl.ttc"),
        PathBuf::from(r"C:\Windows\Fonts\simhei.ttf"),
        PathBuf::from(r"C:\Windows\Fonts\simsun.ttc"),
    ]
}

/// Load the first readable candidate font; returns `(font_file_stem, bytes)`.
pub fn load_cjk_font_bytes_from_candidates(candidates: &[PathBuf]) -> Option<(String, Vec<u8>)> {
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        match std::fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => {
                let name = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or("cjk_fallback")
                    .to_owned();
                return Some((name, bytes));
            }
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    None
}

/// Load the highest-priority Windows system CJK font, if present.
pub fn load_cjk_font_bytes() -> Option<(String, Vec<u8>)> {
    load_cjk_font_bytes_from_candidates(&default_cjk_font_candidates())
}

/// Install the CJK fallback font into `ctx` for proportional and monospace
/// families. Returns `false` quietly when no system font can be loaded.
pub fn configure_cjk_fonts(ctx: &egui::Context) -> bool {
    let Some((name, bytes)) = load_cjk_font_bytes() else {
        return false;
    };
    let _ = name;
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        CJK_FONT_KEY.to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push(CJK_FONT_KEY.to_owned());
    }
    ctx.set_fonts(fonts);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "clawerdive-ui-fonts-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn empty_candidates_return_none_without_panicking() {
        assert!(load_cjk_font_bytes_from_candidates(&[]).is_none());
        let missing = vec![PathBuf::from(r"Z:\definitely-missing-font.ttc")];
        assert!(load_cjk_font_bytes_from_candidates(&missing).is_none());
    }

    #[test]
    fn picks_first_readable_candidate() {
        let dir = temp_dir("pick");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let fake = dir.join("custom_font.ttf");
        std::fs::write(&fake, b"fake-font-bytes").expect("write fake font");
        let loaded = load_cjk_font_bytes_from_candidates(&[dir.join("missing.ttc"), fake.clone()])
            .expect("fake font should load");
        assert_eq!(loaded.0, "custom_font");
        assert_eq!(loaded.1, b"fake-font-bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_font_lookup_and_configure_do_not_panic() {
        let loaded = load_cjk_font_bytes();
        let ctx = egui::Context::default();
        let configured = configure_cjk_fonts(&ctx);
        match loaded {
            Some((name, bytes)) => {
                assert!(!name.is_empty());
                assert!(!bytes.is_empty());
                assert!(configured);
            }
            None => assert!(!configured),
        }
    }
}
