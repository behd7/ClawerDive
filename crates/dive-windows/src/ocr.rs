//! Platform-independent OCR contracts and CJK-tolerant target matcher (L1.5).
//!
//! `Windows.Media.Ocr` (and most OCR engines) split CJK text into one word per
//! glyph and insert spaces between every glyph. The helpers here normalize
//! that output into readable text and match natural-language targets against
//! OCR lines with word-level bounding boxes so callers get precise physical
//! pixels instead of guessing from a whole-line center.

use std::cmp::Ordering;
use std::fmt;

use crate::coords::{MonitorRect, PhysicalPoint};
use crate::error::WindowsError;

/// Default confidence threshold for auto-accepting an OCR (L1.5) match.
pub const DEFAULT_OCR_CONFIDENCE_THRESHOLD: f32 = 0.78;

/// Distance (physical px) within which a candidate OCR match near the model's
/// `approx_hint` receives a strong spatial ranking bonus and beyond which
/// candidates have their reported confidence decayed below
/// [`DEFAULT_OCR_CONFIDENCE_THRESHOLD`], so a distant duplicate label can never
/// hijack the hinted click target.
pub const MAX_OCR_HINT_OVERRIDE_DISTANCE_PX: f64 = 220.0;
/// Strong ranking bonus added to candidates within
/// [`MAX_OCR_HINT_OVERRIDE_DISTANCE_PX`] of the hint (linear falloff to `0` at
/// the radius boundary).
const MAX_OCR_HINT_NEAR_BONUS: f32 = 0.20;
/// Output-confidence cap for candidates farther than
/// [`MAX_OCR_HINT_OVERRIDE_DISTANCE_PX`] from the hint; strictly below
/// `DEFAULT_OCR_CONFIDENCE_THRESHOLD` so they are never auto-accepted.
const MAX_OCR_HINT_FAR_CONFIDENCE: f32 = 0.72;

/// Maximum number of `char`s per side scanned by the fuzzy missing-glyph
/// matcher (keeps the DP table bounded for very long OCR lines).
const FUZZY_MAX_CHARS: usize = 128;
/// Shortest normalized query eligible for fuzzy matching.
const FUZZY_MIN_QUERY_CHARS: usize = 4;
/// Shortest longest-common-substring accepted as a fuzzy match.
const FUZZY_MIN_LCS_CHARS: usize = 3;
/// Minimum `lcs_chars / query_chars` ratio for a fuzzy match.
const FUZZY_MIN_RATIO: f32 = 0.72;
/// Ratio at or above which a fuzzy match is confident without a spatial hint.
const FUZZY_HIGH_RATIO: f32 = 0.82;
/// Confidence range for high-ratio fuzzy matches (always above threshold).
const FUZZY_HIGH_MIN_CONFIDENCE: f32 = 0.82;
const FUZZY_HIGH_MAX_CONFIDENCE: f32 = 0.88;
/// Confidence range for moderate-ratio fuzzy matches without a near hint
/// (deliberately stays below `DEFAULT_OCR_CONFIDENCE_THRESHOLD`).
const FUZZY_MODERATE_MIN_CONFIDENCE: f32 = 0.72;
const FUZZY_MODERATE_MAX_CONFIDENCE: f32 = 0.76;
/// Maximum distance (physical px) between the matched word box center and
/// `approx_hint` for the near-hint boost of moderate-ratio fuzzy matches.
const FUZZY_NEAR_HINT_RADIUS: f64 = 120.0;

/// Owned BGRA8 screenshot input for an OCR provider.
///
/// `Debug` only reports the byte length and never prints raw pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct OcrImageInput {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// Tightly packed row-major BGRA8 pixels (`width * height * 4` bytes).
    pub bgra: Vec<u8>,
}

impl fmt::Debug for OcrImageInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrImageInput")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("origin_x", &self.origin_x)
            .field("origin_y", &self.origin_y)
            .field("bgra_bytes", &self.bgra.len())
            .finish()
    }
}

impl OcrImageInput {
    /// Borrow this input as a zero-copy [`OcrImageRef`].
    pub fn as_ref(&self) -> OcrImageRef<'_> {
        OcrImageRef {
            width: self.width,
            height: self.height,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            bgra: &self.bgra,
        }
    }
}

/// Borrowed BGRA8 screenshot input (zero-copy view into a raw frame buffer).
///
/// `Debug` only reports the byte length and never prints raw pixels.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OcrImageRef<'a> {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// Tightly packed row-major BGRA8 pixels (`width * height * 4` bytes).
    pub bgra: &'a [u8],
}

impl fmt::Debug for OcrImageRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrImageRef")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("origin_x", &self.origin_x)
            .field("origin_y", &self.origin_y)
            .field("bgra_bytes", &self.bgra.len())
            .finish()
    }
}

/// One recognized word with its physical desktop bounding box.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrWord {
    pub text: String,
    pub bounds: MonitorRect,
}

/// One recognized text line (CJK-normalized `text`) with its words.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
    pub bounds: MonitorRect,
}

/// Full OCR result for one screenshot.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrPageResult {
    /// Recognizer language tag (for example `zh-Hans-CN`).
    pub language: String,
    pub lines: Vec<OcrLine>,
    /// Recognition time in milliseconds.
    pub elapsed_ms: f64,
}

/// How an OCR target matched a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrMatchKind {
    /// The whole line equals the normalized query.
    Exact,
    /// The normalized query is a contiguous substring of the line.
    Substring,
    /// Query tokens matched the line with partial or reordered coverage.
    TokenOverlap,
}

/// One ranked OCR match for a target query.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrMatchResult {
    pub line_index: usize,
    pub matched_text: String,
    /// Clickable center of `bounds` in physical desktop pixels.
    pub point: PhysicalPoint,
    pub bounds: MonitorRect,
    pub confidence: f32,
    pub kind: OcrMatchKind,
}

