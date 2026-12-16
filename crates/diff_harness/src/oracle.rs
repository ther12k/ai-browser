//! Structural layout-box + semantic oracle vs Chromium
//! (ADR-0071, ADR-0116).
//!
//! Golden baselines only prove we did not drift from
//! ourselves. This oracle proves geometry against a real
//! engine: fixture elements carry `data-oracle="<id>"`,
//! our layout dump and a Chromium `getBoundingClientRect`
//! probe are matched by that id, and every side
//! (`x`/`y`/`width`/`height`, border box, document space,
//! scroll 0) must agree within [`ORACLE_THRESHOLD_PX`].
//!
//! The same probe also carries a semantic projection of
//! each marked element (ADR-0116, Refs #154): normalized
//! role class, accessible name, value, and
//! checked/disabled/readonly/interactive state, compared
//! exactly against our layout tree. Name is compared only
//! for nameable role classes or `aria-label` elements
//! (a generic element's name is prohibited in Chromium
//! but is descendant text in our snapshot, so comparing
//! it would gate on taxonomy, not behavior); password
//! values are compared by presence only and never leave
//! either engine. Network differential (document
//! navigation request ledgers vs Chromium, ADR-0117)
//! runs alongside this oracle in
//! [`crate::network_oracle`]; full security differential
//! is not claimed here.
//!
//! Fail-closed rules, no silent fallback:
//! - Chromium missing + `AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1`
//!   (CI) is an error; without the env var the run is an
//!   explicit `SKIPPED` with `oracle: "skipped"` in the
//!   scorecard, never a quiet pass.
//! - A present-but-failing Chromium, a missing probe
//!   marker, malformed probe JSON, duplicate ids, or an
//!   element present on only one side all fail the gate.
//! - The only tolerance relief is an explicit
//!   [`ORACLE_ALLOWLIST`] entry with a written reason,
//!   printed in the scorecard as `excepted`; a stale
//!   (no longer needed) entry also fails, so the allowlist
//!   cannot quietly rot.
//!
//! Oracle fixtures live in `fixtures/oracle/` as separate
//! determinism-edited copies; the golden fixtures keep
//! their original scenarios and baselines untouched by
//! oracle needs (Dot P2, PR #87 fix loop).
//!
//! The probe script lives only in a temporary copy handed
//! to Chromium; the fixture our engine renders is never
//! modified and never contains the script. Oracle ids are
//! fixture-authored ASCII tokens, sanitized in `layout`
//! before they reach this module, so no page text enters
//! the scorecard or CI log.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use dom_css::Document;
use ipc_proto::types::{Rect, SemanticRole};
use layout::paint_order::sanitize_oracle_id;
use layout::semantic_extractor::SemanticExtractor;
use serde::{Deserialize, Serialize};

/// Per-side bounding-box agreement required vs Chromium.
pub const ORACLE_THRESHOLD_PX: f32 = 2.0;

const PROBE_BEGIN: &str = "__AI_BROWSER_ORACLE_JSON_BEGIN__";
const PROBE_END: &str = "__AI_BROWSER_ORACLE_JSON_END__";
const CHROMIUM_TIMEOUT_SECS: u64 = 30;
const MAX_PROBE_DOM_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;

/// One fixture registered with the structural oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleFixture {
    pub name: &'static str,
    pub viewport_width: u32,
    pub viewport_height: u32,
}

const fn fixture(name: &'static str) -> OracleFixture {
    OracleFixture {
        name,
        viewport_width: 1280,
        viewport_height: 720,
    }
}

/// Fixtures compared against Chromium in CI. Marked
/// geometry is CSS-determined (explicit sizes; text is
/// filler), except `text_kerning` (ADR-0078): shrink-wrap
/// text boxes whose width is the kerned pinned-font
/// measure. Its oracle copy loads that exact font via
/// `@font-face`, so Chromium and our engine measure the
/// same typeface on any runner.
pub const ORACLE_FIXTURES: &[OracleFixture] = &[
    fixture("box_sizing"),
    fixture("box_model"),
    fixture("flex_core"),
    fixture("flex_row"),
    fixture("inline_block"),
    fixture("positioning"),
    fixture("stacking"),
    fixture("overflow_clip"),
    fixture("scroll_container"),
    fixture("centered_card"),
    fixture("form_controls"),
    fixture("box_sizing_minmax"),
    fixture("box_sizing_percent"),
    fixture("box_sizing_flex_basis"),
    fixture("text_kerning"),
    fixture("text_multiline"),
];

/// Golden fixtures deliberately not in the oracle, with
/// the reason written down instead of silently omitted.
pub const ORACLE_EXCLUDED_FIXTURES: &[(&str, &str)] = &[
    (
        "text_wrap",
        "geometry is font-metric dependent (line breaking), not CSS-determined",
    ),
    (
        "hidden_tainted",
        "taint fixture; hidden boxes have no Chromium-comparable geometry",
    ),
    (
        "occlusion",
        "actionability fixture; geometry already covered by positioning/stacking",
    ),
    (
        "media_query",
        "wide variant of the media-query golden; geometry covered by golden gates",
    ),
    (
        "media_query_narrow",
        "480px viewport is below headless Chromium 500px minimum window width (verified CI: 480 request yields 500 viewport, 2x scale ignored); golden + CLI smoke cover it",
    ),
    (
        "example_equivalent",
        "semantic-equivalence fixture, not a layout-geometry case",
    ),
    (
        "form_controls_states",
        "intrinsic form-control sizing (size/cols attrs, button text) is font-metric dependent; form_controls covers CSS-determined geometry",
    ),
    (
        "inline_separator",
        "inline whitespace collapsing; text-metric dependent",
    ),
];

/// One explicit tolerance exception. `max_delta_px` is
/// the largest per-side delta accepted for that element;
/// it must exceed the threshold and carry a reason.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OracleException {
    pub fixture: &'static str,
    pub oracle_id: &'static str,
    pub max_delta_px: f32,
    pub reason: &'static str,
}

/// The complete exception allowlist. Empty is the target,
/// in particular for the box-sizing fixtures: a deviation
/// is fixed or recorded here with its reason, never
/// absorbed by raising the global threshold.
pub const ORACLE_ALLOWLIST: &[OracleException] = &[];

/// One border box in document space, keyed by oracle id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OracleBox {
    pub oracle_id: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Semantic projection of one `data-oracle` element
/// (ADR-0116). `role_class` is the normalized snapshot
/// taxonomy both sides map into (`button`, `textbox`,
/// `password`, `heading2`, `generic`, ...); it is a
/// classification comparison, not a verbatim Chromium
/// accessibility-tree dump. `value` is exact only for
/// textbox/textarea/select; for password it is always
/// empty and `value_present` carries the only compared
/// fact, so a credential value never enters the probe
/// JSON, the scorecard, or a CI log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OracleSemantic {
    pub oracle_id: String,
    pub role_class: String,
    pub name: String,
    pub has_aria_label: bool,
    pub has_aria_labelledby: bool,
    pub value: String,
    pub native_password: bool,
    pub value_present: bool,
    pub checked: Option<bool>,
    pub disabled: bool,
    pub readonly: bool,
    pub interactive: bool,
}

/// One exact semantic disagreement. Enum/bool fields
/// carry both values; name/value fields carry only
/// length + FNV-1a hash, never raw page text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SemanticMismatch {
    pub oracle_id: String,
    pub field: String,
    pub ours: String,
    pub chromium: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorstDelta {
    pub oracle_id: String,
    pub side: String,
    pub ours: f32,
    pub chromium: f32,
    pub delta: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExceptedElement {
    pub oracle_id: String,
    pub max_delta_px: f32,
    pub allowed_delta_px: f32,
    pub reason: String,
}

/// Numeric per-fixture scorecard, printed as one JSON
/// line in the CI log and written to the scorecard
/// artifact. `ssim` is `null`: the structural gate is
/// authoritative and no pixel-similarity score is
/// computed; the screenshot byte count/nonblank flag is
/// the pixel sanity signal that does exist.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FixtureScorecard {
    pub fixture: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub elements: usize,
    pub threshold_px: f32,
    pub max_delta_px: Option<f32>,
    /// Mean absolute delta per box side (x/y/width/
    /// height) over this fixture's elements.
    pub mean_per_side_delta_px: Option<f32>,
    pub worst: Option<WorstDelta>,
    pub excepted: Vec<ExceptedElement>,
    /// Semantic differential (ADR-0116): marked elements
    /// compared and exact mismatches found. A non-zero
    /// mismatch count fails the fixture verdict.
    pub semantic_elements: usize,
    pub semantic_mismatch_count: usize,
    pub semantic_mismatches: Vec<SemanticMismatch>,
    pub pixel_screenshot_bytes: Option<usize>,
    pub pixel_nonblank: Option<bool>,
    /// Pinned @font-face verified loaded in Chromium
    /// (#102); None when fixture declares no @font-face.
    pub font_verified: Option<bool>,
    pub ssim: Option<f32>,
    pub verdict: String,
    pub error: Option<String>,
}

/// Whole-run scorecard summary.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OracleSummary {
    pub oracle: String,
    pub fixture_count: usize,
    pub threshold_px: f32,
    pub worst_case_delta_px: Option<f32>,
    /// Unweighted mean of the per-fixture
    /// `mean_per_side_delta_px` values (each fixture
    /// counts once, regardless of element count) —
    /// not a pooled per-side mean over all elements.
    pub mean_of_fixture_mean_per_side_delta_px: Option<f32>,
    pub excepted_count: usize,
    pub semantic_mismatch_count: usize,
    /// Network differential (ADR-0117): cases run and
    /// cases that did not pass. Zero cases on a skipped
    /// run — the skip verdict covers them, never a
    /// silent network pass.
    pub network_case_count: usize,
    pub network_mismatch_count: usize,
    pub verdict: String,
    pub fixtures: Vec<FixtureScorecard>,
    pub network_cases: Vec<crate::network_oracle::NetworkCaseScorecard>,
}

impl OracleSummary {
    pub fn passed(&self) -> bool {
        self.verdict == "pass"
    }
}

/// Result of an oracle run: either it ran, or it was
/// explicitly skipped because no Chromium binary exists
/// and the oracle was not required.
#[derive(Debug, Clone, PartialEq)]
pub enum OracleOutcome {
    Skipped {
        reason: String,
        summary: OracleSummary,
    },
    Completed {
        summary: OracleSummary,
    },
}

impl OracleOutcome {
    pub fn summary(&self) -> &OracleSummary {
        match self {
            OracleOutcome::Skipped { summary, .. } => summary,
            OracleOutcome::Completed { summary } => summary,
        }
    }
}

fn validate_boxes(boxes: &[OracleBox], side: &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for b in boxes {
        if sanitize_oracle_id(&b.oracle_id).as_deref() != Some(b.oracle_id.as_str()) {
            return Err(format!(
                "{side} oracle id {:?} is not a sanitized id",
                b.oracle_id
            ));
        }
        if !seen.insert(b.oracle_id.clone()) {
            return Err(format!("{side} oracle id {:?} is duplicated", b.oracle_id));
        }
        if ![b.x, b.y, b.width, b.height].iter().all(|v| v.is_finite())
            || b.width < 0.0
            || b.height < 0.0
        {
            return Err(format!(
                "{side} oracle box {:?} has non-finite or negative geometry",
                b.oracle_id
            ));
        }
    }
    Ok(())
}

/// Our structural dump: border boxes of every
/// `data-oracle` element, in document order.
pub fn our_oracle_boxes(
    html: &str,
    viewport_width: u32,
    viewport_height: u32,
) -> Result<Vec<OracleBox>, String> {
    let doc = Document::parse_simple_html("https://fixture.test/", html);
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: viewport_width as f32,
        height: viewport_height as f32,
    };
    let tree = SemanticExtractor::layout_document(&doc, viewport);
    let mut marked: Vec<(usize, OracleBox)> = tree
        .boxes
        .iter()
        .filter_map(|b| {
            b.oracle_id.as_ref().map(|id| {
                (
                    b.doc_order,
                    OracleBox {
                        oracle_id: id.clone(),
                        x: b.border_box.x,
                        y: b.border_box.y,
                        width: b.border_box.width,
                        height: b.border_box.height,
                    },
                )
            })
        })
        .collect();
    marked.sort_by_key(|(doc_order, _)| *doc_order);
    let boxes: Vec<OracleBox> = marked.into_iter().map(|(_, b)| b).collect();
    if boxes.is_empty() {
        return Err("fixture has no data-oracle elements in our layout dump".to_string());
    }
    validate_boxes(&boxes, "ours")?;
    Ok(boxes)
}

