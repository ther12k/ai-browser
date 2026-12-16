//! Golden-fixture differential harness (PR #73).
//!
//! Three blocking gates per fixture, all hermetic (pinned
//! DejaVu, CPU rasterizer, no network, no wall clock):
//!
//! 1. **Profile** — the fixture parses with zero CSS
//!    diagnostics. Our own fixtures must stay inside the
//!    supported CSS subset; a new diagnostic means the
//!    fixture (or the engine) drifted.
//! 2. **Geometry** — semantic-node bounds match the
//!    baseline within 4px per side.
//! 3. **Raster** — PNG/RGBA digests match exactly and the
//!    frame is not blank.
//!
//! Failure is bidirectional: a regression fails, and so
//! does an *unexpected improvement* (actual matches the
//! golden more closely than the recorded baseline drift
//! allows) until the baseline is explicitly promoted with
//! `UPDATE_GOLDEN=1` and reviewed. Baselines record the
//! accepted drift (`geometry_drift_px`, `raster_exact`);
//! promoting a baseline is a deliberate, reviewed commit.

use compositor::raster::{
    encode_png, sha256_hex, CpuRasterBackend, DisplayList, RasterBackend, RasterTarget, RgbaFrame,
};
use dom_css::diagnostics::CssDiagnostics;
use dom_css::Document;
use ipc_proto::types::{DomEpoch, Rect, SemanticSnapshot};
use layout::display_list::build_display_list;
use layout::semantic_extractor::{ExtractOptions, SemanticExtractor};
use layout::taint_filter::TaintFilterConfig;
use serde::{Deserialize, Serialize};

pub mod network_oracle;
pub mod oracle;
pub mod reliability;

pub const GEOMETRY_TOLERANCE_PX: f32 = 4.0;

/// One golden case: baseline name, fixture source stem,
/// and viewport. Shared by the golden test, the visual
/// verification CLI, and oracle registry validation so
/// an aliased case (e.g. `media_query_narrow` rendering
/// `media_query.html` at 480×720) cannot drift (#81).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoldenCase {
    pub name: &'static str,
    pub source: &'static str,
    pub viewport_width: u32,
    pub viewport_height: u32,
}

const fn golden_case(name: &'static str, source: &'static str, w: u32, h: u32) -> GoldenCase {
    GoldenCase {
        name,
        source,
        viewport_width: w,
        viewport_height: h,
    }
}

pub const GOLDEN_CASES: &[GoldenCase] = &[
    golden_case("centered_card", "centered_card", 1280, 720),
    golden_case("box_model", "box_model", 1280, 720),
    golden_case("text_wrap", "text_wrap", 1280, 720),
    golden_case("flex_row", "flex_row", 1280, 720),
    golden_case("hidden_tainted", "hidden_tainted", 1280, 720),
    golden_case("form_controls", "form_controls", 1280, 720),
    golden_case("form_controls_states", "form_controls_states", 1280, 720),
    golden_case("media_query", "media_query", 1280, 720),
    golden_case("media_query_narrow", "media_query", 480, 720),
    golden_case("example_equivalent", "example_equivalent", 1280, 720),
    golden_case("flex_core", "flex_core", 1280, 720),
    golden_case("inline_block", "inline_block", 1280, 720),
    golden_case("box_sizing", "box_sizing", 1280, 720),
    golden_case("inline_separator", "inline_separator", 1280, 720),
    golden_case("positioning", "positioning", 1280, 720),
    golden_case("stacking", "stacking", 1280, 720),
    golden_case("occlusion", "occlusion", 1280, 720),
    golden_case("overflow_clip", "overflow_clip", 1280, 720),
    golden_case("scroll_container", "scroll_container", 1280, 720),
    golden_case("box_sizing_minmax", "box_sizing_minmax", 1280, 720),
    golden_case("box_sizing_percent", "box_sizing_percent", 1280, 720),
    golden_case("box_sizing_flex_basis", "box_sizing_flex_basis", 1280, 720),
    golden_case("text_kerning", "text_kerning", 1280, 720),
    golden_case("text_multiline", "text_multiline", 1280, 720),
];