/// Object-safe OCR engine contract.
pub trait OcrProvider: Send + Sync {
    /// Recognize text from tightly packed BGRA8 pixels.
    fn recognize_bgra(&self, image: OcrImageRef<'_>) -> Result<OcrPageResult, WindowsError>;
    /// Recognizer language tag (for example `zh-Hans-CN`).
    fn language_tag(&self) -> &str;
}

fn is_cjk(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x3040..=0x30FF        // Hiragana + Katakana
            | 0x3100..=0x312F  // Bopomofo
            | 0x3130..=0x318F  // Hangul compatibility jamo
            | 0x31F0..=0x31FF  // Katakana phonetic extensions
            | 0x3400..=0x4DBF  // CJK unified ideographs extension A
            | 0x4E00..=0x9FFF  // CJK unified ideographs
            | 0xAC00..=0xD7AF  // Hangul syllables
            | 0xF900..=0xFAFF  // CJK compatibility ideographs
            | 0x20000..=0x2FA1F // CJK extensions B-F
    )
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x3001..=0x303F        // CJK symbols and punctuation (。、「」『』【】《》など)
            | 0xFF01..=0xFF0F  // Fullwidth ！＂＃＄％＆＇（）＊＋，－．／
            | 0xFF1A..=0xFF20  // Fullwidth ：；＜＝＞？＠
            | 0xFF3B..=0xFF40  // Fullwidth ［＼］＾＿｀
            | 0xFF5B..=0xFF65  // Fullwidth ｛｜｝～ and halfwidth CJK punctuation
            | 0x2013          // en dash
            | 0x2014          // em dash
            | 0x2018..=0x201F // curly quotes and primes
            | 0x2026          // horizontal ellipsis
            | 0x00B7          // middle dot
    )
}

fn should_join_across_space(left: char, right: char) -> bool {
    let cjk_left = is_cjk(left);
    let cjk_right = is_cjk(right);
    let punct_left = is_cjk_punctuation(left);
    let punct_right = is_cjk_punctuation(right);
    (cjk_left && (cjk_right || punct_right))
        || (punct_left && (cjk_right || punct_right || right.is_ascii_alphanumeric()))
        || (left.is_ascii_alphanumeric() && punct_right)
}