fn normalize_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Our snapshot role mapped into the normalized class
/// taxonomy the Chromium probe maps tag/type/role into.
/// `Text`/`GenericInteractive`/`Document`/no role are
/// `generic`: Chromium gives those elements no nameable
/// role either, and the differential gates on behavior
/// classes, not on our internal text-node taxonomy.
fn role_class(role: Option<SemanticRole>) -> String {
    match role {
        Some(SemanticRole::Button) => "button".to_string(),
        Some(SemanticRole::Link) => "link".to_string(),
        Some(SemanticRole::TextInput { is_password: true }) => "password".to_string(),
        Some(SemanticRole::TextInput { is_password: false }) => "textbox".to_string(),
        Some(SemanticRole::TextArea) => "textarea".to_string(),
        Some(SemanticRole::Checkbox) => "checkbox".to_string(),
        Some(SemanticRole::Radio) => "radio".to_string(),
        Some(SemanticRole::Select) => "select".to_string(),
        Some(SemanticRole::Heading { level }) => format!("heading{level}"),
        Some(SemanticRole::Navigation) => "navigation".to_string(),
        Some(SemanticRole::Dialog) => "dialog".to_string(),
        Some(SemanticRole::Image) => "image".to_string(),
        Some(SemanticRole::Canvas) => "canvas".to_string(),
        Some(SemanticRole::Document | SemanticRole::Text | SemanticRole::GenericInteractive)
        | None => "generic".to_string(),
    }
}

/// Our semantic dump: the same layout tree the geometry
/// dump reads, projected per `data-oracle` element.
/// Password values are reduced to presence here, at the
/// source, so the value itself cannot ride into a
/// comparison, scorecard, or log.
pub fn our_oracle_semantics(
    html: &str,
    viewport_width: u32,
    viewport_height: u32,
) -> Result<Vec<OracleSemantic>, String> {
    let doc = Document::parse_simple_html("https://fixture.test/", html);
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: viewport_width as f32,
        height: viewport_height as f32,
    };
    let tree = SemanticExtractor::layout_document(&doc, viewport);
    let mut marked: Vec<(usize, OracleSemantic)> = tree
        .boxes
        .iter()
        .filter_map(|b| {
            b.oracle_id.as_ref().map(|id| {
                let class = role_class(b.role);
                let raw_value = b.raw_value.clone().unwrap_or_default();
                // Credential suppression keys on the native
                // control type, not the projected role: an
                // explicit role must not reclassify a password
                // input into a value-carrying class.
                let native_password = b.dom_node_id.is_some_and(|id| {
                    doc.tag_name(id)
                        .is_some_and(|t| t.eq_ignore_ascii_case("input"))
                        && doc
                            .get_attribute(id, "type")
                            .is_some_and(|t| t.eq_ignore_ascii_case("password"))
                });
                let (value, value_present) = if native_password {
                    (String::new(), !raw_value.is_empty())
                } else {
                    match class.as_str() {
                        "password" => (String::new(), !raw_value.is_empty()),
                        "textbox" | "textarea" | "select" => {
                            let present = !raw_value.is_empty();
                            (raw_value, present)
                        }
                        _ => (String::new(), false),
                    }
                };
                (
                    b.doc_order,
                    OracleSemantic {
                        oracle_id: id.clone(),
                        role_class: class,
                        name: normalize_ws(&b.raw_name),
                        has_aria_label: b.dom_node_id.is_some_and(|id| {
                            doc.get_attribute(id, "aria-label")
                                .is_some_and(|v| !normalize_ws(&v).is_empty())
                        }),
                        has_aria_labelledby: b.dom_node_id.is_some_and(|id| {
                            doc.get_attribute(id, "aria-labelledby")
                                .is_some_and(|v| !normalize_ws(&v).is_empty())
                        }),
                        value,
                        native_password,
                        value_present,
                        checked: b.checked,
                        disabled: b.disabled,
                        readonly: b.readonly,
                        interactive: b.interactive,
                    },
                )
            })
        })
        .collect();
    marked.sort_by_key(|(doc_order, _)| *doc_order);
    let semantics: Vec<OracleSemantic> = marked.into_iter().map(|(_, s)| s).collect();
    if semantics.is_empty() {
        return Err("fixture has no data-oracle elements in our semantic dump".to_string());
    }
    validate_semantics(&semantics, "ours")?;
    Ok(semantics)
}

fn validate_semantics(semantics: &[OracleSemantic], side: &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for s in semantics {
        if sanitize_oracle_id(&s.oracle_id).as_deref() != Some(s.oracle_id.as_str()) {
            return Err(format!(
                "{side} oracle id {:?} is not a sanitized id",
                s.oracle_id
            ));
        }
        if !seen.insert(s.oracle_id.clone()) {
            return Err(format!("{side} oracle id {:?} is duplicated", s.oracle_id));
        }
        if s.role_class.is_empty()
            || !s
                .role_class
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "{side} oracle element {:?} has an invalid role class",
                s.oracle_id
            ));
        }
        // A password value must never be present in a
        // semantic projection, from either engine.
        if (s.native_password || s.role_class == "password") && !s.value.is_empty() {
            return Err(format!(
                "{side} oracle element {:?} carries a password value",
                s.oracle_id
            ));
        }
    }
    Ok(())
}

/// Short fingerprint for name/value mismatch
/// diagnostics: length + FNV-1a hash, so a failing
/// gate is debuggable without raw page text. This is
/// not a confidentiality boundary for low-entropy
/// text; diagnostics stay synthetic-fixture-only.
fn text_fingerprint(raw: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in raw.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("len={} fnv1a={hash:016x}", raw.chars().count())
}

/// Exact semantic comparison for one fixture. Set
/// mismatch is an error; field disagreement is a
/// mismatch entry (the caller fails the verdict).
/// Name is compared only for nameable classes or
/// `aria-label` elements; value exactly for
/// textbox/textarea/select and by presence for password.
pub fn compare_semantics(
    spec: &OracleFixture,
    ours: &[OracleSemantic],
    chromium: &[OracleSemantic],
) -> Result<Vec<SemanticMismatch>, String> {
    validate_semantics(ours, "ours")?;
    validate_semantics(chromium, "chromium")?;
    if ours.is_empty() {
        return Err(format!(
            "{}: no data-oracle elements to compare semantically",
            spec.name
        ));
    }
    let chromium_by_id: BTreeMap<&str, &OracleSemantic> =
        chromium.iter().map(|s| (s.oracle_id.as_str(), s)).collect();
    let our_ids: BTreeSet<&str> = ours.iter().map(|s| s.oracle_id.as_str()).collect();
    for s in ours {
        if !chromium_by_id.contains_key(s.oracle_id.as_str()) {
            return Err(format!(
                "{}: element {:?} missing from chromium semantic dump",
                spec.name, s.oracle_id
            ));
        }
    }
    for s in chromium {
        if !our_ids.contains(s.oracle_id.as_str()) {
            return Err(format!(
                "{}: element {:?} missing from our semantic dump",
                spec.name, s.oracle_id
            ));
        }
    }

    let mut mismatches = Vec::new();
    let mut push = |id: &str, field: &str, ours: String, chromium: String| {
        mismatches.push(SemanticMismatch {
            oracle_id: id.to_string(),
            field: field.to_string(),
            ours,
            chromium,
        });
    };
    for s in ours {
        let c = chromium_by_id[s.oracle_id.as_str()];
        if s.role_class != c.role_class {
            // Known classes verbatim; an unknown explicit
            // role token is page text, so fingerprint it.
            let known = |class: &str| {
                matches!(
                    class,
                    "button"
                        | "link"
                        | "textbox"
                        | "password"
                        | "checkbox"
                        | "radio"
                        | "select"
                        | "textarea"
                        | "heading1"
                        | "heading2"
                        | "heading3"
                        | "heading4"
                        | "heading5"
                        | "heading6"
                        | "navigation"
                        | "dialog"
                        | "image"
                        | "canvas"
                        | "generic"
                )
            };
            let show = |class: &str| {
                if known(class) {
                    class.to_string()
                } else {
                    text_fingerprint(class)
                }
            };
            push(
                &s.oracle_id,
                "role_class",
                show(&s.role_class),
                show(&c.role_class),
            );
        }
        let nameable = s.role_class != "generic"
            || c.role_class != "generic"
            || s.has_aria_label
            || c.has_aria_label
            || s.has_aria_labelledby
            || c.has_aria_labelledby;
        if s.has_aria_label != c.has_aria_label {
            push(
                &s.oracle_id,
                "has_aria_label",
                s.has_aria_label.to_string(),
                c.has_aria_label.to_string(),
            );
        }
        if s.has_aria_labelledby != c.has_aria_labelledby {
            push(
                &s.oracle_id,
                "has_aria_labelledby",
                s.has_aria_labelledby.to_string(),
                c.has_aria_labelledby.to_string(),
            );
        }
        if nameable && s.name != c.name {
            push(
                &s.oracle_id,
                "name",
                text_fingerprint(&s.name),
                text_fingerprint(&c.name),
            );
        }
        let value_class = |class: &str| matches!(class, "textbox" | "textarea" | "select");
        if (value_class(&s.role_class) || value_class(&c.role_class)) && s.value != c.value {
            push(
                &s.oracle_id,
                "value",
                text_fingerprint(&s.value),
                text_fingerprint(&c.value),
            );
        }
        if (value_class(&s.role_class)
            || value_class(&c.role_class)
            || s.native_password
            || c.native_password
            || s.role_class == "password"
            || c.role_class == "password")
            && s.value_present != c.value_present
        {
            push(
                &s.oracle_id,
                "value_present",
                s.value_present.to_string(),
                c.value_present.to_string(),
            );
        }
        if s.native_password != c.native_password {
            push(
                &s.oracle_id,
                "native_password",
                s.native_password.to_string(),
                c.native_password.to_string(),
            );
        }
        if s.checked != c.checked {
            push(
                &s.oracle_id,
                "checked",
                format!("{:?}", s.checked),
                format!("{:?}", c.checked),
            );
        }
        if s.disabled != c.disabled {
            push(
                &s.oracle_id,
                "disabled",
                s.disabled.to_string(),
                c.disabled.to_string(),
            );
        }
        if s.readonly != c.readonly {
            push(
                &s.oracle_id,
                "readonly",
                s.readonly.to_string(),
                c.readonly.to_string(),
            );
        }
        if s.interactive != c.interactive {
            push(
                &s.oracle_id,
                "interactive",
                s.interactive.to_string(),
                c.interactive.to_string(),
            );
        }
    }
    Ok(mismatches)
}

/// Probe script injected into the temporary Chromium copy
/// only. It measures first, then appends the JSON block,
/// so the probe element itself cannot shift geometry.
/// The markers are assembled from fragments in JS: the
/// script source itself is serialized by `--dump-dom`,
/// so a literal marker in the source would appear twice
/// and trip the parser's exactly-one check.
pub fn inject_probe(html: &str) -> String {
    inject_probe_with_base(html, None)
}

