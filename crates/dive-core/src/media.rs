//! Lightweight media parsing helpers shared across crates.
//!
//! Everything here is pure Rust with no external dependency and must never
//! panic on malformed input.

/// Parse the pixel `(width, height)` of a JPEG byte stream from its SOF
/// segment, without decoding the image.
///
/// Walks the standard JPEG segment structure safely: validates the SOI
/// header, skips fill bytes and standalone markers, honors 2-byte
/// big-endian segment lengths with strict bounds checks, and stops at SOS
/// or EOI. Returns `None` for empty, non-JPEG, truncated or malformed
/// streams (including zero width/height); this function never panics.
pub fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.first() != Some(&0xFF) || bytes.get(1) != Some(&0xD8) {
        return None;
    }
    let mut offset = 2usize;
    while let Some(&first) = bytes.get(offset) {
        if first != 0xFF {
            // Only fill bytes may appear between segments.
            return None;
        }
        let &marker = bytes.get(offset + 1)?;
        if marker == 0xFF {
            // Fill byte before the real marker code.
            offset += 1;
            continue;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            // Standalone marker without a payload (TEM, RST0..=RST7, SOI).
            offset += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            // EOI or start-of-scan reached before any SOF segment.
            return None;
        }
        let segment_length = usize::from(u16::from_be_bytes([
            *bytes.get(offset + 2)?,
            *bytes.get(offset + 3)?,
        ]));
        // The length includes its own two bytes, so anything smaller is
        // malformed and cannot be advanced past safely.
        if segment_length < 2 {
            return None;
        }
        if is_sof_marker(marker) {
            if segment_length < 8 {
                return None;
            }
            let height = read_u16(bytes, offset + 5)?;
            let width = read_u16(bytes, offset + 7)?;
            if width > 0 && height > 0 {
                return Some((u32::from(width), u32::from(height)));
            }
            return None;
        }
        let next = offset + 2 + segment_length;
        if next <= offset {
            // Defensive monotonic-progress guard.
            return None;
        }
        offset = next;
    }
    None
}

fn is_sof_marker(marker: u8) -> bool {
    (0xC0..=0xC3).contains(&marker)
        || (0xC5..=0xC7).contains(&marker)
        || (0xC9..=0xCB).contains(&marker)
        || (0xCD..=0xCF).contains(&marker)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes([
        *bytes.get(offset)?,
        *bytes.get(offset + 1)?,
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal structurally-valid JPEG byte stream whose `sof_marker`
    /// segment declares the given pixel size.
    fn synthetic_jpeg(sof_marker: u8, width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8]; // SOI
                                          // APP0 (JFIF) segment: length 16 includes its own two bytes.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(&[0u8; 14]);
        // APP1 segment with a small payload.
        bytes.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08]);
        bytes.extend_from_slice(&[0u8; 6]);
        // DQT segment.
        bytes.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x45]);
        bytes.extend_from_slice(&[0u8; 67]);
        // SOF segment: precision, height, width, one component.
        bytes.extend_from_slice(&[0xFF, sof_marker, 0x00, 0x0B]);
        bytes.push(8);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
        bytes.extend_from_slice(&[0xFF, 0xD9]); // EOI
        bytes
    }

    #[test]
    fn parses_baseline_and_progressive_jpeg_dimensions() {
        let baseline = synthetic_jpeg(0xC0, 1280, 800);
        assert_eq!(jpeg_dimensions(&baseline), Some((1280, 800)));
        let progressive = synthetic_jpeg(0xC2, 640, 480);
        assert_eq!(jpeg_dimensions(&progressive), Some((640, 480)));
    }

    #[test]
    fn parses_jpeg_without_leading_app_segments() {
        let mut bytes = vec![0xFF, 0xD8];
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
        bytes.extend_from_slice(&1080u16.to_be_bytes());
        bytes.extend_from_slice(&1920u16.to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
        assert_eq!(jpeg_dimensions(&bytes), Some((1920, 1080)));
    }

    #[test]
    fn skips_fill_bytes_and_standalone_markers() {
        let mut bytes = vec![0xFF, 0xD8];
        // Fill bytes before a standalone RST0 marker.
        bytes.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xD0]);
        // APP0 segment.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(&[0u8; 14]);
        // SOF0 segment declaring 800x600.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
        bytes.extend_from_slice(&600u16.to_be_bytes());
        bytes.extend_from_slice(&800u16.to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
        assert_eq!(jpeg_dimensions(&bytes), Some((800, 600)));
    }

    #[test]
    fn rejects_empty_non_jpeg_and_truncated_streams() {
        assert_eq!(jpeg_dimensions(&[]), None);
        assert_eq!(jpeg_dimensions(b"FAKE"), None);
        assert_eq!(jpeg_dimensions(&[0xFF]), None);
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8]), None);
        // SOI + EOI without any SOF.
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
        // Marker whose two length bytes are missing.
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0]), None);
        // APP0 segment whose declared length exceeds the buffer.
        let truncated = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x00];
        assert_eq!(jpeg_dimensions(&truncated), None);
        // SOF segment too short to carry height/width.
        let short_sof = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x05, 8, 0x03, 0x20];
        assert_eq!(jpeg_dimensions(&short_sof), None);
    }

    #[test]
    fn rejects_malformed_lengths_garbage_and_zero_dimensions() {
        // Segment length of 1: smaller than its own length bytes.
        let bad_length = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x01, 0x00, 0x00];
        assert_eq!(jpeg_dimensions(&bad_length), None);
        // Garbage byte where a marker must appear.
        let garbage = vec![
            0xFF, 0xD8, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 8, 0x03, 0x20, 0x05, 0x00, 1, 1, 0x11, 0x00,
        ];
        assert_eq!(jpeg_dimensions(&garbage), None);
        // Valid framing but zero height / zero width.
        assert_eq!(jpeg_dimensions(&synthetic_jpeg(0xC0, 1280, 0)), None);
        assert_eq!(jpeg_dimensions(&synthetic_jpeg(0xC0, 0, 800)), None);
    }
}