/// Normalize raw OCR line text into clean, readable text.
///
/// 1. Collapse whitespace runs to single spaces and trim.
/// 2. Drop the inter-glyph spaces that `Windows.Media.Ocr` puts between CJK
///    characters (and between CJK characters and CJK punctuation), while
///    keeping spaces around ASCII words such as `GPT 6.3 ASTRA` / `HTML5`.
///
/// `"用 GPT 6.3 ASTRA 在 HTML5 网 页 游 戏 里 还 原 天 道 超【B站AI创造公开赛】"`
/// becomes `"用 GPT 6.3 ASTRA 在 HTML5 网页游戏里还原天道超【B站AI创造公开赛】"`.
pub fn normalize_cjk_text(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !collapsed.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            collapsed.push(' ');
            pending_space = false;
        }
        collapsed.push(ch);
    }
    let chars: Vec<char> = collapsed.chars().collect();
    let mut out = String::with_capacity(collapsed.len());
    for (index, &ch) in chars.iter().enumerate() {
        if ch == ' ' && index > 0 && index + 1 < chars.len() {
            let left = chars[index - 1];
            let right = chars[index + 1];
            if should_join_across_space(left, right) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn fullwidth_to_ascii(ch: char) -> Option<char> {
    let code = u32::from(ch);
    if (0xFF01..=0xFF5E).contains(&code) {
        char::from_u32(code - 0xFEE0)
    } else {
        None
    }
}

fn is_decorative_for_match(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\''
            | '`'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '《'
            | '》'
            | '〈'
            | '〉'
            | '（'
            | '）'
            | '('
            | ')'
            | '['
            | ']'
            | '·'
            | '•'
    )
}

/// Normalize text for OCR matching: lowercase, drop all whitespace and common
/// decorative quotes/brackets, and fold fullwidth ASCII to halfwidth.
///
/// `"天 道 超"`, `"《天道超》"` and `"天道超"` all normalize to `"天道超"`;
/// `"GPT 6.3"` normalizes to `"gpt6.3"`.
pub fn normalize_ocr_for_match(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = fullwidth_to_ascii(ch).unwrap_or(ch);
        if mapped.is_whitespace() || is_decorative_for_match(mapped) {
            continue;
        }
        for lower in mapped.to_lowercase() {
            out.push(lower);
        }
    }
    out
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn rect_center(bounds: MonitorRect) -> PhysicalPoint {
    let x = i64::from(bounds.origin_x) + i64::from(bounds.width) / 2;
    let y = i64::from(bounds.origin_y) + i64::from(bounds.height) / 2;
    PhysicalPoint {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    }
}

fn union_rect(left: MonitorRect, right: MonitorRect) -> MonitorRect {
    let min_x = i64::from(left.origin_x).min(i64::from(right.origin_x));
    let min_y = i64::from(left.origin_y).min(i64::from(right.origin_y));
    let max_x = (i64::from(left.origin_x) + i64::from(left.width))
        .max(i64::from(right.origin_x) + i64::from(right.width));
    let max_y = (i64::from(left.origin_y) + i64::from(left.height))
        .max(i64::from(right.origin_y) + i64::from(right.height));
    let clamp_i32 = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let clamp_u32 = |value: i64| value.clamp(0, i64::from(u32::MAX)) as u32;
    MonitorRect {
        origin_x: clamp_i32(min_x),
        origin_y: clamp_i32(min_y),
        width: clamp_u32(max_x.saturating_sub(min_x)),
        height: clamp_u32(max_y.saturating_sub(min_y)),
    }
}

/// Locate the word range covered by `needle` (already match-normalized) and
/// return the union of those words' bounds plus their display text.
fn locate_word_span(line: &OcrLine, needle: &str) -> Option<(MonitorRect, String)> {
    if line.words.is_empty() || needle.is_empty() {
        return None;
    }
    let mut joined = String::new();
    let mut spans: Vec<(usize, usize, MonitorRect, &str)> = Vec::new();
    for word in &line.words {
        let normalized = normalize_ocr_for_match(&word.text);
        if normalized.is_empty() {
            continue;
        }
        let start = char_count(&joined);
        joined.push_str(&normalized);
        let end = char_count(&joined);
        spans.push((start, end, word.bounds, word.text.as_str()));
    }
    if spans.is_empty() {
        return None;
    }
    let byte_pos = joined.find(needle)?;
    let start_char = joined[..byte_pos].chars().count();
    let end_char = start_char + char_count(needle);
    let covered: Vec<&(usize, usize, MonitorRect, &str)> = spans
        .iter()
        .filter(|(start, end, _, _)| *start < end_char && *end > start_char)
        .collect();
    let first = covered.first()?;
    let mut bounds = first.2;
    let mut parts: Vec<&str> = Vec::with_capacity(covered.len());
    for (_, _, rect, text) in covered {
        bounds = union_rect(bounds, *rect);
        parts.push(text);
    }
    Some((bounds, normalize_cjk_text(&parts.join(" "))))
}

struct LineCandidate {
    kind: OcrMatchKind,
    confidence: f32,
    matched_text: String,
    bounds: MonitorRect,
}

fn match_line(
    line: &OcrLine,
    query_norm: &str,
    query_tokens: &[String],
    approx_hint: Option<PhysicalPoint>,
) -> Option<LineCandidate> {
    let line_norm = normalize_ocr_for_match(&line.text);
    if line_norm.is_empty() || query_norm.is_empty() {
        return None;
    }
    if line_norm == query_norm {
        return Some(LineCandidate {
            kind: OcrMatchKind::Exact,
            confidence: 0.95,
            matched_text: line.text.clone(),
            bounds: line.bounds,
        });
    }
    if line_norm.len() > query_norm.len() && line_norm.contains(query_norm) {
        let ratio = char_count(query_norm) as f32 / char_count(&line_norm) as f32;
        let confidence = (0.86 + 0.08 * ratio.clamp(0.0, 1.0)).clamp(0.86, 0.94);
        let (bounds, matched_text) = match locate_word_span(line, query_norm) {
            Some((bounds, text)) => (bounds, text),
            None => (line.bounds, line.text.clone()),
        };
        return Some(LineCandidate {
            kind: OcrMatchKind::Substring,
            confidence,
            matched_text,
            bounds,
        });
    }
    let mut best: Option<LineCandidate> = None;
    if !query_tokens.is_empty() {
        let mut matched_tokens = 0usize;
        let mut matched_chars = 0usize;
        let mut total_chars = 0usize;
        for token in query_tokens {
            let token_chars = char_count(token);
            total_chars += token_chars;
            if line_norm.contains(token.as_str()) {
                matched_tokens += 1;
                matched_chars += token_chars;
            }
        }
        if matched_tokens > 0 && total_chars > 0 {
            let recall = matched_tokens as f32 / query_tokens.len() as f32;
            let char_coverage = matched_chars as f32 / total_chars as f32;
            let confidence = (0.45 + 0.30 * recall + 0.12 * char_coverage).clamp(0.0, 0.92);
            best = Some(LineCandidate {
                kind: OcrMatchKind::TokenOverlap,
                confidence,
                matched_text: line.text.clone(),
                bounds: line.bounds,
            });
        }
    }
    if let Some(fuzzy) = fuzzy_match_candidate(line, &line_norm, query_norm, approx_hint) {
        let replace = match &best {
            None => true,
            Some(existing) => fuzzy.confidence > existing.confidence,
        };
        if replace {
            best = Some(fuzzy);
        }
    }
    best
}

/// Distance between two physical points in pixels (always finite).
fn point_distance(left: PhysicalPoint, right: PhysicalPoint) -> f64 {
    let dx = f64::from(left.x) - f64::from(right.x);
    let dy = f64::from(left.y) - f64::from(right.y);
    (dx * dx + dy * dy).sqrt()
}

/// Longest common contiguous substring (`char`-wise) between `query` and
/// `line`, returned as `(query_start, len)` in `char` units. Ties keep the
/// earliest occurrence in `query`. Uses a two-row DP (`O(min * max)` time,
/// `O(line)` memory) and all counters are bounded by `line.len()`.
fn longest_common_contiguous(query: &[char], line: &[char]) -> (usize, usize) {
    if query.is_empty() || line.is_empty() {
        return (0, 0);
    }
    let mut previous = vec![0usize; line.len()];
    let mut current = vec![0usize; line.len()];
    let mut best_len = 0usize;
    let mut best_query_end = 0usize;
    for (row, query_char) in query.iter().enumerate() {
        for (column, line_char) in line.iter().enumerate() {
            let length = if query_char == line_char {
                let diagonal = if row == 0 || column == 0 {
                    0
                } else {
                    previous[column - 1]
                };
                diagonal + 1
            } else {
                0
            };
            current[column] = length;
            if length > best_len {
                best_len = length;
                best_query_end = row + 1;
            }
        }
        std::mem::swap(&mut previous, &mut current);
    }
    if best_len == 0 {
        (0, 0)
    } else {
        (best_query_end.saturating_sub(best_len), best_len)
    }
}

/// Missing-glyph / OCR-noise tolerant match: a long query that is not an
/// exact substring of the line may still match when a single recognizer miss
/// leaves a long contiguous common run (for example `"柏码闲聊群(1542人)"`
/// against OCR `"码闲聊群（1 542 人）"`).
///
/// Guards against false positives:
/// * only queries with at least [`FUZZY_MIN_QUERY_CHARS`] normalized chars;
/// * at least [`FUZZY_MIN_LCS_CHARS`] contiguous chars and a
///   `lcs_chars / query_chars` ratio of at least [`FUZZY_MIN_RATIO`];
/// * ratios at or above [`FUZZY_HIGH_RATIO`] are accepted without a hint
///   (confidence `0.82..=0.88`); moderate ratios stay below the acceptance
///   threshold (`0.72..0.76`) unless `approx_hint` lies within
///   [`FUZZY_NEAR_HINT_RADIUS`] physical pixels of the matched word box.
///
/// The word span of the common run is reverse-looked-up so the returned
/// bounds/point stay the precise center of the matched OCR words.
fn fuzzy_match_candidate(
    line: &OcrLine,
    line_norm: &str,
    query_norm: &str,
    approx_hint: Option<PhysicalPoint>,
) -> Option<LineCandidate> {
    let query_total_chars = char_count(query_norm);
    if query_total_chars < FUZZY_MIN_QUERY_CHARS {
        return None;
    }
    let query_chars: Vec<char> = query_norm.chars().take(FUZZY_MAX_CHARS).collect();
    let line_chars: Vec<char> = line_norm.chars().take(FUZZY_MAX_CHARS).collect();
    let (query_start, lcs_chars) = longest_common_contiguous(&query_chars, &line_chars);
    if lcs_chars < FUZZY_MIN_LCS_CHARS {
        return None;
    }
    let ratio = lcs_chars as f32 / query_total_chars as f32;
    if !ratio.is_finite() || ratio < FUZZY_MIN_RATIO {
        return None;
    }
    let needle: String = query_chars
        .get(query_start..query_start + lcs_chars)
        .map(|chars| chars.iter().collect())
        .unwrap_or_default();
    if needle.is_empty() {
        return None;
    }
    let (bounds, matched_text) = match locate_word_span(line, &needle) {
        Some((bounds, text)) => (bounds, text),
        None => (line.bounds, line.text.clone()),
    };
    let (kind, confidence) = if ratio >= FUZZY_HIGH_RATIO {
        let scaled = ((ratio - FUZZY_HIGH_RATIO) / (1.0 - FUZZY_HIGH_RATIO)).clamp(0.0, 1.0);
        let confidence = (FUZZY_HIGH_MIN_CONFIDENCE
            + (FUZZY_HIGH_MAX_CONFIDENCE - FUZZY_HIGH_MIN_CONFIDENCE) * scaled)
            .clamp(FUZZY_HIGH_MIN_CONFIDENCE, FUZZY_HIGH_MAX_CONFIDENCE);
        (OcrMatchKind::Substring, confidence)
    } else {
        let scaled =
            ((ratio - FUZZY_MIN_RATIO) / (FUZZY_HIGH_RATIO - FUZZY_MIN_RATIO)).clamp(0.0, 1.0);
        let base = FUZZY_MODERATE_MIN_CONFIDENCE
            + (FUZZY_MODERATE_MAX_CONFIDENCE - FUZZY_MODERATE_MIN_CONFIDENCE) * scaled;
        let confidence = match approx_hint {
            Some(hint) if point_distance(rect_center(bounds), hint) <= FUZZY_NEAR_HINT_RADIUS => {
                let closeness = (1.0
                    - point_distance(rect_center(bounds), hint) / FUZZY_NEAR_HINT_RADIUS)
                    .clamp(0.0, 1.0) as f32;
                (base + 0.065 + 0.035 * closeness).min(0.86)
            }
            _ => base,
        };
        (OcrMatchKind::TokenOverlap, confidence)
    };
    Some(LineCandidate {
        kind,
        confidence,
        matched_text,
        bounds,
    })
}

/// Apply `approx_hint` to one candidate's base `confidence`.
///
/// Returns `(rank_score, output_confidence)`:
/// * without a hint: both equal `confidence` (all legacy scores unchanged);
/// * within [`MAX_OCR_HINT_OVERRIDE_DISTANCE_PX`]: the rank score gets up to
///   [`MAX_OCR_HINT_NEAR_BONUS`] (linear falloff to `0` at the radius
///   boundary) while the reported confidence stays unchanged;
/// * beyond the radius: both the rank score and the reported confidence are
///   capped at [`MAX_OCR_HINT_FAR_CONFIDENCE`] (strictly below the auto-accept
///   threshold) so a distant exact label can never override the hinted target.
fn apply_spatial_hint(
    point: PhysicalPoint,
    confidence: f32,
    approx_hint: Option<PhysicalPoint>,
) -> (f32, f32) {
    let Some(hint) = approx_hint else {
        return (confidence, confidence);
    };
    let distance = point_distance(point, hint);
    if !distance.is_finite() {
        return (confidence, confidence);
    }
    if distance <= MAX_OCR_HINT_OVERRIDE_DISTANCE_PX {
        let closeness = (1.0 - distance / MAX_OCR_HINT_OVERRIDE_DISTANCE_PX).clamp(0.0, 1.0) as f32;
        let rank = confidence + MAX_OCR_HINT_NEAR_BONUS * closeness;
        (rank, confidence)
    } else {
        let decayed = confidence.min(MAX_OCR_HINT_FAR_CONFIDENCE);
        (decayed, decayed)
    }
}

/// Rank every candidate OCR match for `query`, best first.
///
/// Without `approx_hint` the order is purely by match confidence (ties keep
/// the earlier line). With `approx_hint` (for example the model's
/// `image_xy`/`approx_xy` mapped to physical pixels): candidates within
/// [`MAX_OCR_HINT_OVERRIDE_DISTANCE_PX`] receive a strong spatial ranking
/// bonus (up to [`MAX_OCR_HINT_NEAR_BONUS`]), while candidates beyond that
/// radius have their reported `confidence` capped below
/// [`DEFAULT_OCR_CONFIDENCE_THRESHOLD`] so duplicate labels resolve to the one
/// nearest the hint and distant labels can never hijack the click.
pub fn rank_ocr_targets(
    page: &OcrPageResult,
    query: &str,
    approx_hint: Option<PhysicalPoint>,
) -> Vec<OcrMatchResult> {
    let query_norm = normalize_ocr_for_match(query);
    if query_norm.is_empty() {
        return Vec::new();
    }
    let query_tokens: Vec<String> = query
        .split_whitespace()
        .map(normalize_ocr_for_match)
        .filter(|token| !token.is_empty())
        .collect();
    let mut ranked: Vec<(f32, OcrMatchResult)> = Vec::new();
    for (line_index, line) in page.lines.iter().enumerate() {
        let Some(candidate) = match_line(line, &query_norm, &query_tokens, approx_hint) else {
            continue;
        };
        let point = rect_center(candidate.bounds);
        let (rank, confidence) = apply_spatial_hint(point, candidate.confidence, approx_hint);
        ranked.push((
            rank,
            OcrMatchResult {
                line_index,
                matched_text: candidate.matched_text,
                point,
                bounds: candidate.bounds,
                confidence,
                kind: candidate.kind,
            },
        ));
    }
    ranked.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.1.line_index.cmp(&right.1.line_index))
    });
    ranked.into_iter().map(|(_, result)| result).collect()
}