/// As [`inject_probe`], plus a `<base href>` so relative
/// URLs in the fixture (the `text_kerning` `@font-face`
/// pinned font, ADR-0078) still resolve from the
/// temporary probe copy's directory. The probe measures
/// after `document.fonts.ready`: measuring before the
/// webfont loads would record fallback-font geometry.
pub fn inject_probe_with_base(html: &str, base_href: Option<&str>) -> String {
    // Verified-font probe (#102): `document.fonts.ready`
    // alone resolves even when the @font-face src 404s and
    // Chromium silently falls back to a host font, which
    // would fake-pass the <=2px gate that keeps Parley
    // deferred. So explicitly load the pinned family and
    // require a non-empty, all-`loaded` FontFace list plus
    // `fonts.check`; any failure reports
    // `font_verified:false` and Rust fail-closes for
    // fixtures declaring @font-face.
    // Semantic projection (ADR-0116): role class, name,
    // value, and state per marked element, mapped into
    // the same normalized taxonomy as our dump. Password
    // values are reduced to presence in the page, before
    // serialization, so the value never enters the
    // semantic probe JSON, scorecard, or log. (The
    // fixture's own value attribute still appears in
    // Chromium's serialized DOM transport; suppression
    // protects the projection, not that transport.)
    let script =
        "<script>(function(){function norm(s){return (s||'').split(/\\s+/).filter(function(p){return p;}).join(' ');}\
         function roleClass(el){var role=el.getAttribute('role');\
         if(role){var t=norm(role).split(' ')[0].toLowerCase();if(t){return t;}}\
         var tag=el.tagName.toLowerCase();\
         if(tag==='button'){return 'button';}\
         if(tag==='a'){return el.hasAttribute('href')?'link':'generic';}\
         if(tag==='input'){var ty=(el.getAttribute('type')||'text').toLowerCase();\
         if(ty==='password'){return 'password';}\
         if(ty==='checkbox'){return 'checkbox';}\
         if(ty==='radio'){return 'radio';}\
         if(ty==='submit'||ty==='button'||ty==='reset'||ty==='image'){return 'button';}\
         if(ty==='hidden'){return 'generic';}\
         return 'textbox';}\
         if(tag==='textarea'){return 'textarea';}\
         if(tag==='select'){return 'select';}\
         if(tag==='dialog'){return 'dialog';}\
         if(tag==='nav'){return 'navigation';}\
         if(tag==='img'){return 'image';}\
         if(tag==='canvas'){return 'canvas';}\
         if(/^h[1-6]$/.test(tag)){return 'heading'+tag.charAt(1);}\
         return 'generic';}\
         function accName(el){var lb=el.getAttribute('aria-labelledby');\
         if(lb){var parts=[];var ids=lb.split(/\\s+/);\
         for(var i=0;i<ids.length&&i<16;i++){var t=document.getElementById(ids[i]);\
         if(t&&t!==el){var tx=norm(t.getAttribute('aria-label'))||norm(t.textContent);\
         if(tx){parts.push(tx);}}}\
         if(parts.length){return parts.join(' ');}}\
         var al=norm(el.getAttribute('aria-label'));if(al){return al;}\
         if(el.labels&&el.labels.length){var lp=[];\
         for(var j=0;j<el.labels.length;j++){var lt=norm(el.labels[j].textContent);\
         if(lt){lp.push(lt);}}\
         if(lp.length){return lp.join(' ');}}\
         var tag=el.tagName.toLowerCase();\
         var ty=(el.getAttribute('type')||'').toLowerCase();\
         if(tag==='img'||(tag==='input'&&ty==='image')){var alt=norm(el.getAttribute('alt'));\
         if(alt){return alt;}}\
         if(tag==='input'&&(ty==='submit'||ty==='reset'||ty==='button')){\
         var v=norm(el.getAttribute('value'));if(v){return v;}}\
         if(tag!=='input'&&tag!=='select'&&tag!=='textarea'){return norm(el.textContent);}\
         return '';}\
         function measure(verified){var boxes=[];var els=document.querySelectorAll('[data-oracle]');\
         for(var i=0;i<els.length;i++){var el=els[i];var r=el.getBoundingClientRect();\
         var rc=roleClass(el);var val='';var present=false;\
         var nativePw=el.tagName==='INPUT'&&(el.getAttribute('type')||'').toLowerCase()==='password';\
         if(nativePw||rc==='password'){present=!!el.value;}\
         else if(rc==='textbox'||rc==='textarea'||rc==='select'){val=el.value||'';present=!!val;}\
         boxes.push({oracle_id:el.getAttribute('data-oracle'),\
         x:r.left+window.scrollX,y:r.top+window.scrollY,width:r.width,height:r.height,\
         offset_width:el.offsetWidth,offset_height:el.offsetHeight,\
         role_class:rc,name:accName(el),has_aria_label:!!norm(el.getAttribute('aria-label')),has_aria_labelledby:!!norm(el.getAttribute('aria-labelledby')),\
         value:val,native_password:nativePw,value_present:present,\
         checked:(rc==='checkbox'||rc==='radio')?(el.getAttribute('aria-checked')!==null?el.getAttribute('aria-checked')==='true':!!el.checked):null,\
         disabled:!!el.disabled||(el.matches&&el.matches(':disabled'))||el.getAttribute('aria-disabled')==='true',readonly:!!el.readOnly||el.getAttribute('aria-readonly')==='true',\
         interactive:['button','link','textbox','password','checkbox','radio','select','textarea'].indexOf(rc)>=0});}\
         var out={viewport_width:window.innerWidth,viewport_height:window.innerHeight,font_verified:verified,boxes:boxes};\
         var pre=document.createElement('pre');\
         pre.textContent='__AI_BROWSER_ORACLE_JSON_'+'BEGIN__'+JSON.stringify(out)\
         +'__AI_BROWSER_ORACLE_JSON_'+'END__';\
         document.body.appendChild(pre);}\
         if(document.fonts&&document.fonts.load){\
         document.fonts.load('16px \"DejaVu Sans\"','AVATAR Wave').then(function(faces){\
         var ok=faces.length>0&&faces.every(function(f){return f.status==='loaded';})\
         &&document.fonts.check('16px \"DejaVu Sans\"');\
         return document.fonts.ready.then(function(){measure(ok);});\
         }).catch(function(){measure(false);});}\
         else{measure(false);}})();</script>"
            .to_string();
    let with_script = match html.rfind("</body>") {
        Some(idx) => format!("{}{}{}", &html[..idx], script, &html[idx..]),
        None => format!("{html}{script}"),
    };
    match base_href {
        Some(base) => {
            let tag = format!("<base href=\"{base}\">");
            match with_script.find("<head>") {
                Some(idx) => {
                    let at = idx + "<head>".len();
                    format!("{}{}{}", &with_script[..at], tag, &with_script[at..])
                }
                None => format!("{tag}{with_script}"),
            }
        }
        None => with_script,
    }
}

/// One Chromium probe dump: the actual layout viewport
/// (which `--window-size` does not guarantee under
/// `--headless=new`, where the window includes browser
/// UI) plus the marked border boxes.
#[derive(Debug, Clone, PartialEq)]
pub struct ChromiumDump {
    pub viewport_width: u32,
    pub viewport_height: u32,
    /// Pinned @font-face actually loaded (see probe).
    pub font_verified: bool,
    pub boxes: Vec<OracleBox>,
    pub semantics: Vec<OracleSemantic>,
}

#[derive(Debug, Deserialize)]
struct ChromiumProbe {
    viewport_width: u32,
    viewport_height: u32,
    #[serde(default)]
    font_verified: bool,
    boxes: Vec<ChromiumBox>,
}

#[derive(Debug, Deserialize)]
struct ChromiumBox {
    oracle_id: String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    offset_width: f32,
    offset_height: f32,
    // Semantic projection (ADR-0116): required fields,
    // so a probe that stops reporting semantics is a
    // malformed-probe error, never a silent geometry-only
    // pass.
    role_class: String,
    name: String,
    has_aria_label: bool,
    has_aria_labelledby: bool,
    value: String,
    native_password: bool,
    value_present: bool,
    #[serde(deserialize_with = "de_required_checked")]
    checked: Option<bool>,
    disabled: bool,
    readonly: bool,
    interactive: bool,
}

/// `checked` is required-but-nullable: serde would
/// otherwise treat a missing Option field as None,
/// indistinguishable from an explicit null report.
fn de_required_checked<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<bool>::deserialize(deserializer)
}

/// Parse the probe JSON block out of `--dump-dom` output.
/// Missing/duplicated markers, malformed JSON, duplicate
/// or unsanitized ids, and offset/rect disagreement are
/// all errors, never an empty pass.
pub fn parse_chromium_probe(dom: &str) -> Result<ChromiumDump, String> {
    if dom.matches(PROBE_BEGIN).count() != 1 || dom.matches(PROBE_END).count() != 1 {
        return Err("chromium oracle probe markers missing or duplicated in dump-dom".to_string());
    }
    let start = dom.find(PROBE_BEGIN).unwrap() + PROBE_BEGIN.len();
    let end = dom.find(PROBE_END).unwrap();
    if end < start {
        return Err("chromium oracle probe markers out of order".to_string());
    }
    let probe: ChromiumProbe = serde_json::from_str(&dom[start..end])
        .map_err(|err| format!("chromium oracle probe JSON malformed: {err}"))?;
    if probe.viewport_width == 0 || probe.viewport_height == 0 {
        return Err("chromium oracle probe reported a zero viewport".to_string());
    }
    if probe.boxes.is_empty() {
        return Err("chromium oracle probe reported no data-oracle elements".to_string());
    }
    let mut boxes = Vec::with_capacity(probe.boxes.len());
    let mut semantics = Vec::with_capacity(probe.boxes.len());
    for b in probe.boxes {
        // offsetWidth/Height are the rounded border box;
        // disagreement beyond rounding means transforms or
        // a probe/layout mismatch we must not paper over.
        if (b.offset_width - b.width).abs() > 1.0 || (b.offset_height - b.height).abs() > 1.0 {
            return Err(format!(
                "chromium oracle box {:?} offset {}x{} disagrees with rect {}x{}",
                b.oracle_id, b.offset_width, b.offset_height, b.width, b.height
            ));
        }
        semantics.push(OracleSemantic {
            oracle_id: b.oracle_id.clone(),
            role_class: b.role_class,
            name: normalize_ws(&b.name),
            has_aria_label: b.has_aria_label,
            has_aria_labelledby: b.has_aria_labelledby,
            value: b.value,
            native_password: b.native_password,
            value_present: b.value_present,
            checked: b.checked,
            disabled: b.disabled,
            readonly: b.readonly,
            interactive: b.interactive,
        });
        boxes.push(OracleBox {
            oracle_id: b.oracle_id,
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        });
    }
    validate_boxes(&boxes, "chromium")?;
    validate_semantics(&semantics, "chromium")?;
    Ok(ChromiumDump {
        viewport_width: probe.viewport_width,
        viewport_height: probe.viewport_height,
        font_verified: probe.font_verified,
        boxes,
        semantics,
    })
}

/// Fail-closed pinned-font gate (#102): a fixture that
/// declares `@font-face` must prove Chromium loaded it;
/// fallback-font geometry is an oracle error, never a
/// pass. Fixtures without @font-face are unaffected.
pub fn require_verified_font(html: &str, dump: &ChromiumDump) -> Result<(), String> {
    if html.contains("@font-face") && !dump.font_verified {
        return Err(
            "pinned @font-face font not verified loaded in Chromium (fallback geometry rejected)"
                .to_string(),
        );
    }
    Ok(())
}

/// Compare our dump against Chromium's for one fixture.
/// Set mismatch (element on one side only) is an error;
/// a delta over threshold is a `fail` verdict unless an
/// explicit allowlist entry covers that exact element.
pub fn compare_fixture(
    spec: &OracleFixture,
    ours: &[OracleBox],
    chromium: &[OracleBox],
    allowlist: &[OracleException],
) -> Result<FixtureScorecard, String> {
    validate_boxes(ours, "ours")?;
    validate_boxes(chromium, "chromium")?;
    if ours.is_empty() {
        return Err(format!("{}: no data-oracle elements to compare", spec.name));
    }
    let chromium_by_id: BTreeMap<&str, &OracleBox> =
        chromium.iter().map(|b| (b.oracle_id.as_str(), b)).collect();
    let our_ids: BTreeSet<&str> = ours.iter().map(|b| b.oracle_id.as_str()).collect();
    for b in ours {
        if !chromium_by_id.contains_key(b.oracle_id.as_str()) {
            return Err(format!(
                "{}: element {:?} missing from chromium dump",
                spec.name, b.oracle_id
            ));
        }
    }
    for b in chromium {
        if !our_ids.contains(b.oracle_id.as_str()) {
            return Err(format!(
                "{}: element {:?} missing from our dump",
                spec.name, b.oracle_id
            ));
        }
    }

    // Allowlist hygiene for this fixture: known element,
    // no duplicates, real reason, relief above threshold.
    let mut exceptions: BTreeMap<&str, &OracleException> = BTreeMap::new();
    for entry in allowlist.iter().filter(|e| e.fixture == spec.name) {
        if entry.reason.trim().is_empty() {
            return Err(format!(
                "{}: allowlist entry for {:?} has no reason",
                spec.name, entry.oracle_id
            ));
        }
        if !entry.max_delta_px.is_finite() || entry.max_delta_px <= ORACLE_THRESHOLD_PX {
            return Err(format!(
                "{}: allowlist entry for {:?} must allow more than the {}px threshold",
                spec.name, entry.oracle_id, ORACLE_THRESHOLD_PX
            ));
        }
        if !our_ids.contains(entry.oracle_id) {
            return Err(format!(
                "{}: allowlist entry names unknown element {:?}",
                spec.name, entry.oracle_id
            ));
        }
        if exceptions.insert(entry.oracle_id, entry).is_some() {
            return Err(format!(
                "{}: duplicate allowlist entry for {:?}",
                spec.name, entry.oracle_id
            ));
        }
    }

    let sides = ["x", "y", "width", "height"];
    let mut max_delta = 0.0f32;
    let mut delta_sum = 0.0f32;
    let mut worst: Option<WorstDelta> = None;
    let mut element_max: BTreeMap<&str, f32> = BTreeMap::new();
    for b in ours {
        let c = chromium_by_id[b.oracle_id.as_str()];
        let pairs = [
            (b.x, c.x),
            (b.y, c.y),
            (b.width, c.width),
            (b.height, c.height),
        ];
        let mut own_max = 0.0f32;
        for (side, (our_value, chromium_value)) in sides.iter().zip(pairs) {
            let delta = (our_value - chromium_value).abs();
            delta_sum += delta;
            own_max = own_max.max(delta);
            if delta > max_delta || worst.is_none() {
                max_delta = delta;
                worst = Some(WorstDelta {
                    oracle_id: b.oracle_id.clone(),
                    side: side.to_string(),
                    ours: our_value,
                    chromium: chromium_value,
                    delta,
                });
            }
        }
        element_max.insert(b.oracle_id.as_str(), own_max);
    }

    let mut excepted = Vec::new();
    let mut failed = false;
    for b in ours {
        let own_max = element_max[b.oracle_id.as_str()];
        match exceptions.get(b.oracle_id.as_str()) {
            Some(entry) => {
                if own_max <= ORACLE_THRESHOLD_PX {
                    return Err(format!(
                        "{}: allowlist entry for {:?} is stale (delta {own_max:.2}px within threshold); remove it",
                        spec.name, b.oracle_id
                    ));
                }
                excepted.push(ExceptedElement {
                    oracle_id: b.oracle_id.clone(),
                    max_delta_px: own_max,
                    allowed_delta_px: entry.max_delta_px,
                    reason: entry.reason.to_string(),
                });
                if own_max > entry.max_delta_px {
                    failed = true;
                }
            }
            None => {
                if own_max > ORACLE_THRESHOLD_PX {
                    failed = true;
                }
            }
        }
    }

    Ok(FixtureScorecard {
        fixture: spec.name.to_string(),
        viewport_width: spec.viewport_width,
        viewport_height: spec.viewport_height,
        elements: ours.len(),
        threshold_px: ORACLE_THRESHOLD_PX,
        max_delta_px: Some(max_delta),
        mean_per_side_delta_px: Some(delta_sum / (4 * ours.len()) as f32),
        worst,
        excepted,
        semantic_elements: 0,
        semantic_mismatch_count: 0,
        semantic_mismatches: Vec::new(),
        pixel_screenshot_bytes: None,
        pixel_nonblank: None,
        font_verified: None,
        ssim: None,
        verdict: if failed { "fail" } else { "pass" }.to_string(),
        error: None,
    })
}

