//! Exact visual diff of two frames (PR5, SPEC §4.3).
//!
//! Pure and deterministic: no IPC, no policy, no page text.
//! The report is metadata only — counts, ratio, max channel
//! delta, the bounding box of differing pixels, and SHA-256
//! hashes — so it can be shown to an agent without entering
//! the `NonceFramer` taint path. Comparison is exact per
//! pixel (frames are deterministic); any tolerance is the
//! caller's decision over `differing_ratio` /
//! `max_channel_delta`, never hidden inside the diff.
//!
//! This module lives in `compositor` (re-exported by
//! `diff_harness`) so `ai_bridge`'s verified-frame hook can
//! use it without depending on the layout/diff harness.

use crate::raster::{
    sha256_hex, RgbaFrame, MAX_PNG_BYTES, MAX_RASTER_DIMENSION, MAX_RASTER_PIXELS,
};

#[derive(Debug, Clone, PartialEq)]
pub struct VisualDiffReport {
    pub identical: bool,
    pub differing_pixels: u64,
    pub total_pixels: u64,
    pub differing_ratio: f64,
    pub max_channel_delta: u8,
    /// `(x, y, width, height)` of the differing region in
    /// pixels; `None` when the frames are identical.
    pub diff_bbox: Option<(u32, u32, u32, u32)>,
    /// SHA-256 of the first input: PNG bytes for
    /// [`visual_diff_png`], raw RGBA pixels for
    /// [`visual_diff_frames`].
    pub sha256_a: String,
    pub sha256_b: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VisualDiffError {
    #[error("frames have different dimensions")]
    DimensionMismatch,
    #[error("frame or PNG exceeds the raster size caps")]
    TooLarge,
    #[error("PNG decode failed")]
    DecodeFailed,
}

/// Diff two RGBA frames of identical dimensions.
pub fn visual_diff_frames(
    a: &RgbaFrame,
    b: &RgbaFrame,
) -> Result<VisualDiffReport, VisualDiffError> {
    if a.width != b.width || a.height != b.height {
        return Err(VisualDiffError::DimensionMismatch);
    }
    check_frame_caps(a)?;
    check_frame_caps(b)?;
    Ok(diff_pixels(
        a.width,
        a.height,
        &a.pixels,
        &b.pixels,
        a.sha256_hex(),
        b.sha256_hex(),
    ))
}

/// Diff two PNG byte streams. Each is size-capped before
/// decode and dimension-capped after; corrupt input is a
/// clean error, never a panic. Decoded to RGBA8 (alpha is
/// compared like every other channel).
pub fn visual_diff_png(a: &[u8], b: &[u8]) -> Result<VisualDiffReport, VisualDiffError> {
    let frame_a = decode_png_rgba(a)?;
    let frame_b = decode_png_rgba(b)?;
    if frame_a.width != frame_b.width || frame_a.height != frame_b.height {
        return Err(VisualDiffError::DimensionMismatch);
    }
    Ok(diff_pixels(
        frame_a.width,
        frame_a.height,
        &frame_a.pixels,
        &frame_b.pixels,
        sha256_hex(a),
        sha256_hex(b),
    ))
}

fn check_frame_caps(frame: &RgbaFrame) -> Result<(), VisualDiffError> {
    if frame.width == 0
        || frame.height == 0
        || frame.width > MAX_RASTER_DIMENSION
        || frame.height > MAX_RASTER_DIMENSION
        || (frame.width as u64) * (frame.height as u64) > MAX_RASTER_PIXELS
        || frame.pixels.len() != (frame.width as usize) * (frame.height as usize) * 4
    {
        return Err(VisualDiffError::TooLarge);
    }
    Ok(())
}

/// Decode a PNG to RGBA8 under the same caps as the diff.
/// Public so the verified-frame hook can check a capture's
/// declared dimensions against its actual pixels.
pub fn decode_png_rgba(bytes: &[u8]) -> Result<RgbaFrame, VisualDiffError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(VisualDiffError::TooLarge);
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|_| VisualDiffError::DecodeFailed)?;
    let (width, height) = reader.info().size();
    if width == 0
        || height == 0
        || width > MAX_RASTER_DIMENSION
        || height > MAX_RASTER_DIMENSION
        || (width as u64) * (height as u64) > MAX_RASTER_PIXELS
    {
        return Err(VisualDiffError::TooLarge);
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|_| VisualDiffError::DecodeFailed)?;
    // Normalise every decoded colour type to RGBA8
    // (captures are RGBA; a compared screenshot may be RGB
    // or grayscale).
    let raw = &buf[..info.buffer_size()];
    let pixels = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => raw
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|[r, g, b]| [*r, *g, *b, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => raw
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|[gray, alpha]| [*gray, *gray, *gray, *alpha])
            .collect(),
        png::ColorType::Grayscale => raw
            .iter()
            .flat_map(|gray| [*gray, *gray, *gray, 255])
            .collect(),
        png::ColorType::Indexed => return Err(VisualDiffError::DecodeFailed),
    };
    let frame = RgbaFrame {
        width,
        height,
        pixels,
    };
    check_frame_caps(&frame)?;
    Ok(frame)
}