pub fn golden_case_by_name(name: &str) -> Option<GoldenCase> {
    GOLDEN_CASES.iter().find(|c| c.name == name).copied()
}

/// Exact visual diff (PR5): implemented in
/// `compositor::visual_diff` so the `ai_bridge`
/// verified-frame hook shares it; re-exported here as the
/// harness-facing API. Metadata only — no page text.
pub use compositor::visual_diff::{
    visual_diff_frames, visual_diff_png, VisualDiffError, VisualDiffReport,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeoEntry {
    pub id: u32,
    pub role: String,
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Baseline {
    pub fixture: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub png_sha256: String,
    pub rgba_sha256: String,
    /// Accepted worst geometry drift vs the golden layout,
    /// in px. 0.0 for an exact baseline. If a run drifts
    /// less than recorded, that is an unexpected
    /// improvement and fails until promoted.
    pub geometry_drift_px: f32,
    /// True when the baseline expects an exact raster match.
    pub raster_exact: bool,
    pub geometry: Vec<GeoEntry>,
    /// Stable semantic snapshot text (id role name bounds).
    pub snapshot: String,
}

pub struct RenderedFixture {
    pub png: Vec<u8>,
    pub frame: RgbaFrame,
    pub snapshot: SemanticSnapshot,
    pub snapshot_text: String,
    pub geometry: Vec<GeoEntry>,
    pub diagnostics: Vec<String>,
    pub display_list: DisplayList,
}

pub fn render_fixture(html: &str, viewport_width: u32, viewport_height: u32) -> RenderedFixture {
    let doc = Document::parse_simple_html("https://fixture.test/", html);
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: viewport_width as f32,
        height: viewport_height as f32,
    };
    let epoch = DomEpoch(1);
    let mut diag = CssDiagnostics::new(epoch);
    let tree =
        SemanticExtractor::layout_document_with_diagnostics(&doc, viewport, epoch, &mut diag);
    let diagnostics = diag
        .entries()
        .iter()
        .map(|d| format!("{:?}:{}", d.kind, d.key))
        .collect();
    let extractor = SemanticExtractor::new(TaintFilterConfig::default());
    let snapshot = extractor.extract(
        &tree,
        epoch,
        "https://fixture.test/".to_string(),
        &doc.title,
        viewport,
        (0.0, 0.0),
        ExtractOptions {
            viewport_only: false,
            max_nodes: 10_000,
        },
    );
    let mut geometry = Vec::new();
    let mut lines = Vec::new();
    for node in &snapshot.nodes {
        let role = format!("{:?}", node.role);
        let name = node.name.as_untrusted_str().to_string();
        geometry.push(GeoEntry {
            id: node.id.0,
            role: role.clone(),
            name: name.clone(),
            x: node.bounds.x,
            y: node.bounds.y,
            width: node.bounds.width,
            height: node.bounds.height,
        });
        // Actionability rides in the snapshot gate (PR4):
        // a regression that makes an occluded target
        // actionable (or vice versa) must fail golden, not
        // just change geometry. `occluded_by` is an id
        // only, matching the IPC contract.
        lines.push(format!(
            "{} {} {:?} {:.1},{:.1} {:.1}x{:.1} actionable={} occluded_by={}",
            node.id.0,
            role,
            name,
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
            node.actionable,
            node.occluded_by
                .map(|id| format!("#{}", id.0))
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    let display_list = build_display_list(&tree, viewport, (0.0, 0.0));
    let mut backend = CpuRasterBackend::new().expect("pinned font loads");
    let frame = backend
        .rasterize(
            &display_list,
            RasterTarget {
                width: viewport_width,
                height: viewport_height,
                scale: 1.0,
            },
        )
        .expect("fixture rasterizes within caps");
    let png = encode_png(&frame).expect("fixture PNG encodes");
    RenderedFixture {
        png,
        frame,
        snapshot,
        snapshot_text: lines.join("\n"),
        geometry,
        diagnostics,
        display_list,
    }
}

impl RenderedFixture {
    pub fn baseline(&self, fixture: &str, viewport_width: u32, viewport_height: u32) -> Baseline {
        Baseline {
            fixture: fixture.to_string(),
            viewport_width,
            viewport_height,
            png_sha256: sha256_hex(&self.png),
            rgba_sha256: self.frame.sha256_hex(),
            geometry_drift_px: 0.0,
            raster_exact: true,
            geometry: self.geometry.clone(),
            snapshot: self.snapshot_text.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffVerdict {
    Pass,
    Regression,
    UnexpectedImprovement,
}

#[derive(Debug, Clone)]
pub struct GateReport {
    pub profile_ok: bool,
    pub geometry_verdict: DiffVerdict,
    pub worst_geometry_drift_px: f32,
    pub raster_verdict: DiffVerdict,
    pub snapshot_ok: bool,
    pub blank: bool,
    pub notes: Vec<String>,
}

impl GateReport {
    pub fn passed(&self) -> bool {
        self.profile_ok
            && self.geometry_verdict == DiffVerdict::Pass
            && self.raster_verdict == DiffVerdict::Pass
            && self.snapshot_ok
            && !self.blank
    }
}

/// Worst per-side drift between actual and baseline
/// geometry, matched by node id. Missing/extra nodes are
/// infinite drift (a structural regression).
pub fn worst_geometry_drift(actual: &[GeoEntry], baseline: &[GeoEntry]) -> f32 {
    if actual.len() != baseline.len() {
        return f32::INFINITY;
    }
    let mut worst = 0.0f32;
    for (a, b) in actual.iter().zip(baseline.iter()) {
        if a.id != b.id || a.role != b.role || a.name != b.name {
            return f32::INFINITY;
        }
        for (x, y) in [
            (a.x, b.x),
            (a.y, b.y),
            (a.width, b.width),
            (a.height, b.height),
        ] {
            worst = worst.max((x - y).abs());
        }
    }
    worst
}

/// Snapshot lines are `id role "name" x,y wxh`; identity
/// drops the two trailing bounds tokens.
fn snapshot_identity(text: &str) -> Vec<&str> {
    text.lines()
        .map(|line| {
            let mut end = line.len();
            for _ in 0..2 {
                end = line[..end].rfind(' ').unwrap_or(0);
            }
            &line[..end]
        })
        .collect()
}

pub fn evaluate(actual: &RenderedFixture, baseline: &Baseline) -> GateReport {
    let mut notes = Vec::new();
    let profile_ok = actual.diagnostics.is_empty();
    if !profile_ok {
        notes.push(format!(
            "profile gate: unexpected CSS diagnostics {:?}",
            actual.diagnostics
        ));
    }

    let drift = worst_geometry_drift(&actual.geometry, &baseline.geometry);
    let geometry_verdict = if drift > GEOMETRY_TOLERANCE_PX {
        notes.push(format!(
            "geometry gate: drift {drift:.2}px exceeds {GEOMETRY_TOLERANCE_PX}px tolerance"
        ));
        DiffVerdict::Regression
    } else if drift + 0.01 < baseline.geometry_drift_px {
        notes.push(format!(
            "geometry gate: drift {drift:.2}px is better than recorded baseline drift {:.2}px; promote the baseline explicitly (UPDATE_GOLDEN=1) after review",
            baseline.geometry_drift_px
        ));
        DiffVerdict::UnexpectedImprovement
    } else {
        DiffVerdict::Pass
    };

    let png_sha = sha256_hex(&actual.png);
    let raster_exact_actual =
        png_sha == baseline.png_sha256 && actual.frame.sha256_hex() == baseline.rgba_sha256;
    let raster_verdict = if baseline.raster_exact && !raster_exact_actual {
        notes.push(format!(
            "raster gate: PNG sha {png_sha} != baseline {}",
            baseline.png_sha256
        ));
        DiffVerdict::Regression
    } else if !baseline.raster_exact && raster_exact_actual {
        notes.push(
            "raster gate: frame now matches the golden exactly but the baseline records an accepted difference; promote the baseline explicitly (UPDATE_GOLDEN=1) after review"
                .to_string(),
        );
        DiffVerdict::UnexpectedImprovement
    } else {
        DiffVerdict::Pass
    };

    // Semantic identity (id/role/name) is compared exactly;
    // bounds are the geometry gate's job (4px tolerance), so
    // a within-tolerance geometry change must not fail here.
    let snapshot_ok =
        snapshot_identity(&actual.snapshot_text) == snapshot_identity(&baseline.snapshot);
    if !snapshot_ok {
        notes.push("snapshot gate: semantic identity differs from baseline".to_string());
    }
    let blank = actual.frame.is_blank();
    if blank {
        notes.push("raster gate: frame is blank".to_string());
    }

    GateReport {
        profile_ok,
        geometry_verdict,
        worst_geometry_drift_px: drift,
        raster_verdict,
        snapshot_ok,
        blank,
        notes,
    }
}

// The Chromium differential oracle lives in
// [`oracle`]: a structural layout-box comparison
// (ADR-0071), not the screenshot-nonblank check this
// module used to run. `png_is_nonblank` below remains
// as its pixel sanity signal.

/// Decode a PNG and report whether any pixel differs from
/// the first. Stride comes from the decoded color type —
/// Chromium screenshots may be RGB (3 bytes/px) or RGBA
/// (4 bytes/px); assuming 4 misaligns RGB rows and can
/// report a blank RGB frame as non-blank (or vice versa).
/// Alpha-only differences do not count as content.
pub fn png_is_nonblank(bytes: &[u8]) -> Result<bool, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("oracle PNG decode failed: {err}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|err| format!("oracle PNG frame failed: {err}"))?;
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => {
            return Err("oracle PNG decode failed: indexed color not expanded".to_string())
        }
    };
    // Compare color channels only (drop trailing alpha).
    let color_channels = if channels == 2 || channels == 4 {
        channels - 1
    } else {
        channels
    };
    let px = &buf[..info.buffer_size()];
    let first = px.get(..color_channels).unwrap_or(&[]);
    Ok(px
        .chunks_exact(channels)
        .any(|p| &p[..color_channels] != first))
}

#[cfg(test)]
mod oracle_png_tests {
    use super::png_is_nonblank;

    fn encode(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn oracle_png_rgb_solid_color_reports_blank() {
        // 2x2 solid red RGB: with the old chunks_exact(4)
        // stride the 3-byte pixels misalign into varying
        // 4-byte groups, so this fails on the old code and
        // passes only with color-type-aware stride.
        let data: Vec<u8> = [255, 0, 0].repeat(4);
        let png = encode(2, 2, png::ColorType::Rgb, &data);
        assert_eq!(png_is_nonblank(&png), Ok(false));
    }

    #[test]
    fn oracle_png_rgb_one_dark_pixel_reports_nonblank() {
        let mut data = [255u8; 12];
        data[9..12].copy_from_slice(&[0, 0, 0]);
        let png = encode(2, 2, png::ColorType::Rgb, &data);
        assert_eq!(png_is_nonblank(&png), Ok(true));
    }

    #[test]
    fn oracle_png_rgba_alpha_only_difference_reports_blank() {
        let data = [255, 255, 255, 255, 255, 255, 255, 0];
        let png = encode(2, 1, png::ColorType::Rgba, &data);
        assert_eq!(png_is_nonblank(&png), Ok(false));
    }

    #[test]
    fn oracle_png_grayscale_dark_pixel_reports_nonblank() {
        let png = encode(2, 1, png::ColorType::Grayscale, &[255, 0]);
        assert_eq!(png_is_nonblank(&png), Ok(true));
    }

    #[test]
    fn oracle_png_garbage_bytes_reports_error() {
        assert!(png_is_nonblank(b"not a png").is_err());
    }
}
