//! Verified-frame visual-diff hook (PR5, SPEC §4.3).
//!
//! There is no new capture path here. A [`VerifiedFrame`]
//! can only be built from a [`CapturedFramePng`] — the
//! reply of the gated `CaptureFramePng` flow
//! (`PolicyEngine::evaluate_capture` + `DomEpoch` check in
//! the renderer + display-list taint gate) — and building
//! it re-verifies the SHA-256, the size caps, and that the
//! declared dimensions match the decoded pixels. Arbitrary
//! bytes cannot become a verified frame in `ai_bridge`;
//! byte-level diffing of local files lives in
//! `diff_harness` / `compositor::visual_diff`.
//!
//! The diff report is metadata only (counts, ratio, bbox,
//! hashes, epochs): no page text, so nothing here enters
//! the `NonceFramer` path, and hidden text cannot leak
//! through it because hidden text never entered the frame.
//! PR5 adds no LLM tool for this; it is an API + CLI hook.

use compositor::raster::{sha256_hex, MAX_PNG_BYTES};
use compositor::visual_diff::{
    decode_png_rgba, visual_diff_png, VisualDiffError, VisualDiffReport,
};
use ipc_proto::messages::CapturedFramePng;
use ipc_proto::types::DomEpoch;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VisualVerifyError {
    #[error("capture sha256 does not match its PNG bytes")]
    ShaMismatch,
    #[error("capture exceeds the PNG/raster size caps")]
    TooLarge,
    #[error("capture declared dimensions do not match its PNG")]
    DimensionMismatch,
    #[error("capture PNG does not decode")]
    DecodeFailed,
}

impl From<VisualDiffError> for VisualVerifyError {
    fn from(err: VisualDiffError) -> Self {
        match err {
            VisualDiffError::DimensionMismatch => VisualVerifyError::DimensionMismatch,
            VisualDiffError::TooLarge => VisualVerifyError::TooLarge,
            VisualDiffError::DecodeFailed => VisualVerifyError::DecodeFailed,
        }
    }
}

/// A PNG frame that arrived through the gated capture path
/// and passed integrity verification. Fields are private:
/// the only constructor is [`VerifiedFrame::from_capture`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFrame {
    png: Vec<u8>,
    epoch: DomEpoch,
    sha256: String,
    width: u32,
    height: u32,
}

impl VerifiedFrame {
    /// Verify a gated capture reply. Fail closed on a sha
    /// mismatch, an over-cap PNG, undecodable bytes, or
    /// declared dimensions that disagree with the pixels —
    /// a renderer reply that fails any of these is never
    /// diffed or shown as verified.
    pub fn from_capture(capture: CapturedFramePng) -> Result<Self, VisualVerifyError> {
        if capture.png.len() > MAX_PNG_BYTES {
            return Err(VisualVerifyError::TooLarge);
        }
        if sha256_hex(&capture.png) != capture.sha256 {
            return Err(VisualVerifyError::ShaMismatch);
        }
        let decoded = decode_png_rgba(&capture.png)?;
        if decoded.width != capture.width || decoded.height != capture.height {
            return Err(VisualVerifyError::DimensionMismatch);
        }
        Ok(Self {
            png: capture.png,
            epoch: capture.epoch,
            sha256: capture.sha256,
            width: capture.width,
            height: capture.height,
        })
    }

    pub fn png(&self) -> &[u8] {
        &self.png
    }

    pub fn epoch(&self) -> DomEpoch {
        self.epoch
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

/// A diff of two verified frames, with both epochs.
/// Epochs may differ — comparing before/after an action is
/// the main use case — but they are always reported, never
/// silently assumed equal.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedVisualDiff {
    pub report: VisualDiffReport,
    pub epoch_a: DomEpoch,
    pub epoch_b: DomEpoch,
}

pub fn visual_diff_verified(
    a: &VerifiedFrame,
    b: &VerifiedFrame,
) -> Result<VerifiedVisualDiff, VisualVerifyError> {
    if a.width != b.width || a.height != b.height {
        return Err(VisualVerifyError::DimensionMismatch);
    }
    Ok(VerifiedVisualDiff {
        report: visual_diff_png(a.png(), b.png())?,
        epoch_a: a.epoch,
        epoch_b: b.epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use compositor::raster::{encode_png, RgbaFrame};

    fn capture(epoch: u64, fill: [u8; 4]) -> CapturedFramePng {
        let frame = RgbaFrame {
            width: 4,
            height: 2,
            pixels: fill.repeat(8),
        };
        let png = encode_png(&frame).expect("png");
        CapturedFramePng {
            sha256: sha256_hex(&png),
            png,
            width: 4,
            height: 2,
            epoch: DomEpoch(epoch),
        }
    }

    #[test]
    fn verified_frame_from_gated_capture_diffs_with_epochs() {
        let a = VerifiedFrame::from_capture(capture(3, [255, 255, 255, 255])).expect("frame a");
        let b = VerifiedFrame::from_capture(capture(5, [0, 0, 0, 255])).expect("frame b");
        assert_eq!(a.epoch(), DomEpoch(3));
        let diff = visual_diff_verified(&a, &b).expect("diff");
        assert_eq!(diff.epoch_a, DomEpoch(3));
        assert_eq!(diff.epoch_b, DomEpoch(5));
        assert_eq!(diff.report.differing_pixels, 8);
        assert_eq!(diff.report.sha256_a, a.sha256());
    }

    #[test]
    fn verified_frame_sha_mismatch_is_rejected() {
        let mut forged = capture(1, [255, 255, 255, 255]);
        forged.png[20] ^= 0xff;
        assert_eq!(
            VerifiedFrame::from_capture(forged),
            Err(VisualVerifyError::ShaMismatch)
        );
        let mut lied = capture(1, [255, 255, 255, 255]);
        lied.sha256 = "0".repeat(64);
        assert_eq!(
            VerifiedFrame::from_capture(lied),
            Err(VisualVerifyError::ShaMismatch)
        );
    }

    #[test]
    fn verified_frame_dimension_lie_is_rejected() {
        let mut capture = capture(1, [255, 255, 255, 255]);
        capture.width = 8;
        assert_eq!(
            VerifiedFrame::from_capture(capture),
            Err(VisualVerifyError::DimensionMismatch)
        );
    }

    #[test]
    fn verified_frame_corrupt_png_with_matching_sha_is_rejected() {
        let png = b"not a png".to_vec();
        let capture = CapturedFramePng {
            sha256: sha256_hex(&png),
            png,
            width: 4,
            height: 2,
            epoch: DomEpoch(1),
        };
        assert_eq!(
            VerifiedFrame::from_capture(capture),
            Err(VisualVerifyError::DecodeFailed)
        );
    }
}
