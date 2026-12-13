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
//!
//! ADR-0072 adds frame provenance: the agent path builds
//! frames with [`VerifiedFrame::from_provenanced_capture`]
//! after `PolicyEngine::evaluate_frame_provenance` allows
//! the provenance, and the frame carries it read-only.
//! Rects and origins are host-only; the LLM-facing form
//! is [`VerifiedFrame::llm_metadata`] (flag names +
//! counts + epochs). [`VerifiedFrame::from_capture`]
//! remains for the append-only redteam suite's literal
//! captures and yields a frame with *no* provenance —
//! consumers must treat that as unverified provenance,
//! never as a clean frame.

use compositor::raster::{sha256_hex, MAX_PNG_BYTES};
use compositor::visual_diff::{
    decode_png_rgba, visual_diff_png, VisualDiffError, VisualDiffReport,
};
use ipc_proto::messages::{CapturedFramePng, ProvenancedCapture};
use ipc_proto::types::{DomEpoch, FrameProvenance, LayoutPaintEpoch, ProvenanceError, Rect};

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
    #[error("frame provenance inconsistent: {0}")]
    ProvenanceInconsistent(ProvenanceError),
    #[error("frame provenance epoch does not match the capture epoch")]
    ProvenanceEpochMismatch,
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
/// and passed integrity verification. Fields are private;
/// constructors are [`VerifiedFrame::from_provenanced_capture`]
/// (the agent path) and the legacy
/// [`VerifiedFrame::from_capture`].
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedFrame {
    png: Vec<u8>,
    epoch: DomEpoch,
    sha256: String,
    width: u32,
    height: u32,
    provenance: Option<FrameProvenance>,
}

/// The only provenance metadata that may reach the LLM
/// (ADR-0072): flag names, counts, and epochs. No rects,
/// no origins, no page text — those stay host-side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLlmMetadata {
    pub dom_epoch: DomEpoch,
    pub layout_paint_epoch: Option<LayoutPaintEpoch>,
    pub taint_flag_names: Vec<&'static str>,
    pub redacted_region_count: usize,
}

/// The single integrity-verification path for a
/// provenanced capture (Dot #88 loop 2 P2-01): provenance
/// consistency + epoch agreement, declared dimensions
/// capped and aspect-bound to the provenance viewport,
/// and the *actual* PNG bytes — size cap, SHA-256
/// checksum, decode, and decoded dimensions equal to the
/// declared ones. Every consumer runs this before the
/// frame is handed out: `capture_frame_png` (headless
/// included) and, through
/// [`VerifiedFrame::from_provenanced_capture`],
/// `capture_verified_frame_png`. There is no second,
/// weaker path that trusts declared metadata.
pub fn verify_provenanced_capture(
    provenanced: &ProvenancedCapture,
) -> Result<(), VisualVerifyError> {
    verify_provenanced_capture_inner(provenanced)
}

fn verify_provenanced_capture_inner(
    provenanced: &ProvenancedCapture,
) -> Result<(), VisualVerifyError> {
    let ProvenancedCapture {
        capture,
        provenance,
    } = provenanced;
    provenance
        .validate()
        .map_err(VisualVerifyError::ProvenanceInconsistent)?;
    if provenance.dom_epoch != capture.epoch {
        return Err(VisualVerifyError::ProvenanceEpochMismatch);
    }
    // PNG geometry must be the provenance viewport at
    // some raster scale: dimensions capped like the
    // raster target, aspect matching the viewport within
    // per-axis rounding. The exact
    // requested-viewport/scale binding is checked in the
    // tab client, which owns the request.
    if capture.width == 0
        || capture.height == 0
        || capture.width > ipc_proto::types::MAX_CAPTURE_VIEWPORT_DIM
        || capture.height > ipc_proto::types::MAX_CAPTURE_VIEWPORT_DIM
    {
        return Err(VisualVerifyError::TooLarge);
    }
    let lhs = u64::from(capture.width) * u64::from(provenance.viewport_height);
    let rhs = u64::from(capture.height) * u64::from(provenance.viewport_width);
    let rounding = u64::from(provenance.viewport_width.max(provenance.viewport_height));
    if lhs.abs_diff(rhs) > rounding {
        return Err(VisualVerifyError::DimensionMismatch);
    }
    verify_capture_bytes(capture)
}

/// Actual-PNG integrity: size cap, checksum, decode,
/// decoded dimensions == declared dimensions.
fn verify_capture_bytes(capture: &CapturedFramePng) -> Result<(), VisualVerifyError> {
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
    Ok(())
}

/// A provenanced capture that has passed
/// [`verify_provenanced_capture`] (ADR-0079). The
/// fields are private and the only constructor is
/// [`VerifiedProvenancedCapture::verify`], so holding
/// one is proof of verification — the just-verified
/// fast path no longer relies on caller discipline:
/// an unverified capture cannot be wrapped, in this
/// crate or any other.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedProvenancedCapture {
    provenanced: ProvenancedCapture,
}