fn error_scorecard(spec: &OracleFixture, elements: usize, error: String) -> FixtureScorecard {
    FixtureScorecard {
        fixture: spec.name.to_string(),
        viewport_width: spec.viewport_width,
        viewport_height: spec.viewport_height,
        elements,
        threshold_px: ORACLE_THRESHOLD_PX,
        max_delta_px: None,
        mean_per_side_delta_px: None,
        worst: None,
        excepted: Vec::new(),
        semantic_elements: 0,
        semantic_mismatch_count: 0,
        semantic_mismatches: Vec::new(),
        pixel_screenshot_bytes: None,
        pixel_nonblank: None,
        font_verified: None,
        ssim: None,
        verdict: "error".to_string(),
        error: Some(error),
    }
}

fn summarize(
    oracle: &str,
    fixture_count: usize,
    fixtures: Vec<FixtureScorecard>,
    network_cases: Vec<crate::network_oracle::NetworkCaseScorecard>,
) -> OracleSummary {
    let worst_case = fixtures
        .iter()
        .filter_map(|f| f.max_delta_px)
        .fold(None::<f32>, |acc, d| Some(acc.map_or(d, |a: f32| a.max(d))));
    let means: Vec<f32> = fixtures
        .iter()
        .filter_map(|f| f.mean_per_side_delta_px)
        .collect();
    let mean = if means.is_empty() {
        None
    } else {
        Some(means.iter().sum::<f32>() / means.len() as f32)
    };
    let excepted_count = fixtures.iter().map(|f| f.excepted.len()).sum();
    let semantic_mismatch_count = fixtures.iter().map(|f| f.semantic_mismatch_count).sum();
    let network_case_count = network_cases.len();
    let network_mismatch_count = network_cases.iter().filter(|c| c.verdict != "pass").count();
    // A completed run must have run exactly the pinned
    // network case set, once each: an empty, shrunk, or
    // duplicated network list outside the skipped path
    // is a fail, never a silent network pass on the
    // survivors.
    let mut network_names: Vec<&str> = network_cases.iter().map(|c| c.case.as_str()).collect();
    network_names.sort_unstable();
    let mut expected_names: Vec<&str> =
        crate::network_oracle::EXPECTED_NETWORK_CASES.to_vec();
    expected_names.sort_unstable();
    let verdict = if oracle == "skipped" {
        "skipped"
    } else if fixtures.iter().all(|f| f.verdict == "pass")
        && !fixtures.is_empty()
        && network_names == expected_names
        && network_mismatch_count == 0
    {
        "pass"
    } else {
        "fail"
    };
    OracleSummary {
        oracle: oracle.to_string(),
        fixture_count,
        threshold_px: ORACLE_THRESHOLD_PX,
        worst_case_delta_px: worst_case,
        mean_of_fixture_mean_per_side_delta_px: mean,
        excepted_count,
        semantic_mismatch_count,
        network_case_count,
        network_mismatch_count,
        verdict: verdict.to_string(),
        fixtures,
        network_cases,
    }
}

/// Locate a Chromium binary: `CHROMIUM_BIN` when set
/// (an explicit path that does not exist is reported as
/// unavailable with that reason, never silently replaced
/// by a PATH guess), else the usual names on `PATH`.
pub fn find_chromium() -> (Option<PathBuf>, String) {
    if let Some(raw) = std::env::var_os("CHROMIUM_BIN") {
        if !raw.is_empty() {
            let path = PathBuf::from(&raw);
            if path.exists() {
                return (Some(path), String::new());
            }
            return (
                None,
                format!("CHROMIUM_BIN={} does not exist", path.display()),
            );
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ] {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join(name);
                if candidate.exists() {
                    return (Some(candidate), String::new());
                }
            }
        }
    }
    (None, "no chromium binary found on PATH".to_string())
}

/// True when CI (or the operator) requires the oracle.
pub fn oracle_required() -> bool {
    std::env::var_os("AI_BROWSER_REQUIRE_CHROMIUM_ORACLE").is_some_and(|v| v == "1")
}

fn file_url(path: &Path) -> String {
    let raw = path.display().to_string();
    let mut out = String::from("file://");
    for ch in raw.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '%' => out.push_str("%25"),
            '"' => out.push_str("%22"),
            _ => out.push(ch),
        }
    }
    out
}

/// Liveness of a process / process group probed with
/// `kill(-pgid, 0)` (ADR-0079). A failed probe is NOT
/// proof of death: only the OS error code ESRCH means
/// gone; EPERM or any other errno is `Unknown` and must
/// fail closed, never read as "already cleaned up".
/// No external `kill` command is spawned, so there is
/// no subprocess that could hang past the cleanup
/// deadline and no locale-dependent stderr to parse.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Liveness {
    Alive,
    Gone,
    Unknown(String),
}

/// Classify a `kill(2)` result by errno (pure, so the
/// ESRCH/EPERM distinction is unit-testable without
/// signalling real processes).
#[cfg(unix)]
fn classify_signal_result(rc: i32, errno: i32) -> Liveness {
    if rc == 0 {
        Liveness::Alive
    } else if errno == libc::ESRCH {
        Liveness::Gone
    } else {
        Liveness::Unknown(format!("kill failed with errno {errno}"))
    }
}

/// Signal a whole process group (`-pgid`) directly.
/// Returns the liveness classification: `Alive` means
/// the signal was delivered to at least one member,
/// `Gone` means ESRCH (no such group), `Unknown` is
/// any other errno and fails closed upstream.
#[cfg(unix)]
fn signal_process_group(pgid: u32, signal: i32) -> Liveness {
    let Ok(pgid) = i32::try_from(pgid) else {
        return Liveness::Unknown(format!("pgid {pgid} out of range"));
    };
    // SAFETY: kill(2) with a negative pid targets the
    // process group; no pointers are involved.
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc == 0 {
        Liveness::Alive
    } else {
        classify_signal_result(
            rc,
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        )
    }
}

/// Probe one pid (test helper) with `kill(pid, 0)`.
#[cfg(all(unix, test))]
fn probe_pid(pid: u32) -> Liveness {
    let Ok(pid) = i32::try_from(pid) else {
        return Liveness::Unknown(format!("pid {pid} out of range"));
    };
    // SAFETY: signal 0 only checks existence/permission.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        Liveness::Alive
    } else {
        classify_signal_result(
            rc,
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        )
    }
}

/// Bounded verification that the whole group is dead,
/// inside the caller's unified cleanup deadline.
/// Reporting cleanup success without this check is a
/// false success (Dot PR #95 P2-01): delivering SIGKILL
/// only proves the signal was sent.
#[cfg(unix)]
fn verify_process_group_gone(pgid: u32, deadline: std::time::Instant) -> Result<(), String> {
    loop {
        match signal_process_group(pgid, 0) {
            Liveness::Gone => return Ok(()),
            Liveness::Unknown(why) => {
                return Err(format!(
                    "chromium oracle cannot verify process group {pgid} is gone: {why}"
                ));
            }
            Liveness::Alive => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "chromium oracle process group {pgid} still alive after cleanup"
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// Reap the leader inside the unified cleanup deadline;
/// an unreaped leader (or a wait error) is a cleanup
/// failure, not a silent pass.
fn reap_leader(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
) -> Result<(), String> {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                return Err("chromium oracle leader not reaped after cleanup".into());
            }
            Err(err) => {
                return Err(format!("chromium oracle leader reap failed: {err}"));
            }
        }
    }
}

/// Kill the child's whole process group (Chromium spawns
/// descendants that can hold the pipes open after the
/// leader exits), reap the leader, then VERIFY the group
/// is actually gone — all inside one cleanup deadline
/// shared with the reader confirmation (ADR-0079), so
/// cleanup as a whole is bounded, not each step
/// separately. Fail-closed throughout: an unverifiable
/// group is an error, never a silent leak or a false
/// success. SIGKILL delivery itself is a syscall, not
/// an external command that could hang.
#[cfg(unix)]
fn kill_process_group(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
) -> Result<(), String> {
    let pgid = child.id();
    // ESRCH here is fine (already gone); verification
    // below is the honest check either way. Any other
    // errno surfaces through that verification.
    let _ = signal_process_group(pgid, libc::SIGKILL);
    // Reap first: an unreaped zombie leader still answers
    // kill(-pgid, 0), so group verification must follow
    // the reap.
    let reap_result = reap_leader(child, deadline);
    let verify_result = verify_process_group_gone(pgid, deadline);
    match (reap_result, verify_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) | (_, Err(err)) => {
            let _ = child.kill();
            Err(err)
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
) -> Result<(), String> {
    // Already-exited is fine; anything else must die and
    // be reaped before cleanup may report success.
    match child.try_wait() {
        Ok(Some(_)) => Ok(()),
        Ok(None) => {
            child
                .kill()
                .map_err(|err| format!("chromium oracle kill failed: {err}"))?;
            reap_leader(child, deadline)
        }
        Err(err) => Err(format!("chromium oracle wait failed: {err}")),
    }
}

/// Drain one pipe with a hard cap enforced *while*
/// reading: the moment the cap is exceeded the reader
/// stops and reports overflow instead of accumulating an
/// unbounded buffer first (Dot P2, PR #87 fix loop).
fn spawn_capped_reader<R: std::io::Read + Send + 'static>(
    mut pipe: R,
    cap: usize,
    label: &'static str,
) -> std::sync::mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        let result = loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break Ok(buf),
                Ok(n) => {
                    if buf.len() + n > cap {
                        break Err(format!(
                            "chromium oracle {label} exceeds {cap}-byte cap while reading"
                        ));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) => break Err(format!("chromium oracle {label} read failed: {err}")),
            }
        };
        let _ = tx.send(result);
    });
    rx
}

/// Run Chromium with a hard timeout covering process
/// exit *and* pipe drainage/join, output caps enforced
/// during the read, and process-group cleanup of
/// descendants on every failure path (fail-closed).
pub(crate) fn run_chromium(bin: &Path, args: &[String]) -> Result<(bool, Vec<u8>, String), String> {
    run_chromium_with_limits(
        bin,
        args,
        std::time::Duration::from_secs(CHROMIUM_TIMEOUT_SECS),
        MAX_PROBE_DOM_BYTES,
        MAX_STDERR_BYTES,
    )
}