fn diff_pixels(
    width: u32,
    height: u32,
    a: &[u8],
    b: &[u8],
    sha256_a: String,
    sha256_b: String,
) -> VisualDiffReport {
    let total_pixels = (width as u64) * (height as u64);
    let mut differing_pixels = 0u64;
    let mut max_channel_delta = 0u8;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (index, (px_a, px_b)) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0.iter())
        .enumerate()
    {
        if px_a == px_b {
            continue;
        }
        differing_pixels += 1;
        for channel in 0..4 {
            max_channel_delta = max_channel_delta.max(px_a[channel].abs_diff(px_b[channel]));
        }
        let x = (index as u32) % width;
        let y = (index as u32) / width;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    VisualDiffReport {
        identical: differing_pixels == 0,
        differing_pixels,
        total_pixels,
        differing_ratio: if total_pixels == 0 {
            0.0
        } else {
            differing_pixels as f64 / total_pixels as f64
        },
        max_channel_delta,
        diff_bbox: (differing_pixels > 0)
            .then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1)),
        sha256_a,
        sha256_b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::encode_png;

    fn frame(width: u32, height: u32, fill: [u8; 4]) -> RgbaFrame {
        RgbaFrame {
            width,
            height,
            pixels: fill.repeat((width * height) as usize),
        }
    }

    #[test]
    fn visual_diff_identical_frames_report_zero_difference() {
        let a = frame(8, 4, [10, 20, 30, 255]);
        let report = visual_diff_frames(&a, &a.clone()).expect("diff");
        assert!(report.identical);
        assert_eq!(report.differing_pixels, 0);
        assert_eq!(report.total_pixels, 32);
        assert_eq!(report.differing_ratio, 0.0);
        assert_eq!(report.max_channel_delta, 0);
        assert_eq!(report.diff_bbox, None);
        assert_eq!(report.sha256_a, report.sha256_b);
    }

    #[test]
    fn visual_diff_one_pixel_change_reports_bbox_and_ratio() {
        let a = frame(10, 10, [255, 255, 255, 255]);
        let mut b = a.clone();
        let off = ((3 * 10 + 4) * 4) as usize;
        b.pixels[off] = 200;
        let report = visual_diff_frames(&a, &b).expect("diff");
        assert!(!report.identical);
        assert_eq!(report.differing_pixels, 1);
        assert_eq!(report.max_channel_delta, 55);
        assert_eq!(report.diff_bbox, Some((4, 3, 1, 1)));
        assert!((report.differing_ratio - 0.01).abs() < 1e-9);
        assert_ne!(report.sha256_a, report.sha256_b);
    }

    #[test]
    fn visual_diff_dimension_mismatch_is_rejected() {
        let a = frame(8, 4, [0, 0, 0, 255]);
        let b = frame(4, 8, [0, 0, 0, 255]);
        assert_eq!(
            visual_diff_frames(&a, &b),
            Err(VisualDiffError::DimensionMismatch)
        );
        let png_a = encode_png(&a).expect("png a");
        let png_b = encode_png(&b).expect("png b");
        assert_eq!(
            visual_diff_png(&png_a, &png_b),
            Err(VisualDiffError::DimensionMismatch)
        );
    }

    #[test]
    fn visual_diff_oversized_png_is_rejected() {
        let big = vec![0u8; MAX_PNG_BYTES + 1];
        let small = encode_png(&frame(2, 2, [0, 0, 0, 255])).expect("png");
        assert_eq!(
            visual_diff_png(&big, &small),
            Err(VisualDiffError::TooLarge)
        );
    }

    #[test]
    fn visual_diff_corrupt_png_is_rejected() {
        let small = encode_png(&frame(2, 2, [0, 0, 0, 255])).expect("png");
        assert_eq!(
            visual_diff_png(b"not a png", &small),
            Err(VisualDiffError::DecodeFailed)
        );
        // Truncated real PNG: header parses, frame does not.
        assert!(visual_diff_png(&small[..small.len() / 2], &small).is_err());
    }

    #[test]
    fn visual_diff_png_round_trip_matches_frame_diff() {
        let a = frame(6, 3, [255, 255, 255, 255]);
        let mut b = a.clone();
        b.pixels[0] = 0;
        let png_a = encode_png(&a).expect("png a");
        let png_b = encode_png(&b).expect("png b");
        let report = visual_diff_png(&png_a, &png_b).expect("diff");
        assert_eq!(report.differing_pixels, 1);
        assert_eq!(report.diff_bbox, Some((0, 0, 1, 1)));
        assert_eq!(report.sha256_a, sha256_hex(&png_a));
    }
}