impl VerifiedProvenancedCapture {
    /// Verify integrity (provenance consistency, epoch
    /// agreement, PNG caps/checksum/decode/dimensions)
    /// and wrap the capture as verified.
    pub fn verify(provenanced: ProvenancedCapture) -> Result<Self, VisualVerifyError> {
        verify_provenanced_capture_inner(&provenanced)?;
        Ok(Self { provenanced })
    }

    pub fn as_capture(&self) -> &ProvenancedCapture {
        &self.provenanced
    }

    /// Unwrap for consumers that need the plain capture
    /// (the verification already happened; unwrapping
    /// cannot un-verify the bytes that were checked).
    pub fn into_capture(self) -> ProvenancedCapture {
        self.provenanced
    }
}

impl VerifiedFrame {
    /// Verify a gated capture reply with provenance
    /// (ADR-0072): integrity as in
    /// [`VerifiedFrame::from_capture`], plus provenance
    /// consistency and provenance/capture epoch agreement.
    /// Policy allow/deny on the provenance itself
    /// (origin, redaction area, expected epochs) is
    /// `PolicyEngine::evaluate_frame_provenance`, which
    /// the tab client runs before this constructor.
    pub fn from_provenanced_capture(
        provenanced: ProvenancedCapture,
    ) -> Result<Self, VisualVerifyError> {
        // ADR-0077: verify the actual PNG bytes exactly
        // once. `verify_provenanced_capture` already
        // includes `verify_capture_bytes` (sha256 +
        // decode); routing through `from_capture` ran
        // both a second time for no extra assurance.
        Ok(Self::from_verified_provenanced_capture(
            VerifiedProvenancedCapture::verify(provenanced)?,
        ))
    }

    /// Build from an already-verified capture
    /// (ADR-0077/0079): the token type is the proof, so
    /// this constructor cannot be reached with
    /// unverified bytes. `capture_verified_frame_png`
    /// uses it so the agent path pays sha256 + decode
    /// once, not twice.
    pub fn from_verified_provenanced_capture(verified: VerifiedProvenancedCapture) -> Self {
        let ProvenancedCapture {
            capture,
            provenance,
        } = verified.into_capture();
        Self {
            png: capture.png,
            epoch: capture.epoch,
            sha256: capture.sha256,
            width: capture.width,
            height: capture.height,
            provenance: Some(provenance),
        }
    }

    /// Verify a gated capture reply. Fail closed on a sha
    /// mismatch, an over-cap PNG, undecodable bytes, or
    /// declared dimensions that disagree with the pixels —
    /// a renderer reply that fails any of these is never
    /// diffed or shown as verified. The resulting frame
    /// has no provenance (legacy/redteam path); agent
    /// consumers use
    /// [`VerifiedFrame::from_provenanced_capture`].
    pub fn from_capture(capture: CapturedFramePng) -> Result<Self, VisualVerifyError> {
        verify_capture_bytes(&capture)?;
        Ok(Self {
            png: capture.png,
            epoch: capture.epoch,
            sha256: capture.sha256,
            width: capture.width,
            height: capture.height,
            provenance: None,
        })
    }

    /// Frame provenance, when the frame arrived through
    /// the provenanced path. `None` is unverified
    /// provenance, not a clean frame.
    pub fn provenance(&self) -> Option<&FrameProvenance> {
        self.provenance.as_ref()
    }

    /// Taint flags, when provenance is present.
    pub fn taint_flags(&self) -> Option<ipc_proto::types::TaintFlags> {
        self.provenance.as_ref().map(|p| p.taint_flags)
    }

    /// Redacted regions (host-only geometry); empty when
    /// the frame is clean or has no provenance — check
    /// [`VerifiedFrame::provenance`] to tell those apart.
    pub fn redacted_regions(&self) -> &[Rect] {
        self.provenance
            .as_ref()
            .map(|p| p.redacted_regions.as_slice())
            .unwrap_or(&[])
    }

    /// LLM-safe provenance metadata: flag names, region
    /// count, epochs. Never rects or origins.
    pub fn llm_metadata(&self) -> FrameLlmMetadata {
        FrameLlmMetadata {
            dom_epoch: self.epoch,
            layout_paint_epoch: self.provenance.as_ref().map(|p| p.layout_paint_epoch),
            taint_flag_names: self
                .provenance
                .as_ref()
                .map(|p| p.taint_flags.names())
                .unwrap_or_default(),
            redacted_region_count: self.redacted_regions().len(),
        }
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

/// A diff of two verified frames, with both epochs and
/// both provenances (host-side report; provenance rects
/// and origins must not be forwarded to the LLM — use
/// [`VerifiedFrame::llm_metadata`] there). Epochs may
/// differ — comparing before/after an action is the main
/// use case — but they are always reported, never
/// silently assumed equal. A diff where one side was
/// redacted is still valid; its flags show here.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedVisualDiff {
    pub report: VisualDiffReport,
    pub epoch_a: DomEpoch,
    pub epoch_b: DomEpoch,
    pub provenance_a: Option<FrameProvenance>,
    pub provenance_b: Option<FrameProvenance>,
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
        provenance_a: a.provenance.clone(),
        provenance_b: b.provenance.clone(),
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

    fn provenance(epoch: u64) -> FrameProvenance {
        use ipc_proto::types::{FrameOrigin, OriginSet, TaintFlags};
        let primary = FrameOrigin::Tuple("https://bank.example".to_string());
        FrameProvenance {
            dom_epoch: DomEpoch(epoch),
            layout_paint_epoch: LayoutPaintEpoch(7),
            origin_set: OriginSet::canonical(vec![primary.clone()]),
            primary_origin: primary,
            taint_flags: TaintFlags::CAMOUFLAGED_TEXT_SUPPRESSED | TaintFlags::REGION_REDACTED,
            redacted_regions: vec![Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 2.0,
            }],
            viewport_width: 4,
            viewport_height: 2,
        }
    }