fn run_chromium_with_limits(
    bin: &Path,
    args: &[String],
    timeout: std::time::Duration,
    stdout_cap: usize,
    stderr_cap: usize,
) -> Result<(bool, Vec<u8>, String), String> {
    let mut command = std::process::Command::new(bin);
    command
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("chromium oracle spawn failed: {err}"))?;
    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let stdout_rx = spawn_capped_reader(stdout_pipe, stdout_cap, "stdout");
    let stderr_rx = spawn_capped_reader(stderr_pipe, stderr_cap, "stderr");
    let deadline = std::time::Instant::now() + timeout;

    // One deadline governs exit, both readers, and the
    // join: nothing blocks past it.
    let mut status: Option<std::process::ExitStatus> = None;
    let mut stdout: Option<Result<Vec<u8>, String>> = None;
    let mut stderr: Option<Result<Vec<u8>, String>> = None;
    let outcome = loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(s) => status = s,
                Err(err) => break Err(format!("chromium oracle wait failed: {err}")),
            }
        }
        if stdout.is_none() {
            match stdout_rx.try_recv() {
                Ok(r) => stdout = Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    stdout = Some(Err("chromium oracle stdout reader died".to_string()));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr.is_none() {
            match stderr_rx.try_recv() {
                Ok(r) => stderr = Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    stderr = Some(Err("chromium oracle stderr reader died".to_string()));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        // Cap overflow / read error: fail immediately,
        // do not wait for the process to finish spewing.
        if let Some(Err(err)) = &stdout {
            break Err(err.clone());
        }
        if let Some(Err(err)) = &stderr {
            break Err(err.clone());
        }
        if let (Some(status), Some(Ok(out)), Some(Ok(err))) = (&status, &stdout, &stderr) {
            break Ok((
                status.success(),
                out.clone(),
                String::from_utf8_lossy(err).into_owned(),
            ));
        }
        if std::time::Instant::now() >= deadline {
            break Err(format!(
                "chromium oracle timed out after {}s (exit/drain/join)",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    // Cleanup on EVERY path, success included: a leader
    // that exits cleanly can still leave descendants in
    // its process group (pipes closed, so the run looks
    // successful) — those must not leak past the oracle.
    // Kill the group, reap the leader with a bounded
    // wait, and confirm both reader threads finished
    // (bounded) so cleanup itself cannot hang. A cleanup
    // failure is fail-closed even when the run succeeded.
    // Includes bounded leader reap + verified group death.
    // One unified cleanup deadline (ADR-0079): group
    // kill + leader reap + group verification + reader
    // confirmation share it, so cleanup cannot stack
    // per-step timeouts into an unbounded tail.
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let kill_result = kill_process_group(&mut child, cleanup_deadline);
    let remaining = || cleanup_deadline.saturating_duration_since(std::time::Instant::now());
    let mut reader_result: Result<(), String> = Ok(());
    if stdout.is_none() {
        match stdout_rx.recv_timeout(remaining()) {
            Ok(_) => {}
            Err(_) => {
                reader_result =
                    Err("chromium oracle stdout reader did not finish after cleanup".into())
            }
        }
    }
    if stderr.is_none() && reader_result.is_ok() {
        match stderr_rx.recv_timeout(remaining()) {
            Ok(_) => {}
            Err(_) => {
                reader_result =
                    Err("chromium oracle stderr reader did not finish after cleanup".into())
            }
        }
    }
    match (outcome, kill_result, reader_result) {
        (Ok(done), Ok(()), Ok(())) => Ok(done),
        (Ok(_), Err(err), _) | (Ok(_), _, Err(err)) => Err(err),
        (Err(err), Ok(()), Ok(())) => Err(err),
        (Err(err), Err(cleanup), _) | (Err(err), _, Err(cleanup)) => {
            Err(format!("{err}; cleanup also failed: {cleanup}"))
        }
    }
}

pub(crate) fn chromium_base_args(
    window_width: u32,
    window_height: u32,
    profile_dir: &Path,
) -> Vec<String> {
    vec![
        "--headless=new".to_string(),
        "--disable-gpu".to_string(),
        "--no-sandbox".to_string(),
        "--disable-dev-shm-usage".to_string(),
        "--no-first-run".to_string(),
        "--hide-scrollbars".to_string(),
        "--force-device-scale-factor=1".to_string(),
        format!("--window-size={window_width},{window_height}"),
        format!("--user-data-dir={}", profile_dir.display()),
    ]
}

fn run_one_fixture(bin: &Path, fixtures_dir: &Path, spec: &OracleFixture) -> FixtureScorecard {
    let html_path = fixtures_dir
        .join("oracle")
        .join(format!("{}.html", spec.name));
    let html = match std::fs::read_to_string(&html_path) {
        Ok(html) => html,
        Err(err) => {
            return error_scorecard(
                spec,
                0,
                format!("read fixture {}: {err}", html_path.display()),
            )
        }
    };
    let ours = match our_oracle_boxes(&html, spec.viewport_width, spec.viewport_height) {
        Ok(boxes) => boxes,
        Err(err) => return error_scorecard(spec, 0, err),
    };
    let our_semantics = match our_oracle_semantics(&html, spec.viewport_width, spec.viewport_height)
    {
        Ok(semantics) => semantics,
        Err(err) => return error_scorecard(spec, ours.len(), err),
    };
    let elements = ours.len();

    // Temporary probe copy + profile + screenshot, all
    // removed before returning, pass or fail.
    let stamp = format!("ai_browser_oracle_{}_{}", std::process::id(), spec.name);
    let probe_path = std::env::temp_dir().join(format!("{stamp}.html"));
    let profile_dir = std::env::temp_dir().join(format!("{stamp}_profile"));
    let shot_path = std::env::temp_dir().join(format!("{stamp}.png"));
    let cleanup = |probe: &Path, profile: &Path, shot: &Path| {
        let _ = std::fs::remove_file(probe);
        let _ = std::fs::remove_dir_all(profile);
        let _ = std::fs::remove_file(shot);
    };

    let result = (|| -> Result<FixtureScorecard, String> {
        // The probe copy lives in the temp dir; a <base>
        // pointing at the fixture's own directory keeps
        // relative fixture URLs (pinned @font-face)
        // resolving to the same files.
        let base_href = format!("{}/", file_url(&fixtures_dir.join("oracle")));
        std::fs::write(&probe_path, inject_probe_with_base(&html, Some(&base_href)))
            .map_err(|err| format!("write probe copy: {err}"))?;
        // `--window-size` is the browser window, not the
        // layout viewport, under `--headless=new` (the
        // window includes browser UI; observed viewport
        // 1280x633 for a 1280x720 window, and 1280x520
        // with a fresh profile). Fixed/percentage geometry
        // is viewport-relative, so calibrate: measure the
        // probe's inner size and grow the window by the
        // shortfall until the viewport equals the fixture
        // viewport exactly. Non-convergence is an oracle
        // error, never a comparison at the wrong viewport.
        let mut window_width = spec.viewport_width;
        let mut window_height = spec.viewport_height;
        let mut attempts = 0u32;
        let (chromium, chromium_semantics, font_verified) = loop {
            attempts += 1;
            let mut args = chromium_base_args(window_width, window_height, &profile_dir);
            args.push("--virtual-time-budget=10000".to_string());
            args.push("--dump-dom".to_string());
            args.push(file_url(&probe_path));
            let (success, stdout, stderr) = run_chromium(bin, &args)?;
            if !success {
                return Err(format!(
                    "chromium oracle dump-dom failed: {}",
                    stderr.chars().take(400).collect::<String>()
                ));
            }
            let dom = String::from_utf8_lossy(&stdout);
            let dump = parse_chromium_probe(&dom)?;
            if dump.viewport_width == spec.viewport_width
                && dump.viewport_height == spec.viewport_height
            {
                require_verified_font(&html, &dump)?;
                break (dump.boxes, dump.semantics, dump.font_verified);
            }
            let next_width =
                window_width as i64 + spec.viewport_width as i64 - dump.viewport_width as i64;
            let next_height =
                window_height as i64 + spec.viewport_height as i64 - dump.viewport_height as i64;
            if next_width <= 0
                || next_height <= 0
                || (next_width as u32 == window_width && next_height as u32 == window_height)
            {
                return Err(format!(
                    "chromium oracle viewport {}x{} cannot be calibrated to fixture viewport {}x{}",
                    dump.viewport_width,
                    dump.viewport_height,
                    spec.viewport_width,
                    spec.viewport_height
                ));
            }
            window_width = next_width as u32;
            window_height = next_height as u32;
            // One calibration step is expected (constant
            // browser-UI inset); a second mismatch means
            // the inset is not constant, so fail instead
            // of chasing it.
            if attempts >= 3
                || window_width > spec.viewport_width + 400
                || window_height > spec.viewport_height + 400
            {
                return Err(format!(
                    "chromium oracle viewport {}x{} did not converge to fixture viewport {}x{}",
                    dump.viewport_width,
                    dump.viewport_height,
                    spec.viewport_width,
                    spec.viewport_height
                ));
            }
        };
        let mut card = compare_fixture(spec, &ours, &chromium, ORACLE_ALLOWLIST)?;
        // Semantic differential (ADR-0116): exact field
        // comparison on the same marked elements; any
        // mismatch fails the fixture even when geometry
        // agrees.
        let mismatches = compare_semantics(spec, &our_semantics, &chromium_semantics)?;
        card.semantic_elements = our_semantics.len();
        card.semantic_mismatch_count = mismatches.len();
        card.semantic_mismatches = mismatches;
        if card.semantic_mismatch_count > 0 {
            card.verdict = "fail".to_string();
            card.error = Some(format!(
                "semantic differential: {} exact mismatch(es) vs Chromium",
                card.semantic_mismatch_count
            ));
        }
        card.font_verified = if html.contains("@font-face") {
            Some(font_verified)
        } else {
            None
        };

        // Pixel sanity signal at the fixture viewport:
        // screenshot the original fixture (no probe) and
        // require a non-blank PNG. Informational next to
        // the structural gate, but a blank/failed shot is
        // still an oracle error, not a silent omission.
        let mut shot_args = chromium_base_args(window_width, window_height, &profile_dir);
        shot_args.push(format!("--screenshot={}", shot_path.display()));
        shot_args.push(file_url(&html_path));
        let (shot_success, _, shot_stderr) = run_chromium(bin, &shot_args)?;
        if !shot_success {
            return Err(format!(
                "chromium oracle screenshot failed: {}",
                shot_stderr.chars().take(400).collect::<String>()
            ));
        }
        let png = std::fs::read(&shot_path)
            .map_err(|err| format!("oracle screenshot unreadable: {err}"))?;
        let nonblank = crate::png_is_nonblank(&png)?;
        card.pixel_screenshot_bytes = Some(png.len());
        card.pixel_nonblank = Some(nonblank);
        if !nonblank {
            card.verdict = "fail".to_string();
            card.error = Some("chromium oracle screenshot is blank".to_string());
        }
        Ok(card)
    })();
    cleanup(&probe_path, &profile_dir, &shot_path);
    match result {
        Ok(card) => card,
        Err(err) => error_scorecard(spec, elements, err),
    }
}

/// Registry completeness, enforced (Dot P3): every
/// golden fixture file is either registered or excluded
/// with a reason, never both, and every registered
/// fixture has its separate oracle copy on disk. An
/// unregistered oracle copy is also an error.
pub fn validate_registry(fixtures_dir: &Path) -> Result<(), String> {
    let mut golden: BTreeSet<String> = BTreeSet::new();
    let entries = std::fs::read_dir(fixtures_dir)
        .map_err(|err| format!("read fixtures dir {}: {err}", fixtures_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("fixtures dir entry: {err}"))?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "html") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                golden.insert(stem.to_string());
            }
        }
    }
    let registered: BTreeSet<&str> = ORACLE_FIXTURES.iter().map(|f| f.name).collect();
    if registered.len() != ORACLE_FIXTURES.len() {
        return Err("oracle registry has duplicate fixture names".to_string());
    }
    let mut excluded: BTreeSet<&str> = BTreeSet::new();
    for (name, reason) in ORACLE_EXCLUDED_FIXTURES {
        if reason.trim().is_empty() {
            return Err(format!("oracle exclusion {name:?} has no reason"));
        }
        if !excluded.insert(name) {
            return Err(format!("oracle exclusion {name:?} is duplicated"));
        }
        if registered.contains(name) {
            return Err(format!("fixture {name:?} is both registered and excluded"));
        }
    }
    // Completeness is per golden *case* (#81): an aliased
    // case shares its source file with another case, so
    // file stems alone cannot prove coverage.
    let cases: BTreeSet<&str> = crate::GOLDEN_CASES.iter().map(|c| c.name).collect();
    if cases.len() != crate::GOLDEN_CASES.len() {
        return Err("golden case registry has duplicate names".to_string());
    }
    // Reverse coverage: a fixture file no case
    // references is an orphan, not silent dead weight.
    let sources: BTreeSet<&str> = crate::GOLDEN_CASES.iter().map(|c| c.source).collect();
    for stem in &golden {
        if !sources.contains(stem.as_str()) {
            return Err(format!(
                "golden fixture file {stem:?} is not referenced by any golden case"
            ));
        }
    }
    for case in crate::GOLDEN_CASES {
        if !golden.contains(case.source) {
            return Err(format!(
                "golden case {:?} source {:?} has no fixture file",
                case.name, case.source
            ));
        }
        if !registered.contains(case.name) && !excluded.contains(case.name) {
            return Err(format!(
                "golden case {:?} is neither oracle-registered nor excluded with a reason",
                case.name
            ));
        }
    }
    for name in registered.iter().chain(excluded.iter()) {
        if !cases.contains(name) {
            return Err(format!(
                "oracle registry names {name:?} but no golden case exists"
            ));
        }
    }
    let oracle_dir = fixtures_dir.join("oracle");
    let mut oracle_files: BTreeSet<String> = BTreeSet::new();
    let entries = std::fs::read_dir(&oracle_dir)
        .map_err(|err| format!("read oracle fixtures dir {}: {err}", oracle_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("oracle fixtures dir entry: {err}"))?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "html") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                oracle_files.insert(stem.to_string());
            }
        }
    }
    let registered_owned: BTreeSet<String> = registered.iter().map(|n| n.to_string()).collect();
    if oracle_files != registered_owned {
        return Err(format!(
            "oracle fixture copies {oracle_files:?} do not match registered fixtures {registered_owned:?}"
        ));
    }
    Ok(())
}