/// Return the best OCR match for `query`, if any line matches.
pub fn match_ocr_target(
    page: &OcrPageResult,
    query: &str,
    approx_hint: Option<PhysicalPoint>,
) -> Option<OcrMatchResult> {
    rank_ocr_targets(page, query, approx_hint)
        .into_iter()
        .next()
}

fn row_bucket(bounds: MonitorRect) -> i32 {
    let height = i32::try_from(bounds.height).unwrap_or(i32::MAX).max(1);
    bounds.origin_y.div_euclid(height)
}

/// Filter lines for display tools such as `desktop_read_screen_text`.
///
/// * With a non-empty `query`: matching lines only, best matches first.
/// * Without a query: all lines in reading order (top-to-bottom, left-to-right).
///
/// The result is truncated to `max_lines` (`0` returns nothing).
pub fn filter_ocr_lines<'a>(
    page: &'a OcrPageResult,
    query: Option<&str>,
    max_lines: usize,
) -> Vec<&'a OcrLine> {
    if max_lines == 0 {
        return Vec::new();
    }
    let query = query.map(str::trim).filter(|value| !value.is_empty());
    match query {
        None => {
            let mut lines: Vec<&OcrLine> = page.lines.iter().collect();
            lines.sort_by(|left, right| {
                row_bucket(left.bounds)
                    .cmp(&row_bucket(right.bounds))
                    .then_with(|| left.bounds.origin_x.cmp(&right.bounds.origin_x))
                    .then_with(|| left.bounds.origin_y.cmp(&right.bounds.origin_y))
            });
            lines.into_iter().take(max_lines).collect()
        }
        Some(raw_query) => {
            let query_norm = normalize_ocr_for_match(raw_query);
            if query_norm.is_empty() {
                return Vec::new();
            }
            let query_tokens: Vec<String> = raw_query
                .split_whitespace()
                .map(normalize_ocr_for_match)
                .filter(|token| !token.is_empty())
                .collect();
            let mut matches: Vec<(f32, usize, &OcrLine)> = Vec::new();
            for (line_index, line) in page.lines.iter().enumerate() {
                if let Some(candidate) = match_line(line, &query_norm, &query_tokens, None) {
                    matches.push((candidate.confidence, line_index, line));
                }
            }
            matches.sort_by(|left, right| {
                right
                    .0
                    .partial_cmp(&left.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| left.1.cmp(&right.1))
            });
            matches
                .into_iter()
                .take(max_lines)
                .map(|(_, _, line)| line)
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(origin_x: i32, origin_y: i32, width: u32, height: u32) -> MonitorRect {
        MonitorRect {
            origin_x,
            origin_y,
            width,
            height,
        }
    }

    fn line(text: &str, words: Vec<(&str, MonitorRect)>, bounds: MonitorRect) -> OcrLine {
        OcrLine {
            text: text.to_owned(),
            words: words
                .into_iter()
                .map(|(word, bounds)| OcrWord {
                    text: word.to_owned(),
                    bounds,
                })
                .collect(),
            bounds,
        }
    }

    fn page(lines: Vec<OcrLine>) -> OcrPageResult {
        OcrPageResult {
            language: "zh-Hans-CN".to_owned(),
            lines,
            elapsed_ms: 12.5,
        }
    }

    #[test]
    fn debug_implementations_never_print_pixel_bytes() {
        let pixels = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33, 0x44];
        let input = OcrImageInput {
            width: 2,
            height: 1,
            origin_x: -100,
            origin_y: 20,
            bgra: pixels.clone(),
        };
        let debug_input = format!("{input:?}");
        assert!(debug_input.contains("width: 2"));
        assert!(debug_input.contains("bgra_bytes: 8"));
        assert!(debug_input.contains("origin_x: -100"));
        assert!(!debug_input.contains("222"));
        assert!(!debug_input.contains("222, 173"));

        let borrowed = input.as_ref();
        let debug_ref = format!("{borrowed:?}");
        assert!(debug_ref.contains("bgra_bytes: 8"));
        assert!(debug_ref.contains("height: 1"));
        assert!(!debug_ref.contains("222, 173"));
        assert_eq!(borrowed.bgra, pixels.as_slice());
    }

    #[test]
    fn normalize_cjk_text_collapses_chinese_spacing_and_keeps_ascii_word_spacing() {
        let raw = "用 GPT 6.3 ASTRA 在 HTML5 网 页 游 戏 里 还 原 天 道 超【B站AI创造公开赛】";
        assert_eq!(
            normalize_cjk_text(raw),
            "用 GPT 6.3 ASTRA 在 HTML5 网页游戏里还原天道超【B站AI创造公开赛】"
        );
        assert_eq!(normalize_cjk_text("  你好   世界  "), "你好世界");
        assert_eq!(normalize_cjk_text("Hello   World 123"), "Hello World 123");
        assert_eq!(normalize_cjk_text("GPT 6.3"), "GPT 6.3");
    }

    #[test]
    fn normalize_cjk_text_handles_cjk_punctuation_and_fullwidth() {
        assert_eq!(normalize_cjk_text("发 送 ， 取 消 。"), "发送，取消。");
        assert_eq!(normalize_cjk_text("文 件 （ 1 ）"), "文件（1）");
        assert_eq!(normalize_cjk_text("【 B站 】"), "【B站】");
        assert_eq!(normalize_cjk_text("完成： Hello"), "完成：Hello");
        assert_eq!(normalize_cjk_text(""), "");
        assert_eq!(normalize_cjk_text("   "), "");
    }

    #[test]
    fn normalize_ocr_for_match_ignores_case_whitespace_and_decorations() {
        assert_eq!(normalize_ocr_for_match("GPT 6.3"), "gpt6.3");
        assert_eq!(normalize_ocr_for_match("gpt6.3"), "gpt6.3");
        assert_eq!(normalize_ocr_for_match("天 道 超"), "天道超");
        assert_eq!(normalize_ocr_for_match("《天道超》"), "天道超");
        assert_eq!(normalize_ocr_for_match("【B站】"), "b站");
        assert_eq!(normalize_ocr_for_match("  ＧＰＴ　6.3  "), "gpt6.3");
        assert_eq!(normalize_ocr_for_match(""), "");
    }

    #[test]
    fn exact_line_match_returns_line_center_and_high_confidence() {
        let page = page(vec![line(
            "保存",
            vec![("保存", rect(100, 200, 80, 30))],
            rect(100, 200, 80, 30),
        )]);
        let matched = match_ocr_target(&page, "保存", None).expect("exact match");
        assert_eq!(matched.kind, OcrMatchKind::Exact);
        assert_eq!(matched.line_index, 0);
        assert_eq!(matched.matched_text, "保存");
        assert_eq!(matched.point, PhysicalPoint { x: 140, y: 215 });
        assert_eq!(matched.bounds, rect(100, 200, 80, 30));
        assert!((matched.confidence - 0.95).abs() < 1e-6);
        assert!(matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);

        // Spacing-insensitive exact match: OCR gave spaced glyphs.
        assert_eq!(
            match_ocr_target(&page, "保 存", None).map(|m| m.kind),
            Some(OcrMatchKind::Exact)
        );
    }

    #[test]
    fn substring_match_maps_precise_word_bounds_from_spaced_cjk_words() {
        let glyphs = ["天", "道", "超"];
        let mut words = Vec::new();
        for (index, glyph) in glyphs.iter().enumerate() {
            words.push((*glyph, rect(200 + index as i32 * 30, 100, 30, 30)));
        }
        words.insert(0, ("关闭", rect(10, 100, 60, 30)));
        let line_bounds = rect(10, 100, 790, 30);
        let page = page(vec![line("关 闭 天 道 超 按 钮", words, line_bounds)]);
        let matched = match_ocr_target(&page, "天道超", None).expect("substring match");
        assert_eq!(matched.kind, OcrMatchKind::Substring);
        // Only the three matching words are unioned: x = 200..290, y = 100..130.
        assert_eq!(matched.bounds, rect(200, 100, 90, 30));
        assert_eq!(matched.point, PhysicalPoint { x: 245, y: 115 });
        assert_eq!(matched.matched_text, "天道超");
        assert!(matched.confidence >= 0.86);
        assert!(matched.confidence <= 0.94);
        assert!(matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert_ne!(matched.bounds, line_bounds);
    }

    #[test]
    fn substring_match_falls_back_to_line_bounds_when_words_do_not_cover_query() {
        let page = page(vec![line(
            "用GPT 6.3 ASTRA在HTML5网页游戏里还原天道超",
            vec![("用", rect(0, 0, 10, 10))],
            rect(10, 20, 400, 30),
        )]);
        let matched = match_ocr_target(&page, "天道超", None).expect("substring match");
        assert_eq!(matched.kind, OcrMatchKind::Substring);
        assert_eq!(matched.bounds, rect(10, 20, 400, 30));
        assert_eq!(matched.point, PhysicalPoint { x: 210, y: 35 });
        assert!(matched.matched_text.contains("天道超"));
    }

    #[test]
    fn substring_match_ignores_spaces_in_query_and_line() {
        let page = page(vec![line(
            "用GPT 6.3 ASTRA在HTML5网页游戏里还原天道超",
            Vec::new(),
            rect(0, 0, 600, 30),
        )]);
        let matched = match_ocr_target(&page, "GPT 6.3", None).expect("ascii substring");
        assert_eq!(matched.kind, OcrMatchKind::Substring);
        assert!(matched.confidence >= 0.86);
    }

    #[test]
    fn token_overlap_scores_partial_queries_below_threshold() {
        let page = page(vec![line(
            "保存 设置 取消",
            Vec::new(),
            rect(0, 0, 300, 30),
        )]);
        let partial = match_ocr_target(&page, "保存 关闭", None).expect("token overlap");
        assert_eq!(partial.kind, OcrMatchKind::TokenOverlap);
        assert!(partial.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);

        let full = match_ocr_target(&page, "保存 取消", None).expect("full token coverage");
        assert_eq!(full.kind, OcrMatchKind::TokenOverlap);
        assert!(full.confidence >= 0.86);
        assert!(full.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);

        assert!(match_ocr_target(&page, "完全不存在", None).is_none());
    }

    #[test]
    fn spatial_hint_prefers_nearest_duplicate_label() {
        let page = page(vec![
            line("打开", Vec::new(), rect(100, 100, 80, 30)),
            line("打开", Vec::new(), rect(800, 600, 80, 30)),
        ]);
        let hint_near_second = PhysicalPoint { x: 820, y: 610 };
        let matched = match_ocr_target(&page, "打开", Some(hint_near_second)).expect("match");
        assert_eq!(matched.line_index, 1);
        assert_eq!(matched.kind, OcrMatchKind::Exact);
        let hint_near_first = PhysicalPoint { x: 120, y: 110 };
        let matched = match_ocr_target(&page, "打开", Some(hint_near_first)).expect("match");
        assert_eq!(matched.line_index, 0);

        // Without a hint the deterministic tie-break picks the first line.
        let matched = match_ocr_target(&page, "打开", None).expect("match");
        assert_eq!(matched.line_index, 0);

        let ranked = rank_ocr_targets(&page, "打开", Some(hint_near_second));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].line_index, 1);
        assert_eq!(ranked[1].line_index, 0);
    }

    #[test]
    fn empty_or_blank_queries_never_match() {
        let page = page(vec![line("保存", Vec::new(), rect(0, 0, 10, 10))]);
        assert!(match_ocr_target(&page, "", None).is_none());
        assert!(match_ocr_target(&page, "   ", None).is_none());
        assert!(match_ocr_target(&page, "《》", None).is_none());
        assert!(rank_ocr_targets(&page, "", None).is_empty());
    }

    #[test]
    fn filter_ocr_lines_uses_reading_order_or_query_matches() {
        let page = page(vec![
            line("第二行左", Vec::new(), rect(400, 200, 100, 24)),
            line("第一行右", Vec::new(), rect(300, 100, 100, 24)),
            line("第一行左", Vec::new(), rect(20, 102, 100, 24)),
            line("保存 按钮", Vec::new(), rect(50, 300, 120, 24)),
        ]);
        let ordered: Vec<&str> = filter_ocr_lines(&page, None, 10)
            .into_iter()
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(ordered[0], "第一行左");
        assert_eq!(ordered[1], "第一行右");
        assert_eq!(ordered[2], "第二行左");
        assert_eq!(ordered[3], "保存 按钮");

        let limited: Vec<&str> = filter_ocr_lines(&page, None, 2)
            .into_iter()
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0], "第一行左");

        let queried: Vec<&str> = filter_ocr_lines(&page, Some("保存"), 5)
            .into_iter()
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(queried, vec!["保存 按钮"]);

        assert!(filter_ocr_lines(&page, Some("不存在"), 5).is_empty());
        assert!(filter_ocr_lines(&page, None, 0).is_empty());
    }

    #[test]
    fn fuzzy_match_accepts_single_missing_leading_char_with_and_without_hint() {
        // Real-world case: query "柏码闲聊群(1542人)" vs OCR "码闲聊群（1 542 人）".
        let words = vec![
            ("码闲聊群", rect(760, 480, 136, 44)),
            ("（1", rect(900, 480, 44, 44)),
            ("542", rect(944, 480, 66, 44)),
            ("人）", rect(1012, 480, 60, 44)),
        ];
        let word_union = rect(760, 480, 312, 44);
        let line_box = rect(700, 470, 400, 64);
        let target_page = page(vec![line("码闲聊群（1 542 人）", words, line_box)]);

        for hint in [None, Some(PhysicalPoint { x: 814, y: 500 })] {
            let matched =
                match_ocr_target(&target_page, "柏码闲聊群(1542人)", hint).expect("fuzzy match");
            assert_eq!(matched.kind, OcrMatchKind::Substring);
            assert!(matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
            assert!((0.82..=0.88).contains(&matched.confidence));
            // Reverse-looked-up word span, not the wider line box.
            assert_eq!(matched.bounds, word_union);
            assert_eq!(matched.point, PhysicalPoint { x: 916, y: 502 });
            assert_ne!(matched.point, rect_center(line_box));
            assert!(matched.matched_text.contains("码闲聊群"));
            assert!(!matched.matched_text.contains('柏'));
        }

        // Flattened line text without word boxes still matches on line bounds.
        let flat = page(vec![line("码闲聊群（1 542 人）", Vec::new(), line_box)]);
        let matched =
            match_ocr_target(&flat, "柏码闲聊群(1542人)", None).expect("flat fuzzy match");
        assert_eq!(matched.kind, OcrMatchKind::Substring);
        assert_eq!(matched.bounds, line_box);
        assert!(matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn fuzzy_match_requires_near_hint_for_moderate_ratio_and_rejects_short_or_unrelated() {
        let line_bounds = rect(200, 300, 160, 40);
        let ocr_page = page(vec![line(
            "道超教学",
            vec![("道超教学", line_bounds)],
            line_bounds,
        )]);
        let center = rect_center(line_bounds);
        assert_eq!(center, PhysicalPoint { x: 280, y: 320 });

        // Near hint (<= 120 physical px): boosted above the acceptance threshold.
        let near = match_ocr_target(
            &ocr_page,
            "天道超教学",
            Some(PhysicalPoint { x: 296, y: 325 }),
        )
        .expect("near-hint fuzzy match");
        assert_eq!(near.kind, OcrMatchKind::TokenOverlap);
        assert!(near.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!(near.confidence <= 0.86);
        assert_eq!(near.point, center);
        assert_eq!(near.bounds, line_bounds);

        // Boundary: exactly 120 px still boosted, 121 px falls back below threshold.
        let inside = match_ocr_target(
            &ocr_page,
            "天道超教学",
            Some(PhysicalPoint { x: 400, y: 320 }),
        )
        .expect("boundary fuzzy match");
        assert!(inside.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        let outside = match_ocr_target(
            &ocr_page,
            "天道超教学",
            Some(PhysicalPoint { x: 401, y: 320 }),
        )
        .expect("outside-hint candidate");
        assert!(outside.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!((0.72..0.76).contains(&outside.confidence));

        // No hint: stays in 0.72..0.76, below the acceptance threshold.
        let no_hint = match_ocr_target(&ocr_page, "天道超教学", None).expect("unhinted candidate");
        assert!(no_hint.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!((0.72..0.76).contains(&no_hint.confidence));
        // Far hint (> 220px): the far-distance decay caps confidence at <= 0.72.
        let far_hint = match_ocr_target(
            &ocr_page,
            "天道超教学",
            Some(PhysicalPoint { x: 1000, y: 900 }),
        )
        .expect("far-hint candidate");
        assert!(far_hint.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!(far_hint.confidence <= 0.72);

        // 4-char query missing one char (ratio 3/4 = 0.75): only a near hint passes.
        let close_line = rect(600, 100, 120, 36);
        let close_page = page(vec![line(
            "关闭窗",
            vec![("关闭窗", close_line)],
            close_line,
        )]);
        let close_center = rect_center(close_line);
        let weak = match_ocr_target(&close_page, "关闭窗口", None).expect("moderate candidate");
        assert!(weak.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        let strong = match_ocr_target(
            &close_page,
            "关闭窗口",
            Some(PhysicalPoint {
                x: close_center.x + 30,
                y: close_center.y,
            }),
        )
        .expect("near-hint moderate match");
        assert!(strong.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);

        // Short queries / low ratios / unrelated lines never fuzzy-match.
        let short_page = page(vec![line("关", Vec::new(), rect(10, 10, 30, 30))]);
        assert!(match_ocr_target(&short_page, "关注", None).is_none());
        assert!(match_ocr_target(&short_page, "关注列表", None).is_none());
        // 3-char query missing one char (too short and ratio 2/3 < 0.72).
        let three = page(vec![line("道超", Vec::new(), rect(10, 10, 60, 30))]);
        assert!(match_ocr_target(&three, "天道超", None).is_none());
        // 5-char query sharing only 3 contiguous chars (ratio 0.60 < 0.72).
        let low_ratio = page(vec![line("闲聊群", Vec::new(), rect(300, 300, 120, 30))]);
        assert!(match_ocr_target(
            &low_ratio,
            "柏码闲聊群",
            Some(PhysicalPoint { x: 300, y: 300 })
        )
        .is_none());
    }

    #[test]
    fn fuzzy_match_spatial_hint_disambiguates_repeated_lines() {
        let top = rect(200, 100, 200, 40);
        let bottom = rect(200, 700, 200, 40);
        let ocr_page = page(vec![
            line("码闲聊群（1 542 人）", Vec::new(), top),
            line("码闲聊群（1 542 人）", Vec::new(), bottom),
        ]);
        let query = "柏码闲聊群(1542人)";
        let near_bottom =
            match_ocr_target(&ocr_page, query, Some(PhysicalPoint { x: 310, y: 725 }))
                .expect("bottom match");
        assert_eq!(near_bottom.line_index, 1);
        assert_eq!(near_bottom.point, PhysicalPoint { x: 300, y: 720 });
        let near_top = match_ocr_target(&ocr_page, query, Some(PhysicalPoint { x: 290, y: 118 }))
            .expect("top match");
        assert_eq!(near_top.line_index, 0);
        assert_eq!(near_top.point, PhysicalPoint { x: 300, y: 120 });
        // Without a hint the deterministic line-index tie-break keeps the first.
        let no_hint = match_ocr_target(&ocr_page, query, None).expect("first match");
        assert_eq!(no_hint.line_index, 0);

        // Moderate-ratio duplicates: the near hint lifts only the nearby line
        // above the acceptance threshold.
        let moderate_page = page(vec![
            line("道超教学", Vec::new(), rect(400, 100, 120, 30)),
            line("道超教学", Vec::new(), rect(400, 900, 120, 30)),
        ]);
        let near_lower = match_ocr_target(
            &moderate_page,
            "天道超教学",
            Some(PhysicalPoint { x: 460, y: 915 }),
        )
        .expect("lower moderate match");
        assert_eq!(near_lower.line_index, 1);
        assert!(near_lower.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        let ranked = rank_ocr_targets(
            &moderate_page,
            "天道超教学",
            Some(PhysicalPoint { x: 460, y: 915 }),
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].line_index, 1);
        assert!(ranked[0].confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!(ranked[1].confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn real_qq_scene_near_fuzzy_line_beats_far_exact_label() {
        // Real QQ case: query "柏码闲聊群" is an Exact OCR hit ~318px away (chat
        // history group), while the intended row lost its leading "柏" and sits
        // only ~20px from the model's image_xy-derived approx_hint.
        let near_fuzzy = rect(638, 480, 320, 44); // center (798, 502)
        let far_exact = rect(686, 814, 120, 32); // center (746, 830)
        let ocr_page = page(vec![
            line("码闲聊群（1 542 人）", Vec::new(), near_fuzzy),
            line("柏码闲聊群", Vec::new(), far_exact),
        ]);
        let hint = PhysicalPoint { x: 810, y: 518 };
        assert_eq!(rect_center(near_fuzzy), PhysicalPoint { x: 798, y: 502 });
        assert_eq!(rect_center(far_exact), PhysicalPoint { x: 746, y: 830 });
        assert!(point_distance(rect_center(near_fuzzy), hint) <= 21.0);
        assert!(point_distance(rect_center(far_exact), hint) > 220.0);

        let matched = match_ocr_target(&ocr_page, "柏码闲聊群", Some(hint)).expect("match");
        assert_eq!(matched.line_index, 0);
        assert_eq!(matched.kind, OcrMatchKind::TokenOverlap);
        assert_eq!(matched.point, PhysicalPoint { x: 798, y: 502 });
        assert!(matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        assert!((0.83..0.86).contains(&matched.confidence));
        assert!(matched.matched_text.contains("码闲聊群"));

        let ranked = rank_ocr_targets(&ocr_page, "柏码闲聊群", Some(hint));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].line_index, 0);
        assert!(ranked[0].confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD);
        // The 318px-away Exact label is reported but decayed below acceptance.
        assert_eq!(ranked[1].line_index, 1);
        assert_eq!(ranked[1].kind, OcrMatchKind::Exact);
        assert_eq!(ranked[1].confidence, 0.72);
        assert!(ranked[1].confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn far_exact_label_beyond_override_distance_is_never_auto_accepted() {
        let far_exact = rect(686, 814, 120, 32); // center (746, 830)
        let ocr_page = page(vec![line("柏码闲聊群", Vec::new(), far_exact)]);
        let hint = PhysicalPoint { x: 810, y: 518 };

        let matched = match_ocr_target(&ocr_page, "柏码闲聊群", Some(hint)).expect("candidate");
        assert_eq!(matched.line_index, 0);
        assert_eq!(matched.kind, OcrMatchKind::Exact);
        assert_eq!(matched.point, PhysicalPoint { x: 746, y: 830 });
        assert!(matched.confidence <= 0.72);
        assert!(matched.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);

        // Radius boundary: exactly 220px keeps full confidence, 221px is decayed.
        let button = rect(50, 80, 120, 40); // center (110, 100)
        let boundary_page = page(vec![line("打开", Vec::new(), button)]);
        let at_radius = match_ocr_target(
            &boundary_page,
            "打开",
            Some(PhysicalPoint { x: 330, y: 100 }),
        )
        .expect("at radius");
        assert_eq!(at_radius.kind, OcrMatchKind::Exact);
        assert_eq!(at_radius.confidence, 0.95);
        let beyond_radius = match_ocr_target(
            &boundary_page,
            "打开",
            Some(PhysicalPoint { x: 331, y: 100 }),
        )
        .expect("beyond radius");
        assert!(beyond_radius.confidence <= 0.72);
        assert!(beyond_radius.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn without_hint_far_exact_label_still_wins_with_legacy_scores() {
        let near_fuzzy = rect(638, 480, 320, 44); // center (798, 502)
        let far_exact = rect(686, 814, 120, 32); // center (746, 830)
        let ocr_page = page(vec![
            line("码闲聊群（1 542 人）", Vec::new(), near_fuzzy),
            line("柏码闲聊群", Vec::new(), far_exact),
        ]);

        let matched = match_ocr_target(&ocr_page, "柏码闲聊群", None).expect("match");
        assert_eq!(matched.line_index, 1);
        assert_eq!(matched.kind, OcrMatchKind::Exact);
        assert_eq!(matched.confidence, 0.95);
        assert_eq!(matched.point, PhysicalPoint { x: 746, y: 830 });

        let ranked = rank_ocr_targets(&ocr_page, "柏码闲聊群", None);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].line_index, 1);
        assert_eq!(ranked[0].confidence, 0.95);
        // Near fuzzy line keeps its unhinted moderate score (0.72..0.76).
        assert_eq!(ranked[1].line_index, 0);
        assert!((0.72..0.76).contains(&ranked[1].confidence));
    }
}