    #[test]
    fn provenanced_frame_carries_provenance_and_llm_metadata_is_safe() {
        let frame = VerifiedFrame::from_provenanced_capture(ProvenancedCapture {
            capture: capture(3, [0, 0, 0, 255]),
            provenance: provenance(3),
        })
        .expect("provenanced frame");
        assert_eq!(frame.provenance().map(|p| p.dom_epoch), Some(DomEpoch(3)));
        assert_eq!(frame.redacted_regions().len(), 1);
        let metadata = frame.llm_metadata();
        assert_eq!(metadata.layout_paint_epoch, Some(LayoutPaintEpoch(7)));
        assert_eq!(
            metadata.taint_flag_names,
            vec!["camouflaged_text_suppressed", "region_redacted"]
        );
        assert_eq!(metadata.redacted_region_count, 1);
        let debug = format!("{metadata:?}");
        assert!(
            !debug.contains("bank.example"),
            "origin must not reach LLM metadata: {debug}"
        );
        // Legacy path: no provenance, not a clean frame.
        let legacy = VerifiedFrame::from_capture(capture(3, [0, 0, 0, 255])).expect("legacy");
        assert!(legacy.provenance().is_none());
        assert!(legacy.taint_flags().is_none());
    }

    #[test]
    fn verify_provenanced_capture_checks_actual_png_bytes() {
        // Dot #88 loop 2 P2-01: the shared path used by
        // capture_frame_png (headless consumer) verifies
        // the actual PNG, not just declared metadata.
        let good = ProvenancedCapture {
            capture: capture(3, [0, 0, 0, 255]),
            provenance: provenance(3),
        };
        assert_eq!(verify_provenanced_capture(&good), Ok(()));
        // Checksum lie over otherwise-valid bytes.
        let mut bad = good.clone();
        bad.capture.sha256 = "0".repeat(64);
        assert_eq!(
            verify_provenanced_capture(&bad),
            Err(VisualVerifyError::ShaMismatch)
        );
        // Declared dims match provenance aspect (8x4 vs
        // 4x2 viewport) but the actual PNG is 4x2.
        let mut bad = good.clone();
        bad.capture.width = 8;
        bad.capture.height = 4;
        assert_eq!(
            verify_provenanced_capture(&bad),
            Err(VisualVerifyError::DimensionMismatch)
        );
        // Corrupt bytes with a matching checksum.
        let mut bad = good;
        bad.capture.png = b"not a png".to_vec();
        bad.capture.sha256 = sha256_hex(&bad.capture.png);
        assert_eq!(
            verify_provenanced_capture(&bad),
            Err(VisualVerifyError::DecodeFailed)
        );
    }

    #[test]
    fn provenanced_frame_inconsistent_or_epoch_mismatch_rejected() {
        let mut bad = provenance(3);
        bad.redacted_regions.clear();
        assert_eq!(
            VerifiedFrame::from_provenanced_capture(ProvenancedCapture {
                capture: capture(3, [0, 0, 0, 255]),
                provenance: bad,
            }),
            Err(VisualVerifyError::ProvenanceInconsistent(
                ProvenanceError::RedactionFlagMismatch
            ))
        );
        assert_eq!(
            VerifiedFrame::from_provenanced_capture(ProvenancedCapture {
                capture: capture(3, [0, 0, 0, 255]),
                provenance: provenance(4),
            }),
            Err(VisualVerifyError::ProvenanceEpochMismatch)
        );
        // PNG aspect (4x2) vs a forged square viewport.
        let mut bad = provenance(3);
        bad.viewport_width = 4;
        bad.viewport_height = 4;
        // Keep the region coarse-valid in the forged
        // viewport (full-edge clip) so the failure is
        // the aspect binding, not the mask policy.
        bad.redacted_regions[0].height = 4.0;
        assert_eq!(
            VerifiedFrame::from_provenanced_capture(ProvenancedCapture {
                capture: capture(3, [0, 0, 0, 255]),
                provenance: bad,
            }),
            Err(VisualVerifyError::DimensionMismatch)
        );
    }
}