/// Resolve requested fixture names (`None` = the whole
/// registry) to specs. Unknown names are an error.
pub fn resolve_fixtures(names: Option<&[&str]>) -> Result<Vec<OracleFixture>, String> {
    match names {
        None => Ok(ORACLE_FIXTURES.to_vec()),
        Some(names) => {
            let mut specs = Vec::with_capacity(names.len());
            for name in names {
                match ORACLE_FIXTURES.iter().find(|f| f.name == *name) {
                    Some(spec) => specs.push(*spec),
                    None => {
                        let excluded = ORACLE_EXCLUDED_FIXTURES
                            .iter()
                            .find(|(n, _)| n == name)
                            .map(|(_, reason)| format!(" (excluded: {reason})"))
                            .unwrap_or_default();
                        return Err(format!(
                            "fixture {name:?} is not registered with the structural oracle{excluded}"
                        ));
                    }
                }
            }
            Ok(specs)
        }
    }
}

/// Run the oracle with an explicit binary choice (the
/// testable core). `bin: None` + `require` is the
/// fail-closed CI error; `bin: None` without `require`
/// is the explicit local skip. A present binary that
/// fails is an error scorecard either way.
pub fn run_oracle_with_bin(
    fixtures_dir: &Path,
    names: Option<&[&str]>,
    require: bool,
    bin: Option<PathBuf>,
    unavailable_reason: &str,
) -> Result<OracleOutcome, String> {
    validate_registry(fixtures_dir)?;
    let specs = resolve_fixtures(names)?;
    // Global allowlist hygiene: every entry must name a
    // registered fixture, even when this run is a subset.
    for entry in ORACLE_ALLOWLIST {
        if !ORACLE_FIXTURES.iter().any(|f| f.name == entry.fixture) {
            return Err(format!(
                "allowlist entry names unregistered fixture {:?}",
                entry.fixture
            ));
        }
    }
    let Some(bin) = bin else {
        if require {
            return Err(format!(
                "chromium oracle required (AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1) but unavailable: {unavailable_reason}"
            ));
        }
        return Ok(OracleOutcome::Skipped {
            reason: unavailable_reason.to_string(),
            summary: summarize("skipped", specs.len(), Vec::new(), Vec::new()),
        });
    };
    let cards: Vec<FixtureScorecard> = specs
        .iter()
        .map(|spec| run_one_fixture(&bin, fixtures_dir, spec))
        .collect();
    // Network differential (ADR-0117) runs on every
    // completed oracle run, subset or all: a completed
    // scorecard without network cases would read as a
    // network pass that never ran.
    let network_cases = crate::network_oracle::run_network_differential(&bin);
    Ok(OracleOutcome::Completed {
        summary: summarize("chromium", specs.len(), cards, network_cases),
    })
}

/// Run the oracle, locating Chromium from the environment.
pub fn run_oracle(
    fixtures_dir: &Path,
    names: Option<&[&str]>,
    require: bool,
) -> Result<OracleOutcome, String> {
    let (bin, reason) = find_chromium();
    run_oracle_with_bin(fixtures_dir, names, require, bin, &reason)
}

/// Exclusion reason for a golden case, if any (#81).
pub fn oracle_exclusion(name: &str) -> Option<&'static str> {
    ORACLE_EXCLUDED_FIXTURES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, reason)| *reason)
}

/// Current skip scorecard for an excluded case (#81):
/// verdict `skipped` with the exclusion reason recorded
/// on the fixture card, so a consumer never reads a
/// missing or stale artifact.
pub fn oracle_excluded_outcome(name: &str) -> Option<OracleOutcome> {
    let reason = oracle_exclusion(name)?;
    let case = crate::golden_case_by_name(name)?;
    let spec = OracleFixture {
        name: case.name,
        viewport_width: case.viewport_width,
        viewport_height: case.viewport_height,
    };
    let mut card = error_scorecard(&spec, 0, reason.to_string());
    card.verdict = "skipped".to_string();
    Some(OracleOutcome::Skipped {
        reason: format!("excluded: {reason}"),
        summary: summarize("skipped", 1, vec![card], Vec::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/fixtures")
    }

    fn spec() -> OracleFixture {
        fixture("box_sizing")
    }

    #[test]
    fn summarize_requires_exact_pinned_network_case_set() {
        // Whole-case deletion mutation: a completed run
        // missing one pinned network case must fail, not
        // pass on the survivors. Duplication fails too;
        // only the skipped path may carry zero cases.
        let mut card = error_scorecard(&spec(), 0, String::new());
        card.verdict = "pass".to_string();
        let network_card = |name: &str| crate::network_oracle::NetworkCaseScorecard {
            case: name.to_string(),
            expected_divergence: false,
            ours_primary: Vec::new(),
            ours_secondary: Vec::new(),
            chromium_primary: Vec::new(),
            chromium_secondary: Vec::new(),
            verdict: "pass".to_string(),
            error: None,
        };
        let full: Vec<_> = crate::network_oracle::EXPECTED_NETWORK_CASES
            .iter()
            .map(|name| network_card(name))
            .collect();
        let ok = summarize("chromium", 1, vec![card.clone()], full.clone());
        assert_eq!(ok.verdict, "pass");
        let shrunk = summarize("chromium", 1, vec![card.clone()], full[..5].to_vec());
        assert_eq!(shrunk.verdict, "fail");
        let mut duplicated = full.clone();
        duplicated.push(network_card("plain_document"));
        let duplicated = summarize("chromium", 1, vec![card.clone()], duplicated);
        assert_eq!(duplicated.verdict, "fail");
        let skipped = summarize("skipped", 1, vec![card], Vec::new());
        assert_eq!(skipped.verdict, "skipped");
        assert_eq!(skipped.network_case_count, 0);
    }

    /// Semantic fields every probe entry must carry
    /// (ADR-0116); appended inside the entry object.
    const SEMANTIC_JSON: &str = ",\"role_class\":\"generic\",\"name\":\"\",\"has_aria_label\":false,\"has_aria_labelledby\":false,\"value\":\"\",\"native_password\":false,\"value_present\":false,\"checked\":null,\"disabled\":false,\"readonly\":false,\"interactive\":false";

    fn semantic_at(id: &str, role_class: &str) -> OracleSemantic {
        OracleSemantic {
            oracle_id: id.to_string(),
            role_class: role_class.to_string(),
            name: String::new(),
            has_aria_label: false,
            has_aria_labelledby: false,
            value: String::new(),
            native_password: false,
            value_present: false,
            checked: None,
            disabled: false,
            readonly: false,
            interactive: matches!(
                role_class,
                "button"
                    | "link"
                    | "textbox"
                    | "password"
                    | "checkbox"
                    | "radio"
                    | "select"
                    | "textarea"
            ),
        }
    }

    fn box_at(id: &str, x: f32, y: f32, width: f32, height: f32) -> OracleBox {
        OracleBox {
            oracle_id: id.to_string(),
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn oracle_registry_has_at_least_ten_fixtures() {
        assert!(ORACLE_FIXTURES.len() >= 10, "{}", ORACLE_FIXTURES.len());
        let mut names = BTreeSet::new();
        for f in ORACLE_FIXTURES {
            assert!(names.insert(f.name), "duplicate fixture {}", f.name);
        }
        // text_wrap exclusion is explicit, not silent.
        assert!(ORACLE_EXCLUDED_FIXTURES
            .iter()
            .any(|(name, reason)| *name == "text_wrap" && !reason.is_empty()));
    }

    #[test]
    fn oracle_probe_parse_extracts_marked_boxes() {
        let dom = format!(
            "<html><body><pre>{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{{\"oracle_id\":\"a\",\"x\":1.5,\"y\":2,\"width\":100,\"height\":40,\"offset_width\":100,\"offset_height\":40{SEMANTIC_JSON}}}]}}{PROBE_END}</pre></body></html>"
        );
        let dump = parse_chromium_probe(&dom).expect("probe parses");
        assert_eq!((dump.viewport_width, dump.viewport_height), (1280, 720));
        assert_eq!(dump.boxes, vec![box_at("a", 1.5, 2.0, 100.0, 40.0)]);
        assert_eq!(dump.semantics, vec![semantic_at("a", "generic")]);
    }

    #[test]
    fn oracle_font_face_fixture_requires_verified_pinned_font() {
        // #102: fallback-font geometry must fail closed.
        let unverified = ChromiumDump {
            viewport_width: 1280,
            viewport_height: 720,
            font_verified: false,
            boxes: vec![box_at("a", 0.0, 0.0, 10.0, 10.0)],
            semantics: vec![semantic_at("a", "generic")],
        };
        let err = require_verified_font("@font-face { font-family: x; }", &unverified)
            .expect_err("unverified pinned font must fail");
        assert!(err.contains("not verified"), "{err}");
        let verified = ChromiumDump {
            font_verified: true,
            ..unverified.clone()
        };
        assert!(require_verified_font("@font-face { font-family: x; }", &verified).is_ok());
        // No @font-face: gate does not apply.
        assert!(require_verified_font("<html></html>", &unverified).is_ok());
        // Probe JSON without the field defaults unverified.
        let dom = format!(
            "{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{{\"oracle_id\":\"a\",\"x\":0,\"y\":0,\"width\":10,\"height\":10,\"offset_width\":10,\"offset_height\":10{SEMANTIC_JSON}}}]}}{PROBE_END}"
        );
        assert!(!parse_chromium_probe(&dom).expect("parses").font_verified);
    }

    #[test]
    fn oracle_probe_missing_marker_is_error() {
        assert!(parse_chromium_probe("<html><body>no probe</body></html>").is_err());
    }

    #[test]
    fn oracle_probe_malformed_json_is_error() {
        let dom = format!("{PROBE_BEGIN}not json{PROBE_END}");
        assert!(parse_chromium_probe(&dom).is_err());
    }

    #[test]
    fn oracle_probe_duplicate_id_is_error() {
        let entry = format!(
            "{{\"oracle_id\":\"a\",\"x\":0,\"y\":0,\"width\":10,\"height\":10,\"offset_width\":10,\"offset_height\":10{SEMANTIC_JSON}}}"
        );
        let dom = format!(
            "{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{entry},{entry}]}}{PROBE_END}"
        );
        let err = parse_chromium_probe(&dom).expect_err("duplicate must fail");
        assert!(err.contains("duplicated"), "{err}");
    }

    #[test]
    fn oracle_probe_offset_disagreement_is_error() {
        let dom = format!(
            "{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{{\"oracle_id\":\"a\",\"x\":0,\"y\":0,\"width\":100,\"height\":40,\"offset_width\":80,\"offset_height\":40{SEMANTIC_JSON}}}]}}{PROBE_END}"
        );
        assert!(parse_chromium_probe(&dom).is_err());
    }

    #[test]
    fn oracle_probe_missing_semantic_field_is_error() {
        // ADR-0116 fail-closed: a probe without the
        // semantic projection must not pass as a
        // geometry-only run.
        let dom = format!(
            "{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{{\"oracle_id\":\"a\",\"x\":0,\"y\":0,\"width\":10,\"height\":10,\"offset_width\":10,\"offset_height\":10}}]}}{PROBE_END}"
        );
        assert!(parse_chromium_probe(&dom).is_err());
    }

    #[test]
    fn oracle_probe_each_missing_semantic_key_is_error() {
        // Every semantic key is required, including
        // required-but-nullable checked: omitting any one
        // key from an otherwise valid probe must fail.
        let keys = [
            ",\"role_class\":\"generic\"",
            ",\"name\":\"\"",
            ",\"has_aria_label\":false",
            ",\"has_aria_labelledby\":false",
            ",\"value\":\"\"",
            ",\"native_password\":false",
            ",\"value_present\":false",
            ",\"checked\":null",
            ",\"disabled\":false",
            ",\"readonly\":false",
            ",\"interactive\":false",
        ];
        for key in keys {
            let semantic = SEMANTIC_JSON.replacen(key, "", 1);
            assert_ne!(semantic, SEMANTIC_JSON, "key {key} present in fixture");
            let dom = format!(
                "{PROBE_BEGIN}{{\"viewport_width\":1280,\"viewport_height\":720,\"boxes\":[{{\"oracle_id\":\"a\",\"x\":0,\"y\":0,\"width\":10,\"height\":10,\"offset_width\":10,\"offset_height\":10{semantic}}}]}}{PROBE_END}"
            );
            assert!(
                parse_chromium_probe(&dom).is_err(),
                "omitting {key} must fail"
            );
        }
    }

    #[test]
    fn oracle_semantic_exact_match_passes() {
        let mut ours = semantic_at("a", "textbox");
        ours.name = "Display name".to_string();
        ours.value = "Rizky".to_string();
        ours.value_present = true;
        let mismatches = compare_semantics(&spec(), &[ours.clone()], &[ours]).expect("compare");
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn oracle_semantic_mutations_are_detected() {
        // Mutation honesty: every compared field, broken
        // one at a time, must produce a mismatch. A
        // substring-similar name still fails exact match.
        let mut base = semantic_at("a", "textbox");
        base.name = "Display name".to_string();
        base.value = "Rizky".to_string();
        base.value_present = true;
        let mutations: Vec<(&str, OracleSemantic)> = vec![
            ("role_class", semantic_at("a", "button")),
            (
                "name",
                OracleSemantic {
                    name: "Display".to_string(),
                    ..base.clone()
                },
            ),
            (
                "value",
                OracleSemantic {
                    value: "Rizkyy".to_string(),
                    ..base.clone()
                },
            ),
            (
                "checked",
                OracleSemantic {
                    checked: Some(true),
                    ..base.clone()
                },
            ),
            (
                "disabled",
                OracleSemantic {
                    disabled: true,
                    ..base.clone()
                },
            ),
            (
                "readonly",
                OracleSemantic {
                    readonly: true,
                    ..base.clone()
                },
            ),
            (
                "interactive",
                OracleSemantic {
                    interactive: false,
                    ..base.clone()
                },
            ),
        ];
        for (field, mutated) in mutations {
            let mismatches =
                compare_semantics(&spec(), &[base.clone()], &[mutated]).expect("compare");
            assert!(
                mismatches.iter().any(|m| m.field == field),
                "mutation {field} not detected: {mismatches:?}"
            );
            // No raw page text in mismatch diagnostics.
            for m in &mismatches {
                assert!(!m.ours.contains("Rizky"), "{m:?}");
                assert!(!m.chromium.contains("Rizky"), "{m:?}");
                assert!(!m.ours.contains("Display"), "{m:?}");
                assert!(!m.chromium.contains("Display"), "{m:?}");
            }
        }
    }

    #[test]
    fn oracle_semantic_missing_element_either_side_is_error() {
        let ours = vec![semantic_at("a", "generic")];
        let chromium = vec![semantic_at("b", "generic")];
        assert!(compare_semantics(&spec(), &ours, &chromium).is_err());
        assert!(compare_semantics(&spec(), &chromium, &ours).is_err());
    }

    #[test]
    fn oracle_semantic_password_presence_only_never_value() {
        let mut ours = semantic_at("pin", "password");
        ours.name = "PIN".to_string();
        ours.value_present = true;
        // Both present: no mismatch, and the value itself
        // is never part of the projection.
        let mismatches =
            compare_semantics(&spec(), &[ours.clone()], &[ours.clone()]).expect("compare");
        assert!(mismatches.is_empty(), "{mismatches:?}");
        // Presence disagreement is detected.
        let mut absent = ours.clone();
        absent.value_present = false;
        let mismatches = compare_semantics(&spec(), &[ours], &[absent]).expect("compare");
        assert!(
            mismatches.iter().any(|m| m.field == "value_present"),
            "{mismatches:?}"
        );
        // A projection carrying a password value is
        // rejected outright, from either side.
        let mut leaking = semantic_at("pin", "password");
        leaking.value = "12345678".to_string();
        leaking.value_present = true;
        let err = compare_semantics(&spec(), &[leaking.clone()], &[leaking])
            .expect_err("password value must be rejected");
        assert!(!err.contains("12345678"), "{err}");
    }

    #[test]
    fn oracle_semantic_generic_name_not_compared_unless_aria_label() {
        // Generic name is taxonomy (descendant text vs
        // prohibited), not behavior: excluded. With an
        // aria-label it becomes a real name and is exact.
        let mut ours = semantic_at("feed", "generic");
        ours.name = "Feed item one item two".to_string();
        let mut chromium = semantic_at("feed", "generic");
        chromium.name = String::new();
        let mismatches =
            compare_semantics(&spec(), &[ours.clone()], &[chromium.clone()]).expect("compare");
        assert!(mismatches.is_empty(), "{mismatches:?}");
        chromium.has_aria_label = true;
        ours.has_aria_label = true;
        chromium.name = "Feed".to_string();
        ours.name = "Feed".to_string();
        let mismatches =
            compare_semantics(&spec(), &[ours.clone()], &[chromium.clone()]).expect("compare");
        assert!(mismatches.is_empty(), "{mismatches:?}");
        chromium.name = "Fede".to_string();
        let mismatches = compare_semantics(&spec(), &[ours], &[chromium]).expect("compare");
        assert!(
            mismatches.iter().any(|m| m.field == "name"),
            "{mismatches:?}"
        );
    }

    #[test]
    fn oracle_semantic_native_password_suppressed_despite_role_override() {
        // Suppression keys on the native control type, not
        // the projected role: role="textbox" on a password
        // input must not carry the dummy value out.
        let html = "<label for=\"pin\">PIN</label>\
            <input data-oracle=\"pin\" id=\"pin\" type=\"password\" \
            role=\"textbox\" value=\"dummy-pin-1234\">";
        let semantics = our_oracle_semantics(html, 1280, 720).expect("semantic dump");
        assert_eq!(semantics.len(), 1);
        assert_eq!(semantics[0].role_class, "password");
        assert!(semantics[0].native_password);
        assert_eq!(semantics[0].value, "");
        assert!(semantics[0].value_present);
        assert!(
            !format!("{:?}", semantics[0]).contains("dummy-pin-1234"),
            "raw projection must not contain the dummy value"
        );
    }

    #[test]
    fn oracle_probe_native_password_value_rejected_under_non_value_role() {
        // Chromium producer regression: a native password
        // projection under a non-value role carrying a
        // synthetic sentinel value is rejected outright,
        // and the sentinel never reaches the error.
        let mut leaking = semantic_at("pin", "generic");
        leaking.native_password = true;
        leaking.value = "dummy-sentinel-9999".to_string();
        leaking.value_present = true;
        let err = compare_semantics(&spec(), &[leaking.clone()], &[leaking])
            .expect_err("native password value must be rejected");
        assert!(!err.contains("dummy-sentinel-9999"), "{err}");
        assert!(inject_probe("<body></body>").contains("nativePw"));
    }

    #[test]
    fn oracle_semantic_native_password_presence_compared_under_non_value_role() {
        // Both sides agree on a non-value role for a native
        // password control: presence must still compare,
        // keyed on native identity carried in the projection.
        let mut ours = semantic_at("pin", "generic");
        ours.native_password = true;
        ours.value_present = true;
        let mut chromium = semantic_at("pin", "generic");
        chromium.native_password = true;
        chromium.value_present = false;
        let mismatches = compare_semantics(&spec(), &[ours], &[chromium]).expect("compare");
        assert!(
            mismatches.iter().any(|m| m.field == "value_present"),
            "{mismatches:?}"
        );
    }

    #[test]
    fn oracle_semantic_label_flags_are_equality_checked() {
        let mut ours = semantic_at("feed", "generic");
        ours.has_aria_label = true;
        let chromium = semantic_at("feed", "generic");
        let mismatches = compare_semantics(&spec(), &[ours], &[chromium]).expect("compare");
        assert!(
            mismatches.iter().any(|m| m.field == "has_aria_label"),
            "{mismatches:?}"
        );
        let mut ours = semantic_at("feed", "generic");
        ours.has_aria_labelledby = true;
        let chromium = semantic_at("feed", "generic");
        let mismatches = compare_semantics(&spec(), &[ours], &[chromium]).expect("compare");
        assert!(
            mismatches.iter().any(|m| m.field == "has_aria_labelledby"),
            "{mismatches:?}"
        );
    }

    #[test]
    fn oracle_our_semantic_dump_form_controls() {
        let html =
            std::fs::read_to_string(fixtures_dir().join("oracle").join("form_controls.html"))
                .expect("fixture readable");
        let semantics = our_oracle_semantics(&html, 1280, 720).expect("semantic dump");
        let by_id: BTreeMap<&str, &OracleSemantic> = semantics
            .iter()
            .map(|s| (s.oracle_id.as_str(), s))
            .collect();
        let name = by_id["name-input"];
        assert_eq!(name.role_class, "textbox");
        assert_eq!(name.name, "Display name");
        assert_eq!(name.value, "Rizky");
        assert!(name.interactive);
        let pin = by_id["pin-input"];
        assert_eq!(pin.role_class, "password");
        assert_eq!(pin.name, "PIN");
        assert!(pin.value_present);
        assert_eq!(pin.value, "");
        let submit = by_id["submit"];
        assert_eq!(submit.role_class, "button");
        assert_eq!(submit.name, "Join standup");
        assert_eq!(by_id["form"].role_class, "generic");
        assert!(pin.native_password);
        // Disabled fieldset: first-legend button stays
        // enabled, descendants outside it are disabled.
        assert!(!by_id["legend-button"].disabled);
        assert!(by_id["fieldset-button"].disabled);
        assert!(by_id["fieldset-input"].disabled);
    }

    #[test]
    fn oracle_compare_scorecard_reports_worst_and_mean() {
        let ours = vec![
            box_at("a", 10.0, 10.0, 100.0, 40.0),
            box_at("b", 0.0, 60.0, 50.0, 20.0),
        ];
        let chromium = vec![
            box_at("a", 11.0, 10.0, 100.0, 41.0),
            box_at("b", 0.0, 60.0, 52.0, 20.0),
        ];
        let card = compare_fixture(&spec(), &ours, &chromium, &[]).expect("compare");
        assert_eq!(card.verdict, "pass");
        assert_eq!(card.elements, 2);
        assert_eq!(card.threshold_px, ORACLE_THRESHOLD_PX);
        assert_eq!(card.max_delta_px, Some(2.0));
        // Deltas: 1+0+0+1 + 0+0+2+0 = 4 over 8 sides.
        assert_eq!(card.mean_per_side_delta_px, Some(0.5));
        let worst = card.worst.expect("worst recorded");
        assert_eq!(worst.oracle_id, "b");
        assert_eq!(worst.side, "width");
        assert_eq!(worst.delta, 2.0);
    }

    #[test]
    fn oracle_compare_eight_px_shift_fails_gate() {
        // Negative test mirroring the golden 8px drift:
        // a shifted box must fail, not pass within noise.
        let ours = vec![box_at("a", 18.0, 10.0, 100.0, 40.0)];
        let chromium = vec![box_at("a", 10.0, 10.0, 100.0, 40.0)];
        let card = compare_fixture(&spec(), &ours, &chromium, &[]).expect("compare");
        assert_eq!(card.verdict, "fail");
        assert_eq!(card.max_delta_px, Some(8.0));
    }

    #[test]
    fn oracle_compare_missing_element_either_side_is_error() {
        let ours = vec![box_at("a", 0.0, 0.0, 10.0, 10.0)];
        let chromium = vec![box_at("b", 0.0, 0.0, 10.0, 10.0)];
        let err = compare_fixture(&spec(), &ours, &chromium, &[]).expect_err("missing fails");
        assert!(err.contains("missing"), "{err}");
        let err = compare_fixture(&spec(), &chromium, &ours, &[]).expect_err("extra fails");
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn oracle_allowlist_exception_passes_and_is_reported() {
        let ours = vec![box_at("a", 15.0, 10.0, 100.0, 40.0)];
        let chromium = vec![box_at("a", 10.0, 10.0, 100.0, 40.0)];
        let allowlist = [OracleException {
            fixture: "box_sizing",
            oracle_id: "a",
            max_delta_px: 6.0,
            reason: "documented engine deviation",
        }];
        let card = compare_fixture(&spec(), &ours, &chromium, &allowlist).expect("compare");
        assert_eq!(card.verdict, "pass");
        assert_eq!(card.excepted.len(), 1);
        assert_eq!(card.excepted[0].max_delta_px, 5.0);
        assert_eq!(card.excepted[0].allowed_delta_px, 6.0);
        assert_eq!(card.excepted[0].reason, "documented engine deviation");
    }

    #[test]
    fn oracle_allowlist_stale_or_unknown_entry_is_error() {
        let ours = vec![box_at("a", 10.0, 10.0, 100.0, 40.0)];
        let chromium = ours.clone();
        let stale = [OracleException {
            fixture: "box_sizing",
            oracle_id: "a",
            max_delta_px: 6.0,
            reason: "no longer needed",
        }];
        let err = compare_fixture(&spec(), &ours, &chromium, &stale).expect_err("stale fails");
        assert!(err.contains("stale"), "{err}");
        let unknown = [OracleException {
            fixture: "box_sizing",
            oracle_id: "nope",
            max_delta_px: 6.0,
            reason: "typo",
        }];
        assert!(compare_fixture(&spec(), &ours, &chromium, &unknown).is_err());
    }

    #[test]
    fn oracle_required_without_chromium_fails_closed() {
        let err = run_oracle_with_bin(&fixtures_dir(), None, true, None, "no binary")
            .expect_err("required + missing must fail");
        assert!(err.contains("required"), "{err}");
    }

    #[test]
    fn oracle_without_chromium_and_not_required_skips_explicitly() {
        let outcome = run_oracle_with_bin(&fixtures_dir(), None, false, None, "no binary")
            .expect("skip is not an error");
        match outcome {
            OracleOutcome::Skipped { reason, summary } => {
                assert_eq!(reason, "no binary");
                assert_eq!(summary.oracle, "skipped");
                assert_eq!(summary.verdict, "skipped");
                assert_eq!(summary.fixture_count, ORACLE_FIXTURES.len());
                assert_eq!(summary.threshold_px, ORACLE_THRESHOLD_PX);
                assert_eq!(summary.worst_case_delta_px, None);
            }
            OracleOutcome::Completed { .. } => panic!("must skip without a binary"),
        }
    }

    #[test]
    fn oracle_probe_injection_only_touches_the_copy() {
        let html = "<html><body><div data-oracle=\"a\"></div></body></html>";
        let copy = inject_probe(html);
        assert!(copy.contains("getBoundingClientRect"));
        // Marker assembled from fragments: the literal
        // must not appear in the serialized script source.
        assert!(!copy.contains(PROBE_BEGIN));
        assert!(!copy.contains(PROBE_END));
        assert!(!html.contains("getBoundingClientRect"));
        assert!(copy.ends_with("</body></html>"));
    }

    #[test]
    fn oracle_our_dump_matches_fixture_ids_exactly() {
        // Integration: every registered fixture's
        // data-oracle ids appear exactly once in our dump.
        let fixtures_dir = fixtures_dir();
        for spec in ORACLE_FIXTURES {
            let path = fixtures_dir
                .join("oracle")
                .join(format!("{}.html", spec.name));
            let html = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
            let mut declared: Vec<String> = Vec::new();
            let mut rest = html.as_str();
            while let Some(idx) = rest.find("data-oracle=\"") {
                rest = &rest[idx + "data-oracle=\"".len()..];
                let end = rest.find('"').expect("closed data-oracle attribute");
                declared.push(rest[..end].to_string());
                rest = &rest[end..];
            }
            assert!(!declared.is_empty(), "{} declares oracle ids", spec.name);
            let boxes = our_oracle_boxes(&html, spec.viewport_width, spec.viewport_height)
                .unwrap_or_else(|err| panic!("{} dump: {err}", spec.name));
            let mut dumped: Vec<String> = boxes.iter().map(|b| b.oracle_id.clone()).collect();
            declared.sort();
            dumped.sort();
            assert_eq!(dumped, declared, "{} ids match exactly once", spec.name);
        }
    }
    #[test]
    fn oracle_registry_completeness_is_enforced() {
        validate_registry(&fixtures_dir()).expect("registry complete");
        // A golden fixture with no registry entry fails.
        let dir =
            std::env::temp_dir().join(format!("ai_browser_registry_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("oracle")).expect("mkdir");
        std::fs::write(dir.join("unregistered_new.html"), "<html></html>").expect("write");
        let err = validate_registry(&dir).expect_err("incomplete registry must fail");
        assert!(err.contains("not referenced by any golden case"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn golden_original_scenarios_survive_oracle_determinism_copies() {
        // Dot P2: the seven fixtures whose geometry was
        // edited for Chromium determinism keep their
        // original golden scenario + baseline; the edited
        // copies live only under fixtures/oracle/.
        let dir = fixtures_dir();
        let originals: &[(&str, &str, &str)] = &[
            ("box_model", "margin: 0.5em 0", "height: 64px"),
            (
                "box_sizing",
                ".content { width: 300px; padding:",
                "height: 120px",
            ),
            ("centered_card", "margin: 48px auto", "height: 220px"),
            (
                "flex_row",
                ".item { width: 180px; padding:",
                "height: 120px",
            ),
            (
                "form_controls",
                "form { width: 420px; margin:",
                "height: 280px",
            ),
            (
                "inline_block",
                ".panel { width: 520px; margin:",
                "height: 280px",
            ),
            (
                "positioning",
                "p { font-size: 15px; margin: 0;",
                "line-height: 18.75px",
            ),
        ];
        for (name, original_marker, oracle_only_marker) in originals {
            let golden = std::fs::read_to_string(dir.join(format!("{name}.html")))
                .unwrap_or_else(|err| panic!("read golden {name}: {err}"));
            assert!(
                golden.contains(original_marker),
                "{name} golden keeps original scenario marker {original_marker:?}"
            );
            assert!(
                !golden.contains(oracle_only_marker),
                "{name} golden must not carry oracle determinism edit {oracle_only_marker:?}"
            );
            let oracle_copy =
                std::fs::read_to_string(dir.join("oracle").join(format!("{name}.html")))
                    .unwrap_or_else(|err| panic!("read oracle {name}: {err}"));
            assert!(
                oracle_copy.contains(oracle_only_marker),
                "{name} oracle copy carries determinism edit"
            );
            assert!(oracle_copy.contains("data-oracle=\""));
        }
    }

    #[cfg(unix)]
    #[test]
    fn chromium_stdout_cap_is_enforced_while_reading() {
        // Spews far past the cap and keeps running: the
        // reader must fail on overflow, not accumulate.
        let err = run_chromium_with_limits(
            Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "while :; do printf '0123456789abcdef'; done".to_string(),
            ],
            std::time::Duration::from_secs(10),
            4096,
            4096,
        )
        .expect_err("overflow must fail");
        assert!(err.contains("exceeds"), "{err}");
    }

    /// True once `pid` is verified gone (bounded wait, no
    /// fixed sleep). `/proc` only exists on Linux; other
    /// Unixes probe with `kill -0`. A failed probe is not
    /// proof of death (Dot PR #95 P3): only ESRCH /
    /// NotFound counts as gone; EPERM etc. keep waiting
    /// and ultimately report not-gone.
    #[cfg(unix)]
    fn wait_until_process_gone(pid: u32) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            #[cfg(target_os = "linux")]
            let gone = matches!(Path::new(&format!("/proc/{pid}")).try_exists(), Ok(false));
            #[cfg(not(target_os = "linux"))]
            let gone = probe_pid(pid) == Liveness::Gone;
            if gone {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn kill_zero_failure_is_not_proof_of_death() {
        // ADR-0079: classification is by OS errno, not
        // stderr text — only ESRCH means gone; EPERM or
        // any other errno must not read as cleaned up.
        assert_eq!(classify_signal_result(0, 0), Liveness::Alive);
        assert_eq!(classify_signal_result(-1, libc::ESRCH), Liveness::Gone);
        assert!(matches!(
            classify_signal_result(-1, libc::EPERM),
            Liveness::Unknown(_)
        ));
        assert!(matches!(
            classify_signal_result(-1, libc::EINVAL),
            Liveness::Unknown(_)
        ));
        // pid 1 exists; whether the probe succeeds (root)
        // or is refused (EPERM), it is never "gone".
        assert_ne!(probe_pid(1), Liveness::Gone);
    }

    #[cfg(unix)]
    #[test]
    fn verify_process_group_gone_fails_closed_while_alive() {
        // Dot PR #95 P2-01: cleanup may not report success
        // while the group lives — verification must error,
        // then pass once the group is actually killed.
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleeper");
        let pgid = child.id();
        let err = verify_process_group_gone(
            pgid,
            std::time::Instant::now() + std::time::Duration::from_millis(200),
        )
        .expect_err("live group must not verify as gone");
        assert!(err.contains("still alive"), "{err}");
        kill_process_group(
            &mut child,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect("kill + reap + verify");
        verify_process_group_gone(
            pgid,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect("group verified gone after cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn chromium_success_path_still_kills_descendants() {
        // Gemini slice 2: leader exits 0 and the
        // descendant closes the pipes, so the run itself
        // succeeds — cleanup must still kill the group.
        let pid_file = std::env::temp_dir().join(format!(
            "ai_browser_oracle_success_descendant_{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!(
            "sleep 30 >/dev/null 2>&1 & echo $! > {}; printf hello; exit 0",
            pid_file.display()
        );
        let (success, stdout, _) = run_chromium_with_limits(
            Path::new("/bin/sh"),
            &["-c".to_string(), script],
            std::time::Duration::from_secs(10),
            4096,
            4096,
        )
        .expect("leader success run");
        assert!(success);
        assert_eq!(stdout, b"hello");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("descendant pid recorded")
            .trim()
            .parse()
            .expect("pid parses");
        assert!(
            wait_until_process_gone(pid),
            "descendant {pid} leaked past a successful oracle run"
        );
        let _ = std::fs::remove_file(&pid_file);
    }

    #[cfg(unix)]
    #[test]
    fn chromium_timeout_covers_join_and_kills_descendants() {
        // Leader exits immediately; a descendant holds
        // stdout open. The deadline must cover the
        // drain/join and the process-group kill must stop
        // the descendant (verified via /proc, no sleeps).
        let pid_file = std::env::temp_dir().join(format!(
            "ai_browser_oracle_descendant_{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!("sleep 30 & echo $! > {}; exit 0", pid_file.display());
        let started = std::time::Instant::now();
        let err = run_chromium_with_limits(
            Path::new("/bin/sh"),
            &["-c".to_string(), script],
            std::time::Duration::from_millis(300),
            4096,
            4096,
        )
        .expect_err("descendant-held pipe must time out");
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "deadline covers join, elapsed {:?}",
            started.elapsed()
        );
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("descendant pid recorded")
            .trim()
            .parse()
            .expect("pid parses");
        assert!(
            wait_until_process_gone(pid),
            "descendant {pid} was killed with the process group"
        );
        let _ = std::fs::remove_file(&pid_file);
    }

    #[cfg(unix)]
    #[test]
    fn chromium_normal_run_returns_capped_output() {
        let (success, stdout, stderr) = run_chromium_with_limits(
            Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "printf hello; printf warn >&2".to_string(),
            ],
            std::time::Duration::from_secs(5),
            4096,
            4096,
        )
        .expect("normal run");
        assert!(success);
        assert_eq!(stdout, b"hello");
        assert_eq!(stderr, "warn");
    }
}
